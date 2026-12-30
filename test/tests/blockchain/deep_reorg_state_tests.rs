//! Deep-reorg state reachability: after a deep-reorg apply the pivot's state must stay
//! reconstructible, and an already-canonical head whose state was evicted must become
//! readable again.
//!
//! These are layered MPT journal tests. Use the in-memory table backend with the
//! production eviction threshold. Native rollback and recovery run in storage_crash_matrix.

use std::{fs::File, io::BufReader, path::PathBuf};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    error::{ForkChoiceElement, InvalidForkChoice},
    fork_choice::apply_fork_choice_with_deep_reorg,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    H160, H256,
    types::{BlockHeader, BlockNumber, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis},
};
use ethrex_storage::{EngineType, Store};

/// Blocks on the original chain. Strictly greater than `DB_COMMIT_THRESHOLD` (128) so the
/// forkchoice update flushes blocks 1 and 2 to disk and evicts their layers.
const CHAIN_LEN: BlockNumber = 130;

/// The pivot for both tests: block 1's state is flushed to disk by the chain-A forkchoice
/// update and then overwritten by block 2's commit, so it is reachable only through the
/// journal.
const PIVOT: BlockNumber = 1;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn load_genesis() -> Genesis {
    let file = File::open(workspace_root().join("fixtures/genesis/execution-api.json"))
        .expect("open genesis file");
    serde_json::from_reader(BufReader::new(file)).expect("deserialize genesis file")
}

async fn setup_store() -> Store {
    let mut store = Store::new("", EngineType::InMemory).expect("MPT store");
    store
        .set_commit_threshold_for_test(ethrex_storage::DB_COMMIT_THRESHOLD)
        .expect("set production eviction threshold");
    store
        .add_initial_state(load_genesis())
        .await
        .expect("add genesis state");

    // Drive flat-KV generation to completion before any block commits, exactly as the node
    // initializer does. Journal entries written while generation is still running omit
    // past-frontier flat-KV pre-images, so an overlay built from them serves stale values
    // and the deep-reorg path refuses to run at all (issue #7001).
    store
        .generate_flatkeyvalue()
        .expect("trigger flat-KV generation");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !store
        .flatkeyvalue_fully_generated()
        .expect("read flat-KV completion marker")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "flat-KV generation did not finish within 30s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    store
}

/// Build and execute blocks `parent.number + 1 ..= up_to` on top of `parent`, returning the
/// headers in ascending order.
///
/// `timestamp_step` distinguishes forks: the EIP-4788 beacon-roots contract keys its ring
/// buffer by timestamp, so two forks built with different steps write different slots and
/// therefore reach different state roots from the same parent.
async fn extend_fork(
    store: &Store,
    blockchain: &Blockchain,
    parent: &BlockHeader,
    up_to: BlockNumber,
    timestamp_step: u64,
) -> Vec<BlockHeader> {
    let mut parent = parent.clone();
    let mut built = Vec::new();
    while parent.number < up_to {
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + timestamp_step,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let payload = create_payload(&args, store, Bytes::new()).expect("create payload");
        let block = blockchain
            .build_payload(payload)
            .expect("build payload")
            .payload;
        blockchain.add_block(block.clone()).expect("execute block");
        parent = block.header.clone();
        built.push(block.header);
    }
    built
}

fn as_canonical(headers: &[BlockHeader]) -> Vec<(BlockNumber, H256)> {
    headers.iter().map(|h| (h.number, h.hash())).collect()
}

