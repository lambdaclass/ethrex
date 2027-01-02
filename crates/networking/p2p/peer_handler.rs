use crate::rlpx::initiator::RLPxInitiator;
use crate::snap::client::next_response;
use crate::{
    metrics::METRICS,
    peer_table::{
        PeerData, PeerDiagnostics, PeerTable, PeerTableServerProtocol as _, RequestPermit,
        SelectedPeer, SnapHedgeSelection, SnapPeerSelection,
    },
    rlpx::{
        connection::server::PeerConnection,
        error::PeerConnectionError,
        eth::{
            block_access_lists::{BLOCK_ACCESS_LIST_LIMIT, BlockAccessLists, GetBlockAccessLists},
            blocks::{
                BLOCK_HEADER_LIMIT, BlockBodies, BlockHeaders, GetBlockBodies, GetBlockHeaders,
                HashOrNumber,
            },
            receipts::{GetReceipts, GetReceipts70, Receipts70},
        },
        message::Message as RLPxMessage,
        p2p::{Capability, SUPPORTED_ETH_CAPABILITIES},
        snap::{Snap2BlockAccessLists, Snap2GetBlockAccessLists},
    },
};
use ethrex_common::validate_supplied_block_access_list;
use ethrex_common::{
    H256,
    types::{
        BlockBody, BlockHeader, Receipt, Transaction, block_access_list::BlockAccessList,
        compute_receipts_root, validate_historical_block_body,
    },
};
use ethrex_crypto::NativeCrypto;
use spawned_concurrency::{error::ActorError, tasks::ActorRef};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant, SystemTime},
};
use tracing::{debug, trace, warn};

// Re-export constants from snap::constants for backward compatibility
pub use crate::snap::constants::{
    BAL_RESPONSE_SOFT_CAP_BYTES, HASH_MAX, MAX_BLOCK_BODIES_TO_REQUEST, MAX_HEADER_CHUNK,
    MAX_RESPONSE_BYTES, PEER_REPLY_TIMEOUT, PEER_SELECT_RETRY_ATTEMPTS, RANGE_FILE_CHUNK_SIZE,
    REQUEST_RETRY_ATTEMPTS, SNAP_LIMIT,
};

// Re-export snap client types for backward compatibility
use crate::snap::peer_scheduler::{SnapPeerScheduler, SnapSlotReservation};
use crate::snap::telemetry::SNAP_TELEMETRY;
pub use crate::snap::{DumpError, RequestMetadata, RequestStorageTrieNodesError, SnapError};
use ethrex_rlp::encode::RLPEncode as _;

/// An abstraction over the [Kademlia] containing logic to make requests to peers
#[derive(Debug, Clone)]
pub struct PeerHandler {
    pub peer_table: PeerTable,
    pub initiator: ActorRef<RLPxInitiator>,
    /// Latest forkchoice head received from the consensus client, shared with the
    /// `SyncManager` (which owns the writes) and every clone of this handler.
    /// Snap sync uses it to pick pivots on the chain the CL actually follows, instead of
    /// guessing a block number that any peer — including one on a different chain with
    /// the same history (e.g. a shadowfork's parent network) — may answer.
    pub latest_fcu_head: Arc<tokio::sync::Mutex<H256>>,
    /// Lock-free view of `SyncManager`'s authoritative `SyncTargetState` once initialized,
    /// read directly by snap pivot selection so it never diverges from the manager's target.
    pub(crate) shared_sync_target: Arc<std::sync::OnceLock<crate::sync_manager::SharedSyncTarget>>,
    /// Adaptive throughput- and latency-ranked peer scheduler shared across all snap sync
    /// phases and handler clones.
    pub snap_scheduler: Arc<SnapPeerScheduler>,
}

pub enum BlockRequestOrder {
    OldToNew,
    NewToOld,
}

/// Result of a block-header request, distinguishing why no headers came back so sync
/// diagnostics can tell a connectivity problem from peers withholding data.
#[derive(Debug)]
pub enum HeaderFetchOutcome {
    /// Headers were obtained from a peer.
    Headers(Vec<BlockHeader>),
    /// No suitable peer was available to send the request to (e.g. no eth-capable peer
    /// connected, or all are busy / penalized).
    NoPeerAvailable,
    /// A peer was queried but returned no usable response (timeout, empty, or unchained).
    PeerFailed,
}

impl HeaderFetchOutcome {
    /// A short, log-friendly reason for a non-`Headers` outcome.
    pub fn failure_reason(&self) -> &'static str {
        match self {
            HeaderFetchOutcome::Headers(_) => "headers received",
            HeaderFetchOutcome::NoPeerAvailable => {
                "no eth-capable peer with a live connection to query (peers may be connecting or recently dropped)"
            }
            HeaderFetchOutcome::PeerFailed => "peer(s) queried but did not serve headers",
        }
    }
}

/// Per-peer monotonic-generation exponential cooldown for empty historical header chunks (P1-3).
#[derive(Debug, Clone, Copy)]
struct HeaderPeerBackoff {
    generation: u64,
    failures: u32,
    cooldown_until: Instant,
    /// Whether it is only for headers that others do not agree with.
    disputed: bool,
    /// The end of the cooldown for headers that were proven to be wrong. Nothing ends it early.
    proven_until: Instant,
}

impl HeaderPeerBackoff {
    fn new(now: Instant) -> Self {
        Self {
            generation: 0,
            failures: 0,
            cooldown_until: now,
            disputed: false,
            proven_until: now,
        }
    }

    fn is_cooling_down(&self, now: Instant) -> bool {
        self.cooldown_until > now
    }

    /// Record an empty-chunk failure for `dispatch_gen`. Returns `true` ONLY when `dispatch_gen`
    /// matches the current generation (deduplicating concurrent sibling failures and delayed
    /// stale replies from already-penalized generations).
    fn record_empty_chunk(&mut self, dispatch_gen: u64, now: Instant) -> bool {
        if dispatch_gen != self.generation {
            return false;
        }
        self.generation = self.generation.saturating_add(1);
        self.failures = self.failures.saturating_add(1);
        let backoff_secs = match self.failures {
            1 => 5,
            2 => 15,
            3 => 45,
            // Less than a batch waits for progress, so that it can still use the peer.
            _ => 60,
        };
        self.disputed = false;
        if let Some(until) = now.checked_add(Duration::from_secs(backoff_secs)) {
            self.cooldown_until = until.max(self.proven_until);
        }
        true
    }

    /// Keeps requests from a peer whose headers were wrong.
    fn record_wrong_headers(&mut self, now: Instant, cooldown: Duration) {
        self.generation = self.generation.saturating_add(1);
        self.failures = self.failures.saturating_add(1);
        self.disputed = cooldown == DISPUTED_HEADERS_COOLDOWN;
        if let Some(until) = now.checked_add(cooldown) {
            if !self.disputed {
                self.proven_until = until;
            }
            self.cooldown_until = until.max(self.proven_until);
        }
    }

    /// See [`HeaderLoads::forgive`].
    fn forgive(&mut self, now: Instant) {
        if self.disputed {
            self.failures = 0;
            self.cooldown_until = now.max(self.proven_until);
        }
    }

    /// Record a non-empty response for `dispatch_gen`. Resets failure count and cooldown ONLY for
    /// a current-generation response without ever resetting `generation`, so mixed-order sibling
    /// completions can neither erase a newer cooldown nor re-arm stale generation-0 failures.
    fn record_success_chunk(&mut self, dispatch_gen: u64, now: Instant) {
        if dispatch_gen >= self.generation {
            self.failures = 0;
            self.cooldown_until = now.max(self.proven_until);
        }
    }
}

/// Highest eth version we would negotiate with a peer advertising `capabilities`.
///
/// Mirrors the handshake rule in `rlpx::connection::server` (the highest version
/// supported by both sides wins), so callers can pick the wire format the
/// connection actually uses. Returns `None` if we share no eth version with the
/// peer.
fn negotiated_eth_version(capabilities: &[Capability]) -> Option<u8> {
    capabilities
        .iter()
        .filter(|cap| SUPPORTED_ETH_CAPABILITIES.contains(cap))
        .map(|cap| cap.version)
        .max()
}

/// Asks a single already-selected peer for the block number at `sync_head`.
/// Consumes a `RequestPermit`; the permit drops on return, releasing the slot.
async fn ask_peer_head_number(
    peer_id: H256,
    connection: &mut PeerConnection,
    _permit: RequestPermit,
    sync_head: H256,
    retries: i32,
) -> Result<u64, PeerHandlerError> {
    // TODO: Better error handling
    trace!("Sync Log 11: Requesting sync head block number from peer {peer_id}");
    let request_id = rand::random();
    let request = RLPxMessage::GetBlockHeaders(GetBlockHeaders {
        id: request_id,
        startblock: HashOrNumber::Hash(sync_head),
        limit: 1,
        skip: 0,
        reverse: false,
    });

    debug!("(Retry {retries}) Requesting sync head {sync_head:?} to peer {peer_id}");

    match connection
        .outgoing_request(request, PEER_REPLY_TIMEOUT)
        .await
    {
        Ok(RLPxMessage::BlockHeaders(BlockHeaders {
            id: _,
            block_headers,
        })) => {
            if let Some(header) = block_headers.last() {
                if header.hash() != sync_head {
                    return Err(PeerHandlerError::InvalidHeaders);
                }
                let sync_head_number = header.number;
                trace!(
                    "Sync Log 12: Received sync head block headers from peer {peer_id}, sync head number {sync_head_number}"
                );
                Ok(sync_head_number)
            } else {
                Err(PeerHandlerError::EmptyResponseFromPeer(peer_id))
            }
        }
        Ok(_other_msgs) => Err(PeerHandlerError::UnexpectedResponseFromPeer(peer_id)),
        Err(PeerConnectionError::Timeout) => {
            Err(PeerHandlerError::ReceiveMessageFromPeerTimeout(peer_id))
        }
        Err(_other_err) => Err(PeerHandlerError::ReceiveMessageFromPeer(peer_id)),
    }
}

/// Chunks of headers requested from a peer. A peer that takes long already has more to do than it can,
/// and further requests there would only hold up the state requests, while a close and fast one can
/// take many.
#[derive(Default)]
struct HeaderPeerLoad {
    inflight: usize,
    /// Moving average, once it has answered.
    answer_time: Option<Duration>,
}

impl HeaderPeerLoad {
    fn started(&mut self) {
        self.inflight = self.inflight.saturating_add(1);
    }

    fn finished(&mut self) {
        self.inflight = self.inflight.saturating_sub(1);
    }

    /// Not for a request without headers in the answer, which says nothing about the speed.
    fn answered(&mut self, took: Duration) {
        self.answer_time = Some(self.answer_time.map_or(took, |average| {
            average.mul_f64(0.75).saturating_add(took.mul_f64(0.25))
        }));
    }

    fn is_full(&self) -> bool {
        let limit = match self.answer_time.map(|time| time.as_millis()) {
            None => 4,
            Some(0..=300) => 64,
            Some(301..=1_000) => 16,
            Some(1_001..=3_000) => 8,
            Some(_) => 4,
        };
        self.inflight >= limit
    }
}

/// The load and the failures of all peers, shared by downloads of headers that run at the same time or one
/// after another.
#[derive(Clone, Default)]
pub(crate) struct HeaderLoads(Arc<std::sync::Mutex<SharedHeaderLoads>>);

#[derive(Default)]
struct SharedHeaderLoads {
    peers: HashMap<H256, HeaderPeerLoad>,
    /// Exponential cooldown of peers that answer without headers, like those without old history.
    /// The generations only go up, so answers that arrive in any order count as one failure.
    backoffs: HashMap<H256, HeaderPeerBackoff>,
    /// Requests to all peers.
    inflight: usize,
}

/// Which peers can not get a request now.
struct UnavailableHeaderPeers {
    peers: Vec<H256>,
    /// Some peer, or all together, have as many requests as they may.
    at_limit: bool,
    next_cooldown_ready: Option<Instant>,
}

impl HeaderLoads {
    /// Chunks requested at once from all peers. See also [`HeaderPeerLoad`].
    const MAX_INFLIGHT_CHUNKS: usize = 1_024;

