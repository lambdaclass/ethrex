use crate::{
    BlockProducerConfig, CommitterConfig, EthConfig, SequencerConfig,
    sequencer::{
        errors::CommitterError,
        utils::{
            self, batch_checkpoint_name, fetch_blocks_with_respective_fee_configs,
            get_git_commit_hash, read_trusted_block, system_now_ms,
        },
    },
};
use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions, BlockchainType, L2Config, error::ChainError,
};
use ethrex_common::utils::keccak;
use ethrex_common::{
    Address, H256, U256,
    types::{
        BLOB_BASE_FEE_UPDATE_FRACTION, BlobsBundle, Block, BlockNumber, Fork, Genesis,
        MIN_BASE_FEE_PER_BLOB_GAS, TxType, batch::Batch, blobs_bundle, fake_exponential,
        fee_config::FeeConfig, normalize_legacy_withdrawals,
    },
};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus};
use ethrex_l2_common::{
    calldata::Value,
    merkle_tree::compute_merkle_root,
    messages::{
        L2Message, get_balance_diffs, get_block_l1_messages, get_block_l2_out_messages,
        get_l1_message_hash,
    },
    privileged_transactions::{
        PRIVILEGED_TX_BUDGET, compute_privileged_transactions_hash, get_block_l1_in_messages,
        get_block_l2_in_messages,
    },
    prover::ProverInputData,
};
use ethrex_l2_rpc::signer::{Signer, SignerHealth};
use ethrex_l2_sdk::{
    build_generic_tx, calldata::encode_calldata, get_l1_active_fork, get_last_committed_batch,
    send_tx_bump_gas_exponential_backoff,
};
#[cfg(feature = "metrics")]
use ethrex_metrics::l2::metrics::{METRICS, MetricsBlockType};
use ethrex_metrics::metrics;
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::{
    clients::eth::{EthClient, Overrides},
    types::block_identifier::{BlockIdentifier, BlockTag},
};
use ethrex_storage::EngineType;
use ethrex_storage::Store;
use ethrex_storage_rollup::StoreRollup;
use ethrex_vm::BlockExecutionResult;
use rand::Rng;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::remove_dir_all,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

use super::{errors::BlobEstimationError, utils::random_duration};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Backend, Context, Handler, Response, send_after},
};

const COMMIT_FUNCTION_SIGNATURE_BASED: &str =
    "commitBatch(uint256,bytes32,bytes32,bytes32,bytes32,uint256,bytes32,bytes[])";
const COMMIT_FUNCTION_SIGNATURE: &str = "commitBatch(uint256,bytes32,bytes32,bytes32,bytes32,uint256,bytes32,(uint256,uint256,(address,address,address,uint256)[],bytes32[])[],(uint256,bytes32)[])";
/// Default wake up time for the committer to check if it should send a commit tx
const COMMITTER_DEFAULT_WAKE_TIME_MS: u64 = 60_000;

pub type CommitterActionResult = Result<(), String>;

#[protocol]
pub trait L1CommitterProtocol: Send + Sync {
    fn commit(&self) -> Result<(), ActorError>;
    fn abort(&self) -> Result<(), ActorError>;
    fn stop_committer(&self) -> Response<CommitterActionResult>;
    fn start_committer(&self, delay: u64) -> Response<CommitterActionResult>;
    fn health(&self) -> Response<Box<L1CommitterHealth>>;
}

pub struct L1Committer {
    eth_client: EthClient,
    blockchain: Arc<Blockchain>,
    on_chain_proposer_address: Address,
    timelock_address: Option<Address>,
    store: Store,
    rollup_store: StoreRollup,
    commit_time_ms: u64,
    batch_gas_limit: Option<u64>,
    arbitrary_base_blob_gas_price: u64,
    validium: bool,
    signer: Signer,
    based: bool,
    sequencer_state: SequencerState,
    /// Time to wait before checking if it should send a new batch
    committer_wake_up_ms: u64,
    /// Timestamp of last successful committed batch
    last_committed_batch_timestamp: u128,
    /// Last succesful committed batch number
    last_committed_batch: u64,
    /// Cancellation token for the next inbound Commit message
    cancellation_token: Option<CancellationToken>,
    /// Timestamp for Osaka activation on L1. This is used to determine which fork to use when generating blobs proofs.
    osaka_activation_time: Option<u64>,
    /// Elasticity multiplier for prover input generation
    elasticity_multiplier: u64,
    /// Git commit hash of the build
    git_commit_hash: String,
    /// Store containing the state checkpoint at the last committed batch.
    ///
    /// It is used to ensure state availability for batch preparation and
    /// witness generation.
    current_checkpoint_store: Store,
    /// Network genesis.
    ///
    /// It is used for creating checkpoints.
    genesis: Genesis,
    /// Directory where checkpoints are stored.
    checkpoints_dir: PathBuf,
    /// Delay before the first commit check after startup.
    first_wake_up_ms: u64,
}

#[derive(Clone, Serialize)]
pub struct L1CommitterHealth {
    rpc_healthcheck: BTreeMap<String, serde_json::Value>,
    commit_time_ms: u64,
    arbitrary_base_blob_gas_price: u64,
    validium: bool,
    based: bool,
    sequencer_state: String,
    committer_wake_up_ms: u64,
    last_committed_batch_timestamp: u128,
    last_committed_batch: u64,
    signer_status: SignerHealth,
    running: bool,
    on_chain_proposer_address: Address,
}

#[actor(protocol = L1CommitterProtocol)]
impl L1Committer {
    // --- Constructors ---

    #[expect(clippy::too_many_arguments)]
    pub async fn new(
        committer_config: &CommitterConfig,
        proposer_config: &BlockProducerConfig,
        eth_config: &EthConfig,
        blockchain: Arc<Blockchain>,
        store: Store,
        rollup_store: StoreRollup,
        based: bool,
        sequencer_state: SequencerState,
        genesis: Genesis,
        checkpoints_dir: PathBuf,
    ) -> Result<Self, CommitterError> {
        if store.is_inline_merkle_v2() {
            return Err(CommitterError::FailedToCreateCheckpoint(
                "L2 L1Committer requires MPT state trie storage for prover witness generation; EthrexDB hybrid backend is currently supported for L1 nodes only"
                    .to_string(),
            ));
        }
        let eth_client = EthClient::new_with_config(
            eth_config.rpc_url.clone(),
            eth_config.max_number_of_retries,
            eth_config.backoff_factor,
            eth_config.min_retry_delay,
            eth_config.max_retry_delay,
            Some(eth_config.maximum_allowed_max_fee_per_gas),
            Some(eth_config.maximum_allowed_max_fee_per_blob_gas),
        )?;
        let last_committed_batch =
            get_last_committed_batch(&eth_client, committer_config.on_chain_proposer_address)
                .await?;

        let checkpoint_path = checkpoints_dir.join(batch_checkpoint_name(last_committed_batch));
        let (current_checkpoint_store, _) = if checkpoint_path.exists() {
            Self::get_checkpoint_from_path(
                genesis.clone(),
                blockchain.options.clone(),
                &checkpoint_path,
                &rollup_store,
            )
            .await?
        } else {
            // Don't create a fake `checkpoint_batch_{N}` at startup when the node is not ready to
            // sequence/commit yet. We'll lazily create/rebuild the real checkpoint when needed.
            Self::get_checkpoint_from_path(
                genesis.clone(),
                blockchain.options.clone(),
                &checkpoints_dir.join(batch_checkpoint_name(0)),
                &rollup_store,
            )
            .await?
        };

        Ok(Self {
            eth_client,
            blockchain,
            on_chain_proposer_address: committer_config.on_chain_proposer_address,
            timelock_address: committer_config.timelock_address,
            store,
            rollup_store,
            commit_time_ms: committer_config.commit_time_ms,
            batch_gas_limit: committer_config.batch_gas_limit,
            arbitrary_base_blob_gas_price: committer_config.arbitrary_base_blob_gas_price,
            validium: committer_config.validium,
            signer: committer_config.signer.clone(),
            based,
            sequencer_state,
            committer_wake_up_ms: committer_config
                .commit_time_ms
                .min(COMMITTER_DEFAULT_WAKE_TIME_MS),
            last_committed_batch_timestamp: 0,
            last_committed_batch,
            cancellation_token: None,
            osaka_activation_time: eth_config.osaka_activation_time,
            elasticity_multiplier: proposer_config.elasticity_multiplier,
            git_commit_hash: get_git_commit_hash(),
            current_checkpoint_store,
            genesis,
            checkpoints_dir,
            first_wake_up_ms: committer_config.first_wake_up_time_ms,
        })
    }

    pub async fn spawn(
        store: Store,
        blockchain: Arc<Blockchain>,
        rollup_store: StoreRollup,
        cfg: SequencerConfig,
        sequencer_state: SequencerState,
        genesis: Genesis,
        checkpoints_dir: PathBuf,
    ) -> Result<ActorRef<L1Committer>, CommitterError> {
        let state = Self::new(
            &cfg.l1_committer,
            &cfg.block_producer,
            &cfg.eth,
            blockchain,
            store.clone(),
            rollup_store.clone(),
            cfg.based.enabled,
            sequencer_state,
            genesis,
            checkpoints_dir,
        )
        .await?;
        let actor_ref = state.start_with_backend(Backend::Blocking);
        Ok(actor_ref)
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        self.do_schedule_commit(self.first_wake_up_ms, ctx.clone());
    }

    // --- Send handlers ---

