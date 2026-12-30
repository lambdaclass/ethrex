mod payload_builder;
use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice,
    payload::{BuildPayloadArgs, create_payload},
    validate_block_pre_execution,
};
use ethrex_common::{Address, NativeCrypto, U256};
use ethrex_common::{
    H256,
    types::{AccountUpdate, BlockHeader},
};
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_rpc::{
    EthClient, SubscriptionManager, SubscriptionManagerProtocol,
    clients::{EthClientError, Overrides},
};
use ethrex_storage::Store;
use ethrex_storage_rollup::StoreRollup;
use ethrex_vm::BlockExecutionResult;
pub use payload_builder::build_payload;
use reqwest::Url;
use serde::Serialize;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{ActorRef, ActorStart as _, Backend, Context, Init, Response, send_after},
};
use tracing::{debug, error, info, warn};

use crate::{BlockProducerConfig, SequencerConfig};
use ethrex_l2_common::sequencer_state::SequencerState;

use std::str::FromStr;

use super::errors::BlockProducerError;
use ethrex_storage::speculative_block::SpeculativeBlock;

use ethrex_metrics::metrics;
#[cfg(feature = "metrics")]
use ethrex_metrics::{blocks::METRICS_BLOCKS, transactions::METRICS_TX};

#[protocol]
pub trait BlockProducerProtocol: Send + Sync {
    fn produce(&self) -> Result<(), ActorError>;
    fn abort(&self) -> Result<(), ActorError>;
    fn health(&self) -> Response<BlockProducerHealth>;
}

pub struct BlockProducer {
    store: Store,
    blockchain: Arc<Blockchain>,
    sequencer_state: SequencerState,
    block_time_ms: u64,
    coinbase_address: Address,
    elasticity_multiplier: u64,
    rollup_store: StoreRollup,
    // Needed to ensure privileged tx nonces are sequential per source chain
    privileged_nonces: std::collections::HashMap<u64, Option<u64>>,
    block_gas_limit: u64,
    eth_client: EthClient,
    router_address: Address,
    /// Actor handle for sending new block headers to WS subscribers.
    subscription_manager: Option<ActorRef<SubscriptionManager>>,
    /// When the previous block was stored, to measure the real block interval.
    last_block_stored_at: Option<Instant>,
    /// The step of the publication that tests make fail.
    #[cfg(test)]
    failing_step: Option<PublicationStep>,
}

/// The steps between a block being stored and being acknowledged.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicationStep {
    AccountUpdates,
    Journal,
    RejectedAppend,
    LostSyncAck,
    ForkChoice,
    Acknowledgement,
}

#[derive(Clone, Serialize)]
pub struct BlockProducerHealth {
    sequencer_state: String,
    block_time_ms: u64,
    coinbase_address: Address,
    elasticity_multiplier: u64,
}

