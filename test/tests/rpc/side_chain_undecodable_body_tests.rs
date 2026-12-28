//! Forkchoice updates to a side chain with a block whose header commits to a transaction that
//! does not decode, by a node that holds only the headers of that chain.
//!
//! The first update answers SYNCING and fetches the bodies. That finds the block invalid, so
//! the next update SHALL answer INVALID with the last block before it as latest valid one, and
//! SHALL NOT fetch anything again.

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    H160, H256,
    constants::EMPTY_WITHDRAWALS_HASH,
    types::{
        Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, Withdrawal,
    },
};
use ethrex_p2p::{
    peer_handler::PeerHandler,
    scripted_peer::{connect, encoded_body, handler, transactions_root},
    sync::{BackfillConfig, HistoryChain, SyncMode},
    sync_manager::SyncManager,
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::{
    RpcHandler,
    engine::fork_choice::ForkChoiceUpdatedV3,
    test_utils::{TestContext, default_context_with_storage},
    utils::RpcRequest,
};
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::File,
    io::BufReader,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// The hashes in each request for block bodies a peer got.
type Requests = Arc<Mutex<Vec<Vec<H256>>>>;

/// A node on a canonical chain, and a side chain off its first block that it holds the headers
/// of: `valid` blocks, an undecodable one, and two more on top.
struct SideChain {
    context: TestContext,
    syncer: Arc<SyncManager>,
    peers: PeerHandler,
    canonical_head: H256,
    valid: Vec<Block>,
    invalid: Vec<BlockHeader>,
    bodies: HashMap<H256, Vec<u8>>,
}

impl SideChain {
    async fn new(mut store: Store, canonical_len: usize, valid_len: usize) -> Self {
        let genesis = genesis();
        store.add_initial_state(genesis.clone()).await.unwrap();
        let node = Blockchain::default_with_store(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let canonical = extend(&node, &genesis_header, canonical_len, 12);
        let head = canonical.last().unwrap().hash();
        apply_fork_choice(&store, head, H256::zero(), H256::zero(), None)
            .await
            .expect("the canonical chain");
        store.wait_for_persistence_idle().await.unwrap();

        let mut other_store = Store::new("", EngineType::InMemory).unwrap();
        other_store.add_initial_state(genesis).await.unwrap();
        let other = Blockchain::default_with_store(other_store);
        let shared = extend(&other, &genesis_header, 1, 12);
        assert_eq!(shared[0].hash(), canonical[0].hash());
        let valid = extend(&other, &shared[0].header, valid_len, 13);
        let mut bodies: HashMap<H256, Vec<u8>> = valid
            .iter()
            .map(|block| (block.hash(), block.body.encode_to_vec()))
            .collect();

        let mut parent = valid.last().unwrap_or(&shared[0]).header.clone();
        let mut invalid = Vec::new();
        for transactions in [vec![vec![0x05, 0xc0]], vec![], vec![]] {
            let header = BlockHeader {
                parent_hash: parent.hash(),
                number: parent.number + 1,
                timestamp: parent.timestamp + 13,
                transactions_root: transactions_root(&transactions),
                withdrawals_root: Some(*EMPTY_WITHDRAWALS_HASH),
                hash: Default::default(),
                ..parent
            };
            bodies.insert(header.hash(), encoded_body(&transactions));
            invalid.push(header.clone());
            parent = header;
        }
        for header in valid.iter().map(|block| &block.header).chain(&invalid) {
            let header = header.clone();
            store.add_block_header(header.hash(), header).await.unwrap();
        }

        let mut context = default_context_with_storage(store.clone()).await;
        let peers = handler(&store);
        let syncer = SyncManager::new(
            peers.clone(),
            &SyncMode::Full,
            CancellationToken::new(),
            context.blockchain.clone(),
            store,
            ".".into(),
            BackfillConfig {
                mode: HistoryChain::Off,
                tx_index_horizon: 0,
            },
            TaskTracker::new(),
        );
        let syncer = Arc::new(syncer.await);
        context.syncer = Some(syncer.clone());
        Self {
            context,
            syncer,
            peers,
            canonical_head: head,
            valid,
            invalid,
            bodies,
        }
    }

    /// Connects a peer that serves the side chain. It leaves the body of `skipped` out of its
    /// first `times` answers.
    async fn connect_peer(&self, skipped: H256, times: usize) -> Requests {
        let requests = Requests::default();
        let recorded = requests.clone();
        let bodies = self.bodies.clone();
        let serve = move |hashes: &[H256]| {
            let mut requests = recorded.lock().unwrap();
            let skipped = (requests.len() < times).then_some(skipped);
            requests.push(hashes.to_vec());
            let served = hashes.iter().filter(|hash| Some(**hash) != skipped);
            served.map(|hash| bodies[hash].clone()).collect()
        };
        connect(&self.peers, &self.context.storage, 1, vec![], serve).await;
        requests
    }

    /// The hashes the first update misses the bodies of.
    fn hashes(&self) -> Vec<H256> {
        let valid = self.valid.iter().map(Block::hash);
        valid
            .chain(self.invalid.iter().map(BlockHeader::hash))
            .collect()
    }

    fn last_valid(&self) -> H256 {
        self.invalid[0].parent_hash
    }

    /// The latest valid ancestors recorded for the blocks from the undecodable one on.
    async fn recorded_ancestors(&self) -> Vec<H256> {
        let mut recorded = Vec::new();
        for header in &self.invalid {
            let storage = &self.context.storage;
            recorded.extend(
                storage
                    .get_latest_valid_ancestor(header.hash())
                    .await
                    .unwrap(),
            );
        }
        recorded
    }

    fn head(&self) -> H256 {
        self.invalid[2].hash()
    }

    /// Sends a forkchoice update to `head`, and waits for the fetch it may start to end.
    async fn update(&self, head: H256) -> Value {
        let state = json!({
            "headBlockHash": format!("{head:#x}"),
            "safeBlockHash": format!("{:#x}", H256::zero()),
            "finalizedBlockHash": format!("{:#x}", H256::zero()),
        });
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "engine_forkchoiceUpdatedV3",
            "params": [state, null],
        }))
        .unwrap();
        let response = ForkChoiceUpdatedV3::call(&request, self.context.clone()).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            while self.syncer.is_fetching_block_bodies() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the fetch ends");
        response.expect("an answer")["payloadStatus"].clone()
    }

    async fn assert_syncing(&self, head: H256) {
        let status = self.update(head).await;
        assert_eq!(status["status"], "SYNCING", "{status}");
    }

    /// Checks that an update to any block from the undecodable one on answers INVALID, with the
    /// last block before it, and leaves the canonical chain alone. So does one to a later head
    /// whose parent no update was about.
    async fn assert_invalid(&self) {
        let last_valid = self.last_valid();
        let later = [1, 2].map(|distance| {
            let head = &self.invalid[2];
            (head.number + distance, head.timestamp + 13 * distance)
        });
        let mut parent_hash = self.head();
        for (number, timestamp) in later {
            let header = BlockHeader {
                parent_hash,
                number,
                timestamp,
                hash: Default::default(),
                ..self.invalid[2].clone()
            };
            parent_hash = header.hash();
            let storage = &self.context.storage;
            storage.add_block_header(parent_hash, header).await.unwrap();
        }
        let heads = self.invalid.iter().rev().map(BlockHeader::hash);
        for head in heads.chain([parent_hash]) {
            let status = self.update(head).await;
            assert_eq!(status["status"], "INVALID", "{status}");
            assert_eq!(status["latestValidHash"], format!("{last_valid:#x}"));
        }
        let storage = &self.context.storage;
        let head = storage.get_latest_canonical_block_hash().await.unwrap();
        assert_eq!(head, Some(self.canonical_head));
    }
}

