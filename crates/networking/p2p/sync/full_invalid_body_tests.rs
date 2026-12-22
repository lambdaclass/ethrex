//! Full sync of a chain with a block whose header commits to a transaction that does not
//! decode. The block is invalid, and so is every block on top of it: the cycle SHALL record
//! that up to the sync head, with the block's parent as latest valid ancestor, and end at once.

use super::*;
use crate::{
    peer_table::PeerTableServerProtocol as _,
    scripted_peer::{connect, decodable, encoded_body, handler, transactions_root, undecodable},
};
use ethrex_common::{
    constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH, EMPTY_WITHDRAWALS_HASH},
    types::{BlockBody, ChainConfig, ELASTICITY_MULTIPLIER, Genesis, calculate_base_fee_per_gas},
};

use ethrex_storage::EngineType;
use std::{collections::HashMap, sync::Mutex};

/// A cycle that asks again for a body it was served would take the retry backoff, seconds.
const PROMPT: Duration = Duration::from_secs(2);

/// A chain on a genesis that activates Shanghai, and what a peer serves of it.
struct Chain {
    store: Store,
    genesis: BlockHeader,
    headers: Vec<BlockHeader>,
    /// Encoded bodies by block hash.
    bodies: HashMap<H256, Vec<u8>>,
}

impl Chain {
    async fn new() -> Self {
        let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis = Genesis {
            config: ChainConfig {
                chain_id: 1,
                london_block: Some(0),
                terminal_total_difficulty: Some(0),
                terminal_total_difficulty_passed: true,
                shanghai_time: Some(0),
                ..Default::default()
            },
            gas_limit: 30_000_000,
            ..Default::default()
        };
        store.add_initial_state(genesis).await.expect("genesis");
        let genesis = store.get_block_header(0).unwrap().expect("genesis");
        Self {
            store,
            genesis,
            headers: vec![],
            bodies: HashMap::new(),
        }
    }

    /// Appends a block with the given transactions, each as the trie holds it. It is valid if
    /// it has none.
    fn push(&mut self, transactions: &[Vec<u8>]) -> H256 {
        self.push_with(transactions, |_| {})
    }