    fn with<T>(&self, f: impl FnOnce(&mut SharedHeaderLoads) -> T) -> T {
        f(&mut self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Counts a request to `peer_id` until the result is dropped, also if nobody waits for the answer
    /// any more. `None` if the peer, or all together, have no room for it, or the
    /// peer has failed since it was selected. Also returns the generation
    /// for [`Self::answered`] and [`Self::failed`].
    fn try_start(&self, peer_id: H256) -> Option<(HeaderRequestGuard, u64)> {
        let generation = self.with(|loads| {
            let backoff = loads.backoffs.get(&peer_id);
            if loads.inflight >= Self::MAX_INFLIGHT_CHUNKS
                || backoff.is_some_and(|b| b.is_cooling_down(Instant::now()))
            {
                return None;
            }
            let generation = backoff.map_or(0, |b| b.generation);
            let load = loads.peers.entry(peer_id).or_default();
            if load.is_full() {
                return None;
            }
            load.started();
            loads.inflight = loads.inflight.saturating_add(1);
            Some(generation)
        })?;
        let guard = HeaderRequestGuard {
            loads: self.clone(),
            peer_id,
        };
        Some((guard, generation))
    }

    fn answered(&self, peer_id: H256, took: Duration, generation: u64) {
        self.with(|loads| {
            loads.peers.entry(peer_id).or_default().answered(took);
            if let Some(backoff) = loads.backoffs.get_mut(&peer_id) {
                backoff.record_success_chunk(generation, Instant::now());
            }
        });
    }

    /// Whether this is a new failure, see [`HeaderPeerBackoff::record_empty_chunk`].
    fn failed(&self, peer_id: H256, generation: u64) -> bool {
        let now = Instant::now();
        self.with(|loads| {
            loads
                .backoffs
                .entry(peer_id)
                .or_insert_with(|| HeaderPeerBackoff::new(now))
                .record_empty_chunk(generation, now)
        })
    }

    fn sent_wrong_headers(&self, peer_id: H256, cooldown: Duration) {
        let now = Instant::now();
        self.with(|loads| {
            loads
                .backoffs
                .entry(peer_id)
                .or_insert_with(|| HeaderPeerBackoff::new(now))
                .record_wrong_headers(now, cooldown);
        });
    }

    /// Lets peers be asked again whose headers were only disputed, as the others may have been wrong.
    pub(crate) fn forgive(&self) {
        self.with(|loads| {
            let now = Instant::now();
            for backoff in loads.backoffs.values_mut() {
                backoff.forgive(now);
            }
        });
    }

    fn unavailable(&self, now: Instant) -> UnavailableHeaderPeers {
        self.with(|loads| {
            let mut peers: Vec<H256> = loads
                .peers
                .iter()
                .filter_map(|(&id, load)| load.is_full().then_some(id))
                .collect();
            let at_limit = !peers.is_empty() || loads.inflight >= Self::MAX_INFLIGHT_CHUNKS;
            let cooling = || {
                loads
                    .backoffs
                    .iter()
                    .filter(|(_, b)| b.is_cooling_down(now))
            };
            peers.extend(cooling().map(|(&id, _)| id));
            UnavailableHeaderPeers {
                peers,
                at_limit,
                next_cooldown_ready: cooling().map(|(_, b)| b.cooldown_until).min(),
            }
        })
    }
}

struct HeaderRequestGuard {
    loads: HeaderLoads,
    peer_id: H256,
}

impl Drop for HeaderRequestGuard {
    fn drop(&mut self) {
        self.loads.with(|loads| {
            loads.inflight = loads.inflight.saturating_sub(1);
            if let Some(load) = loads.peers.get_mut(&self.peer_id) {
                load.finished();
            }
        });
    }
}

/// Timeouts of a chunk of headers in the download of the whole chain. An answer that comes later is
/// thrown away and downloaded again, and on a full link many take more than [`PEER_REPLY_TIMEOUT`]. The
/// last chunks of a batch get less time, because the whole batch waits for them.
const HEADER_CHUNK_TIMEOUT: Duration = Duration::from_secs(20);
const LAST_HEADER_CHUNKS_TIMEOUT: Duration = Duration::from_secs(8);

/// How long a peer gets no requests for headers after it sent wrong ones, like those of another chain.
const WRONG_HEADERS_COOLDOWN: Duration = Duration::from_secs(600);
/// The same if they only are not those that other peers agree on.
const DISPUTED_HEADERS_COOLDOWN: Duration = Duration::from_secs(60);

/// How long headers that are not linked are requested from other peers without any change.
pub(crate) const HEADER_LINK_PATIENCE: Duration =
    Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// What came of a request for a chunk of headers.
enum HeaderAnswer {
    /// At least one, with the numbers requested, and linked to each other.
    Headers(Vec<BlockHeader>),
    /// The peer did not answer, or does not have them.
    Nothing,
    /// Others than those requested, or not linked.
    Invalid,
}

impl From<Result<Vec<BlockHeader>, PeerHandlerError>> for HeaderAnswer {
    fn from(answer: Result<Vec<BlockHeader>, PeerHandlerError>) -> Self {
        match answer {
            Ok(headers) if !headers.is_empty() => Self::Headers(headers),
            Err(PeerHandlerError::InvalidHeaders) => Self::Invalid,
            Ok(_) | Err(_) => Self::Nothing,
        }
    }
}

/// Headers of a [`HeaderSlot`] as sent by at least one peer, linked to each other.
#[derive(Debug)]
struct HeaderVersion {
    headers: Vec<BlockHeader>,
    senders: Vec<H256>,
}

impl HeaderVersion {
    fn parent(&self) -> H256 {
        self.headers
            .first()
            .map(|header| header.parent_hash)
            .unwrap_or_default()
    }

    fn tip(&self) -> H256 {
        self.headers
            .last()
            .map(|header| header.hash())
            .unwrap_or_default()
    }
}

/// Consecutive headers of a chain, requested together, in every version that peers have sent. All of
/// these have the same numbers.
#[derive(Debug)]
pub(crate) struct HeaderSlot {
    versions: Vec<HeaderVersion>,
    /// Peers that need not be asked again for now.
    asked: Vec<H256>,
}

impl HeaderSlot {
    /// Peers that send ever new versions must not fill the memory.
    const MAX_VERSIONS: usize = 8;

    pub(crate) fn new(peer_id: H256, headers: Vec<BlockHeader>) -> Self {
        Self {
            versions: vec![HeaderVersion {
                headers,
                senders: vec![peer_id],
            }],
            asked: vec![peer_id],
        }
    }

    fn len(&self) -> usize {
        self.versions
            .first()
            .map_or(0, |version| version.headers.len())
    }

    /// The number of the first header.
    pub(crate) fn first(&self) -> u64 {
        self.versions
            .first()
            .and_then(|version| version.headers.first())
            .map_or(0, |header| header.number)
    }

    /// The number after the last header.
    pub(crate) fn end(&self) -> u64 {
        self.first()
            .saturating_add(u64::try_from(self.len()).unwrap_or(u64::MAX))
    }

    fn senders(&self) -> Vec<H256> {
        let senders = self.versions.iter().flat_map(|version| &version.senders);
        senders.copied().collect()
    }

    /// Adds what a peer has sent. A peer has one vote, whatever it sends later.
    fn add(&mut self, peer_id: H256, headers: Vec<BlockHeader>) {
        if headers.len() != self.len() || self.senders().contains(&peer_id) {
            return;
        }
        let version = HeaderVersion {
            headers,
            senders: vec![peer_id],
        };
        let tip = version.tip();
        if let Some(same) = self.versions.iter_mut().find(|other| other.tip() == tip) {
            same.senders.push(peer_id);
            return;
        }
        if self.versions.len() >= Self::MAX_VERSIONS {
            let Some(oldest) = self.versions.iter().position(|v| v.senders.len() == 1) else {
                return;
            };
            self.versions.remove(oldest);
        }
        self.versions.push(version);
    }

    /// Leaves the first `len` headers here and returns the others.
    fn split_off(&mut self, len: usize) -> Self {
        let mut rest = Self {
            versions: Vec::new(),
            asked: self.asked.clone(),
        };
        let mut firsts: Vec<HeaderVersion> = Vec::new();
        for mut version in std::mem::take(&mut self.versions) {
            rest.versions.push(HeaderVersion {
                headers: version.headers.split_off(len.min(version.headers.len())),
                senders: version.senders.clone(),
            });
            // They may differ in the others only.
            let tip = version.tip();
            match firsts.iter_mut().find(|other| other.tip() == tip) {
                Some(same) => same.senders.extend(version.senders),
                None => firsts.push(version),
            }
        }
        self.versions = firsts;
        rest
    }

    /// See [`LinkedHeaders::parent_refuted`].
    fn refutes(&self, parent: H256) -> bool {
        let most = |children: bool| {
            let versions = self.versions.iter();
            versions
                .filter(|version| (version.parent() == parent) == children)
                .map(|version| version.senders.len())
                .max()
                .unwrap_or(0)
        };
        most(false) >= 2.max(most(true).saturating_add(1))
    }

    /// Drops the headers from block `number` on. Returns whether any are left.
    pub(crate) fn keep_below(&mut self, number: u64) -> bool {
        let len = number.saturating_sub(self.first());
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        if len < self.len() {
            drop(self.split_off(len));
        }
        len > 0
    }

    /// The last header if at least two peers have sent it, and more than any other.
    fn agreed_tip(&self) -> Option<H256> {
        let most = self.versions.iter().map(|v| v.senders.len()).max()?;
        let mut agreed = self.versions.iter().filter(|v| v.senders.len() == most);
        let tip = agreed.next()?.tip();
        (most >= 2 && agreed.next().is_none()).then_some(tip)
    }
}

/// What [`PeerHandler::link_headers`] has found out.
#[derive(Debug)]
pub(crate) struct LinkedHeaders {
    /// The first headers, as far as it is known which ones are of the chain. They are taken from the slots.
    pub(crate) headers: Vec<BlockHeader>,
    /// Whether all slots form a chain, to the end that they have to have.
    pub(crate) complete: bool,
    /// Whether at least two peers have the same header after the parent, but another parent, and more of
    /// them than have a child of the parent.
    pub(crate) parent_refuted: bool,
    /// Whether some peer has a child of the parent.
    pub(crate) parent_supported: bool,
}

/// Picks a version of every slot so that they form a chain from `parent` to `end`, where these are
/// known. Otherwise the picks up to the first slot that does not fit, which may be one past the last.
fn pick_chain(
    slots: &[HeaderSlot],
    parent: Option<H256>,
    end: Option<H256>,
) -> Result<Vec<usize>, Vec<usize>> {
    // For every version that is linked to `parent`, the version before it.
    let mut before: Vec<Vec<Option<usize>>> = Vec::with_capacity(slots.len());
    let mut tips: Vec<Option<H256>> = Vec::new();
    let mut complete = true;
    for (index, slot) in slots.iter().enumerate() {
        let links: Vec<Option<usize>> = slot
            .versions
            .iter()
            .map(|version| {
                if index == 0 {
                    parent
                        .is_none_or(|parent| parent == version.parent())
                        .then_some(0)
                } else {
                    let wanted = Some(version.parent());
                    tips.iter().position(|tip| *tip == wanted)
                }
            })
            .collect();
        if links.iter().all(Option::is_none) {
            complete = false;
            break;
        }
        tips = slot
            .versions
            .iter()
            .zip(&links)
            .map(|(version, link)| link.map(|_| version.tip()))
            .collect();
        before.push(links);
    }
    let last = if complete && let Some(end) = end {
        let found = tips.iter().position(|tip| *tip == Some(end));
        complete = found.is_some();
        found
    } else {
        None
    };
    let mut pick = last.or_else(|| tips.iter().position(Option::is_some));
    let mut picks: Vec<usize> = Vec::with_capacity(before.len());
    for links in before.iter().rev() {
        let Some(version) = pick else { break };
        picks.push(version);
        pick = links.get(version).copied().flatten();
    }
    picks.reverse();
    if complete { Ok(picks) } else { Err(picks) }
}

impl PeerHandler {
    pub fn new(peer_table: PeerTable, initiator: ActorRef<RLPxInitiator>) -> PeerHandler {
        Self {
            peer_table,
            initiator,
            latest_fcu_head: Arc::new(tokio::sync::Mutex::new(H256::zero())),
            shared_sync_target: Arc::new(std::sync::OnceLock::new()),
            snap_scheduler: Arc::new(SnapPeerScheduler::new()),
        }
    }

    /// Select the highest-ranked eligible snap peer using [`SnapPeerScheduler`],
    /// returning its connection, permits, and adaptive request tuning.
    pub async fn select_snap_peer(
        &self,
        capabilities: &[Capability],
    ) -> Result<Option<SnapPeerSelection>, PeerHandlerError> {
        self.select_snap_peer_with_reservation(capabilities, SnapSlotReservation::None)
            .await
    }

    /// Select the highest-ranked eligible snap peer using [`SnapPeerScheduler`] while honoring
    /// `reservation` over actual non-banned, non-cooling-down eligible request slots.
    pub async fn select_snap_peer_with_reservation(
        &self,
        capabilities: &[Capability],
        reservation: SnapSlotReservation,
    ) -> Result<Option<SnapPeerSelection>, PeerHandlerError> {
        Ok(self
            .peer_table
            .get_snap_peer(
                capabilities.to_vec(),
                Arc::clone(&self.snap_scheduler),
                Vec::new(),
                reservation,
            )
            .await?)
    }

    /// Select a strictly higher-ranked peer than `primary_peer` to hedge a lingering snap request
    /// of size `probe_bytes`.
    pub async fn select_snap_hedge_peer(
        &self,
        capabilities: &[Capability],
        primary_peer: H256,
        probe_bytes: u64,
    ) -> Result<Option<SnapHedgeSelection>, PeerHandlerError> {
        Ok(self
            .peer_table
            .get_snap_hedge_peer(
                capabilities.to_vec(),
                Arc::clone(&self.snap_scheduler),
                primary_peer,
                probe_bytes,
            )
            .await?)
    }

    /// Returns a random node id and the channel ends to an active peer connection that supports the given capability
    /// It doesn't guarantee that the selected peer is not currently busy
    async fn get_random_peer(
        &mut self,
        capabilities: &[Capability],
    ) -> Result<Option<SelectedPeer>, PeerHandlerError> {
        Ok(self
            .peer_table
            .get_random_peer(capabilities.to_vec())
            .await?)
    }

    /// Number of peers known to the table that advertise the eth capabilities used for sync.
    /// NOTE: this counts eth-capable peers regardless of whether they currently have a live
    /// connection, so it can be greater than the number actually queryable via
    /// `get_random_peer` (which requires a live connection). Used only for diagnostics; logged
    /// as `eth_capable_peers`. Returns 0 on any peer-table error.
    pub async fn eth_capable_peer_count(&self) -> usize {
        self.peer_table
            .peer_count_by_capabilities(SUPPORTED_ETH_CAPABILITIES.to_vec())
            .await
            .unwrap_or(0)
    }

    /// Requests block headers from any suitable peer, starting from the `start` block hash towards either older or newer blocks depending on the order
    /// Returns the block headers or None if:
    /// - There are no available peers (the node just started up or was rejected by all other nodes)
    /// - No peer returned a valid response in the given time and retry limits
    ///
    /// This does not report a sync step: a pivot refresh fetches headers in the
    /// middle of a state download, and the caller knows which step it is in.
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    pub async fn request_block_headers(
        &mut self,
        start: u64,
        sync_head: H256,
    ) -> Result<Option<Vec<BlockHeader>>, PeerHandlerError> {
        let start_time = SystemTime::now();

        let mut sync_head_number = 0_u64;

        let sync_head_number_retrieval_start = SystemTime::now();

        debug!("Retrieving sync head block number from peers");

        let mut retries = 1;

        // Ask up to MAX_PEERS_TO_ASK peers per retry (no point asking 40+
        // peers sequentially with a 15s timeout each).
        const MAX_PEERS_TO_ASK: usize = 5;
        const MAX_RETRIES: i32 = 3;

        // A peer that serves old headers well ranks high even if it does not know the sync head
        // (e.g. a client that stopped at an earlier fork), so each retry asks other peers.
        let mut asked_peers: Vec<H256> = Vec::new();

        while sync_head_number == 0 {
            if retries > MAX_RETRIES {
                // sync_head is unknown to our peers
                return Ok(None);
            }
            let mut peers = self
                .peer_table
                .get_best_n_peers(
                    SUPPORTED_ETH_CAPABILITIES.to_vec(),
                    asked_peers.clone(),
                    MAX_PEERS_TO_ASK,
                )
                .await?;
            if peers.is_empty() && !asked_peers.is_empty() {
                // Every peer was asked: start over, since they may have imported the head by now.
                asked_peers.clear();
                peers = self
                    .peer_table
                    .get_best_n_peers(
                        SUPPORTED_ETH_CAPABILITIES.to_vec(),
                        Vec::new(),
                        MAX_PEERS_TO_ASK,
                    )
                    .await?;
            }

            let selected_peers: Vec<_> = peers.iter().map(|(id, _, _)| *id).collect();
            asked_peers.extend(&selected_peers);
            debug!(
                retry = retries,
                peers_selected = ?selected_peers,
                "request_block_headers: resolving sync head with peers"
            );
            for (peer_id, mut connection, permit) in peers {
                match ask_peer_head_number(peer_id, &mut connection, permit, sync_head, retries)
                    .await
                {
                    Ok(number) => {
                        sync_head_number = number;
                        if number != 0 {
                            #[cfg(feature = "metrics")]
                            ethrex_metrics::sync::METRICS_SYNC.inc_header_resolution("found");
                            break;
                        }
                        #[cfg(feature = "metrics")]
                        ethrex_metrics::sync::METRICS_SYNC.inc_header_resolution("unknown");
                    }
                    Err(err) => {
                        #[cfg(feature = "metrics")]
                        ethrex_metrics::sync::METRICS_SYNC.inc_header_resolution("timeout");
                        self.peer_table.record_failure(peer_id)?;
                        debug!(
                            "Sync Log 13: Failed to retrieve sync head block number from peer {peer_id}: {err}"
                        );
                    }
                }
            }

            retries += 1;
        }
        let sync_head_number_retrieval_elapsed = sync_head_number_retrieval_start
            .elapsed()
            .unwrap_or_default();

        debug!("Sync head block number retrieved");

        *METRICS.time_to_retrieve_sync_head_block.lock().await =
            Some(sync_head_number_retrieval_elapsed);
        let loads = HeaderLoads::default();
        let count = MAX_HEADER_CHUNK.saturating_add(1);
        let Some(mut slots) = self
            .request_headers_at_height(
                start,
                sync_head,
                sync_head_number,
                start_time,
                count,
                &loads,
            )
            .await?
        else {
            return Ok(None);
        };
        // Reaching the sync head's height, the batch must end at the sync head itself.
        let reaches_head = slots
            .last()
            .is_some_and(|slot| slot.end() > sync_head_number);
        let end = reaches_head.then_some(sync_head);
        let linked = self
            .link_headers(&mut slots, None, end, true, &loads, HEADER_LINK_PATIENCE)
            .await?;
        if let Some(last) = linked.headers.last()
            && last.number == sync_head_number
            && last.hash() != sync_head
        {
            warn!(
                number = last.number,
                got = %last.hash(),
                %sync_head,
                "Downloaded headers reach the sync head's height on another chain, discarding them"
            );
            return Ok(None);
        }
        Ok(Some(linked.headers))
    }

    /// Downloads up to `count` headers. A hash-checked probe already fixes the height for every
    /// historical batch.
    ///
    /// The slots come in order and without gaps, but from different peers, so whether they are linked to
    /// each other is not known, see [`Self::link_headers`].
    pub(crate) async fn request_headers_at_height(
        &mut self,
        start: u64,
        sync_head: H256,
        resolved_sync_head_number: u64,
        start_time: SystemTime,
        count: u64,
        peer_loads: &HeaderLoads,
    ) -> Result<Option<Vec<HeaderSlot>>, PeerHandlerError> {
        let mut ret = Vec::<HeaderSlot>::new();
        METRICS
            .sync_head_block
            .store(resolved_sync_head_number, Ordering::Relaxed);
        let sync_head_number =
            resolved_sync_head_number.min(start.saturating_add(count.saturating_sub(1)));
        *METRICS.sync_head_hash.lock().await = sync_head;

        // A start past the sync head means the headers we already stored are not on the
        // sync head's chain (e.g. a pivot was taken from a peer following another chain
        // with the same history). Subtracting would wrap around and split ~2^64 blocks
        // into chunks no peer can serve, spinning forever on empty responses.
        let Some(block_count) = sync_head_number
            .checked_add(1)
            .and_then(|end| end.checked_sub(start))
            .filter(|count| *count > 0)
        else {
            warn!(
                start,
                sync_head_number,
                %sync_head,
                "Header download start is past the sync head: stored headers are not on the sync head's chain"
            );
            return Ok(None);
        };
        // 2) Partition into standard 192-header chunks (matching Geth/Reth/Nethermind/Besu
        //    `GetBlockHeaders` soft limits so post-Pectra/Fusaka headers never trigger peer
        //    response truncation or timeouts) instead of oversized 625-header requests.
        const MAX_HEADERS_PER_REQUEST: u64 = if cfg!(test) { 3 } else { 192 };
        let chunk_limit = block_count.min(MAX_HEADERS_PER_REQUEST);
        let full_chunks = block_count.checked_div(chunk_limit).unwrap_or(0);

        // list of tasks to be executed
        let mut tasks_queue_not_started = VecDeque::<(u64, u64)>::new();

        for i in 0..full_chunks {
            tasks_queue_not_started.push_back((
                i.saturating_mul(chunk_limit).saturating_add(start),
                chunk_limit,
            ));
        }

        // Push the remainder
        let remainder = block_count.checked_rem(chunk_limit).unwrap_or(0);
        if remainder > 0 {
            tasks_queue_not_started.push_back((
                full_chunks
                    .saturating_mul(chunk_limit)
                    .saturating_add(start),
                remainder,
            ));
        }

        let mut downloaded_count = 0_u64;

        // channel to send the tasks to the peers: (headers, peer_id, startblock, limit, dispatch_gen)
        let (task_sender, mut task_receiver) =
            tokio::sync::mpsc::channel::<(HeaderAnswer, H256, u64, u64, u64, Duration)>(1000);

        let mut current_show = 0;

        // 3) create tasks that will request a chunk of headers from a peer

        debug!("Starting to download block headers from peers");

        *METRICS.headers_download_start_time.lock().await = Some(SystemTime::now());

        const MAX_CONSECUTIVE_EMPTY_CHUNKS: usize = 512;
        const MAX_NO_FREE_PEERS_WAIT: Duration = Duration::from_secs(30);
        /// Chunks at the end of a batch that get less time, see [`LAST_HEADER_CHUNKS_TIMEOUT`].
        const LAST_CHUNKS: usize = 192;
        const MAX_HEADER_BATCH_STALL_DURATION: Duration = Duration::from_secs(90);
        let mut consecutive_empty_chunks = 0usize;
        let mut no_free_peers_since: Option<Instant> = None;
        let mut stall_deadline = tokio::time::Instant::now()
            .checked_add(MAX_HEADER_BATCH_STALL_DURATION)
            .unwrap_or_else(tokio::time::Instant::now);
        let mut peers_busy = false;
        let mut inflight_tasks = 0usize;
        while downloaded_count < block_count || !tasks_queue_not_started.is_empty() {
            if tokio::time::Instant::now() >= stall_deadline {
                warn!(
                    inflight_tasks,
                    remaining_chunks = tasks_queue_not_started.len(),
                    "Aborting block header download after 90s without progress"
                );
                return Ok(None);
            }
            // Biased `select!` puts `sleep_until(stall_deadline)` first and rechecks the deadline
            // after waking so a simultaneous readiness race can never bypass the 90s ceiling (P2-1).
            let recv_opt = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(stall_deadline) => {
                    warn!(
                        inflight_tasks,
                        remaining_chunks = tasks_queue_not_started.len(),
                        "Aborting block header download after 90s waiting for in-flight chunks"
                    );
                    return Ok(None);
                }
                msg = next_response(
                    &mut task_receiver,
                    tasks_queue_not_started.is_empty() || inflight_tasks >= HeaderLoads::MAX_INFLIGHT_CHUNKS,
                    peers_busy,
                ) => msg,
            };
            if tokio::time::Instant::now() >= stall_deadline {
                warn!(
                    inflight_tasks,
                    remaining_chunks = tasks_queue_not_started.len(),
                    "Aborting block header download after 90s deadline elapsed"
                );
                return Ok(None);
            }
            if let Some((answer, peer_id, startblock, previous_chunk_limit, dispatch_gen, took)) =
                recv_opt
            {
                inflight_tasks = inflight_tasks.saturating_sub(1);
                trace!("We received a download chunk from peer");
                let headers = match answer {
                    HeaderAnswer::Headers(headers) => headers,
                    HeaderAnswer::Nothing => Vec::new(),
                    HeaderAnswer::Invalid => {
                        self.blame_for_headers(peer_loads, peer_id, startblock, true)?;
                        tasks_queue_not_started.push_back((startblock, previous_chunk_limit));
                        continue;
                    }
                };
                if headers.is_empty() {
                    // Only penalize once per dispatch generation so N concurrent in-flight chunks
                    // (or delayed siblings after a mixed success) count as ONE failure (P1-3).
                    if peer_loads.failed(peer_id, dispatch_gen) {
                        self.peer_table.record_failure(peer_id)?;
                        consecutive_empty_chunks = consecutive_empty_chunks.saturating_add(1);
                        if consecutive_empty_chunks >= MAX_CONSECUTIVE_EMPTY_CHUNKS {
                            warn!(
                                startblock,
                                previous_chunk_limit,
                                consecutive_empty_chunks,
                                "Aborting block header download after repeated empty chunk responses"
                            );
                            return Ok(None);
                        }
                    }

                    debug!("Failed to download chunk from peer. Downloader {peer_id} freed");

                    // reinsert the task to the queue
                    tasks_queue_not_started.push_back((startblock, previous_chunk_limit));

                    continue; // Retry with the next peer
                }
                peer_loads.answered(peer_id, took, dispatch_gen);
                consecutive_empty_chunks = 0;
                no_free_peers_since = None;
                stall_deadline = tokio::time::Instant::now()
                    .checked_add(MAX_HEADER_BATCH_STALL_DURATION)
                    .unwrap_or_else(tokio::time::Instant::now);

                let downloaded_headers = u64::try_from(headers.len()).unwrap_or(u64::MAX);
                downloaded_count = downloaded_count.saturating_add(downloaded_headers);

                METRICS.downloaded_headers.inc_by(downloaded_headers);

                let batch_show = downloaded_count / 10_000;

                if current_show < batch_show {
                    debug!(
                        "Downloaded {} headers from peer {} (current count: {downloaded_count})",
                        headers.len(),
                        peer_id
                    );
                    current_show = current_show.saturating_add(1);
                }
                ret.push(HeaderSlot::new(peer_id, headers));

                // reinsert the task to the queue if it was not completed
                if downloaded_headers < previous_chunk_limit {
                    let new_start = startblock.saturating_add(downloaded_headers);

                    let new_chunk_limit = previous_chunk_limit.saturating_sub(downloaded_headers);

                    debug!(
                        "Task for ({startblock}, {new_chunk_limit}) was not completed, re-adding to the queue, {new_chunk_limit} remaining headers"
                    );

                    tasks_queue_not_started.push_back((new_start, new_chunk_limit));
                }

                self.peer_table.record_success(peer_id)?;
                debug!("Downloader {peer_id} freed");
            }
            let Some(&(startblock, chunk_limit)) = tasks_queue_not_started.front() else {
                continue;
            };
            if inflight_tasks >= HeaderLoads::MAX_INFLIGHT_CHUNKS {
                continue;
            }
            let now = Instant::now();
            let UnavailableHeaderPeers {
                peers: excluded,
                at_limit,
                next_cooldown_ready,
            } = peer_loads.unavailable(now);
            let selected = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(stall_deadline) => {
                    warn!("Aborting block header download after 90s waiting for peer selection");
                    return Ok(None);
                }
                res = self.peer_table
                    .get_best_peer_excluding(SUPPORTED_ETH_CAPABILITIES.to_vec(), excluded) => res?,
            };
            if tokio::time::Instant::now() >= stall_deadline {
                warn!("Aborting block header download after 90s deadline elapsed");
                return Ok(None);
            }
            let Some((peer_id, mut connection, permit)) = selected else {
                if at_limit {
                    // Not for a lack of peers: other batches have the room, and it gets free soon.
                    no_free_peers_since = None;
                } else if inflight_tasks == 0 {
                    let wait_start = *no_free_peers_since.get_or_insert(now);
                    let remaining_stall =
                        stall_deadline.saturating_duration_since(tokio::time::Instant::now());
                    // If peers are cooling down and one will wake well within the remaining stall
                    // window, sleep up to that wakeup (capped at 250ms so newly connected peers are
                    // picked up promptly) instead of discarding the accumulated 500k batch at 30s.
                    let wait_for_cooldown = next_cooldown_ready
                        .is_some_and(|wake| wake.saturating_duration_since(now) < remaining_stall);
                    if remaining_stall.is_zero()
                        || (!wait_for_cooldown && wait_start.elapsed() >= MAX_NO_FREE_PEERS_WAIT)
                    {
                        warn!(
                            wait_secs = wait_start.elapsed().as_secs(),
                            "Aborting block header download after waiting without free peers"
                        );
                        return Ok(None);
                    }
                    let sleep_for = next_cooldown_ready
                        .map_or(Duration::from_millis(50), |wake| {
                            wake.saturating_duration_since(now)
                                .min(Duration::from_millis(250))
                        })
                        .min(remaining_stall);
                    if !sleep_for.is_zero() {
                        tokio::time::sleep(sleep_for).await;
                    }
                }
                if !peers_busy {
                    trace!("We are missing peers in request_block_headers");
                }
                peers_busy = true;
                continue;
            };
            no_free_peers_since = None;
            // Another batch may have taken the room since the peer was selected.
            let Some((load_guard, dispatch_gen)) = peer_loads.try_start(peer_id) else {
                peers_busy = true;
                continue;
            };
            peers_busy = false;
            inflight_tasks = inflight_tasks.saturating_add(1);
            tasks_queue_not_started.pop_front();
            let timeout = if tasks_queue_not_started.len() < LAST_CHUNKS {
                LAST_HEADER_CHUNKS_TIMEOUT
            } else {
                HEADER_CHUNK_TIMEOUT
            };
            let tx = task_sender.clone();
            debug!("Downloader {peer_id} is now busy");

            tokio::spawn(async move {
                trace!(
                    "Sync Log 5: Requesting block headers from peer {peer_id}, chunk_limit: {chunk_limit}"
                );
                let requested = Instant::now();
                let download = Self::download_chunk_from_peer(
                    peer_id,
                    &mut connection,
                    permit,
                    startblock,
                    chunk_limit,
                    timeout,
                );
                let headers = tokio::select! {
                    // The batch was given up. This also frees the peer.
                    _ = tx.closed() => return Ok(()),
                    headers = download => HeaderAnswer::from(headers),
                };
                drop(load_guard);

                tx.send((
                    headers,
                    peer_id,
                    startblock,
                    chunk_limit,
                    dispatch_gen,
                    requested.elapsed(),
                ))
                .await
                .inspect_err(|err| {
                    debug!("Header chunk receiver closed before reply arrived: {err}")
                })
            });
        }

        ret.sort_by_key(HeaderSlot::first);
        debug!(
            chunks = ret.len(),
            "Downloaded all headers of a batch in {} seconds",
            format_duration(start_time.elapsed().unwrap_or_default())
        );
        Ok(Some(ret))
    }

