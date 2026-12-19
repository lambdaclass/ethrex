//! Full sync from local history files: the blocks the files hold from the executed head on are
//! executed from them before anything is asked of peers but headers.
//!
//! Files that check out on their own may still be of another chain, or hold blocks past the
//! sync head. Before any of their blocks executes, the files are tied to both ends of the
//! chain the cycle follows:
//!
//! - Below, their first block must build on the executed head.
//! - Above, the sync head's hash must lead down to them ([`ChainLink`]): through the blocks
//!   the consensus client delivered, then through headers from peers. They execute up to the
//!   seam, the last block they hold, or up to the sync head when that is lower. From there
//!   down, their own headers must be one chain to the executed head.
//!
//! Files checked against trusted roots are known history without the second tie, so they
//! execute while it is looked for, as long as the sync head is known to be above them: with
//! nothing telling its height, they must hold it, and execute up to it. Until the tie is found,
//! nothing is dropped on the strength of it: the reorg journal is kept.
//!
//! A database that keeps block payloads only from the first proof-of-stake block on must know
//! that block before any block below it is stored, so it is read off headers alone before the
//! files execute ([`resolve_files_boundary`]): the files' own, then those found above the
//! seam. Trusted files then wait for the second tie too, unless the transition is among their
//! blocks or the sync head is itself proof-of-work. Once the block is recorded, they do not,
//! unless they hold it and end proof-of-work: it was read off a branch replaced since.
//!
//! The headers found above the seam are stored, so once the files run out the cycle goes on
//! from peers without asking for them again.

use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicBool},
    time::Duration,
};

use ethrex_blockchain::{
    Blockchain,
    history::{HistoricalBlockSource, HistoryError, VerifiedHistoricalBatch},
};
use ethrex_common::{
    H256,
    types::{Block, BlockHeader, BlockNumber},
};
use ethrex_storage::{RecordedChainHistory, StateHistorySkipGuard, Store};
use tokio::sync::{RwLock, mpsc::Sender};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{
    BatchPublishOutcome, CycleHeaders, SENDER_RECOVERY_AHEAD_MIN_FAST_CPUS, SyncTargetGuard,
    add_blocks_in_batch, hashes_to,
    headers::{self, HeaderChain, HeaderDownloadConfig},
    peers::SyncPeers,
    pending_chain, record_first_pos_block, recover_senders_ahead, skip_journal_far_below_target,
    sync_head_executed_verified,
};
use crate::peer_handler::{HeaderFetchOutcome, PeerHandler};
use crate::snap::constants::MAX_HEADER_FETCH_ATTEMPTS;
use crate::sync::{EXECUTE_BATCH_SIZE, SyncDiagnostics, SyncError};

/// Batches read from the files ahead of execution, besides the one being read: the files are
/// read faster than blocks execute, so this bounds the blocks held in memory.
const HISTORY_QUEUE: usize = 4;
/// Wait before asking peers again for the headers above the seam.
const HEADER_RETRY_DELAY: Duration = if cfg!(any(test, feature = "test-utils")) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(5)
};
/// The sync phase reported while the files execute.
const HISTORY_PHASE: &str = "history_files";

type HistoryBatchMsg = Result<(Vec<Block>, bool), SyncError>;

/// The local history files a full sync executes blocks from before it asks peers for them.
#[derive(Clone)]
pub struct HistoryFiles {
    source: Arc<Mutex<Box<dyn HistoricalBlockSource>>>,
    /// Blocks read and executed at a time.
    batch_size: u64,
    /// Whether the files are checked against trusted roots
    /// ([`HistoricalBlockSource::is_authenticated`]).
    trusted: bool,
}

impl fmt::Debug for HistoryFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryFiles")
            .field("batch_size", &self.batch_size)
            .field("trusted", &self.trusted)
            .finish_non_exhaustive()
    }
}

impl HistoryFiles {
    /// The files behind `source`, read as many blocks at a time as a downloaded batch holds.
    pub fn new(source: Box<dyn HistoricalBlockSource>) -> Self {
        let trusted = source.is_authenticated();
        let default_batch = u64::try_from(*EXECUTE_BATCH_SIZE).unwrap_or(1024).max(1);
        Self {
            source: Arc::new(Mutex::new(source)),
            batch_size: default_batch,
            trusted,
        }
    }

    /// Overrides the number of blocks read per batch (clamped to `>= 1`).
    pub fn with_batch_size(mut self, batch_size: u64) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    /// Whether the underlying source verifies blocks against trusted accumulator roots.
    pub fn is_trusted(&self) -> bool {
        self.trusted
    }

