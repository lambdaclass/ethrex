use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use ethrex_blockchain::Blockchain;
use ethrex_common::{Address, U256};
use ethrex_l2_sdk::{calldata::encode_calldata, get_last_committed_batch_commitment};
use ethrex_rpc::{EthClient, clients::Overrides};
use ethrex_storage::Store;
use ethrex_storage_rollup::{RollupStoreError, StoreRollup};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{ActorRef, ActorStart as _, Context, Init, Response, send_after},
};
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::{SequencerConfig, sequencer::utils::node_is_up_to_date, utils::parse::hash_to_address};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus, TrustedSequencer};

const PEER_WORK_CHECK_INTERVAL: Duration = Duration::from_millis(10);

/// The least time the leader sequencer stays trusted after a check on L1, so that a short outage
/// of the L1 RPC doesn't make the node drop its blocks.
const MIN_LEADER_TTL: Duration = Duration::from_secs(30);

/// The least number of check intervals the leader sequencer stays trusted for.
const MIN_LEADER_TTL_CHECKS: u32 = 4;

#[derive(Debug, thiserror::Error)]
pub enum StateUpdaterError {
    #[error("State Updater failed due to an EthClient error: {0}")]
    EthClientError(#[from] ethrex_rpc::clients::EthClientError),
    #[error("State Updater failed when trying to encode the calldata: {0}")]
    CalldataEncodeError(#[from] ethrex_rpc::clients::eth::errors::CalldataEncodeError),
    #[error("State Updater failed when trying to parse the calldata: {0}")]
    CalldataParsingError(String),
    #[error("State Updater failed due to a Store error: {0}")]
    StoreError(#[from] ethrex_storage::error::StoreError),
    #[error("State Updater failed due to a RollupStore error: {0}")]
    RollupStoreError(#[from] RollupStoreError),
    #[error("Failed to apply fork choice for fetched block: {0}")]
    InvalidForkChoice(#[from] ethrex_blockchain::error::InvalidForkChoice),
    #[error("Internal Error: {0}")]
    InternalError(#[from] ActorError),
    #[error("Missing data: {0}")]
    MissingData(String),
    #[error("The local batch isn't the one committed on L1: {0}")]
    NotTheCommittedBatch(String),
    #[error("Failed to start the actor: {0}")]
    Start(#[from] spawned_concurrency::StartError),
}

#[protocol]
pub trait StateUpdaterProtocol: Send + Sync {
    fn update_state(&self) -> Result<(), ActorError>;
    fn stop_at(&self, block_number: u64) -> Response<()>;
}

pub struct StateUpdater {
    on_chain_proposer_address: Address,
    sequencer_registry_address: Address,
    sequencer_address: Address,
    eth_client: Arc<EthClient>,
    l2_client: Option<Arc<EthClient>>,
    store: Store,
    rollup_store: StoreRollup,
    check_interval_ms: u64,
    /// How long the leader sequencer is trusted after a check on L1.
    leader_ttl: Duration,
    sequencer_state: SequencerState,
    trusted_sequencer: TrustedSequencer,
    blockchain: Arc<Blockchain>,
    stop_at: Option<u64>,
    start_at: u64,
    based: bool,
}

#[actor(protocol = StateUpdaterProtocol)]
impl StateUpdater {
    pub fn new(
        sequencer_cfg: SequencerConfig,
        sequencer_state: SequencerState,
        trusted_sequencer: TrustedSequencer,
        blockchain: Arc<Blockchain>,
        store: Store,
        rollup_store: StoreRollup,
    ) -> Result<Self, StateUpdaterError> {
        Ok(Self {
            on_chain_proposer_address: sequencer_cfg.l1_committer.on_chain_proposer_address,
            sequencer_registry_address: sequencer_cfg.state_updater.sequencer_registry,
            sequencer_address: sequencer_cfg.l1_committer.signer.address(),
            eth_client: Arc::new(EthClient::new_with_multiple_urls(
                sequencer_cfg.eth.rpc_url.clone(),
            )?),
            store,
            rollup_store,
            check_interval_ms: sequencer_cfg.state_updater.check_interval_ms,
            leader_ttl: leader_ttl(sequencer_cfg.state_updater.check_interval_ms),
            sequencer_state,
            trusted_sequencer,
            blockchain,
            stop_at: None,
            start_at: sequencer_cfg.state_updater.start_at,
            based: sequencer_cfg.based.enabled,
            l2_client: if let Some(l2_head_check_rpc_url) =
                sequencer_cfg.state_updater.l2_head_check_rpc_url
            {
                Some(Arc::new(EthClient::new(l2_head_check_rpc_url)?))
            } else {
                None
            },
        })
    }

    pub async fn spawn(
        sequencer_cfg: SequencerConfig,
        sequencer_state: SequencerState,
        trusted_sequencer: TrustedSequencer,
        blockchain: Arc<Blockchain>,
        store: Store,
        rollup_store: StoreRollup,
    ) -> Result<ActorRef<StateUpdater>, StateUpdaterError> {
        let state_updater = Self::new(
            sequencer_cfg,
            sequencer_state,
            trusted_sequencer,
            blockchain,
            store,
            rollup_store,
        )?;
        Ok(state_updater.start().await?)
    }

    #[started]
    async fn started(&mut self, _ctx: &Context<Self>) -> Init<Self> {
        // The first round runs before any other message.
        Init::continue_with(state_updater_protocol::UpdateState)
    }

    #[send_handler]
    async fn handle_update_state(
        &mut self,
        _msg: state_updater_protocol::UpdateState,
        ctx: &Context<Self>,
    ) {
        let _ = self
            .update_state()
            .await
            .inspect_err(|err| error!("State Updater Error: {err}"));
        // Wait for concurrent follower reconciliation to finish. The recovery
        // latch is deliberately set during a successful rewind as well.
        if self.store.l2_publication_stopped().await {
            error!("L2 publication stopped. Recover the datadir before restarting the sequencer");
            ctx.stop();
            return;
        }
        send_after(
            Duration::from_millis(self.check_interval_ms),
            ctx.clone(),
            state_updater_protocol::UpdateState,
        );
    }

    #[request_handler]
    async fn handle_stop_at(&mut self, msg: state_updater_protocol::StopAt, _ctx: &Context<Self>) {
        self.stop_at = Some(msg.block_number);
    }

    pub async fn update_state(&mut self) -> Result<(), StateUpdaterError> {
        let current_state = self.sequencer_state.status();
        if !self.based {
            let current_block: U256 = self.store.get_latest_block_number()?.into();
            let mut new_state = current_state;

            // The node if set to stop sequencing at a specific block we will set it to Following once we reach it.
            // With this we can keep sharing or broadcasting blocks and batches but not produce new ones.
            // We check that only if the current state is Sequencing.
            // If it is not Sequencing we check if we can move to Sequencing or need to stay in Following/Syncing.
            // To move to Sequencing we need to be at or past the start_at block and be up to date
            // with the chain (i.e. be at the latest block of the chain).
            // We use the l2_client as the trust source for the latest block number.
            if matches!(current_state, SequencerStatus::Sequencing) {
                if let Some(stop_at) = self.stop_at
                    && current_block >= stop_at.into()
                {
                    new_state = SequencerStatus::Following;
                }
            } else {
                let Some(l2_client) = &self.l2_client else {
                    return Ok(());
                };
                let latest_block = U256::from(l2_client.get_block_number().await?);
                let can_sequence = current_block >= latest_block;

                if latest_block < self.start_at.into() {
                    new_state = SequencerStatus::Following;
                } else if can_sequence {
                    new_state = SequencerStatus::Sequencing;
                }
            }

            if current_state != new_state {
                if new_state == SequencerStatus::Sequencing {
                    // First, so that no peer seals another batch while they are unsealed.
                    finish_peer_work(&self.sequencer_state).await;
                    if let Err(err) = self.unseal_batches_without_last_block_hash().await {
                        // The status doesn't change, so nothing else lets peer work begin again.
                        self.sequencer_state.new_status(current_state);
                        return Err(err);
                    }
                }
                let _publication = self.store.lock_l2_publication().await?;
                self.sequencer_state.new_status(new_state);
                info!("The sequencer is now {new_state}");
            }

            return Ok(());
        }

        let lead_sequencer = self.update_trusted_sequencer().await?;

        let node_is_up_to_date =
            if self.store.is_inline_merkle_v2() && current_state != SequencerStatus::Sequencing {
                let commitment = get_last_committed_batch_commitment(
                    &self.eth_client,
                    self.on_chain_proposer_address,
                )
                .await?;
                let _publication = self.store.lock_l2_publication().await?;
                super::utils::matches_commitment::<StateUpdaterError>(
                    &self.store,
                    &self.rollup_store,
                    commitment,
                )
                .await?
            } else {
                node_is_up_to_date::<StateUpdaterError>(
                    &self.eth_client,
                    self.on_chain_proposer_address,
                    &self.rollup_store,
                )
                .await?
            };

        let new_status = determine_new_status(
            current_state,
            node_is_up_to_date,
            lead_sequencer == self.sequencer_address,
        );

        let mut result = Ok(());
        if current_state != new_status {
            info!("State transition: {:?} -> {:?}", current_state, new_status);

            if new_status == SequencerStatus::Sequencing {
                finish_peer_work(&self.sequencer_state).await;
            }
            let _publication = self.store.lock_l2_publication().await?;
            if current_state == SequencerStatus::Sequencing {
                self.sequencer_state.pause_production();
                info!("Stopping sequencing.");
                match self.revert_uncommitted_state().await {
                    // These don't go away by trying again, and the node must not go on producing
                    // blocks until somebody fixes it. With any other error it tries again.
                    Err(
                        err @ (StateUpdaterError::NotTheCommittedBatch(_)
                        | StateUpdaterError::MissingData(_)),
                    ) => result = Err(err),
                    Err(err) => return Err(err),
                    // Without the committed batch there is nothing of it to go back to.
                    Ok(_) => {}
                }
            }

            if new_status == SequencerStatus::Sequencing {
                info!("Starting sequencing as lead sequencer.");
                match self.revert_uncommitted_state().await {
                    Ok(true) => {}
                    Ok(false) => {
                        // A batch was committed after the check above. Blocks built without it
                        // would not be in the chain of L1, so it has to be fetched first.
                        info!("Not sequencing yet: L1 has a batch that this node doesn't have.");
                        self.blockchain.set_not_synced();
                        self.sequencer_state.new_status(SequencerStatus::Syncing);
                        return Ok(());
                    }
                    Err(err) => {
                        // The status doesn't change, so nothing else lets peer work begin again.
                        self.sequencer_state.new_status(current_state);
                        return Err(err);
                    }
                }
            }

            match new_status {
                // This case is handled above, it is redundant here.
                SequencerStatus::Sequencing => {
                    info!("Node is now the lead sequencer.");
                }
                SequencerStatus::Following => {
                    self.blockchain.set_synced();
                    info!("Node is up to date and following the lead sequencer.");
                }
                SequencerStatus::Syncing => {
                    self.blockchain.set_not_synced();
                    info!("Node is synchronizing to catch up with the latest state.");
                }
            }
            self.sequencer_state.new_status(new_status);
        } else if new_status == SequencerStatus::Sequencing {
            self.sequencer_state.new_status(new_status);
        }

        result
    }

    /// Trusts the leader sequencer L1 returns, for [`Self::leader_ttl`]. If it can't be read, the
    /// last one is only trusted for what is left of that time: it may not be the leader any more.
    async fn update_trusted_sequencer(&self) -> Result<Address, StateUpdaterError> {
        let checked_at = Instant::now();
        let lead_sequencer = hash_to_address(
            self.eth_client
                .call(
                    self.sequencer_registry_address,
                    encode_calldata("leaderSequencer()", &[])?.into(),
                    Overrides::default(),
                )
                .await?
                .parse()
                .map_err(|err| {
                    StateUpdaterError::CalldataParsingError(format!(
                        "Failed to parse leaderSequencer() return data: {err}"
                    ))
                })?,
        );
        // If the deadline can't be represented, the leader isn't trusted.
        let valid_until = checked_at
            .checked_add(self.leader_ttl)
            .unwrap_or(checked_at);
        change_trusted_sequencer(&self.trusted_sequencer, lead_sequencer, valid_until).await;
        Ok(lead_sequencer)
    }

    /// Removes the first uncommitted batch that was sealed without the hash of its last block, as
    /// the ones from peers are, and the batches after it. The L2 blocks stay.
    ///
    /// The committer never submits a batch without that hash. Once it is removed, it seals the same
    /// blocks again.
    async fn unseal_batches_without_last_block_hash(&self) -> Result<(), StateUpdaterError> {
        // `get_last_committed_batch` returns 0 if L1 has no contract at the address, which would
        // remove batches that are committed. This one fails.
        let last_committed_batch =
            get_last_committed_batch_commitment(&self.eth_client, self.on_chain_proposer_address)
                .await?
                .number;
        let last_sealed_batch = self
            .rollup_store
            .get_batch_number()
            .await?
            .unwrap_or_default();

        for last_kept_batch in last_committed_batch..last_sealed_batch {
            let batch = last_kept_batch + 1;
            let last_block_hash = self.rollup_store.get_last_block_hash_by_batch(batch);
            if last_block_hash.await?.is_none() {
                self.rollup_store.revert_to_batch(last_kept_batch).await?;
                info!(
                    first_unsealed_batch = batch,
                    last_unsealed_batch = last_sealed_batch,
                    last_committed_batch,
                    "Unsealed the uncommitted batches from the first one with no record of its last block hash, as the ones from peers. The L2 blocks are kept, and the committer will seal them again"
                );
                break;
            }
        }
        Ok(())
    }

    /// Goes back to the last batch committed on L1, if the node has it: removes the batches after it
    /// from the rollup store, and makes its last block the head of the chain. Returns whether the
    /// node has it.
    ///
    /// Fails without changing anything if L1 doesn't say which one it is, or if the local batch with
    /// its number isn't that one.
    async fn revert_uncommitted_state(&self) -> Result<bool, StateUpdaterError> {
        // As above, `get_last_committed_batch` could return 0 for a contract that isn't there.
        let committed =
            get_last_committed_batch_commitment(&self.eth_client, self.on_chain_proposer_address)
                .await?;

        debug!("Last committed batch: {committed:?}");

        let Some(committed_blocks) = self
            .rollup_store
            .get_block_numbers_by_batch(committed.number)
            .await?
        else {
            // Node is not up to date. There is no uncommitted state to revert.
            info!("No uncommitted state to revert. Node is not up to date.");
            return Ok(false);
        };

        let Some(last_block) = committed_blocks.last() else {
            return Err(StateUpdaterError::MissingData(format!(
                "No blocks found for the last committed batch {}",
                committed.number
            )));
        };
        let header =
            self.store
                .get_block_header(*last_block)?
                .ok_or(StateUpdaterError::MissingData(
                    "No block header found for the last committed batch block number".to_string(),
                ))?;
        let hash = header.hash();
        // For batch 0 the contract only has the state root.
        let is_same_block = committed.number == 0 || hash == committed.last_block_hash;
        if !is_same_block || header.state_root != committed.state_root {
            // The command keeps the batch that it is given.
            let how_to_go_on = match committed.number.checked_sub(1) {
                Some(batch_before) => format!(
                    "Stop the node and run `ethrex l2 revert-batch --local-only {batch_before}`, or with an earlier batch if that one isn't the committed one either. It gets the committed ones from L1 when it starts again"
                ),
                None => "The genesis of the node isn't the one of the contract".to_owned(),
            };
            return Err(StateUpdaterError::NotTheCommittedBatch(format!(
                "batch {} on L1 has state root {:#x} and last block {:#x}, the local one has {:#x} and {hash:#x}. {how_to_go_on}",
                committed.number,
                committed.state_root,
                committed.last_block_hash,
                header.state_root
            )));
        }

        info!(
            "Reverting uncommitted state to the last committed batch block {last_block} with hash {hash:#x}"
        );
        let _pause = self.store.pause_inline_merkle_v2_checkpoints().await?;
        if self.store.is_inline_merkle_v2() {
            self.store.begin_l2_rewind(committed.number, &header)?;
        }
        self.store
            .forkchoice_update(
                vec![],
                *last_block,
                hash,
                Some(*last_block),
                Some(*last_block),
            )
            .await?;
        self.rollup_store.revert_to_batch(committed.number).await?;
        if self.store.is_inline_merkle_v2() {
            self.store.complete_l2_rewind()?;
        }

        Ok(true)
    }
}

/// Waits for the blocks and batches from peers being applied, so none of them changes the chain
/// once the node is sequencing.
async fn finish_peer_work(sequencer_state: &SequencerState) {
    while !sequencer_state.stop_peer_work() {
        sleep(PEER_WORK_CHECK_INTERVAL).await;
    }
}

/// Waits for the block and batch of the former leader being published, so none of them becomes
/// part of the chain once the new one is known.
async fn change_trusted_sequencer(
    trusted_sequencer: &TrustedSequencer,
    leader: Address,
    valid_until: Instant,
) {
    while !trusted_sequencer.try_set(leader, Some(valid_until)) {
        sleep(PEER_WORK_CHECK_INTERVAL).await;
    }
}

fn leader_ttl(check_interval_ms: u64) -> Duration {
    Duration::from_millis(check_interval_ms)
        .saturating_mul(MIN_LEADER_TTL_CHECKS)
        .max(MIN_LEADER_TTL)
}

fn determine_new_status(
    current_state: SequencerStatus,
    node_is_up_to_date: bool,
    is_lead_sequencer: bool,
) -> SequencerStatus {
    match (node_is_up_to_date, is_lead_sequencer) {
        // A node can be the lead sequencer only if it is up to date.
        (true, true) => {
            if current_state == SequencerStatus::Syncing {
                SequencerStatus::Following
            } else {
                SequencerStatus::Sequencing
            }
        }
        // If the node is up to date but not the lead sequencer, it follows the lead sequencer.
        (true, false) => {
            info!("Node is up to date and following the lead sequencer.");
            SequencerStatus::Following
        }
        // If the node is not up to date, it should sync.
        (false, _) => {
            if is_lead_sequencer && current_state == SequencerStatus::Syncing {
                warn!("Node is not up to date but is the lead sequencer, continue syncing.");
            }
            SequencerStatus::Syncing
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use super::*;
    use ethrex_common::{
        H256,
        types::{Block, BlockBody, BlockHeader, Fork, batch::Batch},
    };
    use ethrex_rpc::types::block::RpcBlock;
    use ethrex_storage::EngineType;
    use serde_json::{Value as JsonValue, json};
    use std::sync::Mutex;

    /// What L1 answers to `lastCommittedBatch()`.
    #[derive(Clone, Copy)]
    enum CommittedOnL1 {
        Batch(u64),
        /// The batch with this number isn't the one that the node has.
        Another(u64),
        /// As `Batch`, in a block that is reorganized away as soon as it was read.
        Reorged(u64),
        /// Only the number of the batch can be read, and who the leader is.
        OnlyNumber(u64),
        /// A call to an address without code succeeds, and returns nothing.
        NoContract,
        Unavailable,
    }

    /// The RPC of an L1 node, and of the L2 node that says which the last block is.
    /// The committed batches have the header with their number as the last one.
    async fn rpc_node(l1: Arc<Mutex<CommittedOnL1>>, headers: Vec<BlockHeader>) -> reqwest::Url {
        let last_l2_block = headers.len() - 1;
        let committed_batch_call = format!(
            "0x{}",
            hex::encode(encode_calldata("lastCommittedBatch()", &[]).unwrap())
        );
        let answer = move |body: String| async move {
            let request: JsonValue = serde_json::from_str(&body).unwrap();
            let words = |words: &[H256]| {
                let words = words.iter().map(hex::encode);
                json!(format!("0x{}", words.collect::<String>()))
            };
            let method = request.pointer("/method").unwrap().as_str().unwrap();
            let result = match (method, *l1.lock().unwrap()) {
                ("eth_blockNumber", _) => Ok(json!(format!("{last_l2_block:#x}"))),
                (_, CommittedOnL1::Unavailable)
                | ("eth_getBlockByNumber", CommittedOnL1::OnlyNumber(_)) => Err("unavailable"),
                ("eth_getBlockByNumber", committed) => {
                    let latest = request.pointer("/params/0") == Some(&json!("latest"));
                    let is_reorged = matches!(committed, CommittedOnL1::Reorged(_)) && !latest;
                    let header = BlockHeader {
                        gas_used: is_reorged.into(),
                        ..Default::default()
                    };
                    let hash = header.hash();
                    Ok(json!(
                        RpcBlock::build(header, BlockBody::empty(), hash, false).unwrap()
                    ))
                }
                ("eth_call", CommittedOnL1::NoContract) => Ok(json!("0x")),
                ("eth_call", committed) => {
                    let (number, is_another) = match committed {
                        CommittedOnL1::Another(number) => (number, true),
                        CommittedOnL1::Batch(number)
                        | CommittedOnL1::OnlyNumber(number)
                        | CommittedOnL1::Reorged(number) => (number, false),
                        _ => unreachable!("handled above"),
                    };
                    let to = request.pointer("/params/0/to").unwrap();
                    let input = request.pointer("/params/0/input").unwrap();
                    Ok(if *to == json!(Address::zero()) {
                        // The sequencer registry: the leader is this node, which has the address 0.
                        words(&[H256::zero()])
                    } else if *input == json!(committed_batch_call) {
                        words(&[H256::from_low_u64_be(number)])
                    } else {
                        // The commitment of the batch.
                        let header = headers.get(usize::try_from(number).unwrap());
                        let mut commitment = [H256::zero(); 7];
                        if let Some(header) = header.filter(|_| !is_another) {
                            commitment[0] = header.state_root;
                            // The genesis batch has no last block hash.
                            commitment[4] = match number {
                                0 => H256::zero(),
                                _ => header.hash(),
                            };
                        }
                        words(&commitment)
                    })
                }
                (method, _) => unreachable!("unexpected request: {method}"),
            };
            let id = request.get("id");
            match result {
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
        url.parse().unwrap()
    }

    #[derive(Clone, Copy, PartialEq)]
    enum SealedBy {
        Peer,
        Itself,
    }
    use SealedBy::{Itself, Peer};

    /// A node that isn't based and follows another one, up to date with it. It has a batch of one
    /// block for each item of `batches`.
    async fn standby(batches: &[SealedBy], l1: Arc<Mutex<CommittedOnL1>>) -> StateUpdater {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let rollup_store = StoreRollup::default();
        rollup_store.init().await.unwrap();

        let genesis = BlockHeader {
            state_root: H256::repeat_byte(1),
            ..Default::default()
        };
        let mut blocks = vec![Block::new(genesis, BlockBody::default())];
        for (number, sealed_by) in (1..).zip(batches) {
            let header = BlockHeader {
                number,
                parent_hash: blocks.last().unwrap().hash(),
                state_root: H256::from_low_u64_be(number),
                ..Default::default()
            };
            let batch = Batch {
                number,
                first_block: number,
                last_block: number,
                last_block_hash: (*sealed_by == Itself).then(|| header.hash()),
                state_root: header.state_root,
                ..Default::default()
            };
            match sealed_by {
                Peer => {
                    let sealed = rollup_store.seal_next_batch(batch, Default::default());
                    assert!(sealed.await.unwrap());
                }
                Itself => rollup_store.seal_batch(batch).await.unwrap(),
            }
            blocks.push(Block::new(header, BlockBody::empty()));
        }
        let head = blocks.last().unwrap().header.clone();
        let headers = blocks.iter().map(|block| block.header.clone()).collect();
        let canonical = blocks
            .iter()
            .map(|block| (block.header.number, block.hash()));
        let canonical = canonical.collect();
        store.add_blocks(blocks).await.unwrap();
        store
            .forkchoice_update(canonical, head.number, head.hash(), None, None)
            .await
            .unwrap();

        let rpc = Arc::new(EthClient::new(rpc_node(l1, headers).await).unwrap());
        StateUpdater {
            on_chain_proposer_address: Address::repeat_byte(1),
            sequencer_registry_address: Address::zero(),
            sequencer_address: Address::zero(),
            eth_client: rpc.clone(),
            l2_client: Some(rpc),
            store: store.clone(),
            rollup_store,
            check_interval_ms: 0,
            leader_ttl: MIN_LEADER_TTL,
            sequencer_state: SequencerStatus::Following.into(),
            trusted_sequencer: TrustedSequencer::default(),
            blockchain: Arc::new(Blockchain::default_with_store(store)),
            stop_at: None,
            start_at: head.number,
            based: false,
        }
    }

    /// The same node, but based. It doesn't know what is committed until it asks L1.
    async fn based_node(batches: &[SealedBy], l1: Arc<Mutex<CommittedOnL1>>) -> StateUpdater {
        let mut updater = standby(batches, l1).await;
        updater.based = true;
        updater
    }

    /// Everything stored for each batch, its generation and signature too.
    async fn sealed_batches(updater: &StateUpdater) -> Vec<String> {
        let mut batches = Vec::new();
        let last_batch = updater.rollup_store.get_batch_number().await.unwrap();
        for number in 0..=last_batch.unwrap() {
            let batch = updater
                .rollup_store
                .get_batch_with_signature(number, Fork::Osaka);
            batches.push(format!("{:?}", batch.await.unwrap().unwrap()));
        }
        batches
    }

    async fn canonical_blocks(updater: &StateUpdater) -> Vec<Block> {
        let mut blocks = Vec::new();
        for number in 0..=updater.store.get_latest_block_number().unwrap() {
            let block = updater.store.get_block_by_number(number).await.unwrap();
            blocks.push(block.unwrap());
        }
        blocks
    }

    /// The committer never submits a batch without the hash of its last block, so it would stop at
    /// the first one from a peer.
    #[tokio::test]
    async fn standby_unseals_the_uncommitted_batches_from_peers_before_sequencing() {
        for (batches, committed, kept) in [
            // The committed one is from a peer too.
            (vec![Peer, Itself, Peer, Peer], 1, 2),
            (vec![Peer, Peer], 1, 1),
            (vec![Peer, Peer], 0, 0),
            // Nothing to unseal.
            (vec![Peer, Itself, Itself], 1, 3),
            (vec![Peer, Peer], 2, 2),
            // L1 has batches that the node doesn't have yet.
            (vec![Peer, Peer], 3, 2),
        ] {
            let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(committed)));
            let mut updater = standby(&batches, l1).await;
            let blocks = canonical_blocks(&updater).await;
            assert_eq!(blocks.len(), batches.len() + 1);
            let mut expected = sealed_batches(&updater).await;
            assert_eq!(expected.len(), batches.len() + 1);
            expected.truncate(kept + 1);

            updater.update_state().await.unwrap();

            assert_eq!(
                updater.sequencer_state.status(),
                SequencerStatus::Sequencing
            );
            assert_eq!(sealed_batches(&updater).await, expected);
            assert_eq!(canonical_blocks(&updater).await, blocks);
        }
    }

    #[tokio::test]
    async fn standby_does_not_sequence_until_l1_says_which_batches_are_committed() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Unavailable));
        let mut updater = standby(&[Peer, Peer], l1.clone()).await;
        let mut sealed = sealed_batches(&updater).await;

        for failure in [CommittedOnL1::Unavailable, CommittedOnL1::NoContract] {
            *l1.lock().unwrap() = failure;
            updater.update_state().await.unwrap_err();
            assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
            assert_eq!(sealed_batches(&updater).await, sealed);
        }

        *l1.lock().unwrap() = CommittedOnL1::Batch(1);
        updater.update_state().await.unwrap();
        assert_eq!(
            updater.sequencer_state.status(),
            SequencerStatus::Sequencing
        );
        // The genesis one and the committed one.
        sealed.truncate(2);
        assert_eq!(sealed_batches(&updater).await, sealed);
    }

    /// Otherwise it would go on following, but without taking the blocks that it follows.
    #[tokio::test]
    async fn standby_takes_peer_work_again_if_it_cannot_unseal() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Unavailable));
        let mut updater = standby(&[Peer], l1.clone()).await;

        for (status, failure) in [
            (SequencerStatus::Following, CommittedOnL1::Unavailable),
            (SequencerStatus::Syncing, CommittedOnL1::NoContract),
        ] {
            *l1.lock().unwrap() = failure;
            updater.sequencer_state.new_status(status);
            updater.update_state().await.unwrap_err();
            assert_eq!(updater.sequencer_state.status(), status);
            assert!(updater.sequencer_state.begin_peer_work().is_some());
        }

        *l1.lock().unwrap() = CommittedOnL1::Batch(0);
        updater.update_state().await.unwrap();
        assert_eq!(
            updater.sequencer_state.status(),
            SequencerStatus::Sequencing
        );
        assert!(updater.sequencer_state.begin_peer_work().is_none());
    }

    #[tokio::test]
    async fn standby_unseals_the_batch_that_a_peer_was_still_sealing() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(0)));
        let mut updater = standby(&[Itself], l1).await;
        let expected = sealed_batches(&updater).await;
        let state = updater.sequencer_state.clone();
        let rollup_store = updater.rollup_store.clone();

        let peer_work = state.begin_peer_work().unwrap();
        let update = tokio::spawn(async move {
            updater.update_state().await.unwrap();
            updater
        });
        while state.accepts_peer_work() {
            sleep(PEER_WORK_CHECK_INTERVAL).await;
        }
        let batch = Batch {
            number: 2,
            first_block: 2,
            last_block: 2,
            ..Default::default()
        };
        let sealed = rollup_store.seal_next_batch(batch, Default::default());
        assert!(sealed.await.unwrap());
        drop(peer_work);

        let updater = update.await.unwrap();
        assert_eq!(state.status(), SequencerStatus::Sequencing);
        assert_eq!(sealed_batches(&updater).await, expected);
    }