    fn push_with(&mut self, transactions: &[Vec<u8>], edit: impl FnOnce(&mut BlockHeader)) -> H256 {
        let parent = self.headers.last().unwrap_or(&self.genesis);
        let mut header = BlockHeader {
            parent_hash: parent.hash(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            state_root: self.genesis.state_root,
            transactions_root: transactions_root(transactions),
            receipts_root: *EMPTY_TRIE_HASH,
            number: parent.number + 1,
            gas_limit: parent.gas_limit,
            timestamp: parent.timestamp + 12,
            base_fee_per_gas: calculate_base_fee_per_gas(
                parent.gas_limit,
                parent.gas_limit,
                parent.gas_used,
                parent.base_fee_per_gas.expect("after London"),
                ELASTICITY_MULTIPLIER,
            ),
            withdrawals_root: Some(*EMPTY_WITHDRAWALS_HASH),
            ..Default::default()
        };
        edit(&mut header);
        let hash = header.hash();
        self.headers.push(header);
        self.bodies.insert(hash, encoded_body(transactions));
        hash
    }

    /// Appends a block that decodes but fails validation.
    fn push_failing(&mut self) -> H256 {
        self.push_with(&[], |header| header.receipts_root = H256::repeat_byte(0xba))
    }

    /// Moves the last `count` blocks from what the peer serves to the blocks received from the
    /// consensus client.
    fn receive_last(&mut self, count: usize) {
        for header in self.headers.split_off(self.headers.len() - count) {
            self.bodies.remove(&header.hash());
            let block = Block::new(header, BlockBody::empty());
            self.store.add_pending_block(block).expect("pending");
        }
    }

    /// Connects a peer that serves the chain, except the bodies of `missing`. Returns the
    /// numbers of the blocks each of its answers held a body of.
    async fn connect(&self, peers: &PeerHandler, seed: u8, missing: &[H256]) -> Answers {
        let numbers: HashMap<H256, u64> = self
            .headers
            .iter()
            .map(|header| (header.hash(), header.number))
            .collect();
        let mut bodies = self.bodies.clone();
        bodies.retain(|hash, _| !missing.contains(hash));
        let answers = Answers::default();
        let recorded = answers.clone();
        let serve = move |hashes: &[H256]| {
            let served: Vec<&H256> = hashes.iter().filter(|h| bodies.contains_key(h)).collect();
            let answer = served.iter().map(|hash| numbers[hash]).collect();
            recorded.0.lock().unwrap().push(answer);
            served.iter().map(|hash| bodies[hash].clone()).collect()
        };
        connect(peers, &self.store, seed, self.headers.clone(), serve).await;
        answers
    }

    async fn sync(&self, peers: &mut PeerHandler, head: H256) -> Result<(), SyncError> {
        let target = SyncTargetGuard::from_epoch(self.store.fcu_epoch(), head);
        self.sync_to_target(peers, target).await
    }

    async fn sync_to_target(
        &self,
        peers: &mut PeerHandler,
        target: SyncTargetGuard,
    ) -> Result<(), SyncError> {
        sync_cycle_full_with_target(
            peers,
            Arc::new(Blockchain::default_with_store(self.store.clone())),
            CancellationToken::new(),
            target.target_head,
            self.store.clone(),
            &Arc::default(),
            target,
            false,
        )
        .await
    }

    /// The target of a sync to `head` that `engine_newPayload` starts.
    fn hint(&self, head: H256) -> SyncTargetGuard {
        let epoch = self.store.fcu_epoch();
        let shared = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::sync_manager::SyncTargetState {
                rev: 1,
                epoch,
                head,
                is_explicit_fcu: false,
            },
        ));
        SyncTargetGuard::with_shared_target(epoch, 1, head, false, shared)
    }

    async fn latest_valid_ancestor(&self, hash: H256) -> Option<H256> {
        self.store.get_latest_valid_ancestor(hash).await.unwrap()
    }

    /// Syncs to `head` from a peer that serves the whole chain and checks that the cycle fails
    /// at once with every block of `invalid` recorded as invalid after `last_valid`.
    async fn assert_invalid(&self, head: H256, last_valid: H256, invalid: &[H256]) -> Answers {
        let mut peers = handler(&self.store);
        let answers = self.connect(&peers, 1, &[]).await;
        let start = Instant::now();
        let result = self.sync(&mut peers, head).await;
        assert!(start.elapsed() < PROMPT, "took {:?}", start.elapsed());
        self.assert_recorded(result, last_valid, invalid).await;
        answers
    }

    async fn assert_recorded(
        &self,
        result: Result<(), SyncError>,
        last_valid: H256,
        invalid: &[H256],
    ) {
        let error = result.expect_err("the chain is invalid");
        assert!(
            matches!(&error, SyncError::Chain(ChainError::InvalidBlock(_))),
            "{error:?}"
        );
        assert!(error.is_recoverable(), "the node goes on");
        for hash in invalid {
            assert_eq!(self.latest_valid_ancestor(*hash).await, Some(last_valid));
        }
        assert_eq!(self.latest_valid_ancestor(last_valid).await, None);
    }
}

/// The block numbers of the bodies in each answer of a peer.
#[derive(Clone, Default)]
struct Answers(Arc<Mutex<Vec<Vec<u64>>>>);

impl Answers {
    fn get(&self) -> Vec<Vec<u64>> {
        self.0.lock().unwrap().clone()
    }
}

fn unknown_type() -> Vec<Vec<u8>> {
    vec![vec![0x05, 0xc0]]
}

#[tokio::test]
async fn an_undecodable_first_block_is_invalid_after_the_genesis() {
    for (what, tx) in undecodable() {
        let mut chain = Chain::new().await;
        let head = chain.push(&[decodable(), tx]);
        let genesis = chain.genesis.hash();
        let answers = chain.assert_invalid(head, genesis, &[head]).await;
        assert_eq!(answers.get(), [[1]], "{what}: its body is asked for once");
    }
}

#[tokio::test]
async fn blocks_after_an_undecodable_one_are_invalid_and_blocks_before_it_execute() {
    let mut chain = Chain::new().await;
    let valid = [chain.push(&[]), chain.push(&[])];
    let invalid = [
        chain.push(&unknown_type()),
        chain.push(&[]),
        chain.push(&[]),
    ];
    let answers = chain.assert_invalid(invalid[2], valid[1], &invalid).await;
    assert_eq!(answers.get(), [[1, 2, 3, 4, 5]]);
    assert_eq!(chain.latest_valid_ancestor(valid[0]).await, None);
    assert_eq!(chain.store.get_latest_block_number().unwrap(), 2);
}