/// Common setup for both tests: build chain A to `CHAIN_LEN`, canonicalize it with a single
/// forkchoice update, and wait for the flush. On return, block `PIVOT`'s state is on neither
/// disk (block 2's commit overwrote it) nor the layer cache (it was pruned by the commit),
/// so it is reachable only by reversing the journal.
async fn chain_a_with_evicted_pivot(
    store: &Store,
    blockchain: &Blockchain,
) -> (Vec<BlockHeader>, BlockHeader) {
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let chain_a = extend_fork(store, blockchain, &genesis_header, CHAIN_LEN, 12).await;
    let head = chain_a.last().expect("chain A non-empty").clone();

    let mut canonical = as_canonical(&chain_a);
    canonical.pop();
    store
        .forkchoice_update(canonical, head.number, head.hash(), None, None)
        .await
        .expect("canonicalize chain A");
    store
        .wait_for_persistence_idle()
        .await
        .expect("flush chain A");

    let pivot = &chain_a[(PIVOT - 1) as usize];
    assert!(
        !store.has_state_root(pivot.state_root).unwrap(),
        "precondition: the pivot's state must be evicted from disk and cache, \
         otherwise neither test exercises the journal"
    );
    (chain_a, head)
}

/// The journal entry written by the deep-reorg reconciliation commit must reverse disk back
/// to the *pivot's* state.
///
/// The reconciliation commit advances disk from the old chain's edge `D` straight to the new
/// chain's `T = pivot + 1` in one batch, folding the overlay in. Its journal entry is the
/// only way back to the pivot afterwards, so its pre-images have to be the pivot's values —
/// not the values disk happened to hold at `D` while the batch was being built. Recording
/// `D`'s values makes the entry reverse to the *old* chain's state instead, and every later
/// deep reorg through that pivot dies with `state root missing for block <pivot>`.
#[tokio::test]
async fn reconciliation_journal_entry_reverses_to_pivot_state() {
    let store = setup_store().await;
    let blockchain = Blockchain::default_with_store(store.clone());

    // Chain B is built before chain A so that chain A's commit prunes B's layers: the
    // replay below must read the pivot through the overlay, not through a stale layer.
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let block1 = extend_fork(&store, &blockchain, &genesis_header, PIVOT, 12).await;
    let pivot_header = block1.last().expect("block 1 built").clone();
    let chain_b = extend_fork(&store, &blockchain, &pivot_header, CHAIN_LEN, 13).await;
    let head_b = chain_b.last().expect("chain B non-empty").clone();

    let (_chain_a, head_a) = chain_a_with_evicted_pivot(&store, &blockchain).await;
    assert_ne!(
        head_a.hash(),
        head_b.hash(),
        "the two forks must differ or there is no reorg to apply"
    );

    // Deep reorg onto chain B: pivot = block 1, T = 2, and the first commit on the new
    // chain is the reconciliation that folds the overlay into disk.
    apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero())
        .await
        .expect("deep reorg onto chain B");
    store
        .wait_for_persistence_idle()
        .await
        .expect("flush chain B");

    // Rebuilding the overlay from the reconciliation entry alone must expose the pivot's
    // state again. This is what the next deep reorg through this pivot does, and it is the
    // step that failed before the fix.
    let t = PIVOT + 1;
    let t_hash = chain_b[0].hash();
    assert_eq!(chain_b[0].number, t, "chain B must start at T");
    store
        .install_overlay_for_reorg(t, t, |n| (n == t).then_some(t_hash))
        .expect("rebuild overlay from the reconciliation journal entry");
    assert!(
        store.has_state_root(pivot_header.state_root).unwrap(),
        "the reconciliation journal entry must reverse disk to the pivot's state; \
         pre-images taken at the old chain's edge reverse to the old chain instead"
    );
}