    #[send_handler]
    async fn handle_commit(&mut self, _msg: l1_committer_protocol::Commit, ctx: &Context<Self>) {
        if let SequencerStatus::Sequencing = self.sequencer_state.status() {
            let current_last_committed_batch =
                get_last_committed_batch(&self.eth_client, self.on_chain_proposer_address)
                    .await
                    .unwrap_or(self.last_committed_batch);
            let Some(current_time) = utils::system_now_ms() else {
                self.do_schedule_commit(self.committer_wake_up_ms, ctx.clone());
                return;
            };

            if current_last_committed_batch > self.last_committed_batch {
                info!(
                    l1_batch = current_last_committed_batch,
                    last_batch_registered = self.last_committed_batch,
                    "Committer was not aware of new L1 committed batches, updating internal state accordingly"
                );
                self.last_committed_batch = current_last_committed_batch;
                self.last_committed_batch_timestamp = current_time;
                self.do_schedule_commit(self.committer_wake_up_ms, ctx.clone());
                return;
            }

            let commit_time: u128 = self.commit_time_ms.into();
            let should_send_commitment =
                current_time - self.last_committed_batch_timestamp > commit_time;

            debug!(
                last_committed_batch_at = self.last_committed_batch_timestamp,
                will_send_commitment = should_send_commitment,
                last_committed_batch = self.last_committed_batch,
                "Committer woke up"
            );

            #[expect(clippy::collapsible_if)]
            if should_send_commitment {
                if self
                    .commit_next_batch_to_l1()
                    .await
                    .inspect_err(|e| error!("L1 Committer Error: {e}"))
                    .is_ok()
                {
                    self.last_committed_batch_timestamp = system_now_ms().unwrap_or(current_time);
                    self.last_committed_batch = current_last_committed_batch + 1;
                }
            }
        }
        if self.cancellation_token.is_some() {
            self.do_schedule_commit(self.committer_wake_up_ms, ctx.clone());
        }
    }

    #[send_handler]
    async fn handle_abort(&mut self, _msg: l1_committer_protocol::Abort, ctx: &Context<Self>) {
        if let Some(ct) = self.cancellation_token.take() {
            ct.cancel()
        };
        ctx.stop();
    }

    // --- Request handlers ---

    #[request_handler]
    async fn handle_stop_committer(
        &mut self,
        _msg: l1_committer_protocol::StopCommitter,
        _ctx: &Context<Self>,
    ) -> CommitterActionResult {
        if let Some(token) = self.cancellation_token.take() {
            token.cancel();
            info!("L1 committer stopped");
            Ok(())
        } else {
            warn!("L1 committer received stop command but it is already stopped");
            Err("Already stopped".to_string())
        }
    }

    #[request_handler]
    async fn handle_start_committer(
        &mut self,
        msg: l1_committer_protocol::StartCommitter,
        ctx: &Context<Self>,
    ) -> CommitterActionResult {
        if self.cancellation_token.is_none() {
            self.do_schedule_commit(msg.delay, ctx.clone());
            info!(
                "L1 committer restarted next commit will be sent in {}ms",
                msg.delay
            );
            Ok(())
        } else {
            warn!("L1 committer received start command but it is already running");
            Err("Already started".to_string())
        }
    }

    #[request_handler]
    async fn handle_health(
        &mut self,
        _msg: l1_committer_protocol::Health,
        _ctx: &Context<Self>,
    ) -> Box<L1CommitterHealth> {
        let rpc_urls = self.eth_client.test_urls().await;
        let signer_status = self.signer.health().await;

        Box::new(L1CommitterHealth {
            rpc_healthcheck: rpc_urls,
            commit_time_ms: self.commit_time_ms,
            arbitrary_base_blob_gas_price: self.arbitrary_base_blob_gas_price,
            validium: self.validium,
            based: self.based,
            sequencer_state: format!("{:?}", self.sequencer_state.status()),
            committer_wake_up_ms: self.committer_wake_up_ms,
            last_committed_batch_timestamp: self.last_committed_batch_timestamp,
            last_committed_batch: self.last_committed_batch,
            signer_status,
            running: self.cancellation_token.is_some(),
            on_chain_proposer_address: self.on_chain_proposer_address,
        })
    }

    // --- Private helpers ---

    async fn ensure_checkpoint_for_committed_batch(
        &mut self,
        last_committed_batch: u64,
        l1_fork: Fork,
    ) -> Result<bool, CommitterError> {
        if last_committed_batch == 0 {
            return Ok(true);
        }

        let expected_path = self
            .checkpoints_dir
            .join(batch_checkpoint_name(last_committed_batch));

        let current_path = self.current_checkpoint_store.get_store_directory()?;
        let expected_path_for_cmp =
            std::fs::canonicalize(&expected_path).unwrap_or(expected_path.clone());
        let current_path_for_cmp =
            std::fs::canonicalize(&current_path).unwrap_or(current_path.clone());
        if expected_path.exists() && current_path_for_cmp == expected_path_for_cmp {
            return Ok(true);
        }

        if expected_path.exists() {
            let (checkpoint_store, _) = Self::get_checkpoint_from_path(
                self.genesis.clone(),
                self.blockchain.options.clone(),
                &expected_path,
                &self.rollup_store,
            )
            .await?;
            self.current_checkpoint_store = checkpoint_store;
            return Ok(true);
        }

        let Some(batch) = self
            .rollup_store
            .get_batch(last_committed_batch, l1_fork)
            .await?
        else {
            warn!(
                "Missing sealed batch {} in rollup store; cannot rebuild checkpoint yet",
                last_committed_batch
            );
            return Ok(false);
        };

        let (checkpoint_store, checkpoint_blockchain) = self
            .create_checkpoint(&self.store, &expected_path, &self.rollup_store)
            .await?;

        regenerate_state(
            &checkpoint_store,
            &self.rollup_store,
            &checkpoint_blockchain,
            Some(batch.last_block),
        )
        .await?;

        self.current_checkpoint_store = checkpoint_store;
        Ok(true)
    }

    async fn commit_next_batch_to_l1(&mut self) -> Result<(), CommitterError> {
        info!("Running committer main loop");
        // Get the batch to commit
        let last_committed_batch_number =
            get_last_committed_batch(&self.eth_client, self.on_chain_proposer_address).await?;
        let batch_to_commit = last_committed_batch_number + 1;

        let l1_fork = get_l1_active_fork(&self.eth_client, self.osaka_activation_time)
            .await
            .map_err(CommitterError::EthClientError)?;

        if !self
            .ensure_checkpoint_for_committed_batch(last_committed_batch_number, l1_fork)
            .await?
        {
            return Ok(());
        }

        let batch = match self
            .rollup_store
            .get_batch(batch_to_commit, l1_fork)
            .await?
        {
            Some(batch) => {
                // Do this while the current checkpoint is still the state the batch
                // starts from: check_current_checkpoint moves it to the batch's end.
                self.ensure_prover_input(&batch).await?;
                // If we have the batch already sealed, we need to ensure the checkpoint
                // is available.
                self.check_current_checkpoint(&batch).await?;
                batch
            }
            None => {
                let Some(batch) = self.produce_batch(batch_to_commit).await? else {
                    // The batch is empty (there's no new blocks from last batch)
                    return Ok(());
                };
                batch
            }
        };

        info!(
            first_block = batch.first_block,
            last_block = batch.last_block,
            "Sending commitment for batch {}",
            batch.number,
        );

        match self.send_commitment(&batch).await {
            Ok(commit_tx_hash) => {
                metrics!(
                let _ = METRICS
                    .set_block_type_and_block_number(
                        MetricsBlockType::LastCommittedBlock,
                        batch.last_block,
                    )
                    .inspect_err(|e| {
                        tracing::error!(
                            "Failed to set metric: last committed block {}",
                            e.to_string()
                        )
                    });
                );

                self.rollup_store
                    .store_commit_tx_by_batch(batch.number, commit_tx_hash)
                    .await?;

                info!(
                    "Commitment sent for batch {}, with tx hash {commit_tx_hash:#x}.",
                    batch.number
                );
                Ok(())
            }
            Err(error) => Err(CommitterError::FailedToSendCommitment(format!(
                "Failed to send commitment for batch {}. first_block: {} last_block: {}: {error}",
                batch.number, batch.first_block, batch.last_block
            ))),
        }
    }

    async fn generate_one_time_checkpoint(
        &self,
        batch_number: u64,
    ) -> Result<(PathBuf, Store, Arc<Blockchain>), CommitterError> {
        let rand_suffix: u32 = rand::thread_rng().r#gen();
        let one_time_checkpoint_path = self.checkpoints_dir.join(format!(
            "temp_checkpoint_batch_{batch_number}_{rand_suffix}"
        ));

        let (one_time_checkpoint_store, one_time_new_checkpoint_blockchain) = self
            .create_checkpoint(
                &self.current_checkpoint_store,
                &one_time_checkpoint_path,
                &self.rollup_store,
            )
            .await?;

        Ok((
            one_time_checkpoint_path,
            one_time_checkpoint_store,
            one_time_new_checkpoint_blockchain,
        ))
    }

    fn remove_checkpoint_dir(&self, path: &Path) {
        if path.exists() {
            let _ = remove_dir_all(path).inspect_err(|e| {
                    error!(
                        "Failed to remove checkpoint directory at path {path:?}. Should be removed manually. Error: {}", e.to_string()
                    )
                });
        }
    }

