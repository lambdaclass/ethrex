mod payload_builder;
use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainType,
    fork_choice::apply_fork_choice,
    payload::{BuildPayloadArgs, create_payload},
    validate_block_pre_execution,
};
use ethrex_common::H256;
use ethrex_common::{Address, NativeCrypto, U256};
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
    tasks::{Actor, ActorRef, ActorStart as _, Backend, Context, Handler, Response, send_after},
};
use tracing::{debug, error, info, warn};

use crate::{BlockProducerConfig, SequencerConfig};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus};

use std::str::FromStr;

use super::errors::BlockProducerError;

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
        })
    }

    pub async fn produce_block(&mut self) -> Result<(), BlockProducerError> {
        if self.store.is_inline_merkle_v2() {
            return Err(BlockProducerError::Custom(
                "L2 BlockProducer requires MPT state trie storage; EthrexDB hybrid backend is currently supported for L1 nodes only"
                    .to_string(),
            ));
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
        let payload_build_result = build_payload(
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
        let block_state_root = block_header.state_root;
        // Persist fee config BEFORE publishing the EthrexDB/trie commit so an async failure or
        // cancellation during this await never leaves a speculative commit active.
        self.store_fee_config_by_block(block_number).await?;
        let v2_gen_before = self.store.inline_merkle_v2_generation();
        self.blockchain
            .apply_and_store_block(block, &account_updates, execution_result)?;

        // Ownership guard spanning the post-commit async awaits (`store_account_updates` +
        // `apply_fork_choice`): if either errors or the future is cancelled before canonical FCU
        // commits `block_hash`, roll back EthrexDB's speculative head so subsequent production
        // retries on the unchanged canonical head can never stall.
        struct V2SpeculativePublishGuard<'a> {
            store: &'a Store,
            v2_gen_before: u64,
            block_number: u64,
            block_hash: H256,
            block_state_root: H256,
            disarmed: bool,
        }
        impl Drop for V2SpeculativePublishGuard<'_> {
            fn drop(&mut self) {
                if self.disarmed || !self.store.is_inline_merkle_v2() {
                    return;
                }
                if self
                    .store
                    .get_canonical_block_hash_sync(self.block_number)
                    .ok()
                    .flatten()
                    == Some(self.block_hash)
                {
                    return;
                }
                if let Ok(_v2_guard) = self.store.lock_v2_branch_mutation()
                    && self.store.inline_merkle_v2_generation() == self.v2_gen_before
                {
                    let _ = self.store.rollback_inline_merkle_v2_if_head(
                        self.block_number,
                        self.block_hash,
                        self.block_state_root,
                    );
                }
            }
        }
        let mut v2_publish_guard = V2SpeculativePublishGuard {
            store: &self.store,
            v2_gen_before,
            block_number,
            block_hash,
            block_state_root,
            disarmed: false,
        };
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

        self.rollup_store
            .store_account_updates_by_block_number(block_number, account_updates)
            .await?;

        // Make the new head be part of the canonical chain
        apply_fork_choice(&self.store, block_hash, block_hash, block_hash, None).await?;
        v2_publish_guard.disarmed = true;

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
    async fn store_fee_config_by_block(&self, block_number: u64) -> Result<(), BlockProducerError> {
        let BlockchainType::L2(l2_config) = &self.blockchain.options.r#type else {
            error!("Invalid blockchain type. Expected L2.");
            return Err(BlockProducerError::Custom("Invalid blockchain type".into()));
        };

        let fee_config = *l2_config
            .fee_config
            .read()
            .map_err(|_| BlockProducerError::Custom("Fee config lock was poisoned".to_string()))?;

        self.rollup_store
            .store_fee_config_by_block(block_number, fee_config)
            .await?;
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
        let actor_ref = block_producer.start_with_backend(Backend::Blocking);
        Ok(actor_ref)
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        let _ = ctx
            .send(block_producer_protocol::Produce)
            .inspect_err(|e| error!("Failed to send initial Produce: {e}"));
    }

    #[send_handler]
    async fn handle_produce(
        &mut self,
        _msg: block_producer_protocol::Produce,
        ctx: &Context<Self>,
    ) {
        if let SequencerStatus::Sequencing = self.sequencer_state.status() {
            let _ = self
                .produce_block()
                .await
                .inspect_err(|e| error!("Block Producer Error: {e}"));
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
