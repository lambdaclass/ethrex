//! Full sync's header download for a long gap: the headers from the sync head down to the
//! executed state head, fetched in parallel windows and verified top-down from the sync
//! head's hash, kept in `FULLSYNC_HEADERS` across cycles so a restarted or paused sync
//! reuses what it already verified.
//!
//! The verified stretch is recorded as a [`FullSyncHeadersCheckpoint`]. Every run of
//! headers, from any fetch, is written by [`commit_run`], the one place that moves the
//! checkpoint. A run's write lands while the next window is fetched, one write at a time, in
//! order (see [`PendingWrite`]).
//!
//! A checkpoint found stored says where a chain should be, not that it is there: its headers
//! may have been rewritten since, and the two ends holding says nothing of the ones between.
//! The headers it covers are used only once hashed down from a hash the sync head leads to
//! (see [`Store::verify_fullsync_chain`]), so a stretch of another chain among them is found
//! before any block on it executes.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use ethrex_common::{
    H256,
    types::{BlockHeader, BlockNumber},
};
use ethrex_storage::{FullSyncHeadersCheckpoint, Store};
use tokio::{
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::peers::SyncPeers;
use super::{hashes_to, is_resume_point, sync_head_executed};
use crate::rlpx::eth::blocks::{BLOCK_HEADER_LIMIT, HashOrNumber};
use crate::sync::SyncError;

/// Headers fetched and verified as one window: about 80 MB in memory.
pub(super) const HEADER_WINDOW_SIZE: u64 = 131_072;
/// At or below this many headers left to fetch, they are fetched by hash, one request
/// after the other, instead of in parallel windows.
pub(super) const BY_HASH_GAP: u64 = 4_096;
/// Most header requests in flight while a window is fetched.
const MAX_CONCURRENT_HEADER_REQUESTS: usize = 96;
/// Most header requests full sync keeps in flight to one peer at a time, so a few fast
/// peers are not left serving every request while the rest sit idle.
const MAX_HEADER_REQUESTS_PER_PEER: usize = 4;
/// Fewest header requests in flight while a window is fetched, however few peers there are.
const MIN_CONCURRENT_HEADER_REQUESTS: usize = 4;
/// Peers of one window whose replies may turn out to be from another chain and be fetched
/// again by hash. More means peers widely answer with another chain at these heights (the
/// sync head is on a minority fork), so the rest of the window is fetched by hash instead.
/// Counted by peer, not by reply: one peer on another chain serves several replies of a
/// window.
const MAX_FORKED_PEERS_PER_WINDOW: usize = 2;
/// Canonical blocks below the head searched for the executed state head: as many as the
/// largest batch full sync executes at once, so a head a whole batch past its state on disk is
/// still found.
const STATE_HEAD_PROBE_LIMIT: u64 = 4096;
/// Headers between progress logs.
const PROGRESS_LOG_INTERVAL: u64 = 250_000;

/// Sizes and patience of the header download; tests shrink them.
#[derive(Debug, Clone)]
pub(super) struct HeaderDownloadConfig {
    /// Headers fetched and verified as one window.
    pub window: u64,
    /// At or below this many headers left, they are fetched by hash.
    pub by_hash_gap: u64,
    /// Headers asked of one peer in one request.
    pub chunk: u64,
    /// Peers tried for one request before it is given up.
    pub attempts: usize,
    /// How long to wait for a peer to be free.
    pub peer_wait: Duration,
    /// Waits for a free peer before a fetch is given up.
    pub max_peer_waits: u32,
}

impl HeaderDownloadConfig {
    pub(super) const PRODUCTION: Self = Self {
        window: HEADER_WINDOW_SIZE,
        by_hash_gap: BY_HASH_GAP,
        chunk: BLOCK_HEADER_LIMIT,
        attempts: 8,
        peer_wait: Duration::from_millis(500),
        max_peer_waits: 60,
    };
}

/// How the header download for a cycle ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HeaderChain {
    /// `FULLSYNC_HEADERS` holds the verified chain of blocks `start..=target`, and the
    /// parent of `start` is executed.
    Ready {
        start: BlockNumber,
        target: BlockNumber,
    },
    /// The chain does not run through the state head: it forks off at or below it. The
    /// headers above are written; the walk by hash carries on from `hash`, the parent of
    /// the lowest one, looking for a block it can execute on.
    ContinueFrom(H256),
    /// Cancelled, or peers would not serve the headers: the cycle stops and a later one
    /// resumes from what is written.
    Paused,
    /// The sync head was executed through the engine meanwhile.
    HeadExecuted,
}

/// Ranges a cycle publishes ahead of the body download, beyond the ones it downloads bodies
/// for: enough to read the next range while the current one downloads.
const HEADER_RANGE_QUEUE: usize = 2;

/// Consecutive headers authenticated end to end: blocks `first..=last`, ascending, the
/// first building on `parent_hash`, the last hashing to `last_hash`. [`Self::new`] only makes
/// one out of headers that rest on a block the cycle already holds, and whoever takes one
/// checks it against the block before it ([`Self::builds_on`]), so a stretch nothing anchors
/// is never handed to execution.
///
/// What anchors the top of the chain is the header download that verified it: top-down from
/// the consensus client's sync head (see [`download_header_chain`]), the chain stored by an
/// earlier cycle for that same head, hashed down from it again (see [`cached_chain_reaches`]),
/// or a walk by hash from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedHeaderRange {
    pub first: BlockNumber,
    pub last: BlockNumber,
    pub parent_hash: H256,
    pub last_hash: H256,
    pub headers: Vec<BlockHeader>,
}

impl VerifiedHeaderRange {
    /// The range of `headers` (ascending) if they are one chain of consecutive blocks whose
    /// first block is the child of `anchor` (number and hash); `None` otherwise, or when there
    /// are none.
    pub fn new(headers: Vec<BlockHeader>, anchor: (BlockNumber, H256)) -> Option<Self> {
        let (first, last) = (headers.first()?, headers.last()?);
        let range = Self {
            first: first.number,
            last: last.number,
            parent_hash: first.parent_hash,
            last_hash: last.hash(),
            headers,
        };
        range.builds_on(anchor).then_some(range)
    }

    /// Whether the range continues block `previous` (number and hash): its headers are one
    /// chain of consecutive blocks from the child of `previous` to the block the range says it
    /// ends at.
    pub fn builds_on(&self, previous: (BlockNumber, H256)) -> bool {
        previous.0.checked_add(1) == Some(self.first)
            && self.parent_hash == previous.1
            && self.headers.first().is_some_and(|first| {
                first.number == self.first && first.parent_hash == self.parent_hash
            })
            && is_run_of(&self.headers, (self.last, self.last_hash))
    }
}

/// Where the headers a cycle executes are, once verified.
#[derive(Debug)]
pub(super) enum HeaderRangeSource {
    /// One batch held in memory, ascending.
    Single(Vec<BlockHeader>),
    /// `FULLSYNC_HEADERS` from block `start` through block `end`.
    Stored {
        start: BlockNumber,
        end: BlockNumber,
    },
}

impl HeaderRangeSource {
    /// The block the lowest header builds on (number and hash), which must be executed: what
    /// the first range published has to rest on. Taken from the header, not from the canonical
    /// chain, which a forkchoice update may have moved since the headers were verified, or may
    /// move at any time until the blocks on it are stored: whether the block still is canonical
    /// is checked when they are made canonical, under the forkchoice lock.
    ///
    /// The zero block when there is no header to read: an empty source publishes nothing, and
    /// a stored header that went missing is found out when its range is read.
    pub(super) fn executed_anchor(&self, store: &Store) -> Result<(BlockNumber, H256), SyncError> {
        let lowest = match self {
            Self::Single(headers) => headers.first().cloned(),
            Self::Stored { start, end } if start <= end => store.get_fullsync_header(*start)?,
            Self::Stored { .. } => None,
        };
        let Some(lowest) = lowest else {
            return Ok((0, H256::zero()));
        };
        let executed = match store.get_block_header_by_hash(lowest.parent_hash)? {
            Some(parent) if parent.number.checked_add(1) == Some(lowest.number) => {
                store.has_state_root(parent.state_root)?
            }
            _ => false,
        };
        if !executed {
            warn!(
                number = lowest.number,
                parent_hash = ?lowest.parent_hash,
                "The headers to sync do not lead down to an executed block"
            );
            return Err(SyncError::InvalidRangeReceived);
        }
        let parent_number = lowest
            .number
            .checked_sub(1)
            .ok_or(SyncError::InvalidRangeReceived)?;
        Ok((parent_number, lowest.parent_hash))
    }
}

/// A range published for the body download, and whether it is the cycle's last.
pub(super) type PublishedRange = Result<(VerifiedHeaderRange, bool), SyncError>;

/// Publishes the headers of `source` as [`VerifiedHeaderRange`]s of at most `batch_size`
/// blocks, in order, the first resting on `anchor` (the executed block they build on) and each
/// one after on the range before it, into a queue of [`HEADER_RANGE_QUEUE`] ranges: the body
/// download takes each one as it comes, while the next is read. A stretch that does not hold
/// (see [`read_stored_range`]) is published as the error that ends the cycle, and nothing is
/// published after it. Stops when `cancel` fires or the receiver is dropped.
pub(super) fn publish_header_ranges(
    store: Store,
    source: HeaderRangeSource,
    anchor: (BlockNumber, H256),
    batch_size: u64,
    cancel: CancellationToken,
) -> tokio::sync::mpsc::Receiver<PublishedRange> {
    let (ranges, published) = tokio::sync::mpsc::channel(HEADER_RANGE_QUEUE);
    tokio::spawn(async move {
        match source {
            HeaderRangeSource::Single(headers) => {
                if headers.is_empty() {
                    return;
                }
                let range = VerifiedHeaderRange::new(headers, anchor)
                    .map(|range| (range, true))
                    .ok_or(SyncError::InvalidRangeReceived);
                let _ = ranges.send(range).await;
            }
            HeaderRangeSource::Stored { start, end } => {
                let mut anchor = anchor;
                let mut first = start;
                while first <= end && !cancel.is_cancelled() {
                    let last = end.min(first.saturating_add(batch_size.max(1).saturating_sub(1)));
                    let range = read_stored_range(&store, first, last, anchor)
                        .await
                        .map(|range| (range, last == end));
                    if let Ok((range, _)) = &range {
                        anchor = (range.last, range.last_hash);
                    }
                    let failed = range.is_err();
                    if ranges.send(range).await.is_err() || failed {
                        return;
                    }
                    let Some(next) = last.checked_add(1) else {
                        return;
                    };
                    first = next;
                }
            }
        }
    });
    published
}

/// Reads the stored headers of blocks `first..=last` as one range resting on `anchor`. They
/// must all be there, numbered in order, and form one chain building on `anchor`. Anything
/// else means the stored headers no longer hold what the header download verified (a build
/// without checkpoints rewrote or cleared them): they are cleared, so the next cycle fetches
/// them again, and the cycle fails.
pub(super) async fn read_stored_range(
    store: &Store,
    first: BlockNumber,
    last: BlockNumber,
    anchor: (BlockNumber, H256),
) -> Result<VerifiedHeaderRange, SyncError> {
    let size = last
        .checked_sub(first)
        .and_then(|span| span.checked_add(1))
        .ok_or(SyncError::InvalidRangeReceived)?;
    let headers: Option<Vec<BlockHeader>> = store
        .read_fullsync_batch(first, size)
        .await?
        .into_iter()
        .collect();
    match headers.and_then(|headers| VerifiedHeaderRange::new(headers, anchor)) {
        Some(range) if range.last == last => Ok(range),
        _ => {
            warn!(
                first,
                last, "Stored full-sync headers are missing or broken; clearing them"
            );
            store.clear_fullsync_headers().await?;
            Err(SyncError::MissingFullsyncBatch)
        }
    }
}