    fn lock(&self) -> MutexGuard<'_, Box<dyn HistoricalBlockSource>> {
        self.source.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `read`, which reads the files, off the async runtime.
    async fn blocking<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Self) -> Result<T, SyncError> + Send + 'static,
    ) -> Result<T, SyncError> {
        let history = self.clone();
        tokio::task::spawn_blocking(move || read(&history)).await?
    }

    /// The last block the files hold without a gap from block `from` on, and its hash, looking
    /// no further than the file that holds block `max_block` when given; `None` when they do
    /// not hold block `from`.
    fn reach_from(
        &self,
        from: BlockNumber,
        max_block: Option<BlockNumber>,
    ) -> Result<Option<(BlockNumber, H256)>, SyncError> {
        let reach = self.lock().reach_from(from, max_block)?;
        Ok(reach.filter(|(last, _)| *last >= from))
    }

    /// The hash of block `number` in the files; `None` when they do not hold it.
    fn block_hash(&self, number: BlockNumber) -> Result<Option<H256>, SyncError> {
        if self.reach_from(number, Some(number))?.is_none() {
            return Ok(None);
        }
        let (_, hash) = self.lock().header_links(number, number)?;
        Ok(Some(hash))
    }

    /// Fails unless the files' block after block `previous` (number and hash) names it as its
    /// parent, from its header alone.
    fn check_builds_on(&self, previous: (BlockNumber, H256)) -> Result<(), SyncError> {
        let first = previous.0.saturating_add(1);
        let (in_files, _) = self.lock().header_links(first, first)?;
        if in_files != previous.1 {
            return Err(SyncError::HistoryMismatch {
                number: previous.0,
                in_files,
                in_chain: previous.1,
            });
        }
        Ok(())
    }

    /// The number of the block hashing to `hash` among blocks `first..=last` of the files,
    /// from their headers; `None` when none does, or when `cancel` fires meanwhile.
    fn find(
        &self,
        hash: H256,
        first: BlockNumber,
        last: BlockNumber,
        cancel: &CancellationToken,
    ) -> Result<Option<BlockNumber>, SyncError> {
        let mut files = self.lock();
        for number in first..=last {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if files.header_links(number, number)?.1 == hash {
                return Ok(Some(number));
            }
        }
        Ok(None)
    }

    /// The last block of the batch read after block `previous`, when `last` is the last one
    /// to read.
    fn batch_end(&self, previous: BlockNumber, last: BlockNumber) -> BlockNumber {
        last.min(previous.saturating_add(self.batch_size))
    }

    /// Reads the batch after block `previous` (number and hash), which it must build on, with
    /// no block past `last`.
    fn read_after(
        &self,
        previous: (BlockNumber, H256),
        last: BlockNumber,
    ) -> Result<VerifiedHistoricalBatch, SyncError> {
        let first = previous.0.saturating_add(1);
        let last = self.batch_end(previous.0, last);
        let batch = self.lock().read_verified(first, last)?;
        if batch.first_block != first || batch.last_block != last {
            return Err(HistoryError::Source(format!(
                "blocks {first} to {last} were asked for, blocks {} to {} read",
                batch.first_block, batch.last_block
            ))
            .into());
        }
        if !batch.builds_on(previous.0, previous.1) {
            return Err(SyncError::HistoryMismatch {
                number: previous.0,
                in_files: batch.parent_hash,
                in_chain: previous.1,
            });
        }
        Ok(batch)
    }

    /// The hash each batch read from `executed` on ends at, through block `last` (both number
    /// and hash), once the files' headers are checked to be one chain from the one to the
    /// other. `last` being on the sync head's chain, so is every batch that ends where this
    /// says. `None` when `cancel` fires meanwhile.
    fn batch_hashes(
        &self,
        executed: (BlockNumber, H256),
        last: (BlockNumber, H256),
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<H256>>, SyncError> {
        let mut hashes = Vec::new();
        let mut previous = executed;
        while previous.0 < last.0 {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let first = previous.0.saturating_add(1);
            let end = self.batch_end(previous.0, last.0);
            let (parent_hash, end_hash) = self.lock().header_links(first, end)?;
            if parent_hash != previous.1 {
                return Err(HistoryError::NotAChain { number: first }.into());
            }
            hashes.push(end_hash);
            previous = (end, end_hash);
        }
        if previous != last {
            return Err(changed_while_read(last.0));
        }
        Ok(Some(hashes))
    }

    /// Fails when the files and `chain`, consecutive headers of the sync head's chain, newest
    /// first, hold different blocks at the highest height both hold. The block the lowest
    /// header builds on counts as held.
    ///
    /// Two chains that agree at a height agree below it, so nothing under that height is
    /// compared. Above the files, a chain that leaves the executed one is an ordinary reorg.
    pub(super) async fn check_agrees<'a>(
        &self,
        chain: impl IntoIterator<Item = &'a BlockHeader>,
    ) -> Result<(), SyncError> {
        let mut blocks: Vec<(BlockNumber, H256)> = Vec::new();
        let mut lowest_parent = None;
        for header in chain {
            blocks.push((header.number, header.hash()));
            lowest_parent = header
                .number
                .checked_sub(1)
                .map(|number| (number, header.parent_hash));
        }
        blocks.extend(lowest_parent);
        self.blocking(move |files| {
            for (number, in_chain) in blocks {
                match files.block_hash(number)? {
                    None => {}
                    Some(in_files) if in_files == in_chain => return Ok(()),
                    Some(in_files) => {
                        return Err(SyncError::HistoryMismatch {
                            number,
                            in_files,
                            in_chain,
                        });
                    }
                }
            }
            Ok(())
        })
        .await
    }
}