fn genesis() -> Genesis {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/genesis/execution-api.json");
    serde_json::from_reader(BufReader::new(File::open(path).unwrap())).unwrap()
}

/// Builds and executes `count` blocks after block `parent`, `timestamp_step` seconds apart.
/// The step tells branches apart, and a withdrawal the bodies of one branch.
fn extend(
    blockchain: &Blockchain,
    parent: &BlockHeader,
    count: usize,
    timestamp_step: u64,
) -> Vec<Block> {
    let mut parent = parent.clone();
    let mut blocks = Vec::new();
    for _ in 0..count {
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + timestamp_step,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(vec![Withdrawal {
                index: parent.number,
                validator_index: 0,
                address: H160::from_low_u64_be(0x1000),
                amount: 1,
            }]),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let payload = create_payload(&args, blockchain.store(), Bytes::new()).unwrap();
        let block = blockchain.build_payload(payload).unwrap().payload;
        blockchain.add_block(block.clone()).unwrap();
        parent = block.header.clone();
        blocks.push(block);
    }
    blocks
}

fn in_memory() -> Store {
    Store::new("", EngineType::InMemory).unwrap()
}

/// The block before the undecodable one is canonical, so the verdict is known as soon as the
/// body arrives.
#[tokio::test]
async fn the_second_update_is_invalid_when_the_parent_is_canonical() {
    let chain = SideChain::new(in_memory(), 3, 0).await;
    let requests = chain.connect_peer(H256::zero(), 0).await;
    chain.assert_syncing(chain.head()).await;
    assert_eq!(chain.recorded_ancestors().await, [chain.last_valid(); 3]);
    chain.assert_invalid().await;
    assert_eq!(chain.syncer.body_fetches_started(), 1);
    assert_eq!(*requests.lock().unwrap(), [chain.hashes()]);
}