/// The highest canonical block whose state is on disk, among the
/// [`STATE_HEAD_PROBE_LIMIT`] up to `local_head`, with its hash: the block full sync
/// executes on. `None` when there is none in that range (the parallel download is then not
/// used).
pub(super) fn find_state_head(
    store: &Store,
    local_head: BlockNumber,
) -> Result<Option<(BlockNumber, H256)>, SyncError> {
    for number in (local_head.saturating_sub(STATE_HEAD_PROBE_LIMIT)..=local_head).rev() {
        let Some(header) = store.get_block_header(number)? else {
            continue;
        };
        if is_resume_point(store, &header)? {
            return Ok(Some((number, header.hash())));
        }
    }
    Ok(None)
}

/// Reads stored [`FullSyncHeadersCheckpoint`] metadata without checking its stored endpoints.
fn read_checkpoint_metadata(store: &Store) -> Option<FullSyncHeadersCheckpoint> {
    match store.get_fullsync_headers_checkpoint() {
        Ok(Some(checkpoint)) => Some(checkpoint),
        Ok(None) => None,
        Err(err) => {
            warn!(%err, "Ignoring an unreadable fullsync headers checkpoint");
            None
        }
    }
}

/// The checkpoint, if one is stored, readable, and still matched by the headers stored at
/// its two ends. A build that predates checkpoints clears or rewrites the headers without
/// touching it. One that fails is ignored: the download then checks what is stored header by
/// header, and its first write replaces it.
///
/// The headers between the two ends are not read here: whoever uses them checks them first.
fn read_checkpoint(store: &Store) -> Option<FullSyncHeadersCheckpoint> {
    let checkpoint = read_checkpoint_metadata(store)?;
    let low_header = match store.get_fullsync_header(checkpoint.low_number) {
        Ok(header) => header,
        Err(err) => {
            warn!(
                %err,
                low = checkpoint.low_number,
                high = checkpoint.high_number,
                "Ignoring a fullsync headers checkpoint after failing to read its low endpoint"
            );
            return None;
        }
    };
    let high_header = match store.get_fullsync_header(checkpoint.high_number) {
        Ok(header) => header,
        Err(err) => {
            warn!(
                %err,
                low = checkpoint.low_number,
                high = checkpoint.high_number,
                "Ignoring a fullsync headers checkpoint after failing to read its high endpoint"
            );
            return None;
        }
    };
    let low_holds = low_header.as_ref().is_some_and(|header| {
        header.hash() == checkpoint.low_hash && header.parent_hash == checkpoint.low_parent_hash
    });
    let high_holds = high_header
        .as_ref()
        .is_some_and(|header| header.hash() == checkpoint.high_hash);
    if low_holds && high_holds {
        Some(checkpoint)
    } else {
        warn!(
            low = checkpoint.low_number,
            high = checkpoint.high_number,
            low_present = low_header.is_some(),
            low_holds,
            high_present = high_header.is_some(),
            high_holds,
            "Ignoring a fullsync headers checkpoint the stored headers no longer match"
        );
        None
    }
}

/// The header of the block hashing to `sync_head`, when it is the top of the chain an earlier
/// cycle stored: the stored header itself, hashed from its fields. It says nothing of the
/// blocks below: see [`cached_chain_reaches`].
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn stored_chain_top(
    store: &Store,
    sync_head: H256,
) -> Result<Option<BlockHeader>, SyncError> {
    let Some(checkpoint) =
        read_checkpoint(store).filter(|checkpoint| checkpoint.high_hash == sync_head)
    else {
        return Ok(None);
    };
    Ok(store
        .get_fullsync_header(checkpoint.high_number)?
        .filter(|header| hashes_to(header, sync_head)))
}

/// Whether the stored chain runs from the block after `state_head` (number and hash) up to
/// the sync head itself, so the cycle needs no header at all. Returns the sync head's
/// number when it does.
///
/// Every header is read and hashed, from the sync head's down: one that is missing or of
/// another chain leaves the checkpoint covering only the ones above it, and the download
/// fetches the rest.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn cached_chain_reaches(
    store: &Store,
    sync_head: H256,
    state_head: (BlockNumber, H256),
) -> Result<Option<BlockNumber>, SyncError> {
    // Load checkpoint metadata directly rather than rejecting on a missing already-executed
    // `low_number` endpoint; every required header in `first..=high` is cryptographically
    // authenticated below against `sync_head` and `state_head`.
    let Some(checkpoint) = read_checkpoint_metadata(store) else {
        return Ok(None);
    };
    if checkpoint.high_hash != sync_head || checkpoint.high_number <= state_head.0 {
        return Ok(None);
    }
    let Some(first) = state_head.0.checked_add(1) else {
        return Ok(None);
    };
    if checkpoint.low_number > first {
        return Ok(None);
    }
    if !store
        .get_fullsync_header(checkpoint.high_number)?
        .is_some_and(|header| {
            header.number == checkpoint.high_number && hashes_to(&header, sync_head)
        })
    {
        return Ok(None);
    }
    let grounded = store
        .get_fullsync_header(first)?
        .is_some_and(|header| header.number == first && header.parent_hash == state_head.1);
    if !grounded {
        return Ok(None);
    }
    let top = (checkpoint.high_number, sync_head);
    let verified = store
        .verify_fullsync_chain(top.0, top.1, first, top)
        .await?;
    if verified
        .is_some_and(|chain| chain.low_number == first && chain.low_parent_hash == state_head.1)
    {
        return Ok(Some(top.0));
    }
    warn!(
        first,
        last = top.0,
        verified_from = verified.map(|chain| chain.low_number),
        "The stored headers do not lead from the sync head down to the executed head; fetching the ones that do not hold"
    );
    Ok(None)
}

/// Whether [`download_header_chain`] applies to a cycle whose first batch is
/// `first_batch` (newest first): when it ends more than one block above the state head.
/// Closer, the first batch already reaches the state head, or the chain forks off below it,
/// and the walk by hash handles it as before.
pub(super) fn applies(first_batch: &[BlockHeader], state_head: BlockNumber) -> bool {
    first_batch
        .last()
        .is_some_and(|oldest| oldest.number > state_head.saturating_add(1))
}

/// Where the download is: the stretch below the chain written so far.
struct Descent {
    /// Number and hash of the sync head, the top of the chain.
    target: (BlockNumber, H256),
    /// Number and hash of the next header needed: the parent of the lowest one verified.
    expected: (BlockNumber, H256),
    /// The chain an earlier cycle stored, when this one has not reached it yet. It is the
    /// stored checkpoint while it is set. Once reached, its headers are checked before they
    /// are used, as those of a stretch with no checkpoint are.
    cache: Option<FullSyncHeadersCheckpoint>,
    /// Highest block of a stored stretch with no checkpoint (written before checkpoints
    /// existed) that seems to build on the state head: windows stop just above it, so
    /// its top is checked before anything there is fetched again.
    unverified_top: Option<BlockNumber>,
    /// Fetch by hash down to this block: the window there could not be fetched in
    /// parallel.
    by_hash_down_to: Option<BlockNumber>,
    /// Peers not to ask, or not first, this cycle.
    avoided: AvoidedPeers,
}

/// Peers that full sync learned not to download headers from, or not first.
#[derive(Debug, Default)]
pub(super) struct AvoidedPeers {
    /// Answered with another chain: never asked again.
    pub forked: HashSet<H256>,
    /// Sent fewer headers than asked. Allowed, as peers limit their replies, so it does not
    /// count against them, but one that sends a header at a time would hold the download to its
    /// pace were it still the first to be asked: only asked when no other peer is free.
    pub short: HashSet<H256>,
}

impl AvoidedPeers {
    /// Reserves the best peer outside `skip` that may be asked, one that has answered in full
    /// if there is any.
    async fn reserve<P: SyncPeers>(
        &self,
        peers: &P,
        skip: Vec<H256>,
    ) -> Result<Option<P::Peer>, SyncError> {
        let skip: Vec<H256> = self.forked.iter().copied().chain(skip).collect();
        if !self.short.is_empty() {
            let full_only = skip.iter().chain(&self.short).copied().collect();
            if let Some(peer) = peers.reserve_peer(full_only).await? {
                return Ok(Some(peer));
            }
        }
        Ok(peers.reserve_peer(skip).await?)
    }

    /// Notes that `peer` sent `got` usable headers of the `asked`.
    fn record_reply<P: SyncPeers>(
        &mut self,
        peers: &P,
        peer: H256,
        got: usize,
        asked: u64,
    ) -> Result<(), SyncError> {
        if u64::try_from(got).unwrap_or(u64::MAX) < asked {
            self.short.insert(peer);
        } else {
            peers.record_success(peer)?;
        }
        Ok(())
    }
}

impl Descent {
    /// Lowest block the next fetch may reach, from `height` down.
    fn floor(&self, height: BlockNumber, state_head: BlockNumber) -> BlockNumber {
        let mut floor = state_head.saturating_add(1);
        if let Some(cache) = &self.cache {
            if height > cache.high_number {
                floor = floor.max(cache.high_number.saturating_add(1));
            } else if height >= cache.low_number {
                floor = floor.max(cache.low_number);
            }
        }
        if let Some(top) = self.unverified_top
            && height > top
        {
            floor = floor.max(top.saturating_add(1));
        }
        floor
    }
}

/// The highest stored header from `state_head + 1` up to `target`, if the one at
/// `state_head + 1` builds on the state head: the top of a stretch an earlier version
/// stored without a checkpoint. Found by bisection, assuming the stretch has no hole, so
/// only a hint: what is really there is checked header by header.
fn unverified_stretch_top(
    store: &Store,
    state_head: (BlockNumber, H256),
    target: BlockNumber,
) -> Result<Option<BlockNumber>, SyncError> {
    let Some(first) = state_head.0.checked_add(1) else {
        return Ok(None);
    };
    if store
        .get_fullsync_header(first)?
        .is_none_or(|header| header.parent_hash != state_head.1)
    {
        return Ok(None);
    }
    let (mut low, mut high) = (first, target);
    while low < high {
        let mid = low.saturating_add(high.saturating_sub(low).div_ceil(2));
        if store.get_fullsync_header(mid)?.is_some() {
            low = mid;
        } else {
            high = mid.saturating_sub(1);
        }
    }
    Ok(Some(low))
}

/// Downloads the headers from the sync head down to the block after `state_head`
/// (number and hash) into `FULLSYNC_HEADERS`, reusing what earlier cycles verified.
///
/// `first_batch` holds the newest headers, newest first, the first being the sync head's,
/// fetched and checked against its hash by the caller (see [`applies`]). From there each
/// step needs the header with a known number and hash, the parent of the lowest one
/// written:
///
/// - When a stretch stored by an earlier cycle holds it, with a checkpoint or without one,
///   nothing is fetched: the stretch is checked down from there
///   ([`Store::verify_fullsync_chain`]) and the step jumps below what holds.
/// - Above the chain the checkpoint describes, fetches stop at its top; if the chain is not
///   the target's there, the fetch at its heights finds where the two part, and the stored
///   chain keeps only what is below.
/// - Otherwise a window of [`HEADER_WINDOW_SIZE`] headers is fetched by number from many
///   peers at once and verified top-down from the known hash, refetching by hash the
///   replies from peers on another chain; within [`BY_HASH_GAP`] of the state head, or
///   where a window cannot be fetched, the headers are fetched by hash.
///
/// Ends when the chain reaches the state head: [`HeaderChain::Ready`] if it runs through
/// it, [`HeaderChain::ContinueFrom`] if it does not. A block executed meanwhile that the
/// chain runs through ends it early, from that block.
///
/// However it ends, error included, the last run's write has landed by the time it
/// returns, and a failed write is the error returned.
#[allow(clippy::too_many_arguments)]
pub(super) async fn download_header_chain<P: SyncPeers>(
    peers: &P,
    store: &Store,
    cancel: &CancellationToken,
    first_batch: Vec<BlockHeader>,
    state_head: (BlockNumber, H256),
    local_head: BlockNumber,
    fcu_head_hash: H256,
    config: &HeaderDownloadConfig,
) -> Result<HeaderChain, SyncError> {
    let mut pending = PendingWrite::default();
    let outcome = descend(
        peers,
        store,
        cancel,
        first_batch,
        state_head,
        local_head,
        fcu_head_hash,
        config,
        &mut pending,
    )
    .await;
    pending.settle().await?;
    outcome
}

