use crate::{
    BlockProducerConfig, CommitterConfig, EthConfig, SequencerConfig,
    sequencer::{
        checkpoint_generations::{NewGeneration, current_checkpoint},
        errors::CommitterError,
        utils::{
            self, batch_block_hashes, batch_checkpoint_name, batches_with_checkpoint,
            fetch_block_with_fee_config, fetch_blocks_with_respective_fee_configs,
            get_git_commit_hash, read_trusted_block, remove_batch_checkpoint, system_now_ms,
        },
    },
};
use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions, BlockchainType, L2Config,
    error::{ChainError, InvalidBlockError},
};
use ethrex_common::utils::keccak;
use ethrex_common::{
    Address, H256, NativeCrypto, U256,
    types::{
        BLOB_BASE_FEE_UPDATE_FRACTION, BlobsBundle, Block, BlockHeader, BlockNumber, Fork, Genesis,
        MIN_BASE_FEE_PER_BLOB_GAS, Receipt, TxType,
        batch::{Batch, MAX_BLOCKS_PER_BATCH},
        blobs_bundle, fake_exponential,
        fee_config::FeeConfig,
        normalize_legacy_withdrawals,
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
    LastCommittedBatch, build_generic_tx, calldata::encode_calldata, get_l1_active_fork,
    get_last_committed_batch, get_last_committed_batch_commitment, get_last_verified_batch,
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
use ethrex_storage::{DatadirLock, EngineType, Store};
use ethrex_storage_rollup::StoreRollup;
use ethrex_vm::BlockExecutionResult;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

use super::{errors::BlobEstimationError, utils::random_duration};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{ActorRef, ActorStart as _, Backend, Context, Response, send_after},
};

pub(crate) const COMMIT_FUNCTION_SIGNATURE_BASED: &str =
    "commitBatch(uint256,bytes32,bytes32,bytes32,bytes32,uint256,bytes32,bytes[])";
const COMMIT_FUNCTION_SIGNATURE: &str = "commitBatch(uint256,bytes32,bytes32,bytes32,bytes32,uint256,bytes32,(uint256,uint256,(address,address,address,uint256)[],bytes32[])[],(uint256,bytes32)[])";
/// Default wake up time for the committer to check if it should send a commit tx
const COMMITTER_DEFAULT_WAKE_TIME_MS: u64 = 60_000;
/// How long to wait for the threads of a dropped store to let go of its files.
const STORE_CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
/// What the names of the directories of one-time checkpoints start with.
const ONE_TIME_CHECKPOINT_PREFIX: &str = "temp_checkpoint_batch_";
/// File in the directories of one-time checkpoints. Without it a directory isn't deleted, no
/// matter its name: it isn't known to be one.
const ONE_TIME_CHECKPOINT_MARKER: &str = "one_time_checkpoint";

pub type CommitterActionResult = Result<(), String>;

/// What came out of trying to commit the next batch.
#[derive(Debug, PartialEq, Eq)]
enum CommitStepOutcome {
    /// This batch was committed.
    Committed(u64),
    /// There are no blocks after the last committed batch.
    Idle,
    /// The node doesn't have the last committed batch yet.
    Retry,
}

/// A batch that isn't sealed yet, with everything needed to seal it.
struct PreparedBatch {
    batch: Batch,
    /// Header of the batch's last block, as it was executed.
    head: BlockHeader,
    prover_input: ProverInputData,
    /// Has the batch's blocks and their states. Declared before its directory, to be closed
    /// before it is removed.
    checkpoint_store: Store,
    _checkpoint_dir: TempDir,
}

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

        remove_leftover_one_time_checkpoints(&checkpoints_dir);
        let current_checkpoint_store = Self::open_startup_checkpoint(
            &genesis,
            &blockchain.options,
            &checkpoints_dir,
            &store,
            &rollup_store,
            last_committed_batch,
        )
        .await?;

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
        Ok(state.with_options(Backend::Blocking).spawn()?)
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
            if current_last_committed_batch < self.last_committed_batch {
                warn!(
                    l1_batch = current_last_committed_batch,
                    last_batch_registered = self.last_committed_batch,
                    "Batches were reverted on L1, updating internal state accordingly"
                );
                self.last_committed_batch = current_last_committed_batch;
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

            if should_send_commitment {
                self.try_commit(current_time).await;
            }
        } else if let Err(e) = self.follow_committed_batches().await {
            warn!("Can't keep the checkpoint of the last batch committed by another node: {e}");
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

    /// Tries to commit the next batch, and takes note of it only if it was committed.
    /// Otherwise it is tried again on the next wake up, not a whole commit time later.
    async fn try_commit(&mut self, current_time: u128) {
        match self.commit_next_batch_to_l1().await {
            Ok(CommitStepOutcome::Committed(batch_number)) => {
                self.last_committed_batch_timestamp = system_now_ms().unwrap_or(current_time);
                self.last_committed_batch = batch_number;
            }
            Ok(outcome) => debug!(?outcome, "No batch was committed"),
            Err(e) => error!("L1 Committer Error: {e}"),
        }
    }

    /// Makes the checkpoint of the last batch committed on L1 the current one while another node
    /// commits them, for this one to go on from there as soon as it takes over. By then the main
    /// store can have lost the batch's state, because it only keeps the latest ones.
    async fn follow_committed_batches(&mut self) -> Result<(), CommitterError> {
        let committed =
            get_last_committed_batch_commitment(&self.eth_client, self.on_chain_proposer_address)
                .await?;
        if self
            .ensure_checkpoint_for_committed_batch(&committed)
            .await?
            .is_none()
        {
            return Ok(());
        }

        // The node that verifies a batch removes the checkpoint of the one before, but only its own
        // one. L1 doesn't revert the batches that are verified, so nothing goes back to these.
        let last_verified =
            get_last_verified_batch(&self.eth_client, self.on_chain_proposer_address).await?;
        // It can be read after another batch is committed and verified.
        let first_kept = last_verified.min(committed.number);
        for batch_number in self.batches_with_checkpoint()? {
            if batch_number < first_kept {
                remove_batch_checkpoint(&self.checkpoints_dir, batch_number.saturating_add(1));
            }
        }
        Ok(())
    }

    /// Opens the checkpoint of the last committed batch, or the genesis one if there is no
    /// valid one for that batch.
    ///
    /// Don't create a fake `checkpoint_batch_{N}` at startup when the node is not ready to
    /// sequence/commit yet. We'll lazily create/rebuild the real checkpoint when needed.
    async fn open_startup_checkpoint(
        genesis: &Genesis,
        blockchain_opts: &BlockchainOptions,
        checkpoints_dir: &Path,
        store: &Store,
        rollup_store: &StoreRollup,
        last_committed_batch: u64,
    ) -> Result<Store, CommitterError> {
        let checkpoint = async {
            let Some(head) = sealed_batch_head(store, rollup_store, last_committed_batch).await?
            else {
                return Ok::<_, CommitterError>(None);
            };
            Self::open_batch_checkpoint(
                genesis.clone(),
                blockchain_opts.clone(),
                &checkpoints_dir.join(batch_checkpoint_name(last_committed_batch)),
                rollup_store,
                &head,
            )
            .await
        }
        .await;
        // A node that isn't ready to commit yet has to start too, so an error here is left
        // for the first commit to report.
        match checkpoint {
            Ok(Some(checkpoint_store)) => return Ok(checkpoint_store),
            Ok(None) => {}
            Err(e) => warn!("Can't open the last committed batch's checkpoint: {e}"),
        }
        Self::open_genesis_checkpoint(genesis, blockchain_opts, checkpoints_dir, rollup_store).await
    }

    async fn open_genesis_checkpoint(
        genesis: &Genesis,
        blockchain_opts: &BlockchainOptions,
        checkpoints_dir: &Path,
        rollup_store: &StoreRollup,
    ) -> Result<Store, CommitterError> {
        let (checkpoint_store, _) = Self::get_checkpoint_from_path(
            genesis.clone(),
            blockchain_opts.clone(),
            &checkpoints_dir.join(batch_checkpoint_name(0)),
            rollup_store,
            None,
        )
        .await?;
        verify_checkpoint_head(&checkpoint_store, &genesis.get_block().header).await?;
        Ok(checkpoint_store)
    }

    /// Makes the checkpoint of the last batch committed on L1 the current one, and returns the
    /// header of the batch's last block, the parent of the next batch. Returns `None` if this
    /// node doesn't have the batch yet.
    ///
    /// Fails if the local batch isn't the committed one. Batches can be reverted on L1, and
    /// another one committed with the same number.
    async fn ensure_checkpoint_for_committed_batch(
        &mut self,
        committed: &LastCommittedBatch,
    ) -> Result<Option<BlockHeader>, CommitterError> {
        if committed.number == 0 {
            return self.ensure_genesis_checkpoint(committed).await.map(Some);
        }

        let Some(head) =
            sealed_batch_head(&self.store, &self.rollup_store, committed.number).await?
        else {
            warn!(
                "Missing sealed batch {} in rollup store; cannot rebuild checkpoint yet",
                committed.number
            );
            return Ok(None);
        };
        if (head.state_root, head.hash()) != (committed.state_root, committed.last_block_hash) {
            return Err(CommitterError::InvalidBatch(format!(
                "batch {} on L1 has state root {:#x} and last block {:#x}, the local one has {:#x} and {:#x}",
                committed.number,
                committed.state_root,
                committed.last_block_hash,
                head.state_root,
                head.hash(),
            )));
        }

        if !self.load_batch_checkpoint(committed.number, &head).await? {
            // EthrexDB doesn't copy a database into its own directory, which is where the node has
            // the checkpoints, and a copy has the state of the head only, which can change at any
            // time. So the main store is never copied then.
            self.current_checkpoint_store =
                if !self.store.is_inline_merkle_v2() && self.store.has_block_state(&head)? {
                    self.publish_batch_checkpoint(committed.number, &self.store, &head)
                        .await?
                } else {
                    self.regenerate_batch_checkpoint(committed.number, &head)
                        .await?
                };
        }
        Ok(Some(head))
    }

    fn batches_with_checkpoint(&self) -> Result<Vec<u64>, CommitterError> {
        batches_with_checkpoint(&self.checkpoints_dir)
            .map_err(|e| checkpoint_error(&self.checkpoints_dir, e))
    }

    /// Creates the checkpoint of a batch, whose last block is `head`, once the main store doesn't
    /// have its state: re-executes the blocks after the last checkpoint there is before it.
    async fn regenerate_batch_checkpoint(
        &mut self,
        batch_number: u64,
        head: &BlockHeader,
    ) -> Result<Store, CommitterError> {
        self.load_checkpoint_before(batch_number).await?;
        let checkpoint_head = self.current_checkpoint_store.get_latest_block_number()?;
        let first_block = checkpoint_head.saturating_add(1);
        info!(
            "The state of batch {batch_number} is not in the main store anymore, re-executing blocks {first_block} to {}",
            head.number
        );
        // Not a batch, but the blocks of all the ones that don't have a checkpoint.
        let blocks = Batch {
            number: batch_number,
            first_block,
            last_block: head.number,
            ..Default::default()
        };
        self.generate_checkpoint_for_batch(&blocks, head).await
    }

    /// Makes the last checkpoint of a batch before the given one the current one, or the genesis one
    /// if there isn't any.
    async fn load_checkpoint_before(&mut self, batch_number: u64) -> Result<(), CommitterError> {
        let mut batches = self.batches_with_checkpoint()?;
        batches.retain(|batch| (1..batch_number).contains(batch));
        batches.sort_unstable_by(|a, b| b.cmp(a));
        for batch in batches {
            if let Some(head) = sealed_batch_head(&self.store, &self.rollup_store, batch).await?
                && self.load_batch_checkpoint(batch, &head).await?
            {
                return Ok(());
            }
        }
        self.load_genesis_checkpoint().await.map(drop)
    }

    /// Same for batch 0, the genesis state. The current checkpoint is a later one if all the
    /// batches were reverted on L1.
    async fn ensure_genesis_checkpoint(
        &mut self,
        committed: &LastCommittedBatch,
    ) -> Result<BlockHeader, CommitterError> {
        let head = self.genesis_header()?;
        if head.state_root != committed.state_root {
            return Err(CommitterError::InvalidBatch(format!(
                "the genesis state root on L1 is {:#x}, the local one is {:#x}",
                committed.state_root, head.state_root
            )));
        }
        self.load_genesis_checkpoint().await
    }

    fn genesis_header(&self) -> Result<BlockHeader, CommitterError> {
        self.store.get_block_header(0)?.ok_or_else(|| {
            CommitterError::RetrievalError("Header of the genesis block not found".to_owned())
        })
    }

    /// Makes the genesis checkpoint the current one, and returns its head.
    async fn load_genesis_checkpoint(&mut self) -> Result<BlockHeader, CommitterError> {
        let head = self.genesis_header()?;
        if !is_at_head(&self.current_checkpoint_store, &head).await? {
            info!("Going back to the genesis checkpoint");
            self.current_checkpoint_store = Self::open_genesis_checkpoint(
                &self.genesis,
                &self.blockchain.options,
                &self.checkpoints_dir,
                &self.rollup_store,
            )
            .await?;
        }
        Ok(head)
    }

    /// Makes the checkpoint of the given batch the current one if there is a valid one on
    /// disk, and returns whether there was.
    async fn load_batch_checkpoint(
        &mut self,
        batch_number: u64,
        head: &BlockHeader,
    ) -> Result<bool, CommitterError> {
        let batch_dir = self
            .checkpoints_dir
            .join(batch_checkpoint_name(batch_number));

        let path = current_checkpoint(&batch_dir).map_err(|e| checkpoint_error(&batch_dir, e))?;
        let current_path = self.current_checkpoint_store.get_store_directory()?;
        let is_current = match (path.map(|p| p.canonicalize()), current_path.canonicalize()) {
            (Some(Ok(path)), Ok(current_path)) => path == current_path,
            _ => false,
        };
        if is_current {
            // It is open already, and can't be opened twice.
            return is_at_head(&self.current_checkpoint_store, head).await;
        }

        let Some(checkpoint_store) = Self::open_batch_checkpoint(
            self.genesis.clone(),
            self.blockchain.options.clone(),
            &batch_dir,
            &self.rollup_store,
            head,
        )
        .await?
        else {
            return Ok(false);
        };
        self.current_checkpoint_store = checkpoint_store;
        Ok(true)
    }

    async fn commit_next_batch_to_l1(&mut self) -> Result<CommitStepOutcome, CommitterError> {
        info!("Running committer main loop");
        // Get the batch to commit
        let last_committed_batch =
            get_last_committed_batch_commitment(&self.eth_client, self.on_chain_proposer_address)
                .await?;
        let batch_to_commit = last_committed_batch.number.checked_add(1).ok_or_else(|| {
            CommitterError::InvalidBatch(format!(
                "there can't be a batch after {}, the last one committed on L1",
                last_committed_batch.number
            ))
        })?;

        let l1_fork = get_l1_active_fork(&self.eth_client, self.osaka_activation_time)
            .await
            .map_err(CommitterError::EthClientError)?;

        let Some(parent) = self
            .ensure_checkpoint_for_committed_batch(&last_committed_batch)
            .await?
        else {
            return Ok(CommitStepOutcome::Retry);
        };

        // `head` is the header of the batch's last block. Everything sent to L1 comes from the
        // batch and from it, not from what the main store has at the time.
        let (batch, head) = match self
            .rollup_store
            .get_batch(batch_to_commit, l1_fork)
            .await?
        {
            Some(batch) => {
                verify_batch_range(&batch, parent.number)?;
                let head = self.sealed_head(&batch)?;
                // Do this while the current checkpoint is still the state the batch
                // starts from: check_current_checkpoint moves it to the batch's end.
                self.ensure_prover_input(&batch, &head).await?;
                // If we have the batch already sealed, we need to ensure the checkpoint
                // is available.
                self.check_current_checkpoint(&batch, &head).await?;
                (batch, head)
            }
            None => {
                let Some(produced) = self.produce_batch(batch_to_commit, &parent).await? else {
                    // The batch is empty (there's no new blocks from last batch)
                    return Ok(CommitStepOutcome::Idle);
                };
                produced
            }
        };

        info!(
            first_block = batch.first_block,
            last_block = batch.last_block,
            "Sending commitment for batch {}",
            batch.number,
        );

        match self.send_commitment(&batch, &head).await {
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
                Ok(CommitStepOutcome::Committed(batch.number))
            }
            Err(error) => Err(CommitterError::FailedToSendCommitment(format!(
                "Failed to send commitment for batch {}. first_block: {} last_block: {}: {error}",
                batch.number, batch.first_block, batch.last_block
            ))),
        }
    }

    /// Returns the header of the last block of a batch that is in the rollup store.
    ///
    /// Fails if it isn't the block the batch was sealed with, or if the batch was sealed without the
    /// hash of that block: by a version that didn't store it, or with what a peer sent. The batch's
    /// numbers and state root can be the same with another one, and committing that one would be
    /// final. A prover input stored for its number isn't a record of it either, because an older
    /// version could have left one of another batch there.
    fn sealed_head(&self, batch: &Batch) -> Result<BlockHeader, CommitterError> {
        let head = batch_head(
            &self.store,
            batch.number,
            batch.last_block,
            batch.state_root,
        )?;
        // The command keeps the batch that it is given in the rollup store. On L1 it would revert
        // that one too, which may be committed already.
        let how_to_seal_it_again = format!(
            "Revert it with `ethrex l2 revert-batch --local-only {}` for it to be sealed again",
            batch.number.saturating_sub(1)
        );
        let Some(sealed_hash) = batch.last_block_hash else {
            return Err(CommitterError::InvalidBatch(format!(
                "there is no record of the blocks batch {} was sealed with. {how_to_seal_it_again}",
                batch.number
            )));
        };
        if head.hash() != sealed_hash {
            return Err(CommitterError::InvalidBatch(format!(
                "batch {} was sealed with block {} being {sealed_hash:#x}, which is now {:#x}. {how_to_seal_it_again}",
                batch.number,
                batch.last_block,
                head.hash()
            )));
        }
        Ok(head)
    }

    /// Fails if `head`, the batch's last block, is no longer in the main store's canonical chain.
    async fn ensure_canonical(
        &self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<(), CommitterError> {
        let canonical_hash = self.store.get_canonical_block_hash(head.number).await?;
        if canonical_hash != Some(head.hash()) {
            return Err(CommitterError::InvalidBatch(format!(
                "batch {} ends at block {} with hash {:#x}, which is now {canonical_hash:?}",
                batch.number,
                head.number,
                head.hash()
            )));
        }
        Ok(())
    }

    /// Creates a directory next to the checkpoints that only the caller knows about, with
    /// nothing but [`ONE_TIME_CHECKPOINT_MARKER`]. It is removed, with everything in it, when the
    /// returned handle is dropped.
    fn create_temp_checkpoint_dir(&self, batch_number: u64) -> Result<TempDir, CommitterError> {
        std::fs::create_dir_all(&self.checkpoints_dir)
            .and_then(|()| {
                let suffix: u64 = rand::random();
                let dir = tempfile::Builder::new()
                    .prefix(&format!(
                        "{ONE_TIME_CHECKPOINT_PREFIX}{batch_number}_{suffix}"
                    ))
                    .rand_bytes(0)
                    .tempdir_in(&self.checkpoints_dir)?;
                std::fs::write(dir.path().join(ONE_TIME_CHECKPOINT_MARKER), "")?;
                Ok(dir)
            })
            .map_err(|e| {
                CommitterError::FailedToCreateCheckpoint(format!(
                    "can't create a temporary directory in {}: {e}",
                    self.checkpoints_dir.display()
                ))
            })
    }

    /// Copies the current checkpoint for the caller to execute blocks on. The stores have
    /// to be dropped before the directory, which goes away with its handle.
    async fn generate_one_time_checkpoint(
        &self,
        batch_number: u64,
    ) -> Result<(TempDir, Store, Arc<Blockchain>), CommitterError> {
        let head_number = self.current_checkpoint_store.get_latest_block_number()?;
        let head = self
            .current_checkpoint_store
            .get_block_header(head_number)?
            .ok_or_else(|| {
                CommitterError::RetrievalError(format!(
                    "Header of the current checkpoint's head, block {head_number}, not found"
                ))
            })?;

        let one_time_checkpoint_dir = self.create_temp_checkpoint_dir(batch_number)?;
        let (one_time_checkpoint_store, one_time_checkpoint_blockchain) = self
            .create_checkpoint(
                &self.current_checkpoint_store,
                &one_time_checkpoint_dir.path().join("store"),
                &head,
            )
            .await?;

        Ok((
            one_time_checkpoint_dir,
            one_time_checkpoint_store,
            one_time_checkpoint_blockchain,
        ))
    }

    /// Ensure the checkpoint for the given batch is available locally
    /// If not, generate it by re-executing the blocks in the batch
    async fn check_current_checkpoint(
        &mut self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<(), CommitterError> {
        info!("Checking checkpoint for batch {}", batch.number);

        if self.load_batch_checkpoint(batch.number, head).await? {
            info!("Checkpoint for batch {} is available", batch.number);
            return Ok(());
        }

        info!(
            "No usable checkpoint for batch {} found locally, generating it by re-executing the blocks in the batch",
            batch.number
        );
        self.current_checkpoint_store = self.generate_checkpoint_for_batch(batch, head).await?;
        Ok(())
    }

    /// Generate the checkpoint for the given batch by re-executing the blocks in the batch
    async fn generate_checkpoint_for_batch(
        &self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<Store, CommitterError> {
        let (_one_time_checkpoint_dir, one_time_checkpoint_store, one_time_checkpoint_blockchain) =
            self.generate_one_time_checkpoint(batch.number).await?;

        self.execute_batch_to_generate_checkpoint(
            batch,
            head,
            &one_time_checkpoint_store,
            one_time_checkpoint_blockchain,
        )
        .await?;

        self.publish_batch_checkpoint(batch.number, &one_time_checkpoint_store, head)
            .await
    }

    async fn execute_batch_to_generate_checkpoint(
        &self,
        batch: &Batch,
        head: &BlockHeader,
        one_time_checkpoint_store: &Store,
        one_time_checkpoint_blockchain: Arc<Blockchain>,
    ) -> Result<(), CommitterError> {
        verify_batch_range(batch, one_time_checkpoint_store.get_latest_block_number()?)?;
        info!("Generating missing checkpoint for batch {}", batch.number);

        // Re-execute the blocks in the batch to recreate the checkpoint. They are read one at
        // a time, a batch can have too many to hold them all.
        let block_hashes = batch_block_hashes(batch, head.hash(), &self.store)?;
        for block_hash in &block_hashes {
            let (block, fee_config) = fetch_block_with_fee_config::<CommitterError>(
                *block_hash,
                &self.store,
                &self.rollup_store,
            )
            .await?;

            // There can be lots of blocks, and the states of the ones before are not needed again.
            execute_as_head(
                one_time_checkpoint_store,
                &one_time_checkpoint_blockchain,
                block,
                fee_config,
            )
            .await?;
        }

        Ok(())
    }

    /// Seals the batch that follows `parent`, the last block of the one before, and returns it
    /// with the header of its last block. Returns `None` if there are no new blocks.
    async fn produce_batch(
        &mut self,
        batch_number: u64,
        parent: &BlockHeader,
    ) -> Result<Option<(Batch, BlockHeader)>, CommitterError> {
        let Some(prepared) = self.prepare_batch(batch_number, parent).await? else {
            return Ok(None);
        };
        self.seal_prepared_batch(prepared).await.map(Some)
    }

    async fn prepare_batch(
        &self,
        batch_number: u64,
        parent: &BlockHeader,
    ) -> Result<Option<PreparedBatch>, CommitterError> {
        if self.store.get_latest_block_number()? <= parent.number {
            debug!("No new blocks to build batch {batch_number}, skipping it");
            return Ok(None);
        }
        let first_block_to_commit = parent.number + 1;

        // For re-execution we need to use a checkpoint to the previous state
        // (i.e. checkpoint of the state to the latest block from the previous
        // batch, or the state of the genesis if this is the first batch).
        // We already have this initial checkpoint as part of the L1Committer
        // struct, but we need to create a one-time copy of it because
        // we still need to use the current checkpoint store later for witness
        // generation.
        let (
            one_time_checkpoint_dir,
            one_time_checkpoint_store,
            one_time_new_checkpoint_blockchain,
        ) = self.generate_one_time_checkpoint(batch_number).await?;

        // Try to prepare batch
        let result = self
            .prepare_batch_from_block(
                parent,
                batch_number,
                one_time_checkpoint_store.clone(),
                one_time_new_checkpoint_blockchain,
            )
            .await?;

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
            return Ok(None);
        };

        let balance_diffs = get_balance_diffs(&l2_messages);

        // From the store the blocks were executed on, which is this batch's own.
        let head = batch_head(
            &one_time_checkpoint_store,
            batch_number,
            last_block_of_batch,
            new_state_root,
        )?;

        let batch = Batch {
            number: batch_number,
            first_block: first_block_to_commit,
            last_block: last_block_of_batch,
            last_block_hash: Some(head.hash()),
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

        let prover_input = self.generate_batch_prover_input(&batch, &head).await?;

        Ok(Some(PreparedBatch {
            batch,
            head,
            prover_input,
            checkpoint_store: one_time_checkpoint_store,
            _checkpoint_dir: one_time_checkpoint_dir,
        }))
    }

    async fn seal_prepared_batch(
        &mut self,
        prepared: PreparedBatch,
    ) -> Result<(Batch, BlockHeader), CommitterError> {
        // In this order, for the store to be closed before its directory is removed.
        let PreparedBatch {
            _checkpoint_dir,
            checkpoint_store,
            prover_input,
            head,
            batch,
        } = prepared;

        let _publication = self.store.lock_l2_publication().await?;
        // The main store's chain can have changed since the blocks were read. A sealed batch
        // is not produced again, so don't seal one that can't be committed.
        self.ensure_canonical(&batch, &head).await?;

        self.rollup_store
            .seal_batch_with_prover_input(batch.clone(), &self.git_commit_hash, prover_input)
            .await?;

        // Create the next checkpoint from the one-time checkpoint used
        let new_checkpoint_store = self
            .publish_batch_checkpoint(batch.number, &checkpoint_store, &head)
            .await?;

        // We need to update the current checkpoint after generating the witness
        // with it, and before sending the commitment.
        // The actual checkpoint store directory is not pruned until the batch
        // it served in is verified on L1.
        // The reference to the previous checkpoint is lost after this operation,
        // but the directory is not deleted until the batch it serves in is verified
        // on L1.
        self.current_checkpoint_store = new_checkpoint_store;

        Ok((batch, head))
    }

    /// Reads the receipts of a block, by its hash: another block can become the one at its height
    /// at any time.
    async fn block_receipts(&self, block: &Block) -> Result<Vec<Receipt>, CommitterError> {
        let receipts = self.store.get_receipts_for_block(&block.hash()).await?;
        if receipts.len() != block.body.transactions.len() {
            return Err(CommitterError::RetrievalError(
                "Transactions in a block should have a receipt".to_owned(),
            ));
        }
        Ok(receipts)
    }

    /// Prepares a batch with the blocks that follow `parent`.
    async fn prepare_batch_from_block(
        &self,
        parent: &BlockHeader,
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
        let mut last_added_block_number = parent.number;
        let mut last_added_block_hash = parent.hash();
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
        let batch_parent_timestamp = (parent.number != 0).then_some(parent.timestamp);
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

            // The blocks are found by their number, and the chain can change in between.
            let potential_batch_block_hash = potential_batch_block.hash();
            if potential_batch_block.header.parent_hash != last_added_block_hash {
                return Err(CommitterError::InvalidBatch(format!(
                    "block {block_to_commit_number}, {potential_batch_block_hash:#x}, does not follow the last one added to batch {batch_number}, {last_added_block_hash:#x}"
                )));
            }

            let gas_used_with_block =
                acc_gas_used.saturating_add(potential_batch_block.header.gas_used);

            // Check if adding this block would exceed the batch gas limit
            if self
                .batch_gas_limit
                .is_some_and(|batch_gas_limit| gas_used_with_block > batch_gas_limit)
            {
                debug!(
                    "Batch gas limit reached. Any remaining blocks will be processed in the next batch"
                );
                break;
            }

            // L2 peers don't accept larger batches.
            if block_to_commit_number - first_block_of_batch >= MAX_BLOCKS_PER_BATCH
                || (checkpoint_store.is_inline_merkle_v2()
                    && acc_blocks.len() >= checkpoint_store.inline_merkle_v2_rollback_window())
            {
                debug!(
                    "Batch block limit reached. Any remaining blocks will be processed in the next batch"
                );
                break;
            }

            // Get block transactions and receipts
            let txs = potential_batch_block.body.transactions.clone();
            let receipts = self.block_receipts(&potential_batch_block).await?;

            // Get block messages and privileged transactions
            let l1_out_messages = get_block_l1_messages(&receipts);
            let l2_out_messages =
                get_block_l2_out_messages(&receipts, self.store.get_chain_config().chain_id);
            let l1_in_messages =
                get_block_l1_in_messages(&txs, self.store.get_chain_config().chain_id);
            let l2_in_messages =
                get_block_l2_in_messages(&txs, self.store.get_chain_config().chain_id);

            // Get block account updates.
            let account_updates = self
                .rollup_store
                .get_account_updates_by_block_number(block_to_commit_number)
                .await?;
            let are_stored = account_updates.is_some();
            let is_applied = if let Some(account_updates) = account_updates {
                // The checkpoint store's state corresponds to the parent state of
                // the first block of the batch. Therefore, we need to apply the
                // account updates of each block as we go, to be able to continue
                // re-executing the next blocks in the batch.
                match checkpoint_blockchain.apply_and_store_block(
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
                ) {
                    Ok(()) => true,
                    // They are stored by the number of the block, so they can be the ones of another
                    // block that was at its height. The state root is checked before anything is
                    // stored, so the checkpoint still has the parent's state.
                    Err(ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch)) => {
                        warn!(
                            "The account updates stored for block {block_to_commit_number} don't lead to the state root of {potential_batch_block_hash:#x}, falling back to re-execution"
                        );
                        false
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                warn!(
                    "Could not find execution cache result for block {}, falling back to re-execution",
                    last_added_block_number + 1
                );
                false
            };
            if !is_applied {
                // Update blockchain with the block's fee config
                let fee_config = self
                    .rollup_store
                    .get_fee_config_by_block(potential_batch_block.hash())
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

                checkpoint_blockchain.add_block_pipeline(potential_batch_block.clone(), None)?;

                if are_stored {
                    self.rollup_store
                        .delete_account_updates_by_block_number(block_to_commit_number)
                        .await?;
                }
            }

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
                    .get_fee_config_by_block(potential_batch_block.hash())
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
                batch_gas_used = gas_used_with_block;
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
                .state_trie(potential_batch_block_hash)?
                .ok_or(CommitterError::FailedToGetInformationFromStorage(
                    "Failed to get state root from storage".to_owned(),
                ))?
                .hash_no_commit(&ethrex_common::NativeCrypto);

            last_added_block_number += 1;
            last_added_block_hash = potential_batch_block_hash;
            acc_gas_used = gas_used_with_block;
            acc_blocks.push((last_added_block_number, last_added_block_hash));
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

        checkpoint_store
            .forkchoice_update(
                acc_blocks,
                last_added_block_number,
                last_added_block_hash,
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
    ///
    /// Fails if the batch was sealed with other blocks than the ones that end at `head`. The
    /// batch itself only has their numbers, but its prover input has the blocks.
    async fn ensure_prover_input(
        &self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<(), CommitterError> {
        if let Some(prover_input) = self
            .rollup_store
            .get_prover_input_by_batch_and_version(batch.number, &self.git_commit_hash)
            .await?
        {
            return verify_batch_blocks(batch, head, &prover_input.blocks);
        }
        info!(
            "Batch {} was sealed without a prover input for version {}, generating it",
            batch.number, self.git_commit_hash
        );
        let prover_input = self.generate_batch_prover_input(batch, head).await?;
        // It isn't generated again, and the fee configs are the ones of the canonical blocks.
        self.ensure_canonical(batch, head).await?;
        self.rollup_store
            .store_prover_input_by_batch_and_version(
                batch.number,
                &self.git_commit_hash,
                prover_input,
            )
            .await?;
        Ok(())
    }

    /// Reads the blocks of a batch, whose last one is `head`, and their fee configs from the
    /// main store, whatever its canonical chain is.
    async fn fetch_batch_blocks(
        &self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<(Vec<Block>, Vec<FeeConfig>), CommitterError> {
        let (blocks, fee_configs) = fetch_blocks_with_respective_fee_configs::<CommitterError>(
            batch,
            head.hash(),
            &self.store,
            &self.rollup_store,
        )
        .await?;
        verify_batch_blocks(batch, head, &blocks)?;
        Ok((blocks, fee_configs))
    }

    async fn generate_batch_prover_input(
        &self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<ProverInputData, CommitterError> {
        let (blocks, fee_configs) = self.fetch_batch_blocks(batch, head).await?;

        let batch_witness = {
            let (_one_time_checkpoint_dir, witness_store, one_time_checkpoint_blockchain) =
                self.generate_one_time_checkpoint(batch.number).await?;

            if witness_store.is_inline_merkle_v2() {
                one_time_checkpoint_blockchain
                    .generate_l2_checkpoint_witness(&blocks, &fee_configs)
                    .await
            } else {
                one_time_checkpoint_blockchain
                    .generate_witness_for_blocks_with_fee_configs(&blocks, Some(&fee_configs))
                    .await
            }
            .map_err(CommitterError::FailedToGenerateBatchWitness)?
        };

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

    /// Copies the given store to `path`, which must not exist, and opens the copy with its
    /// head at `head` and that block's state available.
    ///
    /// On failure whatever was written to `path` stays there: it has to be inside a
    /// directory of the caller's own, see [`Self::create_temp_checkpoint_dir`].
    async fn create_checkpoint(
        &self,
        checkpointee: &Store,
        path: &Path,
        head: &BlockHeader,
    ) -> Result<(Store, Arc<Blockchain>), CommitterError> {
        checkpointee.wait_for_persistence_idle().await?;
        // Copying EthrexDB seals the tip. A sealed copy cannot be rewound by
        // changing chain history alone. Rebuild an older target from canonical blocks.
        if checkpointee.is_inline_merkle_v2()
            && checkpointee.get_latest_block_number()? > head.number
        {
            if checkpointee.get_canonical_block_hash(head.number).await? != Some(head.hash()) {
                return Err(CommitterError::FailedToCreateCheckpoint(format!(
                    "expected block {} with hash {:#x}",
                    head.number,
                    head.hash()
                )));
            }
            let (store, chain) = Self::get_checkpoint_from_path(
                self.genesis.clone(),
                self.blockchain.options.clone(),
                path,
                &self.rollup_store,
                None,
            )
            .await?;
            for number in 1..=head.number {
                let hash = checkpointee
                    .get_canonical_block_hash(number)
                    .await?
                    .ok_or_else(|| {
                        CommitterError::RetrievalError(format!("missing block {number}"))
                    })?;
                let (block, fee) = fetch_block_with_fee_config::<CommitterError>(
                    hash,
                    checkpointee,
                    &self.rollup_store,
                )
                .await?;
                execute_as_head(&store, &chain, block, fee).await?;
            }
            verify_checkpoint_head(&store, head).await?;
            return Ok((store, chain));
        }
        checkpointee.create_checkpoint(path)?;
        let (checkpoint_store, checkpoint_blockchain) = Self::get_checkpoint_from_path(
            self.genesis.clone(),
            self.blockchain.options.clone(),
            path,
            &self.rollup_store,
            Some(head),
        )
        .await?;
        verify_checkpoint_head(&checkpoint_store, head).await?;
        Ok((checkpoint_store, checkpoint_blockchain))
    }

    /// Creates the checkpoint of a batch, whose last block is `head`, from a store that
    /// holds that block and its state, and returns it opened.
    ///
    /// If the batch already has one it is replaced, see [`checkpoint_generations`], without
    /// touching it: it can be open, as the current checkpoint for example.
    ///
    /// [`checkpoint_generations`]: super::checkpoint_generations
    async fn publish_batch_checkpoint(
        &self,
        batch_number: u64,
        checkpointee: &Store,
        head: &BlockHeader,
    ) -> Result<Store, CommitterError> {
        let batch_dir = self
            .checkpoints_dir
            .join(batch_checkpoint_name(batch_number));
        let generation =
            NewGeneration::create(&batch_dir).map_err(|e| checkpoint_error(&batch_dir, e))?;
        let path = generation.checkpoint();
        {
            let (new_store, _new_blockchain) =
                self.create_checkpoint(checkpointee, &path, head).await?;
            // The latest states of a store are kept in memory only. A checkpoint is never
            // reorged, so write its head's state too and don't re-execute blocks to open it.
            new_store.commit_state_root_to_disk(head.state_root).await?;
            new_store.shutdown().await?;
        }
        {
            let _lock = lock_closed_store(&path).await?;
            generation
                .sync()
                .map_err(|e| checkpoint_error(&batch_dir, e))?;
        }

        // Check it as it is on disk, which is how it has to be found after a restart.
        let (checkpoint_store, _) = Self::get_checkpoint_from_path(
            self.genesis.clone(),
            self.blockchain.options.clone(),
            &path,
            &self.rollup_store,
            None,
        )
        .await?;
        verify_checkpoint_head(&checkpoint_store, head).await?;
        generation
            .publish()
            .map_err(|e| checkpoint_error(&batch_dir, e))?;
        Ok(checkpoint_store)
    }

    /// Opens the checkpoint in the directory of a batch if there is one and it is the one of
    /// `head`.
    ///
    /// It can be another one's, left from a batch that was reverted or written by an older
    /// build. That one is reported as missing, for the caller to create it again. One that
    /// can't be opened is not: it can be in use, or be the right one.
    async fn open_batch_checkpoint(
        genesis: Genesis,
        blockchain_opts: BlockchainOptions,
        batch_dir: &Path,
        rollup_store: &StoreRollup,
        head: &BlockHeader,
    ) -> Result<Option<Store>, CommitterError> {
        let Some(path) =
            current_checkpoint(batch_dir).map_err(|e| checkpoint_error(batch_dir, e))?
        else {
            return Ok(None);
        };
        let checkpoint_store = Self::open_checkpoint_store(genesis, &path)
            .await
            .inspect_err(|_| {
                warn!(
                    "Can't open the checkpoint at {}. If nothing is using it, delete {} for it to be created again",
                    path.display(),
                    batch_dir.display()
                )
            })?;
        // Check it first. The state of another block may be impossible to regenerate.
        if let Some(mismatch) = head_mismatch(&checkpoint_store, head).await? {
            warn!("Not using the checkpoint at {}: {mismatch}", path.display());
            return Ok(None);
        }
        Self::regenerate_checkpoint_state(&checkpoint_store, blockchain_opts, rollup_store).await?;
        verify_checkpoint_head(&checkpoint_store, head).await?;
        Ok(Some(checkpoint_store))
    }

    /// Returns a checkpoint store and blockchain from the given path.
    /// If the path does not exist, it creates a new store with the genesis state (this,
    /// should only happen on the very first run).
    ///
    /// If `head` is given, the checkpoint's head is moved back to it first.
    async fn get_checkpoint_from_path(
        genesis: Genesis,
        blockchain_opts: BlockchainOptions,
        path: &Path,
        rollup_store: &StoreRollup,
        head: Option<&BlockHeader>,
    ) -> Result<(Store, Arc<Blockchain>), CommitterError> {
        let checkpoint_store = Self::open_checkpoint_store(genesis, path).await?;
        if let Some(head) = head {
            rewind_checkpoint(&checkpoint_store, head).await?;
        }
        let checkpoint_blockchain =
            Self::regenerate_checkpoint_state(&checkpoint_store, blockchain_opts, rollup_store)
                .await?;
        Ok((checkpoint_store, checkpoint_blockchain))
    }

    async fn open_checkpoint_store(genesis: Genesis, path: &Path) -> Result<Store, CommitterError> {
        #[cfg(feature = "ethrexdb")]
        let engine_type = EngineType::EthrexDbPureRust;
        #[cfg(not(feature = "ethrexdb"))]
        let engine_type = EngineType::InMemory;

        if !path.exists() {
            info!("Creating genesis checkpoint at path {path:?}");
        }

        let mut checkpoint_store = Store::new(path, engine_type)?;
        checkpoint_store.add_initial_state(genesis).await?;
        Ok(checkpoint_store)
    }

    /// Makes the state of the checkpoint's head available.
    async fn regenerate_checkpoint_state(
        checkpoint_store: &Store,
        mut blockchain_opts: BlockchainOptions,
        rollup_store: &StoreRollup,
    ) -> Result<Arc<Blockchain>, CommitterError> {
        // Here we override the blockchain type with a default config
        // to avoid using the same `Arc<Mutex>` from the main blockchain.
        // It is fine to use the default L2Config since the corresponding
        // one for each block is fetched from the rollup store during head state regeneration.
        blockchain_opts.r#type = BlockchainType::L2(L2Config::default());

        let checkpoint_blockchain =
            Arc::new(Blockchain::new(checkpoint_store.clone(), blockchain_opts));

        regenerate_state(checkpoint_store, rollup_store, &checkpoint_blockchain, None).await?;

        Ok(checkpoint_blockchain)
    }

    /// Calldata to commit a batch whose last block is `head`.
    async fn commitment_calldata(
        &self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<Vec<u8>, CommitterError> {
        let l1_messages_merkle_root = compute_merkle_root(&batch.l1_out_message_hashes);
        let commit_hash_bytes = keccak(self.git_commit_hash.as_bytes());

        let mut calldata_values = vec![
            Value::Uint(U256::from(batch.number)),
            Value::FixedBytes(batch.state_root.0.to_vec().into()),
            Value::FixedBytes(l1_messages_merkle_root.0.to_vec().into()),
            Value::FixedBytes(batch.l1_in_messages_rolling_hash.0.to_vec().into()),
            Value::FixedBytes(head.hash().0.to_vec().into()),
            Value::Uint(U256::from(batch.non_privileged_transactions)),
        ];

        let (commit_function_signature, values) = if self.based {
            let mut encoded_blocks: Vec<Bytes> = Vec::new();

            let (blocks, _) = self.fetch_batch_blocks(batch, head).await?;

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

        Ok(encode_calldata(commit_function_signature, &values)?)
    }

    async fn send_commitment(
        &mut self,
        batch: &Batch,
        head: &BlockHeader,
    ) -> Result<H256, CommitterError> {
        // Getting here can take long, and what is committed can't be changed.
        self.ensure_canonical(batch, head).await?;
        let calldata = self.commitment_calldata(batch, head).await?;

        let gas_price = self.eth_client.get_gas_price_with_extra(20).await?;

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

    Ok(blob_gas_price_with_headroom(
        excess_blob_gas,
        blob_gas_used,
        arbitrary_base_blob_gas_price,
        headroom,
    )?)
}

/// The formula of [`estimate_blob_gas`], or an error if a step of it doesn't fit.
fn blob_gas_price_with_headroom(
    excess_blob_gas: u64,
    blob_gas_used: u64,
    arbitrary_base_blob_gas_price: u64,
    headroom: u64,
) -> Result<U256, BlobEstimationError> {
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

    let factor = 100u64
        .checked_add(headroom)
        .ok_or(BlobEstimationError::OverflowError)?;
    let gas_with_headroom = blob_gas
        .checked_mul(U256::from(factor))
        .ok_or(BlobEstimationError::OverflowError)?
        / 100;

    let blob_gas = U256::from(arbitrary_base_blob_gas_price)
        .checked_add(gas_with_headroom)
        .ok_or(BlobEstimationError::OverflowError)?;

    Ok(blob_gas)
}

/// Returns the header of a batch's last block, the one a checkpoint of the batch must have
/// at its head.
fn batch_head(
    store: &Store,
    batch_number: u64,
    last_block: BlockNumber,
    state_root: H256,
) -> Result<BlockHeader, CommitterError> {
    let head = store.get_block_header(last_block)?.ok_or_else(|| {
        CommitterError::RetrievalError(format!(
            "Header of block {last_block}, the last one of batch {batch_number}, not found"
        ))
    })?;
    if stored_header_hash(&head) != head.hash() {
        return Err(CommitterError::RetrievalError(format!(
            "The header stored for block {last_block} is not the one of its hash, {:#x}",
            head.hash()
        )));
    }
    if head.state_root != state_root {
        return Err(CommitterError::InvalidBatch(format!(
            "batch {batch_number} state root {state_root:#x} does not match block {last_block} state root {:#x}",
            head.state_root
        )));
    }
    Ok(head)
}

/// Same as [`batch_head`] for a batch in the rollup store, `None` if it isn't there.
async fn sealed_batch_head(
    store: &Store,
    rollup_store: &StoreRollup,
    batch_number: u64,
) -> Result<Option<BlockHeader>, CommitterError> {
    // The rollup store has a placeholder for batch 0, without the genesis state root.
    if batch_number == 0 {
        return Ok(None);
    }
    let Some(last_block) = rollup_store
        .get_block_numbers_by_batch(batch_number)
        .await?
        .and_then(|blocks| blocks.into_iter().max())
    else {
        return Ok(None);
    };
    let state_root = rollup_store
        .get_state_root_by_batch(batch_number)
        .await?
        .ok_or_else(|| {
            CommitterError::RetrievalError(format!("State root of batch {batch_number} not found"))
        })?;
    batch_head(store, batch_number, last_block, state_root).map(Some)
}

/// Fails unless the batch has blocks and they are the ones that follow block `parent`.
fn verify_batch_range(batch: &Batch, parent: BlockNumber) -> Result<(), CommitterError> {
    if batch.first_block > batch.last_block {
        return Err(CommitterError::InvalidBatch(format!(
            "batch {} has no blocks (first_block {}, last_block {})",
            batch.number, batch.first_block, batch.last_block
        )));
    }
    if parent.checked_add(1) != Some(batch.first_block) {
        return Err(CommitterError::InvalidBatch(format!(
            "batch {} starts at block {} but the one before ends at block {parent}",
            batch.number, batch.first_block
        )));
    }
    Ok(())
}

/// Fails unless `blocks` are the batch's: a chain from its first block to `head`.
fn verify_batch_blocks(
    batch: &Batch,
    head: &BlockHeader,
    blocks: &[Block],
) -> Result<(), CommitterError> {
    let mut hash = head.hash();
    for block in blocks.iter().rev() {
        if stored_header_hash(&block.header) != hash {
            return Err(not_ending_at(batch, head));
        }
        hash = block.header.parent_hash;
    }
    let first_block = blocks.first().map(|block| block.header.number);
    if first_block != Some(batch.first_block) {
        return Err(not_ending_at(batch, head));
    }
    Ok(())
}

fn not_ending_at(batch: &Batch, head: &BlockHeader) -> CommitterError {
    CommitterError::InvalidBatch(format!(
        "the blocks found for batch {}, {} to {}, are not the chain that ends at {:#x}",
        batch.number,
        batch.first_block,
        batch.last_block,
        head.hash()
    ))
}

/// Hash of the fields of a header read from a store. [`BlockHeader::hash`] gives the one it
/// was looked up by.
fn stored_header_hash(header: &BlockHeader) -> H256 {
    header.compute_block_hash(&NativeCrypto)
}

/// Moves the head of a new checkpoint back to `head`. The store a checkpoint is copied
/// from can be ahead of it, as the main store is when a committed batch's checkpoint has
/// to be rebuilt.
async fn rewind_checkpoint(checkpoint: &Store, head: &BlockHeader) -> Result<(), CommitterError> {
    let hash = head.hash();
    let checkpoint_hash = checkpoint.get_canonical_block_hash(head.number).await?;
    if checkpoint_hash != Some(hash) {
        return Err(CommitterError::FailedToCreateCheckpoint(format!(
            "expected block {} with hash {hash:#x}, the store to copy has {checkpoint_hash:?}",
            head.number
        )));
    }
    if checkpoint.get_latest_block_number()? != head.number {
        checkpoint
            .forkchoice_update(vec![(head.number, hash)], head.number, hash, None, None)
            .await?;
    }
    Ok(())
}

/// Returns in what the checkpoint's head differs from `head`, `None` if it is that block.
async fn head_mismatch(
    checkpoint: &Store,
    head: &BlockHeader,
) -> Result<Option<String>, CommitterError> {
    let number = checkpoint.get_latest_block_number()?;
    if number != head.number {
        return Ok(Some(format!(
            "checkpoint head is block {number}, expected block {}",
            head.number
        )));
    }
    let hash = head.hash();
    let canonical_hash = checkpoint.get_canonical_block_hash(number).await?;
    if canonical_hash != Some(hash) {
        return Ok(Some(format!(
            "checkpoint head is block {number} with hash {canonical_hash:?}, expected hash {hash:#x}"
        )));
    }
    let Some(stored) = checkpoint.get_block_header_by_hash(hash)? else {
        return Ok(Some(format!(
            "checkpoint does not have the header of its head, {hash:#x}"
        )));
    };
    let stored_hash = stored_header_hash(&stored);
    if (stored_hash, stored.number, stored.state_root) != (hash, head.number, head.state_root) {
        return Ok(Some(format!(
            "the header stored in the checkpoint for {hash:#x} is the one of block {} with hash {stored_hash:#x} and state root {:#x}",
            stored.number, stored.state_root
        )));
    }
    Ok(None)
}

/// Whether `head` is the checkpoint's head and the checkpoint has its state.
async fn is_at_head(checkpoint: &Store, head: &BlockHeader) -> Result<bool, CommitterError> {
    Ok(head_mismatch(checkpoint, head).await?.is_none() && checkpoint.has_block_state(head)?)
}

/// Fails unless `head` is the checkpoint's head and the checkpoint has its state.
async fn verify_checkpoint_head(
    checkpoint: &Store,
    head: &BlockHeader,
) -> Result<(), CommitterError> {
    if let Some(mismatch) = head_mismatch(checkpoint, head).await? {
        return Err(CommitterError::FailedToCreateCheckpoint(mismatch));
    }
    if !checkpoint.has_block_state(head)? {
        return Err(CommitterError::FailedToCreateCheckpoint(format!(
            "checkpoint does not have the state of its head, block {} with state root {:#x}",
            head.number, head.state_root
        )));
    }
    Ok(())
}

/// Takes the lock of a store that was just dropped, once nothing uses its files anymore.
///
/// Some threads can hold a store's database for a moment after the store is dropped. It
/// can't be opened again, and its files can still change, while they do.
async fn lock_closed_store(path: &Path) -> Result<DatadirLock, CommitterError> {
    let deadline = Instant::now() + STORE_CLOSE_TIMEOUT;
    loop {
        match DatadirLock::try_acquire(path) {
            Ok(lock) => return Ok(lock),
            Err(e) if Instant::now() >= deadline => return Err(e.into()),
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// Removes the one-time checkpoints of a run that was killed. Nothing can be using them: only
/// one node at a time runs on a data directory.
fn remove_leftover_one_time_checkpoints(checkpoints_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(checkpoints_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let is_one_time_checkpoint = entry
            .file_name()
            .to_str()
            .is_some_and(is_one_time_checkpoint_name)
            && entry.path().join(ONE_TIME_CHECKPOINT_MARKER).is_file();
        if !is_one_time_checkpoint {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            warn!("Can't remove {}: {e}", entry.path().display());
        }
    }
}

/// Whether a name is one that [`L1Committer::create_temp_checkpoint_dir`] gives: the prefix, the
/// batch number, and another number.
fn is_one_time_checkpoint_name(name: &str) -> bool {
    let is_number = |part: &str| part.parse::<u64>().is_ok_and(|n| n.to_string() == part);
    name.strip_prefix(ONE_TIME_CHECKPOINT_PREFIX)
        .and_then(|rest| rest.split_once('_'))
        .is_some_and(|(batch_number, suffix)| is_number(batch_number) && is_number(suffix))
}

fn checkpoint_error(batch_dir: &Path, e: std::io::Error) -> CommitterError {
    CommitterError::FailedToCreateCheckpoint(format!("{}: {e}", batch_dir.display()))
}

/// Executes a block that follows the store's head, with the fee config it was produced with, and
/// makes it the canonical head.
///
/// It is what to execute a chain of any length with. EthrexDB keeps the state of a limited number
/// of blocks in memory, and only writes the ones of canonical blocks to disk: executing them all
/// before a single forkchoice update runs out of room.
async fn execute_as_head(
    store: &Store,
    blockchain: &Blockchain,
    block: Block,
    fee_config: FeeConfig,
) -> Result<(), CommitterError> {
    let (number, hash) = (block.header.number, block.hash());
    blockchain.add_l2_block(block, fee_config)?;
    store
        .forkchoice_update(vec![(number, hash)], number, hash, None, None)
        .await?;
    Ok(())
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

        let Some(fee_config) = rollup_store.get_fee_config_by_block(block.hash()).await? else {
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
        return Err(CommitterError::RetrievalError(format!(
            "Header of block {head_block_number} not found, can't look for the last known state before it"
        )));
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
        // Otherwise this may never get to block 0.
        if parent_header.number != parent_number {
            return Err(CommitterError::RetrievalError(format!(
                "The header stored for block {parent_number} is the one of block {}",
                parent_header.number
            )));
        }

        current_last_header = parent_header;
    }

    let last_state_number = current_last_header.number;

    Ok(last_state_number)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::types::{
        BlockBody, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER,
        GenesisAccount, Transaction, TxKind,
    };
    use ethrex_l2_rpc::signer::{LocalSigner, Signable};
    use ethrex_rpc::{clients::EthClientError, types::block::RpcBlock};
    use ethrex_storage::DB_COMMIT_THRESHOLD;
    use ethrex_storage_rollup::EngineTypeRollup;
    use secp256k1::SecretKey;
    use serde_json::{Value as JsonValue, json};
    use std::sync::Mutex;
    use tempfile::TempDir;

    const RECIPIENT: Address = ethrex_common::H160([0xbe; 20]);

    pub(crate) struct Harness {
        pub(crate) committer: L1Committer,
        builder: Arc<Blockchain>,
        pub(crate) signer: Signer,
        head: BlockHeader,
        _dir: TempDir,
        #[cfg(feature = "ethrexdb")]
        _disk_guard: tokio::sync::MutexGuard<'static, ()>,
    }

    #[cfg(feature = "ethrexdb")]
    static DISK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn engine_type() -> EngineType {
        #[cfg(feature = "ethrexdb")]
        {
            EngineType::EthrexDbPureRust
        }
        #[cfg(not(feature = "ethrexdb"))]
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

    pub(crate) async fn harness() -> Harness {
        harness_with_store(engine_type()).await
    }

    /// `engine_type` is the main store's. Checkpoints use the build's one.
    async fn harness_with_store(engine_type: EngineType) -> Harness {
        #[cfg(feature = "ethrexdb")]
        let disk_guard = DISK_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("create temp dir");
        let signer: Signer =
            LocalSigner::new(SecretKey::from_slice(&[0x11; 32]).expect("valid secret key")).into();
        let genesis = l2_genesis(signer.address());

        let mut store = Store::new(dir.path().join("store"), engine_type).expect("open store");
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
            None,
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
            // Batches of a validium are produced without asking the L1 for its fork.
            validium: true,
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
            #[cfg(feature = "ethrexdb")]
            _disk_guard: disk_guard,
        }
    }

    impl Harness {
        pub(crate) fn store(&self) -> &Store {
            &self.committer.store
        }

        pub(crate) fn genesis(&self) -> &Genesis {
            &self.committer.genesis
        }

        /// The calldata that commits a batch if the node is based.
        pub(crate) async fn based_calldata(&mut self, batch: &Batch) -> Vec<u8> {
            self.committer.based = true;
            let head = self.header(batch.last_block);
            let calldata = self.committer.commitment_calldata(batch, &head).await;
            calldata.unwrap()
        }

        pub(crate) async fn build_blocks(&mut self, count: u64) {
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
                max_priority_fee_per_gas: 1_000_000_000.into(),
                max_fee_per_gas: 10_000_000_000_u64.into(),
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
            let tx_hash = self.builder.add_transaction_to_pool(tx).await.unwrap();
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
            .0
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
                .store_fee_config_by_block(hash, FeeConfig::default())
                .await
                .unwrap();
            self.builder
                .add_block_pipeline(block.clone(), None)
                .unwrap();
            store
                .forkchoice_update(
                    vec![(number, hash)],
                    number,
                    hash,
                    Some(number),
                    Some(number),
                )
                .await
                .unwrap();
            // As the block producer does once a block is canonical.
            self.builder.remove_transaction_from_pool(&tx_hash).unwrap();
            self.head = block.header;
        }

        pub(crate) fn batch(&self, number: u64, first_block: u64, last_block: u64) -> Batch {
            let head = self.store().get_block_header(last_block).unwrap();
            Batch {
                number,
                first_block,
                last_block,
                last_block_hash: head.as_ref().map(BlockHeader::hash),
                state_root: head.map(|head| head.state_root).unwrap_or_default(),
                ..Default::default()
            }
        }

        pub(crate) fn header(&self, number: u64) -> BlockHeader {
            self.store().get_block_header(number).unwrap().unwrap()
        }

        /// The given local batch as L1 has it once it is committed there.
        fn committed(&self, batch: &Batch) -> LastCommittedBatch {
            LastCommittedBatch {
                number: batch.number,
                state_root: batch.state_root,
                last_block_hash: self.header(batch.last_block).hash(),
            }
        }

        /// L1 before any batch is committed.
        fn nothing_committed(&self) -> LastCommittedBatch {
            LastCommittedBatch {
                number: 0,
                state_root: self.header(0).state_root,
                last_block_hash: H256::zero(),
            }
        }

        /// The generations of every batch, and any temporary directory left behind.
        fn checkpoints(&self) -> Vec<String> {
            let list = |dir: &Path| -> Vec<String> {
                std::fs::read_dir(dir).map_or(Vec::new(), |entries| {
                    entries
                        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                        .collect()
                })
            };
            let mut checkpoints = Vec::new();
            for name in list(&self.committer.checkpoints_dir) {
                for entry in list(&self.committer.checkpoints_dir.join(&name)) {
                    if entry.starts_with("generation_") {
                        checkpoints.push(format!("{name}/{entry}"));
                    }
                }
                if name.starts_with("temp_") {
                    checkpoints.push(name);
                }
            }
            checkpoints.sort();
            checkpoints
        }

        /// Starts an L1 node for the committer, see [`L1`].
        async fn start_l1(&mut self, blocks: Vec<LastCommittedBatch>) -> Arc<Mutex<L1>> {
            let l1 = Arc::new(Mutex::new(L1 {
                blocks,
                ..Default::default()
            }));
            let state = l1.clone();
            let answer = move |body: String| async move {
                let request: JsonValue = serde_json::from_str(&body).unwrap();
                let id = request.get("id");
                match state.lock().unwrap().answer(&request) {
                    Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    Err(message) => {
                        let error = json!({"code": -32000, "message": message});
                        json!({"jsonrpc": "2.0", "id": id, "error": error})
                    }
                }
                .to_string()
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let router = axum::Router::new().route("/", axum::routing::post(answer));
            tokio::spawn(async move { axum::serve(listener, router).await });

            self.committer.eth_client = EthClient::new(url.parse().unwrap()).unwrap();
            self.committer.timelock_address = Some(Address::repeat_byte(0x71));
            l1
        }
    }

    /// An L1 node that has an OnChainProposer and accepts any transaction.
    #[derive(Default)]
    struct L1 {
        /// The last committed batch at each block. The only one that has a commitment.
        ///
        /// All the blocks have the same number, as if each one replaced the one before.
        blocks: Vec<LastCommittedBatch>,
        /// The last verified batch, at all the blocks.
        last_verified: u64,
        /// Goes one forward after each read, until the last one.
        latest_block: usize,
        transactions: Vec<Transaction>,
        /// Whether the transactions revert.
        reverts: bool,
        /// Include the next transaction only when another one is sent, which is then rejected.
        includes_late: bool,
    }

    impl L1 {
        fn mine(&mut self) {
            if self.latest_block + 1 < self.blocks.len() {
                self.latest_block += 1;
            }
        }

        fn answer(&mut self, request: &JsonValue) -> Result<JsonValue, &'static str> {
            let param = |index: usize| request.get("params").unwrap().get(index).unwrap();
            let block_hash = |index: usize| H256(U256::from(index).to_big_endian());
            Ok(match request.get("method").unwrap().as_str().unwrap() {
                "eth_blockNumber" => json!("0x1"),
                "eth_getBlockByNumber" => {
                    // Nothing is mined for a block that is asked for by its number.
                    let number = param(0).as_str().unwrap().strip_prefix("0x");
                    let index = number.map(|number| usize::from_str_radix(number, 16).unwrap());
                    let header = BlockHeader {
                        number: u64::try_from(index.unwrap_or(self.latest_block)).unwrap(),
                        ..Default::default()
                    };
                    let hash = block_hash(index.unwrap_or(self.latest_block));
                    if index.is_none() {
                        self.mine();
                    }
                    json!(RpcBlock::build(header, BlockBody::empty(), hash, false).unwrap())
                }
                "eth_call" => {
                    let block = match param(1).get("blockHash") {
                        Some(hash) => (0..self.blocks.len())
                            .find(|index| *hash == json!(block_hash(*index)))
                            .unwrap(),
                        None => self.latest_block,
                    };
                    let batch = *self.blocks.get(block).unwrap();
                    self.mine();

                    let input = param(0).get("input").unwrap().as_str().unwrap();
                    let zero = H256::zero();
                    let number = H256(U256::from(batch.number).to_big_endian());
                    let is_call_to = |signature, values: &[Value]| {
                        let calldata = encode_calldata(signature, values).unwrap();
                        input == format!("0x{}", hex::encode(calldata))
                    };
                    let words = if is_call_to("lastCommittedBatch()", &[]) {
                        vec![number]
                    } else if is_call_to("lastVerifiedBatch()", &[]) {
                        vec![H256(U256::from(self.last_verified).to_big_endian())]
                    } else {
                        let values = [Value::Uint(U256::from(batch.number))];
                        assert!(is_call_to("batchCommitments(uint256)", &values));
                        vec![
                            batch.state_root,
                            zero,
                            zero,
                            zero,
                            batch.last_block_hash,
                            zero,
                            zero,
                        ]
                    };
                    let words: Vec<u8> = words.into_iter().flat_map(H256::to_fixed_bytes).collect();
                    json!(format!("0x{}", hex::encode(words)))
                }
                "eth_chainId" | "eth_gasPrice" => json!("0x1"),
                "eth_getTransactionCount" if self.transactions.is_empty() => json!("0x0"),
                "eth_getTransactionCount" => json!("0x1"),
                "eth_estimateGas" => json!("0x5208"),
                "eth_sendRawTransaction" => {
                    if self.includes_late && !self.transactions.is_empty() {
                        self.includes_late = false;
                        return Err("nonce too low");
                    }
                    let raw = param(0).as_str().unwrap().trim_start_matches("0x");
                    let transaction =
                        Transaction::decode_canonical(&hex::decode(raw).unwrap()).unwrap();
                    let hash = transaction.hash(&NativeCrypto);
                    self.transactions.push(transaction);
                    json!(hash)
                }
                "eth_getTransactionReceipt" if self.includes_late => JsonValue::Null,
                "eth_getTransactionReceipt" => json!({
                    "type": "0x2",
                    "status": if self.reverts { "0x0" } else { "0x1" },
                    "cumulativeGasUsed": "0x5208",
                    "logsBloom": format!("0x{}", "00".repeat(256)),
                    "logs": [],
                    "transactionHash": param(0),
                    "transactionIndex": "0x0",
                    "from": Address::zero(),
                    "to": Address::zero(),
                    "contractAddress": null,
                    "gasUsed": "0x5208",
                    "effectiveGasPrice": "0x1",
                    "blockHash": H256::zero(),
                    "blockNumber": "0x1",
                }),
                method => unreachable!("unexpected request: {method}"),
            })
        }
    }

    fn assert_invalid_batch<T>(result: Result<T, CommitterError>, expected: &str) {
        let Err(CommitterError::InvalidBatch(message)) = result else {
            unreachable!("expected an invalid batch: {expected}");
        };
        assert!(message.contains(expected), "{message}");
    }

    /// An operator can have directories of their own there, with any name.
    #[tokio::test]
    async fn only_one_time_checkpoints_are_removed_at_startup() {
        let mut h = harness().await;
        let dir = tempfile::tempdir().unwrap();
        h.committer.checkpoints_dir = dir.path().to_path_buf();
        for batch_number in [0, 3] {
            let one_time = h.committer.create_temp_checkpoint_dir(batch_number);
            std::fs::create_dir(one_time.unwrap().keep().join("store")).unwrap();
        }
        let without_marker = [
            "checkpoint_batch_3",
            "other",
            "temp_checkpoint_batch_3_20261222",
            "temp_checkpoint_batch_3_backup",
            "temp_checkpoint_batch_backup",
        ];
        let with_marker = [
            "temp_checkpoint_batch_",
            "temp_checkpoint_batch_3",
            "temp_checkpoint_batch_3_",
            "temp_checkpoint_batch_3_1_copy",
            "temp_checkpoint_batch_3_copy",
            "temp_checkpoint_batch__3",
            "temp_checkpoint_batch_copy",
            "temp_checkpoint_batch_copy_3",
        ];
        for name in without_marker.iter().chain(&with_marker) {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        for name in with_marker {
            std::fs::write(dir.path().join(name).join(ONE_TIME_CHECKPOINT_MARKER), "").unwrap();
        }

        remove_leftover_one_time_checkpoints(dir.path());

        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected = [without_marker.as_slice(), &with_marker].concat();
        expected.sort();
        assert_eq!(left, expected);
    }

    #[tokio::test]
    async fn missing_header_is_an_error_when_looking_for_the_last_known_state() {
        let mut h = harness().await;
        h.build_blocks(2).await;

        let result = find_last_known_state_root(h.store(), 3).await;

        let Err(CommitterError::RetrievalError(message)) = result else {
            unreachable!("block 3 does not exist");
        };
        assert!(message.contains("Header of block 3 not found"), "{message}");
    }

    /// The header found for a block can be a later one's if the database is corrupted. The
    /// search has to end anyway.
    #[tokio::test]
    async fn looking_for_the_last_known_state_ends_if_a_parent_is_not_older() {
        let h = harness_with_store(EngineType::InMemory).await;
        let mut blocks = Vec::new();
        let mut parent_hash = h.head.hash();
        for number in 1..=3 {
            let header = BlockHeader {
                number,
                parent_hash,
                state_root: H256::random(),
                hash: Default::default(),
                ..h.head.clone()
            };
            parent_hash = header.hash();
            blocks.push(Block::new(header, Default::default()));
        }
        let hashes: Vec<H256> = blocks.iter().map(Block::hash).collect();
        let [first, second, third] = hashes.try_into().unwrap();
        h.store().add_blocks(blocks).await.unwrap();

        for (canonical, expected) in [
            ([first, second], None),
            ([first, third], Some("block 2 is the one of block 3")),
            ([second, second], Some("block 1 is the one of block 2")),
        ] {
            let canonical = (1..).zip(canonical).chain([(3, third)]).collect();
            h.store()
                .forkchoice_update(canonical, 3, third, None, None)
                .await
                .unwrap();

            // In its own thread, for the test to fail if it never ends.
            let store = h.store().clone();
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                sender.send(futures::executor::block_on(find_last_known_state_root(
                    &store, 3,
                )))
            });
            let result = receiver
                .recv_timeout(Duration::from_secs(20))
                .expect("the search didn't end");

            match (result, expected) {
                (Ok(0), None) => {}
                (Err(CommitterError::RetrievalError(message)), Some(expected)) => {
                    assert!(message.contains(expected), "{message}");
                }
                (result, expected) => unreachable!("got {result:?}, expected {expected:?}"),
            }
        }
    }

    #[tokio::test]
    async fn batch_with_mismatched_state_root_fails_closed() {
        let mut h = harness().await;
        h.build_blocks(3).await;
        let mut batch = h.batch(1, 1, 3);
        batch.state_root = H256::repeat_byte(0x42);
        h.committer.rollup_store.seal_batch(batch).await.unwrap();
        let l1 = h.start_l1(vec![h.nothing_committed()]).await;

        let result = h.committer.commit_next_batch_to_l1().await;

        assert_invalid_batch(result, "does not match block 3 state root");
        assert_eq!(l1.lock().unwrap().transactions, []);
        assert_eq!(h.checkpoints(), Vec::<String>::new());
    }

    /// Batches committed between two reads of the contract must not be mixed, nor the ones of an
    /// L1 block and of another one with its number.
    #[tokio::test]
    async fn last_committed_batch_and_its_commitment_are_read_at_the_same_l1_block() {
        let mut h = harness().await;
        let [before, after] = [1, 2].map(|number| LastCommittedBatch {
            number,
            state_root: H256::from_low_u64_be(number),
            last_block_hash: H256::from_low_u64_be(number),
        });
        h.start_l1(vec![before, after]).await;

        for expected in [before, after] {
            let committed =
                get_last_committed_batch_commitment(&h.committer.eth_client, Address::zero())
                    .await
                    .unwrap();
            assert_eq!(committed, expected);
        }
    }

    /// A batch can be reverted on L1, and another one committed with its number.
    #[tokio::test]
    async fn local_batch_that_is_not_the_committed_one_is_rejected() {
        let mut h = harness().await;
        h.build_blocks(3).await;
        let batch = h.batch(1, 1, 3);
        h.committer
            .rollup_store
            .seal_batch(batch.clone())
            .await
            .unwrap();
        let committed = h.committed(&batch);
        let other = H256::repeat_byte(0x42);

        for committed in [
            LastCommittedBatch {
                state_root: other,
                ..committed
            },
            LastCommittedBatch {
                last_block_hash: other,
                ..committed
            },
        ] {
            let l1 = h.start_l1(vec![committed]).await;

            let result = h.committer.commit_next_batch_to_l1().await;

            assert_invalid_batch(result, "batch 1 on L1 has state root");
            assert_eq!(l1.lock().unwrap().transactions, []);
            assert_eq!(h.checkpoints(), Vec::<String>::new());
        }
    }

    #[tokio::test]
    async fn genesis_state_of_another_chain_is_rejected() {
        let mut h = harness().await;
        let committed = LastCommittedBatch {
            state_root: H256::repeat_byte(0x42),
            ..h.nothing_committed()
        };

        let result = h
            .committer
            .ensure_checkpoint_for_committed_batch(&committed)
            .await;

        assert_invalid_batch(result, "the genesis state root on L1");
    }

    #[tokio::test]
    async fn there_is_no_batch_after_the_last_number() {
        let mut h = harness().await;
        let committed = LastCommittedBatch {
            number: u64::MAX,
            ..h.nothing_committed()
        };
        h.start_l1(vec![committed]).await;

        let result = h.committer.commit_next_batch_to_l1().await;

        assert_invalid_batch(result, "there can't be a batch after");
    }

    /// Otherwise the next try would be a whole commit time later, and the node would report a
    /// batch that nobody committed.
    #[tokio::test]
    async fn only_a_committed_batch_is_taken_note_of() {
        let mut h = harness().await;
        let nothing_to_commit = h.nothing_committed();
        let not_synced_yet = LastCommittedBatch {
            number: 5,
            ..nothing_to_commit
        };

        for (committed, outcome) in [
            (nothing_to_commit, CommitStepOutcome::Idle),
            (not_synced_yet, CommitStepOutcome::Retry),
        ] {
            h.start_l1(vec![committed]).await;
            assert_eq!(
                h.committer.commit_next_batch_to_l1().await.unwrap(),
                outcome
            );

            h.committer.try_commit(1_000).await;

            assert_eq!(h.committer.last_committed_batch, 0);
            assert_eq!(h.committer.last_committed_batch_timestamp, 0);
        }
    }

    /// The last committed batch can also go back, if batches are reverted on L1.
    #[tokio::test]
    async fn health_has_the_last_batch_committed_on_l1() {
        for (last_committed_batch, l1_batch) in [(5, 0), (5, 2), (0, 2)] {
            let mut h = harness().await;
            let committed = LastCommittedBatch {
                number: l1_batch,
                ..h.nothing_committed()
            };
            h.start_l1(vec![committed]).await;
            h.committer.sequencer_state = SequencerStatus::Sequencing.into();
            h.committer.last_committed_batch = last_committed_batch;
            let committer = h.committer.spawn();

            let is_updated = async {
                loop {
                    let health = committer.request(l1_committer_protocol::Health).await;
                    if health.unwrap().last_committed_batch == l1_batch {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), is_updated)
                .await
                .expect("the batch on L1 isn't in the committer's health");
        }
    }

    /// A transaction can be included while it is being replaced. That it was included doesn't
    /// mean that it succeeded, then or in the usual case.
    #[tokio::test]
    async fn a_reverted_transaction_is_not_a_sent_one() {
        for (includes_late, reverts) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut h = harness().await;
            let l1 = h.start_l1(Vec::new()).await;
            {
                let mut l1 = l1.lock().unwrap();
                l1.includes_late = includes_late;
                l1.reverts = reverts;
            }
            // Gives up on a transaction right away, to replace it.
            let client = EthClient::new_with_config(
                h.committer.eth_client.urls.clone(),
                3,
                1,
                0,
                0,
                None,
                None,
            )
            .unwrap();
            let transaction = build_generic_tx(
                &client,
                TxType::EIP1559,
                RECIPIENT,
                h.signer.address(),
                Bytes::new(),
                Overrides {
                    max_fee_per_gas: Some(U256::one()),
                    max_priority_fee_per_gas: Some(U256::one()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            let result =
                send_tx_bump_gas_exponential_backoff(&client, transaction, &h.signer).await;

            let l1 = l1.lock().unwrap();
            let [sent] = l1.transactions.as_slice() else {
                unreachable!("only the first one is accepted");
            };
            let sent = sent.hash(&NativeCrypto);
            match result {
                Ok(hash) => assert_eq!((hash, reverts), (sent, false)),
                Err(EthClientError::TransactionReverted(hash)) => {
                    assert_eq!((hash, reverts), (sent, true));
                }
                Err(e) => unreachable!("{e}"),
            }
        }
    }

    #[tokio::test]
    async fn checkpoint_of_an_in_memory_store_fails_closed() {
        let mut h = harness_with_store(EngineType::InMemory).await;
        h.build_blocks(3).await;
        let batch = h.batch(1, 1, 2);
        let committed = h.committed(&batch);
        h.committer.rollup_store.seal_batch(batch).await.unwrap();

        let result = h
            .committer
            .ensure_checkpoint_for_committed_batch(&committed)
            .await;

        let Err(CommitterError::StoreError(e)) = result else {
            unreachable!("an in-memory store can't be copied to disk");
        };
        assert!(e.to_string().contains("in-memory"), "{e}");
        assert_eq!(h.checkpoints(), Vec::<String>::new());
    }

    /// Tests of checkpoints that are written, closed and read back from disk.
    #[cfg(feature = "ethrexdb")]
    mod on_disk {
        use super::*;
        use crate::sequencer::utils::read_trusted_block_by_hash;
        use ethrex_common::types::{
            AccountInfo, AccountUpdate, compute_transactions_root, validate_block_body,
        };
        use ethrex_storage_rollup::SQLStore;
        use std::sync::atomic::{AtomicBool, Ordering};

        #[tokio::test]
        async fn l2_journal_replays_signed_blocks_with_their_fee_configs() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let dir = tempfile::tempdir().unwrap();
            let journal = dir.path().join("ethrexdb.journal");
            let open = || async {
                let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
                store
                    .add_initial_state(h.committer.genesis.clone())
                    .await
                    .unwrap();
                let chain = Blockchain::new(store.clone(), h.builder.options.clone());
                (store, chain)
            };
            {
                let (store, chain) = open().await;
                assert!(!store.l2_journal_enabled());
                assert!(store.attach_l2_journal(&journal, false).is_err());
                assert!(!journal.exists());
                assert!(store.attach_l2_journal(&journal, true).unwrap().is_empty());
                for n in 1..=3 {
                    let block = h.block(n).await;
                    let fee = h
                        .rollup_store()
                        .get_fee_config_by_block(block.hash())
                        .await
                        .unwrap()
                        .unwrap();
                    chain.add_l2_block(block.clone(), fee).unwrap();
                    store
                        .append_l2_journal(&block.header, &block.encode_to_vec())
                        .unwrap();
                }
                drop(chain);
                store.shutdown().await.unwrap();
            }
            // Same genesis, different database UUID. Attaching must not rewrite the journal.
            assert!(h.store().attach_l2_journal(&journal, false).is_err());
            {
                let (store, chain) = open().await;
                let recovered = store.attach_l2_journal(&journal, false).unwrap();
                assert_eq!(recovered.len(), 3);
                for block in recovered {
                    let hash = block.hash();
                    let n = block.header.number;
                    assert_eq!(hash, h.header(n).hash());
                    let fee = h
                        .rollup_store()
                        .get_fee_config_by_block(hash)
                        .await
                        .unwrap()
                        .unwrap();
                    chain.add_l2_block(block, fee).unwrap();
                    store
                        .forkchoice_update(vec![(n, hash)], n, hash, Some(n), Some(n))
                        .await
                        .unwrap();
                }
                store
                    .checkpoint_inline_merkle_v2_through(h.head.hash())
                    .unwrap();
                assert_eq!(
                    store.verify_inline_merkle_v2().unwrap(),
                    Some(h.head.state_root)
                );
                drop(chain);
                store.shutdown().await.unwrap();
            }
            let (store, _) = open().await;
            assert!(store.attach_l2_journal(&journal, false).unwrap().is_empty());
        }

        impl Harness {
            fn rollup_store(&self) -> &StoreRollup {
                &self.committer.rollup_store
            }

            /// Makes the main store's block at the given height another one with the same state.
            async fn replace_block(&self, number: u64) -> BlockHeader {
                let mut block = self.block(number).await;
                let receipts = self.committer.block_receipts(&block).await.unwrap();
                block.header.extra_data = Bytes::from_static(b"other");
                self.replace_block_with(block, receipts).await
            }

            /// Makes the main store's block at the given height another one without transactions.
            async fn empty_block(&self, number: u64) -> BlockHeader {
                let mut block = self.block(number).await;
                block.body.transactions.clear();
                block.header.transactions_root = compute_transactions_root(&[], &NativeCrypto);
                self.replace_block_with(block, Vec::new()).await
            }

            async fn replace_block_with(
                &self,
                mut block: Block,
                receipts: Vec<Receipt>,
            ) -> BlockHeader {
                block.header.hash = Default::default();
                let head = block.header.clone();
                self.store().add_block(block).await.unwrap();
                self.store()
                    .add_receipts(head.hash(), receipts)
                    .await
                    .unwrap();
                self.committer
                    .rollup_store
                    .store_fee_config_by_block(head.hash(), FeeConfig::default())
                    .await
                    .unwrap();
                self.make_canonical(&head).await;
                head
            }

            async fn block(&self, number: u64) -> Block {
                let block = self.store().get_block_by_number(number).await;
                block.unwrap().unwrap()
            }

            async fn prover_input(&self, version: &str) -> Option<ProverInputData> {
                self.committer
                    .rollup_store
                    .get_prover_input_by_batch_and_version(1, version)
                    .await
                    .unwrap()
            }

            async fn make_canonical(&self, head: &BlockHeader) {
                let hash = head.hash();
                if self.store().is_inline_merkle_v2()
                    && !self.store().has_block_state(head).unwrap()
                {
                    let block = self.store().get_block_by_hash_sync(hash).unwrap().unwrap();
                    let parent = self
                        .store()
                        .get_block_header_by_hash(head.parent_hash)
                        .unwrap()
                        .unwrap();
                    self.store()
                        .rollback_inline_merkle_v2_to_block(
                            parent.number,
                            head.parent_hash,
                            parent.state_root,
                        )
                        .unwrap();
                    self.builder
                        .add_l2_block(block, FeeConfig::default())
                        .unwrap();
                }
                self.store()
                    .forkchoice_update(vec![(head.number, hash)], head.number, hash, None, None)
                    .await
                    .unwrap();
            }

            /// The directory of a batch. A database directly in it is a checkpoint too.
            fn batch_dir(&self, batch_number: u64) -> PathBuf {
                self.committer
                    .checkpoints_dir
                    .join(batch_checkpoint_name(batch_number))
            }

            /// Seals a batch, and makes L1 have it as the last committed one.
            async fn ensure_checkpoint_for(&mut self, batch: &Batch) -> Result<(), CommitterError> {
                self.seal(batch.clone()).await;
                let committed = self.committed(batch);
                self.committer
                    .ensure_checkpoint_for_committed_batch(&committed)
                    .await
                    .map(|head| assert_eq!(head.unwrap(), self.header(batch.last_block)))
            }

            async fn seal(&self, batch: Batch) {
                self.committer.rollup_store.seal_batch(batch).await.unwrap();
            }

            /// Seals batch 1 again with the prover input it has, as a version that didn't store
            /// the hash of its last block did.
            async fn seal_without_last_block_hash(&self, batch: Batch, version: &str) {
                let prover_input = self.prover_input(version).await.unwrap();
                let batch = Batch {
                    last_block_hash: None,
                    ..batch
                };
                self.committer
                    .rollup_store
                    .seal_batch_with_prover_input(batch, version, prover_input)
                    .await
                    .unwrap();
            }

            /// Returns whether it was sealed.
            async fn seal_from_peer(&self, batch: Batch) -> bool {
                let rollup_store = &self.committer.rollup_store;
                rollup_store
                    .seal_next_batch(batch, Default::default())
                    .await
                    .unwrap()
            }

            /// Opens the store at `path` as it is on disk: no block is re-executed to make up
            /// for a state that isn't there.
            async fn open(&self, path: &Path) -> Store {
                let mut store = Store::new(path, EngineType::EthrexDbPureRust).unwrap();
                store
                    .add_initial_state(self.committer.genesis.clone())
                    .await
                    .unwrap();
                store
            }

            async fn reopen(&self, store: Store) -> Store {
                let path = store.get_store_directory().unwrap();
                close(store).await;
                self.open(&path).await
            }

            async fn reopen_current_checkpoint(&mut self) -> Store {
                let closed = Store::new("", EngineType::InMemory).unwrap();
                let checkpoint =
                    std::mem::replace(&mut self.committer.current_checkpoint_store, closed);
                self.reopen(checkpoint).await
            }

            /// Asserts that a checkpoint read back from disk is the one of a batch.
            async fn assert_holds_batch(&self, reopened: &Store, batch: &Batch) {
                assert_eq!(
                    Some(reopened.get_store_directory().unwrap()),
                    current_checkpoint(&self.batch_dir(batch.number)).unwrap()
                );
                assert_eq!(
                    reopened.get_latest_block_number().unwrap(),
                    batch.last_block
                );
                for number in 0..=batch.last_block {
                    assert_eq!(
                        reopened.get_canonical_block_hash(number).await.unwrap(),
                        Some(self.header(number).hash()),
                        "canonical hash of block {number}"
                    );
                }
                assert_eq!(
                    reopened
                        .get_canonical_block_hash(batch.last_block + 1)
                        .await
                        .unwrap(),
                    None
                );
                let finalized = reopened.get_finalized_block_number().await.unwrap();
                assert!(finalized.is_none_or(|number| number <= batch.last_block));
                let head = self.header(batch.last_block);
                assert_eq!(head.state_root, batch.state_root);
                assert!(reopened.has_block_state(&head).unwrap());
                assert_eq!(
                    reopened
                        .get_account_info(batch.last_block, RECIPIENT)
                        .await
                        .unwrap()
                        .unwrap()
                        .balance,
                    U256::from(batch.last_block),
                    "every block sends 1 wei to the recipient"
                );
            }
        }

        /// Asserts that some calldata commits the given batch, ending at the given block.
        fn assert_commits(calldata: &[u8], batch_number: u64, head: &BlockHeader) {
            let word = |index: usize| {
                let start = 4 + index * 32;
                H256::from_slice(calldata.get(start..start + 32).unwrap())
            };
            assert_eq!(word(0), H256(U256::from(batch_number).to_big_endian()));
            assert_eq!(word(1), head.state_root);
            assert_eq!(word(4), head.hash());
        }

        async fn close(store: Store) {
            let path = store.get_store_directory().unwrap();
            drop(store);
            lock_closed_store(&path).await.unwrap();
        }

        #[tokio::test]
        async fn executing_batch_advances_checkpoint_head_to_batch_last_block() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let batch = h.batch(1, 1, 3);

            let (_dir, one_time_store, one_time_blockchain) =
                h.committer.generate_one_time_checkpoint(1).await.unwrap();
            h.committer
                .execute_batch_to_generate_checkpoint(
                    &batch,
                    &h.header(3),
                    &one_time_store,
                    one_time_blockchain,
                )
                .await
                .unwrap();

            verify_checkpoint_head(&one_time_store, &h.header(3))
                .await
                .unwrap();
        }

        /// The blocks of a batch are not even read unless they are the ones after the
        /// checkpoint: these ranges can be anything a database has.
        #[tokio::test]
        async fn batch_with_blocks_other_than_the_next_ones_fails_closed() {
            let mut h = harness_with_checkpointed_first_batch().await;
            h.build_blocks(3).await;
            let head = h.header(5);
            h.committer.rollup_store =
                StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();

            for (first_block, last_block, expected) in [
                (4, 5, "starts at block 4 but the one before ends at block 2"),
                (2, 5, "starts at block 2 but the one before ends at block 2"),
                (1, 5, "starts at block 1 but the one before ends at block 2"),
                (0, u64::MAX, "starts at block 0 but the one before"),
                (3, 2, "has no blocks"),
            ] {
                let batch = Batch {
                    number: 2,
                    first_block,
                    last_block,
                    ..Default::default()
                };

                let result = h
                    .committer
                    .generate_checkpoint_for_batch(&batch, &head)
                    .await;

                assert_invalid_batch(result, expected);
                assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);
            }
        }

        /// Even if everything else about it is in place, checkpoint included.
        #[tokio::test]
        async fn sealed_batch_that_overlaps_the_committed_one_is_not_committed() {
            let mut h = harness_with_checkpointed_first_batch().await;
            h.build_blocks(3).await;
            let committed = h.batch(1, 1, 2);
            h.committer
                .publish_batch_checkpoint(2, h.store(), &h.header(5))
                .await
                .unwrap();
            h.seal(committed.clone()).await;
            h.seal(h.batch(2, 2, 5)).await;
            let l1 = h.start_l1(vec![h.committed(&committed)]).await;

            let result = h.committer.commit_next_batch_to_l1().await;

            assert_invalid_batch(
                result,
                "starts at block 2 but the one before ends at block 2",
            );
            assert_eq!(l1.lock().unwrap().transactions, []);
        }

        /// The main store goes on past the committed batch. A checkpoint rebuilt from it must
        /// end where the batch does, not at the main store's head.
        #[tokio::test]
        async fn checkpoint_rebuilt_from_the_main_store_ends_at_the_batch_last_block() {
            let mut h = harness().await;
            h.build_blocks(8).await;
            let batch = h.batch(1, 1, 3);

            h.ensure_checkpoint_for(&batch).await.unwrap();

            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
            assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);
            assert_eq!(h.store().get_latest_block_number().unwrap(), 8);
        }

        /// The node has the checkpoints in the directory of the main store.
        #[tokio::test]
        async fn checkpoint_of_the_head_is_created_in_the_directory_of_the_main_store() {
            let mut h = harness().await;
            h.committer.checkpoints_dir = h.store().get_store_directory().unwrap();
            h.build_blocks(3).await;
            let batch = h.batch(1, 1, 3);

            h.ensure_checkpoint_for(&batch).await.unwrap();

            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
        }

        /// More blocks than the ones EthrexDB keeps in memory have to be executed at once if the
        /// last checkpoint is that old.
        #[tokio::test]
        async fn checkpoint_is_rebuilt_from_more_blocks_than_the_ones_kept_in_memory() {
            let mut h = harness().await;
            let window = u64::try_from(h.store().inline_merkle_v2_rollback_window()).unwrap();
            let last_block = window + 45;
            h.build_blocks(last_block + 10).await;
            let batch = h.batch(1, 1, last_block);

            h.ensure_checkpoint_for(&batch).await.unwrap();

            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
        }

        #[tokio::test]
        async fn prover_witness_spans_the_native_rollback_window() {
            let mut h = harness().await;
            let end = u64::try_from(h.store().inline_merkle_v2_rollback_window()).unwrap() + 5;
            h.build_blocks(end).await;
            let batch = h.batch(1, 1, end);
            let head = h.header(end).clone();
            let input = h
                .committer
                .generate_batch_prover_input(&batch, &head)
                .await
                .unwrap();
            assert_eq!(input.blocks.last().unwrap().hash(), head.hash());
            assert_eq!(input.blocks.len(), usize::try_from(end).unwrap());
        }

        /// Checkpoints, and a clean shutdown, leave the latest blocks unsealed. The node executes
        /// them again when it starts, and then creates the journal.
        #[tokio::test]
        async fn l2_journal_can_be_created_on_a_chain_with_blocks() {
            let mut h = harness().await;
            h.build_blocks(4).await;
            let dir = tempfile::tempdir().unwrap();
            let journal = dir.path().join("ethrexdb.journal");
            let open = || async {
                let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
                let genesis = h.committer.genesis.clone();
                store.add_initial_state(genesis).await.unwrap();
                let chain = Arc::new(Blockchain::new(store.clone(), h.builder.options.clone()));
                regenerate_state(&store, h.rollup_store(), &chain, None)
                    .await
                    .unwrap();
                (store, chain)
            };
            {
                let (store, chain) = open().await;
                for number in 1..=3 {
                    let block = h.block(number).await;
                    execute_as_head(&store, &chain, block, FeeConfig::default())
                        .await
                        .unwrap();
                }
                drop(chain);
                store.shutdown().await.unwrap();
            }
            {
                let (store, chain) = open().await;
                let durable = store.inline_merkle_v2_durable_head_block().unwrap();
                assert!(durable.0 < 3, "the shutdown has to leave blocks unsealed");

                // The head has to be sealed, and only a canonical one can.
                let block = h.block(4).await;
                chain
                    .add_l2_block(block.clone(), FeeConfig::default())
                    .unwrap();
                assert!(store.attach_l2_journal(&journal, true).is_err());
                assert!(!journal.exists());
                store
                    .rollback_inline_merkle_v2_if_head(4, block.hash(), block.header.state_root)
                    .unwrap();

                assert!(store.attach_l2_journal(&journal, true).unwrap().is_empty());
                let durable = store.inline_merkle_v2_durable_head_block().unwrap();
                assert_eq!((durable.0, durable.1), (3, h.header(3).hash()));

                // Journaled, but the node stops before it is canonical.
                chain
                    .add_l2_block(block.clone(), FeeConfig::default())
                    .unwrap();
                store
                    .append_l2_journal(&block.header, &block.encode_to_vec())
                    .unwrap();
                drop(chain);
                store.shutdown().await.unwrap();
            }
            let (store, chain) = open().await;
            // `create` can stay set.
            let blocks = store.attach_l2_journal(&journal, true).unwrap();
            assert_eq!(blocks, [h.block(4).await]);
            for block in blocks {
                execute_as_head(&store, &chain, block, FeeConfig::default())
                    .await
                    .unwrap();
            }
            assert_eq!(store.get_latest_block_number().unwrap(), 4);
        }

        /// A block in the journal may have been published right before a crash, so nothing that
        /// goes wrong while it is replayed can drop it.
        #[tokio::test]
        async fn a_replayed_block_is_not_dropped_from_the_l2_journal() {
            let mut h = harness().await;
            h.build_blocks(1).await;
            let block = h.block(1).await;
            let dir = tempfile::tempdir().unwrap();
            let journal = dir.path().join("ethrexdb.journal");
            for is_created in [true, false, false] {
                let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
                let genesis = h.committer.genesis.clone();
                store.add_initial_state(genesis).await.unwrap();
                let chain = Blockchain::new(store.clone(), h.builder.options.clone());
                let blocks = store.attach_l2_journal(&journal, is_created).unwrap();
                assert_eq!(blocks.len(), usize::from(!is_created));
                chain
                    .add_l2_block(block.clone(), FeeConfig::default())
                    .unwrap();
                if is_created {
                    store
                        .append_l2_journal(&block.header, &block.encode_to_vec())
                        .unwrap();
                } else {
                    let header = &block.header;
                    store
                        .rollback_inline_merkle_v2_if_head(1, block.hash(), header.state_root)
                        .unwrap_err();
                }
                drop(chain);
                store.shutdown().await.unwrap();
            }
        }

        /// Builds blocks until the main store, which only keeps the latest states, doesn't have the
        /// one of the given block anymore.
        async fn build_blocks_until_state_is_lost(h: &mut Harness, number: u64) {
            let kept_states = u64::try_from(DB_COMMIT_THRESHOLD).unwrap();
            h.build_blocks(kept_states + 2).await;
            h.store().wait_for_persistence_idle().await.unwrap();
            h.store()
                .checkpoint_inline_merkle_v2_through(h.head.hash())
                .unwrap();
            assert!(!h.store().has_block_state(&h.header(number)).unwrap());
        }

        /// The state is made again from the last checkpoint there is before the batch. If it can't
        /// be, there is no checkpoint to write, not even one with another state.
        #[tokio::test]
        async fn batch_whose_state_left_the_main_store_is_executed_again() {
            let mut h = harness().await;
            h.build_blocks(6).await;
            build_blocks_until_state_is_lost(&mut h, 6).await;
            let batches = [h.batch(1, 1, 2), h.batch(2, 3, 4), h.batch(3, 5, 6)];

            // The blocks after the genesis one can't be executed without their fee configs.
            let complete = h.committer.rollup_store.clone();
            let store = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();
            store.init().await.unwrap();
            h.committer.rollup_store = store;
            for batch in &batches {
                h.seal(batch.clone()).await;
            }
            let [first, _, last] = &batches;
            // Twice, because what the first attempt leaves is what the second one finds.
            for _ in 0..2 {
                let committed = h.committed(last);
                let result = h
                    .committer
                    .ensure_checkpoint_for_committed_batch(&committed)
                    .await;
                assert!(matches!(result, Err(CommitterError::RollupStoreError(_))));
                assert_eq!(h.checkpoints(), Vec::<String>::new());
            }

            let without_fee_configs =
                std::mem::replace(&mut h.committer.rollup_store, complete.clone());
            h.ensure_checkpoint_for(first).await.unwrap();
            assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);

            // Only the blocks after that checkpoint have to be executed.
            h.committer.rollup_store = without_fee_configs;
            for number in 3..=6 {
                let hash = h.header(number).hash();
                let fee_config = complete.get_fee_config_by_block(hash).await;
                let stored = h
                    .rollup_store()
                    .store_fee_config_by_block(hash, fee_config.unwrap().unwrap());
                stored.await.unwrap();
            }
            let committed = h.committed(last);
            let head = h
                .committer
                .ensure_checkpoint_for_committed_batch(&committed)
                .await
                .unwrap();
            assert_eq!(head, Some(h.header(6)));
            assert_eq!(
                h.checkpoints(),
                [
                    "checkpoint_batch_1/generation_1",
                    "checkpoint_batch_3/generation_1"
                ]
            );
            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, last).await;
        }

        /// The node goes on importing blocks after the last batch that the other one committed, until
        /// it takes over.
        #[tokio::test]
        async fn a_node_commits_after_following_past_the_states_its_main_store_keeps() {
            // It may not have been running when the batch was committed.
            for is_following in [true, false] {
                let mut h = harness().await;
                h.build_blocks(2).await;
                let batch = Batch {
                    last_block_hash: None,
                    ..h.batch(1, 1, 2)
                };
                assert!(h.seal_from_peer(batch.clone()).await);
                let l1 = h.start_l1(vec![h.committed(&batch)]).await;
                if is_following {
                    h.committer.follow_committed_batches().await.unwrap();
                    assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);
                }
                build_blocks_until_state_is_lost(&mut h, 2).await;
                let head = h.head.clone();

                let outcome = h.committer.commit_next_batch_to_l1().await.unwrap();

                assert_eq!(outcome, CommitStepOutcome::Committed(2));
                assert_eq!(
                    h.checkpoints(),
                    [
                        "checkpoint_batch_1/generation_1",
                        "checkpoint_batch_2/generation_1"
                    ]
                );
                let l1 = l1.lock().unwrap();
                let [transaction] = l1.transactions.as_slice() else {
                    unreachable!("one batch, one transaction");
                };
                assert_commits(transaction.data(), 2, &head);
            }
        }

        /// It never commits by itself while it follows.
        #[tokio::test]
        async fn a_committer_that_follows_has_the_checkpoints_that_can_be_needed() {
            let mut h = harness().await;
            h.build_blocks(4).await;
            let batches = [h.batch(1, 1, 1), h.batch(2, 2, 2), h.batch(3, 3, 3)];
            for batch in &batches {
                h.seal(batch.clone()).await;
                if batch.number < 3 {
                    let head = h.header(batch.last_block);
                    let checkpoint =
                        h.committer
                            .publish_batch_checkpoint(batch.number, h.store(), &head);
                    close(checkpoint.await.unwrap()).await;
                }
            }
            let unrelated = h.committer.checkpoints_dir.join("checkpoint_batch_01");
            std::fs::create_dir(&unrelated).unwrap();
            let [_, _, last] = &batches;
            let l1 = h.start_l1(vec![h.committed(last)]).await;
            l1.lock().unwrap().last_verified = 2;
            let dirs = [0, 1, 2, 3].map(|number| h.batch_dir(number));
            let state = h.committer.sequencer_state.clone();
            state.new_status(SequencerStatus::Following);
            let Harness {
                committer,
                _dir,
                #[cfg(feature = "ethrexdb")]
                _disk_guard,
                ..
            } = h;

            let committer = committer.with_options(Backend::Blocking).spawn().unwrap();

            let is_done = || {
                let exist = dirs.each_ref().map(|dir| dir.exists());
                exist == [false, false, true, true]
                    && current_checkpoint(&dirs[3]).unwrap().is_some()
            };
            let done = async {
                while !is_done() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let done = tokio::time::timeout(Duration::from_secs(30), done).await;
            // The runtime waits for it, also if the test fails.
            committer.send(l1_committer_protocol::Abort).unwrap();
            committer.join().await;
            assert!(done.is_ok(), "it doesn't have them");
            assert!(unrelated.exists());
            assert_eq!(l1.lock().unwrap().transactions, []);
        }

        #[tokio::test]
        async fn valid_checkpoint_of_the_committed_batch_is_loaded_from_disk() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let batch = h.batch(1, 1, 3);
            let checkpoint = h
                .committer
                .publish_batch_checkpoint(1, h.store(), &h.header(3))
                .await
                .unwrap();
            close(checkpoint).await;

            // The second time the current store is that checkpoint already.
            for _ in 0..2 {
                h.ensure_checkpoint_for(&batch).await.unwrap();
                assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);
            }

            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
        }

        /// A directory with the right name is not enough: this one is a complete store, but
        /// its head is not the batch's last block.
        #[tokio::test]
        async fn existing_checkpoint_with_another_head_is_replaced() {
            for stale_head in [2, 8] {
                let mut h = harness().await;
                h.build_blocks(stale_head).await;
                h.store().wait_for_persistence_idle().await.unwrap();
                h.store().create_checkpoint(h.batch_dir(1)).unwrap();
                h.build_blocks(8 - stale_head).await;
                let batch = h.batch(1, 1, 3);

                h.ensure_checkpoint_for(&batch).await.unwrap();

                let reopened = h.reopen_current_checkpoint().await;
                h.assert_holds_batch(&reopened, &batch).await;
                assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);
            }
        }

        /// Replacing a checkpoint doesn't take it away from whoever has it open. The
        /// committer itself can, as its current one.
        #[tokio::test]
        async fn replaced_checkpoint_is_still_usable_by_whoever_has_it_open() {
            let mut h = harness_with_checkpointed_first_batch().await;
            h.build_blocks(3).await;
            let replaced = h.committer.current_checkpoint_store.clone();
            let batch = h.batch(1, 1, 3);

            h.ensure_checkpoint_for(&batch).await.unwrap();

            assert_eq!(
                h.checkpoints(),
                [
                    "checkpoint_batch_1/generation_1",
                    "checkpoint_batch_1/generation_2"
                ]
            );
            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
            // This uses the files of the replaced one, by their paths.
            let copy_path = h.committer.checkpoints_dir.join("copy");
            replaced.create_checkpoint(&copy_path).unwrap();
            let copy = h.open(&copy_path).await;
            verify_checkpoint_head(&copy, &h.header(2)).await.unwrap();
        }

        /// A checkpoint that can't be opened, here because it is open already, may well be
        /// the right one.
        #[tokio::test]
        async fn checkpoint_in_use_is_not_replaced() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let batch = h.batch(1, 1, 3);
            let in_use = h
                .committer
                .publish_batch_checkpoint(1, h.store(), &h.header(3))
                .await
                .unwrap();

            let result = h.ensure_checkpoint_for(&batch).await;

            assert!(matches!(result, Err(CommitterError::StoreError(_))));
            assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);
            verify_checkpoint_head(&in_use, &h.header(3)).await.unwrap();

            close(in_use).await;
            h.ensure_checkpoint_for(&batch).await.unwrap();
            assert_eq!(h.checkpoints(), ["checkpoint_batch_1/generation_1"]);
        }

        /// The process can stop at any point while a checkpoint is replaced. After a restart
        /// the previous one has to be found and used.
        #[tokio::test]
        async fn interrupted_replacement_recovers_the_previous_checkpoint() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let batch = h.batch(1, 1, 3);
            h.seal(batch.clone()).await;
            let checkpoint = h
                .committer
                .publish_batch_checkpoint(1, h.store(), &h.header(3))
                .await
                .unwrap();
            close(checkpoint).await;
            h.build_blocks(2).await;

            let partial = h.batch_dir(1).join("generation_2");
            std::fs::create_dir_all(partial.join("store")).unwrap();
            std::fs::write(partial.join("store/CURRENT"), "MANIFEST-").unwrap();
            let complete = h.batch_dir(1).join("generation_3");
            std::fs::create_dir(&complete).unwrap();
            h.store().wait_for_persistence_idle().await.unwrap();
            h.store().create_checkpoint(complete.join("store")).unwrap();
            let not_renamed = h.batch_dir(1).join("current_generation.tmp");
            std::fs::write(not_renamed, "generation_3").unwrap();

            let recovered = L1Committer::open_startup_checkpoint(
                &h.committer.genesis,
                &h.committer.blockchain.options,
                &h.committer.checkpoints_dir,
                h.store(),
                &h.committer.rollup_store,
                1,
            )
            .await
            .unwrap();

            assert_eq!(
                recovered.get_store_directory().unwrap(),
                h.batch_dir(1).join("generation_1/store")
            );
            h.assert_holds_batch(&recovered, &batch).await;
            h.committer.current_checkpoint_store = recovered;
            h.ensure_checkpoint_for(&batch).await.unwrap();
            assert_eq!(h.checkpoints().len(), 3, "there was no need for another");
        }

        /// Stores give the header of a block with the hash it was looked up by, whatever the
        /// header says.
        #[tokio::test]
        async fn checkpoint_with_a_corrupted_header_is_replaced() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let batch = h.batch(1, 1, 3);
            let head = h.header(3);
            let checkpoint = h
                .committer
                .publish_batch_checkpoint(1, h.store(), &head)
                .await
                .unwrap();
            let corrupted = BlockHeader {
                timestamp: head.timestamp + 1,
                parent_hash: H256::repeat_byte(0x42),
                hash: Default::default(),
                ..head.clone()
            };
            checkpoint
                .add_block_header(head.hash(), corrupted)
                .await
                .unwrap();
            let checkpoint = h.reopen(checkpoint).await;
            assert_eq!(
                checkpoint.get_canonical_block_hash(3).await.unwrap(),
                Some(head.hash())
            );
            let mismatch = head_mismatch(&checkpoint, &head).await.unwrap();
            assert!(mismatch.unwrap().contains("the header stored"));
            let result = batch_head(&checkpoint, 1, 3, head.state_root);
            assert!(matches!(result, Err(CommitterError::RetrievalError(_))));
            close(checkpoint).await;

            h.ensure_checkpoint_for(&batch).await.unwrap();

            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
            assert_eq!(h.checkpoints().len(), 2);
        }

        /// All the batches can be reverted on L1 with the committer running. The first one is
        /// committed again, from the genesis state.
        #[tokio::test]
        async fn reverting_all_batches_goes_back_to_the_genesis_checkpoint() {
            let mut h = harness_with_checkpointed_first_batch().await;
            h.seal(h.batch(1, 1, 2)).await;
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            let parent = h
                .committer
                .ensure_checkpoint_for_committed_batch(&h.nothing_committed())
                .await
                .unwrap();

            assert_eq!(parent, Some(h.header(0)));
            verify_checkpoint_head(&h.committer.current_checkpoint_store, &h.header(0))
                .await
                .unwrap();

            let outcome = h.committer.commit_next_batch_to_l1().await.unwrap();

            assert_eq!(outcome, CommitStepOutcome::Committed(1));
            let l1 = l1.lock().unwrap();
            let [transaction] = l1.transactions.as_slice() else {
                unreachable!("one batch, one transaction");
            };
            assert_commits(transaction.data(), 1, &h.header(2));
        }

        #[tokio::test]
        async fn committed_batch_is_taken_note_of() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            h.committer.try_commit(1_000).await;

            assert_eq!(h.committer.last_committed_batch, 1);
            assert!(h.committer.last_committed_batch_timestamp > 1_000);
            let l1 = l1.lock().unwrap();
            let [transaction] = l1.transactions.as_slice() else {
                unreachable!("one batch, one transaction");
            };
            assert_commits(transaction.data(), 1, &h.header(3));
        }

        /// The main store's chain can change while the batch is being prepared. Once a batch
        /// is sealed it isn't produced again, so this one must not be.
        #[tokio::test]
        async fn batch_is_not_sealed_if_its_last_block_was_replaced() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let head = h.header(3);
            let prepared = h.committer.prepare_batch(1, &h.header(0)).await.unwrap();
            h.replace_block(3).await;

            let result = h.committer.seal_prepared_batch(prepared.unwrap()).await;

            assert_invalid_batch(result, "batch 1 ends at block 3");
            let rollup_store = &h.committer.rollup_store;
            assert!(!rollup_store.contains_batch(&1).await.unwrap());
            assert!(h.prover_input("").await.is_none());
            assert_eq!(h.checkpoints(), Vec::<String>::new());

            h.make_canonical(&head).await;
            let produced = h.committer.produce_batch(1, &h.header(0)).await.unwrap();
            assert_eq!(produced.unwrap().1, head);
        }

        /// From then on the batch is the one that was sealed, whatever happens to the main
        /// store's chain. It isn't submitted if it is no longer part of it.
        #[tokio::test]
        async fn commitment_has_the_blocks_the_batch_was_sealed_with() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let sealed_head = h.header(3);
            let sealed_block = h.block(3).await;
            let produced = h.committer.produce_batch(1, &h.header(0)).await.unwrap();
            let (batch, head) = produced.unwrap();
            assert_eq!(head, sealed_head);
            assert_eq!(batch.last_block_hash, Some(sealed_head.hash()));
            let new_head = h.replace_block(3).await;
            assert_eq!(new_head.state_root, head.state_root);

            let calldata = h
                .committer
                .commitment_calldata(&batch, &head)
                .await
                .unwrap();
            assert_commits(&calldata, 1, &sealed_head);

            // Here its blocks go in the calldata too.
            h.committer.based = true;
            let calldata = h
                .committer
                .commitment_calldata(&batch, &head)
                .await
                .unwrap();
            assert_commits(&calldata, 1, &sealed_head);
            let sealed_block = sealed_block.encode_to_vec();
            assert!(
                calldata
                    .windows(sealed_block.len())
                    .any(|part| part == sealed_block)
            );

            let l1 = h.start_l1(vec![h.nothing_committed()]).await;
            let result = h.committer.send_commitment(&batch, &head).await;
            assert_invalid_batch(result, "batch 1 ends at block 3");
            assert_eq!(l1.lock().unwrap().transactions, []);
        }

        /// If it couldn't be submitted, all that is left of the batch is in the rollup store,
        /// where it has the same numbers and state root with either block.
        #[tokio::test]
        async fn sealed_batch_is_not_submitted_if_its_last_block_was_replaced() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            h.committer.produce_batch(1, &h.header(0)).await.unwrap();
            h.replace_block(3).await;
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            let result = h.committer.commit_next_batch_to_l1().await;

            assert_invalid_batch(result, "batch 1 was sealed with block 3");
            assert_eq!(l1.lock().unwrap().transactions, []);
        }

        /// The new version doesn't have a prover input for the batch, and must not generate it from
        /// other blocks.
        #[tokio::test]
        async fn upgraded_node_does_not_submit_a_batch_whose_last_block_was_replaced() {
            // Batches sealed by a version that didn't store the hash of their last block too.
            for (has_last_block_hash, expected) in [
                (true, "batch 1 was sealed with block 3"),
                (false, "no record of the blocks batch 1 was sealed with"),
            ] {
                let how_to_go_on = "`ethrex l2 revert-batch --local-only 0`";
                let mut h = harness().await;
                h.build_blocks(3).await;
                h.committer.git_commit_hash = "old".to_owned();
                let sealed_head = h.header(3);
                let produced = h.committer.produce_batch(1, &h.header(0)).await.unwrap();
                if !has_last_block_hash {
                    let (batch, _) = produced.unwrap();
                    h.seal_without_last_block_hash(batch, "old").await;
                }
                h.committer.git_commit_hash = "new".to_owned();
                let new_head = h.replace_block(3).await;
                assert_eq!(new_head.state_root, sealed_head.state_root);
                let l1 = h.start_l1(vec![h.nothing_committed()]).await;

                for _ in 0..2 {
                    let result = h.committer.commit_next_batch_to_l1().await;

                    let Err(CommitterError::InvalidBatch(reason)) = result else {
                        unreachable!("it can't be submitted");
                    };
                    assert!(reason.contains(expected), "{reason}");
                    assert!(reason.contains(how_to_go_on), "{reason}");
                    assert_eq!(l1.lock().unwrap().transactions, []);
                    assert!(h.prover_input("new").await.is_none());
                }

                // As `ethrex l2 revert-batch --local-only` does.
                h.committer.rollup_store.revert_to_batch(0).await.unwrap();
                let outcome = h.committer.commit_next_batch_to_l1().await.unwrap();

                assert_eq!(outcome, CommitStepOutcome::Committed(1));
                let l1 = l1.lock().unwrap();
                let [transaction] = l1.transactions.as_slice() else {
                    unreachable!("one batch, one transaction");
                };
                assert_commits(transaction.data(), 1, &new_head);
            }
        }

        /// Leaves the rollup store at `path` as a version that didn't store the hash of the last
        /// block of a batch, and opens it again.
        async fn reopen_from_an_older_version(path: &Path) -> StoreRollup {
            let mut dropped = SQLStore::new(path)
                .unwrap()
                .query("DROP TABLE last_block_hashes", ())
                .await
                .unwrap();
            assert!(dropped.next().await.unwrap().is_none());
            drop(dropped);
            open_rollup_store(path).await
        }

        async fn open_rollup_store(path: &Path) -> StoreRollup {
            let rollup_store = StoreRollup::new(path, EngineTypeRollup::SQL).unwrap();
            rollup_store.init().await.unwrap();
            rollup_store
        }

        #[tokio::test]
        async fn upgraded_node_submits_a_batch_with_the_blocks_it_was_sealed_with() {
            let mut h = harness().await;
            let path = h._dir.path().join("sql");
            h.committer.rollup_store = open_rollup_store(&path).await;
            h.build_blocks(3).await;
            h.committer.git_commit_hash = "old".to_owned();
            h.committer.produce_batch(1, &h.header(0)).await.unwrap();
            h.committer.git_commit_hash = "new".to_owned();
            h.committer.rollup_store = open_rollup_store(&path).await;
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            let outcome = h.committer.commit_next_batch_to_l1().await.unwrap();

            assert_eq!(outcome, CommitStepOutcome::Committed(1));
            let prover_input = h.prover_input("new").await.unwrap();
            assert_eq!(prover_input.blocks.last(), Some(&h.block(3).await));
            let l1 = l1.lock().unwrap();
            let [transaction] = l1.transactions.as_slice() else {
                unreachable!("one batch, one transaction");
            };
            assert_commits(transaction.data(), 1, &h.header(3));
        }

        /// An older version could seal a batch from a peer in place of its own, and leave the prover
        /// input of its own there. Nothing in the database tells that from a batch of the node, even
        /// if the prover input has the canonical blocks, so only L1 can tell which one it is.
        #[tokio::test]
        async fn batch_sealed_by_an_older_version_is_only_followed_once_l1_has_it() {
            let mut h = harness().await;
            let path = h._dir.path().join("sql");
            h.committer.rollup_store = open_rollup_store(&path).await;
            h.build_blocks(3).await;
            h.committer.produce_batch(1, &h.header(0)).await.unwrap();
            let batch = h.batch(1, 1, 3);
            h.committer.rollup_store = reopen_from_an_older_version(&path).await;
            let left = h.prover_input("").await.unwrap();
            assert_eq!(left.blocks.last(), Some(&h.block(3).await));
            let sealed = h.committer.rollup_store.get_batch(1, Fork::Osaka).await;
            assert_eq!(sealed.unwrap().unwrap().last_block_hash, None);
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            for _ in 0..2 {
                let result = h.committer.commit_next_batch_to_l1().await;

                assert_invalid_batch(result, "no record of the blocks batch 1 was sealed with");
                assert_eq!(l1.lock().unwrap().transactions, []);
            }

            h.build_blocks(1).await;
            let l1 = h.start_l1(vec![h.committed(&batch)]).await;
            let outcome = h.committer.commit_next_batch_to_l1().await.unwrap();
            assert_eq!(outcome, CommitStepOutcome::Committed(2));
            let l1 = l1.lock().unwrap();
            let [transaction] = l1.transactions.as_slice() else {
                unreachable!("one batch, one transaction");
            };
            assert_commits(transaction.data(), 2, &h.header(4));
        }

        #[tokio::test]
        async fn batch_without_a_record_of_its_blocks_is_not_submitted() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            h.seal(Batch {
                last_block_hash: None,
                ..h.batch(1, 1, 3)
            })
            .await;
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            let result = h.committer.commit_next_batch_to_l1().await;

            assert_invalid_batch(result, "no record of the blocks batch 1 was sealed with");
            assert_eq!(l1.lock().unwrap().transactions, []);
            assert!(h.prover_input("").await.is_none());
        }

        /// A peer doesn't say which block the last one of its batch is. This node's own one, with
        /// the same state root, can be another, so only L1 can tell if it is the batch's.
        #[tokio::test]
        async fn batch_from_a_peer_is_not_submitted_but_can_be_followed_once_l1_has_it() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let peers_head = h.header(3);
            let from_peer = Batch {
                last_block_hash: None,
                ..h.batch(1, 1, 3)
            };
            let own_head = h.replace_block(3).await;
            assert_eq!(own_head.state_root, peers_head.state_root);
            assert_ne!(own_head.hash(), peers_head.hash());
            assert!(h.seal_from_peer(from_peer.clone()).await);
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            for _ in 0..2 {
                let result = h.committer.commit_next_batch_to_l1().await;

                assert_invalid_batch(result, "no record of the blocks batch 1 was sealed with");
                assert_eq!(l1.lock().unwrap().transactions, []);
                assert!(h.prover_input("").await.is_none());
                assert_eq!(h.checkpoints(), Vec::<String>::new());
            }

            // The sender commits it with its own block, which isn't the one here.
            let committed = LastCommittedBatch {
                last_block_hash: peers_head.hash(),
                ..h.committed(&from_peer)
            };
            let l1 = h.start_l1(vec![committed]).await;
            let result = h.committer.commit_next_batch_to_l1().await;
            assert_invalid_batch(result, "batch 1 on L1 has state root");
            assert_eq!(l1.lock().unwrap().transactions, []);

            // Both have the same block after all, so the next batch can go after it.
            h.make_canonical(&peers_head).await;
            h.build_blocks(1).await;
            let l1 = h.start_l1(vec![committed]).await;
            let outcome = h.committer.commit_next_batch_to_l1().await.unwrap();
            assert_eq!(outcome, CommitStepOutcome::Committed(2));
            let l1 = l1.lock().unwrap();
            let [transaction] = l1.transactions.as_slice() else {
                unreachable!("one batch, one transaction");
            };
            assert_commits(transaction.data(), 2, &h.header(4));
        }

        /// This node's own batch had the same blocks and state root as the peer's, except for its
        /// last block, which can be another one. Provers must not get the input of the other batch.
        #[tokio::test]
        async fn batch_from_a_peer_is_not_submitted_with_the_prover_input_of_our_own_batch() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let produced = h.committer.produce_batch(1, &h.header(0)).await.unwrap();
            let (own_batch, _) = produced.unwrap();
            let prover_input = h.prover_input("").await.unwrap();
            let rollup_store = h.committer.rollup_store.clone();
            rollup_store.revert_to_batch(0).await.unwrap();
            rollup_store
                .store_prover_input_by_batch_and_version(1, "", prover_input)
                .await
                .unwrap();
            let from_peer = Batch {
                last_block_hash: None,
                ..own_batch
            };

            assert!(h.seal_from_peer(from_peer).await);

            let l1 = h.start_l1(vec![h.nothing_committed()]).await;
            for _ in 0..2 {
                let result = h.committer.commit_next_batch_to_l1().await;

                assert_invalid_batch(result, "no record of the blocks batch 1 was sealed with");
                assert_eq!(l1.lock().unwrap().transactions, []);
                assert!(h.prover_input("").await.is_none());
            }
        }

        /// The peer's batch can come right after the committer seals its own.
        #[tokio::test]
        async fn own_batch_is_submitted_even_if_a_peer_sends_another_one() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            h.committer.produce_batch(1, &h.header(0)).await.unwrap();
            let sealed_input = h.prover_input("").await.unwrap();
            for last_block in [2, 3] {
                let from_peer = Batch {
                    last_block_hash: None,
                    ..h.batch(1, 1, last_block)
                };
                assert!(!h.seal_from_peer(from_peer).await);
            }
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;

            let outcome = h.committer.commit_next_batch_to_l1().await.unwrap();

            assert_eq!(outcome, CommitStepOutcome::Committed(1));
            assert_eq!(
                h.prover_input("").await.unwrap().blocks,
                sealed_input.blocks
            );
            let l1 = l1.lock().unwrap();
            let [transaction] = l1.transactions.as_slice() else {
                unreachable!("one batch, one transaction");
            };
            assert_commits(transaction.data(), 1, &h.header(3));
        }

        /// Its fee configs are the ones of the canonical blocks, and it is not generated again.
        #[tokio::test]
        async fn prover_input_is_not_stored_if_the_last_block_was_replaced_meanwhile() {
            let mut h = harness_with_store(EngineType::InMemory).await;
            h.build_blocks(3).await;
            let (batch, head) = (h.batch(1, 1, 3), h.header(3));
            h.seal(batch.clone()).await;
            h.replace_block(3).await;

            let result = h.committer.ensure_prover_input(&batch, &head).await;

            assert_invalid_batch(result, "batch 1 ends at block 3");
            assert!(h.prover_input("").await.is_none());
        }

        #[tokio::test]
        async fn reverted_commitment_is_not_taken_note_of() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let l1 = h.start_l1(vec![h.nothing_committed()]).await;
            l1.lock().unwrap().reverts = true;

            h.committer.try_commit(1_000).await;
            let result = h.committer.commit_next_batch_to_l1().await;

            assert_eq!(l1.lock().unwrap().transactions.len(), 2);
            let Err(CommitterError::FailedToSendCommitment(message)) = result else {
                unreachable!("the transaction reverted");
            };
            assert!(message.contains("reverted"), "{message}");
            assert_eq!(h.committer.last_committed_batch, 0);
            assert_eq!(h.committer.last_committed_batch_timestamp, 0);
            let commit_tx = h.committer.rollup_store.get_commit_tx_by_batch(1).await;
            assert_eq!(commit_tx.unwrap(), None);
        }

        /// Whatever block is at the height of another one, what is read by its hash is all of it.
        #[tokio::test]
        async fn blocks_and_receipts_are_the_ones_of_their_hash() {
            let mut h = harness_with_store(EngineType::InMemory).await;
            h.build_blocks(3).await;
            let (batch, head) = (h.batch(1, 1, 3), h.header(3));
            let blocks = [h.block(1).await, h.block(2).await, h.block(3).await];
            let receipts = h.committer.block_receipts(&blocks[2]).await.unwrap();
            assert_eq!(receipts.len(), 1);

            let new_head = h.empty_block(3).await;

            let store = h.store();
            let block = read_trusted_block_by_hash(store, head.hash()).await;
            assert_eq!(block.unwrap().as_ref(), Some(&blocks[2]));
            let canonical = read_trusted_block(store, 3).await.unwrap().unwrap();
            assert_eq!(canonical.hash(), new_head.hash());
            assert_eq!(canonical.body.transactions, []);
            let (batch_blocks, _) = h.committer.fetch_batch_blocks(&batch, &head).await.unwrap();
            assert_eq!(batch_blocks, blocks);
            let receipts_after = h.committer.block_receipts(&blocks[2]).await.unwrap();
            assert_eq!(receipts_after, receipts);
            assert_eq!(h.committer.block_receipts(&canonical).await.unwrap(), []);

            let checkpoint = h
                .committer
                .generate_checkpoint_for_batch(&batch, &head)
                .await
                .unwrap();
            verify_checkpoint_head(&checkpoint, &head).await.unwrap();
        }

        /// The chain can change at any point of a read.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_block_read_during_a_reorg_has_its_own_body() {
            let mut h = harness_with_store(EngineType::InMemory).await;
            h.build_blocks(3).await;
            let head = h.header(3);
            let new_head = h.empty_block(3).await;
            let done = Arc::new(AtomicBool::new(false));
            let reorgs = tokio::spawn({
                let (store, done) = (h.store().clone(), done.clone());
                async move {
                    while !done.load(Ordering::Relaxed) {
                        for head in [&head, &new_head] {
                            store
                                .forkchoice_update(
                                    vec![(3, head.hash())],
                                    3,
                                    head.hash(),
                                    None,
                                    None,
                                )
                                .await
                                .unwrap();
                        }
                    }
                }
            });

            let start = Instant::now();
            let mut blocks_seen = std::collections::HashSet::new();
            while start.elapsed() < Duration::from_secs(2) {
                let block = read_trusted_block(h.store(), 3).await.unwrap().unwrap();
                validate_block_body(&block.header, &block.body, &NativeCrypto).unwrap();
                blocks_seen.insert(block.hash());
            }
            done.store(true, Ordering::Relaxed);
            reorgs.await.unwrap();
            assert_eq!(blocks_seen.len(), 2);
        }

        /// They are stored by the number of the block, and another one can have been at its height.
        #[tokio::test]
        async fn account_updates_of_another_block_are_not_used() {
            let mut h = harness_with_store(EngineType::InMemory).await;
            h.build_blocks(3).await;
            let updates_of_another = AccountUpdate {
                address: RECIPIENT,
                info: Some(AccountInfo {
                    balance: 100.into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            for number in [2, 3] {
                h.rollup_store()
                    .store_account_updates_by_block_number(number, vec![updates_of_another.clone()])
                    .await
                    .unwrap();
            }
            let updates = async |h: &Harness, number| {
                let updates = h.rollup_store().get_account_updates_by_block_number(number);
                updates.await.unwrap()
            };

            // Nothing leads to this state root.
            let head = h.header(3);
            let mut block = h.block(3).await;
            let receipts = h.committer.block_receipts(&block).await.unwrap();
            block.header.state_root = H256::repeat_byte(1);
            h.replace_block_with(block, receipts).await;
            let result = h.committer.produce_batch(1, &h.header(0)).await;
            assert!(matches!(
                result,
                Err(CommitterError::ChainError(ChainError::InvalidBlock(
                    InvalidBlockError::StateRootMismatch
                )))
            ));
            assert!(!h.rollup_store().contains_batch(&1).await.unwrap());
            assert!(updates(&h, 3).await.is_some());

            h.make_canonical(&head).await;
            let produced = h.committer.produce_batch(1, &h.header(0)).await.unwrap();

            let (batch, batch_head) = produced.unwrap();
            assert_eq!(batch_head, head);
            for number in [2, 3] {
                assert_eq!(updates(&h, number).await, None);
            }
            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
        }

        /// Its parent can have been replaced after it was added to the batch.
        #[tokio::test]
        async fn block_that_does_not_follow_the_one_before_is_not_added_to_a_batch() {
            let mut h = harness_with_store(EngineType::InMemory).await;
            h.build_blocks(3).await;
            let head = h.header(3);
            h.replace_block(2).await;
            h.make_canonical(&head).await;

            let result = h.committer.prepare_batch(1, &h.header(0)).await.map(drop);

            assert_invalid_batch(result, "does not follow the last one added to batch 1");
        }

        /// At startup too, where the node goes on from the genesis checkpoint instead.
        #[tokio::test]
        async fn startup_opens_the_committed_batch_checkpoint_only_if_its_head_matches() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            h.seal(h.batch(1, 1, 3)).await;
            h.seal(h.batch(2, 2, 2)).await;
            for batch_number in [1, 2] {
                h.store().wait_for_persistence_idle().await.unwrap();
                h.store()
                    .create_checkpoint(h.batch_dir(batch_number))
                    .unwrap();
            }
            close(h.reopen_current_checkpoint().await).await;

            // Both directories are copies of a store whose head is block 3.
            for (last_committed_batch, opened, head) in [(1, 1, 3), (2, 0, 0), (3, 0, 0)] {
                let checkpoint = L1Committer::open_startup_checkpoint(
                    &h.committer.genesis,
                    &h.committer.blockchain.options,
                    &h.committer.checkpoints_dir,
                    h.store(),
                    &h.committer.rollup_store,
                    last_committed_batch,
                )
                .await
                .unwrap();

                assert_eq!(
                    checkpoint.get_store_directory().unwrap(),
                    h.batch_dir(opened)
                );
                verify_checkpoint_head(&checkpoint, &h.header(head))
                    .await
                    .unwrap();
                close(checkpoint).await;
            }
        }

        /// Same for the checkpoint of a sealed batch, here with the state of the batch before.
        #[tokio::test]
        async fn existing_checkpoint_of_a_sealed_batch_with_another_head_is_replaced() {
            let mut h = harness_with_checkpointed_first_batch().await;
            h.store().wait_for_persistence_idle().await.unwrap();
            h.store().create_checkpoint(h.batch_dir(2)).unwrap();
            h.build_blocks(3).await;
            let batch = h.batch(2, 3, 5);
            let head = h.header(5);

            h.committer
                .check_current_checkpoint(&batch, &head)
                .await
                .unwrap();

            let reopened = h.reopen_current_checkpoint().await;
            h.assert_holds_batch(&reopened, &batch).await;
        }

        #[tokio::test]
        async fn checkpoint_head_must_match_number_hash_and_state() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let head = h.header(3);
            verify_checkpoint_head(h.store(), &head).await.unwrap();

            let error = |result: Result<(), CommitterError>| result.unwrap_err().to_string();
            let other_number = verify_checkpoint_head(h.store(), &h.header(2)).await;
            assert!(error(other_number).contains("expected block 2"));

            let other_block = BlockHeader {
                extra_data: Bytes::from_static(b"other"),
                hash: Default::default(),
                ..head.clone()
            };
            let other_hash = verify_checkpoint_head(h.store(), &other_block).await;
            assert!(error(other_hash).contains("expected hash"));

            // The copy must seal the exact block and its state.
            let path = h.batch_dir(1);
            h.store().wait_for_persistence_idle().await.unwrap();
            h.store().create_checkpoint(&path).unwrap();
            let copy = h.open(&path).await;
            verify_checkpoint_head(&copy, &head).await.unwrap();
            assert_eq!(
                copy.inline_merkle_v2_durable_head_block(),
                Some((head.number, head.hash(), head.state_root))
            );
        }

        async fn harness_with_checkpointed_first_batch() -> Harness {
            let mut h = harness().await;
            h.build_blocks(2).await;
            h.committer.current_checkpoint_store = h
                .committer
                .publish_batch_checkpoint(1, h.store(), &h.header(2))
                .await
                .unwrap();
            h
        }

        /// A checkpoint that can't be completed is removed, and what was there before is left
        /// alone.
        #[tokio::test]
        async fn failed_checkpoint_leaves_the_batch_directory_untouched() {
            let mut h = harness().await;
            h.build_blocks(3).await;
            let head = h.header(2);
            // Without fee configs the state of the copy can't be regenerated.
            h.committer.rollup_store =
                StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap();

            for existing in [false, true] {
                let batch_dir = h.batch_dir(1);
                if existing {
                    std::fs::write(batch_dir.join("marker"), "").unwrap();
                }

                let result = h
                    .committer
                    .publish_batch_checkpoint(1, h.store(), &head)
                    .await;

                assert!(matches!(result, Err(CommitterError::RollupStoreError(_))));
                assert_eq!(batch_dir.join("marker").exists(), existing);
                assert_eq!(h.checkpoints(), Vec::<String>::new());
                assert_eq!(current_checkpoint(&batch_dir).unwrap(), None);
            }
        }

        /// What is in the batch's directory was not written by this call, so it must survive.
        #[tokio::test]
        async fn files_found_in_the_batch_directory_are_kept() {
            let mut h = harness_with_checkpointed_first_batch().await;
            h.build_blocks(3).await;
            let batch = h.batch(2, 3, 5);
            let marker = h.batch_dir(2).join("marker");
            std::fs::create_dir(h.batch_dir(2)).unwrap();
            std::fs::write(&marker, "kept").unwrap();

            let checkpoint = h
                .committer
                .generate_checkpoint_for_batch(&batch, &h.header(5))
                .await
                .unwrap();

            let reopened = h.reopen(checkpoint).await;
            h.assert_holds_batch(&reopened, &batch).await;
            assert_eq!(std::fs::read_to_string(marker).unwrap(), "kept");
        }

        #[tokio::test]
        async fn checkpoint_for_small_batch_holds_batch_post_state() {
            let mut h = harness_with_checkpointed_first_batch().await;
            h.build_blocks(3).await;
            let batch = h.batch(2, 3, 5);

            let checkpoint = h
                .committer
                .generate_checkpoint_for_batch(&batch, &h.header(5))
                .await
                .unwrap();

            let reopened = h.reopen(checkpoint).await;
            h.assert_holds_batch(&reopened, &batch).await;
            assert_eq!(
                h.checkpoints(),
                [
                    "checkpoint_batch_1/generation_1",
                    "checkpoint_batch_2/generation_1"
                ]
            );
        }

        #[tokio::test]
        async fn checkpoint_for_batch_beyond_commit_threshold_holds_batch_post_state() {
            let mut h = harness_with_checkpointed_first_batch().await;
            let batch_len = u64::try_from(ethrex_storage::DB_COMMIT_THRESHOLD).unwrap() + 2;
            h.build_blocks(batch_len).await;
            let batch = h.batch(2, 3, 2 + batch_len);

            let checkpoint = h
                .committer
                .generate_checkpoint_for_batch(&batch, &h.header(batch.last_block))
                .await
                .unwrap();

            let reopened = h.reopen(checkpoint).await;
            h.assert_holds_batch(&reopened, &batch).await;
        }

        /// Produces two batches in a row, closing the first one's checkpoint in between as a
        /// restart does, with the leftover of a reverted batch where the first one goes.
        #[tokio::test]
        async fn produced_batches_chain_through_checkpoints_read_from_disk() {
            let mut h = harness().await;
            std::fs::create_dir(h.batch_dir(1)).unwrap();
            std::fs::write(h.batch_dir(1).join("marker"), "").unwrap();

            for (number, last_block) in [(1, 3), (2, 5)] {
                let parent = h.head.clone();
                h.build_blocks(last_block - parent.number).await;

                let produced = h.committer.produce_batch(number, &parent).await.unwrap();
                let (batch, head) = produced.unwrap();
                assert_eq!(head, h.header(last_block));

                assert_eq!(batch.last_block, last_block);
                let reopened = h.reopen_current_checkpoint().await;
                h.assert_holds_batch(&reopened, &batch).await;
                close(reopened).await;
                h.ensure_checkpoint_for(&batch).await.unwrap();
            }
        }
    }

    /// The blob base fee fits in 256 bits up to an excess blob gas of 592_398_315, but with a
    /// headroom of 20% only up to 576_415_384.
    #[test]
    fn blob_gas_price_past_256_bits_with_headroom_is_an_overflow_error() {
        assert!(blob_gas_price_with_headroom(576_415_384, 0, 0, 20).is_ok());
        for excess_blob_gas in [580_000_000, 576_415_385, 592_398_315] {
            assert!(matches!(
                blob_gas_price_with_headroom(excess_blob_gas, 0, 0, 20),
                Err(BlobEstimationError::OverflowError)
            ));
        }
    }

    #[test]
    fn blob_gas_headroom_past_64_bits_is_an_overflow_error() {
        assert!(matches!(
            blob_gas_price_with_headroom(0, 0, 0, u64::MAX),
            Err(BlobEstimationError::OverflowError)
        ));
    }
}