impl BlockProducer {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        config: &BlockProducerConfig,
        l1_rpc_url: Vec<Url>,
        store: Store,
        rollup_store: StoreRollup,
        blockchain: Arc<Blockchain>,
        sequencer_state: SequencerState,
        router_address: Address,
        l2_gas_limit: u64,
        subscription_manager: Option<ActorRef<SubscriptionManager>>,
    ) -> Result<Self, EthClientError> {
        let BlockProducerConfig {
            block_time_ms,
            coinbase_address,
            base_fee_vault_address,
            operator_fee_vault_address,
            elasticity_multiplier,
        } = config;

        let eth_client = EthClient::new_with_multiple_urls(l1_rpc_url)?;

        if base_fee_vault_address.is_some_and(|base_fee_vault| base_fee_vault == *coinbase_address)
        {
            warn!(
                "The coinbase address and base fee vault address are the same. Coinbase balance behavior will be affected.",
            );
        }
        if operator_fee_vault_address
            .is_some_and(|operator_fee_vault| operator_fee_vault == *coinbase_address)
        {
            warn!(
                "The coinbase address and operator fee vault address are the same. Coinbase balance behavior will be affected.",
            );
        }

        Ok(Self {
            store,
            blockchain,
            sequencer_state,
            block_time_ms: *block_time_ms,
            coinbase_address: *coinbase_address,
            elasticity_multiplier: *elasticity_multiplier,
            rollup_store,
            // FIXME: Initialize properly to the last privileged nonce in the chain
            privileged_nonces: std::collections::HashMap::new(),
            block_gas_limit: l2_gas_limit,
            eth_client,
            router_address,
            subscription_manager,
            last_block_stored_at: None,
            #[cfg(test)]
            failing_step: None,
        })
    }

    pub async fn produce_block(&mut self) -> Result<(), BlockProducerError> {
        let _publication = self.store.lock_l2_publication().await?;
        if !self.sequencer_state.can_produce() {
            return Ok(());
        }
        let version = 3;
        let head_header = {
            let current_block_number = self.store.get_latest_block_number()?;
            self.store
                .get_block_header(current_block_number)?
                .ok_or(BlockProducerError::StorageDataIsNone)?
        };
        let head_hash = head_header.hash();
        let head_beacon_block_root = H256::zero();

        // The proposer leverages the execution payload framework used for the engine API,
        // but avoids calling the API methods and unnecesary re-execution.

        info!("Producing block");
        debug!("Head block hash: {head_hash:#x}");

        // Proposer creates a new payload
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let chain_config = self.store.get_chain_config();
        let args = BuildPayloadArgs {
            parent: head_hash,
            timestamp,
            fee_recipient: self.coinbase_address,
            random: H256::zero(),
            withdrawals: Default::default(),
            beacon_root: Some(head_beacon_block_root),
            // EIP-7843: an Amsterdam header has a slot number, and an earlier one does not.
            // The L2 has no consensus layer, so it takes the block number, as the native
            // rollup producer does.
            slot_number: chain_config
                .is_amsterdam_activated(timestamp)
                .then_some(head_header.number.saturating_add(1)),
            version,
            elasticity_multiplier: self.elasticity_multiplier,
            gas_ceil: self.block_gas_limit,
        };
        let payload = create_payload(&args, &self.store, Bytes::new())?;

        let registered_chains = self.get_registered_l2_chain_ids().await?;

        // Blockchain builds the payload from mempool txs and executes them. The privileged
        // nonces advance on a copy, and the transactions stay in the pool, until the block
        // is canonical: a block that fails before it leaves both as they were.
        let mut block_privileged_nonces = self.privileged_nonces.clone();
        let (payload_build_result, fee_config) = build_payload(
            self.blockchain.clone(),
            payload,
            &self.store,
            &mut block_privileged_nonces,
            self.block_gas_limit,
            registered_chains,
        )
        .await?;
        info!(
            "Built payload for new block {}",
            payload_build_result.payload.header.number
        );

        // Blockchain stores block
        let block = payload_build_result.payload;
        validate_block_pre_execution(
            &block,
            &head_header,
            &chain_config,
            self.elasticity_multiplier,
        )?;

        let account_updates = payload_build_result.account_updates;

        let execution_result = BlockExecutionResult {
            receipts: payload_build_result.receipts,
            requests: Vec::new(),
            // Use the block header's gas_used which was set during payload building
            block_gas_used: block.header.gas_used,
            burned_fees: None,
            tx_gas_breakdowns: Vec::new(),
            precomputed_receipts_root_and_bloom: None,
        };

        #[cfg(feature = "metrics")]
        let block_number = block.header.number;
        let block_hash = block.hash();
        let transactions_count = block.body.transactions.len();
        let transaction_hashes: Vec<H256> = block
            .body
            .transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        // Save the header for newHeads notifications before block is moved into store_block.
        let block_header = block.header.clone();
        // Persist fee config BEFORE publishing the EthrexDB/trie commit so an async failure or
        // cancellation during this await never leaves a speculative commit active.
        self.rollup_store
            .store_fee_config_by_block(block_hash, fee_config)
            .await?;
        let journal_payload = self
            .store
            .l2_journal_enabled()
            .then(|| ethrex_rlp::encode::RLPEncode::encode_to_vec(&block));
        let v2_gen_before = self.store.inline_merkle_v2_generation();
        // Arm before the commit, since the history write can fail after native execution.
        let speculative_block = SpeculativeBlock::new(&self.store, v2_gen_before, &block_header);
        self.blockchain
            .apply_and_store_block(block, &account_updates, execution_result)?;
        // The next block is scheduled `block_time_ms` after this one is stored, so
        // the real block period is the build and store time plus the block time.
        // Throughput is measured against that interval, not the configured one.
        let now = Instant::now();
        #[allow(clippy::as_conversions)]
        let tps = self
            .last_block_stored_at
            .map(|previous| now.duration_since(previous).as_secs_f64())
            .filter(|seconds| *seconds > 0.0)
            .map(|seconds| transactions_count as f64 / seconds);
        self.last_block_stored_at = Some(now);
        match tps {
            Some(tps) => info!(
                "Stored new block {:x}, transaction_count {}, tps {:.1}",
                block_hash, transactions_count, tps
            ),
            None => info!(
                "Stored new block {:x}, transaction_count {}",
                block_hash, transactions_count
            ),
        }
        // WARN: We're not storing the payload into the Store because there's no use to it by the L2 for now.

        let published = self
            .publish_block(&block_header, account_updates, journal_payload)
            .await;
        if let Err(cause) = published {
            return Err(match speculative_block.roll_back() {
                Ok(()) => cause,
                Err(rollback) => BlockProducerError::UnpublishedBlockNotRolledBack {
                    cause: Box::new(cause),
                    rollback,
                },
            });
        }
        speculative_block.published();

        // The block is canonical: its privileged transactions advance the nonces, and its
        // transactions leave the pool. The nonces go first, so that a failure to remove a
        // transaction cannot leave them behind the chain.
        self.privileged_nonces = block_privileged_nonces;
        for tx_hash in &transaction_hashes {
            self.blockchain.remove_transaction_from_pool(tx_hash)?;
        }

        // Notify all eth_subscribe("newHeads") subscribers.
        if let Some(ref manager) = self.subscription_manager {
            let _ = manager.new_head(block_header);
        }

        metrics!(
            METRICS_BLOCKS.set_block_number(block_number);
            if let Some(tps) = tps {
                METRICS_TX.set_transactions_per_second(tps);
            }
        );

        Ok(())
    }

    /// Makes a stored block canonical, once everything needed to recover it is stored.
    async fn publish_block(
        &self,
        header: &BlockHeader,
        account_updates: Vec<AccountUpdate>,
        journal_payload: Option<Vec<u8>>,
    ) -> Result<(), BlockProducerError> {
        #[cfg(test)]
        self.fail_before(PublicationStep::AccountUpdates)?;
        self.rollup_store
            .store_account_updates_by_block_number(header.number, account_updates)
            .await?;

        #[cfg(test)]
        self.fail_before(PublicationStep::Journal)?;
        // Sync after the rollup metadata, before publishing or acknowledging this head.
        if let Some(payload) = journal_payload {
            #[cfg(test)]
            {
                use ethrexdb::block_journal::fault_hooks::{JournalFault, arm_fault};
                match self.failing_step {
                    Some(PublicationStep::RejectedAppend) => {
                        arm_fault(JournalFault::FailWritePartial)
                    }
                    Some(PublicationStep::LostSyncAck) => arm_fault(JournalFault::FailSyncAppend),
                    _ => {}
                }
            }
            self.store.append_l2_journal(header, &payload)?;
        }

        #[cfg(test)]
        self.fail_before(PublicationStep::ForkChoice)?;
        // Make the new head be part of the canonical chain
        let hash = header.hash();
        apply_fork_choice(&self.store, hash, hash, hash, None).await?;

        #[cfg(test)]
        self.fail_before(PublicationStep::Acknowledgement)?;
        Ok(())
    }

    #[cfg(test)]
    fn fail_before(&self, step: PublicationStep) -> Result<(), BlockProducerError> {
        if self.failing_step == Some(step) {
            return Err(BlockProducerError::Custom(format!(
                "injected before {step:?}"
            )));
        }
        Ok(())
    }

    async fn get_registered_l2_chain_ids(&self) -> Result<Vec<U256>, BlockProducerError> {
        if self.router_address == Address::zero() {
            info!("Router address is zero, no registered L2 chain IDs.");
            return Ok(Vec::new());
        }
        let calldata = encode_calldata("getRegisteredChainIds()", &[])?;

        let registered_chains = self
            .eth_client
            .call(self.router_address, calldata.into(), Overrides::default())
            .await?;
        let registered_chains = registered_chains.trim_start_matches("0x");
        let length = usize::from_str_radix(
            registered_chains
                .get(64..128)
                .ok_or(BlockProducerError::Custom(
                    "Failed to get length for registered chains".into(),
                ))?,
            16,
        )
        .map_err(|_| {
            BlockProducerError::Custom("Failed to parse length for registered chains".into())
        })?;

        let mut chain_ids = Vec::new();

        let mut index = 128;
        for _ in 0..length {
            let elem_hex =
                registered_chains
                    .get(index..index + 64)
                    .ok_or(BlockProducerError::Custom(
                        "Failed to get chain id hex".into(),
                    ))?;
            let chain_id = U256::from_str(elem_hex).map_err(|_| {
                BlockProducerError::Custom("Failed to get chain for registered chains".into())
            })?;
            chain_ids.push(chain_id);
            index += 64;
        }

        info!("Registered chains: {:?}", chain_ids);
        Ok(chain_ids)
    }
}