fn changed_while_read(number: BlockNumber) -> SyncError {
    HistoryError::Source(format!("block {number} changed while the files were read")).into()
}

/// The headers of the blocks the files hold above the executed ones, up to the last to
/// execute, for a cycle that has to know them before they execute.
pub(super) struct FileHeaders {
    history: HistoryFiles,
    /// The block the files' blocks execute on.
    executed: (BlockNumber, H256),
    /// The last block to execute from the files.
    last: (BlockNumber, H256),
    /// The hash each batch must end at, for files no trusted root vouches for (see
    /// [`HistoryFiles::batch_hashes`]).
    batch_hashes: Option<Arc<[H256]>>,
}

impl FileHeaders {
    /// The last block they go up to.
    pub(super) fn last(&self) -> BlockNumber {
        self.last.0
    }

    pub(super) fn hold(&self, number: BlockNumber) -> bool {
        self.executed.0 < number && number <= self.last.0
    }

    /// The header of block `number`, which they must hold, known to be of the chain the files
    /// are tied to: trusted roots vouch for a file each time it is opened, and without them
    /// the header must lead to the hash its batch ends at, as the batch must once it is read.
    pub(super) fn header(&self, number: BlockNumber) -> Result<BlockHeader, SyncError> {
        // Held throughout, so the file the header is read from stays the one open.
        let mut files = self.history.lock();
        let header = files.header(number)?;
        if header.number != number {
            return Err(changed_while_read(number));
        }
        let Some(batch_hashes) = &self.batch_hashes else {
            return Ok(header);
        };
        let batch = number
            .saturating_sub(self.executed.0.saturating_add(1))
            .checked_div(self.history.batch_size)
            .unwrap_or(0);
        let before = self
            .executed
            .0
            .saturating_add(batch.saturating_mul(self.history.batch_size));
        let end = self.history.batch_end(before, self.last.0);
        let ends_at = if number == end {
            header.hash()
        } else {
            let (parent_hash, end_hash) = files.header_links(number.saturating_add(1), end)?;
            if parent_hash != header.hash() {
                return Err(changed_while_read(number));
            }
            end_hash
        };
        let expected = usize::try_from(batch)
            .ok()
            .and_then(|batch| batch_hashes.get(batch));
        if expected != Some(&ends_at) {
            return Err(changed_while_read(number));
        }
        Ok(header)
    }
}

/// For a database that keeps block payloads only from the first proof-of-stake block on, makes
/// sure it records the one of the chain `files` are of before any of their blocks executes:
/// the canonical blocks, then theirs, then the headers `chain` says were found above them, all
/// verified already. See [`resolve_retention_boundary`](super::resolve_retention_boundary),
/// which does the same on the chain the cycle downloads once the files are done.
///
/// For files not tied to the sync head yet, `chain` ends at their last block, and the block
/// recorded is only checked that far.
async fn resolve_files_boundary(
    store: &Store,
    files: FileHeaders,
    chain: LinkedChain,
) -> Result<(), SyncError> {
    let recorded = match store.recorded_chain_history()? {
        Some(RecordedChainHistory::PostMergePending) => None,
        Some(RecordedChainHistory::PostMerge { first_pos_block }) => Some(first_pos_block),
        // Every block is kept whole, wherever the transition is.
        Some(RecordedChainHistory::PostMergeDeclined { .. }) | None => return Ok(()),
    };
    let reads = store.clone();
    let history = files.history.clone();
    let first_pos_block = history
        .blocking(move |_| {
            let headers = CycleHeaders {
                store: &reads,
                files: Some(&files),
                start: files.last().saturating_add(1),
                top: chain.stored_top,
                downloaded: &[],
                pending: &chain.delivered,
            };
            if headers.settles(recorded)? {
                return Ok(None);
            }
            headers.first_pos_block(recorded).map(Some)
        })
        .await?;
    match first_pos_block {
        Some(first_pos_block) => record_first_pos_block(store, recorded, first_pos_block).await,
        None => Ok(()),
    }
}

/// How a cycle's history phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HistoryPhase {
    /// The files hold nothing for the cycle: not the block after the executed head, or only
    /// blocks past the sync head.
    NotNeeded,
    /// Every block up to this one (number and hash) is executed, stored and canonical: the
    /// last one the files hold, or the sync head when they hold it.
    ExecutedThrough(BlockNumber, H256),
    /// The node is shutting down or the target was superseded by a newer authoritative FCU.
    Stopped,
}