    /// Ensure the checkpoint for the given batch is available locally
    /// If not, generate it by re-executing the blocks in the batch
    async fn check_current_checkpoint(&mut self, batch: &Batch) -> Result<(), CommitterError> {
        info!("Checking checkpoint for batch {}", batch.number);
        let batch_checkpoint_name = batch_checkpoint_name(batch.number);
        let expected_checkpoint_path = self.checkpoints_dir.join(&batch_checkpoint_name);

        let current_checkpoint_path = self.current_checkpoint_store.get_store_directory()?;

        if current_checkpoint_path == expected_checkpoint_path {
            info!(
                "Current checkpoint store is already at the expected path for batch {}: {:?}",
                batch.number, expected_checkpoint_path
            );
            return Ok(());
        }

        if !expected_checkpoint_path.exists() {
            info!(
                "Checkpoint for batch {} not found locally, generating it by re-executing the blocks in the batch",
                batch.number
            );
            self.current_checkpoint_store = self.generate_checkpoint_for_batch(batch).await?;
            return Ok(());
        }

        info!(
            "Checkpoint for batch {} is available at {:?}",
            batch.number, expected_checkpoint_path
        );

        // At this step, the checkpoint is available
        // We need to load it as the current checkpoint store
        let (new_checkpoint_store, _) = Self::get_checkpoint_from_path(
            self.genesis.clone(),
            self.blockchain.options.clone(),
            &expected_checkpoint_path,
            &self.rollup_store,
        )
        .await?;

        self.current_checkpoint_store = new_checkpoint_store;

        Ok(())
    }

    /// Generate the checkpoint for the given batch by re-executing the blocks in the batch
    async fn generate_checkpoint_for_batch(
        &mut self,
        batch: &Batch,
    ) -> Result<Store, CommitterError> {
        let (one_time_checkpoint_path, one_time_checkpoint_store, one_time_checkpoint_blockchain) =
            self.generate_one_time_checkpoint(batch.number).await?;

        let result = async {
            self.execute_batch_to_generate_checkpoint(
                batch,
                &one_time_checkpoint_store,
                one_time_checkpoint_blockchain,
            )
            .await?;

            let new_checkpoint_path = self
                .checkpoints_dir
                .join(batch_checkpoint_name(batch.number));
            self.create_checkpoint(
                &one_time_checkpoint_store,
                &new_checkpoint_path,
                &self.rollup_store,
            )
            .await
        }
        .await;

        drop(one_time_checkpoint_store);
        self.remove_checkpoint_dir(&one_time_checkpoint_path);
        let (new_checkpoint, _) = result?;
        Ok(new_checkpoint)
    }

    async fn execute_batch_to_generate_checkpoint(
        &self,
        batch: &Batch,
        one_time_checkpoint_store: &Store,
        one_time_checkpoint_blockchain: Arc<Blockchain>,
    ) -> Result<(), CommitterError> {
        info!("Generating missing checkpoint for batch {}", batch.number);

        // Fetch the blocks in the batch along with their respective fee configs
        let (blocks, fee_configs) = fetch_blocks_with_respective_fee_configs::<CommitterError>(
            batch,
            &self.store,
            &self.rollup_store,
        )
        .await?;

        let Some(last_block) = blocks.last() else {
            return Err(CommitterError::FailedToCreateCheckpoint(format!(
                "batch {} has no blocks (first_block {}, last_block {})",
                batch.number, batch.first_block, batch.last_block
            )));
        };

        if last_block.header.state_root != batch.state_root {
            return Err(CommitterError::FailedToCreateCheckpoint(format!(
                "batch {} state root {:#x} does not match block {} state root {:#x}",
                batch.number,
                batch.state_root,
                last_block.header.number,
                last_block.header.state_root
            )));
        }

        let checkpoint_head = one_time_checkpoint_store.get_latest_block_number()?;
        if batch.first_block > checkpoint_head.saturating_add(1) {
            return Err(CommitterError::FailedToCreateCheckpoint(format!(
                "batch {} starts at block {} but the checkpoint head is block {}",
                batch.number, batch.first_block, checkpoint_head
            )));
        }

        // Re-execute the blocks in the batch to recreate the checkpoint
        for (i, block) in blocks.iter().enumerate() {
            // Update blockchain with the block's fee config
            let fee_config = fee_configs.get(i).ok_or(ChainError::WitnessGeneration(
                "FeeConfig not found for witness generation".to_string(),
            ))?;

            let BlockchainType::L2(l2_config) = &one_time_checkpoint_blockchain.options.r#type
            else {
                return Err(ChainError::WitnessGeneration(
                    "Invalid blockchain type. Expected L2.".to_string(),
                ))?;
            };

            {
                let mut fee_config_guard = l2_config.fee_config.write().map_err(|_poison_err| {
                    ChainError::WitnessGeneration("Fee config lock was poisoned.".to_string())
                })?;

                *fee_config_guard = *fee_config;
            }

            one_time_checkpoint_blockchain.add_block_pipeline(block.clone(), None)?;
        }

        let canonical_blocks = blocks
            .iter()
            .map(|block| (block.header.number, block.hash()))
            .collect();
        one_time_checkpoint_store
            .forkchoice_update(
                canonical_blocks,
                last_block.header.number,
                last_block.hash(),
                None,
                None,
            )
            .await?;

        Ok(())
    }

    async fn produce_batch(&mut self, batch_number: u64) -> Result<Option<Batch>, CommitterError> {
        let last_committed_blocks = self
            .rollup_store
            .get_block_numbers_by_batch(batch_number-1)
            .await?
            .ok_or(
                CommitterError::RetrievalError(format!("Failed to get batch with batch number {}. Batch is missing when it should be present. This is a bug", batch_number))
            )?;
        let last_block = last_committed_blocks
            .last()
            .ok_or(CommitterError::RetrievalError(format!(
                "Last committed batch ({}) doesn't have any blocks. This is probably a bug.",
                batch_number
            )))?;
        let first_block_to_commit = last_block + 1;

        // For re-execution we need to use a checkpoint to the previous state
        // (i.e. checkpoint of the state to the latest block from the previous
        // batch, or the state of the genesis if this is the first batch).
        // We already have this initial checkpoint as part of the L1Committer
        // struct, but we need to create a one-time copy of it because
        // we still need to use the current checkpoint store later for witness
        // generation.
        let (
            one_time_checkpoint_path,
            one_time_checkpoint_store,
            one_time_new_checkpoint_blockchain,
        ) = self.generate_one_time_checkpoint(batch_number).await?;

        // Try to prepare batch
        let result = self
            .prepare_batch_from_block(
                *last_block,
                batch_number,
                one_time_checkpoint_store.clone(),
                one_time_new_checkpoint_blockchain,
            )
            .await
            .inspect_err(|_| self.remove_checkpoint_dir(&one_time_checkpoint_path))?;

        let Some((
            blobs_bundle,
            new_state_root,
            l1_out_message_hashes,
            l2_messages,
            l1_in_messages_rolling_hash,
            l2_in_message_rolling_hashes,
            last_block_of_batch,
            non_privileged_transactions,
        )) = result
        else {
            self.remove_checkpoint_dir(&one_time_checkpoint_path);
            return Ok(None);
        };

        let balance_diffs = get_balance_diffs(&l2_messages);

        let batch = Batch {
            number: batch_number,
            first_block: first_block_to_commit,
            last_block: last_block_of_batch,
            state_root: new_state_root,
            l1_in_messages_rolling_hash,
            l2_in_message_rolling_hashes,
            l1_out_message_hashes,
            balance_diffs,
            blobs_bundle,
            non_privileged_transactions,
            commit_tx: None,
            verify_tx: None,
        };

        info!(
            first_block = batch.first_block,
            last_block = batch.last_block,
            "Generating and storing witness for batch {}",
            batch.number,
        );

        let batch_prover_input = self.generate_batch_prover_input(&batch).await?;

        self.rollup_store
            .seal_batch_with_prover_input(batch.clone(), &self.git_commit_hash, batch_prover_input)
            .await?;

        // Create the next checkpoint from the one-time checkpoint used
        let new_checkpoint_path = self
            .checkpoints_dir
            .join(batch_checkpoint_name(batch_number));
        let (new_checkpoint_store, _) = self
            .create_checkpoint(
                &one_time_checkpoint_store,
                &new_checkpoint_path,
                &self.rollup_store,
            )
            .await?;

        // We need to update the current checkpoint after generating the witness
        // with it, and before sending the commitment.
        // The actual checkpoint store directory is not pruned until the batch
        // it served in is verified on L1.
        // The reference to the previous checkpoint is lost after this operation,
        // but the directory is not deleted until the batch it serves in is verified
        // on L1.
        self.current_checkpoint_store = new_checkpoint_store;

        self.remove_checkpoint_dir(&one_time_checkpoint_path);

        Ok(Some(batch))
    }