/// An unknown finalized block with a zero safe hash is rejected once the deep-reorg apply
/// has replayed the new head, which makes it VALID (execution-apis paris.md,
/// engine_forkchoiceUpdatedV1, point 5). The update is not applied, and the rejection
/// leaves nothing that stops the same update without that block from applying.
#[tokio::test]
async fn deep_reorg_with_unknown_finalized_block_and_zero_safe_block_is_rejected() {
    let store = setup_store().await;
    let blockchain = Blockchain::default_with_store(store.clone());

    // As in `reconciliation_journal_entry_reverses_to_pivot_state`: chain B's state is
    // reachable only through the overlay once chain A is canonical.
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let block1 = extend_fork(&store, &blockchain, &genesis_header, PIVOT, 12).await;
    let pivot_header = block1.last().expect("block 1 built").clone();
    let chain_b = extend_fork(&store, &blockchain, &pivot_header, CHAIN_LEN, 13).await;
    let head_b = chain_b.last().expect("chain B non-empty").clone();
    let (_chain_a, head_a) = chain_a_with_evicted_pivot(&store, &blockchain).await;

    let result =
        apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::random())
            .await;

    assert!(
        matches!(
            result,
            Err(InvalidForkChoice::ElementNotFound(
                ForkChoiceElement::Finalized
            ))
        ),
        "got: {result:?}"
    );
    assert_eq!(store.get_latest_block_header().hash(), head_a.hash());
    assert_eq!(
        store.get_canonical_block_hash_sync(CHAIN_LEN).unwrap(),
        Some(head_a.hash())
    );

    apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero())
        .await
        .expect("deep reorg onto chain B");
    assert_eq!(store.get_latest_block_header().hash(), head_b.hash());
    assert!(store.has_state_root(head_b.state_root).unwrap());
}

/// A forkchoice update onto an already-canonical head whose state was evicted must make that
/// head's state readable again.
///
/// There is no side chain to replay in this case, so the overlay install *is* the whole fix:
/// it has to expose head's own post-state. Building it one block lower leaves head's state
/// unreachable, every payload built on head is stashed as ACCEPTED, and the node bounces
/// through a second deep reorg on the next forkchoice update.
#[tokio::test]
async fn canonical_head_with_evicted_state_becomes_readable() {
    let store = setup_store().await;
    let blockchain = Blockchain::default_with_store(store.clone());

    let (chain_a, _head_a) = chain_a_with_evicted_pivot(&store, &blockchain).await;
    let pivot_header = chain_a[(PIVOT - 1) as usize].clone();

    apply_fork_choice_with_deep_reorg(&blockchain, pivot_header.hash(), H256::zero(), H256::zero())
        .await
        .expect("forkchoice update onto the canonical, state-evicted head");

    assert!(
        store.has_state_root(pivot_header.state_root).unwrap(),
        "the deep-reorg apply must expose the canonical head's own post-state, \
         not its parent's"
    );
}

/// A deep reorg onto a branch whose blocks this node holds only in part, a body missing
/// on the way to the head, is missing data: the forkchoice update must come back as
/// `MissingBodies` naming the block (answered SYNCING, the bodies fetched from peers), not
/// `UnlinkedHead`, which main answered INVALID (telling the consensus client to drop a
/// branch that may be valid) and which is about missing headers, not bodies. The aborted
/// replay must also leave the store as it was: chain A is
/// still canonical and its head's state still readable. Once the body is stored, the
/// retry replays the branch.
#[tokio::test]
async fn deep_reorg_onto_a_branch_with_a_missing_body_is_syncing() {
    use ethrex_blockchain::error::InvalidForkChoice;

    // Chain B, built on a store of its own from the same genesis and block 1.
    let builder = setup_store().await;
    let builder_chain = Blockchain::default_with_store(builder.clone());
    let genesis_header = builder.get_block_header(0).unwrap().unwrap();
    let block1 = extend_fork(&builder, &builder_chain, &genesis_header, PIVOT, 12).await;
    let chain_b = extend_fork(&builder, &builder_chain, &block1[0], PIVOT + 4, 13).await;

    let store = setup_store().await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let (chain_a, head_a) = chain_a_with_evicted_pivot(&store, &blockchain).await;
    assert_eq!(
        chain_a[(PIVOT - 1) as usize].hash(),
        block1[0].hash(),
        "both stores must share block 1"
    );

    // Every chain-B block is known, but the second one's body is not.
    for (index, header) in chain_b.iter().enumerate() {
        if index == 1 {
            store
                .add_block_header(header.hash(), header.clone())
                .await
                .expect("store the header only");
        } else {
            let block = builder
                .get_block_by_hash(header.hash())
                .await
                .unwrap()
                .expect("builder holds the block");
            store.add_block(block).await.expect("store the block");
        }
    }
    let head_b = chain_b.last().unwrap();

    let result =
        apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero())
            .await;
    let missing = vec![chain_b[1].hash()];
    assert!(
        matches!(&result, Err(InvalidForkChoice::MissingBodies(hashes)) if *hashes == missing),
        "a missing body must be answered as missing data, naming it, got {result:?}"
    );
    assert_eq!(
        store.get_canonical_block_hash(head_a.number).await.unwrap(),
        Some(head_a.hash()),
        "chain A stays canonical"
    );
    assert!(
        store.has_state_root(head_a.state_root).unwrap(),
        "the aborted replay leaves chain A's head state readable"
    );

    // Once the body is fetched (the Engine API asks peers for it), the consensus client's
    // retry replays the branch.
    let body = builder
        .get_block_body_by_hash(chain_b[1].hash())
        .await
        .unwrap()
        .expect("builder holds the body");
    store
        .add_block_body(chain_b[1].hash(), body)
        .await
        .expect("store the fetched body");
    let head =
        apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero())
            .await
            .expect("the retry replays chain B");
    assert_eq!(head.hash(), head_b.hash());
    assert_eq!(
        store.get_canonical_block_hash(head_b.number).await.unwrap(),
        Some(head_b.hash()),
        "chain B is canonical"
    );
}

