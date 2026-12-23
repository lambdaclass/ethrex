use std::{sync::Arc, time::Duration};

use ethrex_blockchain::Blockchain;
use ethrex_common::{Address, U256, types::Block};
use ethrex_l2_sdk::{
    calldata::encode_calldata, get_last_committed_batch, get_last_committed_batch_commitment,
};
use ethrex_rpc::{EthClient, clients::Overrides};
use ethrex_storage::Store;
use ethrex_storage_rollup::{RollupStoreError, StoreRollup};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Context, Handler, Response, send_after},
};
use tracing::{debug, error, info, warn};

use crate::{SequencerConfig, sequencer::utils::node_is_up_to_date, utils::parse::hash_to_address};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus};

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
    sequencer_state: SequencerState,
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
            sequencer_state,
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
        blockchain: Arc<Blockchain>,
        store: Store,
        rollup_store: StoreRollup,
    ) -> Result<ActorRef<StateUpdater>, StateUpdaterError> {
        let state_updater = Self::new(
            sequencer_cfg,
            sequencer_state,
            blockchain,
            store,
            rollup_store,
        )?;
        let actor_ref = state_updater.start();
        Ok(actor_ref)
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        let _ = ctx
            .send(state_updater_protocol::UpdateState)
            .inspect_err(|e| error!("Failed to send initial UpdateState: {e}"));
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
                    self.unseal_batches_without_last_block_hash().await?;
                }
                self.sequencer_state.new_status(new_state);
                info!("The sequencer is now {new_state}");
            }

            return Ok(());
        }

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

        let node_is_up_to_date = node_is_up_to_date::<StateUpdaterError>(
            &self.eth_client,
            self.on_chain_proposer_address,
            &self.rollup_store,
        )
        .await?;

        let new_status = determine_new_status(
            current_state,
            node_is_up_to_date,
            lead_sequencer == self.sequencer_address,
        );

        if current_state != new_status {
            info!("State transition: {:?} -> {:?}", current_state, new_status);

            if current_state == SequencerStatus::Sequencing {
                info!("Stopping sequencing.");
                self.revert_uncommitted_state().await?;
            }

            if new_status == SequencerStatus::Sequencing {
                info!("Starting sequencing as lead sequencer.");
                self.revert_uncommitted_state().await?;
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
        }

        // Update the state
        self.sequencer_state.new_status(new_status);

        Ok(())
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

    /// Reverts state to the last committed batch if known.
    async fn revert_uncommitted_state(&self) -> Result<(), StateUpdaterError> {
        let last_l2_committed_batch =
            get_last_committed_batch(&self.eth_client, self.on_chain_proposer_address).await?;

        debug!("Last committed batch: {last_l2_committed_batch}");

        let Some(last_l2_committed_batch_blocks) = self
            .rollup_store
            .get_block_numbers_by_batch(last_l2_committed_batch)
            .await?
        else {
            // Node is not up to date. There is no uncommitted state to revert.
            info!("No uncommitted state to revert. Node is not up to date.");
            return Ok(());
        };

        debug!(
            "Last committed batch blocks: {:?}",
            last_l2_committed_batch_blocks
        );

        let Some(last_l2_committed_block_number) = last_l2_committed_batch_blocks.last() else {
            return Err(StateUpdaterError::MissingData(format!(
                "No blocks found for the last committed batch {last_l2_committed_batch}"
            )));
        };

        debug!("Last committed batch block number: {last_l2_committed_block_number}");

        let last_l2_committed_block_body = self
            .store
            .get_block_body(*last_l2_committed_block_number)
            .await?
            .ok_or(StateUpdaterError::MissingData(
                "No block body found for the last committed batch block number".to_string(),
            ))?;

        let last_l2_committed_block_header = self
            .store
            .get_block_header(*last_l2_committed_block_number)?
            .ok_or(StateUpdaterError::MissingData(
                "No block header found for the last committed batch block number".to_string(),
            ))?;

        let last_l2_committed_batch_block =
            Block::new(last_l2_committed_block_header, last_l2_committed_block_body);

        let last_l2_committed_batch_block_hash = last_l2_committed_batch_block.hash();

        info!(
            "Reverting uncommitted state to the last committed batch block {last_l2_committed_block_number} with hash {last_l2_committed_batch_block_hash:#x}"
        );
        self.store
            .forkchoice_update(
                vec![],
                *last_l2_committed_block_number,
                last_l2_committed_batch_block_hash,
                None,
                None,
            )
            .await?;

        Ok(())
    }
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
mod tests {
    use super::*;
    use ethrex_common::{
        H256,
        types::{BlockBody, BlockHeader, Fork, batch::Batch},
    };
    use ethrex_rpc::types::block::RpcBlock;
    use ethrex_storage::EngineType;
    use serde_json::{Value as JsonValue, json};
    use std::sync::Mutex;

    /// What L1 answers to `lastCommittedBatch()`.
    #[derive(Clone, Copy)]
    enum CommittedOnL1 {
        Batch(u64),
        /// A call to an address without code succeeds, and returns nothing.
        NoContract,
        Unavailable,
    }

    /// The RPC of an L1 node, and of the L2 node that says which the last block is.
    async fn rpc_node(l1: Arc<Mutex<CommittedOnL1>>, last_l2_block: u64) -> reqwest::Url {
        let committed_batch_call = format!(
            "0x{}",
            hex::encode(encode_calldata("lastCommittedBatch()", &[]).unwrap())
        );
        let answer = move |body: String| async move {
            let request: JsonValue = serde_json::from_str(&body).unwrap();
            let words = |words: &[u64]| {
                let words = words.iter().map(|word| format!("{word:064x}"));
                json!(format!("0x{}", words.collect::<String>()))
            };
            let method = request.pointer("/method").unwrap().as_str().unwrap();
            let result = match (method, *l1.lock().unwrap()) {
                ("eth_blockNumber", _) => Ok(json!(format!("{last_l2_block:#x}"))),
                (_, CommittedOnL1::Unavailable) => Err("unavailable"),
                ("eth_getBlockByNumber", _) => {
                    let header = BlockHeader::default();
                    let hash = header.hash();
                    Ok(json!(
                        RpcBlock::build(header, BlockBody::empty(), hash, false).unwrap()
                    ))
                }
                ("eth_call", CommittedOnL1::NoContract) => Ok(json!("0x")),
                ("eth_call", CommittedOnL1::Batch(number)) => {
                    let input = request.pointer("/params/0/input").unwrap();
                    Ok(if *input == json!(committed_batch_call) {
                        words(&[number])
                    } else {
                        // The commitment of the batch.
                        words(&[0; 7])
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

        let mut blocks = vec![Block::default()];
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
        let canonical = blocks
            .iter()
            .map(|block| (block.header.number, block.hash()));
        let canonical = canonical.collect();
        store.add_blocks(blocks).await.unwrap();
        store
            .forkchoice_update(canonical, head.number, head.hash(), None, None)
            .await
            .unwrap();

        let rpc = Arc::new(EthClient::new(rpc_node(l1, head.number).await).unwrap());
        StateUpdater {
            on_chain_proposer_address: Address::repeat_byte(1),
            sequencer_registry_address: Address::zero(),
            sequencer_address: Address::zero(),
            eth_client: rpc.clone(),
            l2_client: Some(rpc),
            store: store.clone(),
            rollup_store,
            check_interval_ms: 0,
            sequencer_state: SequencerStatus::Following.into(),
            blockchain: Arc::new(Blockchain::default_with_store(store)),
            stop_at: None,
            start_at: head.number,
            based: false,
        }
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
}