    /// It goes on following until its first block is reached, and keeps what peers send.
    #[tokio::test]
    async fn standby_keeps_the_batches_from_peers_while_it_follows() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(0)));
        let mut updater = standby(&[Peer, Peer], l1).await;
        updater.start_at += 1;
        updater.sequencer_state.new_status(SequencerStatus::Syncing);
        let sealed = sealed_batches(&updater).await;

        updater.update_state().await.unwrap();

        assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
        assert_eq!(sealed_batches(&updater).await, sealed);
    }

    /// A based node starts and ends its turn from what is committed, whoever sealed the rest.
    #[tokio::test]
    async fn based_node_goes_back_to_the_last_committed_batch() {
        for (batches, committed, kept) in [
            (vec![Peer, Peer, Peer], 1, 1),
            (vec![Peer, Itself, Peer], 1, 1),
            (vec![Itself, Itself], 0, 0),
            (vec![Peer, Itself], 2, 2),
        ] {
            let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(committed)));
            let updater = based_node(&batches, l1).await;
            let mut expected = sealed_batches(&updater).await;
            expected.truncate(kept + 1);
            let mut blocks = canonical_blocks(&updater).await;
            blocks.truncate(kept + 1);

            // The second time there is nothing left to revert.
            for _ in 0..2 {
                assert!(updater.revert_uncommitted_state().await.unwrap());

                assert_eq!(sealed_batches(&updater).await, expected);
                assert_eq!(canonical_blocks(&updater).await, blocks);
            }
        }
    }

    #[tokio::test]
    async fn based_node_reverts_nothing_unless_l1_has_its_batch() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(1)));
        let updater = based_node(&[Peer, Peer], l1.clone()).await;
        let sealed = sealed_batches(&updater).await;
        let blocks = canonical_blocks(&updater).await;

        for committed in [
            CommittedOnL1::Unavailable,
            CommittedOnL1::NoContract,
            CommittedOnL1::Another(0),
            CommittedOnL1::Another(1),
        ] {
            *l1.lock().unwrap() = committed;
            let error = updater.revert_uncommitted_state().await.unwrap_err();
            assert_eq!(
                matches!(error, StateUpdaterError::NotTheCommittedBatch(_)),
                matches!(committed, CommittedOnL1::Another(_)),
                "{error}"
            );
            // No batch comes before the genesis one.
            assert_eq!(
                error.to_string().contains("revert-batch"),
                matches!(committed, CommittedOnL1::Another(1)),
                "{error}"
            );
            assert_eq!(sealed_batches(&updater).await, sealed);
            assert_eq!(canonical_blocks(&updater).await, blocks);
        }

        // It doesn't have this one, so there is nothing to compare.
        *l1.lock().unwrap() = CommittedOnL1::Batch(3);
        assert!(!updater.revert_uncommitted_state().await.unwrap());
        assert_eq!(sealed_batches(&updater).await, sealed);
        assert_eq!(canonical_blocks(&updater).await, blocks);
    }

    /// The former leader can commit a batch right before its turn ends, after this node compared its
    /// batches with L1.
    #[tokio::test]
    async fn based_node_does_not_sequence_without_a_batch_committed_meanwhile() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(1)));
        let mut updater = based_node(&[Peer, Peer], l1.clone()).await;
        let blocks = canonical_blocks(&updater).await;
        // It has the blocks of the second batch, but the batch only later.
        let rollup_store = updater.rollup_store.clone();
        let second = rollup_store.get_batch(2, Fork::Osaka).await.unwrap();
        rollup_store.revert_to_batch(1).await.unwrap();
        // Holds the update between the two.
        let peer_work = updater.sequencer_state.begin_peer_work().unwrap();
        let state = updater.sequencer_state.clone();
        let update = tokio::spawn(async move {
            updater.update_state().await.unwrap();
            updater
        });
        while state.accepts_peer_work() {
            sleep(PEER_WORK_CHECK_INTERVAL).await;
        }
        *l1.lock().unwrap() = CommittedOnL1::Batch(2);
        drop(peer_work);

        let mut updater = update.await.unwrap();
        assert_eq!(state.status(), SequencerStatus::Syncing);
        assert!(state.begin_peer_work().is_some());
        assert_eq!(canonical_blocks(&updater).await, blocks);

        // It goes on once it has the batch, and follows first.
        updater.update_state().await.unwrap();
        assert_eq!(state.status(), SequencerStatus::Syncing);
        rollup_store.seal_batch(second.unwrap()).await.unwrap();
        for status in [SequencerStatus::Following, SequencerStatus::Sequencing] {
            updater.update_state().await.unwrap();
            assert_eq!(state.status(), status);
        }
        assert_eq!(canonical_blocks(&updater).await, blocks);
    }

    /// What is committed in a block that L1 dropped says nothing about the chain it has now.
    #[tokio::test]
    async fn based_node_does_not_sequence_from_a_block_that_l1_dropped() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Reorged(1)));
        let mut updater = based_node(&[Peer, Peer], l1.clone()).await;
        let sealed = sealed_batches(&updater).await;
        let blocks = canonical_blocks(&updater).await;

        updater.update_state().await.unwrap_err();
        updater.revert_uncommitted_state().await.unwrap_err();
        assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
        assert!(updater.sequencer_state.begin_peer_work().is_some());
        assert_eq!(sealed_batches(&updater).await, sealed);
        assert_eq!(canonical_blocks(&updater).await, blocks);
    }

    /// The former leader can commit a batch right before its turn ends, after this node compared its
    /// batches with L1.
    #[tokio::test]
    async fn based_node_does_not_sequence_without_a_batch_committed_meanwhile() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(1)));
        let mut updater = based_node(&[Peer], l1.clone()).await;
        let blocks = canonical_blocks(&updater).await;
        // Holds the update between the two.
        let peer_work = updater.sequencer_state.begin_peer_work().unwrap();
        let state = updater.sequencer_state.clone();
        let update = tokio::spawn(async move {
            updater.update_state().await.unwrap();
            updater
        });
        while state.accepts_peer_work() {
            sleep(PEER_WORK_CHECK_INTERVAL).await;
        }
        *l1.lock().unwrap() = CommittedOnL1::Batch(2);
        drop(peer_work);

        let mut updater = update.await.unwrap();
        assert_eq!(state.status(), SequencerStatus::Syncing);
        assert!(state.begin_peer_work().is_some());
        assert_eq!(canonical_blocks(&updater).await, blocks);

        // It sequences once it has the batch, here because L1 went back. It follows first.
        *l1.lock().unwrap() = CommittedOnL1::Batch(1);
        updater.update_state().await.unwrap();
        updater.update_state().await.unwrap();
        assert_eq!(state.status(), SequencerStatus::Sequencing);
    }

    /// As in a node that isn't based, see `standby_takes_peer_work_again_if_it_cannot_unseal`.
    #[tokio::test]
    async fn based_node_takes_peer_work_again_if_it_cannot_revert() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Another(1)));
        let mut updater = based_node(&[Peer, Peer], l1.clone()).await;

        updater.update_state().await.unwrap_err();
        assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
        assert!(updater.sequencer_state.begin_peer_work().is_some());

        *l1.lock().unwrap() = CommittedOnL1::Batch(1);
        updater.update_state().await.unwrap();
        assert_eq!(
            updater.sequencer_state.status(),
            SequencerStatus::Sequencing
        );
        assert_eq!(sealed_batches(&updater).await.len(), 2);
    }

    /// A based node that is sequencing, but isn't the leader any more.
    async fn former_leader(batches: &[SealedBy], l1: Arc<Mutex<CommittedOnL1>>) -> StateUpdater {
        let mut updater = based_node(batches, l1).await;
        // The one on L1 has the address 0.
        updater.sequencer_address = Address::repeat_byte(5);
        updater
            .sequencer_state
            .new_status(SequencerStatus::Sequencing);
        updater
    }

    pub(in crate::sequencer) async fn change_leader(
        store: &Store,
        sql: &StoreRollup,
        state: &SequencerState,
        chain: Arc<Blockchain>,
        committed: u64,
        lead: bool,
    ) -> Result<(), StateUpdaterError> {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(committed)));
        let mut updater = former_leader(&[], l1.clone()).await;
        updater.store = store.clone();
        updater.rollup_store = sql.clone();
        updater.blockchain = chain;
        updater.sequencer_state = state.clone();
        if lead {
            updater.sequencer_address = Address::zero();
        }
        let headers = (0..=committed)
            .map(|n| store.get_block_header(n).unwrap().unwrap())
            .collect();
        updater.eth_client = Arc::new(EthClient::new(rpc_node(l1, headers).await).unwrap());
        updater.update_state().await
    }

    /// Otherwise it goes on producing blocks after ones that are not in the chain of L1, and it
    /// doesn't take the ones of the leader.
    #[tokio::test]
    async fn former_leader_stops_sequencing_if_its_batch_is_not_the_committed_one() {
        for committed in [1, 2] {
            let l1 = Arc::new(Mutex::new(CommittedOnL1::Another(committed)));
            let mut updater = former_leader(&[Itself, Itself], l1).await;
            let sealed = sealed_batches(&updater).await;
            let blocks = canonical_blocks(&updater).await;

            let error = updater.update_state().await.unwrap_err();

            let command = format!("`ethrex l2 revert-batch --local-only {}`", committed - 1);
            assert!(error.to_string().contains(&command), "{error}");
            assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
            assert!(updater.sequencer_state.begin_peer_work().is_some());
            assert_eq!(sealed_batches(&updater).await, sealed);
            assert_eq!(canonical_blocks(&updater).await, blocks);

            // Not even if it is the leader again.
            updater.sequencer_address = Address::zero();
            let error = updater.update_state().await.unwrap_err();
            assert!(error.to_string().contains(&command), "{error}");
            assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
        }
    }

    #[tokio::test]
    async fn former_leader_stops_sequencing_if_it_lost_the_committed_block() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::Batch(2)));
        let mut updater = former_leader(&[Itself], l1).await;
        let without_block = Batch {
            number: 2,
            first_block: 2,
            last_block: 2,
            ..Default::default()
        };
        let sealed = updater.rollup_store.seal_batch(without_block);
        sealed.await.unwrap();

        let error = updater.update_state().await.unwrap_err();

        assert!(matches!(error, StateUpdaterError::MissingData(_)));
        assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
    }

    /// Nothing reverts them later if it stops sequencing without doing it.
    #[tokio::test]
    async fn former_leader_tries_to_revert_again_if_l1_is_unavailable() {
        let l1 = Arc::new(Mutex::new(CommittedOnL1::OnlyNumber(1)));
        let mut updater = former_leader(&[Itself, Itself], l1.clone()).await;
        let mut sealed = sealed_batches(&updater).await;

        for _ in 0..2 {
            let error = updater.update_state().await.unwrap_err();
            assert!(matches!(error, StateUpdaterError::EthClientError(_)));
            assert!(!updater.sequencer_state.can_produce());
            assert_eq!(
                updater.sequencer_state.status(),
                SequencerStatus::Sequencing
            );
            assert_eq!(sealed_batches(&updater).await, sealed);
        }

        *l1.lock().unwrap() = CommittedOnL1::Batch(1);
        updater.update_state().await.unwrap();
        assert_eq!(updater.sequencer_state.status(), SequencerStatus::Following);
        sealed.truncate(2);
        assert_eq!(sealed_batches(&updater).await, sealed);
        assert_eq!(updater.store.get_latest_block_number().unwrap(), 1);
    }

    const LEADER: Address = Address::repeat_byte(1);
    const REGISTRY: Address = Address::repeat_byte(2);

    #[tokio::test]
    async fn sequencing_waits_for_the_blocks_from_peers() {
        let state = SequencerState::from(SequencerStatus::Following);
        let peer_work = state.begin_peer_work().unwrap();
        let waiting = {
            let state = state.clone();
            tokio::spawn(async move { finish_peer_work(&state).await })
        };
        sleep(PEER_WORK_CHECK_INTERVAL * 5).await;
        assert!(!waiting.is_finished());

        drop(peer_work);
        waiting.await.unwrap();
        assert!(state.begin_peer_work().is_none());
    }

    #[tokio::test]
    async fn a_new_leader_waits_for_what_the_former_one_is_publishing() {
        let new_leader = Address::repeat_byte(3);
        let trusted = TrustedSequencer::new(Some(LEADER));
        let publication = trusted.begin_publication(LEADER).unwrap();
        let waiting = {
            let trusted = trusted.clone();
            let valid_until = Instant::now() + Duration::from_secs(3600);
            tokio::spawn(async move {
                change_trusted_sequencer(&trusted, new_leader, valid_until).await
            })
        };
        sleep(PEER_WORK_CHECK_INTERVAL * 5).await;
        assert!(!waiting.is_finished());
        assert_eq!(trusted.address(), None);

        drop(publication);
        waiting.await.unwrap();
        assert_eq!(trusted.address(), Some(new_leader));
    }

    /// What the L1 RPC of [`fake_l1`] answers when it is asked for the leader: `result` or
    /// `error`, and its value.
    type LeaderAnswer = (&'static str, serde_json::Value);

    fn leader_answer() -> LeaderAnswer {
        ("result", word(H256::from(LEADER)))
    }

    fn word(word: H256) -> serde_json::Value {
        format!("{word:#x}").into()
    }

    /// An L1 without any batch committed.
    async fn fake_l1(answer: Arc<Mutex<LeaderAnswer>>) -> reqwest::Url {
        let app = axum::Router::new().fallback(move |body: String| async move {
            let request: serde_json::Value = serde_json::from_str(&body).unwrap();
            let to = request.pointer("/params/0/to").and_then(|to| to.as_str());
            let (kind, value) = if to == Some(format!("{REGISTRY:#x}").as_str()) {
                answer.lock().unwrap().clone()
            } else {
                ("result", word(H256::zero()))
            };
            let id = request.get("id");
            serde_json::json!({ "jsonrpc": "2.0", "id": id, kind: value }).to_string()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}/").parse().unwrap()
    }

    async fn follower(l1: reqwest::Url, leader_ttl: Duration) -> StateUpdater {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let rollup_store = StoreRollup::default();
        rollup_store.init().await.unwrap();
        StateUpdater {
            on_chain_proposer_address: Address::repeat_byte(4),
            sequencer_registry_address: REGISTRY,
            sequencer_address: Address::repeat_byte(5),
            eth_client: Arc::new(EthClient::new(l1).unwrap()),
            l2_client: None,
            store: store.clone(),
            rollup_store,
            check_interval_ms: 1000,
            leader_ttl,
            sequencer_state: SequencerState::from(SequencerStatus::Following),
            trusted_sequencer: TrustedSequencer::new(None),
            blockchain: Arc::new(Blockchain::default_with_store(store)),
            stop_at: None,
            start_at: 0,
            based: true,
        }
    }

    #[tokio::test]
    async fn the_leader_is_not_trusted_for_long_if_l1_does_not_confirm_it() {
        let failures = [
            (
                "error",
                serde_json::json!({ "code": -32000, "message": "unavailable" }),
            ),
            // Not an address.
            ("result", "0x".into()),
        ];
        for failure in failures {
            let answer = Arc::new(Mutex::new(leader_answer()));
            let l1 = fake_l1(answer.clone()).await;
            let mut updater = follower(l1, Duration::from_secs(3600)).await;
            updater.update_state().await.unwrap();
            assert_eq!(updater.trusted_sequencer.address(), Some(LEADER));

            // A failed check doesn't change the leader.
            *answer.lock().unwrap() = failure.clone();
            updater.update_state().await.unwrap_err();
            assert_eq!(updater.trusted_sequencer.address(), Some(LEADER));

            *answer.lock().unwrap() = leader_answer();
            updater.leader_ttl = Duration::from_millis(500);
            updater.update_state().await.unwrap();
            *answer.lock().unwrap() = failure;
            let expired = async {
                while updater.trusted_sequencer.address().is_some() {
                    updater.update_state().await.unwrap_err();
                    sleep(PEER_WORK_CHECK_INTERVAL).await;
                }
            };
            let expired = tokio::time::timeout(Duration::from_secs(30), expired).await;
            assert!(expired.is_ok(), "the leader is still trusted");
            updater.update_state().await.unwrap_err();
            assert_eq!(updater.trusted_sequencer.address(), None);

            *answer.lock().unwrap() = leader_answer();
            updater.leader_ttl = Duration::from_secs(3600);
            updater.update_state().await.unwrap();
            assert_eq!(updater.trusted_sequencer.address(), Some(LEADER));
        }
    }

    #[test]
    fn the_leader_is_trusted_for_several_checks() {
        assert_eq!(leader_ttl(1000), MIN_LEADER_TTL);
        assert_eq!(leader_ttl(60_000), Duration::from_secs(240));
        assert!(leader_ttl(u64::MAX) > Duration::from_millis(u64::MAX));
    }
}