    async fn prepare_batch_from_block(
        &self,
        mut last_added_block_number: BlockNumber,
        batch_number: u64,
        checkpoint_store: Store,
        checkpoint_blockchain: Arc<Blockchain>,
    ) -> Result<
        Option<(
            BlobsBundle,
            H256,
            Vec<H256>,
            Vec<L2Message>,
            H256,
            Vec<(u64, H256)>,
            BlockNumber,
            u64,
        )>,
        CommitterError,
    > {
        let first_block_of_batch = last_added_block_number + 1;
        let mut blobs_bundle = BlobsBundle::default();

        let mut acc_l1_in_messages = vec![];
        let mut acc_l2_in_messages = vec![];
        let mut l1_out_message_hashes = vec![];
        let mut acc_l2_out_messages = vec![];
        let mut acc_non_privileged_transactions = 0;
        let mut l1_in_message_hashes = vec![];
        let mut l2_in_message_hashes = BTreeMap::new();
        let mut new_state_root = H256::default();
        let mut acc_gas_used = 0_u64;
        let mut acc_blocks = vec![];
        let mut current_blocks = vec![];
        let mut current_fee_configs = vec![];

        let mut tx_count = 0_u64;
        #[cfg(feature = "metrics")]
        let mut blob_size = 0_usize;
        #[cfg(feature = "metrics")]
        let mut batch_gas_used = 0_u64;
        // The batch's wall-clock span runs from the parent of its first block to
        // its last block, so it covers every block interval in the batch. The
        // genesis timestamp says nothing about when block 1 was built, so the
        // first batch of a chain reports no span.
        let batch_parent_timestamp = if last_added_block_number == 0 {
            None
        } else {
            self.store
                .get_block_header(last_added_block_number)?
                .map(|header| header.timestamp)
        };
        let mut batch_last_timestamp = None;

        info!("Preparing batch from block {first_block_of_batch}, {batch_number}");

        loop {
            let block_to_commit_number = last_added_block_number + 1;

            // Get potential block to include in the batch
            // Here it is ok to fetch the blocks from the main store and not from
            // the checkpoint because the blocks will be available. We only need
            // the checkpoint for re-execution, this is during witness generation
            // in generate_and_store_batch_prover_input and for later in this
            // function.
            // Read through `read_trusted_block`, not directly from the store:
            // the blocks encoded into the blob here have to stay byte-identical
            // to the ones the prover input is built from, and that helper is the
            // single place the legacy body shape is normalized.
            let Some(potential_batch_block) =
                read_trusted_block(&self.store, block_to_commit_number)
                    .await
                    .map_err(CommitterError::from)?
            else {
                debug!("No new block to commit, skipping..");
                break;
            };

            let current_block_gas_used = potential_batch_block.header.gas_used;

            // Check if adding this block would exceed the batch gas limit
            if self.batch_gas_limit.is_some_and(|batch_gas_limit| {
                acc_gas_used + current_block_gas_used > batch_gas_limit
            }) {
                debug!(
                    "Batch gas limit reached. Any remaining blocks will be processed in the next batch"
                );
                break;
            }

            // Get block transactions and receipts
            let mut txs = vec![];
            let mut receipts = vec![];
            for (index, tx) in potential_batch_block.body.transactions.iter().enumerate() {
                let receipt = self
                    .store
                    .get_receipt(block_to_commit_number, index.try_into()?)
                    .await?
                    .ok_or(CommitterError::RetrievalError(
                        "Transactions in a block should have a receipt".to_owned(),
                    ))?;
                txs.push(tx.clone());
                receipts.push(receipt);
            }

            // Get block messages and privileged transactions
            let l1_out_messages = get_block_l1_messages(&receipts);
            let l2_out_messages =
                get_block_l2_out_messages(&receipts, self.store.get_chain_config().chain_id);
            let l1_in_messages =
                get_block_l1_in_messages(&txs, self.store.get_chain_config().chain_id);
            let l2_in_messages =
                get_block_l2_in_messages(&txs, self.store.get_chain_config().chain_id);

            // Get block account updates.
            if let Some(account_updates) = self
                .rollup_store
                .get_account_updates_by_block_number(block_to_commit_number)
                .await?
            {
                // The checkpoint store's state corresponds to the parent state of
                // the first block of the batch. Therefore, we need to apply the
                // account updates of each block as we go, to be able to continue
                // re-executing the next blocks in the batch.
                checkpoint_blockchain.apply_and_store_block(
                    potential_batch_block.clone(),
                    &account_updates,
                    BlockExecutionResult {
                        receipts,
                        requests: vec![],
                        // Use the block header's gas_used
                        block_gas_used: potential_batch_block.header.gas_used,
                        burned_fees: None,
                        tx_gas_breakdowns: Vec::new(),
                        precomputed_receipts_root_and_bloom: None,
                    },
                )?;
            } else {
                warn!(
                    "Could not find execution cache result for block {}, falling back to re-execution",
                    last_added_block_number + 1
                );

                // Update blockchain with the block's fee config
                let fee_config = self
                    .rollup_store
                    .get_fee_config_by_block(block_to_commit_number)
                    .await?
                    .ok_or(CommitterError::FailedToGetInformationFromStorage(
                        "Failed to get fee config for re-execution".to_owned(),
                    ))?;

                let BlockchainType::L2(l2_config) = &checkpoint_blockchain.options.r#type else {
                    return Err(ChainError::WitnessGeneration(
                        "Invalid blockchain type. Expected L2.".to_string(),
                    ))?;
                };

                {
                    let mut fee_config_guard =
                        l2_config.fee_config.write().map_err(|_poison_err| {
                            ChainError::WitnessGeneration(
                                "Fee config lock was poisoned.".to_string(),
                            )
                        })?;

                    *fee_config_guard = fee_config;
                }

                checkpoint_blockchain.add_block_pipeline(potential_batch_block.clone(), None)?
            };

            // Accumulate block data with the rest of the batch.
            acc_l1_in_messages.extend(l1_in_messages.clone());
            acc_l2_in_messages.extend(l2_in_messages.clone());

            let l1_in_messages_len: u64 = acc_l1_in_messages.len().try_into()?;
            let l2_in_messages_len: u64 = acc_l2_in_messages.len().try_into()?;
            if l1_in_messages_len + l2_in_messages_len > PRIVILEGED_TX_BUDGET {
                warn!(
                    "Privileged transactions budget exceeded. Any remaining blocks will be processed in the next batch."
                );
                // Break loop. Use the previous generated blobs_bundle.
                break;
            }

            let result = if !self.validium {
                // Prepare blob
                let fee_config = self
                    .rollup_store
                    .get_fee_config_by_block(block_to_commit_number)
                    .await?
                    .ok_or(CommitterError::FailedToGetInformationFromStorage(
                        "Failed to get fee config for re-execution".to_owned(),
                    ))?;

                current_blocks.push(potential_batch_block.clone());
                current_fee_configs.push(fee_config);
                let l1_fork =
                    get_l1_active_fork(&self.eth_client, self.osaka_activation_time).await?;

                generate_blobs_bundle(&current_blocks, &current_fee_configs, l1_fork)
            } else {
                Ok((BlobsBundle::default(), 0_usize))
            };

            let Ok((bundle, latest_blob_size)) = result else {
                if block_to_commit_number == first_block_of_batch {
                    return Err(CommitterError::Unreachable(
                        "Not enough blob space for a single block batch. This means a block was incorrectly produced.".to_string(),
                    ));
                }
                warn!(
                    "Batch size limit reached. Any remaining blocks will be processed in the next batch."
                );
                // Break loop. Use the previous generated blobs_bundle.
                break;
            };

            trace!("Got bundle, latest blob size {latest_blob_size}");

            // Save current blobs_bundle and continue to add more blocks.
            blobs_bundle = bundle;

            // The block is in the batch only from here on: a block that does not
            // fit the blob is read and then dropped above, so counting it earlier
            // would attribute its transactions and gas to this batch.
            tx_count += u64::try_from(txs.len())
                .inspect_err(|_| tracing::error!("Failed to collect metric tx count"))
                .unwrap_or(0);
            batch_last_timestamp = Some(potential_batch_block.header.timestamp);
            metrics!(
                blob_size = latest_blob_size;
                batch_gas_used += potential_batch_block.header.gas_used;
            );

            l1_in_message_hashes.extend(
                l1_in_messages
                    .iter()
                    .filter_map(|tx| tx.get_privileged_hash())
                    .collect::<Vec<H256>>(),
            );

            for tx in l2_in_messages {
                let tx_hash = tx
                    .get_privileged_hash()
                    .ok_or(CommitterError::InvalidPrivilegedTransaction)?;
                l2_in_message_hashes
                    .entry(tx.chain_id)
                    .or_insert_with(Vec::new)
                    .push(tx_hash);
            }

            l1_out_message_hashes.extend(l1_out_messages.iter().map(get_l1_message_hash));
            acc_l2_out_messages.extend(l2_out_messages);

            acc_non_privileged_transactions += potential_batch_block
                .body
                .transactions
                .iter()
                .filter(|tx| !tx.is_privileged())
                .count();

            new_state_root = checkpoint_store
                .state_trie(potential_batch_block.hash())?
                .ok_or(CommitterError::FailedToGetInformationFromStorage(
                    "Failed to get state root from storage".to_owned(),
                ))?
                .hash_no_commit(&ethrex_common::NativeCrypto);

            last_added_block_number += 1;
            acc_gas_used += current_block_gas_used;
            acc_blocks.push((last_added_block_number, potential_batch_block.hash()));
        } // end loop

        if acc_blocks.is_empty() {
            debug!("No new blocks were available to build batch {batch_number}, skipping it");
            return Ok(None);
        }

