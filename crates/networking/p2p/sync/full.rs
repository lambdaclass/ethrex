//! Full sync implementation
//!
//! This module contains the logic for full synchronization mode where all blocks
//! are fetched via p2p eth requests and executed to rebuild the state.

use std::cmp::min;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ethrex_blockchain::{BatchBlockProcessingFailure, Blockchain, error::ChainError};
use ethrex_common::{
    H256, InvalidBlockError,
    types::{Block, BlockHeader, InvalidBlockHeaderError, block_access_list::BlockAccessList},
};
use ethrex_storage::{DB_COMMIT_THRESHOLD, Store};
use tokio::sync::RwLock;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::peer_handler::{
    BlockBodiesOutcome, BlockRequestOrder, HeaderFetchOutcome, InvalidCommittedBody, PeerHandler,
};
use crate::snap::constants::{
    MAX_BLOCK_BODIES_TO_REQUEST, MAX_BODY_FETCH_ATTEMPTS, MAX_HEADER_FETCH_ATTEMPTS,
};

use super::{EXECUTE_BATCH_SIZE, SyncDiagnostics, SyncError};

/// Forkchoice heads older than this (in seconds) trigger a "consensus is behind"
/// warning during sync. A synced consensus client always advertises a head only
/// a few seconds old, so a large age means the consensus client itself is lagging
/// chain head and is the sync bottleneck.
const STALE_FORKCHOICE_HEAD_SECS: u64 = 1800;

/// Distance (in blocks) below which the node is considered to be following head.
/// Below this we suppress the per-cycle sync-target logging to avoid noise on an
/// already-synced node, which runs a sync cycle on every slot.
const FOLLOW_DISTANCE: u64 = 8;

/// Sentinel custom error message returned by [`run_blocks_pipeline`] when a speculative
/// full-sync batch is cancelled because an authoritative FCU advanced `fcu_epoch`.
const FULL_SYNC_SUPERSEDED_MSG: &str = "full sync batch superseded";

/// Peers asked for the same header before an ancestry walk gives up on it. The walk starts at
/// the head the consensus client announced moments ago, which a random peer may not have yet.
/// One more peer, asked after the store is checked again, covers a head still propagating.
/// Callers that run the walk again multiply this bound, so a header nobody serves costs at most
/// one extra request per walk.
const MAX_ANCESTRY_PEER_ATTEMPTS: usize = 2;

/// The most blocks a cycle that `engine_newPayload` started executes on top of the canonical
/// chain. Without a forkchoice update they stay out of it, and their state stays in memory: only
/// canonical state goes to disk. This bounds that memory.
const MAX_UNPUBLISHED_BLOCKS: usize = 4 * DB_COMMIT_THRESHOLD;

/// Wait between two peers asked for the same ancestry header, so the head can propagate.
const ANCESTRY_PEER_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Render a duration in seconds as a compact human string, e.g. "13d 4h".
fn humanize_secs(secs: u64) -> String {
    if secs < 60 {
        return "< 1m".to_string();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Request block bodies for `headers`, retrying with backoff when peers don't serve them.
///
/// Mirrors the header-fetch resilience loop: peers transiently failing to return bodies
/// (a `None` from `request_block_bodies`) is not a fatal condition, especially on a
/// degraded network. Returns `Ok(None)` only after all attempts are exhausted, signalling
/// the caller to stop the cycle gracefully and wait for a fresh sync head rather than
/// aborting the whole cycle with an error (which would discard the downloaded headers and
/// re-walk them from scratch on every retry).
///
/// A header proven invalid by its body is an answer, not a failure: it is returned at once.
async fn request_bodies_with_retry(
    peers: &mut PeerHandler,
    headers: &[BlockHeader],
    cancel_token: &CancellationToken,
) -> Result<Option<BlockBodiesOutcome>, SyncError> {
    for attempt in 1..=MAX_BODY_FETCH_ATTEMPTS {
        if cancel_token.is_cancelled() {
            return Ok(None);
        }
        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Ok(None),
            res = peers.request_block_bodies(headers) => res?,
        };
        if outcome.is_some() {
            return Ok(outcome);
        }
        // On the final attempt don't log "retrying" or sleep: the loop is about to give up.
        // The caller emits the "bodies unavailable after retries" message. Mirrors the
        // header-fetch loop, which checks the limit before sleeping.
        if attempt == MAX_BODY_FETCH_ATTEMPTS {
            break;
        }
        let from = headers.first().map(|h| h.number).unwrap_or_default();
        let to = headers.last().map(|h| h.number).unwrap_or_default();
        let eth_capable_peers = peers.eth_capable_peer_count().await;
        warn!(
            eth_capable_peers,
            from,
            to,
            "Failed to fetch block bodies (attempt {attempt}/{MAX_BODY_FETCH_ATTEMPTS}), retrying in 2s"
        );
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Ok(None),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
    Ok(None)
}

/// The blocks downloaded for one batch of headers, in chain order.
struct DownloadedBatch {
    /// The batch's blocks, up to the invalid one if there is one.
    blocks: Vec<Block>,
    /// Whether `blocks` reaches the newest downloaded header.
    final_batch: bool,
    invalid: Option<InvalidSuffix>,
    /// The numbers of the headers the store holds for the batches after this one. Empty when
    /// the headers were kept in memory.
    later_batches: Range<u64>,
}

/// The rest of a run of the chain from a block that its header or its body proves invalid.
struct InvalidSuffix {
    /// Why that block is invalid.
    error: SyncError,
    /// The parent of that block.
    parent_hash: H256,
    /// The hashes of that block and of the later ones, which build on it, in chain order.
    hashes: Vec<H256>,
}

impl InvalidSuffix {
    fn from_body(body: InvalidCommittedBody, hashes: Vec<H256>) -> Self {
        Self {
            parent_hash: body.header.parent_hash,
            error: body.into(),
            hashes,
        }
    }
}

/// The number of the block after block `number`.
fn next_block_number(number: u64) -> Result<u64, SyncError> {
    number
        .checked_add(1)
        .ok_or(SyncError::BlockNumberOverflow(number))
}

/// Where the numbers of `headers`, a run of the chain from newest to oldest, stop being
/// consecutive: the position of the oldest header whose child does not have the next number,
/// or `headers.len()` if that is the last one's parent. `child` and `parent` are the numbers
/// of the first one's child and the last one's parent, if known.
///
/// Nothing a peer's headers are checked against speaks of their numbers. Such a child is
/// invalid, whoever served it, and so is every block on top of it.
fn number_gap(headers: &[BlockHeader], child: Option<u64>, parent: Option<u64>) -> Option<usize> {
    let numbers = || headers.iter().map(|header| Some(header.number));
    let children = std::iter::once(child).chain(numbers());
    let parents = numbers().chain(std::iter::once(parent));
    parents
        .zip(children)
        .enumerate()
        .filter(|(_, numbers)| match numbers {
            (Some(parent), Some(child)) => parent.checked_add(1) != Some(*child),
            _ => false,
        })
        .map(|(position, _)| position)
        .last()
}

/// The hashes of the stored headers of the blocks `numbers`, a run of the chain. The first
/// one's parent SHALL be `parent_hash`, which becomes the last one's hash.
///
/// Fails if a header is missing or is not the child of the one before it, such as one that
/// another sync left.
async fn staged_hashes(
    store: &Store,
    numbers: Range<u64>,
    parent_hash: &mut H256,
) -> Result<Vec<H256>, SyncError> {
    let count = numbers.end.saturating_sub(numbers.start);
    let headers = store.read_fullsync_batch(numbers.start, count).await?;
    headers
        .into_iter()
        .zip(numbers)
        .map(|(header, number)| {
            let header = header
                .filter(|header| header.number == number && header.parent_hash == *parent_hash)
                .ok_or(SyncError::MissingFullsyncBatch)?;
            *parent_hash = header.hash();
            Ok(*parent_hash)
        })
        .collect()
}

/// Splits `numbers` into runs of at most [`EXECUTE_BATCH_SIZE`].
fn batches(numbers: Range<u64>) -> impl Iterator<Item = Range<u64>> {
    let size = u64::try_from(*EXECUTE_BATCH_SIZE).unwrap_or(u64::MAX);
    let end = numbers.end;
    numbers
        .step_by(*EXECUTE_BATCH_SIZE)
        .map(move |start| start..start.saturating_add(size).min(end))
}

/// The blocks above block `parent_hash`, from a child whose number does not follow it up to the
/// sync head: `above`, headers from newest to oldest, the stored headers of the blocks
/// `staged`, `pending_blocks`, and `later`.
async fn suffix_above_gap(
    store: &Store,
    parent_hash: H256,
    above: &[BlockHeader],
    staged: Range<u64>,
    pending_blocks: Vec<Block>,
    later: Option<InvalidSuffix>,
) -> Result<InvalidSuffix, SyncError> {
    let mut hashes: Vec<H256> = above.iter().rev().map(BlockHeader::hash).collect();
    let mut previous = hashes.last().copied().unwrap_or(parent_hash);
    for batch in batches(staged) {
        hashes.extend(staged_hashes(store, batch, &mut previous).await?);
    }
    hashes.extend(pending_blocks.iter().map(Block::hash));
    hashes.extend(later.into_iter().flat_map(|later| later.hashes));
    Ok(InvalidSuffix {
        error: ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
            InvalidBlockHeaderError::BlockNumberNotOneGreater,
        ))
        .into(),
        parent_hash,
        hashes,
    })
}

/// Downloads the bodies of `headers`, a run of the chain in ascending order.
///
/// Once a header is proven invalid the later ones are not worth a body, but the earlier ones
/// still are, even those the answering peer skipped: a block can only be reported invalid
/// together with its latest valid ancestor, which takes executing every block before it.
///
/// `invalid` holds the blocks after `headers` if their headers already prove them invalid.
///
/// `Ok(None)` when cancelled, or when no peer served some body after all retries.
#[allow(clippy::indexing_slicing)]
async fn download_batch(
    peers: &mut PeerHandler,
    mut headers: Vec<BlockHeader>,
    mut invalid: Option<InvalidSuffix>,
    final_batch: bool,
    later_batches: Range<u64>,
    cancel_token: &CancellationToken,
) -> Result<Option<DownloadedBatch>, SyncError> {
    let mut blocks = Vec::with_capacity(headers.len());
    while !headers.is_empty() {
        let end = min(MAX_BLOCK_BODIES_TO_REQUEST, headers.len());
        let bodies = match request_bodies_with_retry(peers, &headers[..end], cancel_token).await? {
            Some(BlockBodiesOutcome::Bodies(bodies)) => bodies,
            Some(BlockBodiesOutcome::InvalidBlock {
                valid_prefix,
                invalid: body,
            }) => {
                let invalid_hash = body.header.hash();
                let position = headers
                    .iter()
                    .position(|header| header.hash() == invalid_hash)
                    .ok_or(SyncError::InvalidRangeReceived)?;
                let mut hashes: Vec<H256> = headers
                    .drain(position..)
                    .map(|header| header.hash())
                    .collect();
                if let Some(later) = invalid.take() {
                    hashes.extend(later.hashes);
                }
                invalid = Some(InvalidSuffix::from_body(body, hashes));
                valid_prefix
            }
            None => {
                if !cancel_token.is_cancelled() {
                    // Bodies unavailable after retries: stop gracefully so the executor
                    // finishes what it has and the cycle ends without an error. The next
                    // forkchoice head will trigger a fresh attempt.
                    let eth_capable_peers = peers.eth_capable_peer_count().await;
                    warn!(
                        eth_capable_peers,
                        "Block bodies unavailable from peers after retries; pausing full sync until a new forkchoice head arrives"
                    );
                }
                return Ok(None);
            }
        };
        debug!("Obtained: {} block bodies", bodies.len());
        blocks.extend(
            headers
                .drain(..bodies.len())
                .zip(bodies)
                .map(|(header, body)| Block { header, body }),
        );
    }
    Ok(Some(DownloadedBatch {
        blocks,
        final_batch: final_batch && invalid.is_none(),
        invalid,
        later_batches,
    }))
}

/// How far [`record_invalid_chain`] got.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvalidChainRecord {
    /// Every block is recorded.
    Complete,
    /// The node shut down before the blocks of some later batch were recorded.
    Interrupted,
}

/// Records the blocks from an invalid one up to the sync head as invalid, so the Engine API
/// answers `INVALID` with `last_valid_hash` for any of them.
///
/// `batch` holds the last blocks of the invalid one's batch, up to its newest, `later_batches`
/// the numbers of the later downloaded headers, which the store holds, and `blocks_above` the
/// blocks after those. The sync head goes first: it is the block the consensus client asks
/// about.
///
/// The stored headers are all that tells which blocks the later batches hold, so they are
/// removed only once every block is recorded. A header missing among them is an error: the
/// blocks from it on would pass for unknown ones.
async fn record_invalid_chain(
    store: &Store,
    last_valid_hash: H256,
    batch: Vec<H256>,
    later_batches: Range<u64>,
    blocks_above: &[H256],
    sync_head: H256,
    cancel_token: &CancellationToken,
) -> Result<InvalidChainRecord, SyncError> {
    let mut parent_hash = batch.last().copied().ok_or(SyncError::NoBlocks)?;
    let hashes = std::iter::once(sync_head)
        .chain(batch)
        .chain(blocks_above.iter().copied());
    for hash in hashes {
        store
            .set_latest_valid_ancestor(hash, last_valid_hash)
            .await?;
    }
    for numbers in batches(later_batches) {
        if cancel_token.is_cancelled() {
            return Ok(InvalidChainRecord::Interrupted);
        }
        for hash in staged_hashes(store, numbers, &mut parent_hash).await? {
            store
                .set_latest_valid_ancestor(hash, last_valid_hash)
                .await?;
        }
    }
    store.clear_fullsync_headers().await?;
    Ok(InvalidChainRecord::Complete)
}

/// A block is a valid full-sync resume point only if it is canonical AND its post-state is
/// present on disk. Canonical-but-stateless blocks (e.g. a head canonicalized by an FCU
/// before its state was computed; see `apply_fork_choice`) are NOT resume points: building
/// on them fails forever with `state root missing`, so full sync must keep and re-execute
/// them rather than skip them as "already canonical".
fn has_executable_block_state(store: &Store, header: &BlockHeader) -> Result<bool, SyncError> {
    if store.is_inline_merkle_v2() {
        Ok(
            store.inline_merkle_v2_can_extend_block(
                header.number,
                header.hash(),
                header.state_root,
            ),
        )
    } else {
        Ok(store.can_extend_state_root(header.state_root)?)
    }
}

pub fn is_resume_point(store: &Store, header: &BlockHeader) -> Result<bool, SyncError> {
    let hash = header.hash();
    Ok(!store.try_is_block_stashed_accepted(hash)?
        && store.is_canonical_sync(hash)?
        && has_executable_block_state(store, header)?)
}

/// Whether the forkchoice head is already executed locally: its header is known, it is
/// canonical or was executed here, and its post-state is reachable. When true there is nothing left for a full-sync cycle to do —
/// the block arrived through `engine_newPayload`, typically racing the FCU that triggered
/// the cycle. Post-ePBS consensus clients move their forkchoice head to a payload hash
/// learned from a bid before the payload itself is delivered to the EL, so this race is a
/// steady-state occurrence, not a corner case. Canonicality is deliberately not required:
/// right after `engine_newPayload` executes the block, the follow-up FCU that would
/// canonicalize it has not been applied yet.
pub fn sync_head_executed(store: &Store, sync_head: H256) -> Result<bool, SyncError> {
    // Read the header BEFORE checking `is_block_stashed_accepted` so this matches the
    // mark-before-persist ordering in `stash_accepted_block`: a concurrent stash that marks
    // and then writes the header cannot slip between a negative marker check and a header hit.
    let Some(header) = store.get_block_header_by_hash(sync_head)? else {
        return Ok(false);
    };
    if store.try_is_block_stashed_accepted(sync_head)? {
        return Ok(false);
    }
    // A reachable state root alone does not show this block was executed: a header can
    // claim a root another block produced. Require that the block is canonical or was
    // executed here, as the engine API does, and that its state root is extendable.
    let has_state = if store.is_inline_merkle_v2() {
        store.has_block_state(&header)?
    } else {
        store.can_extend_state_root(header.state_root)?
    };
    Ok(store.is_block_validated(header.number, sync_head, header.state_root)? && has_state)
}

