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
use crate::peer_handler::HeaderFetchOutcome;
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
pub(super) async fn sync_from_history<P: SyncPeers>(
    peers: &mut P,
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
async fn run_history<P: SyncPeers>(
    link: ChainLink<P>,
    peers: &mut P,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::eth::blocks::HashOrNumber;
    use crate::sync::full::{
        sync_cycle_full_with_target_and_history,
        test_chain::{ExecutableChain, HistoryFault, genesis_before_prague, new_node},
        test_peers::{TestPeerSpec, TestPeers},
    };
    use ethrex_storage::FullSyncHeadersCheckpoint;

    /// Peers that serve `chain`, few headers per reply, so a long stretch takes many.
    fn peers_of(chain: &ExecutableChain) -> TestPeers {
        let chain = chain.served();
        TestPeers::new(
            (1..=3)
                .map(|index| TestPeerSpec {
                    max_headers: 4,
                    ..TestPeerSpec::honest(index, chain.clone())
                })
                .collect(),
        )
    }

    fn nobody() -> TestPeers {
        TestPeers::new(Vec::new())
    }

    /// Asserts `error` says the files hold another block than the sync head's chain at block
    /// `at`, the node being of no use until the files are replaced.
    fn assert_mismatch(error: &SyncError, at: BlockNumber, files: H256, chain: H256) {
        assert!(
            matches!(
                error,
                SyncError::HistoryMismatch { number, in_files, in_chain }
                    if *number == at && *in_files == files && *in_chain == chain
            ),
            "{error}"
        );
        assert!(!error.is_recoverable());
    }

    struct Node {
        store: Store,
        blockchain: Arc<Blockchain>,
        diagnostics: Arc<RwLock<SyncDiagnostics>>,
        cancel: CancellationToken,
    }

    impl Node {
        async fn new() -> Self {
            Self::of(new_node().await)
        }

        fn of((store, blockchain): (Store, Arc<Blockchain>)) -> Self {
            Self {
                store,
                blockchain,
                diagnostics: Default::default(),
                cancel: CancellationToken::new(),
            }
        }

        /// A node that executed `chain` up to block `last` from trusted files.
        async fn executed(chain: &ExecutableChain, last: BlockNumber) -> Self {
            let node = Self::new().await;
            let (files, _) = chain.trusted_history(last, 8);
            let phase = node
                .history_phase(&nobody(), chain.hash(last), &files)
                .await;
            assert_eq!(
                phase.unwrap(),
                HistoryPhase::ExecutedThrough(last, chain.hash(last))
            );
            node
        }

        /// Puts the blocks `numbers` of `chain` where the consensus client's are kept.
        fn deliver(&self, chain: &ExecutableChain, numbers: std::ops::RangeInclusive<BlockNumber>) {
            for number in numbers {
                self.store
                    .add_pending_block(chain.block(number).clone())
                    .unwrap();
            }
        }

        /// Leaves the node the headers `numbers` of `chain`, as a header download interrupted
        /// below the first of them does. Returns their checkpoint.
        async fn store_headers(
            &self,
            chain: &ExecutableChain,
            numbers: std::ops::RangeInclusive<BlockNumber>,
        ) -> FullSyncHeadersCheckpoint {
            let (low, high) = (*numbers.start(), *numbers.end());
            let checkpoint = FullSyncHeadersCheckpoint {
                low_number: low,
                low_hash: chain.hash(low),
                low_parent_hash: chain.hash(low - 1),
                high_number: high,
                high_hash: chain.hash(high),
            };
            let headers = numbers
                .map(|number| chain.block(number).header.clone())
                .collect();
            self.store
                .add_fullsync_batch_with_checkpoint(headers, Some(checkpoint))
                .await
                .unwrap();
            checkpoint
        }

        fn head(&self) -> BlockNumber {
            self.store.get_latest_block_number().unwrap()
        }

        /// `sync_head` as the target of a forkchoice update nothing has superseded.
        fn target(&self, sync_head: H256) -> SyncTargetGuard {
            SyncTargetGuard::from_epoch(self.store.fcu_epoch(), sync_head)
        }

        async fn cycle(
            &self,
            peers: &TestPeers,
            sync_head: H256,
            history: &HistoryFiles,
        ) -> Result<(), SyncError> {
            sync_cycle_full_with_target_and_history(
                &mut peers.clone(),
                self.blockchain.clone(),
                self.cancel.clone(),
                sync_head,
                self.store.clone(),
                &self.diagnostics,
                self.target(sync_head),
                false,
                Some(history),
            )
            .await
        }

        async fn history_phase(
            &self,
            peers: &TestPeers,
            sync_head: H256,
            history: &HistoryFiles,
        ) -> Result<HistoryPhase, SyncError> {
            sync_from_history(
                &mut peers.clone(),
                &self.blockchain,
                &self.cancel,
                sync_head,
                &self.store,
                &self.diagnostics,
                history,
                &self.target(sync_head),
            )
            .await
        }
    }

    /// A cycle with history files SHALL execute every block they hold from them, each read
    /// once, and the blocks after them from peers, joined at the files' last block.
    #[tokio::test(flavor = "multi_thread")]
    async fn blocks_past_the_history_files_come_from_peers() {
        let chain = ExecutableChain::new(60).await;
        let (history, record) = chain.history(40, 16);
        let peers = peers_of(&chain);
        let node = Node::new().await;
        node.cycle(&peers, chain.hash(60), &history).await.unwrap();

        chain.assert_canonical_through(&node.store, 60);
        assert_eq!(record.reads(), [(1, 16), (17, 32), (33, 40)]);
        let mut from_peers: Vec<BlockNumber> = peers
            .body_requests()
            .into_iter()
            .flat_map(|(_, numbers)| numbers)
            .collect();
        from_peers.sort_unstable();
        assert_eq!(from_peers, (41..=60).collect::<Vec<_>>());
        assert_eq!(node.diagnostics.read().await.executed_head, 60);

        // The executed head is past the files: a later cycle reads none of them.
        node.cycle(&peers, chain.hash(60), &history).await.unwrap();
        assert_eq!(record.reads().len(), 3);
    }

    /// Files checked against trusted roots SHALL execute to their end with no peer to ask for
    /// the headers above, the consensus client's block telling the sync head is above them.
    #[tokio::test(flavor = "multi_thread")]
    async fn trusted_files_execute_without_peers() {
        let chain = ExecutableChain::new(24).await;
        let (history, _) = chain.trusted_history(20, 8);
        let node = Node::new().await;
        node.deliver(&chain, 24..=24);
        let phase = node
            .history_phase(&nobody(), chain.hash(24), &history)
            .await
            .unwrap();
        assert_eq!(phase, HistoryPhase::ExecutedThrough(20, chain.hash(20)));
        chain.assert_canonical_through(&node.store, 20);
    }

    /// Files nothing ties to the sync head's chain SHALL not execute, however well they check
    /// out on their own, and the cycle SHALL end with an error a later one may not meet. They
    /// SHALL execute once peers serve the headers that lead to them.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_nothing_vouches_for_are_not_executed() {
        let chain = ExecutableChain::new(24).await;
        let (history, record) = chain.history(20, 8);
        let node = Node::new().await;
        let error = node
            .cycle(&nobody(), chain.hash(24), &history)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                SyncError::HistoryUnauthenticated { first: 1, last: 20 }
            ),
            "{error}"
        );
        assert!(error.is_recoverable());
        chain.assert_canonical_through(&node.store, 0);
        assert!(record.reads().is_empty(), "{:?}", record.reads());

        node.cycle(&peers_of(&chain), chain.hash(24), &history)
            .await
            .unwrap();
        chain.assert_canonical_through(&node.store, 24);
    }

    /// Files that are the sync head's chain at their last block only, the ones before it being
    /// of another chain, SHALL be refused before any of their blocks executes.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_whose_blocks_do_not_lead_to_the_seam_are_refused() {
        let chain = ExecutableChain::new(30).await;
        let other = chain.fork_at(2, 30).await;
        let (history, record) = other.spliced(10, &chain).history(20, 4);
        let node = Node::new().await;
        let error = node
            .cycle(&peers_of(&chain), chain.hash(30), &history)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                SyncError::History(HistoryError::NotAChain { number: 11 })
            ),
            "{error}"
        );
        chain.assert_canonical_through(&node.store, 0);
        assert!(record.reads().is_empty(), "{:?}", record.reads());
    }

    /// A batch that is not the one whose headers were checked, the files having changed since,
    /// SHALL not execute even when it continues the blocks before it.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_that_change_after_their_headers_were_checked_are_refused() {
        let chain = ExecutableChain::new(30).await;
        let other = chain.fork_at(10, 30).await;
        let replaced = HistoryFault::Replaced(12, other.blocks.clone());
        let (history, _) = chain.history_with(30, 8, replaced);
        let node = Node::new().await;
        let error = node
            .cycle(&peers_of(&chain), chain.hash(30), &history)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, SyncError::History(error) if error.to_string().contains("changed")),
            "{error}"
        );
        chain.assert_canonical_through(&node.store, 8);
    }

    /// When one reply leads from the sync head to the files' last block, its headers SHALL be
    /// the ones the cycle goes on with: no header is asked for twice.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_reply_down_to_the_files_is_the_only_header_request() {
        let chain = ExecutableChain::new(60).await;
        let sync_head = chain.hash(60);
        for trusted in [false, true] {
            let peers = TestPeers::honest(2, &chain.served());
            let (history, _) = if trusted {
                chain.trusted_history(40, 16)
            } else {
                chain.history(40, 16)
            };
            let node = Node::new().await;
            node.cycle(&peers, sync_head, &history).await.unwrap();
            chain.assert_canonical_through(&node.store, 60);
            let requests = peers.header_requests();
            assert_eq!(requests.len(), 1, "{requests:?}");
            assert_eq!(requests[0].start, HashOrNumber::Hash(sync_head));
        }
    }

    /// Files that hold blocks past the sync head SHALL execute up to it and no further,
    /// however its height comes to be known, and go on from there with a later sync head.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_end_at_a_sync_head_below_their_last_block() {
        let chain = ExecutableChain::new(40).await;
        let reached = HistoryPhase::ExecutedThrough(26, chain.hash(26));
        let peers = peers_of(&chain);
        for (peers, delivered, trusted) in [
            (&peers, false, false),
            (&nobody(), true, false),
            (&peers, false, true),
            // Nothing tells the sync head's height: the files hold it.
            (&nobody(), false, true),
        ] {
            let (history, record) = if trusted {
                chain.trusted_history(40, 8)
            } else {
                chain.history(40, 8)
            };
            let node = Node::new().await;
            if delivered {
                node.deliver(&chain, 26..=26);
            }
            let phase = node.history_phase(peers, chain.hash(26), &history).await;
            assert_eq!(phase.unwrap(), reached);
            chain.assert_canonical_through(&node.store, 26);

            node.cycle(&peers_of(&chain), chain.hash(40), &history)
                .await
                .unwrap();
            chain.assert_canonical_through(&node.store, 40);
            assert!(record.reads().contains(&(27, 34)), "{:?}", record.reads());
        }
    }

    /// Trusted files SHALL not execute while nothing tells the sync head's height and they do
    /// not hold it, as they would then become canonical past it: here a sync head on another
    /// branch below their last block, and one of their chain above it. Nothing is read, and a
    /// later cycle tries again.
    #[tokio::test(flavor = "multi_thread")]
    async fn trusted_files_do_not_run_past_a_sync_head_of_unknown_height() {
        let chain = ExecutableChain::new(40).await;
        let lower = chain.fork_at(10, 15).await;
        for sync_head in [lower.hash(15), chain.hash(40)] {
            let (history, record) = chain.trusted_history(30, 8);
            let node = Node::new().await;
            let error = node
                .history_phase(&nobody(), sync_head, &history)
                .await
                .unwrap_err();
            assert!(
                matches!(error, SyncError::HistoryUnbounded { first: 1, last: 30 }),
                "{error}"
            );
            assert!(error.is_recoverable());
            chain.assert_canonical_through(&node.store, 0);
            assert!(record.reads().is_empty(), "{:?}", record.reads());
        }
    }

    /// The headers an interrupted download from the sync head down left SHALL tell its height,
    /// with no peer and no block of the consensus client: trusted files below it execute to
    /// their end, the headers kept for a later cycle to go on from, and files that hold it
    /// execute up to it, trusted or not.
    #[tokio::test(flavor = "multi_thread")]
    async fn headers_of_an_interrupted_download_tell_the_sync_heads_height() {
        let chain = ExecutableChain::new(60).await;
        let (files, _) = chain.trusted_history(40, 8);
        let node = Node::new().await;
        let checkpoint = node.store_headers(&chain, 50..=60).await;
        let phase = node.history_phase(&nobody(), chain.hash(60), &files).await;
        assert_eq!(
            phase.unwrap(),
            HistoryPhase::ExecutedThrough(40, chain.hash(40))
        );
        chain.assert_canonical_through(&node.store, 40);
        assert_eq!(
            node.store.get_fullsync_headers_checkpoint().unwrap(),
            Some(checkpoint)
        );

        for files in [chain.history(40, 8).0, chain.trusted_history(40, 8).0] {
            let node = Node::new().await;
            node.store_headers(&chain, 20..=26).await;
            let phase = node.history_phase(&nobody(), chain.hash(26), &files).await;
            assert_eq!(
                phase.unwrap(),
                HistoryPhase::ExecutedThrough(26, chain.hash(26))
            );
            chain.assert_canonical_through(&node.store, 26);
        }

        // Headers from another block down tell nothing of the sync head.
        let node = Node::new().await;
        node.store_headers(&chain, 50..=59).await;
        let error = node
            .history_phase(&nobody(), chain.hash(60), &files)
            .await
            .unwrap_err();
        assert!(
            matches!(error, SyncError::HistoryUnbounded { first: 1, last: 40 }),
            "{error}"
        );
        chain.assert_canonical_through(&node.store, 0);
    }

    /// No block above the sync head SHALL be read: a damaged one right above it SHALL not keep
    /// the files from executing up to it, however its height comes to be known.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_damaged_block_above_the_sync_head_is_never_read() {
        let chain = ExecutableChain::new(40).await;
        let peers = peers_of(&chain);
        for (peers, delivered, trusted) in [
            (&peers, false, false),
            (&nobody(), true, false),
            // Nothing tells the sync head's height: the files hold it.
            (&nobody(), false, true),
        ] {
            let damaged = HistoryFault::Unreadable(4);
            let (history, record) = if trusted {
                chain.trusted_history_with(40, 8, damaged)
            } else {
                chain.history_with(40, 8, damaged)
            };
            let node = Node::new().await;
            if delivered {
                node.deliver(&chain, 3..=3);
            }
            let phase = node.history_phase(peers, chain.hash(3), &history).await;
            assert_eq!(
                phase.unwrap(),
                HistoryPhase::ExecutedThrough(3, chain.hash(3))
            );
            chain.assert_canonical_through(&node.store, 3);
            assert_eq!(record.reads(), [(1, 3)]);
        }
    }

    /// A sync head below the files' last block that is not the block they hold there SHALL be
    /// refused before anything executes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_head_the_files_contradict_is_refused() {
        let chain = ExecutableChain::new(40).await;
        let fork = chain.fork_at(10, 25).await;
        for history in [chain.history(40, 8).0, chain.trusted_history(40, 8).0] {
            let node = Node::new().await;
            let error = node
                .cycle(&peers_of(&fork), fork.hash(25), &history)
                .await
                .unwrap_err();
            assert_mismatch(&error, 25, chain.hash(25), fork.hash(25));
            chain.assert_canonical_through(&node.store, 0);
        }
    }

    /// A sync head not above the executed blocks SHALL leave the files alone, and one they
    /// contradict there SHALL not replace what was executed from them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_head_below_the_executed_blocks_runs_nothing() {
        let chain = ExecutableChain::new(40).await;
        let fork = chain.fork_at(10, 15).await;
        let node = Node::executed(&chain, 20).await;
        let (history, record) = chain.history(40, 8);
        let phase = node
            .history_phase(&peers_of(&fork), fork.hash(15), &history)
            .await
            .unwrap();
        assert_eq!(phase, HistoryPhase::NotNeeded);
        assert!(record.reads().is_empty(), "{:?}", record.reads());
        let error = node
            .cycle(&peers_of(&fork), fork.hash(15), &history)
            .await
            .unwrap_err();
        assert_mismatch(&error, 15, chain.hash(15), fork.hash(15));
        chain.assert_canonical_through(&node.store, 20);

        // Its height known, no file past it is opened, to look for blocks to execute or to
        // compare the two chains.
        node.deliver(&fork, 15..=15);
        let (damaged, _) = chain.history_with(40, 8, HistoryFault::UnreadableFileFrom(21));
        let phase = node.history_phase(&nobody(), fork.hash(15), &damaged).await;
        assert_eq!(phase.unwrap(), HistoryPhase::NotNeeded);
        let error = node
            .cycle(&nobody(), fork.hash(15), &damaged)
            .await
            .unwrap_err();
        assert_mismatch(&error, 15, chain.hash(15), fork.hash(15));
    }

    /// Blocks from the consensus client that branch off below the files' last block SHALL be
    /// refused where the two overlap, before the files execute, after they did, and whether
    /// those blocks end above the files or among them.
    #[tokio::test(flavor = "multi_thread")]
    async fn delivered_blocks_that_contradict_the_files_are_refused() {
        let chain = ExecutableChain::new(30).await;
        let fork = chain.fork_at(10, 30).await;
        for (last, overlap) in [(30, 20), (15, 15)] {
            for history in [chain.history(20, 8).0, chain.trusted_history(20, 8).0] {
                let node = Node::new().await;
                node.deliver(&fork, 11..=last);
                let error = node
                    .cycle(&nobody(), fork.hash(last), &history)
                    .await
                    .unwrap_err();
                assert_mismatch(&error, overlap, chain.hash(overlap), fork.hash(overlap));
                chain.assert_canonical_through(&node.store, 0);
            }

            let node = Node::executed(&chain, 20).await;
            node.deliver(&fork, 11..=last);
            let (history, _) = chain.history(20, 8);
            let error = node
                .cycle(&nobody(), fork.hash(last), &history)
                .await
                .unwrap_err();
            assert_mismatch(&error, overlap, chain.hash(overlap), fork.hash(overlap));
            chain.assert_canonical_through(&node.store, 20);
        }

        // Blocks that branch off above the files are a reorg like any other.
        let above = chain.fork_at(24, 30).await;
        let node = Node::executed(&chain, 20).await;
        let (history, _) = chain.history(20, 8);
        node.deliver(&chain, 21..=28);
        node.cycle(&nobody(), chain.hash(28), &history)
            .await
            .unwrap();
        node.deliver(&above, 25..=30);
        node.cycle(&nobody(), above.hash(30), &history)
            .await
            .unwrap();
        above.assert_canonical_through(&node.store, 30);
    }

    /// Blocks of the seeded journal of [`with_journal`].
    const JOURNALED: BlockNumber = 8;

    /// A node that executed `chain` up to block [`JOURNALED`], with a journal entry for each
    /// block.
    async fn with_journal(chain: &ExecutableChain) -> Node {
        let node = Node::executed(chain, JOURNALED).await;
        for number in 1..=JOURNALED {
            node.store
                .put_state_history_entry_for_test(number, &[])
                .unwrap();
        }
        node
    }

    fn lowest_journal_entry(node: &Node) -> Option<BlockNumber> {
        node.store.lowest_state_history_block_number().unwrap()
    }

    /// Journal entries SHALL only go for files that continue the executed blocks and that the
    /// sync head's chain runs through, and none within the margin of where that chain is known
    /// to be: files refused, files past the sync head and files only their roots vouch for
    /// leave the journal whole.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_journal_goes_only_once_the_files_are_tied_to_the_sync_head() {
        let chain = ExecutableChain::new(1_100).await;
        let fork = chain.fork_at(JOURNALED, 30).await;

        let other_files = chain.fork_at(4, 20).await;
        let node = with_journal(&chain).await;
        // As many blocks as `chain`'s files, not building on the executed ones.
        let (files, _) = other_files.spliced(20, &chain).history(1_100, 8);
        let error = node
            .cycle(&peers_of(&chain), chain.hash(1_100), &files)
            .await
            .unwrap_err();
        assert_mismatch(&error, JOURNALED, other_files.hash(8), chain.hash(8));
        assert_eq!(lowest_journal_entry(&node), Some(1));

        for files in [
            chain.history(1_100, 64).0,
            chain.trusted_history(1_100, 64).0,
        ] {
            let node = with_journal(&chain).await;
            let error = node
                .cycle(&peers_of(&fork), fork.hash(30), &files)
                .await
                .unwrap_err();
            assert_mismatch(&error, 30, chain.hash(30), fork.hash(30));
            assert_eq!(lowest_journal_entry(&node), Some(1), "another chain");

            let phase = node
                .history_phase(&peers_of(&chain), chain.hash(50), &files)
                .await;
            assert_eq!(
                phase.unwrap(),
                HistoryPhase::ExecutedThrough(50, chain.hash(50))
            );
            assert_eq!(lowest_journal_entry(&node), Some(1), "a sync head nearby");
        }

        let node = with_journal(&chain).await;
        let (files, _) = chain.history(1_100, 64);
        node.cycle(&nobody(), H256::repeat_byte(9), &files)
            .await
            .unwrap_err();
        assert_eq!(lowest_journal_entry(&node), Some(1), "nothing vouches");
        let (files, _) = chain.trusted_history(1_100, 64);
        node.history_phase(&nobody(), H256::repeat_byte(9), &files)
            .await
            .unwrap_err();
        assert_eq!(
            lowest_journal_entry(&node),
            Some(1),
            "no height bounds them"
        );
        // The consensus client's block tells the sync head is above the files, which nothing
        // ties to it but their roots.
        node.deliver(&chain, 1_100..=1_100);
        let (files, _) = chain.trusted_history(1_090, 64);
        node.history_phase(&nobody(), chain.hash(1_100), &files)
            .await
            .unwrap();
        chain.assert_canonical_through(&node.store, 1_090);
        assert_eq!(lowest_journal_entry(&node), Some(1), "only the roots vouch");

        // So do the headers of an interrupted download, which tie the files to it only once
        // they lead down to them.
        for (lowest_header, kept) in [(1_095, true), (1_091, false)] {
            let node = with_journal(&chain).await;
            node.store_headers(&chain, lowest_header..=1_100).await;
            let (files, _) = chain.trusted_history(1_090, 64);
            node.history_phase(&nobody(), chain.hash(1_100), &files)
                .await
                .unwrap();
            chain.assert_canonical_through(&node.store, 1_090);
            assert_eq!(
                lowest_journal_entry(&node) == Some(1),
                kept,
                "headers from block {lowest_header} on"
            );
        }

        let node = with_journal(&chain).await;
        let (files, _) = chain.history(1_100, 64);
        node.cycle(&peers_of(&chain), chain.hash(1_100), &files)
            .await
            .unwrap();
        chain.assert_canonical_through(&node.store, 1_100);
        let lowest = lowest_journal_entry(&node);
        assert!(
            lowest.is_none_or(|lowest| lowest > 1_100 - 1_024),
            "{lowest:?}"
        );
    }

    /// While only their roots vouch for the files, every block SHALL have its state root
    /// checked: a wrong one in the middle of a batch is refused with the blocks before it
    /// canonical, and neither it nor any block after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_wrong_state_root_among_unlinked_blocks_is_refused() {
        // Enough blocks for those far below the end to be merkleized several at a time, were
        // the files tied to the sync head's chain.
        let last = 1_100;
        let good = ExecutableChain::on_genesis(genesis_before_prague(), last + 2).await;
        let wrong = good.with_state_root(20, H256::repeat_byte(0xbb));
        let (files, _) = wrong.trusted_history(last, 64);
        let node = Node::of(good.new_node().await);
        // A block of the consensus client tells the sync head is above the files, without
        // leading down to them.
        node.deliver(&wrong, last + 2..=last + 2);
        let error = node
            .history_phase(&nobody(), wrong.hash(last + 2), &files)
            .await
            .unwrap_err();
        assert!(matches!(error, SyncError::Chain(_)), "{error}");
        let head = node.head();
        assert!(head < 20, "{head}");
        good.assert_canonical_through(&node.store, head);
        for number in head + 1..=last {
            let canonical = node.store.get_canonical_block_hash_sync(number).unwrap();
            assert_eq!(canonical, None, "block {number}");
        }
    }

    /// A batch that cannot be read SHALL end the cycle with its error, the blocks before it
    /// canonical, and a later cycle SHALL carry on from the block after them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_damaged_file_stops_the_cycle_after_the_blocks_before_it() {
        let chain = ExecutableChain::new(40).await;
        let peers = peers_of(&chain);
        let node = Node::new().await;
        let (damaged, _) = chain.history_with(40, 8, HistoryFault::Unreadable(20));
        let error = node
            .cycle(&peers, chain.hash(40), &damaged)
            .await
            .unwrap_err();
        assert!(matches!(error, SyncError::History(_)), "{error}");
        assert!(!error.is_recoverable());
        chain.assert_canonical_through(&node.store, 16);

        let (repaired, record) = chain.history(40, 8);
        node.cycle(&peers, chain.hash(40), &repaired).await.unwrap();
        chain.assert_canonical_through(&node.store, 40);
        assert_eq!(record.reads(), [(17, 24), (25, 32), (33, 40)]);
    }

    /// A cancelled cycle SHALL stop the files without an error, leaving a canonical chain a
    /// later cycle carries on from.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_cycle_resumes_after_the_last_block_stored() {
        let chain = ExecutableChain::new(40).await;
        let peers = peers_of(&chain);
        let mut node = Node::new().await;
        let (history, _) =
            chain.history_with(40, 4, HistoryFault::Cancels(30, node.cancel.clone()));
        let phase = node
            .history_phase(&peers, chain.hash(40), &history)
            .await
            .unwrap();
        assert_eq!(phase, HistoryPhase::Stopped);
        let head = node.store.get_latest_block_number().unwrap();
        assert!(head < 40, "{head}");
        chain.assert_canonical_through(&node.store, head);

        node.cancel = CancellationToken::new();
        let (history, record) = chain.history(40, 4);
        node.cycle(&peers, chain.hash(40), &history).await.unwrap();
        chain.assert_canonical_through(&node.store, 40);
        assert_eq!(record.reads()[0].0, head + 1);
    }

    /// Files whose last block is not on the sync head's chain SHALL be refused before any of
    /// their blocks executes, whether the headers above reach it in one reply or in many.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_the_sync_heads_chain_leaves_are_refused() {
        let chain = ExecutableChain::new(20).await;
        for fork_last in [22, 60] {
            let fork = chain.fork_at(10, fork_last).await;
            let (history, _) = chain.history(20, 4);
            let node = Node::new().await;
            let error = node
                .cycle(&peers_of(&fork), fork.hash(fork_last), &history)
                .await
                .unwrap_err();
            assert_mismatch(&error, 20, chain.hash(20), fork.hash(20));
            chain.assert_canonical_through(&node.store, 0);
        }
    }

    /// A seam no peer served headers for while trusted files executed SHALL still be checked
    /// by the walk that follows.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_seam_is_checked_after_the_files_executed() {
        let chain = ExecutableChain::new(20).await;
        for fork_last in [22, 60] {
            let fork = chain.fork_at(10, fork_last).await;
            let (history, _) = chain.trusted_history(20, 8);
            let node = Node::new().await;
            node.deliver(&fork, fork_last..=fork_last);
            node.history_phase(&nobody(), fork.hash(fork_last), &history)
                .await
                .unwrap();
            chain.assert_canonical_through(&node.store, 20);
            let error = node
                .cycle(&peers_of(&fork), fork.hash(fork_last), &history)
                .await
                .unwrap_err();
            assert_mismatch(&error, 20, chain.hash(20), fork.hash(20));
            chain.assert_canonical_through(&node.store, 20);
        }
    }

    /// Files that do not continue the executed head SHALL be refused before any of their
    /// blocks runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_of_another_chain_than_the_database_are_refused() {
        let chain = ExecutableChain::new(12).await;
        let other = chain.fork_at(4, 12).await;
        let node = Node::executed(&chain, 8).await;
        for files in [other.history(12, 8).0, other.trusted_history(12, 8).0] {
            let error = node
                .history_phase(&nobody(), chain.hash(12), &files)
                .await
                .unwrap_err();
            assert_mismatch(&error, 8, other.hash(8), chain.hash(8));
            chain.assert_canonical_through(&node.store, 8);
        }
    }

    /// The link of files holding `chain` up to block `seam` to `sync_head`, on a fresh node.
    async fn link_of(
        chain: &ExecutableChain,
        seam: BlockNumber,
        peers: TestPeers,
        sync_head: H256,
    ) -> ChainLink<TestPeers> {
        let (store, _) = new_node().await;
        ChainLink {
            peers,
            store,
            history: chain.trusted_history(seam, 8).0,
            cancel: CancellationToken::new(),
            sync_head,
            executed: (0, chain.hash(0)),
            seam: (seam, chain.hash(seam)),
        }
    }

    /// A chain that does not run through the files' last block SHALL stop the execution of
    /// trusted files as soon as the headers show it, and so SHALL one that ends below the
    /// executed blocks; peers that serve no header SHALL not.
    #[tokio::test]
    async fn a_chain_the_files_do_not_lead_to_stops_them() {
        let chain = ExecutableChain::new(20).await;
        let look = async |link: ChainLink<TestPeers>| {
            let execution = CancellationToken::new();
            let result = link
                .look_while_files_run(Located::Unserved, execution.clone())
                .await;
            (result, execution.is_cancelled())
        };
        for fork_last in [15, 22, 60] {
            let fork = chain.fork_at(10, fork_last).await;
            let link = link_of(&chain, 20, peers_of(&fork), fork.hash(fork_last)).await;
            let (result, stopped) = look(link).await;
            let at = fork_last.min(20);
            assert_mismatch(&result.unwrap_err(), at, chain.hash(at), fork.hash(at));
            assert!(stopped);
        }

        let fork = chain.fork_at(2, 5).await;
        let mut link = link_of(&chain, 20, peers_of(&fork), fork.hash(5)).await;
        link.executed = (8, chain.hash(8));
        let (result, stopped) = look(link).await;
        assert!(result.unwrap().is_none() && stopped);

        let link = link_of(&chain, 20, nobody(), H256::repeat_byte(9)).await;
        let files_run_out = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            link.cancel.cancel();
        };
        let ((result, stopped), ()) = tokio::join!(look(link.clone()), files_run_out);
        assert!(result.unwrap().is_none() && !stopped);
    }

    /// Trusted files SHALL go without journal entries for the blocks far below their end from
    /// the moment the sync head's chain is seen to run through them, not before.
    #[tokio::test]
    async fn the_journal_is_skipped_once_the_link_is_found() {
        let chain = ExecutableChain::new(1_100).await;
        let peers = peers_of(&chain);
        let mut link = link_of(&chain, 1_090, peers, chain.hash(1_100)).await;
        link.cancel.cancel();
        let execution = CancellationToken::new();
        let skip = link
            .clone()
            .look_while_files_run(Located::Unserved, execution.clone())
            .await;
        assert!(skip.unwrap().is_none());
        assert!(!link.store.is_skipping_state_history_for(1));

        link.cancel = CancellationToken::new();
        let store = link.store.clone();
        let skip = link
            .look_while_files_run(Located::Unserved, execution.clone())
            .await
            .unwrap();
        assert!(skip.is_some() && !execution.is_cancelled());
        assert!(store.is_skipping_state_history_for(1_090 - 1_024));
        assert!(!store.is_skipping_state_history_for(1_090 - 1_023));
        drop(skip);
        assert!(!store.is_skipping_state_history_for(1));
    }

    /// The headers above the files SHALL be stored down to their last block while they
    /// execute, so the cycle has none left to download.
    #[tokio::test(flavor = "multi_thread")]
    async fn headers_above_the_files_are_ready_when_they_run_out() {
        let chain = ExecutableChain::new(60).await;
        let link = link_of(&chain, 20, peers_of(&chain), chain.hash(60)).await;
        let found = link.look_until_found(Located::Unserved, Some(1)).await;
        let linked = LinkedChain {
            last: (20, chain.hash(20)),
            stored_top: (60, chain.hash(60)),
            delivered: Vec::new(),
        };
        assert_eq!(found.unwrap(), Some(Found::RunsThrough(linked)));
        let store = link.store;
        let reached = headers::cached_chain_reaches(&store, chain.hash(60), link.seam)
            .await
            .unwrap();
        assert_eq!(reached, Some(60));
        for number in 21..=60 {
            let header = store.get_fullsync_header(number).unwrap().unwrap();
            assert_eq!(header.hash(), chain.hash(number));
        }
        assert!(store.get_fullsync_header(20).unwrap().is_none());
    }
}