        metrics!(if let (Ok(privileged_transaction_count), Ok(messages_count)) = (
                l1_in_message_hashes.len().try_into(),
                l1_out_message_hashes.len().try_into()
            ) {
                let _ = self
                    .rollup_store
                    .update_operations_count(tx_count, privileged_transaction_count, messages_count)
                    .await
                    .inspect_err(|e| {
                        tracing::error!("Failed to update operations metric: {}", e.to_string())
                    });
            }
            #[allow(clippy::as_conversions)]
            let blob_usage_percentage = blob_size as f64 * 100_f64 / ethrex_common::types::BYTES_PER_BLOB_F64;
            let batch_gas_used = batch_gas_used.try_into()?;
            let batch_size = (last_added_block_number - first_block_of_batch + 1).try_into()?;
            let tx_count = tx_count.try_into()?;
            METRICS.set_blob_usage_percentage(blob_usage_percentage);
            METRICS.set_batch_gas_used(batch_number, batch_gas_used)?;
            METRICS.set_batch_size(batch_number, batch_size)?;
            METRICS.set_batch_tx_count(batch_number, tx_count)?;
        );

        // Block timestamps have second resolution, so this is the sustained rate
        // over the batch, not a per-block figure.
        let batch_span_seconds = batch_last_timestamp
            .zip(batch_parent_timestamp)
            .map(|(last, parent)| last.saturating_sub(parent))
            .filter(|seconds| *seconds > 0);
        #[allow(clippy::as_conversions)]
        let batch_tps = batch_span_seconds.map(|seconds| tx_count as f64 / seconds as f64);
        match batch_span_seconds.zip(batch_tps) {
            Some((seconds, tps)) => info!(
                "Batch {batch_number} holds blocks {first_block_of_batch}..={last_added_block_number}: {tx_count} transactions in {seconds} s, tps {tps:.1}"
            ),
            None => info!(
                "Batch {batch_number} holds blocks {first_block_of_batch}..={last_added_block_number}: {tx_count} transactions"
            ),
        }

        info!(
            "Added {} privileged to the batch",
            l1_in_message_hashes.len() + l2_in_message_hashes.len()
        );

        let l1_in_messages_rolling_hash =
            compute_privileged_transactions_hash(l1_in_message_hashes)?;
        let mut l2_in_message_rolling_hashes = Vec::new();
        for (chain_id, hashes) in &l2_in_message_hashes {
            let rolling_hash = compute_privileged_transactions_hash(hashes.clone())?;
            l2_in_message_rolling_hashes.push((*chain_id, rolling_hash));
        }

        let last_block_hash = acc_blocks
            .last()
            .ok_or(CommitterError::Unreachable(
                "There should always be blocks".to_string(),
            ))?
            .1;

        checkpoint_store
            .forkchoice_update(
                acc_blocks,
                last_added_block_number,
                last_block_hash,
                None,
                None,
            )
            .await?;

        Ok(Some((
            blobs_bundle,
            new_state_root,
            l1_out_message_hashes,
            acc_l2_out_messages,
            l1_in_messages_rolling_hash,
            l2_in_message_rolling_hashes,
            last_added_block_number,
            acc_non_privileged_transactions.try_into()?,
        )))
    }

    /// A batch can be sealed by a different build than the one committing it: the
    /// one that ran before an upgrade, or the sequencer this node synced it from.
    /// Its prover input then exists only for that build's version, and provers of
    /// this version would never get it, so generate and store one for this version.
    async fn ensure_prover_input(&self, batch: &Batch) -> Result<(), CommitterError> {
        if self
            .rollup_store
            .get_prover_input_by_batch_and_version(batch.number, &self.git_commit_hash)
            .await?
            .is_some()
        {
            return Ok(());
        }
        info!(
            "Batch {} was sealed without a prover input for version {}, generating it",
            batch.number, self.git_commit_hash
        );
        let prover_input = self.generate_batch_prover_input(batch).await?;
        self.rollup_store
            .store_prover_input_by_batch_and_version(
                batch.number,
                &self.git_commit_hash,
                prover_input,
            )
            .await?;
        Ok(())
    }

    async fn generate_batch_prover_input(
        &self,
        batch: &Batch,
    ) -> Result<ProverInputData, CommitterError> {
        if let Some(prover_input) = self
            .rollup_store
            .get_prover_input_by_batch_and_version(batch.number, &self.git_commit_hash)
            .await?
        {
            info!(
                "Prover input for batch {} and version {} already exists, skipping generation",
                batch.number, self.git_commit_hash
            );
            return Ok(prover_input);
        }

        let (blocks, fee_configs) = fetch_blocks_with_respective_fee_configs::<CommitterError>(
            batch,
            &self.store,
            &self.rollup_store,
        )
        .await?;

        let (one_time_checkpoint_path, _, one_time_checkpoint_blockchain) =
            self.generate_one_time_checkpoint(batch.number).await?;

        let result = one_time_checkpoint_blockchain
            .generate_witness_for_blocks_with_fee_configs(&blocks, Some(&fee_configs))
            .await
            .map_err(CommitterError::FailedToGenerateBatchWitness);

        self.remove_checkpoint_dir(&one_time_checkpoint_path);

        let batch_witness = result?;

        // We still need to differentiate the validium case because for validium
        // we are generating the BlobsBundle with BlobsBundle::default which
        // sets the commitments and proofs to empty vectors.
        let (blob_commitment, blob_proof) = if self.validium {
            ([0; 48], [0; 48])
        } else {
            let BlobsBundle {
                commitments,
                proofs,
                blobs,
                ..
            } = &batch.blobs_bundle;

            let l1_fork = get_l1_active_fork(&self.eth_client, self.osaka_activation_time)
                .await
                .map_err(CommitterError::EthClientError)?;

            let commitment = commitments
                .last()
                .cloned()
                .ok_or_else(|| CommitterError::MissingBlob(batch.number))?;

            // The prover takes a single proof even for Osaka type proofs, so if
            // the committer generated Osaka type proofs (cell proofs), we need
            // to create a BlobsBundle from the blobs specifying a pre-Osaka
            // fork to get a single proof for the entire blob.
            // If we are pre-Osaka, we already have a single proof in the
            // previously generated bundle
            let proof = if l1_fork < Fork::Osaka {
                proofs
                    .first()
                    .cloned()
                    .ok_or_else(|| CommitterError::MissingBlob(batch.number))?
            } else {
                BlobsBundle::create_from_blobs(blobs, Some(0))?
                    .proofs
                    .first()
                    .cloned()
                    .ok_or_else(|| CommitterError::MissingBlob(batch.number))?
            };

            (commitment, proof)
        };

        let prover_input = ProverInputData {
            blocks,
            execution_witness: batch_witness,
            elasticity_multiplier: self.elasticity_multiplier,
            blob_commitment,
            blob_proof,
            fee_configs,
        };

        Ok(prover_input)
    }

    /// Creates a checkpoint of the given store at the specified path.
    ///
    /// This function performs the following steps:
    /// 1. Creates a checkpoint of the provided store at the specified path.
    /// 2. Initializes a new store and blockchain for the checkpoint.
    /// 3. Regenerates the head state in the checkpoint store.
    /// 4. TODO: Validates that the checkpoint contains the needed state root.
    async fn create_checkpoint(
        &self,
        checkpointee: &Store,
        path: &Path,
        rollup_store: &StoreRollup,
    ) -> Result<(Store, Arc<Blockchain>), CommitterError> {
        checkpointee.wait_for_persistence_idle().await?;
        let existed = path.exists();
        let result: Result<_, CommitterError> = async {
            checkpointee.create_checkpoint(path)?;
            Self::get_checkpoint_from_path(
                self.genesis.clone(),
                self.blockchain.options.clone(),
                path,
                rollup_store,
            )
            .await
        }
        .await;
        if result.is_err() && !existed {
            self.remove_checkpoint_dir(path);
        }
        result
    }

    /// Returns a checkpoint store and blockchain from the given path.
    /// If the path does not exist, it creates a new store with the genesis state (this,
    /// should only happen on the very first run).
    async fn get_checkpoint_from_path(
        genesis: Genesis,
        mut blockchain_opts: BlockchainOptions,
        path: &Path,
        rollup_store: &StoreRollup,
    ) -> Result<(Store, Arc<Blockchain>), CommitterError> {
        if path.join("ethrexdb.dat").exists() {
            return Err(CommitterError::FailedToCreateCheckpoint(format!(
                "checkpoint at {} uses EthrexDB hybrid state (ethrexdb.dat), which is currently supported for L1 nodes only; L2 prover checkpoints require MPT state trie storage",
                path.display()
            )));
        }
        #[cfg(feature = "rocksdb")]
        let engine_type = EngineType::RocksDB;
        #[cfg(not(feature = "rocksdb"))]
        let engine_type = EngineType::InMemory;

        if !path.exists() {
            info!("Creating genesis checkpoint at path {path:?}");
        }

        let checkpoint_store = {
            let mut checkpoint_store_inner = Store::new(path, engine_type)?;

            checkpoint_store_inner.add_initial_state(genesis).await?;

            checkpoint_store_inner
        };

        // Here we override the blockchain type with a default config
        // to avoid using the same `Arc<Mutex>` from the main blockchain.
        // It is fine to use the default L2Config since the corresponding
        // one for each block is fetched from the rollup store during head state regeneration.
        blockchain_opts.r#type = BlockchainType::L2(L2Config::default());

        let checkpoint_blockchain =
            Arc::new(Blockchain::new(checkpoint_store.clone(), blockchain_opts));

        regenerate_state(
            &checkpoint_store,
            rollup_store,
            &checkpoint_blockchain,
            None,
        )
        .await?;

        Ok((checkpoint_store, checkpoint_blockchain))
    }

    async fn send_commitment(&mut self, batch: &Batch) -> Result<H256, CommitterError> {
        let l1_messages_merkle_root = compute_merkle_root(&batch.l1_out_message_hashes);
        let last_block_hash = get_last_block_hash(&self.store, batch.last_block)?;
        let commit_hash_bytes = keccak(self.git_commit_hash.as_bytes());

        let mut calldata_values = vec![
            Value::Uint(U256::from(batch.number)),
            Value::FixedBytes(batch.state_root.0.to_vec().into()),
            Value::FixedBytes(l1_messages_merkle_root.0.to_vec().into()),
            Value::FixedBytes(batch.l1_in_messages_rolling_hash.0.to_vec().into()),
            Value::FixedBytes(last_block_hash.0.to_vec().into()),
            Value::Uint(U256::from(batch.non_privileged_transactions)),
        ];

        let (commit_function_signature, values) = if self.based {
            let mut encoded_blocks: Vec<Bytes> = Vec::new();

            let (blocks, _) = fetch_blocks_with_respective_fee_configs::<CommitterError>(
                batch,
                &self.store,
                &self.rollup_store,
            )
            .await?;

            for block in blocks {
                encoded_blocks.push(block.encode_to_vec().into());
            }

            calldata_values.push(Value::FixedBytes(commit_hash_bytes.0.to_vec().into()));
            calldata_values.push(Value::Array(
                encoded_blocks.into_iter().map(Value::Bytes).collect(),
            ));

            (COMMIT_FUNCTION_SIGNATURE_BASED, calldata_values)
        } else {
            let balance_diff_values: Vec<Value> = batch
                .balance_diffs
                .iter()
                .map(|d| {
                    let per_token: Vec<Value> = d
                        .value_per_token
                        .iter()
                        .map(|value_per_token| {
                            Value::Tuple(vec![
                                Value::Address(value_per_token.token_l1),
                                Value::Address(value_per_token.token_src_l2),
                                Value::Address(value_per_token.token_dst_l2),
                                Value::Uint(value_per_token.value),
                            ])
                        })
                        .collect();
                    let message_hashes: Vec<Value> = d
                        .message_hashes
                        .iter()
                        .map(|h| Value::FixedBytes(h.0.to_vec().into()))
                        .collect();
                    Value::Tuple(vec![
                        Value::Uint(d.chain_id),
                        Value::Uint(d.value),
                        Value::Array(per_token),
                        Value::Array(message_hashes),
                    ])
                })
                .collect();

            let l2_in_message_rolling_hashes_values: Vec<Value> = batch
                .l2_in_message_rolling_hashes
                .iter()
                .map(|(chain_id, hash)| {
                    Value::Tuple(vec![
                        Value::Uint(U256::from(*chain_id)),
                        Value::FixedBytes(hash.0.to_vec().into()),
                    ])
                })
                .collect();

            calldata_values.push(Value::FixedBytes(commit_hash_bytes.0.to_vec().into()));
            calldata_values.push(Value::Array(balance_diff_values));
            calldata_values.push(Value::Array(l2_in_message_rolling_hashes_values));
            (COMMIT_FUNCTION_SIGNATURE, calldata_values)
        };

        let calldata = encode_calldata(commit_function_signature, &values)?;

        let gas_price = self
            .eth_client
            .get_gas_price_with_extra(20)
            .await?
            .try_into()
            .map_err(|_| {
                CommitterError::ConversionError("Failed to convert gas_price to a u64".to_owned())
            })?;

        let target_address = if !self.based {
            self.timelock_address
                .ok_or(CommitterError::UnexpectedError(
                    "Timelock address is not set".to_string(),
                ))?
        } else {
            self.on_chain_proposer_address
        };

        // Validium: EIP1559 Transaction.
        // Rollup: EIP4844 Transaction -> For on-chain Data Availability.
        let tx = if !self.validium {
            info!("L2 is in rollup mode, sending EIP-4844 (including blob) tx to commit block");
            let le_bytes = estimate_blob_gas(
                &self.eth_client,
                self.arbitrary_base_blob_gas_price,
                20, // 20% of headroom
            )
            .await?
            .to_little_endian();

            let gas_price_per_blob = U256::from_little_endian(&le_bytes);

            build_generic_tx(
                &self.eth_client,
                TxType::EIP4844,
                target_address,
                self.signer.address(),
                calldata.into(),
                Overrides {
                    from: Some(self.signer.address()),
                    gas_price_per_blob: Some(gas_price_per_blob),
                    max_fee_per_gas: Some(gas_price),
                    max_priority_fee_per_gas: Some(gas_price),
                    blobs_bundle: Some(batch.blobs_bundle.clone()),
                    wrapper_version: Some(batch.blobs_bundle.version),
                    ..Default::default()
                },
            )
            .await
            .map_err(CommitterError::from)?
        } else {
            info!("L2 is in validium mode, sending EIP-1559 (no blob) tx to commit block");
            build_generic_tx(
                &self.eth_client,
                TxType::EIP1559,
                target_address,
                self.signer.address(),
                calldata.into(),
                Overrides {
                    from: Some(self.signer.address()),
                    max_fee_per_gas: Some(gas_price),
                    max_priority_fee_per_gas: Some(gas_price),
                    ..Default::default()
                },
            )
            .await
            .map_err(CommitterError::from)?
        };

        let commit_tx_hash =
            send_tx_bump_gas_exponential_backoff(&self.eth_client, tx, &self.signer).await?;

        metrics!(
            let commit_tx_receipt = self
                .eth_client
                .get_transaction_receipt(commit_tx_hash)
                .await?
                .ok_or(CommitterError::UnexpectedError("no commit tx receipt".to_string()))?;
            let commit_gas_used = commit_tx_receipt.tx_info.gas_used.try_into()?;
            METRICS.set_batch_commitment_gas(batch.number, commit_gas_used)?;
            if !self.validium {
                let blob_gas_used = commit_tx_receipt.tx_info.blob_gas_used
                    .ok_or(CommitterError::UnexpectedError("no blob in rollup mode".to_string()))?
                    .try_into()?;
                METRICS.set_batch_commitment_blob_gas(batch.number, blob_gas_used)?;
            }
        );

        info!("Commitment sent: {commit_tx_hash:#x}");

        Ok(commit_tx_hash)
    }

    fn do_schedule_commit(&mut self, delay: u64, ctx: Context<Self>) {
        let check_interval = random_duration(delay);
        let handle = send_after(check_interval, ctx, l1_committer_protocol::Commit);
        self.cancellation_token = Some(handle.cancellation_token);
    }
}