/// Executes the blocks `history` holds from the executed head on, up to the last one it holds
/// without a gap or to the sync head, whichever is lower.
#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_from_history(
    peers: &mut PeerHandler,
    blockchain: &Arc<Blockchain>,
    cancel: &CancellationToken,
    sync_head: H256,
    store: &Store,
    diagnostics: &RwLock<SyncDiagnostics>,
    history: &HistoryFiles,
    target: &SyncTargetGuard,
) -> Result<HistoryPhase, SyncError> {
    if sync_head_executed_verified(store, sync_head)? {
        return Ok(HistoryPhase::NotNeeded);
    }
    let Some(executed) = headers::find_state_head(store, store.get_latest_block_number()?)? else {
        return Ok(HistoryPhase::NotNeeded);
    };
    let first = executed.0.saturating_add(1);
    // Looked up before the files are: a damaged file past the one that holds the sync head is
    // of no use to the cycle, so it is not opened and does not fail it.
    let target_num = sync_head_header(store, sync_head)
        .await?
        .map(|header| header.number);
    if target_num.is_some_and(|num| num < first) {
        return Ok(HistoryPhase::NotNeeded);
    }
    let Some(seam) = history
        .blocking(move |files| files.reach_from(first, target_num))
        .await?
    else {
        return Ok(HistoryPhase::NotNeeded);
    };
    info!(
        first_block = first,
        last_block = seam.0,
        last_hash = ?seam.1,
        trusted = history.trusted,
        "The local history files hold the next blocks to execute"
    );
    let previous_phase = std::mem::replace(
        &mut diagnostics.write().await.current_phase,
        HISTORY_PHASE.to_string(),
    );
    let link = ChainLink {
        peers: peers.clone(),
        store: store.clone(),
        history: history.clone(),
        cancel: cancel.child_token(),
        sync_head,
        executed,
        seam,
    };
    let phase = run_history(link, peers, blockchain, cancel, diagnostics, target).await;
    diagnostics.write().await.current_phase = previous_phase;
    let phase = phase?;
    if let HistoryPhase::ExecutedThrough(last_block, last_hash) = phase {
        info!(
            last_block,
            ?last_hash,
            "Local history files executed; continuing from peers after their last block"
        );
    }
    Ok(phase)
}

