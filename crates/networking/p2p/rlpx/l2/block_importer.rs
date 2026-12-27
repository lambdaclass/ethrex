use super::messages::NewBlock;
use super::signed_queue::{Admission, SignedQueue};
use crate::rlpx::error::PeerConnectionError;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::ChainError;
use ethrex_blockchain::fork_choice::apply_fork_choice;
use ethrex_common::{Address, types::Block};
use ethrex_l2_common::sequencer_state::{PeerWork, SequencerState, TrustedSequencer};
use ethrex_storage::{DB_COMMIT_THRESHOLD, Store};
use ethrex_storage_rollup::StoreRollup;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{error, info, warn};

/// How long the importer waits to try again if it couldn't import the next block. The delay
/// doubles with each try, up to [`MAX_RETRY_DELAY`]. A new block doesn't wait for it.
const MIN_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Why the importer stopped, if it wasn't because of an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportStop {
    /// The block after the local head isn't queued. The importer is told when one is.
    NoNextBlock,
    /// There are queued blocks, but nobody was trusted. The importer isn't told when that changes.
    NobodyTrusted,
}

/// Why the importer doesn't take a block, whatever is in its queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockRejection {
    Sequencing,
    UntrustedSigner,
}

/// Imports the blocks L2 peers broadcast, for the whole node: one at a time, in order, from the
/// local head on.
///
/// Connections hand the blocks they receive over to this importer instead of importing them
/// themselves, so:
/// - imports never overlap: the blockchain's merkleization pool only fits one block at a time,
///   and overlapping imports deadlock on it;
/// - a block delivered by several connections is queued and imported once;
/// - connections only wait on an import when the queue is full.
#[derive(Debug, Clone)]
pub struct L2BlockImporter {
    queue: Arc<Mutex<SignedQueue<NewBlock>>>,
    block_queued: Arc<Notify>,
    room_freed: Arc<Notify>,
    sequencer_state: SequencerState,
    trusted_sequencer: TrustedSequencer,
}

impl L2BlockImporter {
    pub fn new(sequencer_state: SequencerState, trusted_sequencer: TrustedSequencer) -> Self {
        Self {
            queue: Arc::default(),
            block_queued: Arc::default(),
            room_freed: Arc::default(),
            sequencer_state,
            trusted_sequencer,
        }
    }

    /// Creates the importer and starts importing queued blocks in the background.
    pub fn spawn(
        storage: Store,
        blockchain: Arc<Blockchain>,
        store_rollup: StoreRollup,
        sequencer_state: SequencerState,
        trusted_sequencer: TrustedSequencer,
    ) -> Self {
        let importer = Self::new(sequencer_state, trusted_sequencer);
        tokio::spawn(importer.clone().run(storage, blockchain, store_rollup));
        importer
    }

    pub fn sequencer_state(&self) -> &SequencerState {
        &self.sequencer_state
    }

    pub fn trusted_sequencer(&self) -> &TrustedSequencer {
        &self.trusted_sequencer
    }

    /// Queues a block signed by `signer` for import on top of the local chain, whose head is
    /// `head`. Rejects it if the node is sequencing, or about to, or `signer` isn't the trusted
    /// sequencer.
    ///
    /// Both can change right after, so the error is the only way to know why a block was rejected.
    pub fn submit(
        &self,
        head: u64,
        msg: NewBlock,
        signer: Address,
    ) -> Result<Admission, BlockRejection> {
        // Locked before looking at who is trusted. Otherwise the leader could change in between, and
        // the blocks that another connection queued of the new one would be dropped as stale.
        let mut queue = self.queue();
        if !self.sequencer_state.accepts_peer_work() {
            return Err(BlockRejection::Sequencing);
        }
        let trusted = self.trusted_sequencer.address();
        if trusted != Some(signer) {
            return Err(BlockRejection::UntrustedSigner);
        }
        queue.drop_stale(head, trusted);
        let admission = queue.insert(head, msg, signer);
        drop(queue);
        if admission == Admission::Queued {
            self.block_queued.notify_one();
        }
        Ok(admission)
    }