/// Generate the blob bundle necessary for the EIP-4844 transaction.
#[allow(unknown_lints, clippy::large_unopt_stack_frames)]
pub fn generate_blobs_bundle(
    blocks: &[Block],
    fee_configs: &[FeeConfig],
    fork: Fork,
) -> Result<(BlobsBundle, usize), CommitterError> {
    let blocks_len: u64 = blocks.len().try_into()?;
    let fee_configs_len: u64 = fee_configs.len().try_into()?;

    if blocks_len != fee_configs_len {
        return Err(CommitterError::UnexpectedError(
            "Blocks and fee configs length mismatch".to_string(),
        ));
    }

    let mut blob_data = Vec::new();

    blob_data.extend(blocks_len.to_be_bytes());

    for block in blocks {
        blob_data.extend(block.encode_to_vec());
    }

    for fee_config in fee_configs {
        blob_data.extend(fee_config.to_vec());
    }

    let blob_size = blob_data.len();

    let blob =
        blobs_bundle::blob_from_bytes(Bytes::from(blob_data)).map_err(CommitterError::from)?;
    let wrapper_version = if fork <= Fork::Prague { None } else { Some(1) };

    Ok((
        BlobsBundle::create_from_blobs(&vec![blob], wrapper_version)
            .map_err(CommitterError::from)?,
        blob_size,
    ))
}

fn get_last_block_hash(
    store: &Store,
    last_block_number: BlockNumber,
) -> Result<H256, CommitterError> {
    store
        .get_block_header(last_block_number)?
        .map(|header| header.hash())
        .ok_or(CommitterError::RetrievalError(
            "Failed to get last block hash from storage".to_owned(),
        ))
}

/// Estimates the gas price for blob transactions based on the current state of the blockchain.
///
/// # Parameters:
/// - `eth_client`: The Ethereum client used to fetch the latest block.
/// - `arbitrary_base_blob_gas_price`: The base gas price that serves as the minimum price for blob transactions.
/// - `headroom`: Percentage applied to the estimated gas price to provide a buffer against fluctuations.
///
/// # Formula:
/// The gas price is estimated using an exponential function based on the blob gas used in the latest block and the
/// excess blob gas from the block header, following the formula from EIP-4844:
/// ```txt
///    blob_gas = arbitrary_base_blob_gas_price + (excess_blob_gas + blob_gas_used) * headroom
/// ```
async fn estimate_blob_gas(
    eth_client: &EthClient,
    arbitrary_base_blob_gas_price: u64,
    headroom: u64,
) -> Result<U256, CommitterError> {
    let latest_block = eth_client
        .get_block_by_number(BlockIdentifier::Tag(BlockTag::Latest), false)
        .await?;

    let blob_gas_used = latest_block.header.blob_gas_used.unwrap_or(0);
    let excess_blob_gas = latest_block.header.excess_blob_gas.unwrap_or(0);

    // Using the formula from the EIP-4844
    // https://eips.ethereum.org/EIPS/eip-4844
    // def get_base_fee_per_blob_gas(header: Header) -> int:
    // return fake_exponential(
    //     MIN_BASE_FEE_PER_BLOB_GAS,
    //     header.excess_blob_gas,
    //     BLOB_BASE_FEE_UPDATE_FRACTION
    // )
    //
    // factor * e ** (numerator / denominator)
    // def fake_exponential(factor: int, numerator: int, denominator: int) -> int:

    // Check if adding the blob gas used and excess blob gas would overflow
    let total_blob_gas = excess_blob_gas
        .checked_add(blob_gas_used)
        .ok_or(BlobEstimationError::OverflowError)?;

    // If the blob's market is in high demand, the equation may give a really big number.
    // This function doesn't panic, it performs checked/saturating operations.
    let blob_gas = fake_exponential(
        MIN_BASE_FEE_PER_BLOB_GAS.into(),
        total_blob_gas.into(),
        BLOB_BASE_FEE_UPDATE_FRACTION,
    )
    .map_err(BlobEstimationError::FakeExponentialError)?;

    let gas_with_headroom = (blob_gas * (100 + headroom)) / 100;

    let blob_gas = U256::from(arbitrary_base_blob_gas_price)
        .checked_add(gas_with_headroom)
        .ok_or(BlobEstimationError::OverflowError)?;

    Ok(blob_gas)
}