/// The sync head usually arrives through `engine_newPayload`, so it is pending rather than
/// among the downloaded headers.
#[tokio::test]
async fn blocks_received_after_an_undecodable_one_are_invalid() {
    let mut chain = Chain::new().await;
    let valid = chain.push(&[]);
    let invalid = [
        chain.push(&unknown_type()),
        chain.push(&[]),
        chain.push(&[]),
    ];
    chain.receive_last(2);
    chain.assert_invalid(invalid[2], valid, &invalid).await;
}

/// More headers than one batch holds are stored rather than kept in memory, and read back one
/// batch at a time.
#[tokio::test]
async fn an_undecodable_block_invalidates_the_batches_after_its_own() {
    for undecodable_number in [1u64, 2, 1025, 1026] {
        let mut chain = Chain::new().await;
        let mut hashes = vec![chain.genesis.hash()];
        for number in 1..=2100 {
            hashes.push(if number == undecodable_number {
                chain.push(&unknown_type())
            } else {
                chain.push(&[])
            });
        }
        // The last two blocks come from the consensus client.
        chain.receive_last(2);
        let (valid, invalid) = hashes.split_at(undecodable_number as usize);
        let mut peers = handler(&chain.store);
        chain.connect(&peers, 1, &[]).await;
        let result = chain.sync(&mut peers, hashes[2100]).await;
        chain
            .assert_recorded(result, valid[valid.len() - 1], invalid)
            .await;
        for hash in valid {
            assert_eq!(chain.latest_valid_ancestor(*hash).await, None);
        }
    }
}

/// A block before the undecodable one that fails validation is the first invalid block.
#[tokio::test]
async fn a_block_failing_validation_invalidates_the_undecodable_one_after_it() {
    let mut chain = Chain::new().await;
    let valid = chain.push(&[]);
    let invalid = [
        chain.push_failing(),
        chain.push(&[]),
        chain.push(&unknown_type()),
        chain.push(&[]),
        chain.push(&[]),
    ];
    chain.receive_last(1);
    chain.assert_invalid(invalid[4], valid, &invalid).await;
}

/// A peer may lack a block before the undecodable one and leave it out of its answer. That
/// block's body SHALL be asked for before the verdict, since nothing else tells whether it is
/// the latest valid ancestor.
#[tokio::test]
async fn a_block_missing_before_the_undecodable_one_is_fetched_first() {
    let mut chain = Chain::new().await;
    let valid = [chain.push(&[]), chain.push(&[])];
    let invalid = [chain.push(&unknown_type()), chain.push(&[])];
    let mut peers = handler(&chain.store);
    let partial = chain.connect(&peers, 1, &[valid[1]]).await;
    let connecting = {
        let peers = peers.clone();
        let partial = partial.clone();
        let chain = &chain;
        async move {
            while partial.get().is_empty() {
                tokio::task::yield_now().await;
            }
            chain.connect(&peers, 2, &[]).await
        }
    };
    let (result, _) = tokio::join!(chain.sync(&mut peers, invalid[1]), connecting);
    chain.assert_recorded(result, valid[1], &invalid).await;
    assert_eq!(partial.get()[0], [1, 3, 4]);
}

/// The missing block may turn out undecodable too. It is then the first invalid one, and the
/// blocks from the other one on SHALL still be recorded.
#[tokio::test]
async fn an_undecodable_block_missing_before_another_is_the_first_invalid_one() {
    let mut chain = Chain::new().await;
    let valid = chain.push(&[]);
    let invalid = [
        chain.push(&unknown_type()),
        chain.push(&[]),
        chain.push(&[vec![0x02]]),
        chain.push(&[]),
    ];
    let mut peers = handler(&chain.store);
    let partial = chain.connect(&peers, 1, &invalid[..2]).await;
    let connecting = {
        let peers = peers.clone();
        let partial = partial.clone();
        let chain = &chain;
        async move {
            while partial.get().is_empty() {
                tokio::task::yield_now().await;
            }
            chain.connect(&peers, 2, &[]).await
        }
    };
    let (result, _) = tokio::join!(chain.sync(&mut peers, invalid[3]), connecting);
    chain.assert_recorded(result, valid, &invalid).await;
    assert_eq!(partial.get()[0], [1, 4, 5]);
}

