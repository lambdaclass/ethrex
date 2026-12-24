//! What the L2 block producer stores along with each block, and how the committer reads it.

use std::{
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use ethrex_common::{
    Address,
    types::{Block, BlockBody, BlockHeader, Withdrawal, fee_config::FeeConfig},
};
use ethrex_l2::{
    BlockProducerConfig,
    sequencer::{
        SequencerState, SequencerStatus, block_producer::BlockProducer, utils::read_trusted_block,
    },
};
use ethrex_storage_rollup::{EngineTypeRollup, StoreRollup};

use super::{
    p2p_block_import::{l2_blockchain_with, test_store},
    p2p_peer_validation::funded_account_transfer,
};

/// Changes the fee config all the time, as the L1 watcher does from time to time.
struct Watcher {
    has_ended: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watcher {
    fn start(shared: Arc<RwLock<FeeConfig>>, fee_configs: [FeeConfig; 2]) -> Self {
        let has_ended = Arc::new(AtomicBool::new(false));
        let has_started = Arc::new(std::sync::Barrier::new(2));
        let thread = std::thread::spawn({
            let (has_ended, has_started) = (has_ended.clone(), has_started.clone());
            move || {
                has_started.wait();
                while !has_ended.load(Ordering::SeqCst) {
                    for fee_config in fee_configs {
                        *shared.write().unwrap() = fee_config;
                        std::thread::yield_now();
                    }
                }
            }
        });
        has_started.wait();
        Self {
            has_ended,
            thread: Some(thread),
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.has_ended.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Stored with another one, a block can't be executed again, and what is signed for it is wrong.
#[tokio::test]
async fn a_block_is_stored_with_the_fee_config_that_it_was_executed_with() {
    let vaults = [1, 2].map(Address::repeat_byte);
    let fee_configs = vaults.map(|vault| FeeConfig {
        base_fee_vault: Some(vault),
        ..Default::default()
    });
    let shared = Arc::new(RwLock::new(fee_configs[0]));
    let _watcher = Watcher::start(shared.clone(), fee_configs);
    let config = BlockProducerConfig {
        block_time_ms: 1,
        coinbase_address: Address::repeat_byte(3),
        base_fee_vault_address: None,
        operator_fee_vault_address: None,
        elasticity_multiplier: 2,
    };

    let mut executed_with = [0; 2];
    for _ in 0..100 {
        let store = test_store().await;
        let blockchain = l2_blockchain_with(&store, shared.clone());
        let rollup_store = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
        blockchain
            .add_transaction_to_pool(funded_account_transfer().await)
            .await
            .unwrap();
        let mut producer = BlockProducer::new(
            &config,
            vec!["http://127.0.0.1:1".parse().unwrap()],
            store.clone(),
            rollup_store.clone(),
            blockchain,
            SequencerState::from(SequencerStatus::Sequencing),
            // Without a router, nothing is asked to L1.
            Address::zero(),
            30_000_000,
            None,
        )
        .unwrap();

        producer.produce_block().await.unwrap();

        // The vault that was paid is the one that the block was executed with.
        let mut paid = Vec::new();
        for (index, vault) in vaults.into_iter().enumerate() {
            let account = store.get_account_info(1, vault).await.unwrap();
            if account.is_some_and(|account| !account.balance.is_zero()) {
                paid.push(index);
            }
        }
        let [paid] = paid[..] else {
            panic!("one of the vaults has to be paid, not {paid:?}");
        };
        executed_with[paid] += 1;
        let hash = store.get_canonical_block_hash(1).await.unwrap().unwrap();
        let stored = rollup_store.get_fee_config_by_block(hash).await.unwrap();
        let stored = stored.expect("the fee config of the block");
        assert_eq!(stored.base_fee_vault, Some(vaults[paid]));
    }
    assert!(!executed_with.contains(&0), "{executed_with:?}");
}

/// Another block can become the one at its height between two reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_header_and_the_body_of_a_block_are_not_of_different_ones() {
    let store = test_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap().hash();
    let mut hashes = Vec::new();
    for index in [1, 2] {
        let header = BlockHeader {
            number: 1,
            parent_hash: genesis,
            timestamp: index,
            ..Default::default()
        };
        let body = BlockBody {
            withdrawals: Some(vec![Withdrawal {
                index,
                validator_index: 0,
                address: Address::zero(),
                amount: 0,
            }]),
            ..Default::default()
        };
        let block = Block::new(header, body);
        hashes.push(block.hash());
        store.add_block(block).await.unwrap();
    }
    let replace = async |hash| {
        let replaced = store.forkchoice_update(vec![(1, hash)], 1, hash, None, None);
        replaced.await.unwrap();
    };
    replace(hashes[0]).await;

    let reader = tokio::spawn({
        let store = store.clone();
        async move {
            let mut read = [0; 2];
            for _ in 0..20_000 {
                let block = read_trusted_block(&store, 1).await.unwrap().unwrap();
                let withdrawals = block.body.withdrawals.unwrap();
                assert_eq!(block.header.timestamp, withdrawals[0].index);
                read[withdrawals[0].index as usize - 1] += 1;
            }
            read
        }
    });
    while !reader.is_finished() {
        for hash in &hashes {
            replace(*hash).await;
        }
    }
    let read = reader.await.unwrap();
    assert!(!read.contains(&0), "{read:?}");
}