    /// Resolves the next time a queued block is taken or the local head moves.
    pub fn room_freed(&self) -> impl Future<Output = ()> + '_ {
        self.room_freed.notified()
    }

    /// Whether a block with this number, signed by the trusted sequencer, is queued.
    pub fn is_queued(&self, number: u64) -> bool {
        self.queue()
            .get(number)
            .is_some_and(|(_, signer)| self.trusted_sequencer.address() == Some(signer))
    }

    /// How many times queued blocks were dropped because the node started sequencing.
    pub(super) fn times_cleared(&self) -> u64 {
        self.queue().times_cleared()
    }

    async fn run(self, storage: Store, blockchain: Arc<Blockchain>, store_rollup: StoreRollup) {
        let mut retry_delay = MIN_RETRY_DELAY;
        loop {
            let imported = self
                .import_ready_blocks(&storage, &blockchain, &store_rollup)
                .await;
            let must_retry = match imported {
                Ok(ImportStop::NoNextBlock) => false,
                // Somebody is trusted by now. Nothing else tells that the queued blocks can go on.
                Ok(ImportStop::NobodyTrusted) if self.trusted_sequencer.address().is_some() => {
                    continue;
                }
                Ok(ImportStop::NobodyTrusted) => true,
                Err(err) => {
                    error!(error=%err, "Failed to import blocks received from L2 peers");
                    true
                }
            };
            if !must_retry {
                retry_delay = MIN_RETRY_DELAY;
                self.block_queued.notified().await;
                continue;
            }
            // There may be no other block for long, and peers don't send this one again.
            tokio::select! {
                _ = self.block_queued.notified() => {}
                _ = tokio::time::sleep(retry_delay) => {}
            }
            retry_delay = retry_delay.saturating_mul(2).min(MAX_RETRY_DELAY);
        }
    }

    /// Imports, in order, the queued blocks that extend the local chain, and drops the ones at
    /// or below its head and the ones signed by a sequencer that is no longer trusted. Each
    /// import runs on a blocking thread, off the async runtime. Drops every queued block instead
    /// once the node is sequencing.
    ///
    /// While nobody is trusted it leaves the queue as it is: their signer may still be the leader.
    pub async fn import_ready_blocks(
        &self,
        storage: &Store,
        blockchain: &Arc<Blockchain>,
        store_rollup: &StoreRollup,
    ) -> Result<ImportStop, PeerConnectionError> {
        loop {
            // Held until the block is imported, so the node doesn't start sequencing meanwhile.
            let Some(_peer_work) = self.begin_peer_work() else {
                return Ok(ImportStop::NoNextBlock);
            };
            let publication = storage.lock_l2_publication().await?;
            let head = storage.get_latest_block_number()?;
            let next_block = self.take_next(head);
            self.room_freed.notify_waiters();
            let (msg, signer) = match next_block {
                Ok(next_block) => next_block,
                Err(stop) => return Ok(stop),
            };
            let block_hash = msg.block.hash();
            let block_number = msg.block.header.number;
            let block = Block::clone(&msg.block);
            let fee_config = msg.fee_config;
            let importer = blockchain.clone();
            // Bounded, not the plain pipeline: commit trie layers every DB_COMMIT_THRESHOLD
            // blocks instead of on the canonical safe-commit gate. That gate fires on every
            // block here, because the fork-choice call below marks each imported block head,
            // safe AND finalized — so the unbounded form costs a trie commit, and therefore an
            // fsync, per block. On a follower catching up that is the whole bottleneck: a
            // staging node measured 90% disk utilisation at 35 blocks/s while writing 2.5 MB/s
            // to a device that does 3.1 GB/s. Saturated by flush operations, not by volume.
            //
            // Its precondition — "a single canonical chain with no competing forks" — is exactly
            // a single-sequencer validium. Blocks arrive in order from the lead sequencer and
            // there is no fork choice to make, which the head==safe==finalized call below already
            // concedes. Every other bulk-import path in the tree (startup regeneration, RLP
            // import, L1 full sync, add_blocks_in_batch) already uses this entry point; the L2
            // importer was the one that did not.
            let db = storage.clone();
            let (_guard, speculative) = tokio::task::spawn_blocking(move || {
                let speculative = ethrex_storage::speculative_block::SpeculativeBlock::new(
                    &db,
                    db.inline_merkle_v2_generation(),
                    &block.header,
                );
                importer.add_l2_block_pipeline_bounded(block, fee_config, DB_COMMIT_THRESHOLD)?;
                Ok::<_, ChainError>((publication, speculative))
            })
            .await
            .map_err(|e| {
                PeerConnectionError::InternalError(format!("Block import task failed: {e}"))
            })?
            .inspect_err(|e| {
                error!(
                    error=%e,
                    block_number,
                    ?block_hash,
                    "Error adding new block",
                );
            })?;

            // The leader may have changed during the execution. From here on it can't, until the
            // block is canonical.
            let Some(_publication) = self.trusted_sequencer.begin_publication(signer) else {
                warn!(
                    "Not adding block {block_number}: its signer is no longer the trusted sequencer"
                );
                // It is dropped once somebody else is trusted.
                self.queue().restore(msg, signer);
                continue;
            };
            if let Err(err) = publish_block(storage, store_rollup, &msg).await {
                // Peers send each block once per connection, so keep it for the next attempt.
                self.queue().restore(msg, signer);
                return Err(err);
            }
            speculative.published();
            info!(
                "Added new block {} with hash {:?}",
                block_number, block_hash
            );
        }
    }

    /// Drops every queued block if it returns `None`.
    fn begin_peer_work(&self) -> Option<PeerWork> {
        // In this order, not to drop the ones queued once the node stops sequencing.
        let mut queue = self.queue();
        let peer_work = self.sequencer_state.begin_peer_work();
        if peer_work.is_none() {
            queue.clear();
        }
        peer_work
    }

    fn take_next(&self, head: u64) -> Result<(NewBlock, Address), ImportStop> {
        // In this order, see `submit`.
        let mut queue = self.queue();
        let trusted = self.trusted_sequencer.address();
        if trusted.is_none() && !queue.is_empty() {
            return Err(ImportStop::NobodyTrusted);
        }
        queue.drop_stale(head, trusted);
        head.checked_add(1)
            .and_then(|next| queue.remove(next))
            .ok_or(ImportStop::NoNextBlock)
    }

    fn queue(&self) -> MutexGuard<'_, SignedQueue<NewBlock>> {
        // The lock is only held for map operations, which leave it consistent even if one panics.
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Makes an executed block canonical. What the node needs to execute it again and to send it to
/// peers is stored first: peers don't send a canonical block again, so it couldn't be recovered
/// if the node stopped in between.
///
/// All of it is stored by the hash of the block. If the block doesn't get to be canonical, the one
/// that is at its height still has its own.
async fn publish_block(
    storage: &Store,
    store_rollup: &StoreRollup,
    msg: &NewBlock,
) -> Result<(), PeerConnectionError> {
    let block_hash = msg.block.hash();
    let block_number = msg.block.header.number;
    store_metadata(store_rollup, msg).await?;
    storage.journal_import(&msg.block)?;
    apply_fork_choice(storage, block_hash, block_hash, block_hash, None)
        .await
        .map_err(|e| {
            PeerConnectionError::BlockchainError(ChainError::Custom(format!(
                "Error adding new block {} with hash {:?}, error: {e}",
                block_number, block_hash
            )))
        })?;
    Ok(())
}

