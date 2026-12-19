//! A chain of blocks that execute, for tests that run whole sync cycles: built by the payload
//! builder on a test genesis, served by test peers, by an in-memory history source, or both.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    history::{HistoricalBlockSource, HistoryError, VerifiedHistoricalBatch},
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256, U256,
    types::{
        Block, BlockBody, BlockHeader, BlockNumber, DEFAULT_BUILDER_GAS_CEIL,
        ELASTICITY_MULTIPLIER, Genesis, Withdrawal,
    },
};
use ethrex_storage::{EngineType, Store};
use tokio_util::sync::CancellationToken;

use super::history::HistoryFiles;
use super::test_peers::TestChain;

fn genesis() -> Genesis {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/genesis/execution-api.json");
    Genesis::try_from(path.as_path()).expect("genesis")
}

/// The test genesis without Prague, whose blocks keep their parent's hash in the state: a
/// block's state root then does not depend on the headers before it.
pub(super) fn genesis_before_prague() -> Genesis {
    let mut genesis = genesis();
    genesis.config.prague_time = None;
    genesis
}

/// Blocks `0..=last` of a chain, block 0 its genesis.
pub(super) struct ExecutableChain {
    genesis: Genesis,
    pub blocks: Vec<Block>,
}

impl ExecutableChain {
    /// Blocks `0..=last`, each one past the genesis with a withdrawal, so every body has to
    /// come from somewhere and every block changes the state.
    pub(super) async fn new(last: BlockNumber) -> Self {
        Self::on_genesis(genesis(), last).await
    }

    /// Same as [`Self::new`], on `genesis`.
    pub(super) async fn on_genesis(genesis: Genesis, last: BlockNumber) -> Self {
        let mut chain = Self {
            blocks: vec![genesis.get_block()],
            genesis,
        };
        chain.extend(last, 1).await;
        chain
    }

    /// Blocks `0..=last`, with difficulty up to the block before `first_pos`, if any: one chain
    /// of consecutive headers, of which no block past the genesis executes.
    pub(super) fn turning_proof_of_stake_at(
        first_pos: Option<BlockNumber>,
        last: BlockNumber,
    ) -> Self {
        let mut genesis = genesis();
        genesis.difficulty = U256::from(0x20000);
        let mut blocks = vec![genesis.get_block()];
        for number in 1..=last {
            let header = BlockHeader {
                number,
                parent_hash: blocks[blocks.len() - 1].hash(),
                difficulty: if first_pos.is_some_and(|first| number >= first) {
                    U256::zero()
                } else {
                    genesis.difficulty
                },
                ..Default::default()
            };
            blocks.push(Block::new(header, BlockBody::default()));
        }
        Self { genesis, blocks }
    }

    /// This chain up to block `fork`, then blocks of its own up to `last`.
    pub(super) async fn fork_at(&self, fork: BlockNumber, last: BlockNumber) -> Self {
        let mut chain = Self {
            genesis: self.genesis.clone(),
            blocks: self.blocks[..=fork as usize].to_vec(),
        };
        chain.extend(last, 2).await;
        chain
    }

    /// The blocks of this chain up to block `last_shared`, then those of `other` after it,
    /// which do not build on them.
    pub(super) fn spliced(&self, last_shared: BlockNumber, other: &Self) -> Self {
        let split = last_shared as usize + 1;
        Self {
            genesis: self.genesis.clone(),
            blocks: [&self.blocks[..split], &other.blocks[split..]].concat(),
        }
    }

    /// This chain with `state_root` in block `number`'s header and every block after it
    /// naming its new parent: consecutive blocks of one chain, of which only that one is
    /// wrong when no state root depends on the headers (see [`genesis_before_prague`]).
    pub(super) fn with_state_root(&self, number: BlockNumber, state_root: H256) -> Self {
        let mut blocks = self.blocks[..number as usize].to_vec();
        for block in &self.blocks[number as usize..] {
            let header = BlockHeader {
                hash: Default::default(),
                parent_hash: blocks[blocks.len() - 1].hash(),
                state_root: if block.header.number == number {
                    state_root
                } else {
                    block.header.state_root
                },
                ..block.header.clone()
            };
            blocks.push(Block::new(header, block.body.clone()));
        }
        Self {
            genesis: self.genesis.clone(),
            blocks,
        }
    }