/// The same holds when that block is valid but not canonical, as `engine_newPayload` leaves it.
#[tokio::test]
async fn the_second_update_is_invalid_when_the_parent_was_executed() {
    let chain = SideChain::new(in_memory(), 3, 2).await;
    for block in &chain.valid {
        chain.context.blockchain.add_block(block.clone()).unwrap();
    }
    let requests = chain.connect_peer(H256::zero(), 0).await;
    chain.assert_syncing(chain.head()).await;
    assert_eq!(chain.recorded_ancestors().await, [chain.last_valid(); 3]);
    chain.assert_invalid().await;
    assert_eq!(chain.syncer.body_fetches_started(), 1);
    assert_eq!(*requests.lock().unwrap(), [chain.hashes()[2..].to_vec()]);
}

/// Blocks before the undecodable one may be invalid themselves until executed. The second
/// update SHALL execute them and then answer, and they SHALL stay valid.
#[tokio::test]
async fn the_second_update_executes_the_blocks_before_the_undecodable_one() {
    let chain = SideChain::new(in_memory(), 3, 2).await;
    let requests = chain.connect_peer(H256::zero(), 0).await;
    chain.assert_syncing(chain.head()).await;
    assert!(chain.recorded_ancestors().await.is_empty());
    let status = chain.update(chain.head()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    // No later update has to execute them again.
    assert_eq!(chain.recorded_ancestors().await, [chain.last_valid(); 3]);
    chain.assert_invalid().await;
    assert_eq!(chain.syncer.body_fetches_started(), 1);
    assert_eq!(*requests.lock().unwrap(), [chain.hashes()]);

    let status = chain.update(chain.last_valid()).await;
    assert_eq!(status["status"], "VALID", "{status}");
    assert_eq!(chain.syncer.body_fetches_started(), 1);
}

/// A block before the undecodable one that fails validation is the first invalid one.
#[tokio::test]
async fn a_block_failing_validation_before_the_undecodable_one_is_the_first_invalid_one() {
    let mut chain = SideChain::new(in_memory(), 3, 2).await;
    // A body the header commits to, for a block with a wrong state root.
    let mut parent = chain.valid[0].header.clone();
    let mut headers = Vec::new();
    for header in std::iter::once(&chain.valid[1].header).chain(&chain.invalid) {
        let state_root = match headers.is_empty() {
            true => H256::repeat_byte(0xba),
            false => header.state_root,
        };
        let child = BlockHeader {
            parent_hash: parent.hash(),
            state_root,
            hash: Default::default(),
            ..header.clone()
        };
        let body = chain.bodies[&header.hash()].clone();
        chain.bodies.insert(child.hash(), body);
        let storage = &chain.context.storage;
        let stored = storage.add_block_header(child.hash(), child.clone()).await;
        stored.unwrap();
        headers.push(child.clone());
        parent = child;
    }
    chain.connect_peer(H256::zero(), 0).await;
    let head = parent.hash();
    chain.assert_syncing(head).await;
    for _ in 0..2 {
        let status = chain.update(head).await;
        assert_eq!(status["status"], "INVALID", "{status}");
        let last_valid = chain.valid[0].hash();
        assert_eq!(status["latestValidHash"], format!("{last_valid:#x}"));
    }
    assert_eq!(chain.syncer.body_fetches_started(), 1);
}

/// A peer may lack the body of a block before the undecodable one. The same fetch SHALL ask
/// for it, and for nothing after it.
#[tokio::test]
async fn a_body_skipped_before_the_undecodable_one_is_fetched_too() {
    let chain = SideChain::new(in_memory(), 3, 2).await;
    let skipped = chain.hashes()[1];
    let requests = chain.connect_peer(skipped, 1).await;
    chain.assert_syncing(chain.head()).await;
    chain.assert_invalid().await;
    assert_eq!(chain.syncer.body_fetches_started(), 1);
    let expected = [chain.hashes(), vec![skipped]];
    assert_eq!(*requests.lock().unwrap(), expected);
}

/// While no peer serves such a body, the latest valid block is unknown. Updates SHALL go on
/// answering SYNCING and asking for that body, but not for the undecodable one.
#[tokio::test]
async fn nothing_is_invalid_while_a_body_before_the_undecodable_one_is_missing() {
    let chain = SideChain::new(in_memory(), 3, 2).await;
    let missing = chain.hashes()[1];
    let requests = chain.connect_peer(missing, usize::MAX).await;
    chain.assert_syncing(chain.head()).await;
    chain.assert_syncing(chain.head()).await;
    assert!(chain.recorded_ancestors().await.is_empty());
    assert_eq!(chain.syncer.body_fetches_started(), 2);
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0], chain.hashes());
    assert!(requests.len() > 2);
    assert!(requests[1..].iter().all(|hashes| *hashes == [missing]));
}