/// The body of [`sync_from_history`], for the files, executed head and sync head of `link`.
async fn run_history(
    link: ChainLink<PeerHandler>,
    peers: &mut PeerHandler,
    blockchain: &Arc<Blockchain>,
    cancel: &CancellationToken,
    diagnostics: &RwLock<SyncDiagnostics>,
    target: &SyncTargetGuard,
) -> Result<HistoryPhase, SyncError> {
    let (executed, seam) = (link.executed, link.seam);
    let (store, history) = (&link.store, &link.history);
    let first = executed.0.saturating_add(1);
    // Checked from the header of the files' first block: no body is read before the last
    // block to execute is known.
    history
        .blocking(move |files| files.check_builds_on(executed))
        .await?;

    // Trusted files do not wait for peers to serve what the first look did not settle, once
    // the sync head is known to be above them. Nothing telling its height, they run only up
    // to it, so they must hold it. They wait all the same when the database has to know the
    // first proof-of-stake block first, and only the headers above them tell it.
    let mut still_looking = None;
    let mut boundary_above = false;
    let found = match link.locate().await? {
        Located::Found(found) => Some(found),
        located if history.trusted => {
            if !link.sync_head_above_seam(&located).await? {
                link.sync_head_held().await?
            } else if link.boundary_above_seam(&located).await? {
                boundary_above = true;
                link.look_until_found(located, Some(MAX_HEADER_FETCH_ATTEMPTS))
                    .await?
            } else {
                still_looking = Some(located);
                None
            }
        }
        located => {
            link.look_until_found(located, Some(MAX_HEADER_FETCH_ATTEMPTS))
                .await?
        }
    };
    let linked = match found {
        Some(Found::NothingToRun) => return Ok(HistoryPhase::NotNeeded),
        Some(Found::RunsThrough(chain)) => Some(chain),
        None if cancel.is_cancelled() => return Ok(HistoryPhase::Stopped),
        None if still_looking.is_some() => None,
        None if boundary_above => {
            return Err(SyncError::MergeBoundary(format!(
                "it comes after the last block of the local history files, block {}, and no peer \
                 served the headers from the sync head down to there; none of their blocks was \
                 executed",
                seam.0
            )));
        }
        None if history.trusted => {
            return Err(SyncError::HistoryUnbounded {
                first,
                last: seam.0,
            });
        }
        None => {
            return Err(SyncError::HistoryUnauthenticated {
                first,
                last: seam.0,
            });
        }
    };
    let is_linked = linked.is_some();
    // Unlinked, the files run up to the seam only below a sync head known to be above it.
    let chain = linked.unwrap_or_else(|| LinkedChain::ending_at(seam));
    let last = chain.last;
    let mut batch_hashes: Option<Arc<[H256]>> = None;
    if !history.trusted {
        info!(
            last_block = last.0,
            "The sync head's chain runs through the local history files; checking that their headers lead from there down to the executed head"
        );
        let cancel_hashes = cancel.clone();
        let hashes = history
            .blocking(move |files| files.batch_hashes(executed, last, &cancel_hashes))
            .await?;
        let Some(hashes) = hashes else {
            return Ok(HistoryPhase::Stopped);
        };
        batch_hashes = Some(hashes.into());
    }
    let files = FileHeaders {
        history: history.clone(),
        executed,
        last,
        batch_hashes: batch_hashes.clone(),
    };
    resolve_files_boundary(store, files, chain).await?;
    // Read before anything goes from the journal: a first batch that cannot be read ends the
    // phase with the journal whole.
    let first_batch = history
        .blocking(move |files| files.read_after(executed, last.0))
        .await?;
    info!(
        last_block = last.0,
        linked = is_linked,
        "Executing blocks from the local history files"
    );
    // Dropped when the phase ends, before the cycle sets the cutoff of the blocks above.
    let _journal_skip = if is_linked {
        skip_journal_far_below_target(store, first, last.0).await?
    } else {
        None
    };

    // Each side stops the other: the files a search that outlasts them, a chain that
    // contradicts the files their execution.
    let execution_cancel = cancel.child_token();
    let link_cancel = link.cancel.clone();
    let link_task = still_looking.map(|located| {
        let link = link.clone();
        tokio::spawn(link.look_while_files_run(located, execution_cancel.clone()))
    });

    let (batches, mut received) = tokio::sync::mpsc::channel::<HistoryBatchMsg>(HISTORY_QUEUE);
    let execution_waiting = Arc::new(AtomicBool::new(true));
    let reader = {
        let reader = HistoryReader {
            history: history.clone(),
            store: store.clone(),
            cancel: execution_cancel.clone(),
            executed,
            last,
            sync_head: link.sync_head,
            batch_hashes,
        };
        let waiting = execution_waiting.clone();
        tokio::task::spawn_blocking(move || reader.run(first_batch, &batches, &waiting))
    };

    let mut ran: Result<bool, SyncError> = Ok(false);
    let mut last_executed = executed;
    while let Some(batch_res) = {
        execution_waiting.store(true, std::sync::atomic::Ordering::Release);
        let next = received.recv().await;
        execution_waiting.store(false, std::sync::atomic::Ordering::Release);
        next
    } {
        if execution_cancel.is_cancelled() || store.fcu_epoch() != target.target_fcu_epoch {
            ran = Ok(true);
            break;
        }
        let (blocks, is_final) = match batch_res {
            Ok(batch) => batch,
            Err(err) => {
                ran = Err(err);
                break;
            }
        };
        let Some((batch_last_num, batch_last_hash)) =
            blocks.last().map(|b| (b.header.number, b.hash()))
        else {
            continue;
        };
        match add_blocks_in_batch(
            blockchain.clone(),
            execution_cancel.clone(),
            blocks,
            is_final,
            store.clone(),
            peers,
            target,
        )
        .await
        {
            Ok(BatchPublishOutcome::Stale) => {
                ran = Ok(true);
                break;
            }
            Ok(BatchPublishOutcome::Published) => {
                last_executed = (batch_last_num, batch_last_hash);
                diagnostics.write().await.executed_head = batch_last_num;
                store.notify_sync_status_changed();
            }
            Err(err) => {
                ran = Err(err);
                break;
            }
        }
    }
    drop(received);
    link_cancel.cancel();
    // The reader stops once execution drops its receiver; both tasks end before the cycle
    // goes on.
    let _reached = reader.await?;
    if let Some(link_task) = link_task {
        // Holds the journal skip it may have turned on, done with now.
        drop(link_task.await??);
    }
    if cancel.is_cancelled() {
        return Ok(HistoryPhase::Stopped);
    }
    if execution_cancel.is_cancelled() {
        return Ok(HistoryPhase::NotNeeded);
    }
    let stale = ran?;
    if stale {
        return Ok(HistoryPhase::Stopped);
    }
    Ok(HistoryPhase::ExecutedThrough(
        last_executed.0,
        last_executed.1,
    ))
}

/// Reads the blocks after `executed` from the files, for execution.
struct HistoryReader {
    history: HistoryFiles,
    store: Store,
    cancel: CancellationToken,
    executed: (BlockNumber, H256),
    /// The last block to read (number and hash).
    last: (BlockNumber, H256),
    /// Nothing is read past the sync head either, should the files hold it below `last`.
    sync_head: H256,
    /// The hash each batch must end at, when the sync head's chain vouches for the files.
    batch_hashes: Option<Arc<[H256]>>,
}

