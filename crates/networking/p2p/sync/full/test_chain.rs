//! A chain of blocks that execute, for tests that run whole sync cycles: built by the payload
//! builder on a test genesis and served by test peers.

use std::{path::Path, sync::Arc, time::Duration};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256,
    types::{
        Block, BlockNumber, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, Withdrawal,
    },
};
use ethrex_storage::{EngineType, Store};

use super::test_peers::TestChain;

fn genesis() -> Genesis {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/genesis/execution-api.json");
    Genesis::try_from(path.as_path()).expect("genesis")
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

    /// This chain up to block `fork`, then blocks of its own up to `last`.
    pub(super) async fn fork_at(&self, fork: BlockNumber, last: BlockNumber) -> Self {
        let mut chain = Self {
            genesis: self.genesis.clone(),
            blocks: self.blocks[..=fork as usize].to_vec(),
        };
        chain.extend(last, 2).await;
        chain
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
