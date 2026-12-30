use std::{cmp::min, collections::HashMap, sync::Arc, time::Duration};

use ethrex_blockchain::{Blockchain, BlockchainType, fork_choice::apply_fork_choice};
use ethrex_common::types::{BlobsBundle, batch::MAX_BLOCKS_PER_BATCH, fee_config::FeeConfig};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256, types::Block};

use ethrex_l2_sdk::{get_last_committed_batch, get_last_fetched_l1_block};
use ethrex_rlp::decode::RLPDecode;
use ethrex_rpc::{EthClient, types::receipt::RpcLog};
use ethrex_storage::Store;
use ethrex_storage_rollup::{RollupStoreError, StoreRollup};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{ActorStart as _, Context, Init, send_after},
};
use tracing::{debug, error, info, warn};

use crate::utils::state_reconstruct::get_batch;
use crate::{
    SequencerConfig,
    sequencer::{l1_committer::COMMIT_FUNCTION_SIGNATURE_BASED, utils::node_is_up_to_date},
};
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus};

#[derive(Debug, thiserror::Error)]
pub enum BlockFetcherError {
    #[error("Block Fetcher failed due to an EthClient error: {0}")]
    EthClientError(#[from] ethrex_rpc::clients::EthClientError),
    #[error("Block Fetcher failed due to a Store error: {0}")]
    StoreError(#[from] ethrex_storage::error::StoreError),
    #[error("Block Fetcher failed due to a RollupStore error: {0}")]
    RollupStoreError(#[from] RollupStoreError),
    #[error("Failed to store fetched block: {0}")]
    ChainError(#[from] ethrex_blockchain::error::ChainError),
    #[error("Failed to apply fork choice for fetched block: {0}")]
    InvalidForkChoice(#[from] ethrex_blockchain::error::InvalidForkChoice),
    #[error("Failed to push fetched block to execution cache: {0}")]
    ExecutionCacheError(#[from] crate::sequencer::errors::ExecutionCacheError),
    #[error("Failed to RLP decode fetched block: {0}")]
    RLPDecodeError(#[from] ethrex_rlp::error::RLPDecodeError),
    #[error("Block Fetcher failed in a helper function: {0}")]
    UtilsError(#[from] crate::utils::error::UtilsError),
    #[error("Wrong calldata of a batch: {0}")]
    WrongBatchCalldata(String),
    #[error("Failed due to an EVM error: {0}")]
    EvmError(#[from] ethrex_vm::EvmError),
    #[error("Failed to produce the blob bundle")]
    BlobBundleError,
    #[error("Failed to compute deposit logs hash: {0}")]
    PrivilegedTransactionError(
        #[from] ethrex_l2_common::privileged_transactions::PrivilegedTransactionError,
    ),
    #[error("Internal Error: {0}")]
    InternalError(#[from] ActorError),
    #[error("Tried to store an empty batch")]
    EmptyBatchError,
    #[error("Failed to retrieve data: {0}")]
    RetrievalError(String),
    #[error("Inconsistent Storage: {0}")]
    InconsistentStorage(String),
    #[error("Conversion Error: {0}")]
    ConversionError(String),
    #[error("Calculation Error: {0}")]
    CalculationError(String),
    #[error("Failed to start the actor: {0}")]
    Start(#[from] spawned_concurrency::StartError),
}

#[protocol]
pub trait BlockFetcherProtocol: Send + Sync {
    fn fetch(&self) -> Result<(), ActorError>;
}

pub struct BlockFetcher {
    eth_client: EthClient,
    on_chain_proposer_address: Address,
    store: Store,
    rollup_store: StoreRollup,
    blockchain: Arc<Blockchain>,
    sequencer_state: SequencerState,
    fetch_interval_ms: u64,
    deployment_cursor: U256,
    last_l1_block_fetched: U256,
    fetch_block_step: U256,
    commits: Commits,
}

/// What was read about the commits of batches, for a node that is far behind to go on from there
/// after a request that failed. Forgotten once the node is up to date.
#[derive(Default)]
struct Commits {
    /// The last event of each batch, in the L1 blocks after `scanned_from` up to `scanned_to`.
    events: HashMap<u64, RpcLog>,
    scanned_from: U256,
    scanned_to: U256,
    /// The number and hash of the latest L1 block then.
    seen_at: (u64, H256),
    /// What the transactions of `events` say.
    read: HashMap<u64, ReadCommit>,
    /// The hash of the last block of verified batches, see
    /// [`BlockFetcher::last_block_of_pruned_batch`], while L1 block `proven_at` is the latest one.
    proven: HashMap<u64, H256>,
    proven_at: H256,
    /// The last sealed batch, and one before it down to which L1 has others.
    replaced: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
struct ReadCommit {
    transaction: H256,
    state_root: H256,
    last_block: H256,
    /// The hash of the last block of the batch before.
    parent: H256,
}

/// What L1 says in one block.
struct L1View {
    /// The last committed batch.
    tip: u64,
    /// The last verified batch. The commitments of those before it are deleted.
    verified: u64,
    anchor: H256,
    height: u64,
}

impl BlockFetcher {
    pub async fn new(
        cfg: &SequencerConfig,
        store: Store,
        rollup_store: StoreRollup,
        blockchain: Arc<Blockchain>,
        sequencer_state: SequencerState,
    ) -> Result<Self, BlockFetcherError> {
        let eth_client = EthClient::new_with_multiple_urls(cfg.eth.rpc_url.clone())?;
        let last_l1_block_fetched =
            get_last_fetched_l1_block(&eth_client, cfg.l1_watcher.bridge_address)
                .await?
                .into();
        Ok(Self {
            eth_client,
            on_chain_proposer_address: cfg.l1_committer.on_chain_proposer_address,
            store,
            rollup_store,
            blockchain,
            sequencer_state,
            fetch_interval_ms: cfg.based.block_fetcher.fetch_interval_ms,
            deployment_cursor: last_l1_block_fetched,
            last_l1_block_fetched,
            fetch_block_step: U256::from(cfg.based.block_fetcher.fetch_block_step).max(U256::one()),
            commits: Commits::default(),
        })
    }

    async fn do_fetch(&mut self) -> Result<(), BlockFetcherError> {
        let result = self.fetch_batches().await;
        if result.is_ok() {
            self.commits = Commits::default();
        } else if let Err(err) = &result
            && !matches!(err, BlockFetcherError::EthClientError(_))
        {
            // It could be the cause, if the RPC nodes answered from different forks of L1 while it
            // was read. Then keeping it would fail every time. A request that failed says nothing
            // about it, and a node that is far behind has to go on from there.
            self.commits = Commits::default();
            self.last_l1_block_fetched = self.deployment_cursor;
        }
        result
    }

    async fn fetch_batches(&mut self) -> Result<(), BlockFetcherError> {
        while !self.reconcile_sealed_batches().await? {
            info!("Node is not up to date. Syncing via L1");

            let last_l2_batch_number_known = self.last_sealed_batch().await?;

            let last_l2_committed_batch_number =
                get_last_committed_batch(&self.eth_client, self.on_chain_proposer_address).await?;

            let l2_batches_behind = last_l2_committed_batch_number.checked_sub(last_l2_batch_number_known).ok_or(
                BlockFetcherError::CalculationError(
                    "Failed to calculate batches behind. Last batch number known is greater than last committed batch number.".to_string(),
                ),
            )?;

            info!(
                "Node is {l2_batches_behind} batches behind. Last batch number known: {last_l2_batch_number_known}, last committed batch number: {last_l2_committed_batch_number}"
            );

            self.process_new_l1_blocks().await?;
            if self.last_sealed_batch().await? == last_l2_batch_number_known {
                // A reorg or a lagging logs RPC may have hidden the commit
                // behind the cursor. Retry from the bridge on the next tick.
                self.last_l1_block_fetched = self.deployment_cursor;
                return Err(BlockFetcherError::RetrievalError(
                    "L1 scan made no progress toward the committed batch".into(),
                ));
            }
        }

        info!("Node is up to date");

        Ok(())
    }

    /// A follower can already have sealed the previous leader's batch N.
    /// Compare against L1 before filtering logs by number, walking back on a
    /// single pinned fork until both stores agree on an exact parent.
    async fn reconcile_sealed_batches(&mut self) -> Result<bool, BlockFetcherError> {
        if !self.store.is_inline_merkle_v2() {
            return node_is_up_to_date::<BlockFetcherError>(
                &self.eth_client,
                self.on_chain_proposer_address,
                &self.rollup_store,
            )
            .await;
        }
        let (tip, anchor, height) =
            ethrex_l2_sdk::committed_batch_tip(&self.eth_client, self.on_chain_proposer_address)
                .await?;
        let sealed = self.last_sealed_batch().await?;
        let start = sealed.min(tip);
        let mut n = start;
        // Where a request failed. The answers can be of another fork now, so the walk only goes on from
        // there if L1 has other batches both at the start and right after it.
        let mut resume_at = self
            .commits
            .replaced
            .filter(|(for_sealed, _)| *for_sealed == sealed);
        let mut resuming = false;
        loop {
            let mut commitment = ethrex_l2_sdk::committed_batch_at(
                &self.eth_client,
                self.on_chain_proposer_address,
                n,
                anchor,
            )
            .await?;
            // Verification deletes the preceding batchCommitments entry.
            // The next batch's authenticated calldata still binds its parent.
            if n < tip && commitment.state_root.is_zero() {
                let verified = ethrex_l2_sdk::verified_batch_at(
                    &self.eth_client,
                    self.on_chain_proposer_address,
                    anchor,
                )
                .await?;
                let view = L1View {
                    tip,
                    verified,
                    anchor,
                    height,
                };
                let last_block = self.last_block_of_pruned_batch(n, &view).await?;
                if let Some(header) = self.store.get_block_header_by_hash(last_block)?
                    && self.store.get_canonical_block_hash_sync(header.number)? == Some(last_block)
                    && (n != 0 || header.number == 0)
                {
                    commitment.state_root = header.state_root;
                    commitment.last_block_hash = last_block;
                }
            }
            if n != start && !resuming {
                // Sealed batches may be about to go, and RPC nodes also answer for blocks that were
                // reorganized away.
                self.check_l1_block(height, anchor).await?;
                self.commits.replaced = Some((sealed, n));
            }
            let Some(_peer) = self.sequencer_state.begin_peer_work() else {
                return Ok(true);
            };
            let _publication = self.store.lock_l2_publication().await?;
            if self.last_sealed_batch().await? != sealed {
                return Err(BlockFetcherError::RetrievalError(
                    "sealed batch changed during L1 lookup".into(),
                ));
            }
            if crate::sequencer::utils::matches_commitment::<BlockFetcherError>(
                &self.store,
                &self.rollup_store,
                commitment,
            )
            .await?
            {
                if resuming {
                    // All from the start on have to be compared after all.
                    resuming = false;
                    self.commits.replaced = None;
                    n = start.saturating_sub(1);
                    continue;
                }
                if n != start {
                    let number = self
                        .rollup_store
                        .get_block_numbers_by_batch(n)
                        .await?
                        .and_then(|v| v.last().copied())
                        .ok_or_else(|| {
                            BlockFetcherError::RetrievalError("missing common batch".into())
                        })?;
                    let parent = self.store.get_block_header(number)?.ok_or_else(|| {
                        BlockFetcherError::RetrievalError("missing common parent".into())
                    })?;
                    self.rewind_follower(n, &parent).await?;
                    self.commits.replaced = None;
                    // A previous pass may already have consumed the replacement log.
                    self.last_l1_block_fetched = self.deployment_cursor;
                }
                return Ok(n == tip);
            }
            resuming = false;
            if let Some((_, not_compared)) = resume_at.take()
                && not_compared.saturating_add(1) < n
            {
                resuming = true;
                n = not_compared.saturating_add(1);
                continue;
            }
            n = n.checked_sub(1).ok_or_else(|| {
                BlockFetcherError::WrongBatchCalldata("no common committed genesis".into())
            })?;
        }
    }

    /// The hash of the last block of batch `n`, whose commitment was deleted because a later batch is
    /// verified.
    ///
    /// Events don't prove it: an RPC node can leave out the one of the commit that counts, and give
    /// the one of a commit that was reverted. But L1 has the commitment of the last verified batch,
    /// with the hash of its last block, and so the blocks in its calldata are right. The first one
    /// names the last block of the batch before, and so on down to `n`.
    ///
    /// Where a batch starts is only as good as the event of its commit, as L1 doesn't check the
    /// blocks in the calldata: the same blocks can be split into batches in another way. So the event
    /// has to be from the chain of L1, and everything is read again once anything doesn't fit.
    async fn last_block_of_pruned_batch(
        &mut self,
        n: u64,
        view: &L1View,
    ) -> Result<H256, BlockFetcherError> {
        if self.commits.proven_at == view.anchor
            && let Some(last_block) = self.commits.proven.get(&n)
        {
            return Ok(*last_block);
        }
        if n >= view.verified {
            return Err(BlockFetcherError::RetrievalError(format!(
                "missing unpruned commitment for batch {n}"
            )));
        }
        // The commits after a batch that is sealed can be in blocks that were processed.
        let after = if n < self.last_sealed_batch().await? {
            self.deployment_cursor
        } else {
            self.last_l1_block_fetched
        };
        self.scan_commits(after, view).await?;
        self.commits.proven_at = H256::zero();
        self.commits.proven.clear();
        let mut number = view.verified;
        while number > n {
            let commit = self.last_commit(number).await?;
            let is_right = if number == view.verified {
                let commitment = ethrex_l2_sdk::committed_batch_at(
                    &self.eth_client,
                    self.on_chain_proposer_address,
                    number,
                    view.anchor,
                );
                let commitment = commitment.await?;
                (commitment.state_root, commitment.last_block_hash)
                    == (commit.state_root, commit.last_block)
            } else {
                self.commits.proven.get(&number) == Some(&commit.last_block)
            };
            if !is_right {
                return Err(BlockFetcherError::RetrievalError(format!(
                    "the last commit event of batch {number} isn't the one that L1 has"
                )));
            }
            number = number.saturating_sub(1);
            self.commits.proven.insert(number, commit.parent);
        }
        self.check_l1_block(view.height, view.anchor).await?;
        self.commits.proven_at = view.anchor;
        self.commits.proven.get(&n).copied().ok_or_else(|| {
            BlockFetcherError::RetrievalError(format!("missing the batch after {n}"))
        })
    }

    /// What the last commit of batch `n` says, of those found by [`Self::scan_commits`].
    async fn last_commit(&mut self, n: u64) -> Result<ReadCommit, BlockFetcherError> {
        let event = self.commits.events.get(&n).cloned().ok_or_else(|| {
            BlockFetcherError::RetrievalError(format!("missing commit event of batch {n}"))
        })?;
        if let Some(commit) = self.commits.read.get(&n)
            && commit.transaction == event.transaction_hash
        {
            return Ok(*commit);
        }
        let batch = self.read_commit(&event, n.into()).await?;
        self.check_l1_block(event.block_number, event.block_hash)
            .await?;
        let first = batch.blocks.first();
        let first = first.ok_or(BlockFetcherError::EmptyBatchError)?;
        let commit = ReadCommit {
            transaction: event.transaction_hash,
            state_root: batch.state_root,
            last_block: batch
                .last_block_hash()
                .ok_or(BlockFetcherError::EmptyBatchError)?,
            parent: first.header.parent_hash,
        };
        self.commits.read.insert(n, commit);
        Ok(commit)
    }

    /// Whether L1 still has the latest block that anything in `commits` was read for.
    async fn still_has_seen_block(&self) -> Result<bool, BlockFetcherError> {
        let (number, hash) = self.commits.seen_at;
        Ok(!hash.is_zero() && self.has_l1_block(number, hash).await?)
    }

    /// Finds the last event of each batch that commits it, after L1 block `after` up to the one of
    /// `view`. Goes on from
    /// where the last scan ended, also if it failed, unless L1 no longer has the block that it was
    /// for: all blocks before one are the same as long as that one is.
    async fn scan_commits(&mut self, after: U256, view: &L1View) -> Result<(), BlockFetcherError> {
        let is_new = self.commits.seen_at != (view.height, view.anchor);
        if (is_new && !self.still_has_seen_block().await?) || self.commits.scanned_from > after {
            self.commits = Commits::default();
        }
        if self.commits.scanned_to.is_zero() {
            self.commits.scanned_from = after;
            self.commits.scanned_to = after;
        }
        if view.height > self.commits.seen_at.0 {
            self.commits.seen_at = (view.height, view.anchor);
        }
        let end = U256::from(view.height);
        let mut cursor = self.commits.scanned_to;
        while cursor < end {
            let to = min(cursor + self.fetch_block_step, end);
            debug!("Fetching commits from block {} to {to}", cursor + 1);
            let logs = self.eth_client.get_logs(
                cursor + 1,
                to,
                self.on_chain_proposer_address,
                vec![keccak(b"BatchCommitted(uint256,bytes32)")],
            );
            let mut logs = logs.await?;
            logs.sort_by_key(|log| (log.block_number, log.log_index));
            for (log, number) in filter_logs(&logs, 0)? {
                let number = u64::try_from(number).map_err(|_| {
                    BlockFetcherError::WrongBatchCalldata("invalid batch number".into())
                })?;
                self.commits.events.insert(number, log);
            }
            self.commits.scanned_to = to;
            cursor = to;
        }
        Ok(())
    }

    /// Whether L1 has a commitment for batch `n` in `view`, and it is of `batch`.
    async fn has_commitment(
        &self,
        view: &L1View,
        n: u64,
        batch: &CommittedBatch,
    ) -> Result<bool, BlockFetcherError> {
        let commitment = ethrex_l2_sdk::committed_batch_at(
            &self.eth_client,
            self.on_chain_proposer_address,
            n,
            view.anchor,
        )
        .await?;
        Ok(commitment.state_root == batch.state_root
            && Some(commitment.last_block_hash) == batch.last_block_hash())
    }

    async fn has_l1_block(&self, number: u64, hash: H256) -> Result<bool, BlockFetcherError> {
        let block = ethrex_rpc::types::block_identifier::BlockIdentifier::Number(number);
        let block = self.eth_client.get_block_by_number(block, false).await?;
        Ok(block.hash == hash)
    }

    async fn check_l1_block(&self, number: u64, hash: H256) -> Result<(), BlockFetcherError> {
        if !self.has_l1_block(number, hash).await? {
            return Err(BlockFetcherError::RetrievalError(
                "L1 changed during batch lookup".into(),
            ));
        }
        Ok(())
    }

    /// Whether L1 has exactly this batch in `view`. An event of its commit does not say so: the batch
    /// can have been reverted since, or the event can come from an RPC node that is behind or on
    /// another fork.
    async fn is_committed(
        &self,
        view: &L1View,
        batch: &CommittedBatch,
    ) -> Result<bool, BlockFetcherError> {
        let n = u64::try_from(batch.number)
            .map_err(|_| BlockFetcherError::WrongBatchCalldata("invalid batch number".into()))?;
        if n > view.tip {
            return Ok(false);
        }
        let committed = if n < view.verified {
            let last_block = self.commits.proven.get(&n).ok_or_else(|| {
                BlockFetcherError::RetrievalError(format!("batch {n} was not looked up"))
            })?;
            batch.last_block_hash() == Some(*last_block)
        } else {
            self.has_commitment(view, n, batch).await?
        };
        // RPC nodes also answer for blocks that were reorganized away.
        self.check_l1_block(view.height, view.anchor).await?;
        Ok(committed)
    }

    async fn rewind_follower(
        &self,
        previous: u64,
        parent: &ethrex_common::types::BlockHeader,
    ) -> Result<(), BlockFetcherError> {
        let _pause = self.store.pause_inline_merkle_v2_checkpoints().await?;
        self.store.begin_l2_rewind(previous, parent)?;
        let number = parent.number;
        self.store
            .forkchoice_update(vec![], number, parent.hash(), Some(number), Some(number))
            .await?;
        self.rollup_store.revert_to_batch(previous).await?;
        self.store.complete_l2_rewind()?;
        Ok(())
    }

    /// The number of the last batch in the rollup store. The last block known may not be in any
    /// batch yet: it can come from a peer, or from a batch that couldn't be sealed.
    async fn last_sealed_batch(&self) -> Result<u64, BlockFetcherError> {
        let last_sealed_batch = self.rollup_store.get_batch_number().await?;
        last_sealed_batch.ok_or(BlockFetcherError::RetrievalError(
            "There are no batches in the rollup store".to_owned(),
        ))
    }

    /// Processes the BatchCommitted and BatchVerified events of the L1 blocks after the last one
    /// that was processed, up to the current one.
    async fn process_new_l1_blocks(&mut self) -> Result<(), BlockFetcherError> {
        let (tip, anchor, height) =
            ethrex_l2_sdk::committed_batch_tip(&self.eth_client, self.on_chain_proposer_address)
                .await?;
        let verified = ethrex_l2_sdk::verified_batch_at(
            &self.eth_client,
            self.on_chain_proposer_address,
            anchor,
        )
        .await?;
        let view = L1View {
            tip,
            verified,
            anchor,
            height,
        };
        // All of them first: a commit counts only if no later one replaced it.
        self.scan_commits(self.last_l1_block_fetched, &view).await?;
        let commits = self.commits.events.values();
        let mut commits: Vec<_> = commits
            .filter(|log| U256::from(log.block_number) > self.last_l1_block_fetched)
            .cloned()
            .collect();
        commits.sort_by_key(|log| (log.block_number, log.log_index));
        // For `is_committed`, which relies on what this finds in this view.
        let first_missing = self.last_sealed_batch().await?.saturating_add(1);
        if first_missing < verified {
            self.last_block_of_pruned_batch(first_missing, &view)
                .await?;
        }
        let mut commits = commits.into_iter().peekable();
        let last_l1_block_number = U256::from(height);

        while self.last_l1_block_fetched < last_l1_block_number {
            let new_last_l1_fetched_block = min(
                self.last_l1_block_fetched + self.fetch_block_step,
                last_l1_block_number,
            );

            let mut batch_committed_logs = Vec::new();
            while let Some(log) =
                commits.next_if(|log| new_last_l1_fetched_block >= log.block_number.into())
            {
                batch_committed_logs.push(log);
            }
            let batch_verified_logs = self.get_verified_logs(new_last_l1_fetched_block).await?;
            self.process_committed_logs(batch_committed_logs, &view)
                .await?;
            self.process_verified_logs(batch_verified_logs).await?;

            // Only now, for these blocks to be fetched again if anything above fails.
            self.last_l1_block_fetched = new_last_l1_fetched_block;
        }

        Ok(())
    }

    /// Fetches the logs of the BatchVerified events from the L1 blocks after the last one that was
    /// processed, up to `last_block`.
    async fn get_verified_logs(&self, last_block: U256) -> Result<Vec<RpcLog>, BlockFetcherError> {
        let first_block = self.last_l1_block_fetched + 1;
        debug!("Fetching logs from block {first_block} to {last_block}");

        // Fetch logs from the L1 chain for the BatchVerified event.
        let verified_logs = self
            .eth_client
            .get_logs(
                first_block,
                last_block,
                self.on_chain_proposer_address,
                vec![keccak(b"BatchVerified(uint256)")],
            )
            .await?;

        Ok(verified_logs)
    }

    async fn read_commit(
        &self,
        batch_committed_log: &RpcLog,
        batch_number: U256,
    ) -> Result<CommittedBatch, BlockFetcherError> {
        let tx = self
            .eth_client
            .get_transaction_by_hash(batch_committed_log.transaction_hash)
            .await?
            .ok_or(BlockFetcherError::RetrievalError(format!(
                "Failed to get the receipt for transaction {:x}",
                batch_committed_log.transaction_hash
            )))?
            .tx;

        let batch = decode_batch_from_calldata(tx.data())?;
        let state_root = batch_committed_log.log.topics.get(2);
        if (batch.number, Some(&batch.state_root)) != (batch_number, state_root) {
            return Err(BlockFetcherError::WrongBatchCalldata(format!(
                "it has batch {} with state root {:#x}, but batch {batch_number} was committed with {state_root:?}",
                batch.number, batch.state_root
            )));
        }

        Ok(batch)
    }

    async fn read_commit(
        &self,
        batch_committed_log: &RpcLog,
        batch_number: U256,
    ) -> Result<CommittedBatch, BlockFetcherError> {
        let tx = self
            .eth_client
            .get_transaction_by_hash(batch_committed_log.transaction_hash)
            .await?
            .ok_or(BlockFetcherError::RetrievalError(format!(
                "Failed to get the receipt for transaction {:x}",
                batch_committed_log.transaction_hash
            )))?
            .tx;

        let batch = decode_batch_from_calldata(tx.data())?;
        let state_root = batch_committed_log.log.topics.get(2);
        if (batch.number, Some(&batch.state_root)) != (batch_number, state_root) {
            return Err(BlockFetcherError::WrongBatchCalldata(format!(
                "it has batch {} with state root {:#x}, but batch {batch_number} was committed with {state_root:?}",
                batch.number, batch.state_root
            )));
        }

        Ok(batch)
    }

    /// Process the logs from the event `BatchCommitted`.
    /// Gets the committed batches that are missing in the local store from the logs,
    /// and seals the batch in the rollup store. Only takes batches that L1 has in `view`. Any other
    /// one would have to be taken back later, and a node that sealed one refuses the right one until
    /// then.
    async fn process_committed_logs(
        &mut self,
        batch_committed_logs: Vec<RpcLog>,
        view: &L1View,
    ) -> Result<(), BlockFetcherError> {
        let mut missing_batches_logs =
            filter_logs(&batch_committed_logs, self.last_sealed_batch().await?)?;

        missing_batches_logs.sort_by_key(|(_log, batch_number)| *batch_number);

        for (batch_committed_log, batch_number) in missing_batches_logs {
            let commit_tx = batch_committed_log.transaction_hash;
            let batch = self.read_commit(&batch_committed_log, batch_number).await?;
            // Asked without the locks below.
            if !self.is_committed(view, &batch).await? {
                warn!(
                    "Ignored the commit of batch {batch_number} in {commit_tx:#x}: L1 has another one"
                );
                continue;
            }
            // The same batch can have been committed by another transaction on another fork.
            self.check_l1_block(
                batch_committed_log.block_number,
                batch_committed_log.block_hash,
            )
            .await?;

            let Some(_peer_work) = self.sequencer_state.begin_peer_work() else {
                return Err(BlockFetcherError::RetrievalError(
                    "leadership changed during fetch".into(),
                ));
            };
            let _publication = self.store.lock_l2_publication().await?;
            let first_block = batch.blocks.first().map(|block| block.header.number);
            let expected = self.next_block_after_batch_before(batch_number).await?;
            if expected.is_none() {
                // A later log may arrive from a different RPC replica before
                // the previous window's commitment becomes visible.
                self.last_l1_block_fetched = self.deployment_cursor;
            }
            if first_block != expected {
                return Err(BlockFetcherError::WrongBatchCalldata(format!(
                    "batch {batch_number} starts at block {first_block:?}, which isn't the one after the batch before"
                )));
            }

            let previous = u64::try_from(batch_number)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or_else(|| {
                    BlockFetcherError::WrongBatchCalldata("invalid batch number".into())
                })?;
            self.reconcile_committed_branch(previous, &batch.blocks)
                .await?;
            self.store_batch(&batch.blocks).await?;

            self.seal_batch(
                &batch.blocks,
                batch_number,
                batch_committed_log.transaction_hash,
            )
            .await?;
        }
        Ok(())
    }

    /// The number of the first block that the given batch can have, if the one before is sealed.
    async fn next_block_after_batch_before(
        &self,
        batch_number: U256,
    ) -> Result<Option<u64>, BlockFetcherError> {
        let Some(batch_before) = u64::try_from(batch_number)
            .ok()
            .and_then(|number| number.checked_sub(1))
        else {
            return Ok(None);
        };
        let blocks = self
            .rollup_store
            .get_block_numbers_by_batch(batch_before)
            .await?;
        Ok(blocks.and_then(|blocks| blocks.last()?.checked_add(1)))
    }

    /// A node that stays a follower can still have the old leader's uncommitted
    /// branch. Only an authenticated L1 batch may displace it, see
    /// [`Self::is_committed`]. The caller holds the publication lock from parent
    /// validation through sealing this batch.
    async fn reconcile_committed_branch(
        &self,
        previous: u64,
        blocks: &[Block],
    ) -> Result<(), BlockFetcherError> {
        if !self.store.is_inline_merkle_v2() {
            return Ok(());
        }
        let first = blocks.first().ok_or(BlockFetcherError::EmptyBatchError)?;
        let parent_number = first
            .header
            .number
            .checked_sub(1)
            .ok_or(BlockFetcherError::EmptyBatchError)?;
        let parent = self
            .store
            .get_block_header(parent_number)?
            .ok_or_else(|| BlockFetcherError::RetrievalError("missing committed parent".into()))?;
        if parent.hash() != first.header.parent_hash
            || self
                .rollup_store
                .get_last_block_hash_by_batch(previous)
                .await?
                .is_some_and(|hash| hash != parent.hash())
            || self.last_sealed_batch().await? != previous
        {
            return Err(BlockFetcherError::WrongBatchCalldata(
                "batch does not extend the last sealed parent".into(),
            ));
        }
        for block in blocks {
            if let Some(existing) = self
                .store
                .get_canonical_block_hash_sync(block.header.number)?
                && existing != block.hash()
            {
                self.rewind_follower(previous, &parent).await?;
                break;
            }
        }
        Ok(())
    }

    /// Executes the blocks of a batch and makes them canonical, except for the ones that are already:
    /// they can come from a peer, or from the last time if the batch couldn't be sealed.
    async fn store_batch(&self, batch: &[Block]) -> Result<(), BlockFetcherError> {
        let fee_config = self.fee_config()?;
        for block in batch.iter() {
            if self.is_canonical(block).await? {
                continue;
            }
            let mut normalized = block.clone();
            ethrex_common::types::normalize_legacy_withdrawals(
                &normalized.header,
                &mut normalized.body,
            );
            // L1 only has the fee configs of the blocks in blobs, so they are taken to have been
            // produced with the one of this node. If they weren't, and it matters to a block, its
            // execution doesn't lead to what its header has, and this fails.
            let journaled = self.store.l2_journal_enabled();
            let speculative = journaled.then(|| {
                ethrex_storage::speculative_block::SpeculativeBlock::new(
                    &self.store,
                    self.store.inline_merkle_v2_generation(),
                    &normalized.header,
                )
            });
            let payload =
                journaled.then(|| ethrex_rlp::encode::RLPEncode::encode_to_vec(&normalized));
            self.blockchain.add_l2_block(normalized, fee_config)?;

            let block_hash = block.hash();
            // Before the block is canonical, as it isn't added again from then on. The block can't be
            // executed again without it.
            self.rollup_store
                .store_fee_config_by_block(block_hash, fee_config)
                .await?;

            if let (Some(speculative), Some(payload)) = (speculative, payload) {
                self.store.append_l2_journal(&block.header, &payload)?;
                apply_fork_choice(&self.store, block_hash, block_hash, block_hash, None).await?;
                speculative.published();
            }
            info!(
                "Added fetched block {} with hash {block_hash:#x}",
                block.header.number,
            );
        }
        let last_block = batch.last().ok_or(BlockFetcherError::EmptyBatchError)?;
        if self.is_canonical(last_block).await? {
            return Ok(());
        }
        let latest_hash_on_batch = last_block.hash();
        apply_fork_choice(
            &self.store,
            latest_hash_on_batch,
            latest_hash_on_batch,
            latest_hash_on_batch,
            None,
        )
        .await?;

        Ok(())
    }

    async fn is_canonical(&self, block: &Block) -> Result<bool, BlockFetcherError> {
        let canonical_hash = self.store.get_canonical_block_hash(block.header.number);
        Ok(canonical_hash.await? == Some(block.hash()))
    }

    /// The current fee config of this node.
    fn fee_config(&self) -> Result<FeeConfig, BlockFetcherError> {
        let BlockchainType::L2(l2_config) = &self.blockchain.options.r#type else {
            return Err(BlockFetcherError::RetrievalError(
                "The blockchain isn't the one of an L2".to_owned(),
            ));
        };
        let fee_config = l2_config.fee_config.read();
        fee_config
            .map(|fee_config| *fee_config)
            .map_err(|_| BlockFetcherError::RetrievalError("Fee config lock poisoned".to_owned()))
    }

    async fn seal_batch(
        &self,
        batch: &[Block],
        batch_number: U256,
        commit_tx: H256,
    ) -> Result<(), BlockFetcherError> {
        let chain_id = self.store.get_chain_config().chain_id;
        let batch = get_batch(
            &self.store,
            batch,
            batch_number,
            Some(commit_tx),
            BlobsBundle::default(),
            chain_id,
        )
        .await?;

        self.rollup_store.seal_batch(batch).await?;

        info!("Sealed batch {batch_number}.");

        Ok(())
    }

    /// Process the logs from the event `BatchVerified`.
    /// Gets the batch number from the logs and stores the verify transaction hash in the rollup store
    async fn process_verified_logs(
        &self,
        batch_verified_logs: Vec<RpcLog>,
    ) -> Result<(), BlockFetcherError> {
        for batch_verified_log in batch_verified_logs {
            let batch_number = U256::from_big_endian(
                batch_verified_log
                    .log
                    .topics
                    .get(1)
                    .ok_or(BlockFetcherError::RetrievalError(
                        "Failed to get verified batch number from BatchVerified log".to_string(),
                    ))?
                    .as_bytes(),
            );

            let verify_tx_hash = batch_verified_log.transaction_hash;

            let batch_num: u64 = batch_number.try_into().map_err(|_| {
                BlockFetcherError::EthClientError(ethrex_rpc::clients::EthClientError::Custom(
                    "batch_number overflows u64".to_owned(),
                ))
            })?;
            self.rollup_store
                .store_verify_tx_by_batch(batch_num, verify_tx_hash)
                .await?;

            info!("Stored verify transaction hash {verify_tx_hash:#x} for batch {batch_number}");
        }
        Ok(())
    }
}

#[actor(protocol = BlockFetcherProtocol)]
impl BlockFetcher {
    pub async fn spawn(
        cfg: &SequencerConfig,
        store: Store,
        rollup_store: StoreRollup,
        blockchain: Arc<Blockchain>,
        sequencer_state: SequencerState,
    ) -> Result<(), BlockFetcherError> {
        let state = Self::new(cfg, store, rollup_store, blockchain, sequencer_state).await?;
        state.start().await?;
        Ok(())
    }

    #[started]
    async fn started(&mut self, _ctx: &Context<Self>) -> Init<Self> {
        // The first round runs before any other message.
        Init::continue_with(block_fetcher_protocol::Fetch)
    }

    #[send_handler]
    async fn handle_fetch(&mut self, _msg: block_fetcher_protocol::Fetch, ctx: &Context<Self>) {
        if let SequencerStatus::Syncing = self.sequencer_state.status() {
            let _ = self.do_fetch().await.inspect_err(|err| {
                error!("Block Fetcher Error: {err}");
            });
        }
        send_after(
            Duration::from_millis(self.fetch_interval_ms),
            ctx.clone(),
            block_fetcher_protocol::Fetch,
        );
    }
}

/// Given the logs from the event `BatchCommitted`,
/// this function gets the committed batches that are missing in the local store.
/// It does that by comparing if the batch number is greater than the last known batch number.
/// Events of L1 blocks that were reorganized away are left out.
fn filter_logs(
    logs: &[RpcLog],
    last_batch_number_known: u64,
) -> Result<Vec<(RpcLog, U256)>, BlockFetcherError> {
    let mut filtered_logs = Vec::new();

    // Filter missing batches logs
    for batch_committed_log in logs.iter().cloned() {
        let committed_batch_number = U256::from_big_endian(
            batch_committed_log
                .log
                .topics
                .get(1)
                .ok_or(BlockFetcherError::RetrievalError(
                    "Failed to get committed batch number from BatchCommitted log".to_string(),
                ))?
                .as_bytes(),
        );

        if !batch_committed_log.removed && committed_batch_number > last_batch_number_known.into() {
            filtered_logs.push((batch_committed_log, committed_batch_number));
        }
    }

    Ok(filtered_logs)
}

/// What a transaction that commits a batch says about it.
#[derive(Debug)]
struct CommittedBatch {
    number: U256,
    state_root: H256,
    blocks: Vec<Block>,
}

impl CommittedBatch {
    fn last_block_hash(&self) -> Option<H256> {
        self.blocks.last().map(Block::hash)
    }
}

/// Decodes the calldata of [`COMMIT_FUNCTION_SIGNATURE_BASED`]. After the function selector it has,
/// each in a word of 32 bytes:
///
/// 0. the number of the batch
/// 1. its state root
/// 2. the merkle root of its messages to L1
/// 3. the rolling hash of its privileged transactions
/// 4. the hash of its last block
/// 5. how many of its transactions aren't privileged
/// 6. the hash of the commit that the sequencer was built from
/// 7. where the array with its RLP encoded blocks starts
///
/// The contract doesn't look at the blocks, so they can be anything. They are only returned if they
/// are a chain that ends at the block and the state root that the batch is committed with.
fn decode_batch_from_calldata(calldata: &[u8]) -> Result<CommittedBatch, BlockFetcherError> {
    let selector = keccak(COMMIT_FUNCTION_SIGNATURE_BASED);
    let arguments = calldata
        .split_first_chunk::<4>()
        .filter(|(prefix, _)| selector.as_bytes().starts_with(*prefix))
        .map(|(_, arguments)| arguments)
        .ok_or_else(|| wrong_calldata("it isn't a call to commitBatch"))?;

    let number = U256::from_big_endian(read_word(arguments, 0)?.as_bytes());
    let state_root = read_word(arguments, 1)?;
    let last_block_hash = read_word(arguments, 4)?;

    // The array has its length, and then where each block starts, counting from after the length.
    let array = read_from(arguments, read_size(arguments, 7)?)?;
    let blocks_count = read_size(array, 0)?;
    if u64::try_from(blocks_count).map_or(true, |count| count > MAX_BLOCKS_PER_BATCH) {
        return Err(wrong_calldata("the batch has too many blocks"));
    }
    let encoded_blocks = read_from(array, 32)?;

    let mut blocks = Vec::new();
    // Each block takes its own part of the calldata. Otherwise a few bytes could have lots of them.
    let mut bytes_left = calldata.len();
    for index in 0..blocks_count {
        let encoded_block = read_from(encoded_blocks, read_size(encoded_blocks, index)?)?;
        let length = read_size(encoded_block, 0)?;
        bytes_left = bytes_left
            .checked_sub(length)
            .ok_or_else(|| wrong_calldata("its blocks overlap"))?;
        let encoded_block = read_from(encoded_block, 32)?
            .get(..length)
            .ok_or_else(|| wrong_calldata("it ends before a block does"))?;
        let block = Block::decode(encoded_block)?;
        if blocks
            .last()
            .is_some_and(|parent: &Block| parent.hash() != block.header.parent_hash)
        {
            return Err(wrong_calldata("its blocks aren't a chain"));
        }
        blocks.push(block);
    }

    let last_header = &blocks
        .last()
        .ok_or(BlockFetcherError::EmptyBatchError)?
        .header;
    if (last_header.hash(), last_header.state_root) != (last_block_hash, state_root) {
        return Err(wrong_calldata(&format!(
            "its last block is {:#x} with state root {:#x}, but it commits {last_block_hash:#x} with {state_root:#x}",
            last_header.hash(),
            last_header.state_root
        )));
    }

    Ok(CommittedBatch {
        number,
        state_root,
        blocks,
    })
}

fn wrong_calldata(reason: &str) -> BlockFetcherError {
    BlockFetcherError::WrongBatchCalldata(reason.to_owned())
}

/// The data from `start` on.
fn read_from(data: &[u8], start: usize) -> Result<&[u8], BlockFetcherError> {
    data.get(start..)
        .ok_or_else(|| wrong_calldata("something starts after its end"))
}

/// The word of 32 bytes with this index.
fn read_word(data: &[u8], index: usize) -> Result<H256, BlockFetcherError> {
    index
        .checked_mul(32)
        .and_then(|start| data.get(start..)?.first_chunk::<32>())
        .map(|word| H256(*word))
        .ok_or_else(|| wrong_calldata("it ends before a word does"))
}

/// The word with this index, as a length or an offset.
fn read_size(data: &[u8], index: usize) -> Result<usize, BlockFetcherError> {
    U256::from_big_endian(read_word(data, index)?.as_bytes())
        .try_into()
        .map_err(|_| wrong_calldata("a length or an offset overflows usize"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sequencer::l1_committer::tests::{Harness, harness};
    use ethrex_blockchain::{BlockchainOptions, L2Config};
    use ethrex_common::types::{EIP1559Transaction, Fork, Transaction, TxKind, batch::Batch};
    use ethrex_l2_rpc::signer::Signable;
    use ethrex_l2_sdk::calldata::encode_calldata;
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_rpc::types::transaction::RpcTransaction;
    use ethrex_storage::EngineType;
    use serde_json::{Value as JsonValue, json};
    use std::sync::Mutex;

    const PROPOSER: Address = Address::repeat_byte(0xc0);

    /// Some batches, the calldata that commits each one, and the blocks they have.
    async fn committed_batches(
        h: &mut Harness,
        sizes: &[u64],
    ) -> Vec<(Batch, Vec<u8>, Vec<Block>)> {
        let mut batches = Vec::new();
        let mut first_block = 1;
        for (number, size) in (1..).zip(sizes) {
            h.build_blocks(*size).await;
            let last_block = first_block + size - 1;
            let batch = h.batch(number, first_block, last_block);
            let calldata = h.based_calldata(&batch).await;
            let mut blocks = Vec::new();
            for number in first_block..=last_block {
                let block = h.store().get_block_by_number(number).await;
                blocks.push(block.unwrap().unwrap());
            }
            batches.push((batch, calldata, blocks));
            first_block = last_block + 1;
        }
        batches
    }

    fn set_word(calldata: &mut [u8], index: usize, word: U256) {
        let start = 4 + index * 32;
        let old = calldata.get_mut(start..start + 32).unwrap();
        old.copy_from_slice(&word.to_big_endian());
    }

    fn word(calldata: &[u8], index: usize) -> U256 {
        U256::from_big_endian(calldata.get(4 + index * 32..).unwrap().get(..32).unwrap())
    }

    /// It is encoded by the committer.
    #[tokio::test]
    async fn the_calldata_of_the_committer_is_decoded() {
        let mut h = harness().await;
        for (batch, calldata, blocks) in committed_batches(&mut h, &[1, 3]).await {
            let decoded = decode_batch_from_calldata(&calldata).unwrap();

            assert_eq!(decoded.number, batch.number.into());
            assert_eq!(decoded.state_root, batch.state_root);
            assert_eq!(decoded.blocks, blocks);
        }
    }

    #[tokio::test]
    async fn malformed_calldata_is_an_error() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[2]).await;
        let (_, calldata, blocks) = batches.first().unwrap();

        // What is after the last block, up to a whole word, isn't needed.
        let last_block = blocks.last().unwrap().encode_to_vec();
        let end = calldata
            .windows(last_block.len())
            .rposition(|part| part == last_block)
            .unwrap()
            + last_block.len();
        assert!(calldata.len() - end < 32);
        for length in 0..end {
            let result = decode_batch_from_calldata(calldata.get(..length).unwrap());
            assert!(result.is_err(), "the first {length} bytes");
        }

        // Where the array is, its length, where each block is, and the length of the first one.
        assert_eq!(word(calldata, 7), 256.into());
        assert_eq!(word(calldata, 8), 2.into());
        let first_block = 9 + usize::try_from(word(calldata, 9)).unwrap() / 32;
        for index in [7, 8, 9, 10, first_block] {
            for wrong in [
                U256::zero(),
                word(calldata, index) + 1,
                u32::MAX.into(),
                (u64::MAX - 31).into(),
                u64::MAX.into(),
                U256::MAX,
            ] {
                let mut calldata = calldata.clone();
                set_word(&mut calldata, index, wrong);
                let result = decode_batch_from_calldata(&calldata);
                assert!(result.is_err(), "word {index} is {wrong}");
            }
        }

        // The state root and the last block hash aren't the ones of the last block.
        for index in [1, 4] {
            let mut calldata = calldata.clone();
            set_word(&mut calldata, index, U256::one());
            assert!(decode_batch_from_calldata(&calldata).is_err());
        }

        // Another function.
        let mut calldata = calldata.clone();
        *calldata.first_mut().unwrap() ^= 1;
        assert!(decode_batch_from_calldata(&calldata).is_err());
    }

    /// With all of them in the same place, the size of the calldata wouldn't limit what they take.
    #[tokio::test]
    async fn blocks_that_overlap_are_an_error() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1]).await;
        let (batch, calldata, blocks) = batches.first().unwrap();
        let block = blocks.first().unwrap().encode_to_vec();
        let with_copies = |copies: usize| {
            let mut words: Vec<U256> = (0..7).map(|index| word(calldata, index)).collect();
            words.extend([U256::from(256), U256::from(copies)]);
            words.extend(vec![U256::from(copies * 32); copies]);
            words.push(block.len().into());
            let mut encoded = calldata.get(..4).unwrap().to_vec();
            encoded.extend(words.iter().flat_map(|word| word.to_big_endian()));
            encoded.extend(&block);
            decode_batch_from_calldata(&encoded)
        };

        assert_eq!(with_copies(1).unwrap().number, batch.number.into());
        let error = with_copies(10).unwrap_err();
        assert!(error.to_string().contains("overlap"), "{error}");
    }

    /// An L1 node with a transaction in each block that commits a batch, from block 1 on.
    #[derive(Default)]
    struct L1 {
        genesis: H256,
        verified: u64,
        transactions: Vec<(Transaction, H256)>,
        /// The transactions from this one on can't be read.
        unavailable_from: Option<usize>,
        /// The first block of each request for the logs of the committed batches.
        logs_read_from: Vec<u64>,
        /// Events, in L1 block 1, of commits that L1 does not have: the batch, its transaction and
        /// state root, and whether the RPC node says that they were removed.
        stale: Vec<(u64, Transaction, H256, bool)>,
        /// The latest block is reorganized away as soon as it was read.
        reorged: bool,
        /// Every so many requests one fails, and how many there were.
        fails_every: Option<usize>,
        requests: usize,
        /// Its blocks have other hashes in each fork.
        fork: u64,
        /// The RPC node leaves out the event of this commit.
        omitted: Option<u64>,
    }

    fn l1_block(number: u64) -> ethrex_rpc::types::block::RpcBlock {
        l1_block_of(number, 0)
    }

    fn l1_block_of(number: u64, fork: u64) -> ethrex_rpc::types::block::RpcBlock {
        let header = ethrex_common::types::BlockHeader {
            number,
            gas_used: fork,
            ..Default::default()
        };
        let hash = header.hash();
        let body = ethrex_common::types::BlockBody::empty();
        ethrex_rpc::types::block::RpcBlock::build(header, body, hash, false).unwrap()
    }

    /// `calldata` for a batch with only `block` instead.
    fn calldata_with_block(calldata: &[u8], block: &Block) -> Vec<u8> {
        let mut words: Vec<U256> = (0..7).map(|index| word(calldata, index)).collect();
        *words.get_mut(4).unwrap() = U256::from_big_endian(block.hash().as_bytes());
        let block = block.encode_to_vec();
        words.extend([256, 1, 32, block.len()].map(U256::from));
        let mut encoded = calldata.get(..4).unwrap().to_vec();
        encoded.extend(words.iter().flat_map(|word| word.to_big_endian()));
        encoded.extend(&block);
        encoded
    }

    impl L1 {
        fn answer(&mut self, request: &JsonValue) -> Result<JsonValue, &'static str> {
            self.requests += 1;
            if self
                .fails_every
                .is_some_and(|n| self.requests.is_multiple_of(n))
            {
                return Err("busy");
            }
            let param = |pointer: &str| request.pointer(pointer).unwrap().as_str().unwrap();
            let number = |pointer: &str| {
                let number = param(pointer).trim_start_matches("0x");
                u64::from_str_radix(number, 16).unwrap()
            };
            let hash = |tx: &Transaction| tx.hash(&ethrex_common::NativeCrypto);
            let count = u64::try_from(self.transactions.len()).unwrap();
            Ok(
                match request.pointer("/method").unwrap().as_str().unwrap() {
                    "eth_blockNumber" => json!(format!("{count:#x}")),
                    "eth_getBlockByNumber" => json!(match param("/params/0") {
                        "latest" => l1_block_of(count, self.fork),
                        _ if self.reorged => l1_block(count + 1_000),
                        _ => l1_block_of(number("/params/0"), self.fork),
                    }),
                    "eth_call" => {
                        let data = param("/params/0/input");
                        if data
                            == format!(
                                "0x{}",
                                hex::encode(encode_calldata("lastCommittedBatch()", &[]).unwrap())
                            )
                        {
                            json!(H256::from_low_u64_be(count))
                        } else {
                            if data
                                == format!(
                                    "0x{}",
                                    hex::encode(
                                        encode_calldata("lastVerifiedBatch()", &[]).unwrap()
                                    )
                                )
                            {
                                return Ok(json!(H256::from_low_u64_be(self.verified)));
                            }
                            let n = usize::from_str_radix(data.get(10..).unwrap(), 16).unwrap();
                            let mut words = [H256::zero(); 7];
                            if n == 0 && self.verified == 0 {
                                words[0] = self.genesis;
                            } else if n > 0 && u64::try_from(n).unwrap() >= self.verified {
                                let tx = &self.transactions.get(n - 1).unwrap().0;
                                let batch = decode_batch_from_calldata(tx.data()).unwrap();
                                words[0] = batch.state_root;
                                words[4] = batch.blocks.last().unwrap().hash();
                            }
                            json!(format!(
                                "0x{}",
                                words.iter().map(hex::encode).collect::<String>()
                            ))
                        }
                    }
                    "eth_getLogs" => {
                        assert_eq!(param("/params/0/address"), format!("{PROPOSER:#x}"));
                        let event = keccak(b"BatchCommitted(uint256,bytes32)");
                        if param("/params/0/topics/0") != format!("{event:#x}") {
                            return Ok(json!([]));
                        }
                        let blocks = number("/params/0/fromBlock")..=number("/params/0/toBlock");
                        self.logs_read_from.push(*blocks.start());
                        let stale = self.stale.iter();
                        let stale =
                            stale.map(|(batch, tx, root, gone)| (1, *batch, tx, root, *gone));
                        let logs = (1..).zip(&self.transactions);
                        let logs = logs
                            .filter(|(number, _)| self.omitted != Some(*number))
                            .map(|(number, (tx, root))| (number, number, tx, root, false));
                        let batch = request.pointer("/params/0/topics/1").cloned();
                        let logs = stale.chain(logs).filter(|(number, of, ..)| {
                            let asked = batch.as_ref().and_then(JsonValue::as_str);
                            let of = format!("{:#x}", H256::from_low_u64_be(*of));
                            blocks.contains(number) && asked.is_none_or(|asked| asked == of)
                        });
                        logs.zip(0..)
                            .map(|((number, batch, tx, state_root, removed), index)| {
                                json!({
                                    "address": PROPOSER,
                                    "topics": [event, H256::from_low_u64_be(batch), state_root],
                                    "data": "0x",
                                    "logIndex": format!("{index:#x}"),
                                    "removed": removed,
                                    "transactionHash": hash(tx),
                                    "transactionIndex": "0x0",
                                    "blockHash": l1_block_of(number, self.fork).hash,
                                    "blockNumber": format!("{number:#x}"),
                                })
                            })
                            .collect()
                    }
                    "eth_getTransactionByHash" => {
                        let is_asked = |(tx, _): &(Transaction, H256)| {
                            format!("{:#x}", hash(tx)) == param("/params/0")
                        };
                        let mut stale = self.stale.iter().map(|e| (e.1.clone(), e.2));
                        if let Some((tx, _)) = stale.find(|stale| is_asked(stale)) {
                            return Ok(json!(
                                RpcTransaction::build(tx, Some(1), None, Some(0)).unwrap()
                            ));
                        }
                        let index = self.transactions.iter().position(is_asked).unwrap();
                        if self.unavailable_from.is_some_and(|first| index >= first) {
                            return Err("unavailable");
                        }
                        let (tx, _) = self.transactions.get(index).unwrap().clone();
                        json!(RpcTransaction::build(tx, Some(1), None, Some(0)).unwrap())
                    }
                    method => unreachable!("unexpected request: {method}"),
                },
            )
        }

        async fn commit(&mut self, h: &Harness, calldata: Vec<u8>, state_root: H256) {
            let nonce = u64::try_from(self.transactions.len()).unwrap();
            let transaction = commit_transaction(h, nonce, calldata).await;
            self.transactions.push((transaction, state_root));
        }
    }

    async fn commit_transaction(h: &Harness, nonce: u64, calldata: Vec<u8>) -> Transaction {
        let mut transaction = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            to: TxKind::Call(PROPOSER),
            data: calldata.into(),
            ..Default::default()
        });
        transaction.sign_inplace(&h.signer).await.unwrap();
        transaction
    }

    async fn start(l1: Arc<Mutex<L1>>) -> EthClient {
        let answer = move |body: String| async move {
            let request: JsonValue = serde_json::from_str(&body).unwrap();
            let id = request.get("id");
            match l1.lock().unwrap().answer(&request) {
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
        EthClient::new(url.parse().unwrap()).unwrap()
    }

    /// A node with only the genesis block of `h`.
    async fn new_node(h: &Harness, l1: Arc<Mutex<L1>>, fee_config: FeeConfig) -> BlockFetcher {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(h.genesis().clone()).await.unwrap();
        let rollup_store = StoreRollup::default();
        rollup_store.init().await.unwrap();
        let options = BlockchainOptions {
            r#type: BlockchainType::L2(L2Config {
                fee_config: Arc::new(fee_config.into()),
            }),
            ..Default::default()
        };
        BlockFetcher {
            eth_client: start(l1).await,
            on_chain_proposer_address: PROPOSER,
            blockchain: Arc::new(Blockchain::new(store.clone(), options)),
            store,
            rollup_store,
            sequencer_state: SequencerStatus::Syncing.into(),
            fetch_interval_ms: 0,
            deployment_cursor: U256::zero(),
            last_l1_block_fetched: U256::zero(),
            fetch_block_step: 2.into(),
            commits: Commits::default(),
        }
    }

    async fn assert_has(node: &BlockFetcher, batches: &[(Batch, Vec<u8>, Vec<Block>)]) {
        let last_batch = u64::try_from(batches.len()).unwrap();
        assert_eq!(node.last_sealed_batch().await.unwrap(), last_batch);
        for (batch, _, blocks) in batches {
            let sealed = node.rollup_store.get_batch(batch.number, Fork::Osaka).await;
            let sealed = sealed.unwrap().unwrap();
            assert_eq!(sealed.first_block, batch.first_block);
            assert_eq!(sealed.last_block, batch.last_block);
            assert_eq!(sealed.last_block_hash, batch.last_block_hash);
            assert_eq!(sealed.state_root, batch.state_root);
            for block in blocks {
                assert!(node.is_canonical(block).await.unwrap());
                // Without it the block can't be executed again, as nodes do when they start.
                let fee_config = node.rollup_store.get_fee_config_by_block(block.hash());
                assert!(fee_config.await.unwrap().is_some());
            }
        }
    }

    async fn l1_with(h: &Harness, batches: &[(Batch, Vec<u8>, Vec<Block>)]) -> Arc<Mutex<L1>> {
        let mut l1 = L1 {
            genesis: h.header(0).state_root,
            ..Default::default()
        };
        for (batch, calldata, _) in batches {
            l1.commit(h, calldata.clone(), batch.state_root).await;
        }
        Arc::new(Mutex::new(l1))
    }

    /// The batches of the L1 blocks that failed are not the ones of the next blocks.
    #[tokio::test]
    async fn batches_that_could_not_be_fetched_are_fetched_later() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[2, 1, 2, 1, 1]).await;
        let l1 = l1_with(&h, &batches).await;
        let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;

        for (unavailable_from, sealed, last_l1_block_fetched) in
            [(0, 0, 0), (1, 1, 0), (2, 2, 2), (3, 3, 2), (4, 4, 4)]
        {
            l1.lock().unwrap().unavailable_from = Some(unavailable_from);
            node.do_fetch().await.unwrap_err();
            assert_has(&node, batches.get(..sealed).unwrap()).await;
            assert_eq!(node.last_l1_block_fetched, last_l1_block_fetched.into());
        }

        l1.lock().unwrap().unavailable_from = None;
        node.do_fetch().await.unwrap();
        assert_has(&node, &batches).await;
        assert_eq!(node.last_l1_block_fetched, 5.into());
        let logs_read_from = l1.lock().unwrap().logs_read_from.clone();
        // Each once, before the first batch is processed.
        assert_eq!(logs_read_from, [1, 3, 5]);
    }

    #[tokio::test]
    async fn retry_finds_a_commit_behind_the_scan_cursor() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1]).await;
        // Either the scan is empty, or the second commit is visible first.
        for count in [1, 2] {
            let batches = batches.get(..count).unwrap();
            let l1 = l1_with(&h, batches).await;
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            node.last_l1_block_fetched = 1.into();
            assert!(node.do_fetch().await.is_err());
            assert_eq!(node.last_l1_block_fetched, node.deployment_cursor);
            node.do_fetch().await.unwrap();
            assert_has(&node, batches).await;
        }
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn fresh_and_lagging_followers_catch_up_after_verification_prunes_parents() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1, 1]).await;
        for (already_sealed, journaled) in [(0, true), (1, true), (1, false)] {
            let l1 = l1_with(&h, &batches).await;
            l1.lock().unwrap().verified = 3;
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            if journaled {
                store
                    .attach_l2_journal(&dir.path().join("ethrexdb.journal"), true)
                    .unwrap();
            }
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store;
            if already_sealed == 1 {
                let first = &batches.first().unwrap().2;
                node.store_batch(first).await.unwrap();
                node.seal_batch(first, 1.into(), H256::zero())
                    .await
                    .unwrap();
                node.last_l1_block_fetched = 1.into();
            }
            node.do_fetch().await.unwrap();
            assert_has(&node, &batches).await;
            node.store.shutdown().await.unwrap();
        }
    }

    /// An event of a commit that L1 does not have, from before a revert or from another fork, must
    /// neither make a follower throw away blocks that no batch has yet, nor be sealed.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn a_commit_that_l1_does_not_have_replaces_no_blocks() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1, 1]).await;
        let (batch, calldata, blocks) = batches.first().unwrap();
        let mut other = blocks.first().unwrap().clone();
        other.header.extra_data = b"reverted".to_vec().into();
        other.header.hash = Default::default();
        let calldata = calldata_with_block(calldata, &other);
        let stale = commit_transaction(&h, 100, calldata).await;
        // The commitment of batch 1 is there, or was deleted when batch 2 was verified.
        let cases = [(0, false), (0, true), (2, false), (2, true)];
        for ((verified, removed), known) in cases.into_iter().flat_map(|c| [(c, true), (c, false)])
        {
            let l1 = l1_with(&h, &batches).await;
            {
                let mut l1 = l1.lock().unwrap();
                l1.verified = verified;
                l1.stale = vec![(1, stale.clone(), batch.state_root, removed)];
            }
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store;
            if known {
                node.store_batch(blocks).await.unwrap();
            }

            node.do_fetch().await.unwrap();

            assert_has(&node, &batches).await;
            node.store.shutdown().await.unwrap();
        }
    }

    /// RPC nodes answer for a block of L1 also after it was reorganized away.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn an_l1_block_that_was_reorganized_away_rewinds_nothing() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1]).await;
        let mut own = batches.first().unwrap().2.first().unwrap().clone();
        own.header.extra_data = b"own".to_vec().into();
        own.header.hash = Default::default();
        for sealed in [false, true] {
            let l1 = l1_with(&h, &batches).await;
            l1.lock().unwrap().reorged = true;
            let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store;
            let blocks = std::slice::from_ref(&own);
            node.store_batch(blocks).await.unwrap();
            if sealed {
                let sealing = node.seal_batch(blocks, 1.into(), H256::zero());
                sealing.await.unwrap();
            }

            let error = node.do_fetch().await.unwrap_err();
            assert!(error.to_string().contains("L1 changed"), "{error}");
            assert!(node.is_canonical(&own).await.unwrap());
            assert_eq!(node.last_sealed_batch().await.unwrap(), u64::from(sealed));

            l1.lock().unwrap().reorged = false;
            node.do_fetch().await.unwrap();
            assert_has(&node, &batches).await;
            node.store.shutdown().await.unwrap();
        }
    }

    /// The commitment of batch 1 is deleted, and the RPC node only gives the event of a commit of it
    /// that was reverted.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn a_reverted_commit_is_not_taken_if_the_event_of_the_last_one_is_missing() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1, 1]).await;
        let (batch, calldata, blocks) = batches.first().unwrap();
        let mut other = blocks.first().unwrap().clone();
        other.header.extra_data = b"reverted".to_vec().into();
        other.header.hash = Default::default();
        let calldata = calldata_with_block(calldata, &other);
        let stale = commit_transaction(&h, 100, calldata).await;
        // Also while the commitment is still there.
        for verified in [0, 2, 3] {
            let l1 = l1_with(&h, &batches).await;
            {
                let mut l1 = l1.lock().unwrap();
                l1.verified = verified;
                l1.stale = vec![(1, stale.clone(), batch.state_root, false)];
                l1.omitted = Some(1);
            }
            let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store;
            node.store_batch(blocks).await.unwrap();

            for _ in 0..2 {
                node.do_fetch().await.unwrap_err();
                assert!(node.is_canonical(blocks.first().unwrap()).await.unwrap());
                assert_eq!(node.last_sealed_batch().await.unwrap(), 0);
            }

            l1.lock().unwrap().omitted = None;
            node.do_fetch().await.unwrap();
            assert_has(&node, &batches).await;
            node.store.shutdown().await.unwrap();
        }
    }

    /// L1 split the same blocks into other batches after a reorganization. The blocks at the end of
    /// the last ones are the same, so they don't tell.
    #[tokio::test]
    async fn pruned_batches_split_in_another_way_are_read_again() {
        let mut h = harness().await;
        h.build_blocks(4).await;
        let mut forks = Vec::new();
        for ranges in [[(1, 1), (2, 3), (4, 4)], [(1, 2), (3, 3), (4, 4)]] {
            let mut l1 = L1 {
                genesis: h.header(0).state_root,
                verified: 3,
                ..Default::default()
            };
            for (number, (first, last)) in (1..).zip(ranges) {
                let batch = h.batch(number, first, last);
                let calldata = h.based_calldata(&batch).await;
                l1.commit(&h, calldata, batch.state_root).await;
            }
            forks.push(l1);
        }
        let new = forks.pop().unwrap();
        let l1 = Arc::new(Mutex::new(forks.pop().unwrap()));
        let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;
        let view = |fork| L1View {
            tip: 3,
            verified: 3,
            anchor: l1_block_of(3, fork).hash,
            height: 3,
        };
        let found = node.last_block_of_pruned_batch(1, &view(0)).await;
        assert_eq!(found.unwrap(), h.header(1).hash());
        let batch = |number, last| CommittedBatch {
            number: U256::from(number),
            state_root: H256::zero(),
            blocks: vec![Block::new(h.header(last), Default::default())],
        };
        assert!(!node.is_committed(&view(0), &batch(1, 2)).await.unwrap());

        *l1.lock().unwrap() = L1 { fork: 1, ..new };
        let found = node.last_block_of_pruned_batch(1, &view(1)).await;
        assert_eq!(found.unwrap(), h.header(2).hash());
        assert!(node.is_committed(&view(1), &batch(1, 2)).await.unwrap());
    }

    /// A node that is far behind has to read more batches, and more logs, than there are requests
    /// between two failures. Also if some of the batches were only verified later.
    #[tokio::test]
    async fn a_walk_that_is_interrupted_goes_on_from_there() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1; 40]).await;
        for (known, step) in [(0, 100), (0, 1), (10, 100), (10, 1)] {
            let l1 = l1_with(&h, &batches).await;
            let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;
            node.fetch_block_step = step.into();
            if known > 0 {
                l1.lock().unwrap().verified = known;
                let view = L1View {
                    tip: 40,
                    verified: known,
                    anchor: l1_block(40).hash,
                    height: 40,
                };
                node.last_block_of_pruned_batch(1, &view).await.unwrap();
                // This L1 says something else in the same block from here on.
                node.commits.proven_at = H256::zero();
            }
            l1.lock().unwrap().verified = 40;
            l1.lock().unwrap().fails_every = Some(20);
            let mut failed = 0;
            while let Err(error) = node.do_fetch().await {
                assert!(
                    matches!(error, BlockFetcherError::EthClientError(_)),
                    "{error}"
                );
                failed += 1;
                assert!(failed < 40, "it makes no progress");
            }
            assert!(failed > 2);
            assert_has(&node, &batches).await;
        }
    }

    /// It was on the way back when a request failed, and that was for another fork of L1.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn a_way_back_for_another_fork_drops_no_batches() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1; 5]).await;
        // How many of its first batches L1 has.
        for common in [5, 4, 3, 2] {
            let l1 = l1_with(&h, &batches).await;
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store;
            let mut parent_hash = h.header(0).hash();
            for (number, (_, _, blocks)) in (1_u64..).zip(&batches) {
                let mut own = blocks.first().unwrap().clone();
                if number > common {
                    own.header.extra_data = b"own".to_vec().into();
                    own.header.parent_hash = parent_hash;
                    own.header.hash = Default::default();
                }
                parent_hash = own.hash();
                let own = [own];
                node.store_batch(&own).await.unwrap();
                let sealing = node.seal_batch(&own, number.into(), H256::zero());
                sealing.await.unwrap();
            }
            node.commits.replaced = Some((5, 1));

            node.do_fetch().await.unwrap();

            assert_has(&node, &batches).await;
            for (batch, _, _) in &batches {
                let sealed = node.rollup_store.get_batch(batch.number, Fork::Osaka);
                let commit_tx = sealed.await.unwrap().unwrap().commit_tx;
                let was_kept = commit_tx == Some(H256::zero());
                assert_eq!(
                    was_kept,
                    batch.number <= common,
                    "{common}: {}",
                    batch.number
                );
            }
            node.store.shutdown().await.unwrap();
        }
    }

    /// Also a node that has sealed many batches that L1 replaced gets to the last common one.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn an_interrupted_way_back_to_the_common_batch_goes_on_from_there() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1; 20]).await;
        // The verified ones have no commitments any more.
        for verified in [0, 20] {
            let l1 = l1_with(&h, &batches).await;
            l1.lock().unwrap().verified = verified;
            let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;
            node.fetch_block_step = 100.into();
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store;
            let mut parent_hash = h.header(0).hash();
            for (number, (_, _, blocks)) in (1_u64..).zip(&batches) {
                let mut own = blocks.first().unwrap().clone();
                own.header.extra_data = b"own".to_vec().into();
                own.header.parent_hash = parent_hash;
                own.header.hash = Default::default();
                parent_hash = own.hash();
                node.store_batch(std::slice::from_ref(&own)).await.unwrap();
                let own = [own];
                let sealing = node.seal_batch(&own, number.into(), H256::zero());
                sealing.await.unwrap();
            }

            l1.lock().unwrap().fails_every = Some(20);
            let mut failed = 0;
            while let Err(error) = node.do_fetch().await {
                assert!(
                    matches!(error, BlockFetcherError::EthClientError(_)),
                    "{error}"
                );
                failed += 1;
                assert!(failed < 40, "it makes no progress");
            }
            assert!(failed > 2);
            assert_has(&node, &batches).await;
            // Nothing stays in memory for a node that is up to date.
            assert!(node.commits.events.is_empty() && node.commits.read.is_empty());
            node.store.shutdown().await.unwrap();
        }
    }

    /// Requests can be answered by different RPC nodes. What was read while one of them was on another
    /// fork must not stop the node once they agree.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn pruned_batches_read_from_two_forks_are_read_again() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[2, 1, 1, 1]).await;
        let l1 = l1_with(&h, &batches).await;
        l1.lock().unwrap().verified = 4;
        let mut node = new_node(&h, l1, FeeConfig::default()).await;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(h.genesis().clone()).await.unwrap();
        node.blockchain = Arc::new(Blockchain::new(
            store.clone(),
            node.blockchain.options.clone(),
        ));
        node.store = store;
        // The other fork had only the first of these two blocks in batch 1, and the second in batch 2.
        let first = batches.first().unwrap().2.get(..1).unwrap();
        node.store_batch(first).await.unwrap();
        let sealing = node.seal_batch(first, 1.into(), H256::zero());
        sealing.await.unwrap();
        let view = L1View {
            tip: 4,
            verified: 4,
            anchor: l1_block(4).hash,
            height: 4,
        };
        node.last_block_of_pruned_batch(0, &view).await.unwrap();
        node.commits.proven_at = H256::zero();
        let hash = |number| h.header(number).hash();
        for (batch, parent) in [(1, hash(0)), (2, hash(1))] {
            node.commits.read.get_mut(&batch).unwrap().parent = parent;
        }
        node.commits.read.get_mut(&1).unwrap().last_block = hash(1);

        node.do_fetch().await.unwrap_err();
        node.do_fetch().await.unwrap();
        assert_has(&node, &batches).await;
        node.store.shutdown().await.unwrap();
    }

    /// Batches below the last verified one are found from it, each of them once.
    #[tokio::test]
    async fn pruned_batches_are_bound_by_the_last_verified_one() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 2, 1, 1]).await;
        let last_block = |n: usize| batches[n - 1].2.last().unwrap().hash();
        let l1 = l1_with(&h, &batches).await;
        let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;
        let view = |verified| L1View {
            tip: 4,
            verified,
            anchor: l1_block(4).hash,
            height: 4,
        };
        l1.lock().unwrap().verified = 3;
        let found = node.last_block_of_pruned_batch(1, &view(3)).await;
        assert_eq!(found.unwrap(), last_block(1));
        let found = node.last_block_of_pruned_batch(0, &view(3)).await;
        assert_eq!(found.unwrap(), h.header(0).hash());

        // Only the new one is read for the next. This L1 says it in the same block.
        node.commits.proven_at = H256::zero();
        l1.lock().unwrap().verified = 4;
        l1.lock().unwrap().unavailable_from = Some(0);
        node.last_block_of_pruned_batch(1, &view(4))
            .await
            .unwrap_err();
        l1.lock().unwrap().unavailable_from = None;
        node.last_block_of_pruned_batch(3, &view(4)).await.unwrap();
        l1.lock().unwrap().unavailable_from = Some(0);
        for (n, hash) in [(3, last_block(3)), (1, last_block(1))] {
            let found = node.last_block_of_pruned_batch(n, &view(4)).await;
            assert_eq!(found.unwrap(), hash);
        }
        node.last_block_of_pruned_batch(4, &view(4))
            .await
            .unwrap_err();
        node.commits = Commits::default();
        l1.lock().unwrap().unavailable_from = None;
        l1.lock().unwrap().omitted = Some(2);
        node.last_block_of_pruned_batch(1, &view(4))
            .await
            .unwrap_err();
    }

    /// The parent of a verified batch's successor is only right in its last commit.
    #[tokio::test]
    async fn the_successor_of_a_batch_is_the_one_committed_last() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1]).await;
        let (batch, calldata, blocks) = batches.last().unwrap();
        let mut other = blocks.first().unwrap().clone();
        other.header.parent_hash = H256::repeat_byte(7);
        other.header.hash = Default::default();
        let calldata = calldata_with_block(calldata, &other);
        let stale = commit_transaction(&h, 100, calldata).await;
        let l1 = l1_with(&h, &batches).await;
        l1.lock().unwrap().stale = vec![(2, stale, batch.state_root, false)];
        l1.lock().unwrap().verified = 2;
        let mut node = new_node(&h, l1, FeeConfig::default()).await;
        let view = L1View {
            tip: 2,
            verified: 2,
            anchor: l1_block(2).hash,
            height: 2,
        };
        let last_block = node.last_block_of_pruned_batch(1, &view).await.unwrap();
        assert_eq!(last_block, blocks.first().unwrap().header.parent_hash);
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn fetched_batch_keeps_the_journal_contiguous_for_the_next_leader() {
        for (committed, journaled) in [(1, true), (2, true), (2, false)] {
            let mut h = harness().await;
            let batches = committed_batches(&mut h, &[3, 1, 1]).await;
            let l1 = l1_with(&h, batches.get(..committed).unwrap()).await;
            l1.lock().unwrap().verified = u64::try_from(committed).unwrap();
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let journal = dir.path().join("ethrexdb.journal");
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            if journaled {
                store.attach_l2_journal(&journal, true).unwrap();
            }
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store.clone();
            let first = &batches.first().unwrap().2;
            // Two uncommitted peer blocks. The next L1 batch replaces the second
            // while this node remains a follower throughout the branch change.
            let mut peer = first.get(..2).unwrap().to_vec();
            let conflicting = &mut peer.last_mut().unwrap().header;
            conflicting.extra_data = b"old leader".to_vec().into();
            conflicting.hash = Default::default();
            node.store_batch(&peer).await.unwrap();
            assert_ne!(
                store.get_canonical_block_hash_sync(2).unwrap(),
                Some(h.header(2).hash())
            );
            let old = peer.last().unwrap();
            node.rollup_store
                .seal_batch(Batch {
                    number: 1,
                    first_block: 1,
                    last_block: 2,
                    last_block_hash: None,
                    state_root: old.header.state_root,
                    ..Default::default()
                })
                .await
                .unwrap();
            node.last_l1_block_fetched = 1.into();
            node.do_fetch().await.unwrap();
            assert_has(&node, batches.get(..committed).unwrap()).await;
            node.store_batch(first).await.unwrap();
            let next = batches.get(committed).unwrap().2.last().unwrap();
            node.blockchain
                .add_l2_block(next.clone(), FeeConfig::default())
                .unwrap();
            if !journaled {
                assert_eq!(store.inline_merkle_v2_head_block().unwrap().1, next.hash());
                store.shutdown().await.unwrap();
                continue;
            }
            store.journal_import(next).unwrap();
            drop(node);
            store.shutdown().await.unwrap();
            drop(store);
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            let replay = store.attach_l2_journal(&journal, false).unwrap();
            assert_eq!(replay.last().unwrap().hash(), next.hash());
            assert_eq!(replay.len(), 3 + committed);
        }
    }

    #[tokio::test]
    async fn retry_finds_a_commit_behind_the_scan_cursor() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1]).await;
        // Either the scan is empty, or the second commit is visible first.
        for count in [1, 2] {
            let batches = batches.get(..count).unwrap();
            let l1 = l1_with(&h, batches).await;
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            node.last_l1_block_fetched = 1.into();
            assert!(node.do_fetch().await.is_err());
            assert_eq!(node.last_l1_block_fetched, node.deployment_cursor);
            node.do_fetch().await.unwrap();
            assert_has(&node, batches).await;
        }
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn fresh_and_lagging_followers_catch_up_after_verification_prunes_parents() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1, 1]).await;
        for (already_sealed, journaled) in [(0, true), (1, true), (1, false)] {
            let l1 = l1_with(&h, &batches).await;
            l1.lock().unwrap().verified = 3;
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            if journaled {
                store
                    .attach_l2_journal(&dir.path().join("ethrexdb.journal"), true)
                    .unwrap();
            }
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store;
            if already_sealed == 1 {
                let first = &batches.first().unwrap().2;
                node.store_batch(first).await.unwrap();
                node.seal_batch(first, 1.into(), H256::zero())
                    .await
                    .unwrap();
                node.last_l1_block_fetched = 1.into();
            }
            node.do_fetch().await.unwrap();
            assert_has(&node, &batches).await;
            node.store.shutdown().await.unwrap();
        }
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn fetched_batch_keeps_the_journal_contiguous_for_the_next_leader() {
        for (committed, journaled) in [(1, true), (2, true), (2, false)] {
            let mut h = harness().await;
            let batches = committed_batches(&mut h, &[3, 1, 1]).await;
            let l1 = l1_with(&h, batches.get(..committed).unwrap()).await;
            l1.lock().unwrap().verified = u64::try_from(committed).unwrap();
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let journal = dir.path().join("ethrexdb.journal");
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            if journaled {
                store.attach_l2_journal(&journal, true).unwrap();
            }
            node.blockchain = Arc::new(Blockchain::new(
                store.clone(),
                node.blockchain.options.clone(),
            ));
            node.store = store.clone();
            let first = &batches.first().unwrap().2;
            // Two uncommitted peer blocks. The next L1 batch replaces the second
            // while this node remains a follower throughout the branch change.
            let mut peer = first.get(..2).unwrap().to_vec();
            let conflicting = &mut peer.last_mut().unwrap().header;
            conflicting.extra_data = b"old leader".to_vec().into();
            conflicting.hash = Default::default();
            node.store_batch(&peer).await.unwrap();
            assert_ne!(
                store.get_canonical_block_hash_sync(2).unwrap(),
                Some(h.header(2).hash())
            );
            let old = peer.last().unwrap();
            node.rollup_store
                .seal_batch(Batch {
                    number: 1,
                    first_block: 1,
                    last_block: 2,
                    last_block_hash: None,
                    state_root: old.header.state_root,
                    ..Default::default()
                })
                .await
                .unwrap();
            node.last_l1_block_fetched = 1.into();
            node.do_fetch().await.unwrap();
            assert_has(&node, batches.get(..committed).unwrap()).await;
            node.store_batch(first).await.unwrap();
            let next = batches.get(committed).unwrap().2.last().unwrap();
            node.blockchain
                .add_l2_block(next.clone(), FeeConfig::default())
                .unwrap();
            if !journaled {
                assert_eq!(store.inline_merkle_v2_head_block().unwrap().1, next.hash());
                store.shutdown().await.unwrap();
                continue;
            }
            store.journal_import(next).unwrap();
            drop(node);
            store.shutdown().await.unwrap();
            drop(store);
            let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(h.genesis().clone()).await.unwrap();
            let replay = store.attach_l2_journal(&journal, false).unwrap();
            assert_eq!(replay.last().unwrap().hash(), next.hash());
            assert_eq!(replay.len(), 3 + committed);
        }
    }

    /// They can come from a peer, or have been left there by an attempt that failed to seal them.
    #[tokio::test]
    async fn a_batch_is_sealed_even_if_the_node_has_some_of_its_blocks() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 3]).await;
        let blocks = batches.iter().flat_map(|(_, _, blocks)| blocks.clone());
        let blocks: Vec<_> = blocks.collect();
        for known in 0..=blocks.len() {
            let l1 = l1_with(&h, &batches).await;
            let mut node = new_node(&h, l1, FeeConfig::default()).await;
            if known > 0 {
                node.store_batch(blocks.get(..known).unwrap())
                    .await
                    .unwrap();
            }

            node.do_fetch().await.unwrap();

            assert_has(&node, &batches).await;
            assert_eq!(node.store.get_latest_block_number().unwrap(), 4);
        }
    }

    /// The state updater says to do this if the node has another batch than the committed one.
    #[tokio::test]
    async fn the_committed_batch_is_fetched_once_the_other_one_is_reverted() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1]).await;
        h.build_blocks(1).await;
        let mut own_blocks = Vec::new();
        for number in 1..=3 {
            let block = h.store().get_block_by_number(number).await;
            own_blocks.push(block.unwrap().unwrap());
        }
        // The first one is the committed one. The others are not, and go further.
        let [_, second, third] = own_blocks.as_mut_slice() else {
            unreachable!("three blocks");
        };
        second.header.extra_data = b"other".as_slice().into();
        second.header.hash = Default::default();
        third.header.parent_hash = second.hash();
        third.header.hash = Default::default();
        let l1 = l1_with(&h, &batches).await;
        let mut node = new_node(&h, l1, FeeConfig::default()).await;
        node.store_batch(&own_blocks).await.unwrap();
        for (number, block) in (1_u64..).zip(own_blocks.chunks(1)) {
            let sealed = node.seal_batch(block, number.into(), H256::zero());
            sealed.await.unwrap();
        }

        node.do_fetch().await.unwrap();
        for block in &own_blocks {
            assert!(node.is_canonical(block).await.unwrap(), "it has batch 2");
        }

        // As `ethrex l2 revert-batch --local-only 1` does.
        node.rollup_store.revert_to_batch(1).await.unwrap();
        node.do_fetch().await.unwrap();
        assert_has(&node, &batches).await;
        assert_eq!(node.store.get_latest_block_number().unwrap(), 2);
    }

    /// L1 doesn't have the fee configs in the calldata. With another one the state is not the same.
    #[tokio::test]
    async fn blocks_produced_with_another_fee_config_are_not_stored() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1]).await;
        let l1 = l1_with(&h, &batches).await;
        let fee_config = FeeConfig {
            base_fee_vault: Some(Address::repeat_byte(0xfe)),
            ..Default::default()
        };
        let mut node = new_node(&h, l1, fee_config).await;

        let error = node.do_fetch().await.unwrap_err();

        assert!(matches!(error, BlockFetcherError::ChainError(_)), "{error}");
        assert_has(&node, &[]).await;
        assert_eq!(node.store.get_latest_block_number().unwrap(), 0);
        assert_eq!(node.last_l1_block_fetched, U256::zero());
    }

    /// Only some of the blocks would be in a batch, and the node could go on as if they all were.
    #[tokio::test]
    async fn a_batch_that_does_not_follow_the_one_before_is_an_error() {
        let mut h = harness().await;
        h.build_blocks(4).await;
        let mut l1 = L1::default();
        let mut blocks = Vec::new();
        for (number, first_block, last_block) in [(1, 1, 1), (2, 3, 4)] {
            let batch = h.batch(number, first_block, last_block);
            let calldata = h.based_calldata(&batch).await;
            l1.commit(&h, calldata, batch.state_root).await;
        }
        for number in 1..=4 {
            let block = h.store().get_block_by_number(number).await;
            blocks.push(block.unwrap().unwrap());
        }
        let l1 = Arc::new(Mutex::new(l1));
        for known in [0, 4] {
            let mut node = new_node(&h, l1.clone(), FeeConfig::default()).await;
            if known > 0 {
                node.store_batch(&blocks).await.unwrap();
            }

            let error = node.do_fetch().await.unwrap_err();

            assert!(
                error.to_string().contains("starts at block Some(3)"),
                "{error}"
            );
            assert_eq!(node.last_sealed_batch().await.unwrap(), 1);
        }
    }

    /// The transaction can be a call to another contract that commits something else.
    #[tokio::test]
    async fn calldata_of_another_batch_than_the_committed_one_is_an_error() {
        let mut h = harness().await;
        let batches = committed_batches(&mut h, &[1, 1]).await;
        let [(first, _, _), (second, calldata, _)] = batches.as_slice() else {
            unreachable!("two batches");
        };
        for state_root in [first.state_root, second.state_root] {
            let mut l1 = L1::default();
            l1.commit(&h, calldata.clone(), state_root).await;
            let l1 = Arc::new(Mutex::new(l1));
            let mut node = new_node(&h, l1, FeeConfig::default()).await;

            let error = node.do_fetch().await.unwrap_err();

            assert!(matches!(error, BlockFetcherError::WrongBatchCalldata(_)));
            assert_has(&node, &[]).await;
        }
    }
}