impl HistoryReader {
    /// Reads the batches from `first_batch`, read already, to the last block into `batches`,
    /// in order. A batch that cannot be read, or does not continue the chain, is delivered as
    /// the error that ends the phase, and nothing is read after it. Stops when the phase is
    /// cancelled or the receiver is dropped. On a host with cores to spare, senders are
    /// recovered ahead of execution, as for downloaded batches. Returns the last block
    /// delivered.
    fn run(
        self,
        first_batch: VerifiedHistoricalBatch,
        batches: &Sender<HistoryBatchMsg>,
        execution_waiting: &AtomicBool,
    ) -> (BlockNumber, H256) {
        let chain_config = self.store.get_chain_config();
        let recover_ahead =
            ethrex_common::utils::effective_fast_cpus() >= SENDER_RECOVERY_AHEAD_MIN_FAST_CPUS;
        let mut read_already = Some(first_batch);
        let mut previous = self.executed;
        let mut index = 0usize;
        loop {
            if previous.0 >= self.last.0
                || previous.1 == self.sync_head
                || self.cancel.is_cancelled()
            {
                break;
            }
            let batch = match read_already.take() {
                Some(batch) => Ok(batch),
                None => self.history.read_after(previous, self.last.0),
            };
            let batch = match batch.and_then(|batch| self.admit(batch, index)) {
                Ok(batch) => batch,
                Err(error) => {
                    let _ = batches.blocking_send(Err(error));
                    break;
                }
            };
            let end = (batch.last_block, batch.last_hash);
            let is_final = end.1 == self.sync_head;
            let blocks = batch.into_blocks();
            if recover_ahead {
                recover_senders_ahead(&blocks, &chain_config, execution_waiting);
            }
            if batches.blocking_send(Ok((blocks, is_final))).is_err() {
                break;
            }
            previous = end;
            index = index.saturating_add(1);
        }
        previous
    }

    /// Batch number `index`, cut after the last block to execute when it holds blocks past it,
    /// if it ends at the hash it must end at.
    fn admit(
        &self,
        batch: VerifiedHistoricalBatch,
        index: usize,
    ) -> Result<VerifiedHistoricalBatch, SyncError> {
        let end = batch
            .blocks()
            .iter()
            .position(|block| block.header.number == self.last.0 || block.hash() == self.sync_head);
        let batch = match end {
            Some(end) if end.saturating_add(1) < batch.blocks().len() => {
                let mut blocks = batch.into_blocks();
                blocks.truncate(end.saturating_add(1));
                VerifiedHistoricalBatch::new(blocks)?
            }
            _ => batch,
        };
        let expected = match &self.batch_hashes {
            Some(hashes) => Some(
                *hashes
                    .get(index)
                    .ok_or_else(|| changed_while_read(batch.last_block))?,
            ),
            None => (batch.last_block == self.last.0).then_some(self.last.1),
        };
        if expected.is_some_and(|expected| expected != batch.last_hash) {
            return Err(changed_while_read(batch.last_block));
        }
        Ok(batch)
    }
}

/// The sync head's header, when the node holds it: of the block the consensus client
/// delivered, stored, or on top of the headers an interrupted download from it down left. It
/// tells the sync head's height, not that its chain runs through the files. A header read
/// under the sync head's hash counts only when it hashes to it: the row of another block
/// would tell another height and difficulty.
async fn sync_head_header(
    store: &Store,
    sync_head: H256,
) -> Result<Option<BlockHeader>, SyncError> {
    if let Some(block) = store.get_pending_block(sync_head).await? {
        if hashes_to(&block.header, sync_head) {
            return Ok(Some(block.header));
        }
        warn!(
            ?sync_head,
            "Ignoring the pending block stored under the sync head's hash: it hashes to another"
        );
    }
    if let Some(header) = store.get_block_header_by_hash(sync_head)? {
        if hashes_to(&header, sync_head) {
            return Ok(Some(header));
        }
        warn!(
            ?sync_head,
            "Ignoring the header stored under the sync head's hash: it hashes to another"
        );
    }
    headers::stored_chain_top(store, sync_head)
}

/// What ties the files to the sync head's chain.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// The sync head's chain runs through a block of the files: the last one they hold, or the
    /// sync head itself when they hold it.
    RunsThrough(LinkedChain),
    /// The sync head is not above the executed blocks, or was executed meanwhile: the files
    /// hold nothing more that it leads to.
    NothingToRun,
}

/// The sync head's chain from the last block to execute from the files up, every header of it
/// checked down from the sync head's hash to that block's by the look that found it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkedChain {
    /// The last block to execute from the files (number and hash).
    last: (BlockNumber, H256),
    /// The newest of the headers stored in `FULLSYNC_HEADERS` from the block after `last` on
    /// (number and hash); `last` itself when the chain has none there.
    stored_top: (BlockNumber, H256),
    /// The blocks after `stored_top`, which the consensus client delivered, ascending.
    delivered: Vec<Block>,
}

impl LinkedChain {
    /// The chain of a sync head that is block `last` of the files.
    fn ending_at(last: (BlockNumber, H256)) -> Self {
        Self {
            last,
            stored_top: last,
            delivered: Vec::new(),
        }
    }
}

/// What one look for the link between the files and the sync head's chain gave.
enum Located {
    Found(Found),
    /// The headers above the seam are left to download, but for the newest.
    Above {
        /// The newest headers of the sync head's chain the node lacks, newest first, all of
        /// them above the seam.
        newest: Vec<BlockHeader>,
        /// The blocks above them, which the consensus client delivered, ascending.
        delivered: Vec<Block>,
    },
    /// No peer served the headers.
    Unserved,
}