    /// Finds out which of the headers in `slots`, which come from different peers, form a chain. Any of
    /// them can be of another one: a peer that follows a chain with the same history, like the parent
    /// network of a shadowfork, answers with its own headers, and a malicious one can make up some.
    ///
    /// The first header has to be a child of `parent` and the last one has to be `end`, where these are
    /// known. If two slots are not linked it can be the fault of either, so both are requested again from
    /// other peers, and if that does not help the ones around them, until nothing more was linked for
    /// `patience`.
    ///
    /// Headers that a peer made up on top of the real ones are linked as well. So headers only count if a
    /// later one, or the same, comes from another peer, or if the chain ends at `end`. Others stay in
    /// `slots`, in all versions, until later headers decide, unless `accept_all` is set.
    pub(crate) async fn link_headers(
        &mut self,
        slots: &mut Vec<HeaderSlot>,
        parent: Option<H256>,
        end: Option<H256>,
        accept_all: bool,
        peer_loads: &HeaderLoads,
        patience: Duration,
    ) -> Result<LinkedHeaders, PeerHandlerError> {
        /// Slots requested again at once, on either side of a break.
        const MAX_WINDOW: usize = 64;
        /// Between rounds that do not help. Peers disconnect who asks too often.
        const SHORTEST_PAUSE: Duration = Duration::from_millis(50);
        const LONGEST_PAUSE: Duration = Duration::from_secs(2);
        /// Requests for the last slot to have two peers that agree.
        const MAX_CONFIRMATIONS: usize = 6;

        let mut window = 1usize;
        let mut pause = SHORTEST_PAUSE;
        let mut linked_before = 0usize;
        let mut last_progress = Instant::now();
        let mut confirmations = 0usize;
        let (picks, complete, agreed) = loop {
            let goal = end.or_else(|| slots.last().and_then(HeaderSlot::agreed_tip));
            let linked = match pick_chain(slots, parent, goal) {
                Ok(picks) if goal.is_some() || confirmations >= MAX_CONFIRMATIONS => {
                    break (picks, true, goal.is_some());
                }
                Ok(_) => {
                    confirmations = confirmations.saturating_add(1);
                    let last = slots.len().saturating_sub(1)..slots.len();
                    if !self.request_slots_again(slots, last, peer_loads).await? {
                        tokio::time::sleep(SHORTEST_PAUSE).await;
                    }
                    continue;
                }
                Err(picks) => picks,
            };
            if linked.len() > linked_before {
                linked_before = linked.len();
                last_progress = Instant::now();
                pause = SHORTEST_PAUSE;
                window = (window / 2).max(1);
            }
            if last_progress.elapsed() >= patience {
                break (linked, false, false);
            }
            let wanted = linked.len().saturating_sub(window)
                ..linked.len().saturating_add(window).min(slots.len());
            debug!(
                at = linked.len(),
                slots = wanted.len(),
                "Headers of different peers are not linked, requesting them again"
            );
            // What the others have after the parent tells whether that is right.
            let first_too = window >= 8 && wanted.start > 0;
            self.request_slots_again(slots, wanted, peer_loads).await?;
            for _ in 0..if first_too { 3 } else { 0 } {
                self.request_slots_again(slots, 0..1, peer_loads).await?;
            }
            tokio::time::sleep(pause).await;
            pause = pause.saturating_mul(2).min(LONGEST_PAUSE);
            window = window.saturating_mul(2).min(MAX_WINDOW);
        };

        // From the last one back, until one has a successor from a peer that did not send it itself.
        let mut decided = if agreed || accept_all { picks.len() } else { 0 };
        if decided == 0 {
            let mut after: HashSet<H256> = HashSet::new();
            for (index, (slot, pick)) in slots.iter().zip(&picks).enumerate().rev() {
                let Some(version) = slot.versions.get(*pick) else {
                    break;
                };
                if after.iter().any(|peer| !version.senders.contains(peer)) {
                    decided = index.saturating_add(1);
                    break;
                }
                after.extend(&version.senders);
            }
        }
        let proven = complete && end.is_some();
        let parent_refuted = parent
            .zip(slots.first())
            .is_some_and(|(parent, slot)| slot.refutes(parent));
        let mut headers = Vec::new();
        let mut wrong: HashMap<H256, u64> = HashMap::new();
        let undecided = slots.split_off(decided.min(slots.len()));
        for (mut slot, pick) in std::mem::replace(slots, undecided).into_iter().zip(&picks) {
            let first = slot.first();
            if *pick >= slot.versions.len() {
                break;
            }
            headers.extend(slot.versions.swap_remove(*pick).headers);
            for peer_id in slot.senders() {
                wrong.entry(peer_id).or_insert(first);
            }
        }
        for (peer_id, number) in wrong {
            self.blame_for_headers(peer_loads, peer_id, number, proven)?;
        }
        for slot in slots.iter_mut() {
            slot.asked = slot.senders();
        }
        Ok(LinkedHeaders {
            headers,
            complete,
            parent_refuted,
            parent_supported: !picks.is_empty(),
        })
    }

    /// Requests the headers of the slots in `wanted` from peers that have not been asked for them, and adds
    /// what they send. An answer with fewer headers splits the slot. Returns whether any peer has answered.
    async fn request_slots_again(
        &mut self,
        slots: &mut Vec<HeaderSlot>,
        wanted: std::ops::Range<usize>,
        peer_loads: &HeaderLoads,
    ) -> Result<bool, PeerHandlerError> {
        let mut requests = tokio::task::JoinSet::new();
        for index in wanted {
            let Some(slot) = slots.get_mut(index) else {
                continue;
            };
            let start = slot.first();
            let limit = u64::try_from(slot.len()).unwrap_or(u64::MAX);
            let mut excluded = peer_loads.unavailable(Instant::now()).peers;
            excluded.extend(&slot.asked);
            let selected = self
                .peer_table
                .get_best_peer_excluding(SUPPORTED_ETH_CAPABILITIES.to_vec(), excluded)
                .await?;
            let Some((peer_id, mut connection, permit)) = selected else {
                // Everybody was asked or is busy. Those that sent a version need not be asked twice.
                slot.asked = slot.senders();
                continue;
            };
            let Some((load, generation)) = peer_loads.try_start(peer_id) else {
                continue;
            };
            slot.asked.push(peer_id);
            requests.spawn(async move {
                let answer = Self::download_chunk_from_peer(
                    peer_id,
                    &mut connection,
                    permit,
                    start,
                    limit,
                    LAST_HEADER_CHUNKS_TIMEOUT,
                )
                .await;
                drop(load);
                (
                    index,
                    peer_id,
                    generation,
                    start,
                    HeaderAnswer::from(answer),
                )
            });
        }
        let mut answers = Vec::new();
        while let Some(answer) = requests.join_next().await {
            let Ok((index, peer_id, generation, start, answer)) = answer else {
                continue;
            };
            match answer {
                HeaderAnswer::Headers(headers) => answers.push((index, peer_id, headers)),
                HeaderAnswer::Invalid => {
                    self.blame_for_headers(peer_loads, peer_id, start, true)?;
                }
                HeaderAnswer::Nothing => {
                    if peer_loads.failed(peer_id, generation) {
                        self.peer_table.record_failure(peer_id)?;
                    }
                }
            }
        }
        // From the last one on, as a split moves those after it.
        answers.sort_by_key(|(index, _, _)| std::cmp::Reverse(*index));
        let answered = !answers.is_empty();
        for (index, peer_id, headers) in answers {
            let Some(slot) = slots.get_mut(index) else {
                continue;
            };
            let rest = (headers.len() < slot.len()).then(|| slot.split_off(headers.len()));
            slot.add(peer_id, headers);
            if let Some(rest) = rest {
                slots.insert(index.saturating_add(1), rest);
            }
        }
        Ok(answered)
    }

    /// Notes that a peer sent headers that are not of the chain. If that is not `proven` it is only what
    /// other peers agree on, and the peer may be right.
    fn blame_for_headers(
        &self,
        peer_loads: &HeaderLoads,
        peer_id: H256,
        number: u64,
        proven: bool,
    ) -> Result<(), PeerHandlerError> {
        warn!(%peer_id, number, proven, "Peer sent wrong headers, requesting them from other peers");
        if proven {
            peer_loads.sent_wrong_headers(peer_id, WRONG_HEADERS_COOLDOWN);
            self.peer_table.record_critical_failure(peer_id)?;
        } else {
            peer_loads.sent_wrong_headers(peer_id, DISPUTED_HEADERS_COOLDOWN);
            self.peer_table.record_failure(peer_id)?;
        }
        Ok(())
    }