/// Hash-verified variant of [`sync_head_executed`] used by internal sync/recovery paths:
/// requires [`Store::is_block_validated`] (exact canonical match or validated trie layer) in
/// addition to extendable post-state, so an unexecuted header in `HEADERS` sharing another
/// block's materialized state root can never suppress recovery or short-circuit FullSync.
pub(crate) fn sync_head_executed_verified(
    store: &Store,
    sync_head: H256,
) -> Result<bool, SyncError> {
    if store.is_canonical_wal_sync_pending() {
        return Ok(false);
    }
    let Some(header) = store.get_block_header_by_hash(sync_head)? else {
        return Ok(false);
    };
    if !store.is_block_validated(header.number, sync_head, header.state_root)? {
        return Ok(false);
    }
    if store.is_inline_merkle_v2() {
        Ok(store.has_block_state(&header)?)
    } else {
        Ok(store.can_extend_state_root(header.state_root)?)
    }
}

/// Index of the first resume point in a single newest->oldest header batch, or `None` if the
/// batch contains none. The headers before that index are the missing blocks to execute; the
/// header at that index is our executed/state head. State is retained only for a recent window
/// down from the executed head (the layered store prunes older layers), so scanning newest->oldest
/// the first canonical+stateful header is exactly that head — the stateless prefix above it is the
/// not-yet-executed blocks, and everything below it within the retained window is also stateful.
///
/// Scanning the batch *interior* — rather than only checking the parent of the batch's oldest
/// header — is what stops the walk-back overshooting its own stateful head down to genesis when
/// that head sits in the middle of a batch (the batch's oldest block can be a canonical-but-
/// pruned block below the retained-state window, which is not a resume point).
///
/// Gated to batches whose oldest block is at/below `local_head`: a batch entirely above our head
/// is all unexecuted and cannot contain a resume point, so the per-header state lookups are
/// skipped for it, keeping the deep-sync walk cheap.
///
/// Cost: up to O(N) `has_state_root` probes for a batch of length N (256-1024 in production), but
/// typically 2-5 — the scan terminates at the state head, which sits at or just below the
/// not-yet-executed prefix. The pathological full-batch walk only happens when the state head is
/// far below the batch's newest header (a long canonical-but-stateless gap from an FCU-ahead-of-
/// execution window); each probe is a single MPT root lookup.
pub fn first_resume_point_in_batch(
    store: &Store,
    block_headers: &[BlockHeader],
    local_head: u64,
) -> Result<Option<usize>, SyncError> {
    let Some(oldest) = block_headers.last() else {
        return Ok(None);
    };
    if oldest.number > local_head {
        return Ok(None);
    }
    for (index, header) in block_headers.iter().enumerate() {
        if is_resume_point(store, header)? {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// Performs a full sync cycle — fetches and executes all blocks between current head and
/// `sync_head`, binding the cycle to the `target_fcu_epoch` captured when the sync target was
/// requested so any authoritative FCU arriving before or during the cycle (including no-op
/// reaffirmations) immediately supersedes it.
///
/// # Returns
///
/// Returns an error if the sync fails at any given step and aborts all active processes
/// Outcome of checking whether the current sync target positively descends from a candidate tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetAncestryOutcome {
    /// Positive cryptographic hash-linked proof that the current target at `approved_rev`
    /// equals or descends from the candidate tip.
    Approved(u64),
    /// Proven incompatibility at observed revision `rejected_rev`: the current target's
    /// hash-linked chain diverges from the candidate tip (different hash at
    /// `candidate_tip_number`, or target height strictly below `candidate_tip_number`).
    CompetingBranch(u64),
    /// Could not establish or disprove ancestry (authoritative `fcu_epoch` advanced,
    /// cancellation, cleared target, unavailable peer/header, or step/batch budget reached).
    Inconclusive,
}

/// Outcome of acquiring `Store::lock_fcu` for a Snap pivot publication.
pub(crate) enum SnapPivotLockOutcome {
    /// Holds `Store::lock_fcu` together with the exact approved revision validated under the lock.
    Approved(tokio::sync::OwnedMutexGuard<()>, u64),
    /// Revalidated under `Store::lock_fcu` at the same revision so checkpoint invalidation is
    /// serialized against concurrent Engine API target registration.
    CompetingBranch(tokio::sync::OwnedMutexGuard<()>),
    Inconclusive,
}

/// Cryptographically hash-linked ancestry prefix walked OUTSIDE `Store::lock_fcu` for a single
/// replacement revision `rev`, allowing subsequent chunks in a multi-chunk cycle to check
/// common-prefix membership in O(1) without repeating DB or P2P walks.
struct WalkedAncestryCache {
    rev: u64,
    max_height: u64,
    lowest_height: u64,
    lowest_hash: H256,
    chain: std::collections::HashMap<u64, H256>,
}

/// Tracks the active sync target `(target_rev, target_fcu_epoch, target_head)` so a running
/// full-sync cycle detects BOTH authoritative FCU epoch advances AND replacement `SYNCING`
/// FCU targets (`target_rev` advancing to a competing branch!).
#[derive(Clone)]
pub(crate) struct SyncTargetGuard {
    pub(crate) target_fcu_epoch: u64,
    pub(crate) target_rev: u64,
    pub(crate) target_head: H256,
    /// True iff this target came from an explicit Engine API `forkchoiceUpdated` (as opposed to
    /// a speculative `engine_newPayload` missing-parent download hint, which must never authorize
    /// destructive Snap recovery or canonical Snap pivot publication).
    pub(crate) is_explicit_fcu: bool,
    /// Highest replacement revision already proven (OUTSIDE `fcu_lock`) to extend this cycle's
    /// `target_head` so subsequent chunks avoid repeated walks and `fcu_lock` revalidation stays
    /// strictly O(1).
    verified_rev: Arc<std::sync::atomic::AtomicU64>,
    /// Cached hash-linked ancestry chain for the most recently walked replacement revision so
    /// multi-chunk common-prefix validation avoids repeated DB/P2P walks.
    walked_ancestry: Arc<std::sync::Mutex<Option<WalkedAncestryCache>>>,
    /// Resume-parent block number whose state was found missing when returning
    /// `SyncError::StateUnrecoverable` (`u64::MAX` when unset), so `Syncer` can revalidate that
    /// exact missing state under `Store::lock_fcu` before escalating to snap sync.
    unrecoverable_resume_parent: Arc<std::sync::atomic::AtomicU64>,
    /// Block number of `target_head` when returning `SyncError::StateUnrecoverable` (`u64::MAX`
    /// when unset), so `Syncer` can verify advancing descendant targets extend `target_head`
    /// before escalating to snap sync.
    unrecoverable_head_number: Arc<std::sync::atomic::AtomicU64>,
    /// Verified unexecuted header of `target_head` retained in memory across Full->Snap
    /// escalation (never inserted into `HEADERS` before Snap admission so `sync_head_executed`
    /// cannot misclassify an unexecuted block sharing a materialized state root).
    unrecoverable_fcu_head_header: Arc<std::sync::Mutex<Option<BlockHeader>>>,
    /// Revision terminally rejected for exceeding `--max-reorg-depth` (`u64::MAX` when unset),
    /// shared with `SyncManager` so repeated identical FCUs do not restart rejected work until
    /// a new target or authoritative FCU epoch arrives.
    reorg_rejected_rev: Arc<std::sync::atomic::AtomicU64>,
    cancel_token: CancellationToken,
    latest_target: Option<crate::sync_manager::SharedSyncTarget>,
}

impl SyncTargetGuard {
    pub(crate) fn from_epoch(target_fcu_epoch: u64, target_head: H256) -> Self {
        Self {
            target_fcu_epoch,
            target_rev: 0,
            target_head,
            is_explicit_fcu: true,
            verified_rev: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            walked_ancestry: Arc::new(std::sync::Mutex::new(None)),
            unrecoverable_resume_parent: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            unrecoverable_head_number: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            unrecoverable_fcu_head_header: Arc::new(std::sync::Mutex::new(None)),
            reorg_rejected_rev: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            cancel_token: CancellationToken::new(),
            latest_target: None,
        }
    }

    pub(crate) fn with_shared_target(
        target_fcu_epoch: u64,
        target_rev: u64,
        target_head: H256,
        is_explicit_fcu: bool,
        latest_target: crate::sync_manager::SharedSyncTarget,
    ) -> Self {
        Self {
            target_fcu_epoch,
            target_rev,
            target_head,
            is_explicit_fcu,
            verified_rev: Arc::new(std::sync::atomic::AtomicU64::new(target_rev)),
            walked_ancestry: Arc::new(std::sync::Mutex::new(None)),
            unrecoverable_resume_parent: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            unrecoverable_head_number: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            unrecoverable_fcu_head_header: Arc::new(std::sync::Mutex::new(None)),
            reorg_rejected_rev: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            cancel_token: CancellationToken::new(),
            latest_target: Some(latest_target),
        }
    }

    /// Returns `true` iff the current active sync target under `Store::lock_fcu` was authorized
    /// by an explicit Engine API `forkchoiceUpdated` (never a speculative `newPayload` hint).
    pub(crate) fn is_explicit_fcu_under_fcu_lock(
        &self,
        _fcu_guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> bool {
        match self.latest_target {
            Some(ref latest) => latest.load().is_explicit_fcu,
            None => self.is_explicit_fcu,
        }
    }

    /// Returns `true` iff the current active sync target under `Store::lock_fcu` is an explicit
    /// Engine API `forkchoiceUpdated` at `self.target_fcu_epoch` matching THIS cycle's target
    /// (`rev == target_rev`, `rev == verified_rev`, or `head == target_head`).
    ///
    /// Prevents a racing explicit FCU for an unrelated competing branch B from authorizing Snap
    /// header downloads or checkpoint writes for an earlier non-explicit download hint A.
    pub(crate) fn is_target_explicit_fcu_under_fcu_lock(
        &self,
        store: &Store,
        _fcu_guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> bool {
        if store.fcu_epoch() != self.target_fcu_epoch {
            return false;
        }
        match self.latest_target {
            Some(ref latest) => {
                let cur = **latest.load();
                cur.is_explicit_fcu
                    && !cur.head.is_zero()
                    && cur.epoch == self.target_fcu_epoch
                    && (cur.rev == self.target_rev
                        || cur.rev == self.verified_rev.load(std::sync::atomic::Ordering::Acquire)
                        || cur.head == self.target_head)
            }
            None => self.is_explicit_fcu,
        }
    }

    pub(crate) fn with_reorg_rejected_rev(
        mut self,
        shared: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        self.reorg_rejected_rev = shared;
        self
    }

    pub(crate) fn with_cancel_token(mut self, cancel_token: CancellationToken) -> Self {
        self.cancel_token = cancel_token;
        self
    }

    pub(crate) fn cancel_token(&self) -> &CancellationToken {
        &self.cancel_token
    }

    /// Rebinds this guard to a newly adopted target `(new_rev, new_head)` at the same `fcu_epoch`,
    /// allocating fresh per-target verification/ancestry/unrecoverable state so stale cached
    /// proofs from the previous target can never leak across a retarget or Snap->Full handoff.
    pub(crate) fn rebind_target(&mut self, new_rev: u64, new_head: H256) {
        self.target_rev = new_rev;
        self.target_head = new_head;
        self.verified_rev = Arc::new(std::sync::atomic::AtomicU64::new(new_rev));
        self.walked_ancestry = Arc::new(std::sync::Mutex::new(None));
        self.unrecoverable_resume_parent = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        self.unrecoverable_head_number = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        self.unrecoverable_fcu_head_header = Arc::new(std::sync::Mutex::new(None));
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    pub(crate) fn has_shared_target(&self) -> bool {
        self.latest_target.is_some()
    }

    pub(crate) fn current_rev(&self) -> u64 {
        self.latest_target
            .as_ref()
            .map(|latest| latest.load().rev)
            .unwrap_or(self.target_rev)
    }

    pub(crate) fn current_head(&self) -> H256 {
        self.latest_target
            .as_ref()
            .map(|latest| latest.load().head)
            .unwrap_or(self.target_head)
    }

    pub(crate) fn current_rev_and_head(&self) -> (u64, H256) {
        self.latest_target
            .as_ref()
            .map(|latest| {
                let state = latest.load();
                (state.rev, state.head)
            })
            .unwrap_or((self.target_rev, self.target_head))
    }

    pub(crate) fn mark_reorg_rejected(&self, rev: u64) {
        self.reorg_rejected_rev
            .store(rev, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn is_rev_reorg_rejected(&self, rev: u64) -> bool {
        let rejected = self
            .reorg_rejected_rev
            .load(std::sync::atomic::Ordering::Acquire);
        rejected != u64::MAX && rejected == rev
    }

    pub(crate) fn record_unrecoverable_context(
        &self,
        resume_parent_number: u64,
        head_number: u64,
        head_header: Option<BlockHeader>,
    ) {
        self.unrecoverable_resume_parent
            .store(resume_parent_number, std::sync::atomic::Ordering::Release);
        self.unrecoverable_head_number
            .store(head_number, std::sync::atomic::Ordering::Release);
        if let Ok(mut slot) = self.unrecoverable_fcu_head_header.lock() {
            *slot = head_header;
        }
    }

    pub(crate) fn unrecoverable_fcu_head_header(&self) -> Option<BlockHeader> {
        self.unrecoverable_fcu_head_header
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    pub(crate) fn unrecoverable_resume_parent(&self) -> Option<u64> {
        let num = self
            .unrecoverable_resume_parent
            .load(std::sync::atomic::Ordering::Acquire);
        (num != u64::MAX).then_some(num)
    }

    pub(crate) fn unrecoverable_head_number(&self) -> Option<u64> {
        let num = self
            .unrecoverable_head_number
            .load(std::sync::atomic::Ordering::Acquire);
        (num != u64::MAX).then_some(num)
    }

    /// Resolves ancestry OUTSIDE `Store::lock_fcu` proving that the current target is still
    /// `tip_hash` (at `tip_number`, assumed to lie on `self.target_head`'s chain) or
    /// demonstrably extends it, then acquires `Store::lock_fcu` and revalidates
    /// `(fcu_epoch, approved_rev)` in O(1).
    ///
    /// Used by FullSync unrecoverable-state checks and Snap escalation so advancing slots never
    /// starve recovery while competing branches are rejected.
    pub(crate) async fn acquire_fcu_if_extending(
        &self,
        store: &Store,
        peers: Option<&mut PeerHandler>,
        tip_hash: H256,
        tip_number: u64,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, SyncError> {
        Ok(self
            .acquire_fcu_if_extending_with_rev(store, peers, tip_hash, tip_number)
            .await?
            .map(|(guard, _)| guard))
    }

    /// Like [`Self::acquire_fcu_if_extending`], also returning the exact `approved_rev` validated
    /// under `Store::lock_fcu` so callers never sample a fresh revision later when publishing an
    /// earlier decision (such as `max_reorg_depth` rejection).
    #[allow(clippy::arithmetic_side_effects)]
    pub(crate) async fn acquire_fcu_if_extending_with_rev(
        &self,
        store: &Store,
        mut peers: Option<&mut PeerHandler>,
        tip_hash: H256,
        tip_number: u64,
    ) -> Result<Option<(tokio::sync::OwnedMutexGuard<()>, u64)>, SyncError> {
        const MAX_REVALIDATE_ATTEMPTS: usize = 4;
        for attempt in 0..MAX_REVALIDATE_ATTEMPTS {
            if self.cancel_token.is_cancelled() {
                return Ok(None);
            }
            let rev_before_walk = self.current_rev();
            let approved_rev = match self
                .resolve_eligibility_outside_lock_detailed(
                    store,
                    peers.as_deref_mut(),
                    tip_hash,
                    tip_number,
                    true,
                )
                .await?
            {
                TargetAncestryOutcome::Approved(approved_rev) => approved_rev,
                TargetAncestryOutcome::CompetingBranch(_) => return Ok(None),
                TargetAncestryOutcome::Inconclusive => {
                    // A newer target that arrived during the walk ended it; walk again from
                    // that target instead of giving up on a chain it may still extend.
                    if attempt + 1 < MAX_REVALIDATE_ATTEMPTS
                        && self.current_rev() != rev_before_walk
                        && self.may_retry_ancestry(store)
                    {
                        continue;
                    }
                    return Ok(None);
                }
            };
            let fcu_guard = store.lock_fcu().await;
            if self.cancel_token.is_cancelled() {
                return Ok(None);
            }
            if self.revalidate_under_fcu_lock(store, &fcu_guard, approved_rev) {
                return Ok(Some((fcu_guard, approved_rev)));
            }
            drop(fcu_guard);
            if attempt + 1 >= MAX_REVALIDATE_ATTEMPTS || store.fcu_epoch() != self.target_fcu_epoch
            {
                return Ok(None);
            }
        }
        Ok(None)
    }

    /// Candidate-specific ancestry check for Snap pivot publication: because `update_pivot` can
    /// refresh a pivot above or onto a different branch from the cycle's initial `target_head`
    /// (e.g. A -> B -> refreshed pivot P above A -> FCU back to A), this NEVER takes any
    /// `self.target_head` / `verified_rev` shortcut and requires cryptographic ancestry from the
    /// current target directly to `(pivot_hash, pivot_number)`.
    ///
    /// Distinguishes proven incompatibility ([`SnapPivotLockOutcome::CompetingBranch`], where
    /// incompatible checkpoints should be cleared) from transient/inconclusive failures
    /// ([`SnapPivotLockOutcome::Inconclusive`], where valid checkpoints must be preserved).
    #[allow(clippy::arithmetic_side_effects)]
    pub(crate) async fn acquire_fcu_for_snap_pivot(
        &self,
        store: &Store,
        mut peers: Option<&mut PeerHandler>,
        pivot_hash: H256,
        pivot_number: u64,
    ) -> Result<SnapPivotLockOutcome, SyncError> {
        const MAX_REVALIDATE_ATTEMPTS: usize = 8;
        const INCONCLUSIVE_RETRY_BASE_DELAY_MS: u64 = 250;
        let mut epoch_rx: Option<ethrex_storage::store::FcuEpochSubscription> = None;
        for attempt in 0..MAX_REVALIDATE_ATTEMPTS {
            if self.cancel_token.is_cancelled() || store.fcu_epoch() != self.target_fcu_epoch {
                return Ok(SnapPivotLockOutcome::Inconclusive);
            }
            let rev_before = self.current_rev();
            let outcome = self
                .resolve_eligibility_outside_lock_detailed(
                    store,
                    peers.as_deref_mut(),
                    pivot_hash,
                    pivot_number,
                    false,
                )
                .await?;
            match outcome {
                TargetAncestryOutcome::Approved(approved_rev) => {
                    let fcu_guard = tokio::select! {
                        biased;
                        _ = self.cancel_token.cancelled() => {
                            return Ok(SnapPivotLockOutcome::Inconclusive);
                        }
                        guard = store.lock_fcu() => guard,
                    };
                    if self.cancel_token.is_cancelled() {
                        return Ok(SnapPivotLockOutcome::Inconclusive);
                    }
                    if self.revalidate_under_fcu_lock(store, &fcu_guard, approved_rev) {
                        return Ok(SnapPivotLockOutcome::Approved(fcu_guard, approved_rev));
                    }
                    drop(fcu_guard);
                }
                TargetAncestryOutcome::CompetingBranch(rejected_rev) => {
                    // Revalidate the observed revision and explicit-FCU ownership under
                    // `Store::lock_fcu` so neither a stale negative result nor a non-explicit
                    // download hint can ever clear Snap checkpoints.
                    let fcu_guard = tokio::select! {
                        biased;
                        _ = self.cancel_token.cancelled() => {
                            return Ok(SnapPivotLockOutcome::Inconclusive);
                        }
                        guard = store.lock_fcu() => guard,
                    };
                    if self.cancel_token.is_cancelled() {
                        return Ok(SnapPivotLockOutcome::Inconclusive);
                    }
                    if self.revalidate_under_fcu_lock(store, &fcu_guard, rejected_rev) {
                        if self.is_explicit_fcu_under_fcu_lock(&fcu_guard) {
                            return Ok(SnapPivotLockOutcome::CompetingBranch(fcu_guard));
                        }
                        return Ok(SnapPivotLockOutcome::Inconclusive);
                    }
                    drop(fcu_guard);
                }
                TargetAncestryOutcome::Inconclusive => {
                    // Distinguish hard termination (cancellation, FCU epoch change, cleared
                    // target, or offline peerless lookup with unchanged target revision) from
                    // transient Mainnet conditions (a 12s slot tick advancing `cur_rev` mid-walk,
                    // or a single random P2P peer not yet having a newly arrived head block).
                    // Never discard a freshly built & verified Snap DB on a single transient miss.
                    let (cur_rev, cur_head) = self.current_rev_and_head();
                    let shared_epoch_mismatch = self
                        .latest_target
                        .as_ref()
                        .is_some_and(|latest| latest.load().epoch != self.target_fcu_epoch);
                    if self.cancel_token.is_cancelled()
                        || store.fcu_epoch() != self.target_fcu_epoch
                        || shared_epoch_mismatch
                        || cur_head.is_zero()
                        || attempt + 1 >= MAX_REVALIDATE_ATTEMPTS
                    {
                        return Ok(SnapPivotLockOutcome::Inconclusive);
                    }
                    if cur_rev != rev_before {
                        // Normal same-epoch 12s slot tick arrived mid-walk: retry immediately
                        // against the new target revision without sleeping.
                        continue;
                    }
                    if peers.is_none() {
                        // Offline lookup without P2P peers and unchanged target revision cannot
                        // resolve on retry; return immediately without delaying callers/tests.
                        return Ok(SnapPivotLockOutcome::Inconclusive);
                    }
                    let delay = Duration::from_millis(
                        INCONCLUSIVE_RETRY_BASE_DELAY_MS
                            .saturating_mul(u64::try_from(attempt + 1).unwrap_or(1)),
                    );
                    let rx = epoch_rx.get_or_insert_with(|| store.subscribe_fcu_epoch());
                    // Subscribe-then-recheck so an epoch bump racing subscription creation is
                    // never missed while waiting on `rx.changed()`.
                    if store.fcu_epoch() != self.target_fcu_epoch {
                        return Ok(SnapPivotLockOutcome::Inconclusive);
                    }
                    let sleep_fut = tokio::time::sleep(delay);
                    tokio::pin!(sleep_fut);
                    loop {
                        tokio::select! {
                            biased;
                            _ = self.cancel_token.cancelled() => {
                                return Ok(SnapPivotLockOutcome::Inconclusive);
                            }
                            changed = rx.changed() => {
                                if changed.is_err() || store.fcu_epoch() != self.target_fcu_epoch {
                                    return Ok(SnapPivotLockOutcome::Inconclusive);
                                }
                            }
                            () = &mut sleep_fut => {
                                break;
                            }
                        }
                    }
                }
            }
            if attempt + 1 >= MAX_REVALIDATE_ATTEMPTS || store.fcu_epoch() != self.target_fcu_epoch
            {
                return Ok(SnapPivotLockOutcome::Inconclusive);
            }
        }
        Ok(SnapPivotLockOutcome::Inconclusive)
    }

    /// Whether an inconclusive ancestry walk may run again: the cycle is not cancelled, no
    /// authoritative FCU advanced `fcu_epoch`, and the target is still a live head of that epoch.
    pub(crate) fn may_retry_ancestry(&self, store: &Store) -> bool {
        if self.cancel_token.is_cancelled() || store.fcu_epoch() != self.target_fcu_epoch {
            return false;
        }
        match self.latest_target {
            Some(ref latest) => {
                let cur = **latest.load();
                !cur.head.is_zero() && cur.epoch == self.target_fcu_epoch
            }
            None => !self.target_head.is_zero(),
        }
    }

    /// Strictly O(1) check under `Store::lock_fcu` for whether the active sync target has been
    /// superseded by an authoritative FCU or ANY replacement target (used before destructive
    /// transitions such as snap-sync escalation).
    pub(crate) fn is_replaced_under_fcu_lock(
        &self,
        store: &Store,
        _fcu_guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> bool {
        if store.fcu_epoch() != self.target_fcu_epoch {
            return true;
        }
        let Some(ref latest) = self.latest_target else {
            return false;
        };
        let cur = **latest.load();
        cur.rev != self.target_rev
            || cur.head != self.target_head
            || cur.epoch != self.target_fcu_epoch
            || cur.head.is_zero()
    }

    /// Strictly O(1) revalidation under `Store::lock_fcu` (ZERO database reads): confirms that
    /// `fcu_epoch` has not advanced and `latest_target.rev` is still the exact `approved_rev`
    /// already verified outside the lock.
    pub(crate) fn revalidate_under_fcu_lock(
        &self,
        store: &Store,
        _fcu_guard: &tokio::sync::OwnedMutexGuard<()>,
        approved_rev: u64,
    ) -> bool {
        if store.fcu_epoch() != self.target_fcu_epoch {
            return false;
        }
        let Some(ref latest) = self.latest_target else {
            return true;
        };
        let cur = **latest.load();
        cur.rev == approved_rev && !cur.head.is_zero() && cur.epoch == self.target_fcu_epoch
    }

    /// Strictly O(1) check under `Store::lock_fcu` for whether revalidation against `expected_rev`
    /// failed solely because a newer explicit FCU revision arrived at the SAME `fcu_epoch`
    /// (e.g., a normal 12-second Mainnet slot tick while headers were being persisted).
    pub(crate) fn is_same_epoch_rev_advance_under_fcu_lock(
        &self,
        store: &Store,
        _fcu_guard: &tokio::sync::OwnedMutexGuard<()>,
        expected_rev: u64,
    ) -> bool {
        if self.cancel_token.is_cancelled() || store.fcu_epoch() != self.target_fcu_epoch {
            return false;
        }
        let Some(ref latest) = self.latest_target else {
            return false;
        };
        let cur = **latest.load();
        cur.is_explicit_fcu
            && !cur.head.is_zero()
            && cur.epoch == self.target_fcu_epoch
            && cur.rev != expected_rev
    }

    /// Like [`Self::revalidate_under_fcu_lock`], also requiring that the active target head is
    /// literally `evaluated_head` (NOT a newer descendant target that could descend through
    /// canonical blocks above `evaluated_head` with a smaller actual reorg depth). Every
    /// terminal `max_reorg_depth` rejection MUST pass this check before calling
    /// `mark_reorg_rejected`.
    pub(crate) fn revalidate_exact_target_under_fcu_lock(
        &self,
        store: &Store,
        fcu_guard: &tokio::sync::OwnedMutexGuard<()>,
        approved_rev: u64,
        evaluated_head: H256,
    ) -> bool {
        if !self.revalidate_under_fcu_lock(store, fcu_guard, approved_rev) {
            return false;
        }
        match self.latest_target {
            Some(ref latest) => latest.load().head == evaluated_head,
            None => self.target_head == evaluated_head,
        }
    }

    /// Resolves target eligibility OUTSIDE `Store::lock_fcu` so header lookups (stored headers,
    /// `PENDING_BLOCKS`, `FULLSYNC_HEADERS`, and multi-batch P2P walks) never run while holding
    /// the FCU mutex.
    ///
    /// ALWAYS requires positive cryptographic hash-linked ancestry evidence before authorizing
    /// publication (regardless of `max_reorg_depth`):
    /// - Returns `Ok(Some(approved_rev))` ONLY when no replacement arrived, or when `cur.head`
    ///   demonstrably reaches `self.target_head` (caching `verified_rev` for the entire cycle)
    ///   or `candidate_tip` (retaining verified common-prefix progress via `walked_ancestry`).
    /// - Returns `Ok(None)` whenever `fcu_epoch` advanced, the target was cleared, `cur.head`
    ///   diverges from `candidate_tip`, or positive ancestry cannot be established.
    pub(crate) async fn resolve_eligibility_outside_lock(
        &self,
        store: &Store,
        peers: Option<&mut PeerHandler>,
        candidate_tip: H256,
        candidate_tip_number: u64,
    ) -> Result<Option<u64>, SyncError> {
        match self
            .resolve_eligibility_outside_lock_detailed(
                store,
                peers,
                candidate_tip,
                candidate_tip_number,
                true,
            )
            .await?
        {
            TargetAncestryOutcome::Approved(rev) => Ok(Some(rev)),
            TargetAncestryOutcome::CompetingBranch(_) | TargetAncestryOutcome::Inconclusive => {
                Ok(None)
            }
        }
    }

    #[allow(clippy::arithmetic_side_effects)]
    pub(crate) async fn resolve_eligibility_outside_lock_detailed(
        &self,
        store: &Store,
        mut peers: Option<&mut PeerHandler>,
        candidate_tip: H256,
        candidate_tip_number: u64,
        assume_candidate_below_target_head: bool,
    ) -> Result<TargetAncestryOutcome, SyncError> {
        if store.fcu_epoch() != self.target_fcu_epoch {
            return Ok(TargetAncestryOutcome::Inconclusive);
        }
        let (cur_rev, cur_head) = if let Some(ref latest) = self.latest_target {
            let cur = **latest.load();
            if cur.head.is_zero() || cur.epoch != self.target_fcu_epoch {
                return Ok(TargetAncestryOutcome::Inconclusive);
            }
            if assume_candidate_below_target_head {
                let prev_verified = self.verified_rev.load(std::sync::atomic::Ordering::Acquire);
                if cur.rev == self.target_rev || cur.rev == prev_verified {
                    return Ok(TargetAncestryOutcome::Approved(cur.rev));
                }
                if cur.head == self.target_head {
                    self.verified_rev
                        .store(cur.rev, std::sync::atomic::Ordering::Release);
                    return Ok(TargetAncestryOutcome::Approved(cur.rev));
                }
            }
            (cur.rev, cur.head)
        } else {
            if assume_candidate_below_target_head {
                return Ok(TargetAncestryOutcome::Approved(self.target_rev));
            }
            if self.target_head.is_zero() {
                return Ok(TargetAncestryOutcome::Inconclusive);
            }
            (self.target_rev, self.target_head)
        };
        if cur_head == candidate_tip {
            return Ok(TargetAncestryOutcome::Approved(cur_rev));
        }

        // Check previously walked ancestry cache for `cur_rev` before doing any DB/P2P reads.
        let mut cursor = cur_head;
        let mut expected_number: Option<u64> = None;
        let mut cached_max_height: Option<u64> = None;
        let mut walked_chain: std::collections::HashMap<u64, H256> =
            std::collections::HashMap::new();
        {
            let guard = self
                .walked_ancestry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = guard.as_ref()
                && entry.rev == cur_rev
            {
                if candidate_tip_number > entry.max_height {
                    return Ok(TargetAncestryOutcome::CompetingBranch(cur_rev));
                }
                if let Some(&known_hash) = entry.chain.get(&candidate_tip_number) {
                    return if known_hash == candidate_tip {
                        if assume_candidate_below_target_head && candidate_tip == self.target_head {
                            self.verified_rev
                                .store(cur_rev, std::sync::atomic::Ordering::Release);
                        }
                        Ok(TargetAncestryOutcome::Approved(cur_rev))
                    } else {
                        Ok(TargetAncestryOutcome::CompetingBranch(cur_rev))
                    };
                }
                // Continue walking downward from the lowest verified hash we already reached.
                cursor = entry.lowest_hash;
                expected_number = Some(entry.lowest_height);
                cached_max_height = Some(entry.max_height);
            }
        }

        let persist_walked_cache = |walked: &mut std::collections::HashMap<u64, H256>,
                                    max_height: Option<u64>,
                                    lowest_height: Option<u64>,
                                    lowest_hash: H256| {
            let (Some(max_h), Some(low_h)) = (max_height, lowest_height) else {
                return;
            };
            if walked.is_empty() {
                return;
            }
            let mut guard = self
                .walked_ancestry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.as_mut() {
                Some(existing) if existing.rev == cur_rev => {
                    existing.max_height = existing.max_height.max(max_h);
                    if low_h < existing.lowest_height {
                        existing.lowest_height = low_h;
                        existing.lowest_hash = lowest_hash;
                    }
                    existing.chain.extend(walked.drain());
                }
                _ => {
                    *guard = Some(WalkedAncestryCache {
                        rev: cur_rev,
                        max_height: max_h,
                        lowest_height: low_h,
                        lowest_hash,
                        chain: std::mem::take(walked),
                    });
                }
            }
        };

        let target_rev_changed = || {
            self.latest_target
                .as_ref()
                .is_some_and(|latest| latest.load().rev != cur_rev)
        };

        // Walk back from `cur_head` OUTSIDE `fcu_lock` using local headers, pending blocks,
        // downloaded fullsync headers, and bounded multi-batch P2P fetches.
        let mut p2p_batches: usize = 0;
        let mut p2p_cache: std::collections::HashMap<H256, BlockHeader> =
            std::collections::HashMap::new();
        let mut epoch_rx: Option<ethrex_storage::store::FcuEpochSubscription> = None;
        let mut lowest_height: Option<u64> = expected_number;
        let mut lowest_hash: H256 = cursor;
        let mut cursor_peer_misses: usize = 0;
        const MAX_ANCESTRY_STEPS: usize = 65_536;
        const MAX_ANCESTRY_P2P_BATCHES: usize = 32;

        for step in 0..MAX_ANCESTRY_STEPS {
            // Periodically check cancellation, FCU epoch advance, and replacement target changes
            // during local-header walks, and yield periodically so long walks do not occupy a
            // Tokio worker thread.
            if step & 63 == 0 {
                if self.cancel_token.is_cancelled()
                    || store.fcu_epoch() != self.target_fcu_epoch
                    || target_rev_changed()
                {
                    persist_walked_cache(
                        &mut walked_chain,
                        cached_max_height,
                        lowest_height,
                        lowest_hash,
                    );
                    return Ok(TargetAncestryOutcome::Inconclusive);
                }
                if step > 0 && step & 255 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            let header_opt = if let Some(h) = p2p_cache.remove(&cursor) {
                Some(h)
            } else if let Some(h) = store.get_block_header_by_hash(cursor)? {
                Some(h)
            } else if let Some(b) = store.get_pending_block(cursor).await? {
                Some(b.header)
            } else if let Some(exp_num) = expected_number
                && let Some(h) = store
                    .read_fullsync_batch(exp_num, 1)
                    .await?
                    .into_iter()
                    .next()
                    .flatten()
                && h.hash() == cursor
            {
                Some(h)
            } else if p2p_batches < MAX_ANCESTRY_P2P_BATCHES
                && let Some(peer_handler) = peers.as_deref_mut()
            {
                let rx = epoch_rx.get_or_insert_with(|| store.subscribe_fcu_epoch());
                if self.cancel_token.is_cancelled()
                    || store.fcu_epoch() != self.target_fcu_epoch
                    || target_rev_changed()
                {
                    persist_walked_cache(
                        &mut walked_chain,
                        cached_max_height,
                        lowest_height,
                        lowest_hash,
                    );
                    return Ok(TargetAncestryOutcome::Inconclusive);
                }
                p2p_batches += 1;
                let fetched = tokio::select! {
                    biased;
                    _ = self.cancel_token.cancelled() => {
                        persist_walked_cache(
                            &mut walked_chain,
                            cached_max_height,
                            lowest_height,
                            lowest_hash,
                        );
                        return Ok(TargetAncestryOutcome::Inconclusive);
                    }
                    changed = rx.changed() => {
                        if changed.is_ok() && store.fcu_epoch() != self.target_fcu_epoch {
                            persist_walked_cache(
                                &mut walked_chain,
                                cached_max_height,
                                lowest_height,
                                lowest_hash,
                            );
                            return Ok(TargetAncestryOutcome::Inconclusive);
                        }
                        // Spurious or non-epoch wakeup: retry loop without consuming a batch.
                        p2p_batches -= 1;
                        continue;
                    }
                    res = peer_handler
                        .request_block_headers_from_hash(cursor, BlockRequestOrder::NewToOld) => res,
                };
                match fetched {
                    Ok(HeaderFetchOutcome::Headers(headers)) if !headers.is_empty() => {
                        for h in headers {
                            p2p_cache.insert(h.hash(), h);
                        }
                        p2p_cache.remove(&cursor)
                    }
                    _ if cursor_peer_misses + 1 < MAX_ANCESTRY_PEER_ATTEMPTS => {
                        // One peer lacking the header proves nothing: ask another after a short
                        // wait. The miss does not use up a batch, and the next pass looks in the
                        // store first, where the head may arrive through `engine_newPayload`.
                        cursor_peer_misses += 1;
                        p2p_batches -= 1;
                        tokio::select! {
                            biased;
                            _ = self.cancel_token.cancelled() => {}
                            _ = rx.changed() => {}
                            _ = tokio::time::sleep(ANCESTRY_PEER_RETRY_DELAY) => {}
                        }
                        if self.cancel_token.is_cancelled()
                            || store.fcu_epoch() != self.target_fcu_epoch
                            || target_rev_changed()
                        {
                            persist_walked_cache(
                                &mut walked_chain,
                                cached_max_height,
                                lowest_height,
                                lowest_hash,
                            );
                            return Ok(TargetAncestryOutcome::Inconclusive);
                        }
                        continue;
                    }
                    _ => None,
                }
            } else {
                None
            };

            let Some(header) = header_opt else {
                // Positive ancestry evidence could not be established; preserve walked prefix
                // and report Inconclusive so callers never publish blindly OR discard a valid
                // Snap checkpoint on transient peer unavailability.
                persist_walked_cache(
                    &mut walked_chain,
                    cached_max_height,
                    lowest_height,
                    lowest_hash,
                );
                return Ok(TargetAncestryOutcome::Inconclusive);
            };
            cursor_peer_misses = 0;

            if let Some(expected) = expected_number
                && header.number != expected
            {
                return Ok(TargetAncestryOutcome::CompetingBranch(cur_rev));
            }
            cached_max_height = Some(
                cached_max_height
                    .map(|m| m.max(header.number))
                    .unwrap_or(header.number),
            );
            walked_chain.insert(header.number, cursor);
            lowest_height = Some(header.number);
            lowest_hash = cursor;

            if header.number == candidate_tip_number {
                persist_walked_cache(
                    &mut walked_chain,
                    cached_max_height,
                    lowest_height,
                    lowest_hash,
                );
                return if cursor == candidate_tip {
                    if assume_candidate_below_target_head && candidate_tip == self.target_head {
                        self.verified_rev
                            .store(cur_rev, std::sync::atomic::Ordering::Release);
                    }
                    Ok(TargetAncestryOutcome::Approved(cur_rev))
                } else {
                    Ok(TargetAncestryOutcome::CompetingBranch(cur_rev))
                };
            }
            if header.number < candidate_tip_number {
                persist_walked_cache(
                    &mut walked_chain,
                    cached_max_height,
                    lowest_height,
                    lowest_hash,
                );
                return Ok(TargetAncestryOutcome::CompetingBranch(cur_rev));
            }
            if assume_candidate_below_target_head && cursor == self.target_head {
                // `cur_head` reaches our cycle's verified `target_head` at height >
                // `candidate_tip_number`, proving `cur_head` extends this cycle's entire chain.
                self.verified_rev
                    .store(cur_rev, std::sync::atomic::Ordering::Release);
                return Ok(TargetAncestryOutcome::Approved(cur_rev));
            }
            let Some(prev_num) = header.number.checked_sub(1) else {
                persist_walked_cache(
                    &mut walked_chain,
                    cached_max_height,
                    lowest_height,
                    lowest_hash,
                );
                return Ok(TargetAncestryOutcome::CompetingBranch(cur_rev));
            };
            walked_chain.insert(prev_num, header.parent_hash);
            lowest_height = Some(prev_num);
            lowest_hash = header.parent_hash;
            if prev_num == candidate_tip_number {
                persist_walked_cache(
                    &mut walked_chain,
                    cached_max_height,
                    lowest_height,
                    lowest_hash,
                );
                return if header.parent_hash == candidate_tip {
                    if assume_candidate_below_target_head && candidate_tip == self.target_head {
                        self.verified_rev
                            .store(cur_rev, std::sync::atomic::Ordering::Release);
                    }
                    Ok(TargetAncestryOutcome::Approved(cur_rev))
                } else {
                    Ok(TargetAncestryOutcome::CompetingBranch(cur_rev))
                };
            }
            if assume_candidate_below_target_head && header.parent_hash == self.target_head {
                // `cur_head` reaches our cycle's verified `target_head` at height >
                // `candidate_tip_number`, proving `cur_head` extends this cycle's entire chain.
                self.verified_rev
                    .store(cur_rev, std::sync::atomic::Ordering::Release);
                return Ok(TargetAncestryOutcome::Approved(cur_rev));
            }
            expected_number = Some(prev_num);
            cursor = header.parent_hash;
        }

        // Exceeded step budget without positive ancestry proof; never publish unverified state,
        // and report Inconclusive so callers do not wipe checkpoints prematurely.
        persist_walked_cache(
            &mut walked_chain,
            cached_max_height,
            lowest_height,
            lowest_hash,
        );
        Ok(TargetAncestryOutcome::Inconclusive)
    }
}

/// Performs full sync from the local chain up to `sync_head`, guarding against both concurrent
/// authoritative FCU epoch advances and replacement `SYNCING` targets via `target`.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    clippy::too_many_arguments
)]
pub(crate) async fn sync_cycle_full_with_target(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    cancel_token: CancellationToken,
    mut sync_head: H256,
    store: Store,
    diagnostics: &Arc<RwLock<SyncDiagnostics>>,
    target: SyncTargetGuard,
    preserve_headers_on_unrecoverable: bool,
) -> Result<(), SyncError> {
    let target = target.with_cancel_token(cancel_token.clone());
    let expected_fcu_epoch = target.target_fcu_epoch;
    if store.fcu_epoch() != expected_fcu_epoch {
        info!(
            ?sync_head,
            expected_fcu_epoch,
            current_fcu_epoch = store.fcu_epoch(),
            "Full sync target superseded by newer authoritative FCU before cycle start"
        );
        return Ok(());
    }
    let local_head = store.get_latest_block_number()?;
    let eth_capable_peers = peers.eth_capable_peer_count().await;
    info!(
        local_head,
        eth_capable_peers,
        ?sync_head,
        "Starting full sync cycle"
    );

    // The forkchoice head this cycle was started for. `sync_head` itself is rebound as the
    // cycle walks back through pending blocks and header batches, so keep the original for
    // the executed-locally checks below.
    let fcu_head_hash = sync_head;
    // The head may have been executed between the FCU that triggered this cycle and now
    // (`engine_newPayload` racing the FCU). If so the cycle has nothing to do.
    if sync_head_executed_verified(&store, fcu_head_hash)? {
        info!(
            ?fcu_head_hash,
            "Sync head already executed locally; nothing to sync"
        );
        return Ok(());
    }

    // Check if the sync_head is a pending block, if so, gather all pending blocks belonging to its chain
    let mut pending_blocks = vec![];
    while let Some(block) = store.get_pending_block(sync_head).await? {
        if store.is_canonical_sync(block.hash())? {
            // Ignore canonical blocks still in pending
            break;
        }
        sync_head = block.header.parent_hash;
        pending_blocks.insert(0, block);
    }

    // If the gap to the forkchoice head is entirely covered by pending blocks (delivered
    // via engine_newPayload), the rewound sync_head is already on our canonical chain with
    // its post-state on disk: no peer data is needed. Skip the header/body download and
    // execute the pending blocks directly. Without this, a node that receives every block
    // through newPayload stalls behind head whenever peers don't serve headers: the
    // header-fetch abort below returns without executing `pending_blocks`, each retry runs
    // against a head that has moved further ahead, and the node trails the chain
    // indefinitely, never reporting synced and answering every newPayload with SYNCING.
    if let Some(first_pending) = pending_blocks.first()
        && store.is_canonical_sync(sync_head)?
        && let Some(parent) = store.get_block_header_by_hash(sync_head)?
        && has_executable_block_state(&store, &parent)?
    {
        // A batch whose first number is wrong does not extend the canonical chain, so it
        // would be dropped as outdated. The block is invalid.
        if next_block_number(parent.number)? != first_pending.header.number {
            let suffix =
                suffix_above_gap(&store, sync_head, &[], 0..0, pending_blocks, None).await?;
            let _ = record_invalid_chain(
                &store,
                sync_head,
                suffix.hashes,
                0..0,
                &[],
                fcu_head_hash,
                &cancel_token,
            )
            .await?;
            return Err(suffix.error);
        }
        info!(
            "Executing {} pending blocks for full sync (gap fully covered by blocks from the consensus client, no peer download needed). First block hash: {:#?} Last block hash: {:#?}",
            pending_blocks.len(),
            pending_blocks.first().ok_or(SyncError::NoBlocks)?.hash(),
            pending_blocks.last().ok_or(SyncError::NoBlocks)?.hash()
        );
        add_blocks_in_batch(
            blockchain.clone(),
            cancel_token.clone(),
            pending_blocks,
            true,
            store.clone(),
            peers,
            &target,
            &mut UnpublishedBlocks::default(),
        )
        .await?;
        store.clear_fullsync_headers().await?;
        return Ok(());
    }

    // The consensus-provided forkchoice head, captured before `sync_head` is rewound
    // over the pending blocks above. Used for sync-target diagnostics so we report the
    // actual head rather than the rewound ancestor we end up requesting headers from.
    let fcu_head = pending_blocks
        .last()
        .map(|block| (block.header.number, block.header.timestamp));

    // Request all block headers between the sync head and our local chain
    // We will begin from the sync head so that we download the latest state first, ensuring we follow the correct chain
    // This step is not parallelized
    let mut start_block_number;
    let mut end_block_number = 0;
    let mut headers = vec![];
    let mut single_batch = true;
    // The number of the oldest header in the store so far, the child of the next one.
    let mut oldest_staged: Option<u64> = None;
    // The blocks from one whose number does not follow its parent's up to the sync head. The
    // cycle then syncs up to that parent, so the headers below have consecutive numbers.
    let mut invalid_suffix: Option<InvalidSuffix> = None;

    let mut attempts = 0;

    // Tracks whether this cycle started meaningfully behind the consensus-provided
    // head, so we can log progress and a final "caught up" message without spamming
    // a synced node. Set on the first batch of headers we fetch.
    let mut started_behind = false;
    let mut sync_target_logged = false;

    let mut cycle_epoch_rx = store.subscribe_fcu_epoch();

    // Request and store all block headers from the advertised sync head
    loop {
        // Re-check between peer round-trips: when the FCU raced its payload's
        // `engine_newPayload`, peers may not have the block either (the payload has not
        // propagated anywhere yet), and the head routinely arrives through newPayload
        // while this loop retries. Stop instead of re-downloading and re-executing what
        // the engine already applied.
        if sync_head_executed_verified(&store, fcu_head_hash)? {
            info!(
                ?fcu_head_hash,
                "Sync head executed via engine_newPayload during header fetch; ending sync cycle"
            );
            store.clear_fullsync_headers().await?;
            return Ok(());
        }
        if store.fcu_epoch() != expected_fcu_epoch {
            info!(
                ?fcu_head_hash,
                expected_fcu_epoch,
                current_fcu_epoch = store.fcu_epoch(),
                "Authoritative FCU advanced during header fetch; aborting stale full sync cycle"
            );
            store.clear_fullsync_headers().await?;
            return Ok(());
        }
        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                store.clear_fullsync_headers().await?;
                return Ok(());
            }
            changed = cycle_epoch_rx.changed() => {
                if changed.is_ok() && store.fcu_epoch() != expected_fcu_epoch {
                    info!(
                        ?fcu_head_hash,
                        expected_fcu_epoch,
                        current_fcu_epoch = store.fcu_epoch(),
                        "Authoritative FCU advanced during header fetch; aborting stale full sync cycle"
                    );
                    store.clear_fullsync_headers().await?;
                    return Ok(());
                }
                continue;
            }
            res = peers.request_block_headers_from_hash(sync_head, BlockRequestOrder::NewToOld) => res?,
        };
        let mut block_headers = match outcome {
            HeaderFetchOutcome::Headers(headers) => headers,
            // No headers this round: `reason` (from `HeaderFetchOutcome::failure_reason`) says
            // whether we couldn't find a peer to query or a peer was queried but didn't serve, so
            // operators can tell connectivity apart from peers withholding data.
            other => {
                let reason = other.failure_reason();
                let eth_capable_peers = peers.eth_capable_peer_count().await;
                if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                    warn!(
                        eth_capable_peers,
                        reason,
                        ?sync_head,
                        "Sync failed to find target block header after {attempts} attempts, aborting to wait for a newer sync head"
                    );
                    return Ok(());
                }
                attempts += 1;
                warn!(
                    eth_capable_peers,
                    reason,
                    "Failed to fetch headers for sync head (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}), retrying in 2s"
                );
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        store.clear_fullsync_headers().await?;
                        return Ok(());
                    }
                    changed = cycle_epoch_rx.changed() => {
                        if changed.is_ok() && store.fcu_epoch() != expected_fcu_epoch {
                            info!(
                                ?fcu_head_hash,
                                expected_fcu_epoch,
                                current_fcu_epoch = store.fcu_epoch(),
                                "Authoritative FCU advanced during header fetch backoff; aborting stale full sync cycle"
                            );
                            store.clear_fullsync_headers().await?;
                            return Ok(());
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }
        };
        debug!("Sync Log 9: Received {} block headers", block_headers.len());
        // Reset failure counter on success so it tracks consecutive failures
        attempts = 0;

        // We can only resume execution from a block whose post-state is actually on disk.
        // `is_canonical_sync` alone is insufficient: an FCU can canonicalize a head before
        // its state is computed (`apply_fork_choice` gates only on the branch link block),
        // so the canonical chain can extend past the executed-state head. Anchoring on such
        // a canonical-but-stateless block makes execution fail forever with `state root
        // missing`. A block is a valid resume point only if it is canonical AND stateful;
        // canonical-but-stateless blocks are kept and re-executed to backfill their state.
        let oldest_parent = block_headers.last().ok_or(SyncError::NoBlocks)?.parent_hash;
        let resume_parent = match store.get_block_header_by_hash(oldest_parent)? {
            Some(parent) if is_resume_point(&store, &parent)? => Some(parent),
            _ => None,
        };
        let parent_is_resume_point = resume_parent.is_some();

        let first_pending = pending_blocks.first().map(|block| block.header.number);
        let child_number = oldest_staged.or(first_pending);
        let resume_number = resume_parent.as_ref().map(|parent| parent.number);
        if let Some(gap) = number_gap(&block_headers, child_number, resume_number) {
            // Sync up to the parent of the invalid block, then record the ones above it.
            let above: Vec<BlockHeader> = block_headers.drain(..gap).collect();
            if block_headers.is_empty() {
                block_headers.extend(resume_parent);
            }
            let parent_hash = block_headers.first().ok_or(SyncError::NoBlocks)?.hash();
            let staged = match oldest_staged.take() {
                Some(oldest) => oldest..next_block_number(end_block_number)?,
                None => 0..0,
            };
            invalid_suffix = Some(
                suffix_above_gap(
                    &store,
                    parent_hash,
                    &above,
                    staged,
                    std::mem::take(&mut pending_blocks),
                    invalid_suffix.take(),
                )
                .await?,
            );
            store.clear_fullsync_headers().await?;
            end_block_number = 0;
            single_batch = true;
        }

        let first_header = block_headers.first().ok_or(SyncError::NoBlocks)?;
        let last_header = block_headers.last().ok_or(SyncError::NoBlocks)?;

        debug!(
            "Received {} block headers | First Number: {} Last Number: {}",
            block_headers.len(),
            first_header.number,
            last_header.number,
        );

        // On the first batch, report the distance to the consensus-provided head and
        // warn if that head is stale (a strong signal the consensus client is behind).
        if !sync_target_logged {
            sync_target_logged = true;
            let (target, target_ts) =
                fcu_head.unwrap_or((first_header.number, first_header.timestamp));
            let local_head = store.get_latest_block_number()?;
            let behind = target.saturating_sub(local_head);
            if behind > FOLLOW_DISTANCE {
                started_behind = true;
                info!(
                    "Sync target from consensus forkchoice: block {target} ({behind} blocks ahead of local head {local_head})"
                );
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let age = now.saturating_sub(target_ts);
                if age > STALE_FORKCHOICE_HEAD_SECS {
                    warn!(
                        "Consensus forkchoice head (block {target}) is {} old. This can happen while the consensus client is still catching up to chain head; \
                         if so, execution will only advance as fast as it does. If sync seems slow, it may be worth checking the consensus client's sync status.",
                        humanize_secs(age)
                    );
                }
            }
        }

        end_block_number = end_block_number.max(first_header.number);
        // This batch's newest block number, captured before `block_headers` is drained.
        // `start_block_number` is finalized in the break branch below.
        let batch_newest_number = first_header.number;

        sync_head = last_header.parent_hash;
        let batch_oldest_number = last_header.number;
        // The batch may itself straddle our executed/state head — the walk has reached down
        // into the region we have state for. Checking only `parent_is_resume_point` (the parent
        // of the batch's OLDEST header) misses this: when our stateful head sits in the MIDDLE of
        // a batch the parent check is false, so the walk blew past our own local head and kept
        // descending all the way to genesis (the issue #9 overshoot). Scan the batch interior too.
        let batch_resume_index = first_resume_point_in_batch(&store, &block_headers, local_head)?;
        if parent_is_resume_point || batch_resume_index.is_some() || sync_head.is_zero() {
            // Incoming chain merged with our executed state.
            // Drop only the already-executed (canonical + stateful) prefix; keep any
            // canonical-but-stateless blocks so they get re-executed. State is retained for a
            // recent window down from the executed head, so the first canonical+stateful header
            // scanning newest->oldest is exactly that state head.
            let first_skippable = batch_resume_index.unwrap_or(block_headers.len());
            block_headers.drain(first_skippable..block_headers.len());
            match block_headers.last() {
                Some(last_header) => start_block_number = last_header.number,
                // Whole batch was already executed; the blocks we keep (if any) live in
                // newer, already-stored batches that start one above this batch's newest.
                None => start_block_number = batch_newest_number.saturating_add(1),
            }
            // Guard against resuming onto a base whose post-state is gone. Execution begins at
            // `start_block_number`, whose parent (`start_block_number - 1`) must have its post-state
            // on disk. That holds when we broke on a stateful resume point (the normal catch-up and
            // the FCU-ahead backfill cases, where the parent is the executed/state head). It does NOT
            // hold when the walk bottomed out at genesis (`sync_head.is_zero()`) after reconciling the
            // consensus sync head only to a canonical block whose state was already pruned: the layered
            // store keeps state for a recent window and drops genesis-era layers as the head advances
            // (see `TrieLayerCache`), so a fork/deep-reorg head that diverges below that window has no
            // stateful resume point and the walk descends to block 0. Re-executing from such a pruned
            // base fails forever with `state root missing for block {parent}`. Detect it and pause the
            // cycle gracefully (Ok) — mirroring the body-fetch exhaustion path — until a forkchoice head
            // reconciles to a block whose state we still retain. (Pre-#6803 the walk anchored on the
            // pruned canonical block and failed at block N; the stateful-resume-point gate now walks
            // past it to genesis, so this guard is required to avoid a doomed re-exec from block 0.)
            // Revalidate target ownership BEFORE deciding state is unrecoverable: a concurrent
            // authoritative FCU can move canonical head / prune the old target's branch while
            // leaving a healthy winning chain, and a stale cycle must never escalate to snap.
            if store.fcu_epoch() != expected_fcu_epoch {
                info!(
                    ?fcu_head_hash,
                    expected_fcu_epoch,
                    current_fcu_epoch = store.fcu_epoch(),
                    "Authoritative FCU advanced before resume check; aborting stale full sync cycle"
                );
                store.clear_fullsync_headers().await?;
                return Ok(());
            }
            let resume_parent_number = start_block_number.saturating_sub(1);
            let resume_parent_has_state = match store.get_block_header(resume_parent_number)? {
                Some(parent) => has_executable_block_state(&store, &parent)?,
                None => false,
            };
            if !resume_parent_has_state && let Some(suffix) = invalid_suffix {
                // The sync head is invalid, so it is no reason to rebuild the state. Which block
                // is its latest valid ancestor stays unknown.
                store.clear_fullsync_headers().await?;
                return Err(suffix.error);
            }
            if !resume_parent_has_state {
                // Verify OUTSIDE `fcu_lock` that the current sync target is still `fcu_head_hash`
                // or positively extends it (so advancing consensus slots during a long reverse
                // header walk never starve Snap recovery, while competing branches are rejected),
                // then revalidate under `Store::lock_fcu` alongside the missing resume-parent state.
                // `end_block_number` is still inclusive here (it becomes exclusive only after
                // this resume-check block), so do not subtract 1 when computing `fcu_head_number`.
                let fcu_head_number = pending_blocks
                    .last()
                    .map(|b| b.header.number)
                    .unwrap_or(end_block_number);
                let (superseded, still_missing_state, approved_rev) = match target
                    .acquire_fcu_if_extending_with_rev(
                        &store,
                        Some(peers),
                        fcu_head_hash,
                        fcu_head_number,
                    )
                    .await?
                {
                    None => (true, false, None),
                    Some((_fcu_guard, approved_rev)) => {
                        let has_state = match store.get_block_header(resume_parent_number)? {
                            Some(parent) => store.can_extend_state_root(parent.state_root)?,
                            None => false,
                        };
                        (false, !has_state, Some(approved_rev))
                    }
                };
                if superseded {
                    info!(
                        ?fcu_head_hash,
                        expected_fcu_epoch,
                        current_fcu_epoch = store.fcu_epoch(),
                        "Sync target superseded during resume check; aborting stale full sync cycle"
                    );
                    store.clear_fullsync_headers().await?;
                    return Ok(());
                }
                if still_missing_state {
                    let local_head = store.get_latest_block_number()?;
                    // Enforce configured `--max-reorg-depth` BEFORE escalating to Snap recovery:
                    // if the requested branch shares no canonical ancestor within `limit` blocks
                    // of `local_head`, refuse to trigger a prohibited reorg via Snap.
                    if let Some(limit) = blockchain.options.max_reorg_depth
                        && local_head > 0
                    {
                        let min_allowed_ancestor = local_head.saturating_sub(limit);
                        let mut within_reorg_limit = resume_parent_number >= min_allowed_ancestor
                            && store
                                .get_canonical_block_hash_sync(resume_parent_number)?
                                .is_some_and(|h| h == sync_head);
                        if !within_reorg_limit {
                            let check_hi = local_head.min(fcu_head_number);
                            let check_lo = min_allowed_ancestor.max(start_block_number);
                            if check_lo <= check_hi {
                                for h in (check_lo..=check_hi).rev() {
                                    let branch_hash = if let Some(hdr) =
                                        block_headers.iter().find(|hdr| hdr.number == h)
                                    {
                                        Some(hdr.hash())
                                    } else if let Some(b) =
                                        pending_blocks.iter().find(|b| b.header.number == h)
                                    {
                                        Some(b.hash())
                                    } else if !single_batch {
                                        store
                                            .read_fullsync_batch(h, 1)
                                            .await?
                                            .into_iter()
                                            .next()
                                            .flatten()
                                            .map(|hdr| hdr.hash())
                                    } else {
                                        None
                                    };
                                    if let Some(bh) = branch_hash
                                        && store
                                            .get_canonical_block_hash_sync(h)?
                                            .is_some_and(|ch| ch == bh)
                                    {
                                        within_reorg_limit = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if !within_reorg_limit {
                            warn!(
                                local_head,
                                limit,
                                resume_parent_number,
                                "Skipping Snap recovery escalation: competing branch exceeds configured max_reorg_depth"
                            );
                            // Revalidate under `Store::lock_fcu` that the active target is STILL
                            // literally `fcu_head_hash` at `approved_rev` (not a newer descendant
                            // target whose actual reorg depth may be within limit) before recording
                            // terminal rejection.
                            if let Some(approved_rev) = approved_rev {
                                let rej_guard = store.lock_fcu().await;
                                if target.revalidate_exact_target_under_fcu_lock(
                                    &store,
                                    &rej_guard,
                                    approved_rev,
                                    fcu_head_hash,
                                ) {
                                    target.mark_reorg_rejected(approved_rev);
                                }
                            }
                            store.clear_fullsync_headers().await?;
                            return Ok(());
                        }
                    }
                    // Retain the verified `fcu_head_hash` header in memory on `target` across
                    // Full->Snap escalation (never persisting an unexecuted header into `HEADERS`,
                    // which could make `sync_head_executed` suppress recovery if a competing block
                    // shares a materialized state root).
                    let fcu_head_hdr = block_headers
                        .iter()
                        .find(|hdr| hdr.hash() == fcu_head_hash)
                        .cloned()
                        .or_else(|| {
                            pending_blocks
                                .iter()
                                .find(|b| b.hash() == fcu_head_hash)
                                .map(|b| b.header.clone())
                        });
                    let fcu_head_hdr = match fcu_head_hdr {
                        Some(hdr) => Some(hdr),
                        None if !single_batch => store
                            .read_fullsync_batch(fcu_head_number, 1)
                            .await?
                            .into_iter()
                            .next()
                            .flatten()
                            .filter(|hdr| hdr.hash() == fcu_head_hash),
                        None => None,
                    };
                    target.record_unrecoverable_context(
                        resume_parent_number,
                        fcu_head_number,
                        fcu_head_hdr,
                    );
                    warn!(
                        resume_parent_number,
                        local_head,
                        "Full sync cannot resume: post-state for block {resume_parent_number} is absent \
                         (pruned from the layered store, or never executed). The consensus sync head does \
                         not reconcile to a block whose state we retain, so there is nothing to execute \
                         on top of; handing over to snap sync to rebuild state from a recent pivot."
                    );
                    if !preserve_headers_on_unrecoverable {
                        store.clear_fullsync_headers().await?;
                    }
                    // Returning Ok here would pause the cycle and wait for a forkchoice head that
                    // reconciles to state we retain. When the walk has already bottomed out at
                    // genesis no such head exists — the state is gone, not merely unreferenced —
                    // so the wait never ends and the node stops following the chain entirely.
                    // Report it so the caller can escalate to snap sync.
                    return Err(SyncError::StateUnrecoverable);
                }
            }
            // If we are resuming at or below the canonical head, the canonical chain extends
            // past the executed-state head: an FCU canonicalized blocks before their state
            // was computed. Surface it explicitly; these canonical-but-stateless blocks are
            // re-executed below, and the warning flags the underlying gap for investigation.
            let canonical_head = store.get_latest_block_number()?;
            // `start_block_number - 1` is the highest block whose post-state is on
            // disk (the executed/state head). Record it so `eth_syncing` reports real
            // progress instead of the canonical pointer, which an FCU may have advanced
            // past the executed state.
            let state_head = start_block_number.saturating_sub(1);
            diagnostics.write().await.executed_head = state_head;
            store.notify_sync_status_changed();
            if start_block_number <= canonical_head {
                warn!(
                    state_head,
                    canonical_head,
                    gap = canonical_head
                        .saturating_add(1)
                        .saturating_sub(start_block_number),
                    "Full sync resuming below canonical head: re-executing canonical-but-stateless blocks (FCU canonicalized past executed state)"
                );
            }
            // If the fullsync consists of a single batch of headers we can just keep them in memory instead of writing them to Store
            if single_batch {
                headers = block_headers.into_iter().rev().collect();
            } else {
                store.add_fullsync_batch(block_headers).await?;
            }
            break;
        }
        store.add_fullsync_batch(block_headers).await?;
        oldest_staged = Some(batch_oldest_number);
        single_batch = false;
    }
    // Last chance before paying for body downloads and execution: the head having
    // post-state means the whole chain below it is executed too, so the work this
    // cycle was about to do already happened through the engine. Similarly, if an
    // external FCU already updated the canonical head during header fetch, abort cleanly.
    if sync_head_executed_verified(&store, fcu_head_hash)? {
        info!(
            ?fcu_head_hash,
            "Sync head executed via engine_newPayload during header fetch; ending sync cycle"
        );
        store.clear_fullsync_headers().await?;
        return Ok(());
    }
    if store.fcu_epoch() != expected_fcu_epoch {
        info!(
            ?fcu_head_hash,
            expected_fcu_epoch,
            current_fcu_epoch = store.fcu_epoch(),
            "Authoritative FCU advanced during header fetch; ending stale full sync cycle"
        );
        store.clear_fullsync_headers().await?;
        return Ok(());
    }
    end_block_number = next_block_number(end_block_number)?;
    start_block_number = start_block_number.max(1);

    // The blocks after the downloaded headers, which a block of any batch can turn out to
    // invalidate: those above a number gap, or else those from the consensus client.
    let blocks_above: Vec<H256> = match &mut invalid_suffix {
        Some(suffix) => {
            let hashes = suffix.hashes.clone();
            suffix.hashes.truncate(1);
            hashes
        }
        None => pending_blocks.iter().map(Block::hash).collect(),
    };

    // Pipeline: download block bodies in a background task while the main loop executes.
    // This overlaps network I/O with block execution for better throughput.
    let (body_tx, mut body_rx) =
        tokio::sync::mpsc::channel::<Result<DownloadedBatch, SyncError>>(2);

    // Dedicated child cancellation token for `download_task` so an early exit (stale FCU or
    // batch execution error) cancels in-flight body retries immediately instead of stalling
    // for up to the full retry budget.
    let download_cancel = cancel_token.child_token();
    struct CancelOnDrop(CancellationToken);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let _download_cancel_guard = CancelOnDrop(download_cancel.clone());

    // Clone resources for the background download task
    let mut download_peers = peers.clone();
    let download_store = store.clone();
    let task_cancel = download_cancel.clone();

    let download_task = tokio::spawn(async move {
        // If single_batch, we already have headers in memory — send them as the one and only batch.
        if single_batch {
            let batch = download_batch(
                &mut download_peers,
                headers,
                invalid_suffix,
                true,
                0..0,
                &task_cancel,
            )
            .await;
            if let Some(batch) = batch.transpose() {
                let _ = body_tx.send(batch).await;
            }
            return;
        }

        // Multi-batch path: iterate through all batches, download bodies, and send them.
        for batch in batches(start_block_number..end_block_number) {
            if task_cancel.is_cancelled() {
                return;
            }
            let later_batches = batch.end..end_block_number;
            let final_batch = later_batches.is_empty();

            let batch_headers = match download_store
                .read_fullsync_batch(batch.start, batch.end - batch.start)
                .await
            {
                Ok(h) => h,
                Err(e) => {
                    let _ = body_tx.send(Err(e.into())).await;
                    return;
                }
            };
            let batch_headers: Vec<_> = match batch_headers
                .into_iter()
                .map(|opt| opt.ok_or(SyncError::MissingFullsyncBatch))
                .collect()
            {
                Ok(h) => h,
                Err(e) => {
                    let _ = body_tx.send(Err(e)).await;
                    return;
                }
            };

            let batch = match download_batch(
                &mut download_peers,
                batch_headers,
                invalid_suffix.take_if(|_| final_batch),
                final_batch,
                later_batches,
                &task_cancel,
            )
            .await
            {
                Ok(Some(batch)) => batch,
                Ok(None) => return,
                Err(e) => {
                    let _ = body_tx.send(Err(e)).await;
                    return;
                }
            };
            // Nothing after an invalid block is worth downloading.
            let chain_ends = batch.invalid.is_some();
            if body_tx.send(Ok(batch)).await.is_err() || chain_ends {
                // Receiver dropped (execution loop stopped), stop downloading
                return;
            }
        }
    });

    // Main loop: receive downloaded batches and execute them. `reached_target` records
    // whether we executed through to the cycle's full target (including any pending suffix).
    let mut reached_target = false;
    let mut superseded_by_fcu = false;
    let mut failure = None;
    let mut unpublished = UnpublishedBlocks::default();
    loop {
        if store.fcu_epoch() != expected_fcu_epoch {
            superseded_by_fcu = true;
            break;
        }
        let next_batch = tokio::select! {
            biased;
            changed = cycle_epoch_rx.changed() => {
                if changed.is_ok() && store.fcu_epoch() != expected_fcu_epoch {
                    superseded_by_fcu = true;
                    break;
                }
                continue;
            }
            maybe_res = body_rx.recv() => maybe_res,
        };
        let Some(result) = next_batch else {
            break;
        };
        let DownloadedBatch {
            blocks,
            final_batch,
            invalid,
            later_batches,
        } = result?;
        if blocks.is_empty() && invalid.is_none() {
            continue;
        }
        let (invalid, mut invalid_hashes) = match invalid {
            Some(InvalidSuffix {
                error,
                parent_hash,
                hashes,
            }) => (Some((parent_hash, error)), hashes),
            None => (None, vec![]),
        };

        // The latest valid ancestor of a block of the batch proven invalid, and the error.
        let mut verdict: Option<(H256, SyncError)> = None;
        let mut outcome = BatchPublishOutcome::Published;
        // A batch that opens with an invalid block has nothing to execute.
        if let (Some(first), Some(last)) = (blocks.first(), blocks.last()) {
            let last_hash = last.hash();
            debug!(
                "Executing {} blocks for full sync. First block hash: {:#?} Last block hash: {:#?}",
                blocks.len(),
                first.hash(),
                last_hash
            );
            match add_blocks_in_batch(
                blockchain.clone(),
                cancel_token.clone(),
                blocks,
                final_batch,
                store.clone(),
                peers,
                &target,
                &mut unpublished,
            )
            .await
            {
                Ok(published) => outcome = published,
                // A block that fails validation is recorded as invalid together with the rest
                // of `blocks`. The ones after them build on it too.
                Err(error) => match store.get_latest_valid_ancestor(last_hash).await? {
                    Some(last_valid_hash) => {
                        verdict = Some((last_valid_hash, error));
                        invalid_hashes.insert(0, last_hash);
                    }
                    None => return Err(error),
                },
            }
        }
        // The parent of a block that its header or body proves invalid is its latest valid
        // ancestor only once executed. Execution can have stopped short of it, when a
        // forkchoice update superseded this cycle or none came to make the blocks before it
        // canonical: a later cycle then reports the block.
        if verdict.is_none()
            && let Some((parent_hash, error)) = invalid
            && sync_head_executed_verified(&store, parent_hash)?
        {
            warn!("Full sync found an invalid block on top of {parent_hash:#x}: {error}");
            verdict = Some((parent_hash, error));
        }
        if let Some((last_valid_hash, error)) = verdict {
            let record = record_invalid_chain(
                &store,
                last_valid_hash,
                invalid_hashes,
                later_batches,
                &blocks_above,
                fcu_head_hash,
                &cancel_token,
            )
            .await?;
            if record == InvalidChainRecord::Interrupted {
                warn!(
                    "Shut down while recording the blocks after an invalid one; keeping their headers"
                );
            }
            failure = Some(error);
            break;
        }
        if outcome == BatchPublishOutcome::Stale {
            superseded_by_fcu = true;
            break;
        }
        if final_batch && pending_blocks.is_empty() {
            reached_target = true;
        }
    }
    // Cancel in-flight body downloads and drop receiver before awaiting `download_task` so an
    // early break unblocks any sender waiting on network retries or the bounded channel.
    download_cancel.cancel();
    drop(body_rx);

    // Ensure the download task completes and propagate any panics
    download_task.await?;

    if let Some(error) = failure {
        return Err(error);
    }

    if superseded_by_fcu || store.fcu_epoch() != expected_fcu_epoch {
        store.clear_fullsync_headers().await?;
        return Ok(());
    }

    // Execute pending blocks, but only if the downloaded chain they build on was fully
    // executed first. The oldest pending block's parent is the rewound `sync_head`, i.e. the
    // newest downloaded header; if body downloads gave up early its post-state is absent and
    // executing the pending blocks would fail with `state root missing`. Gate on actual state
    // presence rather than `reached_target`: the common follow-head case has no gap to download
    // (nothing is sent, so `reached_target` stays false) yet the parent state is already on disk.
    if let Some(oldest_pending) = pending_blocks.first() {
        let parent_has_state =
            match store.get_block_header_by_hash(oldest_pending.header.parent_hash)? {
                Some(parent) => has_executable_block_state(&store, &parent)?,
                None => false,
            };
        if !parent_has_state {
            let local_head = store.get_latest_block_number()?;
            warn!(
                local_head,
                "Skipping {} pending block(s): the downloaded chain they build on was not fully executed (parent state absent); will retry on the next forkchoice update",
                pending_blocks.len()
            );
        } else {
            info!(
                "Executing {} blocks for full sync. First block hash: {:#?} Last block hash: {:#?}",
                pending_blocks.len(),
                pending_blocks.first().ok_or(SyncError::NoBlocks)?.hash(),
                pending_blocks.last().ok_or(SyncError::NoBlocks)?.hash()
            );
            let outcome = add_blocks_in_batch(
                blockchain.clone(),
                cancel_token.clone(),
                pending_blocks,
                true,
                store.clone(),
                peers,
                &target,
                &mut unpublished,
            )
            .await?;
            if outcome != BatchPublishOutcome::Stale {
                reached_target = true;
            }
        }
    }

    // If this cycle started behind, report the outcome so the operator can tell idle-waiting
    // from a hang. Only claim we caught up if we actually executed through to the target;
    // if body downloads gave up early we say so instead of falsely reporting success.
    if started_behind {
        let local_head = store.get_latest_block_number()?;
        if reached_target && !unpublished.blocks.is_empty() {
            info!(
                local_head,
                "Executed {} blocks up to the payload that started the sync. Waiting for a forkchoice update to make them canonical.",
                unpublished.blocks.len()
            );
        } else if reached_target {
            info!(
                "Reached consensus-provided head at block {local_head}. Waiting for the next forkchoice update from the consensus client."
            );
        } else {
            warn!(
                local_head,
                "Full sync paused before reaching the consensus-provided head (data unavailable from peers); will resume on the next forkchoice update"
            );
        }
    }

    store.clear_fullsync_headers().await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchPublishOutcome {
    Published,
    /// The blocks are valid, but the target came from `engine_newPayload`: only a forkchoice
    /// update can make them canonical.
    Unpublished,
    Stale,
}

/// The blocks a cycle executed on top of the canonical chain that are not part of it yet
/// ([`BatchPublishOutcome::Unpublished`]).
///
/// The blocks after them are checked and published together with them, as one run whose parent
/// is canonical. So if a forkchoice update takes over the target, no block of the run is left
/// out of the canonical chain.
#[derive(Debug, Clone, Default)]
struct UnpublishedBlocks {
    /// The canonical parent of the first block.
    parent_hash: H256,
    blocks: Vec<(u64, H256)>,
}

impl UnpublishedBlocks {
    /// These blocks followed by `blocks`, whose parent is `parent_hash`.
    fn followed_by(&self, parent_hash: H256, blocks: &[(u64, H256)]) -> Self {
        let mut run = self.clone();
        if run.blocks.is_empty() {
            run.parent_hash = parent_hash;
        }
        run.blocks.extend_from_slice(blocks);
        run
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchEligibility {
    /// Batch extends or reorgs within policy and should call `forkchoice_update_locked`.
    Publish,
    /// Batch's tip is already canonical at or below the current head (FCU-ahead backfill):
    /// blocks may be executed to backfill state, but `forkchoice_update_locked` must be skipped
    /// so `latest_block_number` never regresses backward.
    AlreadyCanonical,
    /// Batch is superseded by a newer FCU or unanchored from the canonical chain and must
    /// neither execute nor publish.
    Stale,
    /// Batch demonstrably exceeds configured `--max-reorg-depth` against the current canonical
    /// head; terminally rejected for the approved revision under `Store::lock_fcu`.
    ReorgDepthExceeded,
}

/// Refcounted RAII guard that suppresses speculative depth-based disk commits
/// (`Store::suppress_speculative_depth_commits`) while full-sync blocks are executing.
/// Cloned into `spawn_blocking` workers so dropping/cancelling the outer async future
/// never lifts suppression while an in-flight block is still executing or submitting.
struct DepthCommitSuppressionGuard {
    store: Store,
}

impl DepthCommitSuppressionGuard {
    fn acquire(store: Store) -> Self {
        store.suppress_speculative_depth_commits();
        Self { store }
    }
}

impl Clone for DepthCommitSuppressionGuard {
    fn clone(&self) -> Self {
        Self::acquire(self.store.clone())
    }
}

impl Drop for DepthCommitSuppressionGuard {
    fn drop(&mut self) {
        self.store.release_speculative_depth_commits();
    }
}

/// Checks whether a full-sync batch is eligible to execute and publish under `Store::lock_fcu`.
///
/// Enforces:
/// 1. `store.fcu_epoch() == expected_fcu_epoch` (no concurrent authoritative FCU).
/// 2. `first_block_parent_hash` is still canonical at `first_block_number - 1`.
/// 3. FCU-ahead canonical backfills (`last_block_number <= current_head.number` and already
///    canonical) return [`BatchEligibility::AlreadyCanonical`] so head never regresses.
/// 4. Competing-branch reorgs respect `max_reorg_depth`, measuring depth from the highest
///    shared canonical block inside the batch (so canonical backfills that cross
///    `current_head.number` have `reorg_depth == 0`).
#[allow(clippy::too_many_arguments)]
fn check_batch_publish_eligibility(
    store: &Store,
    fcu_guard: &tokio::sync::OwnedMutexGuard<()>,
    target: &SyncTargetGuard,
    approved_rev: u64,
    first_block_number: u64,
    first_block_parent_hash: H256,
    numbers_and_hashes: &[(u64, H256)],
    last_block_number: u64,
    last_block_hash: H256,
    max_reorg_depth: Option<u64>,
) -> Result<BatchEligibility, SyncError> {
    let expected_fcu_epoch = target.target_fcu_epoch;
    let current_epoch = store.fcu_epoch();
    let (_, current_head) = store.canonical_head_snapshot();
    if current_epoch != expected_fcu_epoch {
        warn!(
            expected_fcu_epoch,
            current_epoch,
            current_head_number = current_head.number,
            current_head_hash = %format!("{:#x}", current_head.hash()),
            first_block_number,
            last_block_number,
            last_block_hash = %format!("{last_block_hash:#x}"),
            "Skipping stale full-sync batch: authoritative FCU epoch advanced"
        );
        return Ok(BatchEligibility::Stale);
    }
    if !target.revalidate_under_fcu_lock(store, fcu_guard, approved_rev) {
        return Ok(BatchEligibility::Stale);
    }

    let Some(parent_number) = first_block_number.checked_sub(1) else {
        warn!(
            first_block_number,
            last_block_number, "Skipping full-sync batch: batch starts at genesis height 0"
        );
        return Ok(BatchEligibility::Stale);
    };
    let parent_is_canonical = store
        .get_canonical_block_hash_sync(parent_number)?
        .is_some_and(|h| h == first_block_parent_hash);
    if !parent_is_canonical {
        warn!(
            parent_number,
            parent_hash = %format!("{first_block_parent_hash:#x}"),
            first_block_number,
            last_block_number,
            "Skipping stale full-sync batch: batch parent is no longer canonical"
        );
        return Ok(BatchEligibility::Stale);
    }

    // In the FCU-ahead backfill case (re-executing canonical-but-stateless blocks below the
    // current canonical head), never truncate or regress `latest_block_number` backward.
    if current_head.number >= last_block_number
        && store
            .get_canonical_block_hash_sync(last_block_number)?
            .is_some_and(|h| h == last_block_hash)
    {
        debug!(
            current_head_number = current_head.number,
            last_block_number,
            last_block_hash = %format!("{last_block_hash:#x}"),
            "Full-sync batch is already canonical at or below current head; skipping forkchoice_update"
        );
        return Ok(BatchEligibility::AlreadyCanonical);
    }

    // Respect the operator's `--max-reorg-depth` ceiling if publishing this batch would
    // replace canonical blocks on a competing branch. When a batch starts at or below
    // `current_head.number` (e.g. a canonical-but-stateless backfill extending past head),
    // find the highest shared canonical block inside the batch so already-canonical blocks
    // are not miscounted as reorged.
    let mut canonical_ancestor_height = parent_number;
    if first_block_number <= current_head.number {
        for &(num, hash) in numbers_and_hashes.iter().rev() {
            if num > current_head.number {
                continue;
            }
            if store
                .get_canonical_block_hash_sync(num)?
                .is_some_and(|h| h == hash)
            {
                canonical_ancestor_height = num;
                break;
            }
        }
    }
    let reorg_depth = current_head
        .number
        .saturating_sub(canonical_ancestor_height);
    if reorg_depth > 0
        && let Some(limit) = max_reorg_depth
        && reorg_depth > limit
    {
        warn!(
            reorg_depth,
            limit,
            current_head_number = current_head.number,
            canonical_ancestor_height,
            parent_number,
            last_block_number,
            "Skipping full-sync batch: reorg depth exceeds configured max_reorg_depth"
        );
        return Ok(BatchEligibility::ReorgDepthExceeded);
    }

    Ok(BatchEligibility::Publish)
}

/// Atomically publishes a full-sync batch as canonical under `Store::lock_fcu`, refusing to
/// overwrite or regress the canonical chain if a concurrent authoritative Engine API FCU
/// mutated or reaffirmed it (bumping `fcu_epoch`), if the batch's parent is no longer
/// canonical, if reorging canonical blocks would exceed `max_reorg_depth`, or if the
/// executed tip's state was evicted (e.g. by a concurrent aborted deep reorg).
///
/// Uses [`Store::forkchoice_update_from_sync_locked`] so sync's own publication does NOT
/// advance the authoritative Engine API `fcu_epoch` (preserving any pending replacement
/// sync target queued at `expected_fcu_epoch`). During canonical FCU-ahead backfill
/// (`AlreadyCanonical`), advances the canonical safe-commit root along the executed prefix
/// without regressing `latest_block_number`, bounding in-memory trie layers.
/// Resolves any replacement-target ancestry OUTSIDE `Store::lock_fcu`, acquires `fcu_lock`,
/// revalidates `(epoch, rev)` in O(1), and evaluates [`check_batch_publish_eligibility`].
/// Retries up to 4 times if another replacement target arrives while acquiring `fcu_lock`.
#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)]
async fn acquire_fcu_and_check_eligibility(
    store: &Store,
    mut peers: Option<&mut PeerHandler>,
    target: &SyncTargetGuard,
    first_block_number: u64,
    first_block_parent_hash: H256,
    numbers_and_hashes: &[(u64, H256)],
    last_block_number: u64,
    last_block_hash: H256,
    max_reorg_depth: Option<u64>,
) -> Result<Option<(tokio::sync::OwnedMutexGuard<()>, BatchEligibility)>, SyncError> {
    const MAX_TARGET_REVALIDATE_ATTEMPTS: usize = 4;
    for attempt in 0..MAX_TARGET_REVALIDATE_ATTEMPTS {
        if target.is_cancelled() {
            return Ok(None);
        }
        let Some(approved_rev) = target
            .resolve_eligibility_outside_lock(
                store,
                peers.as_deref_mut(),
                last_block_hash,
                last_block_number,
            )
            .await?
        else {
            return Ok(None);
        };
        let fcu_guard = store.lock_fcu().await;
        if target.is_cancelled() {
            return Ok(None);
        }
        if !target.revalidate_under_fcu_lock(store, &fcu_guard, approved_rev) {
            drop(fcu_guard);
            if attempt + 1 >= MAX_TARGET_REVALIDATE_ATTEMPTS
                || store.fcu_epoch() != target.target_fcu_epoch
            {
                return Ok(None);
            }
            continue;
        }
        let eligibility = check_batch_publish_eligibility(
            store,
            &fcu_guard,
            target,
            approved_rev,
            first_block_number,
            first_block_parent_hash,
            numbers_and_hashes,
            last_block_number,
            last_block_hash,
            max_reorg_depth,
        )?;
        if eligibility == BatchEligibility::ReorgDepthExceeded {
            // `revalidate_under_fcu_lock` already confirmed `approved_rev` is still the active
            // target revision (either `target.target_head` or a verified cryptographic descendant
            // of `last_block_hash`), and `check_batch_publish_eligibility` already excluded
            // already-canonical batches (`AlreadyCanonical`). Because `last_block_hash` is NOT
            // canonical, NO descendant of `last_block_hash` can ever rejoin the canonical chain
            // with a smaller reorg depth — so marking `approved_rev` terminally rejected is sound
            // even on the first 128-block chunk of a multi-chunk FullSync batch.
            target.mark_reorg_rejected(approved_rev);
        }
        return Ok(Some((fcu_guard, eligibility)));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
async fn publish_synced_batch(
    store: &Store,
    peers: Option<&mut PeerHandler>,
    target: &SyncTargetGuard,
    first_block_number: u64,
    first_block_parent_hash: H256,
    numbers_and_hashes: Vec<(u64, H256)>,
    last_block_number: u64,
    last_block_hash: H256,
    last_block_state_root: H256,
    max_reorg_depth: Option<u64>,
) -> Result<BatchPublishOutcome, SyncError> {
    let Some((fcu_guard, eligibility)) = acquire_fcu_and_check_eligibility(
        store,
        peers,
        target,
        first_block_number,
        first_block_parent_hash,
        &numbers_and_hashes,
        last_block_number,
        last_block_hash,
        max_reorg_depth,
    )
    .await?
    else {
        return Ok(BatchPublishOutcome::Stale);
    };
    if matches!(
        eligibility,
        BatchEligibility::Stale | BatchEligibility::ReorgDepthExceeded
    ) {
        return Ok(BatchPublishOutcome::Stale);
    }
    // Revalidate under `fcu_lock` that the executed tip's state is still reachable (an
    // aborted concurrent deep reorg can reset `trie_cache` without bumping `fcu_epoch`).
    let state_reachable = if store.is_inline_merkle_v2() {
        store.inline_merkle_v2_can_extend_block(
            last_block_number,
            last_block_hash,
            last_block_state_root,
        )
    } else {
        store.can_extend_state_root(last_block_state_root)?
    };
    if !state_reachable {
        warn!(
            last_block_number,
            last_block_hash = %format!("{last_block_hash:#x}"),
            last_block_state_root = %format!("{last_block_state_root:#x}"),
            "Skipping full-sync publication: executed tip state was evicted before publication"
        );
        return Ok(BatchPublishOutcome::Stale);
    }
    if eligibility == BatchEligibility::AlreadyCanonical {
        store
            .advance_canonical_backfill_commit_root(&fcu_guard, last_block_number)
            .await?;
        return Ok(BatchPublishOutcome::Published);
    }
    // Never replace or advance the canonical head for a non-explicit `newPayload` download hint:
    // ONLY an explicit Engine API `forkchoiceUpdated` authorizes canonical head changes. The
    // already-executed blocks remain stored for immediate validation when FCU arrives.
    if !target.is_explicit_fcu_under_fcu_lock(&fcu_guard) {
        debug!(
            last_block_number,
            last_block_hash = %format!("{last_block_hash:#x}"),
            "Skipping canonical forkchoice_update for non-explicit download hint; executed blocks remain stored for subsequent FCU"
        );
        return Ok(BatchPublishOutcome::Unpublished);
    }

    store
        .forkchoice_update_from_sync_locked(
            fcu_guard,
            numbers_and_hashes,
            last_block_number,
            last_block_hash,
            None,
            None,
        )
        .await?;
    Ok(BatchPublishOutcome::Published)
}

/// Executes `blocks` and makes them canonical, together with the `unpublished` ones they are on
/// top of, unless only a forkchoice update may: then `unpublished` gets them.
#[allow(
    clippy::as_conversions,
    clippy::indexing_slicing,
    clippy::too_many_arguments
)]
async fn add_blocks_in_batch(
    blockchain: Arc<Blockchain>,
    cancel_token: CancellationToken,
    blocks: Vec<Block>,
    final_batch: bool,
    store: Store,
    peers: &mut PeerHandler,
    target: &SyncTargetGuard,
    unpublished: &mut UnpublishedBlocks,
) -> Result<BatchPublishOutcome, SyncError> {
    let execution_start = Instant::now();
    let blocks_len = blocks.len();
    let first_block_number = blocks
        .first()
        .ok_or(SyncError::InvalidRangeReceived)?
        .header
        .number;
    let first_block_hash = blocks
        .first()
        .ok_or(SyncError::InvalidRangeReceived)?
        .hash();
    let last_block_number = blocks
        .last()
        .ok_or(SyncError::InvalidRangeReceived)?
        .header
        .number;
    let last_block_hash = blocks.last().ok_or(SyncError::InvalidRangeReceived)?.hash();

    // Cheap pre-check before BAL download and block execution: if an authoritative FCU
    // already advanced `fcu_epoch`, don't waste work executing a superseded branch.
    let authorized_epoch = target.target_fcu_epoch;
    if store.fcu_epoch() != authorized_epoch {
        warn!(
            authorized_epoch,
            current_epoch = store.fcu_epoch(),
            first_block_number,
            last_block_number,
            "Skipping stale full-sync batch before execution: authoritative FCU epoch advanced"
        );
        return Ok(BatchPublishOutcome::Stale);
    }

    // Cancel BAL download and mid-batch execution immediately if a competing authoritative FCU
    // advances `fcu_epoch`. Always compare against `store.fcu_epoch()` (authoritative atomic)
    // so watch-channel coalescing cannot miss an epoch bump.
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let batch_cancel = cancel_token.child_token();
    let batch_target = target.clone().with_cancel_token(batch_cancel.clone());
    let mut epoch_rx = store.subscribe_fcu_epoch();
    let watcher_store = store.clone();
    let watcher_cancel = batch_cancel.clone();
    let watcher = AbortOnDrop(tokio::spawn(async move {
        if watcher_store.fcu_epoch() != authorized_epoch {
            watcher_cancel.cancel();
            return;
        }
        while epoch_rx.changed().await.is_ok() {
            if watcher_store.fcu_epoch() != authorized_epoch {
                watcher_cancel.cancel();
                break;
            }
        }
    }));

    let all_blocks_hashes = blocks.iter().map(|block| block.hash()).collect::<Vec<_>>();
    let chain_config = store.get_chain_config();
    let bals: Vec<Option<BlockAccessList>> = {
        // Fetch BALs for every Amsterdam batch (not just the final one): both the
        // batch path and `run_blocks_pipeline` now persist them, so peers can serve
        // these blocks over eth/71 later without regenerating against pruned state.
        let any_amsterdam = blocks
            .iter()
            .any(|b| chain_config.is_amsterdam_activated(b.header.timestamp));
        if any_amsterdam {
            let headers: Vec<BlockHeader> = blocks.iter().map(|b| b.header.clone()).collect();
            let bal_res = tokio::select! {
                biased;
                _ = batch_cancel.cancelled() => {
                    drop(watcher);
                    if !cancel_token.is_cancelled() && store.fcu_epoch() != authorized_epoch {
                        return Ok(BatchPublishOutcome::Stale);
                    }
                    return Err(ChainError::Custom(String::from("shutdown signal")).into());
                }
                res = peers.request_block_access_lists(&headers) => res,
            };
            match bal_res {
                // Every list returned matches its block's header commitment. That matters
                // for the final batch: `run_blocks_pipeline` executes with it as given.
                // Servers stop a response at a byte budget and keep request order, so a
                // shorter answer covers the first blocks; the rest run without a BAL.
                Ok(Some(mut bals)) if !bals.is_empty() && bals.len() <= blocks.len() => {
                    bals.resize(blocks.len(), None);
                    bals
                }
                _ => {
                    debug!("BAL fetch unavailable or failed, proceeding without BALs");
                    vec![None; blocks.len()]
                }
            }
        } else {
            vec![None; blocks.len()]
        }
    };
    // Execute and publish in chunks bounded by `DB_COMMIT_THRESHOLD` while suppressing
    // speculative depth commits during execution. That guarantees:
    // 1. No unvalidated or losing speculative branch can ever promote to disk or prune
    //    winning canonical layers before atomic canonical publication.
    // 2. In-memory trie-layer depth stays bounded by `DB_COMMIT_THRESHOLD` across large
    //    sync batches because each validated chunk is drained and published canonically
    //    (triggering canonical safe-root disk commits) before the next chunk runs.
    // On Format v2 inline-Merkle (`EthrexDB`), further bound each speculative execution chunk
    // strictly within the available unsealed headroom (`rollback_window - fcu_lag`) so
    // consecutive full-sync chunks never stall waiting for an FCU checkpoint and a failed chunk
    // can never seal its canonical rollback target.
    let chunk_cap = if store.is_inline_merkle_v2() {
        let rollback_window = store.inline_merkle_v2_rollback_window();
        let fcu_lag = store.inline_merkle_v2_fcu_checkpoint_lag() as usize;
        rollback_window
            .saturating_sub(fcu_lag)
            .clamp(1, 64)
            .min(DB_COMMIT_THRESHOLD.max(1))
    } else {
        DB_COMMIT_THRESHOLD.max(1)
    };
    let block_parents: Vec<u64> = blocks
        .iter()
        .map(|b| b.header.number.saturating_sub(1))
        .collect();
    let mut blocks_iter = blocks.into_iter();
    let mut bals_iter = bals.into_iter();
    let mut offset = 0usize;
    while blocks_iter.len() > 0 {
        if unpublished.blocks.len() >= MAX_UNPUBLISHED_BLOCKS {
            info!(
                blocks = unpublished.blocks.len(),
                "Pausing full sync: a forkchoice update has to make the executed blocks canonical before more are executed"
            );
            drop(watcher);
            return Ok(BatchPublishOutcome::Stale);
        }
        let take = if store.is_inline_merkle_v2() {
            let rollback_window = store.inline_merkle_v2_rollback_window();
            let mut available =
                rollback_window.saturating_sub(store.inline_merkle_v2_unsealed_depth());
            if available == 0 {
                // Step 1: reclaim any unnecessary speculative suffix above the canonical head
                // FIRST so we never advance a durable checkpoint past a competing branch's fork
                // point when speculative blocks alone are occupying the rollback window.
                {
                    let _fcu_guard = store.lock_fcu().await;
                    let _v2_guard = store.lock_v2_branch_mutation()?;
                    let canon_num = store.get_latest_block_number()?;
                    if let Some(canon_hash) = store.get_canonical_block_hash_sync(canon_num)?
                        && let Some(canon_hdr) = store.get_block_header_by_hash(canon_hash)?
                        && store.inline_merkle_v2_head_block()
                            != Some((canon_num, canon_hash, canon_hdr.state_root))
                        && store.inline_merkle_v2_can_extend_block(
                            canon_num,
                            canon_hash,
                            canon_hdr.state_root,
                        )
                    {
                        warn!(
                            canon_num,
                            canon_hash = %canon_hash,
                            unsealed_depth = store.inline_merkle_v2_unsealed_depth(),
                            "Reclaiming speculative EthrexDB v2 suffix back to canonical head to free rollback window capacity"
                        );
                        store.rollback_inline_merkle_v2_to_block(
                            canon_num,
                            canon_hash,
                            canon_hdr.state_root,
                        )?;
                    }
                }
                available = rollback_window.saturating_sub(store.inline_merkle_v2_unsealed_depth());
                // Step 2: if still exhausted, advance an eligible canonical checkpoint strictly
                // bounded by the incoming branch's lowest required parent height so FullSync
                // never seals away the fork point needed by the incoming blocks.
                if available == 0 {
                    let canon_num = store.get_latest_block_number()?;
                    let required_parent = block_parents[offset..]
                        .iter()
                        .copied()
                        .min()
                        .unwrap_or(canon_num);
                    let flushed_limit = store
                        .read_flushed_upto_opt()?
                        .map_or(canon_num, |f| canon_num.min(f))
                        .min(required_parent);
                    let fcu_lag = store.inline_merkle_v2_fcu_checkpoint_lag();
                    // Compare against the actual DURABLE head (not `sealed_rollback_floor`) so a
                    // previously failed checkpoint that sealed the ring prefix without advancing
                    // durability is cleanly retried at the same target to free rollback capacity.
                    let durable_num = store
                        .inline_merkle_v2_durable_head_block()
                        .map(|(n, _, _)| n)
                        .unwrap_or(0);
                    let preferred = flushed_limit.saturating_sub(fcu_lag);
                    let ckpt_num = if preferred > durable_num {
                        preferred
                    } else {
                        flushed_limit
                    };
                    if ckpt_num > durable_num
                        && let Some(ckpt_hash) = store.get_canonical_block_hash_sync(ckpt_num)?
                        && let Err(err) = store.checkpoint_inline_merkle_v2_through(ckpt_hash)
                    {
                        warn!(
                            ckpt_num,
                            ckpt_hash = %ckpt_hash,
                            durable_num,
                            error = %err,
                            "FullSync checkpoint retry to free EthrexDB rollback capacity failed"
                        );
                    }
                    available =
                        rollback_window.saturating_sub(store.inline_merkle_v2_unsealed_depth());
                }
                if available == 0 {
                    warn!(
                        rollback_window,
                        unsealed_depth = store.inline_merkle_v2_unsealed_depth(),
                        "EthrexDB v2 rollback window exhausted with no eligible canonical checkpoint or speculative suffix to reclaim; escalating to StateUnrecoverable"
                    );
                    drop(watcher);
                    return Err(SyncError::StateUnrecoverable);
                }
            }
            available.min(chunk_cap).min(blocks_iter.len())
        } else {
            chunk_cap.min(blocks_iter.len())
        };
        let chunk_blocks: Vec<Block> = blocks_iter.by_ref().take(take).collect();
        let chunk_last_header = chunk_blocks.last().map(|b| b.header.clone());
        let chunk_bals: Vec<Option<BlockAccessList>> = bals_iter.by_ref().take(take).collect();
        let is_final_chunk = final_batch && blocks_iter.len() == 0;

        let chunk_numbers_and_hashes = chunk_blocks
            .iter()
            .map(|b| (b.header.number, b.hash()))
            .collect::<Vec<_>>();
        let (chunk_last_number, chunk_last_hash) = chunk_numbers_and_hashes
            .last()
            .cloned()
            .ok_or(SyncError::InvalidRangeReceived)?;
        let chunk_first_parent_hash = chunk_blocks
            .first()
            .ok_or(SyncError::InvalidRangeReceived)?
            .header
            .parent_hash;
        let chunk_last_state_root = chunk_blocks
            .last()
            .ok_or(SyncError::InvalidRangeReceived)?
            .header
            .state_root;
        let run = unpublished.followed_by(chunk_first_parent_hash, &chunk_numbers_and_hashes);
        let (run_first_number, _) = run
            .blocks
            .first()
            .copied()
            .ok_or(SyncError::InvalidRangeReceived)?;

        // Pre-validate eligibility: resolve any replacement-target ancestry OUTSIDE `fcu_lock`,
        // then perform O(1) epoch/rev/canonical/reorg checks under `Store::lock_fcu` before
        // executing any block in this chunk.
        if !matches!(
            acquire_fcu_and_check_eligibility(
                &store,
                Some(peers),
                &batch_target,
                run_first_number,
                run.parent_hash,
                &run.blocks,
                chunk_last_number,
                chunk_last_hash,
                blockchain.options.max_reorg_depth,
            )
            .await?,
            Some((
                _,
                BatchEligibility::Publish | BatchEligibility::AlreadyCanonical
            ))
        ) {
            drop(watcher);
            return Ok(BatchPublishOutcome::Stale);
        }

        let chunk_prev_v2_head = store.inline_merkle_v2_head_block();
        let chunk_v2_gen = store.inline_merkle_v2_generation();

        // Suppress depth-based disk commits for the entire duration of chunk execution AND
        // persist-worker drain; `run_blocks_pipeline` clones this guard into `spawn_blocking`
        // so cancellation of the async future can never release suppression early.
        let suppression_guard = DepthCommitSuppressionGuard::acquire(store.clone());
        let persist_err_epoch = store.persistence_error_epoch();

        let add_res = add_blocks(
            blockchain.clone(),
            chunk_blocks,
            chunk_bals,
            is_final_chunk,
            batch_cancel.clone(),
            store.clone(),
            authorized_epoch,
            suppression_guard.clone(),
        )
        .await;

        if let Err((err, batch_failure)) = add_res {
            drop(watcher);
            // Only downgrade to a clean `Stale` abort when execution stopped specifically
            // because our FCU-epoch guard cancelled the batch (never swallow storage errors,
            // invalid blocks, or node shutdown).
            let superseded_cancellation = !cancel_token.is_cancelled()
                && store.fcu_epoch() != authorized_epoch
                && batch_failure.is_none()
                && matches!(
                    &err,
                    ChainError::Custom(msg)
                        if msg == FULL_SYNC_SUPERSEDED_MSG
                            || (batch_cancel.is_cancelled() && msg == "shutdown signal")
                );
            let drain_res = store
                .wait_for_persistence_idle_since(persist_err_epoch)
                .await;
            drop(suppression_guard);
            restore_fullsync_chunk_v2_head(
                &store,
                &blockchain,
                chunk_v2_gen,
                chunk_prev_v2_head,
                &chunk_numbers_and_hashes,
            )
            .await;
            if superseded_cancellation {
                drain_res?;
                return Ok(BatchPublishOutcome::Stale);
            }
            if let Err(drain_err) = drain_res {
                warn!(
                    error = %drain_err,
                    "Failed to drain persist worker while handling full-sync batch error"
                );
            }
            if let Some(batch_failure) = batch_failure {
                warn!("Failed to add block during FullSync: {err}");
                // Mark the failing block and every remaining descendant across the full batch
                // with `last_valid_hash`.
                if let ChainError::InvalidBlock(_) = err {
                    let mut block_hashes_with_invalid_ancestor: Vec<H256> = vec![];
                    if let Some(index) = all_blocks_hashes
                        .iter()
                        .position(|x| x == &batch_failure.failed_block_hash)
                    {
                        block_hashes_with_invalid_ancestor = all_blocks_hashes[index..].to_vec();
                    }

                    for hash in block_hashes_with_invalid_ancestor {
                        store
                            .set_latest_valid_ancestor(hash, batch_failure.last_valid_hash)
                            .await?;
                    }
                }
            }
            return Err(err.into());
        }

        // Drain all queued block writes & surface any deferred persistence errors (even if
        // another concurrent caller consumed `last_flush_error`) BEFORE publishing this chunk
        // as canonical (and before releasing depth-commit suppression).
        let drain_res = store
            .wait_for_persistence_idle_since(persist_err_epoch)
            .await;
        drop(suppression_guard);
        if let Err(err) = drain_res {
            restore_fullsync_chunk_v2_head(
                &store,
                &blockchain,
                chunk_v2_gen,
                chunk_prev_v2_head,
                &chunk_numbers_and_hashes,
            )
            .await;
            drop(watcher);
            return Err(err.into());
        }

        if store.is_inline_merkle_v2()
            && let Some(ref last_hdr) = chunk_last_header
        {
            // A competing FullSync chunk validates via non-publishing preview (single block) or
            // restores the prior canonical head after staging (multi-block) until canonical FCU
            // selects the chunk. Materialize exact `chunk_last_hash` under `v2_branch_lock`
            // immediately before publishing canonical metadata.
            let reconcile_res = {
                let _v2_guard = store.lock_v2_branch_mutation()?;
                if !store.inline_merkle_v2_can_extend_block(
                    chunk_last_number,
                    chunk_last_hash,
                    last_hdr.state_root,
                ) {
                    blockchain.reconcile_v2_state_to_block(last_hdr)
                } else {
                    Ok(())
                }
            };
            if let Err(err) = reconcile_res {
                restore_fullsync_chunk_v2_head(
                    &store,
                    &blockchain,
                    chunk_v2_gen,
                    chunk_prev_v2_head,
                    &chunk_numbers_and_hashes,
                )
                .await;
                drop(watcher);
                return Err(err.into());
            }
        }

        let publish_res = publish_synced_batch(
            &store,
            Some(peers),
            &batch_target,
            run_first_number,
            run.parent_hash,
            run.blocks.clone(),
            chunk_last_number,
            chunk_last_hash,
            chunk_last_state_root,
            blockchain.options.max_reorg_depth,
        )
        .await;
        match publish_res {
            Ok(BatchPublishOutcome::Published) => {
                offset = offset.saturating_add(take);
                *unpublished = UnpublishedBlocks::default();
            }
            // EthrexDB holds one branch at a time, and only within its rollback window: there
            // the canonical head's state goes back in and the cycle ends.
            Ok(BatchPublishOutcome::Unpublished) if !store.is_inline_merkle_v2() => {
                *unpublished = run;
            }
            Ok(BatchPublishOutcome::Unpublished | BatchPublishOutcome::Stale) => {
                restore_fullsync_chunk_v2_head(
                    &store,
                    &blockchain,
                    chunk_v2_gen,
                    chunk_prev_v2_head,
                    &chunk_numbers_and_hashes,
                )
                .await;
                drop(watcher);
                return Ok(BatchPublishOutcome::Stale);
            }
            Err(err) => {
                // Only restore the previous EthrexDB head if RocksDB positively proves FCU did NOT
                // commit `chunk_last_hash` as canonical. Abort rollback on lookup error so we never
                // revert behind a potentially committed canonical head.
                let committed = match store.get_canonical_block_hash_sync(chunk_last_number) {
                    Ok(hash_opt) => hash_opt == Some(chunk_last_hash),
                    Err(lookup_err) => {
                        error!(
                            chunk_last_number,
                            chunk_last_hash = %chunk_last_hash,
                            error = %lookup_err,
                            "Storage error verifying canonical commit after FullSync FCU failure; skipping EthrexDB rollback"
                        );
                        true
                    }
                };
                if !committed {
                    restore_fullsync_chunk_v2_head(
                        &store,
                        &blockchain,
                        chunk_v2_gen,
                        chunk_prev_v2_head,
                        &chunk_numbers_and_hashes,
                    )
                    .await;
                }
                drop(watcher);
                return Err(err);
            }
        }
    }
    drop(watcher);

    blockchain.cancel_superseded_payload_builds().await;

    let execution_time: f64 = execution_start.elapsed().as_millis() as f64 / 1000.0;
    let blocks_per_second = blocks_len as f64 / execution_time;

    info!(
        "Executed and stored {} blocks in {:.3} seconds ({:.3} blocks/s). First block: {} ({}). Last block: {} ({}).",
        blocks_len,
        execution_time,
        blocks_per_second,
        first_block_number,
        first_block_hash,
        last_block_number,
        last_block_hash
    );
    Ok(if unpublished.blocks.is_empty() {
        BatchPublishOutcome::Published
    } else {
        BatchPublishOutcome::Unpublished
    })
}

/// Safely restores EthrexDB's active head after a failed FullSync chunk while strictly respecting
/// concurrent Engine API FCU canonicalization (`fcu_lock -> v2_branch_lock`, matching
/// `fork_choice.rs`). Never rolls back a now-canonical head or past a newer canonical head.
async fn restore_fullsync_chunk_v2_head(
    store: &Store,
    blockchain: &Blockchain,
    chunk_v2_gen: u64,
    prev_head: Option<(u64, H256, H256)>,
    chunk_slice: &[(u64, H256)],
) {
    if !store.is_inline_merkle_v2() {
        return;
    }
    let _fcu_guard = store.lock_fcu().await;
    let Ok(_v2_guard) = store.lock_v2_branch_mutation() else {
        return;
    };
    if store.inline_merkle_v2_generation() != chunk_v2_gen {
        return;
    }
    let Some((prev_num, prev_hash, prev_root)) = prev_head else {
        return;
    };
    let Some((cur_num, cur_hash, cur_root)) = store.inline_merkle_v2_head_block() else {
        return;
    };
    if (cur_num, cur_hash, cur_root) == (prev_num, prev_hash, prev_root) {
        return;
    }
    if !chunk_slice
        .iter()
        .any(|&(n, h)| n == cur_num && h == cur_hash)
    {
        return;
    }
    let canon_latest = match store.get_latest_block_number() {
        Ok(n) => Some(n),
        Err(err) => {
            error!(
                error = %err,
                "Failed to read latest canonical block number during FullSync chunk rollback; aborting rollback to avoid displacing canonical state"
            );
            return;
        }
    };
    let cur_is_canonical = match store.get_canonical_block_hash_sync(cur_num) {
        Ok(hash_opt) => {
            canon_latest.is_some_and(|latest| cur_num <= latest) && hash_opt == Some(cur_hash)
        }
        Err(err) => {
            error!(
                cur_num,
                cur_hash = %cur_hash,
                error = %err,
                "Failed to read canonical block hash during FullSync chunk rollback; aborting rollback to avoid displacing canonical state"
            );
            return;
        }
    };
    if cur_is_canonical {
        return;
    }
    let canon_hdr = match canon_latest {
        Some(latest) => match store.get_canonical_block_hash_sync(latest) {
            Ok(Some(h)) => match store.get_block_header_by_hash(h) {
                Ok(hdr) => hdr,
                Err(err) => {
                    error!(
                        latest,
                        canon_hash = %h,
                        error = %err,
                        "Failed to read canonical header during FullSync chunk rollback; aborting rollback"
                    );
                    return;
                }
            },
            Ok(None) => None,
            Err(err) => {
                error!(
                    latest,
                    error = %err,
                    "Failed to read latest canonical hash during FullSync chunk rollback; aborting rollback"
                );
                return;
            }
        },
        None => None,
    };
    // Prefer restoring the current canonical head whenever canonical advanced OR reorged onto an
    // equal-height competing branch (`canon.number >= prev_num && canon.hash() != prev_hash`) so
    // failed FullSync rollback can NEVER displace a concurrently canonicalized branch.
    let restored = if let Some(ref canon) = canon_hdr
        && (canon.number > prev_num || (canon.number == prev_num && canon.hash() != prev_hash))
    {
        blockchain
            .reconcile_v2_state_to_block(canon)
            .map_err(|e| e.to_string())
    } else if prev_hash != H256::zero() {
        match store.get_block_header_by_hash(prev_hash) {
            Ok(Some(prev_header)) => blockchain
                .reconcile_v2_state_to_block(&prev_header)
                .map_err(|e| e.to_string()),
            Ok(None) => store
                .rollback_inline_merkle_v2_to_block(prev_num, prev_hash, prev_root)
                .map_err(|e| e.to_string()),
            Err(err) => {
                error!(
                    prev_num,
                    prev_hash = %prev_hash,
                    error = %err,
                    "Failed to read previous header during FullSync chunk rollback; aborting rollback"
                );
                return;
            }
        }
    } else {
        store
            .rollback_inline_merkle_v2_to_block(prev_num, prev_hash, prev_root)
            .map_err(|e| e.to_string())
    };
    if let Err(rb_err) = restored {
        warn!(
            prev_num,
            prev_hash = %prev_hash,
            error = %rb_err,
            "Failed to restore EthrexDB v2 head after FullSync chunk failure; falling back to canonical head"
        );
        if let Some(canon) = canon_hdr
            && store.inline_merkle_v2_head_block()
                != Some((canon.number, canon.hash(), canon.state_root))
            && let Err(canon_err) = blockchain.reconcile_v2_state_to_block(&canon)
        {
            warn!(
                canon_num = canon.number,
                canon_hash = %canon.hash(),
                error = %canon_err,
                "Failed to restore canonical EthrexDB v2 head after FullSync chunk failure"
            );
        }
    }
}

/// Executes the given blocks and stores them.
///
/// Both paths execute block-by-block through the same validated pipeline
/// (`add_block_pipeline_bounded`), which builds fresh per-block VM state. When the sync
/// head is found the blocks run sequentially on a blocking thread; otherwise
/// `add_blocks_in_batch` runs them with BAL fetching, progress logging and cancellation.
#[allow(clippy::too_many_arguments)]
async fn add_blocks(
    blockchain: Arc<Blockchain>,
    blocks: Vec<Block>,
    bals: Vec<Option<BlockAccessList>>,
    sync_head_found: bool,
    cancel_token: CancellationToken,
    store: Store,
    authorized_fcu_epoch: u64,
    suppression_guard: DepthCommitSuppressionGuard,
) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
    if sync_head_found {
        return run_blocks_pipeline(
            blockchain,
            blocks,
            bals,
            cancel_token,
            store,
            authorized_fcu_epoch,
            suppression_guard,
        )
        .await;
    }
    let _suppression_guard = suppression_guard;
    blockchain
        .add_blocks_in_batch(blocks, &bals, cancel_token)
        .await
}

#[cfg(test)]
type PipelineWorkerHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
static PIPELINE_WORKER_ENTER_HOOK: std::sync::Mutex<Option<PipelineWorkerHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static PIPELINE_WORKER_EXIT_HOOK: std::sync::Mutex<Option<PipelineWorkerHook>> =
    std::sync::Mutex::new(None);

async fn run_blocks_pipeline(
    blockchain: Arc<Blockchain>,
    blocks: Vec<Block>,
    bals: Vec<Option<BlockAccessList>>,
    cancel_token: CancellationToken,
    store: Store,
    authorized_fcu_epoch: u64,
    suppression_guard: DepthCommitSuppressionGuard,
) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
    tokio::task::spawn_blocking(move || {
        // Hold `suppression_guard` inside the blocking worker so dropping the outer async
        // future never releases depth-commit suppression while a block is still executing.
        #[cfg(test)]
        struct ExitHookGuard;
        #[cfg(test)]
        impl Drop for ExitHookGuard {
            fn drop(&mut self) {
                let exit_hook = PIPELINE_WORKER_EXIT_HOOK
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(hook) = exit_hook {
                    hook();
                }
            }
        }
        // Declare `_exit_hook` BEFORE `_suppression_guard` so `_suppression_guard` drops FIRST
        // (Rust drops locals in reverse declaration order), allowing tests waiting on exit to
        // observe the released suppression state immediately.
        #[cfg(test)]
        let _exit_hook = ExitHookGuard;
        let _suppression_guard = suppression_guard;
        #[cfg(test)]
        {
            let enter_hook = PIPELINE_WORKER_ENTER_HOOK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = enter_hook {
                hook();
            }
        }
        let mut last_valid_hash = blocks
            .first()
            .map(|block| block.header.parent_hash)
            .unwrap_or_default();
        for (block, bal) in blocks.into_iter().zip(bals) {
            if cancel_token.is_cancelled() || store.fcu_epoch() != authorized_fcu_epoch {
                return Err((
                    ChainError::Custom(FULL_SYNC_SUPERSEDED_MSG.to_string()),
                    None,
                ));
            }
            let block_hash = block.hash();
            blockchain
                .add_block_pipeline_bounded(block, bal.map(Arc::new), DB_COMMIT_THRESHOLD)
                .map(|_| ())
                .map_err(|e| {
                    (
                        e,
                        Some(BatchBlockProcessingFailure {
                            last_valid_hash,
                            failed_block_hash: block_hash,
                        }),
                    )
                })?;
            last_valid_hash = block_hash;
        }
        Ok(())
    })
    .await
    .map_err(|e| (ChainError::Custom(e.to_string()), None))?
}

#[cfg(test)]
#[path = "full_soundness_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "full_invalid_body_tests.rs"]
mod invalid_body_tests;