/// Regenerates state by re-applying blocks from the last known state root.
///
/// Since the path-based feature was added, the database stores the state 128
/// blocks behind the head block while the state of the blocks in between are
/// kept in in-memory-diff-layers.
///
/// After the node is shut down, those in-memory layers are lost, and the database
/// won't have the state for those blocks. It will have the blocks though.
///
/// When the node is started again, the state needs to be regenerated by
/// re-applying the blocks from the last known state root up to the head block.
///
/// This function performs that regeneration.
///
/// When `target_block_number` is `Some(n)`, this function regenerates state up
/// to block `n - 1` (exclusive of `n`). The intent is to prepare the state so
/// that block `n` can be applied by the caller afterwards.
///
/// When `target_block_number` is `None`, the function regenerates state up to
/// the latest block number stored in the database (inclusive).
pub async fn regenerate_state(
    store: &Store,
    rollup_store: &StoreRollup,
    blockchain: &Arc<Blockchain>,
    target_block_number: Option<u64>,
) -> Result<(), CommitterError> {
    let target_block_number = match target_block_number {
        Some(0) => return Ok(()),
        Some(n) => n - 1,
        None => store.get_latest_block_number()?,
    };
    if target_block_number == 0 {
        return Ok(());
    }
    let last_state_number = find_last_known_state_root(store, target_block_number).await?;
    if last_state_number == target_block_number {
        debug!("State is already up to date");
        return Ok(());
    }

    info!("Regenerating state from block {last_state_number} to {target_block_number}");
    for block_number in last_state_number + 1..=target_block_number {
        debug!("Re-applying block {block_number} to regenerate state");

        let Some(mut block) = store.get_block_by_number(block_number).await? else {
            return Err(CommitterError::FailedToCreateCheckpoint(format!(
                "Block {block_number} not found"
            )));
        };
        // Stored blocks produced by older ethrex versions may carry the legacy
        // omitted-withdrawals body shape, which block validation now rejects.
        normalize_legacy_withdrawals(&block.header, &mut block.body);

        let Some(fee_config) = rollup_store.get_fee_config_by_block(block_number).await? else {
            return Err(CommitterError::FailedToCreateCheckpoint(format!(
                "Fee config for block {block_number} not found"
            )));
        };

        let BlockchainType::L2(l2_config) = &blockchain.options.r#type else {
            return Err(CommitterError::FailedToCreateCheckpoint(
                "Invalid blockchain type. Expected L2.".into(),
            ));
        };

        {
            let Ok(mut fee_config_guard) = l2_config.fee_config.write() else {
                return Err(CommitterError::FailedToCreateCheckpoint(
                    "Fee config lock was poisoned when updating L1 blob base fee".into(),
                ));
            };

            *fee_config_guard = fee_config;
        }

        if let Err(err) = blockchain.add_block_pipeline(block, None) {
            return Err(CommitterError::FailedToCreateCheckpoint(err.to_string()));
        }
    }

    info!("Finished regenerating state");

    Ok(())
}