/// While a block before the undecodable one is unavailable, its latest valid ancestor is
/// unknown: nothing SHALL be recorded, and the cycle SHALL end without an error, as it does
/// whenever bodies are unavailable.
#[tokio::test(start_paused = true)]
async fn nothing_is_recorded_while_a_block_before_the_undecodable_one_is_missing() {
    let mut chain = Chain::new().await;
    let missing = chain.push(&[]);
    let undecodable = chain.push(&unknown_type());
    let head = chain.push(&[]);
    let mut peers = handler(&chain.store);
    chain.connect(&peers, 1, &[missing]).await;
    chain.sync(&mut peers, head).await.expect("a pause");
    for hash in [missing, undecodable, head] {
        assert_eq!(chain.latest_valid_ancestor(hash).await, None);
    }
}

/// `engine_newPayload` starts a sync that may not move the canonical head. The undecodable
/// block is invalid all the same, and SHALL be recorded without moving the head.
#[tokio::test]
async fn a_download_hint_records_an_undecodable_block() {
    let mut chain = Chain::new().await;
    let valid = chain.push(&[]);
    let invalid = [chain.push(&unknown_type()), chain.push(&[])];
    let mut peers = handler(&chain.store);
    chain.connect(&peers, 1, &[]).await;
    let result = chain
        .sync_to_target(&mut peers, chain.hint(invalid[1]))
        .await;
    chain.assert_recorded(result, valid, &invalid).await;
    assert_eq!(chain.store.get_latest_block_number().unwrap(), 0);
}

/// Such a sync stops after a bounded number of blocks. If that is before the undecodable
/// block's parent, the parent may be invalid itself, so nothing SHALL be recorded.
#[tokio::test]
async fn nothing_is_recorded_when_execution_stops_before_the_undecodable_block() {
    let mut chain = Chain::new().await;
    for _ in 0..DB_COMMIT_THRESHOLD + 1 {
        chain.push(&[]);
    }
    let undecodable = chain.push(&unknown_type());
    let mut peers = handler(&chain.store);
    chain.connect(&peers, 1, &[]).await;
    chain
        .sync_to_target(&mut peers, chain.hint(undecodable))
        .await
        .expect("the sync stops early");
    for header in &chain.headers {
        assert_eq!(chain.latest_valid_ancestor(header.hash()).await, None);
    }
}

/// A peer that makes up an undecodable body SHALL NOT get any block recorded as invalid: the
/// sync goes on with another peer and reaches the head.
#[tokio::test]
async fn a_made_up_undecodable_body_invalidates_nothing() {
    let mut chain = Chain::new().await;
    let head = chain.push(&[]);
    let mut peers = handler(&chain.store);
    let made_up = encoded_body(&unknown_type());
    let liar = connect(&peers, &chain.store, 1, chain.headers.clone(), move |_| {
        vec![made_up.clone()]
    })
    .await;
    let connecting = {
        let peers = peers.clone();
        let chain = &chain;
        async move {
            while peers.peer_table.get_score(liar).await.unwrap() >= 0 {
                tokio::task::yield_now().await;
            }
            chain.connect(&peers, 2, &[]).await
        }
    };
    let (result, _) = tokio::join!(chain.sync(&mut peers, head), connecting);
    result.expect("the chain is valid");
    assert_eq!(chain.store.get_latest_block_number().unwrap(), 1);
    assert_eq!(chain.latest_valid_ancestor(head).await, None);
}

/// The consensus client asks about the sync head, so it SHALL be recorded before the batches
/// in between, which can be many: here the node shuts down before the first of them.
#[tokio::test]
async fn the_sync_head_is_recorded_before_the_batches_in_between() {
    let mut chain = Chain::new().await;
    let invalid = chain.push(&unknown_type());
    let between = chain.push(&[]);
    let head = chain.push(&[]);
    let genesis = chain.genesis.hash();
    let headers = chain.headers.clone();
    chain.store.add_fullsync_batch(headers).await.unwrap();
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    record_invalid_chain(
        &chain.store,
        genesis,
        vec![invalid],
        2..4,
        &[],
        head,
        &shutdown,
    )
    .await
    .unwrap();
    assert_eq!(chain.latest_valid_ancestor(invalid).await, Some(genesis));
    assert_eq!(chain.latest_valid_ancestor(head).await, Some(genesis));
    assert_eq!(chain.latest_valid_ancestor(between).await, None);
}