/// The search for the link between the files and the sync head's chain, from the sync head
/// down to the files' last block.
#[derive(Clone)]
struct ChainLink<P> {
    peers: P,
    store: Store,
    history: HistoryFiles,
    cancel: CancellationToken,
    sync_head: H256,
    /// The block the files' blocks execute on (number and hash).
    executed: (BlockNumber, H256),
    /// The last block the files hold without a gap from there on, or, when that is past a sync
    /// head of known height, the last one of the file that holds it.
    seam: (BlockNumber, H256),
}

impl<P: SyncPeers> ChainLink<P> {
    /// Looks for the link in what the node holds, the blocks the consensus client delivered
    /// and the headers stored by an earlier cycle, then asks one peer for headers. Fails when
    /// the sync head's chain turns out to hold another block than the files.
    async fn locate(&self) -> Result<Located, SyncError> {
        unserved_if_recoverable(self.try_locate().await)
    }

    async fn try_locate(&self) -> Result<Located, SyncError> {
        let (sync_head, seam) = (self.sync_head, self.seam);
        if sync_head == seam.1 {
            return Ok(Located::Found(Found::RunsThrough(LinkedChain::ending_at(
                seam,
            ))));
        }
        if let Some(header) = sync_head_header(&self.store, sync_head).await?
            && header.number <= seam.0
        {
            return self.sync_head_in_files(header.number).await;
        }
        let mut delivered = pending_chain(&self.store, sync_head).await?;
        let newest_first = delivered.iter().rev().map(|block| &block.header);
        if let Some(in_chain) = headers::hash_at(newest_first, seam.0) {
            delivered.retain(|block| block.header.number > seam.0);
            return self.seam_is(in_chain, seam, delivered);
        }
        // Where the cycle starts its own download from: below the blocks the consensus client
        // already delivered.
        let top = delivered
            .first()
            .map_or(sync_head, |oldest| oldest.header.parent_hash);
        if let Some(number) = headers::cached_chain_reaches(&self.store, top, seam).await? {
            return self.seam_is(seam.1, (number, top), delivered);
        }
        let request = self.peers.request_headers_down_from(top);
        let outcome = tokio::select! {
            _ = self.cancel.cancelled() => return Ok(Located::Unserved),
            outcome = request => outcome?,
        };
        let HeaderFetchOutcome::Headers(mut newest) = outcome else {
            return Ok(Located::Unserved);
        };
        let Some(number) = newest
            .first()
            .filter(|header| header.hash() == top)
            .map(|header| header.number)
        else {
            return Ok(Located::Unserved);
        };
        if number <= seam.0 {
            return self.sync_head_in_files(number).await;
        }
        newest.retain(|header| header.number > seam.0);
        let reaches_seam = newest
            .last()
            .is_some_and(|oldest| oldest.number.checked_sub(1) == Some(seam.0));
        if reaches_seam {
            // The reply leaves nothing to download: this stores its headers.
            self.descend(newest, delivered).await
        } else {
            Ok(Located::Above { newest, delivered })
        }
    }

    /// Whether the sync head is known to be above the seam, when `located`, a look, did not
    /// find the link: peers served headers above the seam that lead to it, or what the node
    /// holds tells its height (see [`sync_head_header`]). A sync head at or below the seam is
    /// settled by the look itself.
    async fn sync_head_above_seam(&self, located: &Located) -> Result<bool, SyncError> {
        if matches!(located, Located::Above { .. }) {
            return Ok(true);
        }
        Ok(sync_head_header(&self.store, self.sync_head)
            .await?
            .is_some_and(|header| header.number > self.seam.0))
    }

    /// Whether the files must wait for the headers above the seam, which `located`, a look, did
    /// not tie to them, however trusted they are: the database has to know the first
    /// proof-of-stake block before it stores any other, and only those headers tell it.
    async fn boundary_above_seam(&self, located: &Located) -> Result<bool, SyncError> {
        let seam = self.seam.0;
        match self.store.recorded_chain_history()? {
            Some(RecordedChainHistory::PostMergePending) => {}
            Some(RecordedChainHistory::PostMerge { first_pos_block })
                if first_pos_block > self.executed.0 && first_pos_block <= seam => {}
            _ => return Ok(false),
        }
        let at_seam = self
            .history
            .blocking(move |files| Ok(files.lock().header(seam)?))
            .await?;
        if at_seam.difficulty.is_zero() {
            return Ok(false);
        }
        let sync_head = match (
            sync_head_header(&self.store, self.sync_head).await?,
            located,
        ) {
            (None, Located::Above { newest, .. }) => newest.first().cloned(),
            (known, _) => known,
        };
        Ok(sync_head.is_none_or(|header| header.difficulty.is_zero()))
    }

    /// The link when the files hold the sync head, looked for among their headers from the
    /// executed head to the seam: the files end there for this cycle. `None` when they do not
    /// hold it, or the search is cancelled.
    async fn sync_head_held(&self) -> Result<Option<Found>, SyncError> {
        let (sync_head, last) = (self.sync_head, self.seam.0);
        let first = self.executed.0.saturating_add(1);
        let cancel = self.cancel.clone();
        let held = self
            .history
            .blocking(move |files| files.find(sync_head, first, last, &cancel))
            .await?;
        Ok(held.map(|number| Found::RunsThrough(LinkedChain::ending_at((number, sync_head)))))
    }