/// Stores what comes with a block and isn't part of it.
pub(super) async fn store_metadata(
    store_rollup: &StoreRollup,
    msg: &NewBlock,
) -> Result<(), PeerConnectionError> {
    let block_hash = msg.block.hash();
    store_rollup
        .store_fee_config_by_block(block_hash, msg.fee_config)
        .await?;
    store_rollup
        .store_signature_by_block(block_hash, msg.signature)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::BlockHeader;
    use ethrex_l2_common::sequencer_state::SequencerStatus;
    use ethrex_storage::EngineType;

    const LEADER: Address = Address::repeat_byte(1);
    const NEXT_LEADER: Address = Address::repeat_byte(2);

    fn importer(status: SequencerStatus) -> L2BlockImporter {
        let trusted = TrustedSequencer::new(Some(LEADER));
        L2BlockImporter::new(SequencerState::from(status), trusted)
    }

    fn block(number: u64) -> NewBlock {
        let header = BlockHeader {
            number,
            ..Default::default()
        };
        NewBlock {
            block: Arc::new(Block::new(header, Default::default())),
            signature: Default::default(),
            fee_config: Default::default(),
        }
    }

    /// Runs `call` in another thread, and `change` right before `call` gets the queue.
    fn change_before_it_gets_the_queue<T: Send>(
        importer: &L2BlockImporter,
        call: impl FnOnce() -> T + Send,
        change: impl FnOnce(&mut SignedQueue<NewBlock>),
    ) -> T {
        std::thread::scope(|scope| {
            let mut queue = importer.queue();
            let call = scope.spawn(call);
            // For it to do whatever it does before it needs the queue.
            std::thread::sleep(Duration::from_millis(100));
            change(&mut queue);
            drop(queue);
            call.join().expect("the call ends")
        })
    }

    /// Another connection queues a block of the new leader as soon as it is trusted.
    #[test]
    fn a_block_of_a_new_leader_is_not_dropped_as_if_the_former_one_was_trusted() {
        let change_leader = |importer: &L2BlockImporter, queue: &mut SignedQueue<NewBlock>| {
            assert!(importer.trusted_sequencer().try_set(NEXT_LEADER, None));
            queue.drop_stale(0, Some(NEXT_LEADER));
            assert_eq!(queue.insert(0, block(1), NEXT_LEADER), Admission::Queued);
        };

        let importer = importer(SequencerStatus::Following);
        let submitted = change_before_it_gets_the_queue(
            &importer,
            || importer.submit(0, block(2), LEADER),
            |queue| change_leader(&importer, queue),
        );
        assert!(importer.is_queued(1));
        assert_eq!(submitted, Err(BlockRejection::UntrustedSigner));
        assert!(importer.queue().get(2).is_none());

        importer.queue().clear();
        assert!(importer.trusted_sequencer().try_set(LEADER, None));
        assert_eq!(importer.submit(0, block(1), LEADER), Ok(Admission::Queued));
        let taken = change_before_it_gets_the_queue(
            &importer,
            || importer.take_next(0),
            |queue| change_leader(&importer, queue),
        );
        assert_eq!(taken.map(|(_, signer)| signer).ok(), Some(NEXT_LEADER));
    }

    #[test]
    fn a_block_is_not_queued_if_the_node_starts_sequencing_before_that() {
        for is_only_about_to in [true, false] {
            let importer = importer(SequencerStatus::Following);
            let state = importer.sequencer_state();
            let submitted = change_before_it_gets_the_queue(
                &importer,
                || importer.submit(0, block(1), LEADER),
                |_| {
                    assert!(state.stop_peer_work());
                    if !is_only_about_to {
                        state.new_status(SequencerStatus::Sequencing);
                    }
                },
            );
            assert_eq!(submitted, Err(BlockRejection::Sequencing));
            assert!(importer.queue().is_empty());
        }
    }

    /// A connection can queue a block as soon as the node stops sequencing.
    #[test]
    fn a_block_queued_once_the_node_stops_sequencing_is_kept() {
        let importer = importer(SequencerStatus::Sequencing);
        let storage = Store::new("", EngineType::InMemory).expect("store");
        let blockchain = Arc::new(Blockchain::default_with_store(storage.clone()));
        let store_rollup = StoreRollup::default();
        let stop = change_before_it_gets_the_queue(
            &importer,
            || {
                futures::executor::block_on(importer.import_ready_blocks(
                    &storage,
                    &blockchain,
                    &store_rollup,
                ))
            },
            |queue| {
                importer
                    .sequencer_state()
                    .new_status(SequencerStatus::Following);
                // It waits for the ones before it.
                assert_eq!(queue.insert(0, block(5), LEADER), Admission::Queued);
            },
        );
        assert_eq!(stop.expect("nothing to import"), ImportStop::NoNextBlock);
        assert!(importer.is_queued(5));
    }
}
