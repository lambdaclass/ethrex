//! Full sync of a chain with a block that its body or its header proves invalid: the header
//! commits to a transaction that does not decode, or its number does not follow its parent's.
//! Every block on top of it is invalid too: the cycle SHALL record that up to the sync head,
//! with the block's parent as latest valid ancestor, and end at once.

use super::*;
use crate::{
    peer_table::PeerTableServerProtocol as _,
    scripted_peer::{connect, decodable, encoded_body, handler, transactions_root, undecodable},
};
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::{
    Address,
    constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH, EMPTY_WITHDRAWALS_HASH},
    types::{
        BlockBody, ChainConfig, ELASTICITY_MULTIPLIER, Genesis, Withdrawal,
        calculate_base_fee_per_gas,
    },
};
use ethrex_rlp::{decode::RLPDecode as _, encode::RLPEncode as _};
use ethrex_storage::EngineType;
use std::{collections::HashMap, sync::Mutex};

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

    /// Appends a block with the given transactions, each in its EIP-2718 encoding. It is valid
    /// if it has none.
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

    /// Appends `count` valid blocks, each with a withdrawal, so that no two have the same state.
    /// There SHALL be no other blocks yet.
    async fn push_withdrawals(&mut self, count: usize) {
        let builder = Blockchain::default_with_store(Chain::new().await.store);
        let mut parent = self.genesis.clone();
        for index in 1..=count as u64 {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: Default::default(),
                random: H256::zero(),
                withdrawals: Some(vec![Withdrawal {
                    index,
                    validator_index: 0,
                    address: Address::from_low_u64_be(0x1000 + index),
                    amount: 1,
                }]),
                beacon_root: None,
                slot_number: None,
                version: 2,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: parent.gas_limit,
            };
            let payload = create_payload(&args, builder.store(), Default::default()).unwrap();
            let block = builder.build_payload(payload).unwrap().payload;
            builder.add_block(block.clone()).expect("a valid block");
            self.bodies.insert(block.hash(), block.body.encode_to_vec());
            self.headers.push(block.header.clone());
            parent = block.header;
        }
    }

    /// The block of `header`, one [`Self::push_withdrawals`] appended.
    fn block(&self, header: &BlockHeader) -> Block {
        let body = BlockBody::decode(&self.bodies[&header.hash()]).unwrap();
        Block::new(header.clone(), body)
    }

    /// Checks that exactly the first `count` blocks are canonical.
    fn assert_canonical(&self, count: usize) {
        assert_eq!(self.store.get_latest_block_number().unwrap(), count as u64);
        for (position, header) in self.headers.iter().enumerate() {
            let canonical = self.store.get_canonical_block_hash_sync(header.number);
            let expected = (position < count).then(|| header.hash());
            assert_eq!(canonical.unwrap(), expected, "block {}", header.number);
        }
    }

    /// Appends a block that decodes but fails validation.
    fn push_failing(&mut self) -> H256 {
        self.push_with(&[], |header| header.receipts_root = H256::repeat_byte(0xba))
    }

    /// Appends a block that is valid but for its number.
    fn push_numbered(&mut self, number: u64) -> H256 {
        self.push_with(&[], |header| header.number = number)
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
    /// with every block of `invalid` recorded as invalid after `last_valid`, and that it asked
    /// for the bodies once.
    async fn assert_invalid(&self, head: H256, last_valid: H256, invalid: &[H256]) {
        let mut peers = handler(&self.store);
        let answers = self.connect(&peers, 1, &[]).await;
        let result = self.sync(&mut peers, head).await;
        self.assert_recorded(result, last_valid, invalid).await;
        let served: Vec<u64> = self.headers.iter().map(|header| header.number).collect();
        assert_eq!(answers.get(), [served]);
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
    for (_, tx) in undecodable() {
        let mut chain = Chain::new().await;
        let head = chain.push(&[decodable(), tx]);
        chain
            .assert_invalid(head, chain.genesis.hash(), &[head])
            .await;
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
    chain.assert_invalid(invalid[2], valid[1], &invalid).await;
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

/// A header's hash says nothing about its number. A block whose number does not follow its
/// parent's is invalid, and SHALL be recorded with the blocks after it whatever numbers those
/// have, without asking for their bodies.
#[tokio::test]
async fn blocks_from_a_number_gap_on_are_invalid_and_blocks_before_it_execute() {
    for number in [0, 1, 2, 4, 1000, u64::MAX - 2, u64::MAX - 1, u64::MAX] {
        for received in [0, 1, 2] {
            let mut chain = Chain::new().await;
            let valid = [chain.push(&[]), chain.push(&[])];
            let mut invalid = vec![chain.push_numbered(number)];
            if number < u64::MAX - 1 {
                invalid.extend([chain.push(&[]), chain.push(&unknown_type())]);
            }
            let head = invalid[invalid.len() - 1];
            chain.receive_last(received.min(invalid.len()));
            let mut peers = handler(&chain.store);
            let answers = chain.connect(&peers, 1, &[]).await;
            let result = chain.sync(&mut peers, head).await;
            chain.assert_recorded(result, valid[1], &invalid).await;
            assert_eq!(answers.get(), [[1, 2]], "number {number}");
            assert_eq!(chain.store.get_latest_block_number().unwrap(), 2);
        }
    }
}

/// The same holds for the first block after the local head, which leaves nothing to execute,
/// whether peers or the consensus client sent it.
#[tokio::test]
async fn a_number_gap_right_after_the_local_head_invalidates_the_chain() {
    for number in [0, 2, 7, u64::MAX - 1] {
        for received in [0, 1, 2] {
            let mut chain = Chain::new().await;
            let invalid = [chain.push_numbered(number), chain.push(&[])];
            chain.receive_last(received);
            let mut peers = handler(&chain.store);
            let answers = chain.connect(&peers, 1, &[]).await;
            let result = chain.sync(&mut peers, invalid[1]).await;
            chain
                .assert_recorded(result, chain.genesis.hash(), &invalid)
                .await;
            assert!(answers.get().is_empty(), "number {number}");
        }
    }
}

/// An undecodable block below a number gap is the first invalid one. The blocks above the gap
/// SHALL be recorded with it, and those another sync left in the store SHALL NOT, whatever
/// their numbers.
#[tokio::test]
async fn an_undecodable_block_below_a_number_gap_invalidates_the_blocks_above_it() {
    let mut other = Chain::new().await;
    for number in 0..9 {
        other.push_with(&[], |header| header.extra_data = vec![number].into());
    }

    let mut chain = Chain::new().await;
    let staged = other.headers.clone();
    chain.store.add_fullsync_batch(staged).await.unwrap();
    let valid = chain.push(&[]);
    let invalid = [
        chain.push(&unknown_type()),
        chain.push(&[]),
        chain.push_numbered(8),
        chain.push(&[]),
    ];
    let mut peers = handler(&chain.store);
    chain.connect(&peers, 1, &[]).await;
    let result = chain.sync(&mut peers, invalid[3]).await;
    chain.assert_recorded(result, valid, &invalid).await;
    for header in &other.headers {
        assert_eq!(chain.latest_valid_ancestor(header.hash()).await, None);
    }
}

/// Headers past one batch are stored by number, so blocks above a gap can claim the numbers of
/// blocks below it. Wherever the gap is in the answers of the peer, 1024 headers each, no block
/// SHALL be left out.
#[tokio::test]
async fn a_number_gap_in_a_chain_of_many_batches_invalidates_every_block_above_it() {
    for (first_invalid, number) in [
        (1, 900),
        (53, 52),
        (53, 54),
        (1077, 1000),
        (1500, 3000),
        (2100, 1),
    ] {
        let mut chain = Chain::new().await;
        let mut hashes = vec![chain.genesis.hash()];
        for position in 1..=2100 {
            hashes.push(if position == first_invalid {
                chain.push_numbered(number)
            } else {
                chain.push(&[])
            });
        }
        let (valid, invalid) = hashes.split_at(first_invalid);
        let mut peers = handler(&chain.store);
        chain.connect(&peers, 1, &[]).await;
        let result = chain.sync(&mut peers, hashes[2100]).await;
        chain
            .assert_recorded(result, valid[valid.len() - 1], invalid)
            .await;
        for hash in valid {
            assert_eq!(chain.latest_valid_ancestor(*hash).await, None);
        }
        let head = chain.store.get_latest_block_number().unwrap();
        assert_eq!(head, first_invalid as u64 - 1);
    }
}

/// The first invalid block can be batches below the gap. The blocks above the gap SHALL be
/// recorded with the ones in between, whether that block is undecodable or fails validation.
#[tokio::test]
async fn an_invalid_block_batches_below_a_number_gap_invalidates_the_blocks_above_it() {
    for undecodable in [true, false] {
        for received in [0, 2] {
            let mut chain = Chain::new().await;
            let mut hashes = vec![chain.genesis.hash()];
            for position in 1..=2100 {
                hashes.push(match position {
                    5 if undecodable => chain.push(&unknown_type()),
                    5 => chain.push_failing(),
                    1500 => chain.push_numbered(9000),
                    _ => chain.push(&[]),
                });
            }
            chain.receive_last(received);
            let (valid, invalid) = hashes.split_at(5);
            let mut peers = handler(&chain.store);
            chain.connect(&peers, 1, &[]).await;
            let result = chain.sync(&mut peers, hashes[2100]).await;
            chain.assert_recorded(result, valid[4], invalid).await;
        }
    }
}

#[test]
fn number_gaps_are_found_without_overflowing() {
    let headers = |numbers: &[u64]| -> Vec<BlockHeader> {
        let header = |number: &u64| BlockHeader {
            number: *number,
            ..Default::default()
        };
        numbers.iter().map(header).collect()
    };
    const MAX: u64 = u64::MAX;
    for (numbers, child, parent, gap) in [
        (&[3, 2, 1][..], None, None, None),
        (&[3, 2, 1], Some(4), Some(0), None),
        (&[3, 2, 1], Some(5), Some(0), Some(0)),
        (&[3, 2, 1], Some(4), Some(1), Some(3)),
        (&[3, 1, 0], Some(4), None, Some(1)),
        // The oldest of two.
        (&[5, 3, 2, 0], Some(9), None, Some(3)),
        (&[MAX, MAX - 1], None, Some(MAX - 2), None),
        // No number follows the largest one, not even zero.
        (&[MAX], Some(0), None, Some(0)),
        (&[0, MAX], None, None, Some(1)),
        (&[0], None, Some(MAX), Some(1)),
    ] {
        assert_eq!(
            number_gap(&headers(numbers), child, parent),
            gap,
            "{numbers:?} between {child:?} and {parent:?}"
        );
    }
}

#[test]
fn a_block_number_no_block_can_follow_is_a_recoverable_error() {
    assert!(matches!(next_block_number(7), Ok(8)));
    assert!(matches!(next_block_number(u64::MAX - 1), Ok(u64::MAX)));
    let error = next_block_number(u64::MAX).expect_err("the largest number");
    assert!(
        matches!(error, SyncError::BlockNumberOverflow(u64::MAX)),
        "{error:?}"
    );
    // The number came from a peer: it SHALL NOT end the process.
    assert!(error.is_recoverable());
}

#[test]
fn batches_cover_their_range_once_up_to_the_largest_number() {
    let size = *EXECUTE_BATCH_SIZE as u64;
    for start in [0, 1, u64::MAX - 2 * size - 1] {
        for len in [0, 1, size - 1, size, size + 1, 2 * size + 1] {
            let runs: Vec<Range<u64>> = batches(start..start + len).collect();
            let mut next = start;
            for run in &runs {
                assert_eq!(run.start, next);
                assert!(!run.is_empty() && run.end - run.start <= size);
                next = run.end;
            }
            assert_eq!(next, start + len, "{runs:?}");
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

/// Such a sync executes the blocks before the undecodable one however many chunks they take,
/// each on the state of the ones before it, none of which is canonical.
#[tokio::test]
async fn a_download_hint_records_an_undecodable_block_many_chunks_ahead() {
    for count in [DB_COMMIT_THRESHOLD + 1, MAX_UNPUBLISHED_BLOCKS] {
        let mut chain = Chain::new().await;
        chain.push_withdrawals(count).await;
        let valid = chain.headers.clone();
        let invalid = [chain.push(&unknown_type()), chain.push(&[])];
        let mut peers = handler(&chain.store);
        chain.connect(&peers, 1, &[]).await;
        let hint = chain.hint(invalid[1]);
        let result = chain.sync_to_target(&mut peers, hint).await;
        chain
            .assert_recorded(result, valid[count - 1].hash(), &invalid)
            .await;
        chain.assert_canonical(0);
        for header in &valid {
            assert_eq!(chain.latest_valid_ancestor(header.hash()).await, None);
        }
    }
}

/// The state of those blocks stays in memory, so such a sync stops at a bound. If that is
/// before the undecodable block's parent, the parent may be invalid itself, so nothing SHALL be
/// recorded. A forkchoice update lifts the bound.
#[tokio::test]
async fn nothing_is_recorded_when_a_download_hint_stops_before_the_undecodable_block() {
    let mut chain = Chain::new().await;
    chain.push_withdrawals(MAX_UNPUBLISHED_BLOCKS + 1).await;
    let valid = chain.headers.clone();
    let undecodable = chain.push(&unknown_type());
    let mut peers = handler(&chain.store);
    chain.connect(&peers, 1, &[]).await;
    for _ in 0..2 {
        let hint = chain.hint(undecodable);
        chain
            .sync_to_target(&mut peers, hint)
            .await
            .expect("the sync stops early");
        chain.assert_canonical(0);
        for header in &chain.headers {
            assert_eq!(chain.latest_valid_ancestor(header.hash()).await, None);
        }
    }

    let result = chain.sync(&mut peers, undecodable).await;
    let last_valid = valid[MAX_UNPUBLISHED_BLOCKS].hash();
    chain
        .assert_recorded(result, last_valid, &[undecodable])
        .await;
    chain.assert_canonical(valid.len());
}

/// The blocks a download hint executed SHALL be ready for the forkchoice update that chooses
/// them, which makes every one of them canonical.
#[tokio::test]
async fn a_forkchoice_update_applies_on_the_blocks_of_a_download_hint() {
    use ethrex_blockchain::fork_choice::apply_fork_choice;

    let mut chain = Chain::new().await;
    let count = DB_COMMIT_THRESHOLD + 2;
    chain.push_withdrawals(count).await;
    let head = chain.headers[count - 1].hash();
    let mut peers = handler(&chain.store);
    chain.connect(&peers, 1, &[]).await;
    let hint = chain.hint(head);
    chain
        .sync_to_target(&mut peers, hint)
        .await
        .expect("the chain is valid");
    chain.assert_canonical(0);

    apply_fork_choice(&chain.store, head, H256::zero(), H256::zero(), None)
        .await
        .expect("the head was executed");
    chain.assert_canonical(count);
}

/// A forkchoice update can take over the target of a running sync. The blocks executed before
/// it did SHALL become canonical with the next ones, or the canonical chain would miss them.
#[tokio::test]
async fn a_forkchoice_update_publishes_the_blocks_executed_before_it() {
    let mut chain = Chain::new().await;
    let count = DB_COMMIT_THRESHOLD + 2;
    chain.push_withdrawals(count + 3).await;
    let blocks: Vec<Block> = chain.headers.iter().map(|h| chain.block(h)).collect();
    let (before, after) = blocks.split_at(count);
    let head = chain.headers[count + 2].hash();
    let epoch = chain.store.fcu_epoch();
    let state = |rev, is_explicit_fcu| crate::sync_manager::SyncTargetState {
        rev,
        epoch,
        head,
        is_explicit_fcu,
    };
    let shared = Arc::new(arc_swap::ArcSwap::from_pointee(state(1, false)));
    let target = SyncTargetGuard::with_shared_target(epoch, 1, head, false, shared.clone());
    let blockchain = Arc::new(Blockchain::default_with_store(chain.store.clone()));
    let mut peers = handler(&chain.store);
    let mut unpublished = UnpublishedBlocks::default();
    for (blocks, is_explicit_fcu, outcome, canonical) in [
        (before, false, BatchPublishOutcome::Unpublished, 0),
        (after, true, BatchPublishOutcome::Published, count + 3),
    ] {
        if is_explicit_fcu {
            shared.store(Arc::new(state(2, true)));
        }
        let added = add_blocks_in_batch(
            blockchain.clone(),
            CancellationToken::new(),
            blocks.to_vec(),
            false,
            chain.store.clone(),
            &mut peers,
            &target,
            &mut unpublished,
        )
        .await;
        assert_eq!(added.expect("the blocks are valid"), outcome);
        chain.assert_canonical(canonical);
        let left = if is_explicit_fcu { 0 } else { blocks.len() };
        assert_eq!(unpublished.blocks.len(), left);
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

/// A chain of `2 * EXECUTE_BATCH_SIZE + 2` blocks above an invalid one, with the headers after
/// the invalid one stored as a sync leaves them.
async fn staged_chain() -> (Chain, Vec<H256>, Range<u64>) {
    let mut chain = Chain::new().await;
    let count = 2 * *EXECUTE_BATCH_SIZE + 2;
    let hashes = (0..=count).map(|_| chain.push(&[])).collect();
    let staged = chain.headers[1..].to_vec();
    chain.store.add_fullsync_batch(staged).await.unwrap();
    (chain, hashes, 2..count as u64 + 2)
}

/// Records the blocks of [`staged_chain`] as invalid.
async fn record(
    chain: &Chain,
    hashes: &[H256],
    staged: &Range<u64>,
    shutdown: &CancellationToken,
) -> Result<InvalidChainRecord, SyncError> {
    record_invalid_chain(
        &chain.store,
        chain.genesis.hash(),
        vec![hashes[0]],
        staged.clone(),
        &[],
        hashes[hashes.len() - 1],
        shutdown,
    )
    .await
}

/// The numbers of the headers of [`staged_chain`] still in the store.
async fn staged_numbers(chain: &Chain, staged: &Range<u64>) -> Vec<u64> {
    let count = staged.end - staged.start;
    let headers = chain.store.read_fullsync_batch(staged.start, count).await;
    let headers = headers.unwrap().into_iter().flatten();
    headers.map(|header| header.number).collect()
}

/// The consensus client asks about the sync head, so it SHALL be recorded before the batches
/// in between, which can be many: here the node shuts down before the first of them. The
/// headers of those SHALL then stay in the store, and suffice to record the rest later.
#[tokio::test]
async fn an_interrupted_record_has_the_sync_head_and_keeps_what_is_left_to_record() {
    let (chain, hashes, staged) = staged_chain().await;
    let genesis = chain.genesis.hash();
    let all: Vec<u64> = staged.clone().collect();
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    let result = record(&chain, &hashes, &staged, &shutdown).await;
    assert_eq!(result.unwrap(), InvalidChainRecord::Interrupted);
    let last = hashes.len() - 1;
    for (position, hash) in hashes.iter().enumerate() {
        let recorded = (position == 0 || position == last).then_some(genesis);
        assert_eq!(chain.latest_valid_ancestor(*hash).await, recorded);
    }
    assert_eq!(staged_numbers(&chain, &staged).await, all);

    let result = record(&chain, &hashes, &staged, &CancellationToken::new()).await;
    assert_eq!(result.unwrap(), InvalidChainRecord::Complete);
    for hash in &hashes {
        assert_eq!(chain.latest_valid_ancestor(*hash).await, Some(genesis));
    }
    assert!(staged_numbers(&chain, &staged).await.is_empty());
}

/// A stored header that is missing, or that another sync left, hides which blocks are invalid.
/// That SHALL be an error, with the sync head recorded and the other headers kept, never a
/// record that passes for complete.
#[tokio::test]
async fn a_missing_stored_header_is_an_error() {
    let size = *EXECUTE_BATCH_SIZE as u64;
    for foreign in [false, true] {
        for number in [2, 3, size + 1, size + 2, 2 * size + 3] {
            let (chain, hashes, staged) = staged_chain().await;
            chain.store.clear_fullsync_headers().await.unwrap();
            let mut headers = chain.headers[1..].to_vec();
            let position = headers.iter().position(|h| h.number == number).unwrap();
            if foreign {
                headers[position].parent_hash = H256::repeat_byte(0xfe);
            } else {
                headers.remove(position);
            }
            let kept: Vec<u64> = headers.iter().map(|header| header.number).collect();
            chain.store.add_fullsync_batch(headers).await.unwrap();

            let result = record(&chain, &hashes, &staged, &CancellationToken::new()).await;
            assert!(
                matches!(result, Err(SyncError::MissingFullsyncBatch)),
                "header {number}, foreign {foreign}: {result:?}"
            );
            let head = hashes[hashes.len() - 1];
            let genesis = chain.genesis.hash();
            assert_eq!(chain.latest_valid_ancestor(head).await, Some(genesis));
            assert_eq!(staged_numbers(&chain, &staged).await, kept);
        }
    }
}