/// An execution-witness request that is executing a block holds deep reorgs off
/// (`Blockchain::try_hold_off_deep_reorgs`). A deep reorg that needs the journal overlay
/// waits for it only briefly: while the hold lives it is deferred, in bounded time,
/// leaving chain A canonical with its state readable; once the hold is dropped, the
/// retry applies the reorg.
#[tokio::test]
async fn deep_reorg_waits_out_a_witness_execution_only_briefly() {
    use ethrex_blockchain::error::InvalidForkChoice;

    let builder = setup_store().await;
    let builder_chain = Blockchain::default_with_store(builder.clone());
    let genesis_header = builder.get_block_header(0).unwrap().unwrap();
    let block1 = extend_fork(&builder, &builder_chain, &genesis_header, PIVOT, 12).await;
    let chain_b = extend_fork(&builder, &builder_chain, &block1[0], PIVOT + 4, 13).await;

    let store = setup_store().await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let (_chain_a, head_a) = chain_a_with_evicted_pivot(&store, &blockchain).await;
    for header in &chain_b {
        let block = builder
            .get_block_by_hash(header.hash())
            .await
            .unwrap()
            .expect("builder holds the block");
        store.add_block(block).await.expect("store the block");
    }
    let head_b = chain_b.last().unwrap();

    let hold = blockchain
        .try_hold_off_deep_reorgs()
        .expect("no reorg is in flight");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero()),
    )
    .await
    .expect("the reorg does not wait for the witness request to finish");
    assert!(
        matches!(result, Err(InvalidForkChoice::ReorgDeferred)),
        "got {result:?}"
    );
    assert!(!blockchain.is_reorg_in_progress(), "the pass has ended");
    assert_eq!(
        store.get_canonical_block_hash(head_a.number).await.unwrap(),
        Some(head_a.hash()),
        "chain A stays canonical"
    );
    assert!(store.has_state_root(head_a.state_root).unwrap());
    drop(hold);

    let head =
        apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero())
            .await
            .expect("with the hold dropped the reorg applies");
    assert_eq!(head.hash(), head_b.hash());
}

/// `engine_forkchoiceUpdatedV3` to `head` through the RPC handler; the payload status.
async fn forkchoice_updated(context: &ethrex_rpc::RpcApiContext, head: H256) -> serde_json::Value {
    try_forkchoice_updated(context, head)
        .await
        .expect("forkchoiceUpdated returns a response")
}