    /// The link when the sync head is block `number`, no higher than the seam: the files end
    /// there for this cycle, and must hold it.
    async fn sync_head_in_files(&self, number: BlockNumber) -> Result<Located, SyncError> {
        if number <= self.executed.0 {
            return Ok(Located::Found(Found::NothingToRun));
        }
        let (_, in_files) = self
            .history
            .blocking(move |files| Ok(files.lock().header_links(number, number)?))
            .await?;
        if in_files != self.sync_head {
            return Err(SyncError::HistoryMismatch {
                number,
                in_files,
                in_chain: self.sync_head,
            });
        }
        Ok(Located::Found(Found::RunsThrough(LinkedChain::ending_at(
            (number, in_files),
        ))))
    }

    /// The link when the sync head's chain holds block `in_chain` at the seam, the headers
    /// after it up to `stored_top` stored, and `delivered` the blocks from there on.
    fn seam_is(
        &self,
        in_chain: H256,
        stored_top: (BlockNumber, H256),
        delivered: Vec<Block>,
    ) -> Result<Located, SyncError> {
        let (number, in_files) = self.seam;
        if in_chain != in_files {
            return Err(SyncError::HistoryMismatch {
                number,
                in_files,
                in_chain,
            });
        }
        Ok(Located::Found(Found::RunsThrough(LinkedChain {
            last: self.seam,
            stored_top,
            delivered,
        })))
    }

    /// Stores the headers from `newest` (newest first, above the seam) down to the block after
    /// the seam, downloading the ones it lacks. `delivered` are the blocks above them.
    async fn descend(
        &self,
        newest: Vec<BlockHeader>,
        delivered: Vec<Block>,
    ) -> Result<Located, SyncError> {
        let top = newest.first().ok_or(SyncError::NoBlocks)?;
        let top = (top.number, top.hash());
        // No block above the seam is executed while the files run, so none can end the
        // download early: the seam is the highest block it may find executed.
        let outcome = headers::download_header_chain(
            &self.peers,
            &self.store,
            &self.cancel,
            newest,
            self.seam,
            self.seam.0,
            self.sync_head,
            &HeaderDownloadConfig::PRODUCTION,
        )
        .await?;
        match outcome {
            HeaderChain::Ready { target, .. } => {
                info!(
                    target,
                    seam = self.seam.0,
                    "The headers above the local history files are stored and lead down to their last block"
                );
                self.seam_is(self.seam.1, top, delivered)
            }
            HeaderChain::ContinueFrom(in_chain) => self.seam_is(in_chain, top, delivered),
            HeaderChain::HeadExecuted => Ok(Located::Found(Found::NothingToRun)),
            HeaderChain::Paused => Ok(Located::Unserved),
        }
    }

    /// Goes on from `located` until the link is found, looking again at most `attempts` times
    /// when given. `None` when that was not enough, or the search is cancelled.
    async fn look_until_found(
        &self,
        mut located: Located,
        attempts: Option<u64>,
    ) -> Result<Option<Found>, SyncError> {
        let mut attempts_left = attempts;
        loop {
            if let Located::Above { newest, delivered } = located {
                located = unserved_if_recoverable(self.descend(newest, delivered).await)?;
            }
            if let Located::Found(found) = located {
                return Ok(Some(found));
            }
            match attempts_left.as_mut() {
                Some(0) => return Ok(None),
                Some(left) => *left = left.saturating_sub(1),
                None => {}
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return Ok(None),
                _ = tokio::time::sleep(HEADER_RETRY_DELAY) => {}
            }
            located = self.locate().await?;
        }
    }

    /// Goes on from `located` while trusted files execute. Once the sync head's chain is seen
    /// to run through them, the blocks far below its end need no journal entries any more:
    /// returns the guard that leaves them out, to hold until the files are done. A chain that
    /// contradicts the files, or ends below them, stops their execution through
    /// `execution_cancel`.
    async fn look_while_files_run(
        self,
        located: Located,
        execution_cancel: CancellationToken,
    ) -> Result<Option<StateHistorySkipGuard>, SyncError> {
        match self.look_until_found(located, None).await {
            Ok(Some(Found::RunsThrough(chain))) => {
                let next = self.store.get_latest_block_number()?.saturating_add(1);
                skip_journal_far_below_target(&self.store, next, chain.last.0).await
            }
            Ok(Some(Found::NothingToRun)) => {
                execution_cancel.cancel();
                Ok(None)
            }
            Ok(None) => Ok(None),
            Err(error) => {
                execution_cancel.cancel();
                Err(error)
            }
        }
    }
}

/// `located`, an error a later look may not meet counting as headers no peer served.
fn unserved_if_recoverable(located: Result<Located, SyncError>) -> Result<Located, SyncError> {
    match located {
        Err(error) if error.is_recoverable() => {
            warn!(%error, "Looking for the headers above the local history files failed");
            Ok(Located::Unserved)
        }
        located => located,
    }
}