#[actor(protocol = BlockProducerProtocol)]
impl BlockProducer {
    #[expect(clippy::too_many_arguments)]
    pub async fn spawn(
        store: Store,
        rollup_store: StoreRollup,
        blockchain: Arc<Blockchain>,
        cfg: SequencerConfig,
        sequencer_state: SequencerState,
        router_address: Address,
        l2_gas_limit: u64,
        subscription_manager: Option<ActorRef<SubscriptionManager>>,
    ) -> Result<ActorRef<BlockProducer>, BlockProducerError> {
        let block_producer = Self::new(
            &cfg.block_producer,
            cfg.eth.rpc_url,
            store,
            rollup_store,
            blockchain,
            sequencer_state,
            router_address,
            l2_gas_limit,
            subscription_manager,
        )?;
        Ok(block_producer.with_options(Backend::Blocking).spawn()?)
    }

    #[started]
    async fn started(&mut self, _ctx: &Context<Self>) -> Init<Self> {
        // The first round runs before any other message.
        Init::continue_with(block_producer_protocol::Produce)
    }

    #[send_handler]
    async fn handle_produce(
        &mut self,
        _msg: block_producer_protocol::Produce,
        ctx: &Context<Self>,
    ) {
        if self.sequencer_state.can_produce()
            && let Err(err) = self.produce_block().await
        {
            error!("Block Producer Error: {err}");
            if self.store.l2_publication_stopped().await {
                ctx.stop();
                return;
            }
        }
        send_after(
            Duration::from_millis(self.block_time_ms),
            ctx.clone(),
            block_producer_protocol::Produce,
        );
    }