    /// A fresh in-memory node on the chain's genesis.
    pub(super) async fn new_node(&self) -> (Store, Arc<Blockchain>) {
        node_on(self.genesis.clone()).await
    }

    /// Builds blocks up to `last` on the chain's last one; `amount` tells apart the blocks of
    /// two chains at the same height.
    async fn extend(&mut self, last: BlockNumber, amount: u64) {
        let (store, blockchain) = self.new_node().await;
        for block in &self.blocks[1..] {
            blockchain.add_block(block.clone()).expect("executes");
        }
        let chain_config = store.get_chain_config();
        while self.last() < last {
            let parent = &self.blocks[self.blocks.len() - 1].header;
            let number = parent.number + 1;
            let timestamp = parent.timestamp + 12;
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp,
                fee_recipient: Address::zero(),
                random: H256::zero(),
                withdrawals: Some(vec![Withdrawal {
                    index: number,
                    validator_index: 1,
                    address: Address::from_low_u64_be(0x1000 + number % 7),
                    amount,
                }]),
                beacon_root: chain_config
                    .is_cancun_activated(timestamp)
                    .then(|| H256::from_low_u64_be(number)),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let payload = create_payload(&args, &store, Bytes::new()).expect("create payload");
            let block = blockchain.build_payload(payload).expect("build").payload;
            blockchain.add_block(block.clone()).expect("executes");
            self.blocks.push(block);
        }
    }

    pub(super) fn last(&self) -> BlockNumber {
        self.blocks.len() as u64 - 1
    }

    pub(super) fn block(&self, number: BlockNumber) -> &Block {
        &self.blocks[number as usize]
    }

    pub(super) fn hash(&self, number: BlockNumber) -> H256 {
        self.block(number).hash()
    }

    /// The chain as test peers serve it.
    pub(super) fn served(&self) -> Arc<TestChain> {
        Arc::new(TestChain::of_blocks(&self.blocks))
    }

    /// Blocks `0..=last` of the chain as a history source checked against no trusted root,
    /// read `batch_size` at a time, and what was read from it.
    pub(super) fn history(
        &self,
        last: BlockNumber,
        batch_size: u64,
    ) -> (HistoryFiles, HistoryRecord) {
        self.history_of(last, batch_size, HistoryFault::None, false)
    }

    /// Same as [`Self::history`], with `fault`.
    pub(super) fn history_with(
        &self,
        last: BlockNumber,
        batch_size: u64,
        fault: HistoryFault,
    ) -> (HistoryFiles, HistoryRecord) {
        self.history_of(last, batch_size, fault, false)
    }

    /// Same as [`Self::history`], checked against trusted roots.
    pub(super) fn trusted_history(
        &self,
        last: BlockNumber,
        batch_size: u64,
    ) -> (HistoryFiles, HistoryRecord) {
        self.history_of(last, batch_size, HistoryFault::None, true)
    }

    /// Same as [`Self::history_with`], checked against trusted roots.
    pub(super) fn trusted_history_with(
        &self,
        last: BlockNumber,
        batch_size: u64,
        fault: HistoryFault,
    ) -> (HistoryFiles, HistoryRecord) {
        self.history_of(last, batch_size, fault, true)
    }

    fn history_of(
        &self,
        last: BlockNumber,
        batch_size: u64,
        fault: HistoryFault,
        trusted: bool,
    ) -> (HistoryFiles, HistoryRecord) {
        let record = HistoryRecord::default();
        let source = MemoryHistory {
            blocks: self.blocks[..=last as usize].to_vec(),
            fault,
            trusted,
            record: record.clone(),
        };
        (
            HistoryFiles::new(Box::new(source)).with_batch_size(batch_size),
            record,
        )
    }

    /// Asserts `store`'s canonical chain is this one up to `head`, its head, whose state is at
    /// hand.
    pub(super) fn assert_canonical_through(&self, store: &Store, head: BlockNumber) {
        assert_eq!(store.get_latest_block_number().expect("head"), head);
        for number in 0..=head {
            assert_eq!(
                store.get_canonical_block_hash_sync(number).expect("read"),
                Some(self.hash(number)),
                "block {number}"
            );
        }
        let state_root = self.block(head).header.state_root;
        assert!(store.has_state_root(state_root).expect("read"));
    }
}