async fn try_forkchoice_updated(
    context: &ethrex_rpc::RpcApiContext,
    head: H256,
) -> Result<serde_json::Value, ethrex_rpc::utils::RpcErr> {
    use ethrex_rpc::RpcHandler;
    let request: ethrex_rpc::utils::RpcRequest = serde_json::from_value(serde_json::json!({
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
    .expect("valid forkchoice request");
    ethrex_rpc::engine::fork_choice::ForkChoiceUpdatedV3::call(&request, context.clone())
        .await
        .map(|response| response["payloadStatus"].clone())
}

/// The head the sync manager was last asked to sync toward (zero if none).
fn sync_target(context: &ethrex_rpc::RpcApiContext) -> H256 {
    context
        .syncer
        .as_ref()
        .expect("a sync manager")
        .get_last_fcu_head()
}

/// Chain A canonical on `store` (with its pivot's state evicted), and chain B, a longer
/// branch off block 1, known to `store` but for the body of its second block when
/// `missing_body`. Returns chain A's head, chain B's headers and the builder store.
async fn chain_b_on_a_store_with_chain_a(
    store: &Store,
    missing_body: bool,
) -> (BlockHeader, Vec<BlockHeader>, Store) {
    let builder = setup_store().await;
    let builder_chain = Blockchain::default_with_store(builder.clone());
    let genesis_header = builder.get_block_header(0).unwrap().unwrap();
    let block1 = extend_fork(&builder, &builder_chain, &genesis_header, PIVOT, 12).await;
    let chain_b = extend_fork(&builder, &builder_chain, &block1[0], PIVOT + 4, 13).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let (_, head_a) = chain_a_with_evicted_pivot(store, &blockchain).await;
    for (index, header) in chain_b.iter().enumerate() {
        if missing_body && index == 1 {
            store
                .add_block_header(header.hash(), header.clone())
                .await
                .expect("store the header only");
        } else {
            let block = builder
                .get_block_by_hash(header.hash())
                .await
                .unwrap()
                .expect("builder holds the block");
            store.add_block(block).await.expect("store the block");
        }
    }
    (head_a, chain_b, builder)
}

/// Through the Engine API, a deep reorg deferred by an execution-witness request answers
/// SYNCING without starting a sync: no data is missing, and a sync cycle toward a head
/// whose branch point only the journal can reach would escalate to snap sync. The retry
/// after the request ends applies the reorg.
#[tokio::test]
async fn a_deferred_deep_reorg_answers_syncing_without_starting_a_sync() {
    let store = setup_store().await;
    let (_head_a, chain_b, _builder) = chain_b_on_a_store_with_chain_a(&store, false).await;
    let head_b = chain_b.last().unwrap();
    let context = ethrex_rpc::test_utils::default_context_with_storage(store.clone()).await;

    let hold = context
        .blockchain
        .try_hold_off_deep_reorgs()
        .expect("no reorg is in flight");
    let status = forkchoice_updated(&context, head_b.hash()).await;
    assert_eq!(status["status"], "SYNCING", "{status}");
    assert_eq!(sync_target(&context), H256::zero(), "no sync was started");
    drop(hold);

    let status = forkchoice_updated(&context, head_b.hash()).await;
    assert_eq!(status["status"], "VALID", "{status}");
}

/// Waits for the running body fetch, if any, to end.
async fn wait_for_body_fetch(syncer: &ethrex_p2p::sync_manager::SyncManager) {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while syncer.is_fetching_block_bodies() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the fetch ends");
}

/// Through the Engine API, a deep reorg missing a side-chain body answers SYNCING and
/// fetches the body from peers. A fetch that fails (here no peer is connected) never
/// starts a sync: a sync cycle could not get the body either, and by the time the fetch
/// ends a later update may have chosen another head. The next update
/// that still needs the body fetches it again, whether for the same head or a later
/// one on the branch.
#[tokio::test]
async fn a_failed_body_fetch_never_starts_a_sync_and_the_next_update_fetches_again() {
    let store = setup_store().await;
    let (head_a, chain_b, _builder) = chain_b_on_a_store_with_chain_a(&store, true).await;
    let head_b = chain_b.last().unwrap();
    let earlier = &chain_b[chain_b.len() - 2];
    let context = ethrex_rpc::test_utils::default_context_with_storage(store.clone()).await;
    let syncer = context.syncer.clone().expect("a sync manager");

    let status = forkchoice_updated(&context, earlier.hash()).await;
    assert_eq!(status["status"], "SYNCING", "{status}");
    assert_eq!(syncer.body_fetches_started(), 1);
    wait_for_body_fetch(&syncer).await;
    assert_eq!(
        sync_target(&context),
        H256::zero(),
        "the failed fetch started no sync"
    );

    let status = forkchoice_updated(&context, head_a.hash()).await;
    assert_eq!(status["status"], "VALID", "{status}");
    assert_eq!(sync_target(&context), H256::zero(), "no sync was started");

    for (round, head) in [earlier, head_b].into_iter().enumerate() {
        let status = forkchoice_updated(&context, head.hash()).await;
        assert_eq!(status["status"], "SYNCING", "{status}");
        assert_eq!(
            syncer.body_fetches_started(),
            2 + round as u64,
            "fetched again"
        );
        wait_for_body_fetch(&syncer).await;
        assert_eq!(sync_target(&context), H256::zero(), "still no sync");
    }
}

/// A branch off block 1 whose third block claims a wrong state root. With `chain_a`, chain A is
/// canonical on `store`, so that only a deep reorg gets there; without, block 1 is its head.
/// `stashed` says whether the branch came as payloads that were accepted without being executed.
/// Returns its blocks.
async fn bad_branch_off_block_1(
    store: &Store,
    chain_a: bool,
    stashed: bool,
) -> Vec<ethrex_common::types::Block> {
    let builder = setup_store().await;
    let builder_chain = Blockchain::default_with_store(builder.clone());
    let genesis_header = builder.get_block_header(0).unwrap().unwrap();
    let block1 = extend_fork(&builder, &builder_chain, &genesis_header, PIVOT, 12).await;
    let good = extend_fork(&builder, &builder_chain, &block1[0], PIVOT + 5, 13).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    if chain_a {
        chain_a_with_evicted_pivot(store, &blockchain).await;
    } else {
        extend_fork(store, &blockchain, &genesis_header, PIVOT, 12).await;
        apply_fork_choice_with_deep_reorg(
            &blockchain,
            block1[0].hash(),
            H256::zero(),
            H256::zero(),
        )
        .await
        .expect("block 1 becomes the head");
    }

    let mut branch: Vec<ethrex_common::types::Block> = Vec::new();
    for (index, header) in good.iter().enumerate() {
        let block = builder.get_block_by_hash(header.hash()).await.unwrap();
        let mut block = block.expect("builder holds the block");
        // A new header, as this one remembers its hash.
        let mut fields = BlockHeader {
            hash: Default::default(),
            ..block.header.clone()
        };
        if index == 2 {
            fields.state_root = H256::repeat_byte(0xba);
        }
        if let Some(parent) = branch.last() {
            fields.parent_hash = parent.hash();
        }
        block.header = fields;
        branch.push(block);
    }
    for block in &branch {
        if stashed {
            store.stash_accepted_block(block.clone()).await.unwrap();
        } else {
            store.add_block(block.clone()).await.unwrap();
        }
    }
    branch
}

/// A branch whose replay proves one of its blocks invalid is recorded as `engine_newPayload`
/// would have: that block and all after it, with the last valid one. The next update to it is
/// answered from the record, without another reorg.
#[tokio::test]
async fn an_invalid_block_found_by_a_deep_reorg_is_recorded_with_its_descendants() {
    an_invalid_block_is_recorded_with_its_descendants(true).await;
}

/// The same where the branch starts at the head and is replayed directly.
#[tokio::test]
async fn an_invalid_block_found_by_a_direct_replay_is_recorded_with_its_descendants() {
    an_invalid_block_is_recorded_with_its_descendants(false).await;
}

async fn an_invalid_block_is_recorded_with_its_descendants(deep: bool) {
    let store = setup_store().await;
    let branch = bad_branch_off_block_1(&store, deep, true).await;
    let head_a = store.get_latest_block_header().hash();
    let context = ethrex_rpc::test_utils::default_context_with_storage(store.clone()).await;
    let latest_valid = branch[1].hash();
    let head = branch.last().unwrap().hash();

    let status = forkchoice_updated(&context, head).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    assert_eq!(status["latestValidHash"], format!("{latest_valid:#x}"));
    for (index, block) in branch.iter().enumerate() {
        let expected = (index >= 2).then_some(latest_valid);
        let recorded = store.get_latest_valid_ancestor(block.hash()).await.unwrap();
        assert_eq!(recorded, expected, "block {index} of the branch");
    }
    let bad: Vec<_> = store.get_bad_blocks().await.unwrap();
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].hash(), branch[2].hash());

    // Known without the bodies, so not from another replay.
    let _reorg = context.blockchain.enter_reorg().expect("no reorg runs");
    let status = forkchoice_updated(&context, head).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    assert_eq!(status["latestValidHash"], format!("{latest_valid:#x}"));
    assert_eq!(store.get_latest_block_header().hash(), head_a);
}

/// The record rejects a branch for good, so it is only made for blocks that this node never
/// executed. If one that it holds as executed fails, the fault can be its own.
#[tokio::test]
async fn a_block_held_as_executed_is_not_recorded_as_invalid_by_a_reorg() {
    let store = setup_store().await;
    let branch = bad_branch_off_block_1(&store, true, false).await;
    let context = ethrex_rpc::test_utils::default_context_with_storage(store.clone()).await;

    let status = forkchoice_updated(&context, branch.last().unwrap().hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    for block in &branch {
        let recorded = store.get_latest_valid_ancestor(block.hash()).await.unwrap();
        assert_eq!(recorded, None);
    }
    assert!(store.get_bad_blocks().await.unwrap().is_empty());
}

/// A stored header that is not the one its key says makes valid blocks fail, the one that has it as well as
/// those after it. That is a fault of this node, and no reason to reject the branch for good.
#[tokio::test]
async fn a_damaged_stored_header_does_not_make_a_branch_invalid() {
    // The bad block itself, a valid one before it, the block that the branch leaves from, and one before
    // that. Only the damaged one after the bad block says nothing about it.
    for damaged in ["bad", "valid", "pivot", "genesis", "last"] {
        let store = setup_store().await;
        let branch = bad_branch_off_block_1(&store, true, true).await;
        let mut header = match damaged {
            "bad" => branch[2].header.clone(),
            "valid" => branch[0].header.clone(),
            "pivot" => store.get_block_header(1).unwrap().unwrap(),
            "genesis" => store.get_block_header(0).unwrap().unwrap(),
            _ => branch[4].header.clone(),
        };
        let key = header.hash();
        header.extra_data = b"damaged".as_slice().into();
        // It still says that this is its hash, so it is stored there, and not kept in memory.
        store.add_block_headers(vec![header]).await.unwrap();
        let stored = store.get_block_header_by_hash(key).unwrap().unwrap();
        assert_eq!(
            (stored.hash(), &stored.extra_data[..]),
            (key, &b"damaged"[..])
        );
        let context = ethrex_rpc::test_utils::default_context_with_storage(store.clone()).await;

        let response = try_forkchoice_updated(&context, branch.last().unwrap().hash()).await;
        for (index, block) in branch.iter().enumerate() {
            let recorded = store.get_latest_valid_ancestor(block.hash()).await.unwrap();
            let proven = damaged == "last" && (2..4).contains(&index);
            assert_eq!(
                recorded,
                proven.then(|| branch[1].hash()),
                "{damaged}: block {index}"
            );
        }
        let bad = store.get_bad_blocks().await.unwrap();
        assert_eq!(bad.len(), usize::from(damaged == "last"), "{damaged}");
        match response {
            Ok(status) => assert_eq!((damaged, &status["status"]), ("last", &"INVALID".into())),
            Err(error) => assert_ne!(damaged, "last", "{error:?}"),
        }
    }
}