/// The write of the run committed last, landing while the next window is fetched. There is
/// at most one: it is waited for before the next run is planned (so writes land in the
/// order the runs were verified), before the download reads a header above the next one
/// needed or checks a stored stretch (which writes checkpoints), and before the download
/// returns. Reading the header at the next height needed does not wait: no write holds it.
#[derive(Default)]
struct PendingWrite(Option<JoinHandle<Result<(), SyncError>>>);

impl PendingWrite {
    /// Waits for the write in flight, if any, and returns how it ended.
    async fn settle(&mut self) -> Result<(), SyncError> {
        match self.0.take() {
            Some(write) => write.await?,
            None => Ok(()),
        }
    }
}

/// The body of [`download_header_chain`], leaving the last write in `pending`.
#[allow(clippy::too_many_arguments)]
async fn descend<P: SyncPeers>(
    peers: &P,
    store: &Store,
    cancel: &CancellationToken,
    first_batch: Vec<BlockHeader>,
    state_head: (BlockNumber, H256),
    local_head: BlockNumber,
    fcu_head_hash: H256,
    config: &HeaderDownloadConfig,
    pending: &mut PendingWrite,
) -> Result<HeaderChain, SyncError> {
    let top = first_batch.first().ok_or(SyncError::NoBlocks)?;
    let target = (top.number, top.hash());
    let cache = read_checkpoint(store).filter(|cache| cache.high_number > state_head.0);
    let unverified_top = match cache {
        Some(_) => None,
        None => unverified_stretch_top(store, state_head, target.0)?,
    };
    let mut descent = Descent {
        target,
        expected: target,
        cache,
        unverified_top,
        by_hash_down_to: None,
        avoided: AvoidedPeers::default(),
    };
    let first_run: Vec<BlockHeader> = first_batch.into_iter().rev().collect();
    if !is_run_of(&first_run, descent.expected) {
        return Err(SyncError::InvalidRangeReceived);
    }
    commit_run(store, &mut descent, first_run, pending).await?;

    let started = Instant::now();
    let mut downloaded = 0u64;
    let mut next_log = PROGRESS_LOG_INTERVAL;
    let mut verified_stretches = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Ok(HeaderChain::Paused);
        }
        if sync_head_executed(store, fcu_head_hash)? {
            return Ok(HeaderChain::HeadExecuted);
        }
        let (height, hash) = descent.expected;
        if height <= state_head.0 {
            // The chain reaches the state head: the header there must be the state head.
            pending.settle().await?;
            let state_head_next = state_head.0.saturating_add(1);
            let at_state_head = if height == state_head.0 {
                hash
            } else {
                store
                    .get_fullsync_header(state_head_next)?
                    .ok_or(SyncError::CorruptDB)?
                    .parent_hash
            };
            return Ok(if at_state_head == state_head.1 {
                HeaderChain::Ready {
                    start: state_head_next,
                    target: target.0,
                }
            } else {
                warn!(
                    state_head = state_head.0,
                    "The sync head's chain does not run through the executed state head; walking back by hash"
                );
                HeaderChain::ContinueFrom(at_state_head)
            });
        }

        // A stretch an earlier cycle stored may already hold the header needed here. The
        // header at `height` is not in the write in flight: that one only holds headers the
        // stretch lacks.
        if descent.cache.is_none()
            && store
                .get_fullsync_header(height)?
                .is_some_and(|header| header.hash() == hash)
        {
            // Checking the stretch writes checkpoints, and may read below it what the run in
            // flight writes: that one lands first.
            pending.settle().await?;
            if let Some(checkpoint) = store
                .verify_fullsync_chain(height, hash, state_head.0.saturating_add(1), target)
                .await?
            {
                verified_stretches = verified_stretches.saturating_add(1);
                info!(
                    from = checkpoint.low_number,
                    to = height,
                    "Reusing headers stored by an earlier sync"
                );
                descent.expected = (
                    checkpoint.low_number.saturating_sub(1),
                    checkpoint.low_parent_hash,
                );
                descent.unverified_top = None;
                continue;
            }
        }
        if descent.unverified_top.is_some_and(|top| height <= top) {
            // Its top is not on this chain: it is fetched and overwritten like any other.
            descent.unverified_top = None;
        }

        let floor = descent.floor(height, state_head.0);
        if descent.by_hash_down_to.is_some_and(|stop| height < stop) {
            descent.by_hash_down_to = None;
        }
        let run = if descent.by_hash_down_to.is_some()
            || height.saturating_sub(state_head.0) <= config.by_hash_gap
        {
            let limit = config
                .chunk
                .min(height.saturating_sub(floor).saturating_add(1));
            let avoided = &mut descent.avoided;
            match fetch_by_hash(peers, hash, height, limit, avoided, cancel, config).await? {
                Some((run, _)) => run,
                None => {
                    if !cancel.is_cancelled() {
                        warn!(
                            height,
                            "Peers did not serve the headers below; stopping the header download"
                        );
                    }
                    return Ok(HeaderChain::Paused);
                }
            }
        } else {
            let low = floor.max(height.saturating_add(1).saturating_sub(config.window));
            match fetch_verified_window(
                peers,
                low,
                height,
                hash,
                &mut descent.avoided,
                cancel,
                config,
            )
            .await?
            {
                VerifiedWindow::Whole(run) => run,
                VerifiedWindow::Suffix(run) => {
                    debug!(
                        low,
                        height,
                        verified = run.len(),
                        "Fetching the rest of the header window by hash"
                    );
                    descent.by_hash_down_to = Some(low);
                    if run.is_empty() {
                        continue;
                    }
                    run
                }
                VerifiedWindow::Cancelled => return Ok(HeaderChain::Paused),
            }
        };

        let resumable = highest_resume_point(store, &run, local_head)?;
        downloaded = downloaded.saturating_add(u64::try_from(run.len()).unwrap_or(u64::MAX));
        commit_run(store, &mut descent, run, pending).await?;
        if let Some((number, hash)) = resumable
            && leads_down_to(store, &descent, (number, hash), target, pending).await?
        {
            info!(
                number,
                "Block executed meanwhile found on the sync head's chain; resuming from it"
            );
            return Ok(HeaderChain::Ready {
                start: number.saturating_add(1),
                target: target.0,
            });
        }
        if downloaded >= next_log {
            next_log = downloaded.saturating_add(PROGRESS_LOG_INTERVAL);
            let elapsed_ms = started.elapsed().as_millis().max(1);
            let rate = u64::try_from(
                u128::from(downloaded)
                    .saturating_mul(1_000)
                    .checked_div(elapsed_ms)
                    .unwrap_or(0),
            )
            .unwrap_or(u64::MAX);
            let remaining = descent.expected.0.saturating_sub(state_head.0);
            let eta_secs = remaining.checked_div(rate.max(1)).unwrap_or(0);
            info!(
                downloaded,
                remaining,
                headers_per_second = rate,
                eta_secs,
                reused_stretches = verified_stretches,
                "Full sync header download progress"
            );
        }
    }
}

/// The hash the chain of `headers` (newest first) has at block `number`: the parent hash of the
/// header right above it, or its own header's. `None` when they do not reach it.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn hash_at<'a>(
    headers: impl IntoIterator<Item = &'a BlockHeader>,
    number: BlockNumber,
) -> Option<H256> {
    headers.into_iter().find_map(|header| {
        if header.number.checked_sub(1) == Some(number) {
            Some(header.parent_hash)
        } else {
            (header.number == number).then(|| header.hash())
        }
    })
}

/// Whether `run`, ascending, is one chain of consecutive blocks whose top is `top` (number
/// and hash).
fn is_run_of(run: &[BlockHeader], top: (BlockNumber, H256)) -> bool {
    let Some(last) = run.last() else {
        return false;
    };
    last.number == top.0
        && last.hash() == top.1
        && run.windows(2).all(|pair| match pair {
            [older, newer] => {
                older.number.checked_add(1) == Some(newer.number)
                    && newer.parent_hash == older.hash()
            }
            _ => false,
        })
}

/// The highest block of `run` that was executed meanwhile (canonical, with its state on
/// disk), if any, with its hash: only blocks at or below `local_head` can be.
fn highest_resume_point(
    store: &Store,
    run: &[BlockHeader],
    local_head: BlockNumber,
) -> Result<Option<(BlockNumber, H256)>, SyncError> {
    for header in run.iter().rev() {
        if header.number <= local_head && is_resume_point(store, header)? {
            return Ok(Some((header.number, header.hash())));
        }
    }
    Ok(None)
}

/// Whether the stored headers lead from the sync head (`target`) down to `resume` (number and
/// hash), a block of the run just committed. The headers above the next one `descent` needs
/// are verified. Those below it are ones an earlier cycle stored, which the run met where both
/// chains hash the same and left in place (see [`plan_commit`]): nothing says the ones between
/// that block and `resume` are of this chain, so they are hashed down to it now. When they do
/// not hold, the download goes on from the next header needed, as for any stretch stored.
async fn leads_down_to(
    store: &Store,
    descent: &Descent,
    resume: (BlockNumber, H256),
    target: (BlockNumber, H256),
    pending: &mut PendingWrite,
) -> Result<bool, SyncError> {
    let (top, top_hash) = descent.expected;
    if top <= resume.0 {
        return Ok(true);
    }
    pending.settle().await?;
    let Some(resume_next) = resume.0.checked_add(1) else {
        return Ok(false);
    };
    let verified = store
        .verify_fullsync_chain(top, top_hash, resume_next, target)
        .await?;
    Ok(verified
        .is_some_and(|chain| chain.low_number == resume_next && chain.low_parent_hash == resume.1))
}

/// The checkpoint of the chain from the block `low` (its number, hash and parent hash) up
/// to the sync head.
fn checkpoint_to_target(
    low: (BlockNumber, H256, H256),
    target: (BlockNumber, H256),
) -> FullSyncHeadersCheckpoint {
    FullSyncHeadersCheckpoint {
        low_number: low.0,
        low_hash: low.1,
        low_parent_hash: low.2,
        high_number: target.0,
        high_hash: target.1,
    }
}

/// Writes `run`, verified headers of the chain ascending to `descent.expected`, and moves
/// the checkpoint and `descent` below it, in one atomic write each time. The write is left
/// in `pending`, landing while the next window is fetched, after the one before it: that
/// one is waited for first, as planning this one may read what it wrote. No write holds the
/// header `descent` goes to next.
///
/// - No earlier chain: the checkpoint becomes the chain from the run's lowest block to
///   the sync head.
/// - An earlier chain below the run: it stays the checkpoint, until the run builds on its
///   top, when the two become one checkpoint and the next step checks it from its top down.
/// - An earlier chain at the run's heights: the highest block where both hash the same
///   is where they part. Only the run above it is written, the two become one, and the next
///   step checks the earlier chain from that block down. If they agree nowhere, the earlier
///   chain keeps only what is below the run, or goes.
async fn commit_run(
    store: &Store,
    descent: &mut Descent,
    run: Vec<BlockHeader>,
    pending: &mut PendingWrite,
) -> Result<(), SyncError> {
    pending.settle().await?;
    let Some((headers, checkpoint)) = plan_commit(store, descent, run)? else {
        return Ok(());
    };
    let store = store.clone();
    pending.0 = Some(tokio::spawn(async move {
        store
            .add_fullsync_batch_with_checkpoint(headers, checkpoint)
            .await
            .map_err(SyncError::from)
    }));
    Ok(())
}