    /// Requests block headers from any suitable peer, starting from the `start` block hash towards either older or newer blocks depending on the order
    /// - No peer returned a valid response in the given time and retry limits
    ///   Since request_block_headers brought problems in cases of reorg seen in this pr https://github.com/lambdaclass/ethrex/pull/4028, we have this other function to request block headers only for full sync.
    #[allow(clippy::indexing_slicing)]
    pub async fn request_block_headers_from_hash(
        &mut self,
        start: H256,
        order: BlockRequestOrder,
    ) -> Result<HeaderFetchOutcome, PeerHandlerError> {
        let request_id = rand::random();
        let request = RLPxMessage::GetBlockHeaders(GetBlockHeaders {
            id: request_id,
            startblock: start.into(),
            limit: BLOCK_HEADER_LIMIT,
            skip: 0,
            reverse: matches!(order, BlockRequestOrder::NewToOld),
        });
        match self.get_random_peer(&SUPPORTED_ETH_CAPABILITIES).await? {
            None => Ok(HeaderFetchOutcome::NoPeerAvailable),
            Some((peer_id, mut connection, permit, _caps)) => {
                let response = connection
                    .outgoing_request(request, PEER_REPLY_TIMEOUT)
                    .await;
                drop(permit);
                if let Ok(RLPxMessage::BlockHeaders(BlockHeaders {
                    id: _,
                    block_headers,
                })) = response
                {
                    if block_headers.is_empty() {
                        // Empty response is valid per eth spec (peer may not have these blocks),
                        // so apply only a soft score penalty (`record_failure`) rather than
                        // ejecting the peer (`set_disposable`): a spec-conformant peer that simply
                        // lacks a fork's blocks shouldn't be permanently dropped from rotation.
                        // Genuine misbehavior below (unchained / wrong-chain-start) uses the same
                        // soft tier, so the distinction stays consistent.
                        debug!(
                            "[SYNCING] Received empty headers from peer {peer_id}, trying another"
                        );
                        self.peer_table.record_failure(peer_id)?;
                        return Ok(HeaderFetchOutcome::PeerFailed);
                    }
                    if are_block_headers_chained(&block_headers, &order) {
                        // Pin the response to the requested `start` hash. `are_block_headers_chained`
                        // only verifies internal parent-hash linkage, not that the sequence actually
                        // begins at `start`. A peer on a fork/minority chain can return an internally
                        // consistent run of headers from its own chain that does NOT start at `start`;
                        // accepting it derails the sync walk onto the wrong chain — it never reconciles
                        // to our canonical head and walks all the way to genesis. Reject the mismatch and
                        // penalize the peer so the caller re-rolls `get_random_peer` and keeps trying until
                        // it lands a peer actually serving `start`'s chain (whose ancestry is hash-linked
                        // and therefore bridges down to our canonical head). General hardening, not
                        // devnet-specific.
                        if block_headers[0].hash() != start {
                            warn!(
                                "[SYNCING] Peer {peer_id} returned headers not starting at the requested hash {start:#x}, penalizing peer"
                            );
                            self.peer_table.record_failure(peer_id)?;
                            return Ok(HeaderFetchOutcome::PeerFailed);
                        }
                        self.peer_table.record_success(peer_id)?;
                        return Ok(HeaderFetchOutcome::Headers(block_headers));
                    }
                    // Non-empty but unchained headers is a protocol violation
                    debug!(
                        "Received invalid (unchained) headers from peer, penalizing peer {peer_id}"
                    );
                    self.peer_table.record_failure(peer_id)?;
                    return Ok(HeaderFetchOutcome::PeerFailed);
                }
                // Timeout or invalid response - mark peer as disposable
                debug!("Didn't receive block headers from peer, penalizing peer {peer_id}");
                self.peer_table.record_failure(peer_id)?;
                Ok(HeaderFetchOutcome::PeerFailed)
            }
        }
    }

    /// Given a peer id, a chunk start and a chunk limit, requests the block headers from the peer.
    /// Releases the peer slot as soon as the wire response is in; validation
    /// below is pure computation.
    async fn download_chunk_from_peer(
        peer_id: H256,
        connection: &mut PeerConnection,
        permit: RequestPermit,
        startblock: u64,
        chunk_limit: u64,
        timeout: Duration,
    ) -> Result<Vec<BlockHeader>, PeerHandlerError> {
        debug!("Requesting block headers from peer {peer_id}");
        let request_id = rand::random();
        let request = RLPxMessage::GetBlockHeaders(GetBlockHeaders {
            id: request_id,
            startblock: HashOrNumber::Number(startblock),
            limit: chunk_limit,
            skip: 0,
            reverse: false,
        });
        let response = connection.outgoing_request(request, timeout).await;
        drop(permit);
        if let Ok(RLPxMessage::BlockHeaders(BlockHeaders {
            id: _,
            block_headers,
        })) = response
        {
            if u64::try_from(block_headers.len()).is_ok_and(|len| len <= chunk_limit)
                && block_headers.iter().enumerate().all(|(i, h)| {
                    u64::try_from(i)
                        .ok()
                        .and_then(|offset| startblock.checked_add(offset))
                        == Some(h.number)
                })
                && are_block_headers_chained(&block_headers, &BlockRequestOrder::OldToNew)
            {
                Ok(block_headers)
            } else {
                debug!("Received invalid headers from peer: {peer_id}");
                Err(PeerHandlerError::InvalidHeaders)
            }
        } else {
            Err(PeerHandlerError::BlockHeaders)
        }
    }

    /// Internal method to request block bodies from any suitable peer given their block hashes
    /// Returns the block bodies or None if:
    /// - There are no available peers (the node just started up or was rejected by all other nodes)
    /// - The requested peer did not return a valid response in the given time limit
    async fn request_block_bodies_inner(
        &mut self,
        block_hashes: &[H256],
    ) -> Result<Option<(Vec<BlockBody>, H256)>, PeerHandlerError> {
        let block_hashes_len = block_hashes.len();
        let request_id = rand::random();
        let request = RLPxMessage::GetBlockBodies(GetBlockBodies {
            id: request_id,
            block_hashes: block_hashes.to_vec(),
        });
        match self.get_random_peer(&SUPPORTED_ETH_CAPABILITIES).await? {
            None => Ok(None),
            Some((peer_id, mut connection, permit, _caps)) => {
                let response = connection
                    .outgoing_request(request, PEER_REPLY_TIMEOUT)
                    .await;
                drop(permit);
                if let Ok(RLPxMessage::BlockBodies(BlockBodies {
                    id: _,
                    block_bodies,
                })) = response
                {
                    if block_bodies.len() > block_hashes_len {
                        // More bodies than hashes requested: a protocol violation, so
                        // drop the peer rather than just scoring it down.
                        debug!(
                            %peer_id,
                            got = block_bodies.len(),
                            requested = block_hashes_len,
                            "Peer returned more block bodies than requested, disposing"
                        );
                        self.peer_table.record_failure(peer_id)?;
                        let _ = self.peer_table.set_disposable(peer_id);
                        return Ok(None);
                    }
                    if !block_bodies.is_empty() {
                        // Success is recorded by the caller, once the bodies have
                        // actually been validated against their headers.
                        return Ok(Some((block_bodies, peer_id)));
                    }
                }
                // An empty response is spec-conformant for a peer that holds none of
                // the requested range (geth's `ServiceGetBlockBodiesQuery` appends only
                // what it finds), which post-history-expiry is the common case rather
                // than the adversarial one. Score it down, but keep it in the table.
                debug!(%peer_id, "No block bodies received, applying a soft penalty");
                self.peer_table.record_failure(peer_id)?;
                Ok(None)
            }
        }
    }

    /// Requests block bodies from any suitable peer given their block headers and validates them
    /// Returns the requested block bodies or None if:
    /// - There are no available peers (the node just started up or was rejected by all other nodes)
    /// - No peer returned a valid response in the given time and retry limits
    /// - The block bodies are invalid given the block headers
    ///
    /// The headers can be of any fork: backfill also asks for blocks from before the Merge, which
    /// have ommers.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub async fn request_block_bodies(
        &mut self,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<BlockBody>>, PeerHandlerError> {
        let block_hashes: Vec<H256> = block_headers.iter().map(|h| h.hash()).collect();

        for _ in 0..REQUEST_RETRY_ATTEMPTS {
            let Some((block_bodies, peer_id)) =
                self.request_block_bodies_inner(&block_hashes).await?
            else {
                continue; // Retry on empty response
            };
            // Keep the longest leading run of bodies that validates against its
            // header, and stop at the first that doesn't.
            //
            // A response is not necessarily aligned with the request: a peer holding
            // only part of the range omits the hashes it lacks rather than truncating
            // (geth's `ServiceGetBlockBodiesQuery` appends only what it finds), so the
            // list can be compacted rather than a prefix. That is expected from peers
            // with partially expired history and must not be punished. A body that
            // matches *no* requested header is a different thing entirely: the peer
            // made it up, and that still earns a critical failure.
            let mut valid_upto = 0usize;
            let mut mismatch = None;
            for (idx, body) in block_bodies.iter().enumerate() {
                if let Err(err) =
                    validate_historical_block_body(&block_headers[idx], body, &NativeCrypto)
                {
                    mismatch = Some((idx, err));
                    break;
                }
                valid_upto = idx + 1;
            }

            if let Some((idx, err)) = &mismatch {
                // Does this body belong to some later header we asked for? If so the
                // response is compacted, not fabricated.
                let compacted = block_headers[idx + 1..].iter().any(|header| {
                    validate_historical_block_body(header, &block_bodies[*idx], &NativeCrypto)
                        .is_ok()
                });
                if compacted {
                    debug!(
                        %peer_id,
                        block_number = block_headers[*idx].number,
                        bodies_kept = valid_upto,
                        "Peer skipped requested blocks it does not have; keeping the bodies verified so far"
                    );
                } else {
                    debug!(
                        %peer_id,
                        err = %err,
                        block_number = block_headers[*idx].number,
                        bodies_kept = valid_upto,
                        "Block body matches no requested header, discarding peer"
                    );
                    self.peer_table.record_critical_failure(peer_id)?;
                }
            }

            if valid_upto > 0 {
                let mut res = block_bodies;
                res.truncate(valid_upto);
                self.peer_table.record_success(peer_id)?;
                return Ok(Some(res));
            }
            // Nothing usable. A fabricated body was already charged above; anything
            // else (e.g. a peer whose whole response was for other blocks) gets a
            // soft penalty before re-rolling onto another peer.
            if mismatch.is_none() {
                self.peer_table.record_failure(peer_id)?;
            }
        }
        Ok(None)
    }

    /// Internal method to request receipts for the given block hashes from a
    /// random eth peer (any supported version; the wire form follows the
    /// version the connection negotiated).
    ///
    /// Returns the per-block receipt lists (aligned with the leading
    /// `block_headers`) and the responding peer id, or `None` if there is no
    /// suitable peer or the response is missing/empty/oversized.
    ///
    /// The request form depends on the version the connection negotiated, because
    /// eth/70 (EIP-7975) changed the `GetReceipts` wire format to a paginated one
    /// carrying `firstBlockReceiptIndex`, and eth/71 (EIP-8159, `requires: [7928,
    /// 7975]`) builds on eth/70 rather than skipping it. Sending the eth/68 form to
    /// an eth/70+ peer would fail to decode on their side, so the version is
    /// derived from the peer's advertised capabilities.
    ///
    /// `split_blocks` is what earlier attempts at the same blocks left of the limits on
    /// completing a block that a peer splits across responses.
    async fn request_receipts_inner(
        &mut self,
        block_headers: &[BlockHeader],
        split_blocks: &mut SplitBlocks,
    ) -> Result<Option<(Vec<Vec<Receipt>>, H256)>, PeerHandlerError> {
        let block_hashes_len = block_headers.len();
        let block_hashes: Vec<H256> = block_headers.iter().map(BlockHeader::hash).collect();
        let request_id = rand::random();
        match self.get_random_peer(&SUPPORTED_ETH_CAPABILITIES).await? {
            None => Ok(None),
            Some((peer_id, mut connection, permit, capabilities)) => {
                // eth/70+ uses the paginated form; always start at receipt 0 of the
                // first block, since backfill wants whole blocks.
                let paginated = negotiated_eth_version(&capabilities).is_some_and(|v| v >= 70);
                let request = if paginated {
                    RLPxMessage::GetReceipts70(GetReceipts70::new(request_id, 0, block_hashes))
                } else {
                    RLPxMessage::GetReceipts68(GetReceipts::new(request_id, block_hashes))
                };
                let response = connection
                    .outgoing_request(request, PEER_REPLY_TIMEOUT)
                    .await;
                // The peer replies with the `Receipts` variant matching its own
                // negotiated eth version; all of them decode to `Vec<Vec<Receipt>>`.
                let receipts = match response {
                    Ok(RLPxMessage::Receipts68(msg)) if msg.get_id() == request_id => msg.receipts,
                    Ok(RLPxMessage::Receipts69(msg)) if msg.get_id() == request_id => msg.receipts,
                    Ok(RLPxMessage::Receipts70(msg)) if msg.id == request_id => {
                        let mut source = PeerReceiptsSource {
                            connection: &mut connection,
                            peers: self,
                        };
                        let Some(receipts) =
                            eth70_block_receipts(msg, block_headers, split_blocks, &mut source)
                                .await
                        else {
                            debug!(
                                "Received invalid eth/70 receipts from peer {peer_id}, penalizing"
                            );
                            self.peer_table.record_failure(peer_id)?;
                            let _ = self.peer_table.set_disposable(peer_id);
                            return Ok(None);
                        };
                        receipts
                    }
                    _ => {
                        debug!("Didn't receive receipts from peer, penalizing peer {peer_id}");
                        self.peer_table.record_failure(peer_id)?;
                        let _ = self.peer_table.set_disposable(peer_id);
                        return Ok(None);
                    }
                };
                drop(permit);
                // An empty response is spec-conformant for a peer that holds
                // none of the requested range — the norm for old history after
                // the history-expiry rollout — so it earns only a soft penalty:
                // the peer may still be valuable for head-following. An
                // oversized response is a protocol violation and makes the peer
                // disposable.
                if receipts.is_empty() {
                    debug!("Received empty receipts from peer {peer_id}, penalizing softly");
                    self.peer_table.record_failure(peer_id)?;
                    return Ok(None);
                }
                if receipts.len() > block_hashes_len {
                    debug!("Received oversized receipts from peer {peer_id}, penalizing");
                    self.peer_table.record_failure(peer_id)?;
                    let _ = self.peer_table.set_disposable(peer_id);
                    return Ok(None);
                }
                // Success is recorded by the caller, once the receipts have been
                // validated against their headers' roots.
                Ok(Some((receipts, peer_id)))
            }
        }
    }

    /// Requests receipts for the given block headers from any eth peer and
    /// validates them against each header's `receipts_root`.
    ///
    /// Returns the per-block receipts (aligned with the leading `block_headers`,
    /// possibly a shorter prefix if the peer truncated the response) or `None` if
    /// no peer returned a valid, root-matching response within the retry limit.
    ///
    /// The root is recomputed from the receipts' logs, so the per-receipt bloom
    /// omitted from eth/69 onward is reconstructed as part of validation. The
    /// request form follows the peer's negotiated version (see
    /// `request_receipts_inner`).
    ///
    /// The caller needs no block bodies. A block whose receipts a peer splits across
    /// responses is the exception, as EIP-7975 checks those against its transactions: its
    /// body is requested, and validated against its header, before the rest of its receipts.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub async fn request_receipts(
        &mut self,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<Vec<Receipt>>>, PeerHandlerError> {
        // Shared by all the attempts, so that every peer in turn can't use up the limits.
        let mut split_blocks = SplitBlocks::default();
        for _ in 0..REQUEST_RETRY_ATTEMPTS {
            let Some((receipts, peer_id)) = self
                .request_receipts_inner(block_headers, &mut split_blocks)
                .await?
            else {
                continue; // retry on no-peer / empty response
            };
            // As with bodies, keep the longest leading run whose receipts root
            // matches its header and stop at the first that doesn't, since a peer
            // holding only part of the range answers with a compacted list rather
            // than a prefix.
            let mut verified = 0usize;
            for (header, block_receipts) in block_headers[..receipts.len()].iter().zip(&receipts) {
                let computed = compute_receipts_root(block_receipts, &NativeCrypto);
                if computed != header.receipts_root {
                    debug!(
                        "Receipts root mismatch for block {} (computed {computed:?}, expected {:?}); keeping the {verified} verified before it",
                        header.number, header.receipts_root
                    );
                    break;
                }
                verified += 1;
            }
            let mut receipts = receipts;
            receipts.truncate(verified);
            if verified > 0 {
                self.peer_table.record_success(peer_id)?;
                return Ok(Some(receipts));
            }
            // Nothing usable: penalize and re-roll onto another peer.
            self.peer_table.record_failure(peer_id)?;
        }
        Ok(None)
    }