pub async fn find_last_known_state_root(
    store: &Store,
    head_block_number: u64,
) -> Result<u64, CommitterError> {
    let Some(last_header) = store.get_block_header(head_block_number)? else {
        unreachable!("Database is empty, genesis block should be present");
    };

    let mut current_last_header = last_header;

    // Find the last block with a known exact block state (avoids equal-state-root aliasing on v2/v6).
    while !store.has_block_state(&current_last_header)? {
        if current_last_header.number == 0 {
            return Err(CommitterError::FailedToCreateCheckpoint(
                "unknown state found in DB. Please run `ethrex removedb` and restart node"
                    .to_string(),
            ));
        }
        let parent_number = current_last_header.number - 1;

        debug!("Need to regenerate state for block {parent_number}");

        let Some(parent_header) = store.get_block_header(parent_number)? else {
            return Err(CommitterError::FailedToCreateCheckpoint(format!(
                "parent header for block {parent_number} not found"
            )));
        };

        current_last_header = parent_header;
    }

    let last_state_number = current_last_header.number;

    Ok(last_state_number)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::types::{
        BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER,
        GenesisAccount, Transaction, TxKind,
    };
    use ethrex_l2_rpc::signer::{LocalSigner, Signable};
    use ethrex_storage_rollup::EngineTypeRollup;
    use secp256k1::SecretKey;
    use tempfile::TempDir;

    const RECIPIENT: Address = ethrex_common::H160([0xbe; 20]);

    struct Harness {
        committer: L1Committer,
        builder: Arc<Blockchain>,
        signer: Signer,
        head: BlockHeader,
        _dir: TempDir,
        #[cfg(feature = "rocksdb")]
        _rocksdb_guard: tokio::sync::MutexGuard<'static, ()>,
    }

    #[cfg(feature = "rocksdb")]
    static ROCKSDB_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn engine_type() -> EngineType {
        #[cfg(feature = "rocksdb")]
        {
            EngineType::RocksDB
        }
        #[cfg(not(feature = "rocksdb"))]
        {
            EngineType::InMemory
        }
    }

    fn l2_genesis(funded: Address) -> Genesis {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/genesis/l2.json");
        let file = std::fs::File::open(path).expect("open l2 genesis");
        let mut genesis: Genesis =
            serde_json::from_reader(std::io::BufReader::new(file)).expect("parse l2 genesis");
        genesis.alloc.insert(
            funded,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u64).pow(U256::from(24u64)),
                nonce: 0,
            },
        );
        genesis
    }

    async fn harness() -> Harness {
        #[cfg(feature = "rocksdb")]
        let rocksdb_guard = ROCKSDB_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("create temp dir");
        let signer: Signer =
            LocalSigner::new(SecretKey::from_slice(&[0x11; 32]).expect("valid secret key")).into();
        let genesis = l2_genesis(signer.address());

        let mut store = Store::new(dir.path().join("store"), engine_type()).expect("open store");
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("add genesis");
        let rollup_store = StoreRollup::new(&dir.path().join("rollup"), EngineTypeRollup::InMemory)
            .expect("open rollup store");
        rollup_store.init().await.expect("init rollup store");

        let builder = Arc::new(Blockchain::new(
            store.clone(),
            BlockchainOptions {
                r#type: BlockchainType::L2(L2Config::default()),
                ..Default::default()
            },
        ));

        let checkpoints_dir = dir.path().join("checkpoints");
        let (current_checkpoint_store, _) = L1Committer::get_checkpoint_from_path(
            genesis.clone(),
            builder.options.clone(),
            &checkpoints_dir.join(batch_checkpoint_name(0)),
            &rollup_store,
        )
        .await
        .expect("open genesis checkpoint");

        let head = store.get_block_header(0).unwrap().expect("genesis header");

        let committer = L1Committer {
            eth_client: EthClient::new(reqwest::Url::parse("http://127.0.0.1:1").unwrap()).unwrap(),
            blockchain: builder.clone(),
            on_chain_proposer_address: Address::zero(),
            timelock_address: None,
            store,
            rollup_store,
            commit_time_ms: 0,
            batch_gas_limit: None,
            arbitrary_base_blob_gas_price: 0,
            validium: false,
            signer: signer.clone(),
            based: false,
            sequencer_state: SequencerStatus::default().into(),
            committer_wake_up_ms: 0,
            last_committed_batch_timestamp: 0,
            last_committed_batch: 0,
            cancellation_token: None,
            osaka_activation_time: None,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            git_commit_hash: String::new(),
            current_checkpoint_store,
            genesis,
            checkpoints_dir,
            first_wake_up_ms: 0,
        };

        Harness {
            committer,
            builder,
            signer,
            head,
            _dir: dir,
            #[cfg(feature = "rocksdb")]
            _rocksdb_guard: rocksdb_guard,
        }
    }

    impl Harness {
        fn store(&self) -> &Store {
            &self.committer.store
        }

        async fn build_blocks(&mut self, count: u64) {
            for _ in 0..count {
                self.build_block().await;
            }
        }

        async fn build_block(&mut self) {
            let store = self.committer.store.clone();
            let parent = self.head.clone();
            let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: store.get_chain_config().chain_id,
                nonce: parent.number,
                max_priority_fee_per_gas: 1_000_000_000,
                max_fee_per_gas: 10_000_000_000,
                gas_limit: 21_000,
                to: TxKind::Call(RECIPIENT),
                value: U256::one(),
                ..Default::default()
            });
            tx.sign_inplace(&self.signer).await.unwrap();

            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 1,
                fee_recipient: Address::zero(),
                random: H256::zero(),
                withdrawals: Default::default(),
                beacon_root: Some(H256::zero()),
                slot_number: None,
                version: 3,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            self.builder.add_transaction_to_pool(tx).await.unwrap();
            let payload = create_payload(&args, &store, Bytes::new()).unwrap();
            let block = crate::sequencer::block_producer::build_payload(
                self.builder.clone(),
                payload,
                &store,
                &mut Default::default(),
                DEFAULT_BUILDER_GAS_CEIL,
                Vec::new(),
            )
            .await
            .unwrap()
            .payload;
            assert_eq!(block.body.transactions.len(), 1);
            assert_ne!(
                block.header.state_root, parent.state_root,
                "every block must modify state"
            );

            let number = block.header.number;
            let hash = block.hash();
            self.committer
                .rollup_store
                .store_fee_config_by_block(number, FeeConfig::default())
                .await
                .unwrap();
            self.builder
                .add_block_pipeline(block.clone(), None)
                .unwrap();
            store
                .forkchoice_update(vec![(number, hash)], number, hash, None, None)
                .await
                .unwrap();
            self.head = block.header;
        }

        fn batch(&self, number: u64, first_block: u64, last_block: u64) -> Batch {
            let state_root = self
                .store()
                .get_block_header(last_block)
                .unwrap()
                .map(|header| header.state_root)
                .unwrap_or_default();
            Batch {
                number,
                first_block,
                last_block,
                state_root,
                ..Default::default()
            }
        }

        fn leftover_checkpoints(&self, batch_number: u64) -> Vec<String> {
            let Ok(entries) = std::fs::read_dir(&self.committer.checkpoints_dir) else {
                return Vec::new();
            };
            let temp_prefix = format!("temp_checkpoint_batch_{batch_number}_");
            let final_name = batch_checkpoint_name(batch_number);
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(&temp_prefix) || *name == final_name)
                .collect()
        }
    }

    #[tokio::test]
    async fn executing_batch_advances_checkpoint_head_to_batch_last_block() {
        let mut h = harness().await;
        h.build_blocks(3).await;
        let batch = h.batch(1, 1, 3);

        let (path, one_time_store, one_time_blockchain) =
            h.committer.generate_one_time_checkpoint(1).await.unwrap();
        h.committer
            .execute_batch_to_generate_checkpoint(&batch, &one_time_store, one_time_blockchain)
            .await
            .unwrap();

        assert_eq!(one_time_store.get_latest_block_number().unwrap(), 3);
        for number in 1..=3 {
            assert_eq!(
                one_time_store
                    .get_canonical_block_hash(number)
                    .await
                    .unwrap(),
                h.store().get_canonical_block_hash(number).await.unwrap(),
                "canonical hash of block {number}"
            );
        }
        drop(one_time_store);
        h.committer.remove_checkpoint_dir(&path);
    }

    async fn assert_batch_rejected(h: &mut Harness, batch: Batch, expected: &str) {
        let result = h.committer.generate_checkpoint_for_batch(&batch).await;

        let Err(CommitterError::FailedToCreateCheckpoint(message)) = result else {
            unreachable!("batch {} must be rejected", batch.number);
        };
        assert!(message.contains(expected), "{message}");
        assert_eq!(h.leftover_checkpoints(batch.number), Vec::<String>::new());
    }

    #[tokio::test]
    async fn batch_with_mismatched_state_root_fails_closed() {
        let mut h = harness().await;
        h.build_blocks(3).await;
        let mut batch = h.batch(1, 1, 3);
        batch.state_root = H256::repeat_byte(0x42);

        assert_batch_rejected(&mut h, batch, "does not match block 3 state root").await;
    }

    #[tokio::test]
    async fn batch_not_following_checkpoint_head_fails_closed() {
        let mut h = harness().await;
        h.build_blocks(5).await;
        let batch = h.batch(1, 3, 5);

        assert_batch_rejected(
            &mut h,
            batch,
            "starts at block 3 but the checkpoint head is block 0",
        )
        .await;
    }

    #[tokio::test]
    async fn inverted_batch_range_fails_closed_without_leftover_checkpoints() {
        let mut h = harness().await;
        h.build_blocks(3).await;
        let batch = h.batch(1, 3, 2);

        let result = h.committer.generate_checkpoint_for_batch(&batch).await;

        assert!(
            result.is_err(),
            "a batch without blocks must not produce a checkpoint"
        );
        assert_eq!(h.leftover_checkpoints(1), Vec::<String>::new());
    }

    #[cfg(feature = "rocksdb")]
    async fn assert_checkpoint_matches_batch(h: &mut Harness, batch: Batch) -> Store {
        let previous_last_block = batch.first_block - 1;
        let checkpoint = h
            .committer
            .generate_checkpoint_for_batch(&batch)
            .await
            .unwrap();

        assert_eq!(
            checkpoint.get_store_directory().unwrap(),
            h.committer
                .checkpoints_dir
                .join(batch_checkpoint_name(batch.number))
        );
        let latest = checkpoint.get_latest_block_number().unwrap();
        assert_ne!(latest, previous_last_block);
        assert_eq!(latest, batch.last_block);
        for number in batch.first_block..=batch.last_block {
            assert_eq!(
                checkpoint.get_canonical_block_hash(number).await.unwrap(),
                h.store().get_canonical_block_hash(number).await.unwrap(),
                "canonical hash of block {number}"
            );
        }
        let last_header = h
            .store()
            .get_block_header(batch.last_block)
            .unwrap()
            .unwrap();
        assert_eq!(last_header.state_root, batch.state_root);
        assert!(checkpoint.has_state_root(batch.state_root).unwrap());
        assert!(checkpoint.has_block_state(&last_header).unwrap());
        assert_eq!(
            h.leftover_checkpoints(batch.number),
            vec![batch_checkpoint_name(batch.number)]
        );
        checkpoint
    }

    #[cfg(feature = "rocksdb")]
    async fn harness_with_checkpointed_first_batch() -> Harness {
        let mut h = harness().await;
        h.build_blocks(2).await;
        let (checkpoint, _) = h
            .committer
            .create_checkpoint(
                &h.committer.store,
                &h.committer.checkpoints_dir.join(batch_checkpoint_name(1)),
                &h.committer.rollup_store,
            )
            .await
            .unwrap();
        assert_eq!(checkpoint.get_latest_block_number().unwrap(), 2);
        h.committer.current_checkpoint_store = checkpoint;
        h
    }

    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn failed_checkpoint_reopen_removes_written_directory() {
        let mut h = harness().await;
        h.build_blocks(2).await;
        let path = h.committer.checkpoints_dir.join(batch_checkpoint_name(1));
        let rollup_store_without_fee_configs =
            StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();

        let result = h
            .committer
            .create_checkpoint(&h.committer.store, &path, &rollup_store_without_fee_configs)
            .await;

        let Err(CommitterError::FailedToCreateCheckpoint(message)) = result else {
            unreachable!("regenerating without fee configs must fail");
        };
        assert!(message.contains("Fee config for block"), "{message}");
        assert!(!path.exists(), "the broken checkpoint must be removed");
    }

    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn failed_batch_checkpoint_removes_one_time_checkpoint() {
        let mut h = harness_with_checkpointed_first_batch().await;
        h.build_blocks(3).await;
        let batch = h.batch(2, 3, 5);
        let existing = h.committer.checkpoints_dir.join(batch_checkpoint_name(2));
        std::fs::create_dir_all(&existing).unwrap();

        let result = h.committer.generate_checkpoint_for_batch(&batch).await;

        assert!(
            result.is_err(),
            "checkpointing onto an existing directory must fail"
        );
        assert!(
            existing.exists(),
            "a directory it did not write must be kept"
        );
        assert_eq!(
            h.leftover_checkpoints(2),
            vec![batch_checkpoint_name(2)],
            "no one-time checkpoint may be left behind"
        );
    }

    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn checkpoint_for_small_batch_holds_batch_post_state() {
        let mut h = harness_with_checkpointed_first_batch().await;
        h.build_blocks(3).await;
        let batch = h.batch(2, 3, 5);

        let _ = assert_checkpoint_matches_batch(&mut h, batch).await;
    }

    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn checkpoint_ahead_of_batch_is_rewound_to_batch_end() {
        let mut h = harness().await;
        h.build_blocks(8).await;
        let (checkpoint, _) = h
            .committer
            .create_checkpoint(
                &h.committer.store,
                &h.committer.checkpoints_dir.join(batch_checkpoint_name(1)),
                &h.committer.rollup_store,
            )
            .await
            .unwrap();
        assert_eq!(checkpoint.get_latest_block_number().unwrap(), 8);
        h.committer.current_checkpoint_store = checkpoint;
        let batch = h.batch(2, 3, 5);

        let _ = assert_checkpoint_matches_batch(&mut h, batch).await;
    }

    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn checkpoint_for_batch_beyond_commit_threshold_holds_batch_post_state() {
        let mut h = harness_with_checkpointed_first_batch().await;
        let batch_len = u64::try_from(ethrex_storage::DB_COMMIT_THRESHOLD).unwrap() + 2;
        h.build_blocks(batch_len).await;
        let batch = h.batch(2, 3, 2 + batch_len);
        let previous_batch_root = h.batch(1, 1, 2).state_root;

        let checkpoint = assert_checkpoint_matches_batch(&mut h, batch).await;

        assert!(
            !checkpoint.has_state_root(previous_batch_root).unwrap(),
            "the batch must push the checkpoint's disk state past the previous batch"
        );
    }
}