/// A fresh in-memory node on the test genesis.
pub(super) async fn new_node() -> (Store, Arc<Blockchain>) {
    node_on(genesis()).await
}

async fn node_on(genesis: Genesis) -> (Store, Arc<Blockchain>) {
    let mut store = Store::new("memory", EngineType::InMemory).expect("in-memory store");
    store.add_initial_state(genesis).await.expect("genesis");
    // Blocks far below a cycle's target are only merkleized several at a time, as on a running
    // node, once the flat key-values are complete.
    store.generate_flatkeyvalue().expect("flat key-values");
    while !store.is_fkv_complete() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let blockchain = Arc::new(Blockchain::for_test_harness(store.clone()));
    (store, blockchain)
}

/// The batches read from a [`MemoryHistory`], in order: first and last block.
#[derive(Clone, Default)]
pub(super) struct HistoryRecord(Arc<Mutex<Vec<(BlockNumber, BlockNumber)>>>);

impl HistoryRecord {
    pub(super) fn reads(&self) -> Vec<(BlockNumber, BlockNumber)> {
        self.0.lock().expect("record").clone()
    }
}

/// What goes wrong reading a [`MemoryHistory`].
pub(super) enum HistoryFault {
    None,
    /// The batch holding this block cannot be read.
    Unreadable(BlockNumber),
    /// This block starts a file that cannot be opened.
    UnreadableFileFrom(BlockNumber),
    /// The batch holding this block fires the token as it is read.
    Cancels(BlockNumber, CancellationToken),
    /// The batch holding this block reads from these blocks, the headers still telling the
    /// ones they replace: files that changed after their headers were checked.
    Replaced(BlockNumber, Vec<Block>),
}

/// Blocks `0..` of a chain, held in memory.
struct MemoryHistory {
    blocks: Vec<Block>,
    fault: HistoryFault,
    trusted: bool,
    record: HistoryRecord,
}

impl HistoricalBlockSource for MemoryHistory {
    fn is_authenticated(&self) -> bool {
        self.trusted
    }

    fn header(&mut self, number: BlockNumber) -> Result<BlockHeader, HistoryError> {
        Ok(self.blocks[number as usize].header.clone())
    }

    fn header_links(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<(H256, H256), HistoryError> {
        let blocks = self.blocks[first as usize..=last as usize].to_vec();
        let batch = VerifiedHistoricalBatch::new(blocks)?;
        Ok((batch.parent_hash, batch.last_hash))
    }

    fn reach_from(
        &mut self,
        from: BlockNumber,
        max_block: Option<BlockNumber>,
    ) -> Result<Option<(BlockNumber, H256)>, HistoryError> {
        let mut held = &self.blocks[..];
        if let HistoryFault::UnreadableFileFrom(number) = self.fault {
            if from.max(max_block.unwrap_or(BlockNumber::MAX)) >= number {
                return Err(HistoryError::Source(format!(
                    "the file of block {number} is damaged"
                )));
            }
            held = &held[..number as usize];
        }
        Ok(held
            .last()
            .filter(|last| from <= last.header.number)
            .map(|last| (last.header.number, last.hash())))
    }

    fn read_verified(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<VerifiedHistoricalBatch, HistoryError> {
        self.record.0.lock().expect("record").push((first, last));
        match &self.fault {
            HistoryFault::Unreadable(number) if (first..=last).contains(number) => {
                return Err(HistoryError::Source(format!("block {number} is damaged")));
            }
            HistoryFault::Cancels(number, token) if (first..=last).contains(number) => {
                token.cancel();
            }
            HistoryFault::Replaced(number, blocks) if (first..=last).contains(number) => {
                return VerifiedHistoricalBatch::new(
                    blocks[first as usize..=last as usize].to_vec(),
                );
            }
            _ => {}
        }
        VerifiedHistoricalBatch::new(self.blocks[first as usize..=last as usize].to_vec())
    }
}