    /// Requests block access lists for the given block headers from peers that support eth/71,
    /// in requests of at most [`BLOCK_ACCESS_LIST_LIMIT`] hashes, the most a
    /// `BlockAccessLists` answer may carry. Returns a vector of optional BALs (aligned with
    /// the leading `block_headers`) or None if the first request fails:
    /// - There are no available eth/71 peers
    /// - The peer did not respond in time
    /// - The peer returned more entries than were requested
    ///
    /// A later request that fails, even with a recoverable error such as a peer table
    /// timeout, or an answer shorter than its request, ends the vector there. An error on
    /// the first request, or one that is not recoverable, is returned.
    ///
    /// Every returned BAL matches its header's `block_access_list_hash`, as EIP-8159 requires
    /// of a receiver. A peer that sends one that does not is penalized, and that entry comes
    /// back as `None`.
    pub async fn request_block_access_lists(
        &mut self,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError> {
        block_access_lists_in_requests(self, block_headers).await
    }

    /// Sends `request`, which names the hashes of `block_headers`, to one eth/71 peer, and
    /// returns its answer as [`Self::request_block_access_lists`] does.
    async fn request_block_access_lists_once(
        &mut self,
        request: GetBlockAccessLists,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError> {
        let request_id = request.id;
        let request = RLPxMessage::GetBlockAccessLists(request);
        match self.get_random_peer(&[Capability::eth(71)]).await? {
            None => Ok(None),
            Some((peer_id, mut connection, permit, _caps)) => {
                let response = connection
                    .outgoing_request(request, PEER_REPLY_TIMEOUT)
                    .await;
                drop(permit);
                match response {
                    Ok(RLPxMessage::BlockAccessLists(BlockAccessLists {
                        id,
                        mut block_access_lists,
                    })) if id == request_id => {
                        if block_access_lists.len() > block_headers.len() {
                            debug!("Received oversized block access lists from peer {peer_id}");
                            self.peer_table.record_failure(peer_id)?;
                            return Ok(None);
                        }
                        if drop_mismatched_block_access_lists(
                            &mut block_access_lists,
                            block_headers,
                        ) {
                            debug!(
                                "Block access list from peer {peer_id} does not match its header, discarding peer"
                            );
                            self.peer_table.record_critical_failure(peer_id)?;
                        } else {
                            self.peer_table.record_success(peer_id)?;
                        }
                        Ok(Some(block_access_lists))
                    }
                    _ => {
                        debug!("Didn't receive block access lists from peer {peer_id}");
                        self.peer_table.record_failure(peer_id)?;
                        Ok(None)
                    }
                }
            }
        }
    }

    /// Request block access lists via snap/2 (`GetBlockAccessLists`/`BlockAccessLists`).
    ///
    /// Tries up to `REQUEST_RETRY_ATTEMPTS` distinct snap/2 peers, skipping any that
    /// already failed this call and any in `exclude`. EIP-8189 ("Security
    /// Considerations") asks implementations to deprioritize unreliable peers rather
    /// than let one determine the outcome, so a timeout or a malformed reply moves on
    /// to another peer instead of ending the replay. `exclude` lets the caller carry
    /// that across calls: a peer that answered a previous request for the same block
    /// without the list is not the one to ask for it again.
    ///
    /// Returns `None` only once no untried snap/2 peer remains. On success returns
    /// `(bals, peer_id)` identifying the responding peer. The reply is not scored
    /// here: every entry may be the unavailable marker, so only the caller, once it
    /// has verified and applied an entry, knows whether the peer served anything.
    /// The caller credits the peer once per list it applies and charges it for a
    /// list it could not use.
    pub async fn request_snap2_bals(
        &self,
        block_hashes: &[H256],
        exclude: &[H256],
    ) -> Result<Option<(Vec<Option<BlockAccessList>>, H256)>, PeerHandlerError> {
        let mut failed_peers: Vec<H256> = exclude.to_vec();

        for _ in 0..REQUEST_RETRY_ATTEMPTS {
            let Some((peer_id, mut connection, permit)) = self
                .peer_table
                .get_best_peer_excluding(vec![Capability::snap(2)], failed_peers.clone())
                .await?
            else {
                break;
            };

            // A fresh id per attempt: reusing one would let a late reply from an
            // abandoned peer satisfy the request meant for its replacement.
            let request_id: u64 = rand::random();
            let request = RLPxMessage::Snap2GetBlockAccessLists(Snap2GetBlockAccessLists {
                id: request_id,
                block_hashes: block_hashes.to_vec(),
                response_bytes: BAL_RESPONSE_SOFT_CAP_BYTES,
            });

            let response = connection
                .outgoing_request(request, PEER_REPLY_TIMEOUT)
                .await;
            drop(permit);

            match response {
                Ok(RLPxMessage::Snap2BlockAccessLists(Snap2BlockAccessLists { id, bals }))
                    if id == request_id =>
                {
                    let bal_bytes: u64 = bals
                        .iter()
                        .filter_map(|opt| opt.as_ref())
                        .map(|bal| u64::try_from(bal.length()).unwrap_or(u64::MAX))
                        .sum();
                    SNAP_TELEMETRY.record_verified_network_bytes(bal_bytes);
                    return Ok(Some((bals, peer_id)));
                }
                _ => {
                    debug!("didn't receive snap/2 BALs from peer {peer_id}, trying another");
                    self.peer_table.record_failure(peer_id)?;
                    failed_peers.push(peer_id);
                }
            }
        }

        debug!("[SYNCING] no snap/2 peer served block access lists");
        Ok(None)
    }

    /// Returns diagnostic snapshots for all connected peers (scores, requests, eligibility).
    pub async fn read_peer_diagnostics(&self) -> Vec<PeerDiagnostics> {
        self.peer_table
            .get_peer_diagnostics()
            .await
            .unwrap_or_default()
    }

    /// Returns the PeerData for each connected Peer
    pub async fn read_connected_peers(&mut self) -> Vec<PeerData> {
        self.peer_table
            .get_peers_data()
            .await
            // Proper error handling
            .unwrap_or(Vec::new())
    }

    pub async fn count_total_peers(&mut self) -> Result<usize, PeerHandlerError> {
        Ok(self.peer_table.peer_count().await?)
    }

    /// Requests a single block header by number from an already-selected peer.
    /// Consumes a `RequestPermit` reserved by the caller at peer selection
    /// time; the permit drops when this function returns, releasing the slot.
    pub async fn get_block_header(
        &mut self,
        connection: &mut PeerConnection,
        permit: RequestPermit,
        block_number: u64,
    ) -> Result<Option<BlockHeader>, PeerHandlerError> {
        let headers = self
            .request_headers_at(
                connection,
                permit,
                HashOrNumber::Number(block_number),
                1,
                0,
                false,
            )
            .await?;
        Ok(headers.last().cloned())
    }

    /// Requests the header `distance` blocks below the block with hash `head`, as the
    /// `distance + 1` consecutive headers walking back from `head`. Consecutive headers can
    /// be checked to chain from `head` down to the returned one, and peers serve them from a
    /// hash whether or not it is canonical for them yet, which is not true of a request
    /// that skips blocks. Anything but that chain is reported as `None`.
    pub async fn get_block_header_behind(
        &mut self,
        connection: &mut PeerConnection,
        permit: RequestPermit,
        head: H256,
        distance: u64,
    ) -> Result<Option<BlockHeader>, PeerHandlerError> {
        let headers = self
            .request_headers_at(
                connection,
                permit,
                HashOrNumber::Hash(head),
                distance.saturating_add(1),
                0,
                true,
            )
            .await?;
        Ok(header_behind(&headers, head, distance))
    }

    async fn request_headers_at(
        &mut self,
        connection: &mut PeerConnection,
        _permit: RequestPermit,
        startblock: HashOrNumber,
        limit: u64,
        skip: u64,
        reverse: bool,
    ) -> Result<Vec<BlockHeader>, PeerHandlerError> {
        let request_id = rand::random();
        let request = RLPxMessage::GetBlockHeaders(GetBlockHeaders {
            id: request_id,
            startblock,
            limit,
            skip,
            reverse,
        });
        debug!("get_block_header: requesting {limit} header(s) from {startblock:?}");
        match connection
            .outgoing_request(request, PEER_REPLY_TIMEOUT)
            .await
        {
            Ok(RLPxMessage::BlockHeaders(BlockHeaders {
                id: _,
                block_headers,
            })) => return Ok(block_headers),
            Ok(_other_msgs) => {
                debug!("Received unexpected message from peer");
            }
            Err(PeerConnectionError::Timeout) => {
                debug!("Timeout while waiting for sync head from peer");
            }
            // TODO: we need to check, this seems a scenario where the peer channel does teardown
            // after we sent the backend message
            Err(_) => {
                debug!("Peer connection closed while waiting for response");
            }
        }

        Ok(Vec::new())
    }
}

/// Validates the block headers received from a peer by checking that the parent hash of each header
/// matches the hash of the previous one, i.e. the headers are chained
#[allow(clippy::indexing_slicing)]
fn are_block_headers_chained(block_headers: &[BlockHeader], order: &BlockRequestOrder) -> bool {
    block_headers.windows(2).all(|headers| match order {
        BlockRequestOrder::OldToNew => headers[1].parent_hash == headers[0].hash(),
        BlockRequestOrder::NewToOld => headers[0].parent_hash == headers[1].hash(),
    })
}

/// Picks the header `distance` blocks below `head` out of an answer to
/// [`PeerHandler::get_block_header_behind`]: `distance + 1` headers from `head` down, each
/// the parent of the one before, so the pivot is known to be an ancestor of `head`.
fn header_behind(headers: &[BlockHeader], head: H256, distance: u64) -> Option<BlockHeader> {
    let first = headers.first()?;
    let last = headers.last()?;
    let expected_len = usize::try_from(distance).ok()?.checked_add(1)?;
    (headers.len() == expected_len
        && first.hash() == head
        && first.number.checked_sub(distance) == Some(last.number)
        && are_block_headers_chained(headers, &BlockRequestOrder::NewToOld))
    .then(|| last.clone())
}

/// One `GetBlockAccessLists` request and its answer.
trait BlockAccessListRequests {
    /// Sends `request`, which names the hashes of `block_headers`, and returns the lists
    /// answered, aligned with the leading `block_headers`, or `None` when no peer answered.
    async fn request_block_access_lists_once(
        &mut self,
        request: GetBlockAccessLists,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError>;
}

impl BlockAccessListRequests for PeerHandler {
    async fn request_block_access_lists_once(
        &mut self,
        request: GetBlockAccessLists,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError> {
        PeerHandler::request_block_access_lists_once(self, request, block_headers).await
    }
}

/// The block access lists of `block_headers`, asked for in `GetBlockAccessLists` requests of
/// at most [`BLOCK_ACCESS_LIST_LIMIT`] hashes, in order. The answers are joined, so the
/// result stays aligned with the leading headers. A request answered with `None` ends the
/// fetch with what the earlier ones returned, or with `None` when it is the first; an answer
/// shorter than its request ends it after that answer. A recoverable error (see
/// [`PeerHandlerError::is_recoverable`]) on a later request ends the fetch as `None` does,
/// keeping the lists already verified; an error on the first request, or one that is not
/// recoverable, is returned.
async fn block_access_lists_in_requests(
    peers: &mut impl BlockAccessListRequests,
    block_headers: &[BlockHeader],
) -> Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError> {
    let mut block_access_lists: Option<Vec<Option<BlockAccessList>>> = None;
    for headers in block_headers.chunks(BLOCK_ACCESS_LIST_LIMIT) {
        let request = GetBlockAccessLists {
            id: rand::random(),
            block_hashes: headers.iter().map(BlockHeader::hash).collect(),
        };
        let answer = match peers
            .request_block_access_lists_once(request, headers)
            .await
        {
            Ok(Some(answer)) => answer,
            Ok(None) => break,
            Err(error) if block_access_lists.is_some() && error.is_recoverable() => {
                debug!("Block access list request failed, keeping the lists before it: {error}");
                break;
            }
            Err(error) => return Err(error),
        };
        let complete = answer.len() == headers.len();
        block_access_lists
            .get_or_insert_with(Vec::new)
            .extend(answer);
        if !complete {
            break;
        }
    }
    Ok(block_access_lists)
}

/// Replaces with `None` every block access list that is not the one the header at the same
/// position commits to (see [`validate_supplied_block_access_list`]), and returns whether it
/// replaced any. A wrong list must never reach execution: full sync runs a block with the
/// list it is given.
fn drop_mismatched_block_access_lists(
    block_access_lists: &mut [Option<BlockAccessList>],
    block_headers: &[BlockHeader],
) -> bool {
    let mut dropped = false;
    for (bal, header) in block_access_lists.iter_mut().zip(block_headers) {
        if bal.as_ref().is_some_and(|bal| {
            validate_supplied_block_access_list(bal, header.block_access_list_hash, &NativeCrypto)
                .is_err()
        }) {
            *bal = None;
            dropped = true;
        }
    }
    dropped
}

fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;

    format!("{hours:02}h {minutes:02}m {seconds:02}s")
}

#[derive(thiserror::Error, Debug)]
pub enum PeerHandlerError {
    #[error("Failed to send message to peer: {0}")]
    SendMessageToPeer(String),
    #[error("Failed to receive block headers")]
    BlockHeaders,
    #[error("Received unexpected response from peer {0}")]
    UnexpectedResponseFromPeer(H256),
    #[error("Received an empty response from peer {0}")]
    EmptyResponseFromPeer(H256),
    #[error("Failed to receive message from peer {0}")]
    ReceiveMessageFromPeer(H256),
    #[error("Timeout while waiting for message from peer {0}")]
    ReceiveMessageFromPeerTimeout(H256),
    #[error("Received invalid headers")]
    InvalidHeaders,
    #[error("Storage Full")]
    StorageFull,
    #[error("No response from peer")]
    NoResponseFromPeer,
    #[error("Error in Peer Table: {0}")]
    PeerTableError(#[from] ActorError),
    #[error("Snap error: {0}")]
    Snap(#[from] SnapError),
}

impl PeerHandlerError {
    /// Transient errors caused by individual peer interactions (bad/slow/absent
    /// responses) or actor-request timeouts that should trigger a retry.
    /// Storage/snap failures and stopped actors indicate a more fundamental
    /// problem and should be surfaced as fatal.
    pub fn is_recoverable(&self) -> bool {
        match self {
            PeerHandlerError::SendMessageToPeer(_)
            | PeerHandlerError::BlockHeaders
            | PeerHandlerError::UnexpectedResponseFromPeer(_)
            | PeerHandlerError::EmptyResponseFromPeer(_)
            | PeerHandlerError::ReceiveMessageFromPeer(_)
            | PeerHandlerError::ReceiveMessageFromPeerTimeout(_)
            | PeerHandlerError::InvalidHeaders
            | PeerHandlerError::NoResponseFromPeer => true,
            // A timed-out actor request is transient (mailbox pressure or a
            // slow handler — requests use spawned-concurrency's 5s default
            // timeout); a stopped actor means p2p is shutting down and must
            // stay fatal.
            PeerHandlerError::PeerTableError(error) => error.is_timeout(),
            PeerHandlerError::StorageFull | PeerHandlerError::Snap(_) => false,
        }
    }
}

/// Most continuation requests sent to complete the receipts of one block that
/// eth/70 peers split across responses, to all the peers asked for it together.
const MAX_RECEIPTS_CONTINUATIONS: usize = 16;

/// A floor on the gas each transaction adds to its block's gas used, below the least
/// it adds on any fork, refunds included. It bounds how many receipts a block holds.
const MIN_TX_GAS: u64 = 4_500;

/// A floor on the gas of its block behind each byte of a receipt, as sent from eth/69
/// on. Log data costs 8 gas a byte, and each log and topic 375 gas, more than 8 gas a
/// byte of their encoding, while the rest of a receipt takes far less than its
/// transaction's gas. Before London, a refund could give back up to half of a
/// transaction's gas, which halves that rate.
const GAS_PER_RECEIPT_BYTE: u64 = 4;

/// What the receipts of one block can add up to, given the gas its header says it used.
///
/// A list split across eth/70 responses can't be checked against the receipts root
/// until it is whole, so EIP-7975 asks to bound it some other way while it builds up.
/// This bound on the whole list needs only the header, so it holds before the block's
/// transactions are known; then [`TransactionChecks`] bounds each receipt too.
struct ReceiptsBudget {
    receipts: u64,
    bytes: u64,
}

impl ReceiptsBudget {
    fn new(gas_used: u64) -> Self {
        Self {
            receipts: gas_used / MIN_TX_GAS,
            bytes: gas_used / GAS_PER_RECEIPT_BYTE,
        }
    }

    /// Takes a segment of the list out of the budget. Returns `false`, leaving the
    /// budget as it was, if the segment doesn't fit in it.
    fn spend(&mut self, segment: &[Receipt]) -> bool {
        let Some(receipts) = u64::try_from(segment.len())
            .ok()
            .and_then(|count| self.receipts.checked_sub(count))
        else {
            return false;
        };
        let mut bytes = self.bytes;
        for receipt in segment {
            let Some(left) = u64::try_from(receipt.length())
                .ok()
                .and_then(|length| bytes.checked_sub(length))
            else {
                return false;
            };
            bytes = left;
        }
        self.receipts = receipts;
        self.bytes = bytes;
        true
    }
}

/// Gas a transaction pays for each byte of log data, which bounds the size of its receipt.
const LOG_DATA_GAS_PER_BYTE: u64 = 8;

/// The checks of EIP-7975 on a receipt list split across eth/70 responses, against the
/// transactions of its block: a receipt for each, none larger than the transaction's gas
/// limit pays for. The gas each used, from the cumulative gas in the receipts, must be
/// within its limit too.
struct TransactionChecks<'a> {
    /// The transactions whose receipts are still to come, in block order.
    pending: std::slice::Iter<'a, Transaction>,
    cumulative_gas_used: u64,
}

impl<'a> TransactionChecks<'a> {
    fn new(transactions: &'a [Transaction]) -> Self {
        Self {
            pending: transactions.iter(),
            cumulative_gas_used: 0,
        }
    }

    /// Checks the next receipts of the list. Returns `false` at the first that its
    /// transaction can't have, or that has no transaction.
    fn accept(&mut self, segment: &[Receipt]) -> bool {
        segment.iter().all(|receipt| {
            let Some(gas_limit) = self.pending.next().map(Transaction::gas_limit) else {
                return false;
            };
            let gas_used = receipt
                .cumulative_gas_used
                .checked_sub(self.cumulative_gas_used);
            self.cumulative_gas_used = receipt.cumulative_gas_used;
            gas_used.is_some_and(|gas_used| gas_used <= gas_limit)
                && u64::try_from(receipt.length())
                    .is_ok_and(|length| length <= gas_limit / LOG_DATA_GAS_PER_BYTE)
        })
    }

    /// Whether every transaction has its receipt.
    fn is_complete(&self) -> bool {
        self.pending.len() == 0
    }
}

/// What is left of the limits on completing one block that a peer split across responses.
struct SplitBlock {
    /// Continuation requests that can still be sent for the block.
    continuations_left: usize,
    /// The block's body, once a peer has sent it.
    body: Option<BlockBody>,
}

impl Default for SplitBlock {
    fn default() -> Self {
        Self {
            continuations_left: MAX_RECEIPTS_CONTINUATIONS,
            body: None,
        }
    }
}

/// The blocks that peers have split across responses, by hash.
type SplitBlocks = HashMap<H256, SplitBlock>;

/// Where the rest of a block's receipts split across eth/70 responses comes from.
trait ReceiptsContinuationSource {
    /// Requests the body of the given block, returning it only if it matches the header.
    async fn block_body(&mut self, block: &BlockHeader) -> Option<BlockBody>;

    /// Requests the receipts of the block with the given hash from `first_index` on,
    /// returning the matching response or `None` if the peer did not answer it.
    async fn request_from(&mut self, block_hash: H256, first_index: u64) -> Option<Receipts70>;
}

/// Asks the peer that split a block's receipts for the rest of them, and any peer for the
/// block's body.
struct PeerReceiptsSource<'a> {
    connection: &'a mut PeerConnection,
    peers: &'a mut PeerHandler,
}

impl ReceiptsContinuationSource for PeerReceiptsSource<'_> {
    async fn block_body(&mut self, block: &BlockHeader) -> Option<BlockBody> {
        self.peers
            .request_block_bodies(std::slice::from_ref(block))
            .await
            .inspect_err(
                |error| debug!(%error, "Failed to request the body of a block with split receipts"),
            )
            .ok()
            .flatten()?
            .pop()
    }

    async fn request_from(&mut self, block_hash: H256, first_index: u64) -> Option<Receipts70> {
        let request_id = rand::random();
        let request = RLPxMessage::GetReceipts70(GetReceipts70::new(
            request_id,
            first_index,
            vec![block_hash],
        ));
        match self
            .connection
            .outgoing_request(request, PEER_REPLY_TIMEOUT)
            .await
        {
            Ok(RLPxMessage::Receipts70(msg)) if msg.id == request_id => Some(msg),
            _ => None,
        }
    }
}

/// Turns an eth/70 `Receipts` response into the receipt lists of whole blocks,
/// aligned with the leading `block_headers`.
///
/// A last list cut with `lastBlockIncomplete` holds only part of that block's
/// receipts, so its root can't be checked yet: the rest is requested from `source`.
/// If that fails, the list is dropped and the response is treated as a shorter
/// prefix. The caller already handles short prefixes, so every stored block stays
/// root-verified.
///
/// Returns `None` if the response breaks the protocol, with more lists than blocks
/// requested or with no list to be incomplete. Either is caught before the rest of
/// any block is requested.
///
/// `split_blocks` keeps the limits of [`complete_block_receipts`] for each block, over all
/// the responses that split it.
async fn eth70_block_receipts(
    response: Receipts70,
    block_headers: &[BlockHeader],
    split_blocks: &mut SplitBlocks,
    source: &mut impl ReceiptsContinuationSource,
) -> Option<Vec<Vec<Receipt>>> {
    let mut receipts = response.receipts;
    if receipts.len() > block_headers.len()
        || (response.last_block_incomplete && receipts.is_empty())
    {
        return None;
    }
    if response.last_block_incomplete {
        let block = receipts
            .len()
            .checked_sub(1)
            .and_then(|last| block_headers.get(last));
        let completed = match (block, receipts.last_mut()) {
            (Some(block), Some(partial)) => {
                let limits = split_blocks.entry(block.hash()).or_default();
                complete_block_receipts(partial, block, limits, source).await
            }
            _ => false,
        };
        if !completed {
            receipts.pop();
        }
    }
    Some(receipts)
}

/// Completes the receipts of a block whose response was cut with
/// `lastBlockIncomplete` (EIP-7975), by requesting the rest from the first
/// missing index until there is one for each transaction of the block.
///
/// Returns `false` if the block's body can't be fetched, or if the peer ends the list or a
/// response before the block (it may not have the receipts), answers with more than that
/// block, stops making progress, or sends receipts, or bytes of them, that the block's gas
/// used (see [`ReceiptsBudget`]) or its transactions (see [`TransactionChecks`]) don't
/// allow. Each part is checked before it joins the list, so the list never outgrows them.
///
/// `limits` comes from the earlier attempts at this block, with any peer: a block is never
/// continued more than [`MAX_RECEIPTS_CONTINUATIONS`] times over all of them.
async fn complete_block_receipts(
    receipts: &mut Vec<Receipt>,
    block: &BlockHeader,
    limits: &mut SplitBlock,
    source: &mut impl ReceiptsContinuationSource,
) -> bool {
    let mut budget = ReceiptsBudget::new(block.gas_used);
    if !budget.spend(receipts) || limits.continuations_left == 0 {
        return false;
    }
    if limits.body.is_none() {
        limits.body = source.block_body(block).await;
    }
    let Some(body) = &limits.body else {
        return false;
    };
    let mut checks = TransactionChecks::new(&body.transactions);
    if !checks.accept(receipts) {
        return false;
    }
    let block_hash = block.hash();
    while !checks.is_complete() {
        let Some(continuations_left) = limits.continuations_left.checked_sub(1) else {
            return false;
        };
        limits.continuations_left = continuations_left;
        let Ok(first_missing) = u64::try_from(receipts.len()) else {
            return false;
        };
        let Some(response) = source.request_from(block_hash, first_missing).await else {
            return false;
        };
        let mut lists = response.receipts.into_iter();
        let (Some(rest), None) = (lists.next(), lists.next()) else {
            return false;
        };
        if response.last_block_incomplete && rest.is_empty() {
            return false;
        }
        if !budget.spend(&rest) || !checks.accept(&rest) {
            return false;
        }
        receipts.extend(rest);
        if !response.last_block_incomplete {
            break;
        }
    }
    checks.is_complete()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_dispute_does_not_end_the_cooldown_for_wrong_headers() {
        let now = Instant::now();
        let mut backoff = HeaderPeerBackoff::new(now);
        backoff.record_wrong_headers(now, DISPUTED_HEADERS_COOLDOWN);
        backoff.forgive(now);
        assert!(!backoff.is_cooling_down(now));

        backoff.record_wrong_headers(now, WRONG_HEADERS_COOLDOWN);
        let until = now + WRONG_HEADERS_COOLDOWN;
        let end = until - Duration::from_secs(1);
        for at in [now, end] {
            backoff.record_wrong_headers(at, DISPUTED_HEADERS_COOLDOWN);
            backoff.forgive(at);
            assert_eq!(backoff.cooldown_until, until);
            backoff.record_empty_chunk(backoff.generation, at);
            backoff.record_success_chunk(backoff.generation, at);
            assert_eq!(backoff.cooldown_until, until);
        }
        assert!(!backoff.is_cooling_down(until));
    }

    #[test]
    fn header_requests_follow_the_speed_of_a_peer() {
        let room = |load: &HeaderPeerLoad| {
            let mut load = HeaderPeerLoad {
                inflight: 0,
                answer_time: load.answer_time,
            };
            while !load.is_full() {
                load.started();
            }
            load.inflight
        };
        let mut load = HeaderPeerLoad::default();
        assert_eq!(room(&load), 4);
        load.answered(Duration::from_millis(100));
        assert_eq!(room(&load), 64);
        for expected in [16, 8] {
            load.answered(Duration::from_millis(2_500));
            assert_eq!(room(&load), expected);
        }
        for _ in 0..20 {
            load.answered(Duration::from_secs(8));
        }
        assert_eq!(room(&load), 4);
    }

    #[test]
    fn header_downloads_share_the_load_of_a_peer() {
        let peer = H256::repeat_byte(1);
        let loads = HeaderLoads::default();
        let inflight =
            |loads: &HeaderLoads| loads.with(|all| (all.inflight, all.peers[&peer].inflight));
        // However many batches ask at once, the peer gets no more than it may.
        let ask = |threads: usize| -> Vec<_> {
            let together = std::sync::Barrier::new(threads);
            std::thread::scope(|scope| {
                let asking: Vec<_> = (0..threads)
                    .map(|_| {
                        scope.spawn(|| {
                            together.wait();
                            loads.clone().try_start(peer)
                        })
                    })
                    .collect();
                asking
                    .into_iter()
                    .filter_map(|t| t.join().unwrap())
                    .collect()
            })
        };
        let mut requests = ask(32);
        assert_eq!((requests.len(), inflight(&loads)), (4, (4, 4)));
        let now = Instant::now();
        assert_eq!(loads.unavailable(now).peers, [peer]);
        // A request that ends without an answer, or that nobody waits for, does not count any more.
        requests.pop();
        assert!(loads.unavailable(now).peers.is_empty());
        loads.answered(peer, Duration::from_millis(100), 0);
        requests.extend(ask(100));
        assert_eq!(inflight(&loads), (64, 64));
        // Failures of requests that were on their way together count once, for all batches.
        assert!(loads.failed(peer, 0));
        assert!(!loads.clone().failed(peer, 0));
        drop(requests);
        // It was selected before that, but does not get another request now.
        assert!(loads.try_start(peer).is_none());
        assert_eq!(inflight(&loads), (0, 0));
        let unavailable = loads.unavailable(Instant::now());
        assert_eq!(
            (unavailable.peers, unavailable.at_limit),
            (vec![peer], false)
        );
        assert!(unavailable.next_cooldown_ready.is_some());

        // All peers together.
        let requests: Vec<_> = (0..2_000)
            .filter_map(|i| loads.try_start(H256::from_low_u64_be(i)))
            .collect();
        assert_eq!(requests.len(), HeaderLoads::MAX_INFLIGHT_CHUNKS);
        assert!(loads.unavailable(Instant::now()).at_limit);
    }
    use crate::{
        network::P2PContext,
        peer_table::PeerTableServer,
        rlpx::connection::server::{ConnectionId, tx_announcement_tests::session},
        types::{NetworkConfig, Node},
        utils::public_key_from_signing_key,
    };
    use ethrex_blockchain::Blockchain;
    use ethrex_common::{
        types::{EIP1559Transaction, Log, TxType, compute_transactions_root},
        utils::keccak,
    };
    use ethrex_storage::{EngineType, Store};
    use secp256k1::SecretKey;
    use std::{net::Ipv4Addr, sync::Mutex};
    use tokio::sync::Semaphore;
    use tokio_util::task::TaskTracker;

    fn chain(parent: H256, first_number: u64, len: usize, extra_data: u8) -> Vec<BlockHeader> {
        let mut parent_hash = parent;
        (0..len)
            .map(|i| {
                let header = BlockHeader {
                    number: first_number + i as u64,
                    parent_hash,
                    extra_data: vec![extra_data].into(),
                    ..Default::default()
                };
                parent_hash = header.hash();
                header
            })
            .collect()
    }

    /// An answer walking back from the head SHALL yield the header `distance` below it, and
    /// only when it is the full chain from the head down to that header.
    #[test]
    fn header_behind_takes_the_ancestor_below_the_head() {
        let mut answer = chain(H256::zero(), 1000, 26, 0);
        answer.reverse();
        let head = answer[0].hash();
        let below = answer[25].clone();

        assert_eq!(header_behind(&answer, head, 25), Some(below));
        // The peer started from another block.
        assert_eq!(header_behind(&answer, H256::repeat_byte(1), 25), None);
        // The peer stopped short of the pivot.
        assert_eq!(header_behind(&answer[..25], head, 25), None);
        // A header in the middle is not on the head's chain.
        let mut broken = answer.clone();
        broken[10] = chain(H256::repeat_byte(2), 990, 1, 1).remove(0);
        assert_eq!(header_behind(&broken, head, 25), None);
    }

    /// Every way in which one chunk, a run of them, or the last ones can be of another chain.
    #[test]
    fn a_chain_is_picked_from_what_peers_sent() {
        let ours = chain(H256::zero(), 1, 40, 0);
        let slot = |versions: &[(u8, &[BlockHeader])]| {
            let sent = |(peer, headers): &(u8, &[BlockHeader])| {
                (H256::repeat_byte(*peer), headers.to_vec())
            };
            let mut versions = versions.iter().map(sent);
            let (peer, headers) = versions.next().unwrap();
            let mut slot = HeaderSlot::new(peer, headers);
            for (peer, headers) in versions {
                slot.add(peer, headers);
            }
            slot
        };
        let part = |index: usize| &ours[index * 10..(index + 1) * 10];
        let end = ours[39].hash();
        let honest: Vec<_> = (0..4).map(|index| slot(&[(1, part(index))])).collect();
        let pick = |slots: &[HeaderSlot], end| pick_chain(slots, Some(H256::zero()), end);
        assert_eq!(pick(&honest, Some(end)), Ok(vec![0; 4]));
        assert_eq!(pick(&honest, None), Ok(vec![0; 4]));
        assert_eq!(pick(&honest, Some(H256::repeat_byte(9))), Err(vec![0; 4]));
        assert_eq!(pick_chain(&honest, Some(end), None), Err(vec![]));
        assert_eq!(pick_chain(&honest[1..], None, None), Ok(vec![0; 3]));

        // Two chunks on top of the first one: only the one after them shows it.
        let fork = chain(ours[9].hash(), 11, 20, 7);
        let wrong = |honest_too: usize| {
            let mut slots: Vec<_> = (0..4).map(|index| slot(&[(1, part(index))])).collect();
            for (index, headers) in [(1, &fork[..10]), (2, &fork[10..])] {
                slots[index] = if index > 2 - honest_too {
                    slot(&[(2, headers), (1, part(index))])
                } else {
                    slot(&[(2, headers)])
                };
            }
            pick(&slots, Some(end))
        };
        assert_eq!(wrong(0), Err(vec![0; 3]));
        // The real one of the second is not a child of the wrong first one.
        assert!(wrong(1).is_err());
        assert_eq!(wrong(2), Ok(vec![0, 1, 1, 0]));

        // Two peers have to agree on the last one, and more than on any other. Each has one vote.
        let mut last = slot(&[(2, &fork[10..])]);
        let add = |last: &mut HeaderSlot, peer, headers: &[BlockHeader]| {
            last.add(H256::repeat_byte(peer), headers.to_vec());
            last.agreed_tip()
        };
        assert_eq!(last.agreed_tip(), None);
        assert_eq!(add(&mut last, 1, part(2)), None);
        assert_eq!(add(&mut last, 1, part(2)), None);
        assert_eq!(add(&mut last, 2, part(2)), None);
        assert_eq!(add(&mut last, 3, part(2)), Some(ours[29].hash()));
        assert_eq!(add(&mut last, 4, &fork[10..]), None);
        assert_eq!(last.versions.len(), 2);

        // One wrong answer says nothing against the parent, and neither do two that are outvoted.
        let mut after = slot(&[(1, &fork[10..])]);
        let real = ours[19].hash();
        assert!(!after.refutes(real));
        after.add(H256::repeat_byte(2), fork[10..].to_vec());
        assert!(after.refutes(real));
        assert!(!after.refutes(fork[9].hash()));
        for peer in 3..5 {
            after.add(H256::repeat_byte(peer), part(2).to_vec());
        }
        assert!(!after.refutes(real));

        // Split where an answer ended, between the common part and the rest.
        let mut mixed = part(1)[..4].to_vec();
        mixed.extend(chain(mixed[3].hash(), 15, 6, 8));
        let mut first = slot(&[(1, part(1)), (2, &mixed)]);
        let rest = first.split_off(4);
        assert_eq!((first.first(), first.end()), (11, 15));
        assert_eq!((rest.first(), rest.end()), (15, 21));
        assert_eq!((first.versions.len(), rest.versions.len()), (1, 2));
        assert_eq!(first.agreed_tip(), Some(ours[13].hash()));

        // Peers that send ever new versions do not push out one that several have sent.
        for peer in 10..40 {
            last.add(H256::repeat_byte(peer), chain(H256::zero(), 21, 10, peer));
        }
        assert_eq!(last.versions.len(), HeaderSlot::MAX_VERSIONS);
        assert!(last.versions.iter().any(|v| v.tip() == ours[29].hash()));
    }

    fn bal(balance: u64) -> BlockAccessList {
        use ethrex_common::types::block_access_list::{AccountChanges, BalanceChange};
        BlockAccessList::from_accounts(vec![
            AccountChanges::new(ethrex_common::Address::repeat_byte(1)).with_balance_changes(vec![
                BalanceChange::new(1, ethrex_common::U256::from(balance)),
            ]),
        ])
    }

    fn header_committing_to(bal: &BlockAccessList) -> BlockHeader {
        BlockHeader {
            block_access_list_hash: Some(bal.compute_hash(&NativeCrypto)),
            ..Default::default()
        }
    }

    /// Lists that match their headers SHALL be kept, as SHALL the entries a peer marked
    /// unavailable and a response shorter than the request.
    #[test]
    fn matching_block_access_lists_are_kept() {
        let headers = [header_committing_to(&bal(1)), header_committing_to(&bal(2))];
        let mut response = vec![Some(bal(1)), None];
        assert!(!drop_mismatched_block_access_lists(&mut response, &headers));
        assert_eq!(response, vec![Some(bal(1)), None]);

        let mut prefix = vec![Some(bal(1))];
        assert!(!drop_mismatched_block_access_lists(&mut prefix, &headers));
        assert_eq!(prefix, vec![Some(bal(1))]);
    }

    /// A list that does not match the header at its position SHALL be dropped, whether its
    /// content was altered, it belongs to another requested block, or the header predates
    /// block access lists. The matching ones around it SHALL be kept.
    #[test]
    fn mismatched_block_access_lists_are_dropped() {
        let pre_amsterdam = BlockHeader::default();
        let headers = [
            header_committing_to(&bal(1)),
            header_committing_to(&bal(2)),
            header_committing_to(&bal(3)),
            header_committing_to(&bal(4)),
            pre_amsterdam,
        ];
        let mut response = vec![
            Some(bal(1)),
            Some(bal(20)),
            Some(bal(4)),
            Some(bal(3)),
            Some(bal(5)),
        ];
        assert!(drop_mismatched_block_access_lists(&mut response, &headers));
        assert_eq!(response, vec![Some(bal(1)), None, None, None, None]);
    }

    #[test]
    fn non_canonical_block_access_lists_are_dropped() {
        use ethrex_common::types::block_access_list::AccountChanges;

        let unsorted_accounts = BlockAccessList::from_accounts(vec![
            AccountChanges::new(ethrex_common::Address::repeat_byte(2)),
            AccountChanges::new(ethrex_common::Address::repeat_byte(1)),
        ]);
        let mut account = AccountChanges::new(ethrex_common::Address::repeat_byte(1));
        account.add_storage_read(ethrex_common::U256::one());
        account.add_storage_read(ethrex_common::U256::zero());
        let unsorted_reads = BlockAccessList::from_accounts(vec![account]);

        for bal in [unsorted_accounts, unsorted_reads] {
            let headers = [header_committing_to(&bal)];
            let mut response = vec![Some(bal)];
            assert!(drop_mismatched_block_access_lists(&mut response, &headers));
            assert_eq!(response, vec![None]);
        }
    }

    #[test]
    fn header_peer_backoff_handles_mixed_order_sibling_completions() {
        let t0 = Instant::now();
        let mut backoff = HeaderPeerBackoff::new(t0);

        // Three sibling chunks dispatched at generation 0:
        // 1. First chunk fails -> advances generation to 1, sets 5s cooldown, penalizes once.
        assert!(backoff.record_empty_chunk(0, t0));
        assert_eq!(backoff.generation, 1);
        assert_eq!(backoff.failures, 1);
        assert!(backoff.is_cooling_down(t0 + Duration::from_secs(4)));

        // 2. Second sibling (gen 0) succeeds while gen-1 cooldown is active -> MUST NOT erase
        //    the newer generation's cooldown or reset generation back to 0!
        backoff.record_success_chunk(0, t0 + Duration::from_secs(1));
        assert_eq!(backoff.generation, 1);
        assert_eq!(backoff.failures, 1);
        assert!(backoff.is_cooling_down(t0 + Duration::from_secs(4)));

        // 3. Delayed third sibling (gen 0) fails -> MUST NOT double-penalize!
        assert!(!backoff.record_empty_chunk(0, t0 + Duration::from_secs(6)));
        assert_eq!(backoff.generation, 1);
        assert_eq!(backoff.failures, 1);

        // 4. After cooldown expires, a fresh gen-1 dispatch fails -> escalates to 15s (gen 2).
        let t1 = t0 + Duration::from_secs(6);
        assert!(backoff.record_empty_chunk(1, t1));
        assert_eq!(backoff.generation, 2);
        assert_eq!(backoff.failures, 2);
        assert!(backoff.is_cooling_down(t1 + Duration::from_secs(14)));

        // 5. After gen-2 cooldown expires, a fresh gen-2 dispatch succeeds -> clears failures
        //    and cooldown while keeping monotonic generation 2 so stale gen-0/1 replies stay inert.
        let t2 = t1 + Duration::from_secs(16);
        backoff.record_success_chunk(2, t2);
        assert_eq!(backoff.generation, 2);
        assert_eq!(backoff.failures, 0);
        assert!(!backoff.is_cooling_down(t2));
        assert!(!backoff.record_empty_chunk(1, t2));
        assert_eq!(backoff.failures, 0);
    }

    /// The body of a block with `count` transactions of the given gas limit.
    fn body(count: usize, gas_limit: u64) -> BlockBody {
        let transaction = Transaction::EIP1559Transaction(EIP1559Transaction {
            gas_limit,
            ..Default::default()
        });
        BlockBody {
            transactions: vec![transaction; count],
            ..Default::default()
        }
    }

    /// Serves the continuation requests of one block from a fixed list of
    /// responses, recording the block hash and first index of each request.
    struct ScriptedReceipts {
        /// The block's body, if any peer has it, and the times it was requested.
        body: Option<BlockBody>,
        body_requests: usize,
        responses: VecDeque<Receipts70>,
        requests: Vec<(H256, u64)>,
    }

    impl ReceiptsContinuationSource for ScriptedReceipts {
        async fn block_body(&mut self, _: &BlockHeader) -> Option<BlockBody> {
            self.body_requests += 1;
            self.body.clone()
        }

        async fn request_from(&mut self, block_hash: H256, first_index: u64) -> Option<Receipts70> {
            self.requests.push((block_hash, first_index));
            self.responses.pop_front()
        }
    }

    /// A source for a block with `transactions` of ample gas limit.
    fn scripted(
        transactions: usize,
        responses: Vec<(bool, Vec<Vec<Receipt>>)>,
    ) -> ScriptedReceipts {
        ScriptedReceipts {
            body: Some(body(transactions, AMPLE_GAS)),
            body_requests: 0,
            responses: responses
                .into_iter()
                .map(|(incomplete, receipts)| Receipts70::new(0, incomplete, receipts))
                .collect(),
            requests: Vec::new(),
        }
    }

    fn receipts(gas: std::ops::Range<u64>) -> Vec<Receipt> {
        gas.map(|gas| Receipt::new(Default::default(), true, gas, Vec::new()))
            .collect()
    }

    /// A receipt with one log carrying `data_len` bytes of data.
    fn receipt_with_log_data(data_len: u64) -> Receipt {
        let log = Log {
            address: Default::default(),
            topics: Vec::new(),
            data: vec![0; data_len as usize].into(),
        };
        Receipt::new(Default::default(), true, 0, vec![log])
    }

    /// The header of block `number`, which used `gas_used` gas.
    fn block(number: u64, gas_used: u64) -> BlockHeader {
        BlockHeader {
            number,
            gas_used,
            ..Default::default()
        }
    }

    /// Gas used by a block with room for every receipt in these tests, and gas limit of a
    /// transaction with room for any of them.
    const AMPLE_GAS: u64 = 30_000_000;

    /// [`complete_block_receipts`] at the first attempt at the block.
    async fn complete(
        receipts: &mut Vec<Receipt>,
        block: &BlockHeader,
        source: &mut impl ReceiptsContinuationSource,
    ) -> bool {
        complete_block_receipts(receipts, block, &mut SplitBlock::default(), source).await
    }

    /// The rest of a split block SHALL be requested from its first missing index
    /// until there is a receipt for each transaction.
    #[tokio::test]
    async fn split_block_receipts_are_completed_from_the_first_missing_index() {
        let block = block(1, AMPLE_GAS);
        let mut partial = receipts(0..2);
        let mut source = scripted(
            6,
            vec![(true, vec![receipts(2..5)]), (false, vec![receipts(5..6)])],
        );
        assert!(complete(&mut partial, &block, &mut source).await);
        assert_eq!(source.body_requests, 1);
        assert_eq!(partial, receipts(0..6));
        assert_eq!(source.requests, vec![(block.hash(), 2), (block.hash(), 5)]);
    }

    /// A peer that ends its continuation response before the block, marks the list complete
    /// before it is, answers with another block too, or stops making progress leaves the block
    /// incomplete.
    #[tokio::test]
    async fn split_block_receipts_stay_incomplete_without_progress() {
        for responses in [
            vec![],
            vec![(false, vec![])],
            vec![(false, vec![receipts(2..3)])],
            vec![(false, vec![receipts(2..3), receipts(0..1)])],
            vec![(true, vec![vec![]])],
            vec![(true, vec![receipts(2..3)]); MAX_RECEIPTS_CONTINUATIONS],
        ] {
            let mut partial = receipts(0..2);
            let mut source = scripted(100, responses);
            assert!(!complete(&mut partial, &block(1, AMPLE_GAS), &mut source).await);
        }
    }

    /// Each receipt of a split block SHALL be checked against its transaction, as EIP-7975
    /// asks: a receipt per transaction, of no more bytes than an eighth of its gas limit, for
    /// no more gas than that limit. A part that fails is not kept, and nothing is requested
    /// after it.
    #[tokio::test]
    async fn split_block_receipts_are_checked_against_the_transactions() {
        /// Gas limit of each transaction, and the most bytes its receipt may take.
        const GAS_LIMIT: u64 = 80_000;
        const MAX_BYTES: usize = 10_000;
        let with_gas = |cumulative_gas_used: &[u64]| -> Vec<Receipt> {
            cumulative_gas_used
                .iter()
                .map(|&gas| Receipt::new(Default::default(), true, gas, Vec::new()))
                .collect()
        };
        let of_length = |length: usize| {
            let mut receipt = receipt_with_log_data(length as u64);
            receipt.logs[0].data = vec![0; 2 * length - receipt.length()].into();
            assert_eq!(receipt.length(), length);
            receipt
        };
        let block = block(1, AMPLE_GAS);

        // The parts that the list of a block with four transactions comes in, how many of them
        // are kept, and how many are requested after the first.
        for (case, parts, kept, requests) in [
            (
                "every transaction at its gas limit",
                vec![
                    with_gas(&[GAS_LIMIT, 2 * GAS_LIMIT]),
                    with_gas(&[3 * GAS_LIMIT, 4 * GAS_LIMIT]),
                ],
                2,
                1,
            ),
            (
                "a receipt at the size limit",
                vec![with_gas(&[0, 0, 0]), vec![of_length(MAX_BYTES)]],
                2,
                1,
            ),
            (
                "more receipts than transactions at once",
                vec![with_gas(&[1, 2, 3, 4, 5]), with_gas(&[6])],
                1,
                0,
            ),
            (
                "more receipts than transactions in the end",
                vec![with_gas(&[1, 2]), with_gas(&[3]), with_gas(&[4, 5])],
                2,
                2,
            ),
            (
                "gas over the limit of the first transaction",
                vec![with_gas(&[GAS_LIMIT + 1]), with_gas(&[GAS_LIMIT + 2])],
                1,
                0,
            ),
            (
                "gas over the limit of a later transaction",
                vec![with_gas(&[1]), with_gas(&[2, GAS_LIMIT + 3])],
                1,
                1,
            ),
            (
                "cumulative gas that goes down",
                vec![with_gas(&[10, 20]), with_gas(&[19, 30])],
                1,
                1,
            ),
            (
                "a first receipt over the size limit",
                vec![vec![of_length(MAX_BYTES + 1)], with_gas(&[1])],
                1,
                0,
            ),
            (
                "a later receipt over the size limit",
                vec![with_gas(&[0]), vec![of_length(MAX_BYTES + 1)]],
                1,
                1,
            ),
        ] {
            let kept = parts[..kept].concat();
            let mut partial = parts[0].clone();
            let rest = parts[1..].iter().map(|part| (true, vec![part.clone()]));
            let mut source = scripted(4, rest.collect());
            source.body = Some(body(4, GAS_LIMIT));

            let completed = complete(&mut partial, &block, &mut source).await;
            assert_eq!(completed, kept.len() == 4, "{case}");
            assert_eq!(partial, kept, "{case}");
            assert_eq!(source.requests.len(), requests, "{case}");
        }
    }

    /// The rest of a split block is not requested until its body is known, and the body is
    /// requested once for all the attempts at the block.
    #[tokio::test]
    async fn split_block_receipts_wait_for_the_body() {
        let blocks = [block(1, AMPLE_GAS)];
        let mut split_blocks = SplitBlocks::default();
        let split = || Receipts70::new(0, true, vec![receipts(0..2)]);

        let mut no_body = scripted(3, vec![(false, vec![receipts(2..3)])]);
        no_body.body = None;
        let result = eth70_block_receipts(split(), &blocks, &mut split_blocks, &mut no_body).await;
        assert_eq!(result, Some(Vec::new()));
        assert_eq!((no_body.body_requests, no_body.requests.len()), (1, 0));

        // This peer sends the body, and then only part of the receipts.
        let mut first = scripted(3, vec![]);
        let result = eth70_block_receipts(split(), &blocks, &mut split_blocks, &mut first).await;
        assert_eq!(result, Some(Vec::new()));
        assert_eq!((first.body_requests, first.requests.len()), (1, 1));

        let mut second = scripted(3, vec![(false, vec![receipts(2..3)])]);
        let result = eth70_block_receipts(split(), &blocks, &mut split_blocks, &mut second).await;
        assert_eq!(result, Some(vec![receipts(0..3)]));
        assert_eq!((second.body_requests, second.requests.len()), (0, 1));
    }

    /// Answers every continuation request, without end, with a response that is always
    /// marked incomplete and adds `receipts_per_response` receipts.
    struct EndlessReceipts {
        receipts_per_response: u64,
        requests: usize,
    }

    impl ReceiptsContinuationSource for EndlessReceipts {
        async fn block_body(&mut self, _: &BlockHeader) -> Option<BlockBody> {
            Some(body(5_000, AMPLE_GAS))
        }

        async fn request_from(&mut self, _: H256, first_index: u64) -> Option<Receipts70> {
            self.requests += 1;
            let part = receipts(first_index..first_index + self.receipts_per_response);
            Some(Receipts70::new(0, true, vec![part]))
        }
    }

    /// A peer that marks every response incomplete is asked a bounded number of times:
    /// once if it adds nothing, up to the limit if it adds one receipt at a time, and until
    /// the gas used of the block is spent if it adds more. Only its split block is dropped.
    #[tokio::test]
    async fn endless_incomplete_receipts_end_the_continuation() {
        // The split block has room for 40 receipts, one of which the first response holds.
        let blocks = [block(1, AMPLE_GAS), block(2, 40 * MIN_TX_GAS)];
        for (receipts_per_response, requests) in [
            (0, 1),
            (1, MAX_RECEIPTS_CONTINUATIONS),
            // The third part ends at 31 receipts, and the fourth would end at 41.
            (10, 4),
            (1_000, 1),
        ] {
            let mut source = EndlessReceipts {
                receipts_per_response,
                requests: 0,
            };
            let response = Receipts70::new(0, true, vec![receipts(0..3), receipts(0..1)]);
            assert_eq!(
                eth70_block_receipts(response, &blocks, &mut Default::default(), &mut source).await,
                Some(vec![receipts(0..3)]),
                "{receipts_per_response} receipts per response"
            );
            assert_eq!(
                source.requests, requests,
                "{receipts_per_response} receipts per response"
            );
        }

        // With the split block first and nothing in it, the response is left empty.
        let mut source = EndlessReceipts {
            receipts_per_response: 0,
            requests: 0,
        };
        let response = Receipts70::new(0, true, vec![Vec::new()]);
        assert_eq!(
            eth70_block_receipts(response, &blocks, &mut Default::default(), &mut source).await,
            Some(Vec::new())
        );
        assert_eq!(source.requests, 1);
    }

    /// The limit on continuations is for a block over all the attempts at it: one peer after
    /// another that splits it into single receipts gets what the ones before left of it, and a
    /// peer after that none. Another block has a limit of its own.
    #[tokio::test]
    async fn the_continuation_limit_is_shared_by_every_peer_asked_for_a_block() {
        let blocks = [block(1, AMPLE_GAS), block(2, AMPLE_GAS)];
        let mut split_blocks = SplitBlocks::default();

        // Each peer answers four continuations and then no more.
        for requests in [5, 5, 5, 1, 0] {
            let answers = (1..5).map(|index| (true, vec![receipts(index..index + 1)]));
            let mut source = scripted(1_000, answers.collect());
            let split = Receipts70::new(0, true, vec![receipts(0..1)]);
            let result = eth70_block_receipts(split, &blocks, &mut split_blocks, &mut source).await;
            assert_eq!(result, Some(Vec::new()));
            assert_eq!(source.requests.len(), requests);
        }

        let mut source = EndlessReceipts {
            receipts_per_response: 1,
            requests: 0,
        };
        let split = Receipts70::new(0, true, vec![receipts(0..3), receipts(0..1)]);
        let result = eth70_block_receipts(split, &blocks, &mut split_blocks, &mut source).await;
        assert_eq!(result, Some(vec![receipts(0..3)]));
        assert_eq!(source.requests, MAX_RECEIPTS_CONTINUATIONS);
    }

    /// A handler with `peers` eth/70 peers connected, each of which answers what it is asked
    /// with what `answer` returns for it, if anything.
    pub(crate) async fn handler_with_peers(
        peers: u8,
        answer: impl Fn(RLPxMessage) -> Option<RLPxMessage> + Clone + Send + Sync + 'static,
    ) -> PeerHandler {
        handler_with_distinct_peers(peers, move |_, request| answer(request)).await
    }

    /// [`handler_with_peers`] whose answers also depend on which peer, by id, is asked.
    async fn handler_with_distinct_peers(
        peers: u8,
        answer: impl Fn(H256, RLPxMessage) -> Option<RLPxMessage> + Clone + Send + Sync + 'static,
    ) -> PeerHandler {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let node = |key: u8| {
            let key = SecretKey::from_slice(&[key; 32]).expect("key");
            let public_key = public_key_from_signing_key(&key);
            Node::new(Ipv4Addr::LOCALHOST.into(), 30303, 30303, public_key)
        };
        let local = node(0xee);
        let table = PeerTableServer::spawn(local.node_id(), 100, store.clone());
        for peer in 1..=peers {
            let (state, mut outbound) = session(70);
            let connection = PeerConnection::start_established_for_test(state);
            let eth70 = Capability::eth(70);
            table
                .new_connected_peer(
                    node(peer),
                    connection.clone(),
                    ConnectionId::next(),
                    vec![eth70.clone()],
                    vec![eth70.clone()],
                    Some(eth70),
                    false,
                )
                .await
                .expect("peer table")
                .expect("a new peer");
            let answer = answer.clone();
            let peer_id = node(peer).node_id();
            tokio::spawn(async move {
                let permits = Arc::new(Semaphore::new(1));
                while let Some(item) = outbound.recv().await {
                    if let Some(response) = answer(peer_id, item.message) {
                        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
                        connection
                            .incoming_message_for_test(response, permit)
                            .expect("a live connection");
                    }
                }
            });
        }
        let context = P2PContext::new(
            local.clone(),
            NetworkConfig::from_node(&local),
            TaskTracker::new(),
            SecretKey::from_slice(&[0xee; 32]).expect("key"),
            table.clone(),
            store.clone(),
            Arc::new(Blockchain::default_with_store(store)),
            "ethrex/split-receipts-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("context");
        PeerHandler::new(table, RLPxInitiator::spawn(context))
    }

    /// The best-scored peers may be stale: they serve old headers but do not know the sync head.
    /// Resolving the head SHALL move on to the other peers, and lower the score of the stale
    /// ones, instead of asking the same top peers until it gives up.
    #[tokio::test]
    async fn sync_head_is_resolved_past_stale_top_scored_peers() {
        const PEERS: u8 = 12;
        let headers = chain(H256::zero(), 1, 10, 0);
        let head = headers.last().unwrap().hash();
        // The first peer asked for the head is stale, and so is every later one but the last.
        let asked: Arc<Mutex<Vec<H256>>> = Arc::default();
        let mut handler = {
            let asked = Arc::clone(&asked);
            handler_with_distinct_peers(PEERS, move |peer_id, request| {
                let RLPxMessage::GetBlockHeaders(request) = request else {
                    return None;
                };
                let block_headers = match request.startblock {
                    HashOrNumber::Hash(_) => {
                        let mut asked = asked.lock().unwrap();
                        asked.push(peer_id);
                        let distinct: HashSet<_> = asked.iter().collect();
                        if distinct.len() == usize::from(PEERS) {
                            vec![headers.last().unwrap().clone()]
                        } else {
                            Vec::new()
                        }
                    }
                    HashOrNumber::Number(start) => headers
                        .iter()
                        .filter(|header| header.number >= start)
                        .take(request.limit as usize)
                        .cloned()
                        .collect(),
                };
                Some(RLPxMessage::BlockHeaders(BlockHeaders {
                    id: request.id,
                    block_headers,
                }))
            })
            .await
        };

        let received = handler
            .request_block_headers(1, head)
            .await
            .expect("no peer table error")
            .expect("the sync head is known to a peer");
        assert_eq!(received.len(), 10);
        assert_eq!(received.last().unwrap().hash(), head);

        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked.len(), usize::from(PEERS), "a peer was asked twice");
        let first_score = handler
            .peer_table
            .get_score(asked[0])
            .await
            .expect("peer table");
        assert!(
            first_score < 0,
            "a stale peer kept its score: {first_score}"
        );
    }

    /// With fewer peers than a call may ask, all SHALL be asked again: a peer that did not know
    /// the sync head may have imported it since.
    #[tokio::test]
    async fn sync_head_resolution_asks_again_when_every_peer_was_tried() {
        let asked = Arc::new(Mutex::new(0));
        let mut handler = {
            let asked = Arc::clone(&asked);
            handler_with_peers(2, move |request| {
                let RLPxMessage::GetBlockHeaders(request) = request else {
                    return None;
                };
                *asked.lock().unwrap() += 1;
                Some(RLPxMessage::BlockHeaders(BlockHeaders {
                    id: request.id,
                    block_headers: Vec::new(),
                }))
            })
            .await
        };
        let received = handler
            .request_block_headers(1, H256::repeat_byte(1))
            .await
            .expect("no peer table error");
        assert!(received.is_none());
        assert_eq!(*asked.lock().unwrap(), 6);
    }

    /// What peers were asked for a block: its receipts from the first on, the rest of its
    /// receipts, and its body.
    #[derive(Clone, Debug, Default, PartialEq)]
    struct Asked {
        receipts: usize,
        continuations: usize,
        bodies: usize,
    }

    /// Requests the receipts of a block of 100 transactions from peers that send
    /// `receipts_per_response` of them at a time. Returns whether the request got them all, and
    /// what the peers were asked.
    async fn request_split_receipts(receipts_per_response: usize) -> (bool, Asked) {
        request_split_receipts_with_ommers(receipts_per_response, &[], &[]).await
    }

    /// [`request_split_receipts`] of a block whose header commits to `ommers`, from peers that
    /// send its body with the ommers `sent`.
    async fn request_split_receipts_with_ommers(
        receipts_per_response: usize,
        ommers: &[BlockHeader],
        sent: &[BlockHeader],
    ) -> (bool, Asked) {
        let body = BlockBody {
            ommers: sent.to_vec(),
            ..body(100, 21_000)
        };
        let all: Vec<Receipt> = (1..=100)
            .map(|number| Receipt::new(TxType::EIP1559, true, number * 21_000, Vec::new()))
            .collect();
        let header = BlockHeader {
            number: 1,
            gas_used: 100 * 21_000,
            ommers_hash: keccak(ommers.to_vec().encode_to_vec()),
            transactions_root: compute_transactions_root(&body.transactions, &NativeCrypto),
            receipts_root: compute_receipts_root(&all, &NativeCrypto),
            ..Default::default()
        };
        let asked = Arc::new(Mutex::new(Asked::default()));
        let mut handler = {
            let (asked, all) = (Arc::clone(&asked), all.clone());
            handler_with_peers(10, move |request| {
                let mut asked = asked.lock().unwrap();
                match request {
                    RLPxMessage::GetBlockBodies(request) => {
                        asked.bodies += 1;
                        let bodies = BlockBodies::new(request.id, vec![body.clone()]);
                        Some(RLPxMessage::BlockBodies(bodies))
                    }
                    RLPxMessage::GetReceipts70(request) => {
                        let first = request.first_block_receipt_index as usize;
                        if first == 0 {
                            asked.receipts += 1;
                        } else {
                            asked.continuations += 1;
                        }
                        let end = all.len().min(first + receipts_per_response);
                        let part = vec![all[first..end].to_vec()];
                        let response = Receipts70::new(request.id, end < all.len(), part);
                        Some(RLPxMessage::Receipts70(response))
                    }
                    _ => None,
                }
            })
            .await
        };
        let received = handler
            .request_receipts(&[header])
            .await
            .expect("no peer table error");
        let asked = asked.lock().unwrap().clone();
        assert!(received.is_none() || received == Some(vec![all]));
        (received.is_some(), asked)
    }

    /// Ten peers, all of which send one receipt at a time: every attempt goes to one of them,
    /// and all the attempts together continue the block no more than the limit.
    #[tokio::test]
    async fn retries_do_not_renew_the_continuation_limit() {
        let (received, asked) = request_split_receipts(1).await;
        assert!(!received);
        let expected = Asked {
            receipts: REQUEST_RETRY_ATTEMPTS as usize,
            continuations: MAX_RECEIPTS_CONTINUATIONS,
            bodies: 1,
        };
        assert_eq!(asked, expected);
    }

    /// A block split into four responses is completed at the first attempt, with its body
    /// requested once, and one that comes whole needs neither.
    #[tokio::test]
    async fn receipts_split_by_a_peer_are_completed() {
        let (received, asked) = request_split_receipts(30).await;
        assert!(received);
        let expected = Asked {
            receipts: 1,
            continuations: 3,
            bodies: 1,
        };
        assert_eq!(asked, expected);

        let (received, asked) = request_split_receipts(100).await;
        assert!(received);
        let expected = Asked {
            receipts: 1,
            ..Default::default()
        };
        assert_eq!(asked, expected);
    }

    /// The receipts of a split block from before the Merge, which has ommers, are completed if the
    /// ommers of its body are those its header commits to. With any others the body is no use, and
    /// the rest of the receipts is not requested.
    #[tokio::test]
    async fn split_receipts_of_a_block_with_ommers_are_completed() {
        let ommer = |number: u64| BlockHeader {
            number,
            difficulty: 131_072.into(),
            ..Default::default()
        };
        let (received, asked) =
            request_split_receipts_with_ommers(30, &[ommer(8), ommer(9)], &[ommer(8), ommer(9)])
                .await;
        assert!(received);
        let expected = Asked {
            receipts: 1,
            continuations: 3,
            bodies: 1,
        };
        assert_eq!(asked, expected);

        for (ommers, sent) in [
            (&[ommer(8), ommer(9)][..], &[][..]),
            (&[ommer(8), ommer(9)], &[ommer(8), ommer(7)]),
            (&[], &[ommer(8)]),
        ] {
            let (received, asked) = request_split_receipts_with_ommers(30, ommers, sent).await;
            assert!(!received);
            assert_eq!(asked.continuations, 0);
            assert!(asked.bodies > 0);
        }
    }

    /// A split block whose first part already holds more receipts, or more bytes of
    /// them, than its gas used allows is left incomplete without asking for the rest.
    #[tokio::test]
    async fn split_block_receipts_over_the_gas_budget_are_not_continued() {
        // Room for two receipts, and for two receipts' worth of bytes
        let gas_used = 2 * MIN_TX_GAS;
        for mut partial in [
            receipts(0..3),
            vec![receipt_with_log_data(gas_used / GAS_PER_RECEIPT_BYTE + 1)],
        ] {
            let mut source = scripted(100, vec![(false, vec![receipts(3..4)])]);
            assert!(!complete(&mut partial, &block(1, gas_used), &mut source).await);
            assert!(source.requests.is_empty());
            assert_eq!(source.body_requests, 0);
        }
    }

    /// A continuation part that would take the block past the receipts, or the bytes
    /// of them, that its gas used allows ends the continuation and is not kept.
    #[tokio::test]
    async fn split_block_receipts_stop_at_a_part_over_the_gas_budget() {
        // Room for four receipts
        let block = block(1, 4 * MIN_TX_GAS);
        let mut partial = receipts(0..2);
        let mut source = scripted(
            100,
            vec![(true, vec![receipts(2..4)]), (false, vec![receipts(4..5)])],
        );
        assert!(!complete(&mut partial, &block, &mut source).await);
        assert_eq!(partial, receipts(0..4));
        assert_eq!(source.requests, vec![(block.hash(), 2), (block.hash(), 4)]);

        // A single receipt with all of the block's bytes, on top of the one already there
        let mut partial = receipts(0..1);
        let mut source = scripted(
            2,
            vec![(
                false,
                vec![vec![receipt_with_log_data(
                    4 * MIN_TX_GAS / GAS_PER_RECEIPT_BYTE,
                )]],
            )],
        );
        assert!(!complete(&mut partial, &block, &mut source).await);
        assert_eq!(partial, receipts(0..1));
    }

    /// An eth/70 response with more lists than blocks requested, or with no list to
    /// be incomplete, breaks the protocol and is rejected before any continuation.
    #[tokio::test]
    async fn eth70_response_breaking_the_protocol_is_rejected() {
        let blocks = [block(1, AMPLE_GAS), block(2, AMPLE_GAS)];
        for (incomplete, lists) in [
            (true, vec![receipts(0..1), receipts(0..1), receipts(0..1)]),
            (false, vec![receipts(0..1), receipts(0..1), receipts(0..1)]),
            (true, vec![]),
        ] {
            let response = Receipts70::new(0, incomplete, lists);
            let mut source = scripted(2, vec![(false, vec![receipts(1..2)])]);
            assert_eq!(
                eth70_block_receipts(response, &blocks, &mut Default::default(), &mut source).await,
                None
            );
            assert!(source.requests.is_empty());
        }
    }

    /// When the split last block of a response is over its gas budget, only that
    /// block is dropped, and the whole blocks before it are kept.
    #[tokio::test]
    async fn eth70_response_keeps_the_blocks_before_a_split_block_over_budget() {
        // The second block has room for two receipts
        let blocks = [block(1, AMPLE_GAS), block(2, 2 * MIN_TX_GAS)];
        let response = Receipts70::new(0, true, vec![receipts(0..3), receipts(0..3)]);
        let mut source = scripted(4, vec![(false, vec![receipts(3..4)])]);
        assert_eq!(
            eth70_block_receipts(response, &blocks, &mut Default::default(), &mut source).await,
            Some(vec![receipts(0..3)])
        );
        assert!(source.requests.is_empty());
    }

    /// The split last block of a response is completed from its first missing index,
    /// up to the exact number of receipts its gas used allows.
    #[tokio::test]
    async fn eth70_response_completes_its_split_last_block() {
        // The second block has room for exactly three receipts
        let blocks = [block(1, AMPLE_GAS), block(2, 3 * MIN_TX_GAS)];
        let response = Receipts70::new(0, true, vec![receipts(0..2), receipts(0..1)]);
        let mut source = scripted(3, vec![(false, vec![receipts(1..3)])]);
        assert_eq!(
            eth70_block_receipts(response, &blocks, &mut Default::default(), &mut source).await,
            Some(vec![receipts(0..2), receipts(0..3)])
        );
        assert_eq!(source.requests, vec![(blocks[1].hash(), 1)]);
    }

    /// The list a peer answers for the block with `hash`, told apart from every other's.
    fn block_access_list_for(hash: &H256) -> Option<BlockAccessList> {
        use ethrex_common::{H160, types::block_access_list::AccountChanges};
        let account = AccountChanges::new(H160::from_slice(&hash.as_bytes()[..20]));
        Some(BlockAccessList::from_accounts(vec![account]))
    }

    /// The answer to a scripted request, or its error.
    type ScriptedAnswer = Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError>;

    /// Peers answering the `n`-th request with `answer(n, hashes it names)`, which may be an
    /// error, keeping the hashes of each request.
    struct ScriptedPeers<F> {
        answer: F,
        sent: Vec<Vec<H256>>,
    }

    impl<F> BlockAccessListRequests for ScriptedPeers<F>
    where
        F: Fn(usize, &[H256]) -> ScriptedAnswer,
    {
        async fn request_block_access_lists_once(
            &mut self,
            request: GetBlockAccessLists,
            block_headers: &[BlockHeader],
        ) -> Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError> {
            let named: Vec<H256> = block_headers.iter().map(BlockHeader::hash).collect();
            assert_eq!(request.block_hashes, named);
            let reply = (self.answer)(self.sent.len(), &request.block_hashes);
            self.sent.push(request.block_hashes);
            reply
        }
    }

    /// Runs a block access list fetch over `headers` whose `n`-th request is answered with
    /// `answer(n, hashes it names)`, and returns its result and the hashes of each request.
    async fn try_fetch_block_access_lists(
        headers: &[BlockHeader],
        answer: impl Fn(usize, &[H256]) -> ScriptedAnswer,
    ) -> (ScriptedAnswer, Vec<Vec<H256>>) {
        let mut peers = ScriptedPeers {
            answer,
            sent: Vec::new(),
        };
        let lists = block_access_lists_in_requests(&mut peers, headers).await;
        (lists, peers.sent)
    }

    /// [`try_fetch_block_access_lists`] with requests that never end in an error.
    async fn fetch_block_access_lists(
        headers: &[BlockHeader],
        answer: impl Fn(usize, &[H256]) -> Option<Vec<Option<BlockAccessList>>>,
    ) -> (Option<Vec<Option<BlockAccessList>>>, Vec<Vec<H256>>) {
        let (lists, sent) =
            try_fetch_block_access_lists(headers, |n, named| Ok(answer(n, named))).await;
        (lists.unwrap(), sent)
    }

    /// More headers than one `BlockAccessLists` answer may carry are asked for in
    /// `GetBlockAccessLists` requests of at most `BLOCK_ACCESS_LIST_LIMIT` hashes, in header
    /// order, and the lists stay aligned with the headers. An answer shorter than its request
    /// ends the fetch after it; a failed request ends it before, with nothing if it is the
    /// first.
    #[tokio::test]
    async fn block_access_lists_are_requested_in_runs_an_answer_can_carry() {
        let headers = chain(H256::zero(), 1, 2 * BLOCK_ACCESS_LIST_LIMIT + 5, 0);
        let hashes: Vec<H256> = headers.iter().map(BlockHeader::hash).collect();
        let lists: Vec<Option<BlockAccessList>> =
            hashes.iter().map(block_access_list_for).collect();
        let full = |hashes: &[H256]| -> Option<Vec<Option<BlockAccessList>>> {
            Some(hashes.iter().map(block_access_list_for).collect())
        };

        let (fetched, sent) = fetch_block_access_lists(&headers, |_, named| full(named)).await;
        assert_eq!(
            sent.iter().map(Vec::len).collect::<Vec<_>>(),
            [BLOCK_ACCESS_LIST_LIMIT, BLOCK_ACCESS_LIST_LIMIT, 5]
        );
        assert_eq!(sent.concat(), hashes);
        assert_eq!(fetched, Some(lists.clone()));

        let (fetched, sent) = fetch_block_access_lists(&headers, |n, named| {
            full(if n == 1 { &named[..10] } else { named })
        })
        .await;
        assert_eq!(sent.len(), 2);
        assert_eq!(
            fetched,
            Some(lists[..BLOCK_ACCESS_LIST_LIMIT + 10].to_vec())
        );

        let (fetched, sent) =
            fetch_block_access_lists(&headers, |n, named| full(named).filter(|_| n == 0)).await;
        assert_eq!(sent.len(), 2);
        assert_eq!(fetched, Some(lists[..BLOCK_ACCESS_LIST_LIMIT].to_vec()));

        let (fetched, sent) = fetch_block_access_lists(&headers, |_, _| None).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(fetched, None);
    }

    /// A recoverable error, here a peer table timeout, on a request after the first ends the
    /// fetch with the lists the earlier requests returned. The same error on the first
    /// request is returned, and so is an error that is not recoverable, here a stopped peer
    /// table, on a later request.
    #[tokio::test]
    async fn block_access_list_fetch_keeps_earlier_lists_after_a_recoverable_error() {
        let headers = chain(H256::zero(), 1, 2 * BLOCK_ACCESS_LIST_LIMIT + 5, 0);
        let lists: Vec<Option<BlockAccessList>> = headers
            .iter()
            .map(|header| block_access_list_for(&header.hash()))
            .collect();
        let full = |hashes: &[H256]| -> Option<Vec<Option<BlockAccessList>>> {
            Some(hashes.iter().map(block_access_list_for).collect())
        };
        let timeout = || PeerHandlerError::PeerTableError(ActorError::RequestTimeout);
        let stopped = || PeerHandlerError::PeerTableError(ActorError::NoProc);
        assert!(timeout().is_recoverable());
        assert!(!stopped().is_recoverable());

        for failing in [1, 2] {
            let (fetched, sent) = try_fetch_block_access_lists(&headers, |n, named| {
                if n == failing {
                    Err(timeout())
                } else {
                    Ok(full(named))
                }
            })
            .await;
            assert_eq!(sent.len(), failing + 1);
            assert_eq!(
                fetched.unwrap(),
                Some(lists[..failing * BLOCK_ACCESS_LIST_LIMIT].to_vec())
            );
        }

        let (fetched, sent) = try_fetch_block_access_lists(&headers, |_, _| Err(timeout())).await;
        assert_eq!(sent.len(), 1);
        assert!(
            matches!(
                fetched,
                Err(PeerHandlerError::PeerTableError(ActorError::RequestTimeout))
            ),
            "{fetched:?}"
        );

        let (fetched, sent) = try_fetch_block_access_lists(&headers, |n, named| {
            if n == 1 {
                Err(stopped())
            } else {
                Ok(full(named))
            }
        })
        .await;
        assert_eq!(sent.len(), 2);
        assert!(
            matches!(
                fetched,
                Err(PeerHandlerError::PeerTableError(ActorError::NoProc))
            ),
            "{fetched:?}"
        );
    }
}