/// What [`commit_run`] writes for `run`: the headers and the checkpoint, with `descent`
/// moved below them. `None` for an empty run.
#[allow(clippy::type_complexity)]
fn plan_commit(
    store: &Store,
    descent: &mut Descent,
    run: Vec<BlockHeader>,
) -> Result<Option<(Vec<BlockHeader>, Option<FullSyncHeadersCheckpoint>)>, SyncError> {
    let Some(low) = run.first() else {
        return Ok(None);
    };
    let (lo, hi) = (low.number, descent.expected.0);
    let run_low = (lo, low.hash(), low.parent_hash);
    let below = (lo.saturating_sub(1), low.parent_hash);
    let target = descent.target;

    let cache = descent.cache.filter(|cache| hi >= cache.low_number);
    let Some(cache) = cache else {
        descent.cache = None;
        descent.expected = below;
        return Ok(Some((run, Some(checkpoint_to_target(run_low, target)))));
    };
    let cache_low = (cache.low_number, cache.low_hash, cache.low_parent_hash);

    if lo > cache.high_number {
        descent.expected = below;
        if below == (cache.high_number, cache.high_hash) {
            descent.cache = None;
            return Ok(Some((run, Some(checkpoint_to_target(cache_low, target)))));
        }
        return Ok(Some((run, Some(cache))));
    }

    let overlap = (lo.max(cache.low_number), hi.min(cache.high_number));
    match highest_shared_block(store, &run, overlap)? {
        Some((fork, shared_hash)) => {
            let low = if lo < cache.low_number {
                run_low
            } else {
                cache_low
            };
            let changed: Vec<BlockHeader> = run
                .into_iter()
                .filter(|header| header.number > fork || header.number < cache.low_number)
                .collect();
            descent.cache = None;
            descent.expected = (fork, shared_hash);
            Ok(Some((changed, Some(checkpoint_to_target(low, target)))))
        }
        None => {
            let kept = match lo.checked_sub(1).filter(|top| *top >= cache.low_number) {
                Some(top) => {
                    store
                        .get_fullsync_header(top)?
                        .map(|header| FullSyncHeadersCheckpoint {
                            high_number: top,
                            high_hash: header.hash(),
                            ..cache
                        })
                }
                None => None,
            };
            let checkpoint = kept.unwrap_or_else(|| checkpoint_to_target(run_low, target));
            descent.cache = kept;
            descent.expected = below;
            Ok(Some((run, Some(checkpoint))))
        }
    }
}

/// The highest block in `overlap` (inclusive) where the stored header and the one in
/// `run` hash the same, and that hash. Found by bisection, as two chains of parent hashes
/// that agree at a block agree at every block below it. Stored headers that are not one chain
/// may give a lower block, still one where the two hash the same.
fn highest_shared_block(
    store: &Store,
    run: &[BlockHeader],
    overlap: (BlockNumber, BlockNumber),
) -> Result<Option<(BlockNumber, H256)>, SyncError> {
    let Some(run_low) = run.first().map(|header| header.number) else {
        return Ok(None);
    };
    let shared = |number: BlockNumber| -> Result<Option<H256>, SyncError> {
        let Some(in_run) = number
            .checked_sub(run_low)
            .and_then(|offset| usize::try_from(offset).ok())
            .and_then(|index| run.get(index))
        else {
            return Ok(None);
        };
        Ok(store
            .get_fullsync_header(number)?
            .map(|stored| stored.hash())
            .filter(|stored| *stored == in_run.hash()))
    };
    let (mut low, mut high) = overlap;
    if low > high {
        return Ok(None);
    }
    let Some(mut shared_hash) = shared(low)? else {
        return Ok(None);
    };
    while low < high {
        let mid = low.saturating_add(high.saturating_sub(low).div_ceil(2));
        match shared(mid)? {
            Some(hash) => (low, shared_hash) = (mid, hash),
            None => high = mid.saturating_sub(1),
        }
    }
    Ok(Some((low, shared_hash)))
}

/// Fetches up to `limit` headers down from the one with `hash` at block `height`, from a
/// peer `avoided` allows, trying [`HeaderDownloadConfig::attempts`] peers. Returns them
/// ascending, with the peer that served them, or `None` when no peer did: the reply must
/// start with that header and walk down one block at a time, each header the parent of
/// the one before.
pub(super) async fn fetch_by_hash<P: SyncPeers>(
    peers: &P,
    hash: H256,
    height: BlockNumber,
    limit: u64,
    avoided: &mut AvoidedPeers,
    cancel: &CancellationToken,
    config: &HeaderDownloadConfig,
) -> Result<Option<(Vec<BlockHeader>, H256)>, SyncError> {
    let mut failed: Vec<H256> = Vec::new();
    let mut attempts = 0;
    let mut waits = 0;
    while attempts < config.attempts {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let Some(peer) = avoided.reserve(peers, failed.clone()).await? else {
            if !failed.is_empty() {
                // Every peer left has failed this request once: let them try again.
                failed.clear();
                continue;
            }
            if waits >= config.max_peer_waits || !wait_for_peer(cancel, config).await {
                return Ok(None);
            }
            waits = waits.saturating_add(1);
            continue;
        };
        let peer_id = P::peer_id(&peer);
        let reply = peers
            .request_headers(peer, HashOrNumber::Hash(hash), limit, true)
            .await;
        match reply.and_then(|headers| chain_down_from(headers, hash, height, limit)) {
            Some(run) => {
                avoided.record_reply(peers, peer_id, run.len(), limit)?;
                return Ok(Some((run, peer_id)));
            }
            None => {
                peers.record_failure(peer_id)?;
                failed.push(peer_id);
                attempts = attempts.saturating_add(1);
            }
        }
    }
    Ok(None)
}

/// `headers`, newest first, ascending if they are a run down from the header with `hash`
/// at block `height` of at most `limit` blocks, each the parent of the one before.
fn chain_down_from(
    headers: Vec<BlockHeader>,
    hash: H256,
    height: BlockNumber,
    limit: u64,
) -> Option<Vec<BlockHeader>> {
    let first = headers.first()?;
    let fits = u64::try_from(headers.len()).ok()? <= limit;
    let chained = headers.windows(2).all(|pair| match pair {
        [newer, older] => {
            older.number.checked_add(1) == Some(newer.number) && newer.parent_hash == older.hash()
        }
        _ => false,
    });
    (fits && first.number == height && first.hash() == hash && chained)
        .then(|| headers.into_iter().rev().collect())
}

/// Sleeps for a peer to free up; `false` when cancelled instead.
async fn wait_for_peer(cancel: &CancellationToken, config: &HeaderDownloadConfig) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(config.peer_wait) => true,
    }
}

/// Headers one peer sent for a stretch of a window.
#[derive(Debug)]
pub(super) struct Reply {
    /// Its first block.
    pub start: BlockNumber,
    /// Ascending, one chain of consecutive blocks from `start`.
    pub headers: Vec<BlockHeader>,
    /// The peer that sent it.
    pub peer: H256,
}

/// How fetching a window ended.
#[derive(Debug)]
pub(super) enum WindowFetch {
    /// Every block of the window, in replies ascending by first block.
    Complete(Vec<Reply>),
    Cancelled,
    /// A stretch failed every peer tried, or no peer freed up for too long.
    Failed,
}

/// A stretch of a window still to fetch.
struct Chunk {
    start: BlockNumber,
    len: u64,
    /// Peers that failed it, not asked for it again.
    failed: Vec<H256>,
    attempts: usize,
}

/// Fetches the headers of blocks `low..=high` by number, in chunks of
/// [`HeaderDownloadConfig::chunk`] asked of different peers at once: up to
/// [`MAX_HEADER_REQUESTS_PER_PEER`] per peer and that many times the peers overall, within
/// [`MIN_CONCURRENT_HEADER_REQUESTS`] and [`MAX_CONCURRENT_HEADER_REQUESTS`]. Peers are
/// picked best first, among those `avoided` allows.
///
/// Each reply is checked on its own: it starts at the chunk's first block, holds no more
/// than asked, and is one chain of consecutive blocks. A shorter one is kept and the rest
/// of its chunk asked again, of a peer that has not answered short if one is free. Whether the replies form the right chain is for the caller
/// to check against a known hash ([`fetch_verified_window`]).
pub(super) async fn download_headers_window<P: SyncPeers>(
    peers: &P,
    low: BlockNumber,
    high: BlockNumber,
    avoided: &mut AvoidedPeers,
    cancel: &CancellationToken,
    config: &HeaderDownloadConfig,
) -> Result<WindowFetch, SyncError> {
    let mut queue: VecDeque<Chunk> = VecDeque::new();
    let mut start = low;
    while start <= high {
        let len = config
            .chunk
            .min(high.saturating_sub(start).saturating_add(1));
        queue.push_back(Chunk {
            start,
            len,
            failed: Vec::new(),
            attempts: 0,
        });
        let Some(next_start) = start.checked_add(len) else {
            break;
        };
        start = next_start;
    }
    let max_in_flight = peers
        .eth_peer_count()
        .await
        .saturating_mul(MAX_HEADER_REQUESTS_PER_PEER)
        .clamp(
            MIN_CONCURRENT_HEADER_REQUESTS,
            MAX_CONCURRENT_HEADER_REQUESTS,
        );
    let mut in_flight: JoinSet<(Chunk, H256, Option<Vec<BlockHeader>>)> = JoinSet::new();
    let mut per_peer: HashMap<H256, usize> = HashMap::new();
    let mut replies: Vec<Reply> = Vec::new();
    let mut waits = 0u32;

    loop {
        // Hand chunks to free peers.
        while in_flight.len() < max_in_flight {
            let Some(mut chunk) = queue.pop_front() else {
                break;
            };
            let skip: Vec<H256> = chunk
                .failed
                .iter()
                .copied()
                .chain(
                    per_peer
                        .iter()
                        .filter(|(_, count)| **count >= MAX_HEADER_REQUESTS_PER_PEER)
                        .map(|(peer, _)| *peer),
                )
                .collect();
            let Some(peer) = avoided.reserve(peers, skip).await? else {
                if in_flight.is_empty() && !chunk.failed.is_empty() {
                    // No peer left that has not failed this chunk: let them try again.
                    chunk.failed.clear();
                    queue.push_front(chunk);
                    continue;
                }
                queue.push_front(chunk);
                break;
            };
            let peer_id = P::peer_id(&peer);
            let peer_count = per_peer.entry(peer_id).or_default();
            *peer_count = peer_count.saturating_add(1);
            let request =
                peers.request_headers(peer, HashOrNumber::Number(chunk.start), chunk.len, false);
            in_flight.spawn(async move {
                let reply = request
                    .await
                    .and_then(|headers| chain_up_from(headers, chunk.start, chunk.len));
                (chunk, peer_id, reply)
            });
        }

        if in_flight.is_empty() {
            if queue.is_empty() {
                break;
            }
            // No peer is free to take any chunk.
            if waits >= config.max_peer_waits || !wait_for_peer(cancel, config).await {
                return Ok(if cancel.is_cancelled() {
                    WindowFetch::Cancelled
                } else {
                    WindowFetch::Failed
                });
            }
            waits = waits.saturating_add(1);
            continue;
        }

        let joined = tokio::select! {
            _ = cancel.cancelled() => {
                in_flight.abort_all();
                return Ok(WindowFetch::Cancelled);
            }
            joined = in_flight.join_next() => joined,
        };
        let Some(joined) = joined else {
            continue;
        };
        let (mut chunk, peer_id, reply) = joined?;
        if let Some(count) = per_peer.get_mut(&peer_id) {
            *count = count.saturating_sub(1);
        }
        match reply {
            Some(headers) => {
                waits = 0;
                avoided.record_reply(peers, peer_id, headers.len(), chunk.len)?;
                let got = u64::try_from(headers.len()).unwrap_or(u64::MAX);
                if got < chunk.len {
                    queue.push_front(Chunk {
                        start: chunk.start.saturating_add(got),
                        len: chunk.len.saturating_sub(got),
                        failed: Vec::new(),
                        attempts: 0,
                    });
                }
                replies.push(Reply {
                    start: chunk.start,
                    headers,
                    peer: peer_id,
                });
            }
            None => {
                peers.record_failure(peer_id)?;
                chunk.failed.push(peer_id);
                chunk.attempts = chunk.attempts.saturating_add(1);
                if chunk.attempts >= config.attempts {
                    in_flight.abort_all();
                    debug!(
                        start = chunk.start,
                        attempts = chunk.attempts,
                        "No peer served a stretch of the header window"
                    );
                    return Ok(WindowFetch::Failed);
                }
                queue.push_front(chunk);
            }
        }
    }
    replies.sort_by_key(|reply| reply.start);
    Ok(WindowFetch::Complete(replies))
}