/// The state of the branch point can be so old that only the journal reaches it.
#[cfg(feature = "rocksdb")]
#[tokio::test]
async fn the_second_update_is_invalid_when_only_the_journal_reaches_the_branch_point() {
    for valid in [0, 2] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(dir.path(), EngineType::RocksDB).unwrap();
        store.add_initial_state(genesis()).await.unwrap();
        generate_flat_state(&store).await;
        // Past `DB_COMMIT_THRESHOLD`, so the first block's state is on disk no more.
        let chain = SideChain::new(store, 130, valid).await;
        let storage = &chain.context.storage;
        let branch_point = storage.get_block_header(1).unwrap().unwrap();
        assert!(!storage.has_state_root(branch_point.state_root).unwrap());

        let requests = chain.connect_peer(H256::zero(), 0).await;
        chain.assert_syncing(chain.head()).await;
        chain.assert_invalid().await;
        assert_eq!(chain.syncer.body_fetches_started(), 1);
        assert_eq!(*requests.lock().unwrap(), [chain.hashes()]);
        if valid == 0 {
            // Nothing had to be executed, so the canonical chain's state was left in place.
            let head = storage.get_latest_block_header();
            assert!(storage.has_state_root(head.state_root).unwrap());
        }
    }
}

/// Journal entries written while the flat state is still being generated are incomplete, and
/// the node refuses to replay a branch from them.
#[cfg(feature = "rocksdb")]
async fn generate_flat_state(store: &Store) {
    store.generate_flatkeyvalue().unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !store.flatkeyvalue_fully_generated().unwrap() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the flat state is generated");
}