    #[send_handler]
    async fn handle_abort(&mut self, _msg: block_producer_protocol::Abort, ctx: &Context<Self>) {
        ctx.stop();
    }

    #[request_handler]
    async fn handle_health(
        &mut self,
        _msg: block_producer_protocol::Health,
        _ctx: &Context<Self>,
    ) -> BlockProducerHealth {
        BlockProducerHealth {
            sequencer_state: format!("{:?}", self.sequencer_state.status()),
            block_time_ms: self.block_time_ms,
            coinbase_address: self.coinbase_address,
            elasticity_multiplier: self.elasticity_multiplier,
        }
    }
}

#[cfg(all(test, feature = "ethrexdb"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sequencer::l1_committer::tests::{Harness, harness};
    use ethrex_blockchain::{BlockchainOptions, BlockchainType, L2Config};
    use ethrex_common::types::ELASTICITY_MULTIPLIER;
    use ethrex_storage::EngineType;
    use ethrex_storage_rollup::EngineTypeRollup;
    use std::path::Path;

    /// A producer on the store in `dir`, which is created or opened again.
    async fn producer(h: &Harness, dir: &Path) -> BlockProducer {
        let mut store = Store::new(dir, EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(h.genesis().clone()).await.unwrap();
        let rollup_store = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
        rollup_store.init().await.unwrap();
        let blockchain = Arc::new(Blockchain::new(
            store.clone(),
            BlockchainOptions {
                r#type: BlockchainType::L2(L2Config::default()),
                ..Default::default()
            },
        ));
        BlockProducer::new(
            &BlockProducerConfig {
                block_time_ms: 0,
                coinbase_address: Address::zero(),
                base_fee_vault_address: None,
                operator_fee_vault_address: None,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
            },
            vec![Url::parse("http://127.0.0.1:1").unwrap()],
            store,
            rollup_store,
            blockchain,
            ethrex_l2_common::sequencer_state::SequencerStatus::Sequencing.into(),
            Address::zero(),
            30_000_000,
            None,
        )
        .unwrap()
    }

    /// Produces a block once its timestamp can be greater than the one of the head: it has the time
    /// of the clock, in seconds.
    async fn produce(producer: &mut BlockProducer) -> Result<(), BlockProducerError> {
        let head = producer.store.get_latest_block_number().unwrap();
        let head = producer.store.get_block_header(head).unwrap().unwrap();
        while SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            <= head.timestamp
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        producer.produce_block().await
    }

    /// Whichever step of the publication fails, the block is gone, from the journal too, and
    /// another one takes its place without restarting the node.
    #[tokio::test]
    async fn a_block_can_be_produced_after_one_that_was_not_published() {
        let h = harness().await;
        for has_journal in [false, true] {
            for step in [
                PublicationStep::AccountUpdates,
                PublicationStep::Journal,
                PublicationStep::ForkChoice,
            ] {
                let context = format!("journal: {has_journal}, step: {step:?}");
                let dir = tempfile::tempdir().unwrap();
                let journal = dir.path().join("ethrexdb.journal");
                let mut producer = producer(&h, dir.path()).await;
                if has_journal {
                    producer.store.attach_l2_journal(&journal, true).unwrap();
                }
                produce(&mut producer).await.unwrap();
                let parent = producer.store.inline_merkle_v2_head_block();

                producer.failing_step = Some(step);
                // Twice, because what the first attempt leaves is what the second one finds.
                for _ in 0..2 {
                    let err = produce(&mut producer).await.unwrap_err().to_string();
                    assert!(err.starts_with("injected"), "{context}: {err}");
                    assert_eq!(
                        producer.store.inline_merkle_v2_head_block(),
                        parent,
                        "{context}"
                    );
                    assert_eq!(producer.store.get_latest_block_number().unwrap(), 1);
                }

                producer.failing_step = None;
                produce(&mut producer).await.unwrap();
                produce(&mut producer).await.unwrap();
                assert_eq!(
                    producer.store.get_latest_block_number().unwrap(),
                    3,
                    "{context}"
                );
            }
        }
    }

    #[tokio::test]
    async fn rejected_append_can_retry_but_lost_sync_ack_requires_replay() {
        let h = harness().await;
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("ethrexdb.journal");
        let mut node = producer(&h, dir.path()).await;
        node.store.attach_l2_journal(&journal, true).unwrap();
        node.failing_step = Some(PublicationStep::RejectedAppend);
        assert!(
            produce(&mut node)
                .await
                .unwrap_err()
                .to_string()
                .contains("partial write fault")
        );
        node.failing_step = None;
        produce(&mut node).await.unwrap();
        node.failing_step = Some(PublicationStep::LostSyncAck);
        assert!(produce(&mut node).await.is_err());
        assert!(node.store.lock_l2_publication().await.is_err());
        node.store.shutdown().await.unwrap();
        drop(node);
        let mut node = producer(&h, dir.path()).await;
        let pending = node.store.attach_l2_journal(&journal, false).unwrap();
        assert_eq!(pending.len(), 2);
        for block in pending {
            let hash = block.hash();
            node.blockchain
                .add_l2_block(block, Default::default())
                .unwrap();
            apply_fork_choice(&node.store, hash, hash, hash, None)
                .await
                .unwrap();
        }
        produce(&mut node).await.unwrap();
        assert_eq!(node.store.get_latest_block_number().unwrap(), 3);
    }

    #[tokio::test]
    async fn persistent_leader_follows_a_competing_peer_and_produces_again() {
        use crate::sequencer::state_updater::tests::change_leader;
        use ethrex_l2_common::sequencer_state::TrustedSequencer;
        use ethrex_p2p::rlpx::l2::{block_importer::L2BlockImporter, messages::NewBlock};
        let mut h = harness().await;
        h.build_blocks(1).await;
        let other = h.store().get_block_by_number(1).await.unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("ethrexdb.journal");
        let mut node = producer(&h, dir.path()).await;
        node.rollup_store =
            StoreRollup::new(&dir.path().join("rollup"), EngineTypeRollup::SQL).unwrap();
        node.rollup_store.init().await.unwrap();
        let store = node.store.clone();
        let sql = node.rollup_store.clone();
        let state = node.sequencer_state.clone();
        store.attach_l2_journal(&journal, true).unwrap();
        produce(&mut node).await.unwrap();
        let abandoned = store.get_block_header(1).unwrap().unwrap();
        assert_ne!(abandoned.hash(), other.hash());
        let batch = |header: &BlockHeader| ethrex_common::types::batch::Batch {
            number: 1,
            first_block: 1,
            last_block: 1,
            last_block_hash: Some(header.hash()),
            state_root: header.state_root,
            ..Default::default()
        };
        sql.seal_batch(batch(&abandoned)).await.unwrap();
        change_leader(&store, &sql, &state, node.blockchain.clone(), 0, false)
            .await
            .unwrap();
        assert!(!state.can_produce());
        assert_eq!(sql.get_batch_number().await.unwrap(), Some(0));
        assert_eq!(store.get_latest_block_number().unwrap(), 0);
        let signer = Address::repeat_byte(5);
        let importer = L2BlockImporter::new(state.clone(), TrustedSequencer::new(Some(signer)));
        importer
            .submit(
                0,
                NewBlock {
                    block: Arc::new(other.clone()),
                    fee_config: Default::default(),
                    signature: Default::default(),
                },
                signer,
            )
            .unwrap();
        use ethrexdb::block_journal::fault_hooks::{JournalFault, arm_fault};
        arm_fault(JournalFault::FailWritePartial);
        assert!(
            importer
                .import_ready_blocks(&store, &node.blockchain, &sql)
                .await
                .is_err()
        );
        assert!(importer.is_queued(1));
        assert_eq!(store.inline_merkle_v2_head_block().unwrap().0, 0);
        importer
            .import_ready_blocks(&store, &node.blockchain, &sql)
            .await
            .unwrap();
        assert_eq!(
            store.get_canonical_block_hash_sync(1).unwrap(),
            Some(other.hash())
        );
        let receipts = store.get_receipts_for_block(&other.hash()).await.unwrap();
        assert_eq!(receipts.len(), 1);
        sql.seal_batch(batch(&other.header)).await.unwrap();
        change_leader(&store, &sql, &state, node.blockchain.clone(), 1, true)
            .await
            .unwrap();
        assert!(state.can_produce());
        produce(&mut node).await.unwrap();
        let tip = store.get_block_header(2).unwrap().unwrap();
        assert_eq!(tip.parent_hash, other.hash());
        // The sealed native floor must reject a later attempt to discard SQL batch 1.
        store
            .checkpoint_inline_merkle_v2_through(other.hash())
            .unwrap();
        let err = change_leader(&store, &sql, &state, node.blockchain.clone(), 0, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("resync"), "{err}");
        assert!(store.l2_publication_stopped().await);
        assert_eq!(sql.get_batch_number().await.unwrap(), Some(1));
        assert!(store.pending_l2_rewind().unwrap().is_none());
        drop(node);
        store.shutdown().await.unwrap();
        drop(store);
        let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(h.genesis().clone()).await.unwrap();
        let pending = store.attach_l2_journal(&journal, false).unwrap();
        assert_eq!(pending.last().unwrap().hash(), tip.hash());
        assert_eq!(
            store.get_receipts_for_block(&other.hash()).await.unwrap(),
            receipts
        );
    }

    #[tokio::test]
    async fn successful_rewind_does_not_stop_concurrent_publishers() {
        let h = harness().await;
        let dir = tempfile::tempdir().unwrap();
        let node = producer(&h, dir.path()).await;
        let store = node.store.clone();
        let guard = store.lock_l2_publication().await.unwrap();
        store
            .begin_l2_rewind(0, &store.get_block_header(0).unwrap().unwrap())
            .unwrap();
        let other = store.clone();
        let waiter = tokio::spawn(async move { other.l2_publication_stopped().await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        store.complete_l2_rewind().unwrap();
        drop(guard);
        assert!(!waiter.await.unwrap());
    }

    #[tokio::test]
    async fn failed_rollback_sync_keeps_the_intent_until_reopen() {
        use ethrexdb::block_journal::fault_hooks::{JournalFault, arm_fault};
        let h = harness().await;
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("ethrexdb.journal");
        let mut node = producer(&h, dir.path()).await;
        node.store.attach_l2_journal(&journal, true).unwrap();
        produce(&mut node).await.unwrap();
        let genesis = node.store.get_block_header(0).unwrap().unwrap();
        arm_fault(JournalFault::FailSyncRollback);
        assert!(node.store.begin_l2_rewind(0, &genesis).is_err());
        assert_eq!(node.store.get_latest_block_number().unwrap(), 1);
        assert!(node.store.l2_recovery_required());
        drop(node);
        let mut node = producer(&h, dir.path()).await;
        assert_eq!(
            node.store.pending_l2_rewind().unwrap(),
            Some((0, genesis.hash(), true))
        );
        node.store
            .forkchoice_update(vec![], 0, genesis.hash(), Some(0), Some(0))
            .await
            .unwrap();
        node.store.attach_l2_journal(&journal, false).unwrap();
        node.store.apply_l2_rewind(&genesis).unwrap();
        node.store.complete_l2_rewind().unwrap();
        produce(&mut node).await.unwrap();
        assert_eq!(node.store.get_latest_block_number().unwrap(), 1);
    }

    /// The journal keeps the published blocks and never brings the other one back.
    #[tokio::test]
    async fn a_block_that_was_taken_back_is_not_replayed() {
        let h = harness().await;
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("ethrexdb.journal");
        {
            let mut producer = producer(&h, dir.path()).await;
            producer.store.attach_l2_journal(&journal, true).unwrap();
            produce(&mut producer).await.unwrap();
            producer.failing_step = Some(PublicationStep::ForkChoice);
            let err = produce(&mut producer).await.unwrap_err();
            assert!(err.to_string().starts_with("injected"), "{err}");
            producer.store.shutdown().await.unwrap();
        }
        // Block 1 wasn't sealed, so it is the only one left to replay.
        let producer = producer(&h, dir.path()).await;
        let blocks = producer.store.attach_l2_journal(&journal, false).unwrap();
        let numbers: Vec<_> = blocks.iter().map(|block| block.header.number).collect();
        assert_eq!(numbers, [1]);
    }

    /// An error after the block became canonical must not take it back.
    #[tokio::test]
    async fn a_canonical_block_is_kept_after_a_late_error() {
        let h = harness().await;
        let dir = tempfile::tempdir().unwrap();
        let mut producer = producer(&h, dir.path()).await;
        let journal = dir.path().join("ethrexdb.journal");
        producer.store.attach_l2_journal(&journal, true).unwrap();
        producer.failing_step = Some(PublicationStep::Acknowledgement);
        let err = produce(&mut producer).await.unwrap_err();
        assert!(err.to_string().starts_with("injected"), "{err}");
        assert_eq!(producer.store.get_latest_block_number().unwrap(), 1);
        assert_eq!(producer.store.inline_merkle_v2_head_block().unwrap().0, 1);

        producer.failing_step = None;
        produce(&mut producer).await.unwrap();
        assert_eq!(producer.store.get_latest_block_number().unwrap(), 2);
    }

    /// Published blocks are never dropped from the journal by a rollback, whoever asks for it.
    #[tokio::test]
    async fn a_published_block_in_the_journal_can_not_be_rolled_back() {
        let h = harness().await;
        let dir = tempfile::tempdir().unwrap();
        let mut producer = producer(&h, dir.path()).await;
        let journal = dir.path().join("ethrexdb.journal");
        producer.store.attach_l2_journal(&journal, true).unwrap();
        produce(&mut producer).await.unwrap();
        let parent = producer.store.inline_merkle_v2_head_block().unwrap();
        produce(&mut producer).await.unwrap();
        let head = producer.store.inline_merkle_v2_head_block().unwrap();

        let (number, hash, root) = head;
        let store = &producer.store;
        assert!(
            store
                .rollback_inline_merkle_v2_if_head(number, hash, root)
                .is_err()
        );
        let (number, hash, root) = parent;
        assert!(
            store
                .rollback_inline_merkle_v2_to_block(number, hash, root)
                .is_err()
        );
        assert_eq!(store.inline_merkle_v2_head_block(), Some(head));
    }
}