/// `headers` if they are one chain of consecutive blocks from block `start`, at most `len`
/// of them.
fn chain_up_from(
    headers: Vec<BlockHeader>,
    start: BlockNumber,
    len: u64,
) -> Option<Vec<BlockHeader>> {
    let first = headers.first()?;
    let fits = u64::try_from(headers.len()).ok()? <= len;
    let chained = headers.windows(2).all(|pair| match pair {
        [older, newer] => {
            older.number.checked_add(1) == Some(newer.number) && newer.parent_hash == older.hash()
        }
        _ => false,
    });
    (fits && first.number == start && chained).then_some(headers)
}

/// How fetching and verifying a window ended.
#[derive(Debug)]
pub(super) enum VerifiedWindow {
    /// The whole window, ascending, verified.
    Whole(Vec<BlockHeader>),
    /// Only its top could be verified, ascending (possibly nothing): the rest is to be
    /// fetched by hash.
    Suffix(Vec<BlockHeader>),
    Cancelled,
}

/// One reply's stretch of an assembled window.
#[derive(Clone, Copy)]
struct Stretch {
    /// Index of its first header in the window.
    start: usize,
    peer: H256,
}

/// Fetches the window of blocks `low..=high` ([`download_headers_window`]) and verifies it
/// top-down from `top_hash`, the hash the header at `high` must have: each header must hash
/// to the parent hash of the one above.
///
/// A header that does not came in a reply from a peer on another chain. That peer is
/// charged and avoided from then on, and the rest of its reply, from that header down, is
/// fetched by hash from another peer and checked again. Once more than
/// [`MAX_FORKED_PEERS_PER_WINDOW`] peers turn out to be on another chain, or when no peer
/// serves the refetch, the verified top is returned as [`VerifiedWindow::Suffix`].
pub(super) async fn fetch_verified_window<P: SyncPeers>(
    peers: &P,
    low: BlockNumber,
    high: BlockNumber,
    top_hash: H256,
    avoided: &mut AvoidedPeers,
    cancel: &CancellationToken,
    config: &HeaderDownloadConfig,
) -> Result<VerifiedWindow, SyncError> {
    let replies = match download_headers_window(peers, low, high, avoided, cancel, config).await? {
        WindowFetch::Complete(replies) => replies,
        WindowFetch::Cancelled => return Ok(VerifiedWindow::Cancelled),
        WindowFetch::Failed => return Ok(VerifiedWindow::Suffix(Vec::new())),
    };
    let span = high
        .checked_sub(low)
        .and_then(|d| d.checked_add(1))
        .ok_or(SyncError::InvalidRangeReceived)?;
    let len = usize::try_from(span).map_err(|_| SyncError::InvalidRangeReceived)?;
    let mut headers: Vec<BlockHeader> = Vec::with_capacity(len);
    let mut stretches: Vec<Stretch> = Vec::with_capacity(replies.len());
    for reply in replies {
        let offset = u64::try_from(headers.len()).map_err(|_| SyncError::InvalidRangeReceived)?;
        if low.checked_add(offset) != Some(reply.start) {
            // The replies do not tile the window: never the case for a complete fetch.
            return Ok(VerifiedWindow::Suffix(Vec::new()));
        }
        stretches.push(Stretch {
            start: headers.len(),
            peer: reply.peer,
        });
        headers.extend(reply.headers);
    }
    if headers.len() != len {
        return Ok(VerifiedWindow::Suffix(Vec::new()));
    }

    let mut expected = top_hash;
    // `headers[verified..]` are verified.
    let mut verified = len;
    let mut forked_here: HashSet<H256> = HashSet::new();
    while verified > 0 {
        let index = verified.saturating_sub(1);
        let Some(header) = headers.get(index) else {
            return Ok(VerifiedWindow::Suffix(headers.split_off(verified)));
        };
        if header.hash() == expected {
            expected = header.parent_hash;
            verified = index;
            continue;
        }
        let position = stretches
            .partition_point(|stretch| stretch.start <= index)
            .saturating_sub(1);
        let Some(&stretch) = stretches.get(position) else {
            return Ok(VerifiedWindow::Suffix(headers.split_off(verified)));
        };
        let block_number = u64::try_from(index)
            .ok()
            .and_then(|offset| low.checked_add(offset))
            .ok_or(SyncError::InvalidRangeReceived)?;
        if forked_here.insert(stretch.peer) {
            debug!(
                peer = %stretch.peer,
                block = block_number,
                "Header reply is from another chain; fetching it again by hash"
            );
            peers.record_failure(stretch.peer)?;
            avoided.forked.insert(stretch.peer);
        }
        if forked_here.len() > MAX_FORKED_PEERS_PER_WINDOW {
            return Ok(VerifiedWindow::Suffix(headers.split_off(verified)));
        }
        let want = u64::try_from(index.saturating_sub(stretch.start).saturating_add(1))
            .map_err(|_| SyncError::InvalidRangeReceived)?;
        let Some((repaired, peer)) =
            fetch_by_hash(peers, expected, block_number, want, avoided, cancel, config).await?
        else {
            return Ok(if cancel.is_cancelled() {
                VerifiedWindow::Cancelled
            } else {
                VerifiedWindow::Suffix(headers.split_off(verified))
            });
        };
        let repaired_start = index.saturating_add(1).saturating_sub(repaired.len());
        headers.splice(repaired_start..=index, repaired);
        let repaired_stretch = Stretch {
            start: repaired_start,
            peer,
        };
        if repaired_start == stretch.start {
            if let Some(slot) = stretches.get_mut(position) {
                *slot = repaired_stretch;
            }
        } else {
            stretches.insert(position.saturating_add(1), repaired_stretch);
        }
    }
    Ok(VerifiedWindow::Whole(headers))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ethrex_storage::EngineType;

    use super::*;
    use crate::sync::full::{
        test_chain::{ExecutableChain, new_node},
        test_peers::{TestChain, TestPeerSpec, TestPeers},
    };

    /// Small sizes, so a chain of a few hundred blocks takes several windows.
    const CONFIG: HeaderDownloadConfig = HeaderDownloadConfig {
        window: 64,
        by_hash_gap: 32,
        chunk: 16,
        attempts: 4,
        peer_wait: Duration::from_millis(1),
        max_peer_waits: 3,
    };

    fn store() -> Store {
        Store::new("memory", EngineType::InMemory).expect("in-memory store")
    }

    fn state_head(chain: &TestChain, number: BlockNumber) -> (BlockNumber, H256) {
        (number, chain.hash(number))
    }

    /// Stores `headers` (ascending) with the checkpoint of the chain they form.
    async fn store_verified(store: &Store, headers: Vec<BlockHeader>) -> FullSyncHeadersCheckpoint {
        let checkpoint = FullSyncHeadersCheckpoint {
            low_number: headers[0].number,
            low_hash: headers[0].hash(),
            low_parent_hash: headers[0].parent_hash,
            high_number: headers[headers.len() - 1].number,
            high_hash: headers[headers.len() - 1].hash(),
        };
        store
            .add_fullsync_batch_with_checkpoint(headers, Some(checkpoint))
            .await
            .expect("store headers");
        checkpoint
    }

    async fn download(
        peers: &TestPeers,
        store: &Store,
        chain: &TestChain,
        state_head: (BlockNumber, H256),
        config: &HeaderDownloadConfig,
    ) -> HeaderChain {
        let first_batch = chain.first_batch(config.chunk);
        assert!(applies(&first_batch, state_head.0));
        download_header_chain(
            peers,
            store,
            &CancellationToken::new(),
            first_batch,
            state_head,
            state_head.0,
            H256::zero(),
            config,
        )
        .await
        .expect("download")
    }

    /// Asserts the store holds `chain`'s headers for blocks `range`, and the checkpoint of
    /// that chain from `range.start()` to the sync head.
    async fn assert_holds(
        store: &Store,
        chain: &TestChain,
        range: std::ops::RangeInclusive<BlockNumber>,
    ) {
        let (low, high) = (*range.start(), *range.end());
        let stored = store
            .read_fullsync_batch(low, high - low + 1)
            .await
            .expect("read headers");
        for (number, header) in range.zip(stored) {
            assert_eq!(
                header.map(|header| header.hash()),
                Some(chain.hash(number)),
                "block {number}"
            );
        }
        assert_eq!(
            store.get_fullsync_headers_checkpoint().expect("checkpoint"),
            Some(FullSyncHeadersCheckpoint {
                low_number: low,
                low_hash: chain.hash(low),
                low_parent_hash: chain.header(low).parent_hash,
                high_number: chain.last(),
                high_hash: chain.hash(chain.last()),
            })
        );
    }

    /// The lowest and highest blocks asked for by number.
    fn requested_range(peers: &TestPeers) -> Option<(BlockNumber, BlockNumber)> {
        let blocks = peers.blocks_requested_by_number();
        Some((*blocks.keys().min()?, *blocks.keys().max()?))
    }

    /// With nothing stored, the whole chain SHALL be fetched (in windows, then by hash near
    /// the state head), every block once, at most [`MAX_HEADER_REQUESTS_PER_PEER`] requests
    /// per peer at a time, and checkpointed from the state head up. One peer, so a window's
    /// four requests all go to it and reach that limit.
    #[tokio::test]
    async fn fresh_download_fetches_and_checkpoints_the_whole_chain() {
        let chain = Arc::new(TestChain::new(1_000, 1));
        let peers = TestPeers::honest(1, &chain);
        let store = store();
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
        assert!(
            peers
                .blocks_requested_by_number()
                .values()
                .all(|count| *count == 1),
            "every block asked for once"
        );
        assert!(
            peers
                .peak_in_flight()
                .values()
                .all(|peak| *peak <= MAX_HEADER_REQUESTS_PER_PEER)
        );
        assert!(
            peers
                .peak_in_flight()
                .values()
                .any(|peak| *peak == MAX_HEADER_REQUESTS_PER_PEER)
        );
    }

    /// At production sizes, a window of 131,072 headers SHALL be fetched in 128 requests of
    /// 1,024 and the last 3,440 headers by hash.
    #[tokio::test]
    async fn production_sized_window_is_fetched_in_parallel_and_verified() {
        // The first batch (1,024), one window, and 3,440 more.
        let chain = Arc::new(TestChain::new(1_024 + 131_072 + 3_440, 2));
        let peers = TestPeers::honest(8, &chain);
        let store = store();
        let config = HeaderDownloadConfig {
            peer_wait: Duration::from_millis(1),
            ..HeaderDownloadConfig::PRODUCTION
        };
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &config).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 135_536
            }
        );
        assert_holds(&store, &chain, 1..=135_536).await;
        let requests = peers.header_requests();
        let by_number = requests
            .iter()
            .filter(|request| matches!(request.start, HashOrNumber::Number(_)))
            .count();
        let by_hash = requests.len() - by_number;
        assert_eq!(by_number, 128);
        assert_eq!(by_hash, 4, "3,440 headers in requests of 1,024");
        assert_eq!(requested_range(&peers), Some((3_441, 134_512)));
        assert!(
            peers
                .peak_in_flight()
                .values()
                .all(|peak| *peak <= MAX_HEADER_REQUESTS_PER_PEER)
        );
    }

    /// Case A, exact tip: a stored chain from the state head up to the sync head SHALL
    /// need no download at all, and SHALL not count when it is not grounded on the state
    /// head or ends elsewhere.
    #[tokio::test]
    async fn stored_chain_up_to_the_sync_head_needs_no_download() {
        let chain = TestChain::new(500, 3);
        let store = store();
        store_verified(&store, chain.headers(101..=500)).await;
        let head = chain.hash(500);
        assert_eq!(
            cached_chain_reaches(&store, head, state_head(&chain, 100))
                .await
                .unwrap(),
            Some(500)
        );
        // The state head advanced inside the stored chain: still grounded.
        assert_eq!(
            cached_chain_reaches(&store, head, state_head(&chain, 300))
                .await
                .unwrap(),
            Some(500)
        );
        // Another sync head, a state head the chain does not build on, or one above it.
        assert_eq!(
            cached_chain_reaches(&store, chain.hash(499), state_head(&chain, 100))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            cached_chain_reaches(&store, head, (100, H256::repeat_byte(9)))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            cached_chain_reaches(&store, head, state_head(&chain, 50))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn cached_suffix_survives_missing_executed_prefix_and_rejects_bad_suffix() {
        let chain = TestChain::new(500, 3);
        let store = store();
        let old = store_verified(&store, chain.headers(101..=500)).await;

        // Simulate a retained checkpoint whose already-executed prefix (`101..=300`) is absent.
        store.clear_fullsync_headers().await.unwrap();
        store
            .add_fullsync_batch_with_checkpoint(chain.headers(301..=500), Some(old))
            .await
            .unwrap();
        assert!(store.get_fullsync_header(101).unwrap().is_none());

        // Wrong resume parent hash must be rejected.
        assert_eq!(
            cached_chain_reaches(&store, chain.hash(500), (300, H256::repeat_byte(0xab)))
                .await
                .unwrap(),
            None
        );

        // Matching state head reuses and repairs the checkpoint down to 301.
        assert_eq!(
            cached_chain_reaches(&store, chain.hash(500), state_head(&chain, 300))
                .await
                .unwrap(),
            Some(500)
        );
        let repaired = store.get_fullsync_headers_checkpoint().unwrap().unwrap();
        assert_eq!(repaired.low_number, 301);
        assert_eq!(repaired.low_parent_hash, chain.hash(300));

        // Corrupt an interior header in the suffix: verification must fail closed.
        let mut corrupt = chain.header(400).clone();
        corrupt.extra_data = vec![0xff].into();
        store
            .add_fullsync_batch_with_checkpoint(vec![corrupt], Some(repaired))
            .await
            .unwrap();
        assert_eq!(
            cached_chain_reaches(&store, chain.hash(500), state_head(&chain, 300))
                .await
                .unwrap(),
            None
        );
    }

    /// Case A, delta: with the chain stored from the state head up to an older sync head,
    /// only the blocks above it SHALL be fetched, and the checkpoint SHALL cover both.
    #[tokio::test]
    async fn stored_chain_is_extended_by_the_new_blocks_only() {
        let chain = Arc::new(TestChain::new(1_000, 4));
        let peers = TestPeers::honest(3, &chain);
        let store = store();
        store_verified(&store, chain.headers(1..=600)).await;
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
        let (low, _) = requested_range(&peers).expect("windows fetched");
        assert_eq!(low, 601, "nothing at or below the stored chain is fetched");
    }

    /// Case A, reorg: when the new sync head's chain parts from the stored one at block 550,
    /// only the stored headers above 550 SHALL be replaced, and the fetch SHALL stop at the
    /// window where the two chains meet.
    #[tokio::test]
    async fn reorged_stored_chain_keeps_what_is_below_the_fork() {
        let stored = TestChain::new(600, 5);
        let chain = Arc::new(TestChain::fork_of(&stored, 550, 1_000, 6));
        let peers = TestPeers::honest(3, &chain);
        let store = store();
        store_verified(&store, stored.headers(1..=600)).await;
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
        // Above the stored chain, then one window of 64 down from its top.
        assert_eq!(requested_range(&peers), Some((537, 984)));

        // Parting further down, at block 300: the windows inside the stored chain shrink it
        // until one meets it.
        let stored = TestChain::new(600, 7);
        let chain = Arc::new(TestChain::fork_of(&stored, 300, 1_000, 8));
        let peers = TestPeers::honest(3, &chain);
        let store = super::tests::store();
        store_verified(&store, stored.headers(1..=600)).await;
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
        let (low, _) = requested_range(&peers).expect("windows fetched");
        assert!(
            (300 - 63..=300).contains(&low),
            "stopped at the window holding the fork: {low}"
        );
    }

    /// A stored chain with headers of another chain between its two ends SHALL be reused only
    /// where it is the sync head's: what its checkpoint covers is hashed from the sync head's
    /// hash down before any of it is handed on, whether it ends at the sync head or below it,
    /// and only the headers that do not hold are fetched again.
    #[tokio::test]
    async fn a_stored_chain_broken_between_its_ends_is_not_trusted() {
        // Blocks 101..=400 stored from a fork that shares the chain's low blocks: every one
        // up to 400 builds on the one before.
        for last in [600, 1_000] {
            let chain = Arc::new(TestChain::new(last, 26));
            let fork = TestChain::fork_of(&chain, 100, 400, 27);
            let store = store();
            store_verified(&store, chain.headers(1..=600)).await;
            store
                .add_fullsync_batch(fork.headers(101..=400))
                .await
                .unwrap();
            assert!(read_checkpoint(&store).is_some(), "both ends hold");

            let reached =
                cached_chain_reaches(&store, chain.hash(last), state_head(&chain, 0)).await;
            assert_eq!(reached.unwrap(), None);
            if last == 600 {
                assert_holds(&store, &chain, 401..=600).await;
            }

            let peers = TestPeers::honest(3, &chain);
            let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
            let ready = HeaderChain::Ready {
                start: 1,
                target: last,
            };
            assert_eq!(outcome, ready);
            assert_holds(&store, &chain, 1..=last).await;
            let fetched = blocks_fetched(&peers, &chain);
            assert!((401..=584).all(|number| !fetched.contains(&number)));
            assert!((101..=400).all(|number| fetched.contains(&number)));
            assert!((1..=36).all(|number| !fetched.contains(&number)));
        }
    }

    /// Case B: a stored chain that does not reach down to the state head (a download that
    /// stopped midway) SHALL be joined from above and continued below its low end, fetching
    /// nothing in between.
    #[tokio::test]
    async fn stored_chain_above_the_state_head_is_continued_below() {
        let chain = Arc::new(TestChain::new(1_000, 9));
        let peers = TestPeers::honest(3, &chain);
        let store = store();
        store_verified(&store, chain.headers(400..=700)).await;
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
        let fetched = blocks_fetched(&peers, &chain);
        assert!((400..=700).all(|number| !fetched.contains(&number)));
        assert!(
            (1..=399)
                .chain(701..=1_000)
                .all(|number| fetched.contains(&number) || (985..=1_000).contains(&number))
        );
    }

    /// Every block a request of `peers` covered, by number or by hash on `chain`.
    fn blocks_fetched(peers: &TestPeers, chain: &TestChain) -> HashSet<BlockNumber> {
        peers
            .header_requests()
            .iter()
            .flat_map(|request| match request.start {
                HashOrNumber::Number(start) => (start..start + request.limit).collect::<Vec<_>>(),
                HashOrNumber::Hash(hash) => {
                    let top = (0..=chain.last())
                        .find(|number| chain.hash(*number) == hash)
                        .expect("a hash of the chain");
                    (top + 1 - request.limit.min(top)..=top).collect()
                }
            })
            .collect()
    }

    /// Case C: headers stored without a checkpoint (by a version without them) that build on
    /// the state head SHALL be checked and reused, fetching only above them. A header off
    /// the chain in the middle SHALL be fetched again, with the window around it, and the
    /// stored headers on either side of it reused.
    #[tokio::test]
    async fn headers_stored_without_a_checkpoint_are_verified_and_reused() {
        let chain = Arc::new(TestChain::new(1_000, 10));
        let peers = TestPeers::honest(3, &chain);
        let store = store();
        store
            .add_fullsync_batch(chain.headers(1..=600))
            .await
            .unwrap();
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
        assert_eq!(requested_range(&peers).map(|(low, _)| low), Some(601));

        // Block 300 stored from another chain: the check from 600 down stops above it, the
        // window under it (237..=300) is fetched, and 1..=236 checked and reused.
        let peers = TestPeers::honest(3, &chain);
        let store = super::tests::store();
        store
            .add_fullsync_batch(chain.headers(1..=600))
            .await
            .unwrap();
        let other = TestChain::new(300, 11);
        store
            .add_fullsync_batch(vec![other.header(300).clone()])
            .await
            .unwrap();
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
        let fetched = blocks_fetched(&peers, &chain);
        assert!(fetched.contains(&300));
        assert!((301..=600).all(|number| !fetched.contains(&number)));
        assert!((1..=236).all(|number| !fetched.contains(&number)));
    }

    /// Peers serving `chain` (`honest` of them) and `forked` serving another chain from
    /// block 1, the forked ones first in the order peers are picked.
    fn peers_with_forked(chain: &Arc<TestChain>, forked: u8, honest: u8) -> (TestPeers, Vec<H256>) {
        let other = Arc::new(TestChain::fork_of(chain, 0, chain.last(), 0xEE));
        let mut specs: Vec<TestPeerSpec> = (1..=forked)
            .map(|index| TestPeerSpec::honest(index, other.clone()))
            .collect();
        let forked_ids = specs.iter().map(|spec| spec.id).collect();
        specs.extend(
            (forked + 1..=forked + honest).map(|index| TestPeerSpec::honest(index, chain.clone())),
        );
        (TestPeers::new(specs), forked_ids)
    }

    /// The replies of a peer on another chain SHALL be caught by the top-down check, the
    /// peer charged and left out, and its stretches fetched again by hash from others.
    #[tokio::test]
    async fn replies_from_a_peer_on_another_chain_are_refetched_by_hash() {
        let chain = Arc::new(TestChain::new(200, 12));
        let (peers, forked_ids) = peers_with_forked(&chain, 1, 2);
        let mut avoided = AvoidedPeers::default();
        let window = fetch_verified_window(
            &peers,
            1,
            128,
            chain.hash(128),
            &mut avoided,
            &CancellationToken::new(),
            &CONFIG,
        )
        .await
        .expect("window");
        let VerifiedWindow::Whole(headers) = window else {
            panic!("expected the whole window, got {window:?}");
        };
        let hashes: Vec<H256> = headers.iter().map(BlockHeader::hash).collect();
        assert_eq!(hashes, (1..=128).map(|n| chain.hash(n)).collect::<Vec<_>>());
        let forker = forked_ids[0];
        assert_eq!(avoided.forked, HashSet::from([forker]));
        assert_eq!(peers.failures(forker), 1, "charged once for the window");
        // Its stretches were fetched again by hash from the others.
        let refetches: Vec<_> = peers
            .header_requests()
            .into_iter()
            .filter(|request| matches!(request.start, HashOrNumber::Hash(_)))
            .collect();
        assert!(!refetches.is_empty());
        assert!(
            refetches
                .iter()
                .all(|request| request.reverse && request.peer != forker)
        );
    }

    /// More than two peers on another chain in one window SHALL end the window at the
    /// verified top, and the download SHALL fetch the rest by hash, leave them out, and
    /// still complete.
    #[tokio::test]
    async fn many_peers_on_another_chain_fall_back_to_fetching_by_hash() {
        let chain = Arc::new(TestChain::new(400, 13));
        // Eight chunks, handed out in turn: forked, forked, forked, honest, twice. Checked
        // from the top: the honest 113..=128 holds, 97..=112 and 81..=96 are refetched, and
        // the third forked peer's 65..=80 ends the window.
        let (peers, _) = peers_with_forked(&chain, 3, 1);
        let mut avoided = AvoidedPeers::default();
        let window = fetch_verified_window(
            &peers,
            1,
            128,
            chain.hash(128),
            &mut avoided,
            &CancellationToken::new(),
            &CONFIG,
        )
        .await
        .expect("window");
        let VerifiedWindow::Suffix(headers) = window else {
            panic!("expected the verified top, got {window:?}");
        };
        assert_eq!(headers.first().map(|header| header.number), Some(81));
        assert_eq!(headers.last().map(|header| header.number), Some(128));
        assert_eq!(avoided.forked.len(), 3);

        let (peers, forked_ids) = peers_with_forked(&chain, 3, 1);
        let store = store();
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 400
            }
        );
        assert_holds(&store, &chain, 1..=400).await;
        // Once caught, the forked peers are asked for nothing by number.
        let caught_at = peers
            .header_requests()
            .iter()
            .position(|request| matches!(request.start, HashOrNumber::Hash(_)))
            .expect("a refetch");
        assert!(peers.header_requests()[caught_at..].iter().all(|request| {
            !forked_ids.contains(&request.peer) || matches!(request.start, HashOrNumber::Hash(_))
        }));
    }

    /// Each window's write lands while the next window is fetched. Stopped after any number
    /// of windows, the download SHALL leave exactly the windows it fetched stored and
    /// checkpointed, as writing each before the next fetch did; the next cycle SHALL fetch
    /// nothing they hold and complete the chain below them.
    #[tokio::test]
    async fn writes_behind_the_next_window_land_in_order() {
        let chain = Arc::new(TestChain::new(1_000, 25));
        for windows in 0..=10u64 {
            // The first batch holds 985..=1000; each window of 64 takes four requests.
            let peers = TestPeers::honest(3, &chain);
            peers.go_silent_after(usize::try_from(4 * windows).unwrap());
            let store = store();
            let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
            assert_eq!(outcome, HeaderChain::Paused, "{windows} windows");
            let low = 985 - 64 * windows;
            assert_holds(&store, &chain, low..=1_000).await;
            assert_eq!(
                store.get_fullsync_header(low - 1).unwrap(),
                None,
                "{windows} windows: nothing below the checkpoint"
            );

            let peers = TestPeers::honest(3, &chain);
            let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
            assert_eq!(
                outcome,
                HeaderChain::Ready {
                    start: 1,
                    target: 1_000
                },
                "{windows} windows"
            );
            assert_holds(&store, &chain, 1..=1_000).await;
            assert_eq!(
                requested_range(&peers).map(|(_, high)| high),
                Some(low - 1),
                "{windows} windows: resumed right below what was kept"
            );
        }
    }

    /// Stopped above a stored chain it has not reached yet, the download SHALL leave that
    /// chain's checkpoint as it was.
    #[tokio::test]
    async fn interrupted_above_a_stored_chain_keeps_its_checkpoint() {
        let chain = Arc::new(TestChain::new(1_000, 18));
        let peers = TestPeers::honest(3, &chain);
        peers.go_silent_after(4);
        let store = store();
        let stored = store_verified(&store, chain.headers(1..=600)).await;
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(outcome, HeaderChain::Paused);
        assert_eq!(
            store.get_fullsync_headers_checkpoint().unwrap(),
            Some(stored)
        );
    }

    /// Stopped inside a stored chain of another fork, the download SHALL leave the
    /// checkpoint of the part below what it overwrote, which still holds as a chain.
    #[tokio::test]
    async fn interrupted_inside_a_reorged_stored_chain_keeps_only_what_holds() {
        let stored = TestChain::new(600, 19);
        let chain = Arc::new(TestChain::fork_of(&stored, 300, 1_000, 20));
        let peers = TestPeers::honest(3, &chain);
        // Six windows above the stored chain, then the first inside it, four requests each.
        peers.go_silent_after(28);
        let store = store();
        store_verified(&store, stored.headers(1..=600)).await;
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(outcome, HeaderChain::Paused);
        let checkpoint = store
            .get_fullsync_headers_checkpoint()
            .unwrap()
            .expect("checkpoint");
        assert_eq!(
            checkpoint,
            FullSyncHeadersCheckpoint {
                low_number: 1,
                low_hash: stored.hash(1),
                low_parent_hash: stored.header(1).parent_hash,
                high_number: 536,
                high_hash: stored.hash(536),
            }
        );
        let held = store.read_fullsync_batch(1, 536).await.unwrap();
        for (number, header) in (1..=536).zip(held) {
            assert_eq!(
                header.map(|header| header.hash()),
                Some(stored.hash(number))
            );
        }
    }

    /// A reply by hash that does not start with the header asked for SHALL be refused and
    /// the request asked of another peer.
    #[tokio::test]
    async fn reply_by_hash_not_starting_at_the_hash_is_refused() {
        let chain = Arc::new(TestChain::new(100, 21));
        let other = Arc::new(TestChain::fork_of(&chain, 0, 100, 22));
        let peers = TestPeers::new(vec![
            TestPeerSpec {
                lies_by_hash: Some(other),
                ..TestPeerSpec::honest(1, chain.clone())
            },
            TestPeerSpec::honest(2, chain.clone()),
        ]);
        let (run, peer) = fetch_by_hash(
            &peers,
            chain.hash(80),
            80,
            16,
            &mut AvoidedPeers::default(),
            &CancellationToken::new(),
            &CONFIG,
        )
        .await
        .expect("fetch")
        .expect("served");
        assert_eq!(peer, H256::repeat_byte(2));
        let hashes: Vec<H256> = run.iter().map(BlockHeader::hash).collect();
        assert_eq!(hashes, (65..=80).map(|n| chain.hash(n)).collect::<Vec<_>>());
        assert_eq!(peers.failures(H256::repeat_byte(1)), 1);
    }

    /// A checkpoint the stored headers no longer match at its ends (a build without
    /// checkpoints cleared or rewrote them) SHALL be ignored, not trusted.
    #[tokio::test]
    async fn checkpoint_without_its_headers_is_ignored() {
        let chain = Arc::new(TestChain::new(1_000, 23));
        let store = store();
        let checkpoint = store_verified(&store, chain.headers(1..=600)).await;
        // Cleared the way a build without checkpoints clears them: the headers only.
        store
            .add_fullsync_batch_with_checkpoint(Vec::new(), None)
            .await
            .unwrap();
        store.clear_fullsync_headers().await.unwrap();
        store
            .add_fullsync_batch_with_checkpoint(Vec::new(), Some(checkpoint))
            .await
            .unwrap();
        assert_eq!(
            cached_chain_reaches(&store, chain.hash(600), state_head(&chain, 0))
                .await
                .unwrap(),
            None
        );
        let peers = TestPeers::honest(3, &chain);
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;

        // Its top rewritten with another chain's header: ignored as well.
        let store = super::tests::store();
        let checkpoint = store_verified(&store, chain.headers(1..=600)).await;
        let other = TestChain::new(600, 24);
        store
            .add_fullsync_batch(vec![other.header(600).clone()])
            .await
            .unwrap();
        assert_eq!(
            store.get_fullsync_headers_checkpoint().unwrap(),
            Some(checkpoint)
        );
        assert_eq!(
            cached_chain_reaches(&store, chain.hash(600), state_head(&chain, 0))
                .await
                .unwrap(),
            None
        );
        let peers = TestPeers::honest(3, &chain);
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
    }

    /// Short replies SHALL be kept and only the rest of their stretch asked again.
    #[tokio::test]
    async fn short_replies_are_kept_and_the_rest_asked_again() {
        let chain = Arc::new(TestChain::new(200, 14));
        let peers = TestPeers::new(
            (1..=3)
                .map(|index| TestPeerSpec {
                    max_headers: 5,
                    ..TestPeerSpec::honest(index, chain.clone())
                })
                .collect(),
        );
        let window = fetch_verified_window(
            &peers,
            1,
            64,
            chain.hash(64),
            &mut AvoidedPeers::default(),
            &CancellationToken::new(),
            &CONFIG,
        )
        .await
        .expect("window");
        assert!(matches!(window, VerifiedWindow::Whole(ref headers) if headers.len() == 64));
        assert!(
            peers
                .header_requests()
                .iter()
                .any(|request| request.start == HashOrNumber::Number(6))
        );
    }

    /// A peer that ranks best and sends one header at a time, and three that send all.
    fn slow_peer_first(chain: &Arc<TestChain>) -> (TestPeers, H256) {
        let mut specs: Vec<TestPeerSpec> = (1..=4)
            .map(|index| TestPeerSpec::honest(index, chain.clone()))
            .collect();
        specs[0].max_headers = 1;
        let slow = specs[0].id;
        (TestPeers::new(specs).ranked(), slow)
    }

    /// A peer that answers short SHALL not be the one asked for the rest while another is free,
    /// however well it ranks: one header at a time would set the pace of the whole download.
    #[tokio::test]
    async fn a_peer_that_answers_short_does_not_set_the_pace() {
        let chain = Arc::new(TestChain::new(200, 14));
        let asked = |peers: &TestPeers, slow: H256| {
            let requests = peers.header_requests();
            let to_slow = requests.iter().filter(|request| request.peer == slow);
            (to_slow.count(), requests.len())
        };

        // By number: the four chunks of the window go to it at once, then their rests to others.
        let (peers, slow) = slow_peer_first(&chain);
        let window = fetch_verified_window(
            &peers,
            1,
            64,
            chain.hash(64),
            &mut AvoidedPeers::default(),
            &CancellationToken::new(),
            &CONFIG,
        )
        .await
        .expect("window");
        assert!(matches!(window, VerifiedWindow::Whole(ref headers) if headers.len() == 64));
        assert_eq!(asked(&peers, slow), (4, 8));
        assert_eq!(peers.failures(slow), 0, "answering short is allowed");

        // By hash, a request after the other: the first goes to it, the rest to others.
        let (peers, slow) = slow_peer_first(&chain);
        let store = store();
        let outcome = download(&peers, &store, &chain, state_head(&chain, 160), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 161,
                target: 200
            }
        );
        assert_holds(&store, &chain, 161..=200).await;
        let (to_slow, requests) = asked(&peers, slow);
        assert!(to_slow <= 1, "{to_slow} of {requests} requests");
    }

    /// Peers that all answer short SHALL still serve the whole chain.
    #[tokio::test]
    async fn peers_that_answer_short_are_enough_on_their_own() {
        let chain = Arc::new(TestChain::new(100, 14));
        let peers = TestPeers::new(vec![TestPeerSpec {
            max_headers: 1,
            ..TestPeerSpec::honest(1, chain.clone())
        }]);
        let store = store();
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 100
            }
        );
        assert_holds(&store, &chain, 1..=100).await;
    }

    /// A sync head whose chain does not run through the state head SHALL hand over to the
    /// walk by hash from the header at the state head's height.
    #[tokio::test]
    async fn chain_parting_below_the_state_head_continues_by_hash() {
        let local = TestChain::new(300, 15);
        let chain = Arc::new(TestChain::fork_of(&local, 250, 1_000, 16));
        let peers = TestPeers::honest(3, &chain);
        let store = store();
        let outcome = download(&peers, &store, &chain, state_head(&local, 300), &CONFIG).await;
        assert_eq!(outcome, HeaderChain::ContinueFrom(chain.hash(300)));
        assert!(store.get_fullsync_header(301).unwrap().is_some());
    }

    /// A cancelled download SHALL stop with what it verified checkpointed, and no peer
    /// answering SHALL pause it the same way.
    #[tokio::test]
    async fn interrupted_download_keeps_what_it_verified() {
        let chain = Arc::new(TestChain::new(1_000, 17));
        let peers = TestPeers::honest(3, &chain);
        let store = store();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = download_header_chain(
            &peers,
            &store,
            &cancel,
            chain.first_batch(CONFIG.chunk),
            state_head(&chain, 0),
            0,
            H256::zero(),
            &CONFIG,
        )
        .await
        .expect("download");
        assert_eq!(outcome, HeaderChain::Paused);
        assert_holds(&store, &chain, 985..=1_000).await;

        let silent = TestPeers::new(
            (1..=2)
                .map(|index| TestPeerSpec {
                    silent: true,
                    ..TestPeerSpec::honest(index, chain.clone())
                })
                .collect(),
        );
        let store = super::tests::store();
        let outcome = download(&silent, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(outcome, HeaderChain::Paused);
        assert_holds(&store, &chain, 985..=1_000).await;
        // The next cycle, with peers back, resumes below what was kept.
        let outcome = download(&peers, &store, &chain, state_head(&chain, 0), &CONFIG).await;
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 1,
                target: 1_000
            }
        );
        assert_holds(&store, &chain, 1..=1_000).await;
    }

    /// A range SHALL only be made of headers that are one chain resting on the block given:
    /// headers nothing ties to it, with a hole, or out of order are no range.
    #[test]
    fn a_range_rests_on_a_block_already_held() {
        let chain = TestChain::new(20, 1);
        let other = TestChain::new(20, 2);
        let anchor = (4, chain.hash(4));
        let range = VerifiedHeaderRange::new(chain.headers(5..=9), anchor).unwrap();
        assert_eq!((range.first, range.last), (5, 9));
        assert_eq!(range.parent_hash, chain.hash(4));
        assert_eq!(range.last_hash, chain.hash(9));
        assert!(range.builds_on(anchor));
        assert!(!range.builds_on((4, other.hash(4))));
        assert!(!range.builds_on((5, chain.hash(5))));

        assert!(VerifiedHeaderRange::new(Vec::new(), anchor).is_none());
        assert!(VerifiedHeaderRange::new(chain.headers(6..=9), anchor).is_none());
        assert!(VerifiedHeaderRange::new(other.headers(5..=9), anchor).is_none());
        let mut holed = chain.headers(5..=9);
        holed.remove(2);
        assert!(VerifiedHeaderRange::new(holed, anchor).is_none());
        let mut spliced = chain.headers(5..=7);
        spliced.extend(other.headers(8..=9));
        assert!(VerifiedHeaderRange::new(spliced.clone(), anchor).is_none());

        // A range whose headers are not what its ends say does not continue anything.
        let forged = VerifiedHeaderRange {
            last_hash: other.hash(9),
            headers: spliced,
            ..range
        };
        assert!(!forged.builds_on(anchor));
    }

    /// The first range SHALL rest on the block its headers name as their parent, executed but
    /// not canonical included (a forkchoice update moved the canonical chain while they were
    /// downloaded), and headers that lead down to no executed block SHALL be refused. Blocks
    /// executed on one that is not canonical SHALL not become canonical above it.
    #[tokio::test(flavor = "multi_thread")]
    async fn ranges_are_anchored_on_the_executed_parent_of_their_headers() {
        let chain = ExecutableChain::new(12).await;
        let moved = chain.fork_at(4, 8).await;
        let (store, blockchain) = new_node().await;
        for block in chain.blocks[1..=8].iter().chain(&moved.blocks[5..]) {
            blockchain.add_block(block.clone()).unwrap();
        }
        let canonical = (1..=8).map(|number| (number, moved.hash(number))).collect();
        store
            .forkchoice_update(canonical, 8, moved.hash(8), None, None)
            .await
            .unwrap();
        let headers = |chain: &ExecutableChain, range: std::ops::RangeInclusive<usize>| {
            chain.blocks[range]
                .iter()
                .map(|block| block.header.clone())
                .collect::<Vec<_>>()
        };

        let anchored = (8, chain.hash(8));
        let in_memory = HeaderRangeSource::Single(headers(&chain, 9..=12));
        assert_eq!(in_memory.executed_anchor(&store).unwrap(), anchored);
        store
            .add_fullsync_batch(headers(&chain, 9..=12))
            .await
            .unwrap();
        let stored = HeaderRangeSource::Stored { start: 9, end: 12 };
        assert_eq!(stored.executed_anchor(&store).unwrap(), anchored);

        let unanchored = HeaderRangeSource::Single(headers(&chain, 10..=12));
        assert!(unanchored.executed_anchor(&store).is_err());
        let none = HeaderRangeSource::Stored { start: 13, end: 12 };
        assert!(none.executed_anchor(&store).is_ok());

        // Published ranges still chain onto `anchored`, while the canonical chain stays on `moved`
        // (checked via `check_batch_publish_eligibility` in `full_soundness_tests`).
        for batch_size in [64, 2] {
            let cancel = CancellationToken::new();
            let mut ranges = publish_header_ranges(
                store.clone(),
                HeaderRangeSource::Stored { start: 9, end: 12 },
                anchored,
                batch_size,
                cancel.clone(),
            );
            let mut expected = anchored;
            let mut count = 0usize;
            while let Some(item) = ranges.recv().await {
                let (range, _) = item.expect("valid stored range");
                assert!(range.builds_on(expected));
                expected = (range.last, range.last_hash);
                count += range.headers.len();
            }
            assert_eq!(count, 4);
            assert_eq!(expected, (12, chain.hash(12)));
            assert!(!store.is_canonical_sync(anchored.1).unwrap());
            moved.assert_canonical_through(&store, 8);
            for number in 9..=12 {
                let canonical = store.get_canonical_block_hash_sync(number).unwrap();
                assert_eq!(canonical, None, "block {number}");
            }
        }
    }

    /// A block executed meanwhile SHALL be resumed from only once the stored headers lead down
    /// to it. When the run that finds it meets a chain an earlier cycle stored, the stored
    /// headers between where the two agree and that block are checked, and a stretch of
    /// another chain among them is fetched again, never handed to execution.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_block_executed_meanwhile_is_resumed_from_through_checked_headers() {
        let chain = ExecutableChain::new(40).await;
        let stale = chain.fork_at(11, 14).await;
        let reorged = chain.fork_at(19, 24).await;
        let (store, blockchain) = new_node().await;
        for block in &chain.blocks[1..=11] {
            blockchain.add_block(block.clone()).unwrap();
        }
        let canonical = (1..=11)
            .map(|number| (number, chain.hash(number)))
            .collect();
        store
            .forkchoice_update(canonical, 11, chain.hash(11), None, None)
            .await
            .unwrap();

        // Stored by an earlier cycle, both ends holding: blocks 5..=24, the top off the sync
        // head's chain, so the run down from it meets them, and blocks 12..=14 of another
        // chain on block 11, which the search for where the two agree steps over.
        let header = |chain: &ExecutableChain, number| chain.block(number).header.clone();
        let stored = (5..=24)
            .map(|number| match number {
                12..=14 => header(&stale, number),
                20..=24 => header(&reorged, number),
                _ => header(&chain, number),
            })
            .collect();
        store_verified(&store, stored).await;

        let served = chain.served();
        let outcome = download_header_chain(
            &TestPeers::honest(3, &served),
            &store,
            &CancellationToken::new(),
            served.first_batch(CONFIG.chunk),
            (0, chain.hash(0)),
            11,
            H256::zero(),
            &CONFIG,
        )
        .await
        .expect("download");
        assert_eq!(
            outcome,
            HeaderChain::Ready {
                start: 12,
                target: 40
            }
        );
        for number in 12..=40 {
            let stored = store.get_fullsync_header(number).unwrap();
            let hash = stored.map(|header| header.hash());
            assert_eq!(hash, Some(chain.hash(number)), "block {number}");
        }
        let range = read_stored_range(&store, 12, 40, (11, chain.hash(11))).await;
        assert!(range.is_ok(), "{range:?}");
    }

    async fn published(
        store: &Store,
        source: HeaderRangeSource,
        anchor: (BlockNumber, H256),
    ) -> Vec<PublishedRange> {
        let mut ranges =
            publish_header_ranges(store.clone(), source, anchor, 4, CancellationToken::new());
        let mut all = Vec::new();
        while let Some(range) = ranges.recv().await {
            all.push(range);
        }
        all
    }

    /// Stored headers SHALL be published in order as ranges that each rest on the one before,
    /// the last one marked; headers that do not rest on the anchor SHALL be published as an
    /// error, whether held in memory or stored.
    #[tokio::test]
    async fn ranges_are_published_in_order_from_the_anchor() {
        let chain = TestChain::new(14, 1);
        let stored = || HeaderRangeSource::Stored { start: 5, end: 14 };
        let fresh = || async {
            let store = Store::new("memory", EngineType::InMemory).unwrap();
            store
                .add_fullsync_batch(chain.headers(1..=14))
                .await
                .unwrap();
            store
        };
        let mut previous = (4, chain.hash(4));
        let ranges = published(&fresh().await, stored(), previous).await;
        let mut ends = Vec::new();
        for range in ranges {
            let (range, last) = range.unwrap();
            assert!(range.builds_on(previous));
            previous = (range.last, range.last_hash);
            ends.push((range.first, range.last, last));
        }
        assert_eq!(ends, [(5, 8, false), (9, 12, false), (13, 14, true)]);

        let elsewhere = (4, H256::repeat_byte(9));
        let ranges = published(&fresh().await, stored(), elsewhere).await;
        assert!(matches!(ranges[..], [Err(SyncError::MissingFullsyncBatch)]));
        let in_memory = HeaderRangeSource::Single(chain.headers(5..=14));
        let ranges = published(&fresh().await, in_memory, elsewhere).await;
        assert!(matches!(ranges[..], [Err(SyncError::InvalidRangeReceived)]));
    }

    /// A stored range SHALL only be read whole and resting on the block before it, and the
    /// stored headers SHALL be cleared when it does not.
    #[tokio::test]
    async fn a_broken_stored_range_is_cleared_not_used() {
        let chain = TestChain::new(10, 1);
        let store_of = |headers: Vec<BlockHeader>| async {
            let store = Store::new("memory", EngineType::InMemory).unwrap();
            store.add_fullsync_batch(headers).await.unwrap();
            store
        };
        let genesis = (0, chain.hash(0));
        let store = store_of(chain.headers(1..=10)).await;
        let read = read_stored_range(&store, 1, 10, genesis).await.unwrap();
        assert_eq!(read.headers.len(), 10);

        // Not building on the range before it.
        let elsewhere = (5, H256::repeat_byte(9));
        assert!(read_stored_range(&store, 6, 10, elsewhere).await.is_err());
        assert!(store.get_fullsync_header(6).unwrap().is_none());

        // A hole at block 5.
        let mut holed = chain.headers(1..=10);
        holed.remove(4);
        let store = store_of(holed).await;
        assert!(read_stored_range(&store, 1, 10, genesis).await.is_err());
        assert!(store.get_fullsync_header(1).unwrap().is_none());
    }
}
