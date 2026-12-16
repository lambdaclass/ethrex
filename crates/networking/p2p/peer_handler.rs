use crate::rlpx::initiator::RLPxInitiator;
use crate::snap::client::next_response;
use crate::{
    metrics::{CurrentStepValue, METRICS},
    peer_table::{
        PeerData, PeerDiagnostics, PeerTable, PeerTableServerProtocol as _, RequestPermit,
        SelectedPeer, SnapHedgeSelection, SnapPeerSelection,
    },
    rlpx::{
        connection::server::PeerConnection,
        error::PeerConnectionError,
        eth::{
            block_access_lists::{BlockAccessLists, GetBlockAccessLists},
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
        BlockBody, BlockHeader, Receipt, block_access_list::BlockAccessList, compute_receipts_root,
        validate_block_body,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use spawned_concurrency::{error::ActorError, tasks::ActorRef};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant, SystemTime},
};
use tracing::{debug, error, trace, warn};

// Re-export constants from snap::constants for backward compatibility
pub use crate::snap::constants::{
    BAL_RESPONSE_SOFT_CAP_BYTES, HASH_MAX, MAX_BLOCK_BODIES_TO_REQUEST, MAX_HEADER_CHUNK,
    MAX_RESPONSE_BYTES, PEER_REPLY_TIMEOUT, PEER_SELECT_RETRY_ATTEMPTS, RANGE_FILE_CHUNK_SIZE,
    REQUEST_RETRY_ATTEMPTS, SNAP_LIMIT,
};

// Re-export snap client types for backward compatibility
use crate::snap::peer_scheduler::SnapPeerScheduler;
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
            if !block_headers.is_empty() {
                let sync_head_number = block_headers
                    .last()
                    .ok_or(PeerHandlerError::BlockHeaders)?
                    .number;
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
        Ok(self
            .peer_table
            .get_snap_peer(
                capabilities.to_vec(),
                Arc::clone(&self.snap_scheduler),
                Vec::new(),
            )
            .await?)
    }

    /// Select a strictly higher-ranked peer than `primary_peer` to hedge a lingering snap request.
    pub async fn select_snap_hedge_peer(
        &self,
        capabilities: &[Capability],
        primary_peer: H256,
    ) -> Result<Option<SnapHedgeSelection>, PeerHandlerError> {
        Ok(self
            .peer_table
            .get_snap_hedge_peer(
                capabilities.to_vec(),
                Arc::clone(&self.snap_scheduler),
                primary_peer,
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
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    pub async fn request_block_headers(
        &mut self,
        start: u64,
        sync_head: H256,
    ) -> Result<Option<Vec<BlockHeader>>, PeerHandlerError> {
        let start_time = SystemTime::now();
        METRICS
            .current_step
            .set(CurrentStepValue::DownloadingHeaders);

        let mut sync_head_number = 0_u64;

        let sync_head_number_retrieval_start = SystemTime::now();

        debug!("Retrieving sync head block number from peers");

        let mut retries = 1;

        // Ask up to MAX_PEERS_TO_ASK peers per retry (no point asking 40+
        // peers sequentially with a 15s timeout each).
        const MAX_PEERS_TO_ASK: usize = 5;
        const MAX_RETRIES: i32 = 3;

        while sync_head_number == 0 {
            if retries > MAX_RETRIES {
                // sync_head is unknown to our peers
                return Ok(None);
            }
            let peers = self
                .peer_table
                .get_best_n_peers(SUPPORTED_ETH_CAPABILITIES.to_vec(), MAX_PEERS_TO_ASK)
                .await?;

            let selected_peers: Vec<_> = peers.iter().map(|(id, _, _)| *id).collect();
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
        self.request_headers_at_height(start, sync_head, sync_head_number, start_time)
            .await
    }

    /// A hash-checked probe already fixes the height for every historical batch.
    pub(crate) async fn request_headers_at_height(
        &mut self,
        start: u64,
        sync_head: H256,
        resolved_sync_head_number: u64,
        start_time: SystemTime,
    ) -> Result<Option<Vec<BlockHeader>>, PeerHandlerError> {
        let mut ret = Vec::<BlockHeader>::new();
        METRICS
            .sync_head_block
            .store(resolved_sync_head_number, Ordering::Relaxed);
        let sync_head_number =
            resolved_sync_head_number.min(start.saturating_add(MAX_HEADER_CHUNK));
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
        const MAX_HEADERS_PER_REQUEST: u64 = 192;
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

        // channel to send the tasks to the peers
        let (task_sender, mut task_receiver) =
            tokio::sync::mpsc::channel::<(Vec<BlockHeader>, H256, u64, u64)>(1000);

        let mut current_show = 0;

        // 3) create tasks that will request a chunk of headers from a peer

        debug!("Starting to download block headers from peers");

        *METRICS.headers_download_start_time.lock().await = Some(SystemTime::now());

        const MAX_CONSECUTIVE_EMPTY_CHUNKS: usize = 256;
        const MAX_NO_FREE_PEERS_POLLS: usize = 3_000; // ~30s with 10ms sleep
        let mut consecutive_empty_chunks = 0usize;
        let mut no_free_peers_polls = 0usize;
        let mut peers_busy = false;
        let mut inflight_tasks = 0usize;
        // Per-batch exponential cooldown for peers returning empty/failed header chunks so
        // fast-failing pruned or rate-limiting peers cannot spin out `MAX_CONSECUTIVE_EMPTY_CHUNKS`
        // and discard hundreds of thousands of already-downloaded headers.
        let mut peer_cooldowns: HashMap<H256, (u32, Instant)> = HashMap::new();
        while downloaded_count < block_count || !tasks_queue_not_started.is_empty() {
            // Once all ranges are in flight, there is no work for another
            // peer. A partial reply will put its suffix back on the queue.
            if let Some((headers, peer_id, startblock, previous_chunk_limit)) = next_response(
                &mut task_receiver,
                tasks_queue_not_started.is_empty(),
                peers_busy,
            )
            .await
            {
                inflight_tasks = inflight_tasks.saturating_sub(1);
                trace!("We received a download chunk from peer");
                if headers.is_empty() {
                    self.peer_table.record_failure(peer_id)?;
                    let now = Instant::now();
                    let entry = peer_cooldowns.entry(peer_id).or_insert((0, now));
                    entry.0 = entry.0.saturating_add(1);
                    let backoff_secs = match entry.0 {
                        1 => 2,
                        2 => 5,
                        3 => 15,
                        _ => 30,
                    };
                    if let Some(until) = now.checked_add(Duration::from_secs(backoff_secs)) {
                        entry.1 = until;
                    }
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

                    debug!("Failed to download chunk from peer. Downloader {peer_id} freed");

                    // reinsert the task to the queue
                    tasks_queue_not_started.push_back((startblock, previous_chunk_limit));

                    continue; // Retry with the next peer
                }
                peer_cooldowns.remove(&peer_id);
                consecutive_empty_chunks = 0;
                no_free_peers_polls = 0;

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
                ret.extend(headers);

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
            let now = Instant::now();
            peer_cooldowns.retain(|_, (_, until)| *until > now);
            let excluded: Vec<H256> = peer_cooldowns.keys().copied().collect();
            let Some((peer_id, mut connection, permit)) = self
                .peer_table
                .get_best_peer_excluding(SUPPORTED_ETH_CAPABILITIES.to_vec(), excluded)
                .await?
            else {
                if inflight_tasks == 0 {
                    no_free_peers_polls = no_free_peers_polls.saturating_add(1);
                    if no_free_peers_polls >= MAX_NO_FREE_PEERS_POLLS {
                        warn!("Aborting block header download after waiting without free peers");
                        return Ok(None);
                    }
                }
                if !peers_busy {
                    trace!("We are missing peers in request_block_headers");
                }
                peers_busy = true;
                continue;
            };
            no_free_peers_polls = 0;
            peers_busy = false;
            inflight_tasks = inflight_tasks.saturating_add(1);
            tasks_queue_not_started.pop_front();
            let tx = task_sender.clone();
            debug!("Downloader {peer_id} is now busy");

            tokio::spawn(async move {
                trace!(
                    "Sync Log 5: Requesting block headers from peer {peer_id}, chunk_limit: {chunk_limit}"
                );
                let headers = Self::download_chunk_from_peer(
                    peer_id,
                    &mut connection,
                    permit,
                    startblock,
                    chunk_limit,
                )
                .await
                .inspect_err(|err| trace!("Sync Log 6: {peer_id} failed to download chunk: {err}"))
                .unwrap_or_default();

                tx.send((headers, peer_id, startblock, chunk_limit))
                    .await
                    .inspect_err(|err| {
                        error!("Failed to send headers result through channel. Error: {err}")
                    })
            });
        }

        let elapsed = start_time.elapsed().unwrap_or_default();

        debug!(
            "Downloaded all headers ({}) in {} seconds",
            ret.len(),
            format_duration(elapsed)
        );

        // Uniqueness is diagnostic only. Chain and head checks below
        // always run, independent of the tracing level.
        if tracing::enabled!(tracing::Level::DEBUG) {
            let unique = ret.iter().map(|h| h.hash()).collect::<HashSet<_>>().len();
            debug!(
                downloaded = ret.len(),
                unique,
                duplicates = ret.len().saturating_sub(unique),
                "Downloaded block headers"
            );
        }

        ret.sort_by_key(|x| x.number);

        // Chunks are requested by number from different peers. A peer following another
        // chain with the same history (a shadowfork's parent network, a deep reorg) answers
        // with its own headers past the fork point, and each chunk is still internally
        // chained. Keep only the prefix that forms a single chain.
        let dropped = truncate_to_single_chain(&mut ret);
        if dropped > 0 {
            warn!(
                kept = ret.len(),
                dropped, "Downloaded headers do not form a single chain, dropping the tail"
            );
        }
        // Reaching the sync head's height, the batch must end at the sync head itself.
        if let Some(last) = ret.last()
            && last.number == resolved_sync_head_number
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
        Ok(Some(ret))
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
        let response = connection
            .outgoing_request(request, PEER_REPLY_TIMEOUT)
            .await;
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
                if let Err(err) = validate_block_body(&block_headers[idx], body, &NativeCrypto) {
                    mismatch = Some((idx, err));
                    break;
                }
                valid_upto = idx + 1;
            }

            if let Some((idx, err)) = &mismatch {
                // Does this body belong to some later header we asked for? If so the
                // response is compacted, not fabricated.
                let compacted = block_headers[idx + 1..].iter().any(|header| {
                    validate_block_body(header, &block_bodies[*idx], &NativeCrypto).is_ok()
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
    async fn request_receipts_inner(
        &mut self,
        block_headers: &[BlockHeader],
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
                        };
                        let Some(receipts) =
                            eth70_block_receipts(msg, block_headers, &mut source).await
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
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub async fn request_receipts(
        &mut self,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<Vec<Receipt>>>, PeerHandlerError> {
        for _ in 0..REQUEST_RETRY_ATTEMPTS {
            let Some((receipts, peer_id)) = self.request_receipts_inner(block_headers).await?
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

    /// Requests block access lists for the given block headers from a peer that supports eth/71.
    /// Returns a vector of optional BALs (aligned with the leading `block_headers`) or None if:
    /// - There are no available eth/71 peers
    /// - The peer did not respond in time
    /// - The peer returned more entries than were requested
    ///
    /// Every returned BAL matches its header's `block_access_list_hash`, as EIP-8159 requires
    /// of a receiver. A peer that sends one that does not is penalized, and that entry comes
    /// back as `None`.
    pub async fn request_block_access_lists(
        &mut self,
        block_headers: &[BlockHeader],
    ) -> Result<Option<Vec<Option<BlockAccessList>>>, PeerHandlerError> {
        let request_id = rand::random();
        let request = RLPxMessage::GetBlockAccessLists(GetBlockAccessLists {
            id: request_id,
            block_hashes: block_headers.iter().map(|header| header.hash()).collect(),
        });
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

/// Truncates headers sorted old to new to their longest prefix that forms a single chain,
/// returning how many were dropped.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn truncate_to_single_chain(block_headers: &mut Vec<BlockHeader>) -> usize {
    let Some(break_at) = block_headers
        .windows(2)
        .position(|pair| pair[1].parent_hash != pair[0].hash())
    else {
        return 0;
    };
    let dropped = block_headers.len() - break_at - 1;
    block_headers.truncate(break_at + 1);
    dropped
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
/// an eth/70 peer split across responses.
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
/// Receipts are fetched before bodies, so the block's transactions aren't known yet,
/// and the bounds come from its gas used instead.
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

/// Where the rest of a block's receipts split across eth/70 responses comes from.
trait ReceiptsContinuationSource {
    /// Requests the receipts of the block with the given hash from `first_index` on,
    /// returning the matching response or `None` if the peer did not answer it.
    async fn request_from(&mut self, block_hash: H256, first_index: u64) -> Option<Receipts70>;
}

/// Asks the peer that split a block's receipts for the rest of them.
struct PeerReceiptsSource<'a> {
    connection: &'a mut PeerConnection,
}

impl ReceiptsContinuationSource for PeerReceiptsSource<'_> {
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
async fn eth70_block_receipts(
    response: Receipts70,
    block_headers: &[BlockHeader],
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
            (Some(block), Some(partial)) => complete_block_receipts(partial, block, source).await,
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
/// missing index until a response marks the list complete.
///
/// Returns `false` if the peer ends a response before the block (it may not have
/// the receipts), answers with more than that block, stops making progress, or
/// sends more receipts, or more bytes of them, than the block's gas used allows (see
/// [`ReceiptsBudget`]). Each part is checked against that budget before it joins
/// the list, so the list never outgrows it.
async fn complete_block_receipts(
    receipts: &mut Vec<Receipt>,
    block: &BlockHeader,
    source: &mut impl ReceiptsContinuationSource,
) -> bool {
    let mut budget = ReceiptsBudget::new(block.gas_used);
    if !budget.spend(receipts) {
        return false;
    }
    let block_hash = block.hash();
    for _ in 0..MAX_RECEIPTS_CONTINUATIONS {
        let Some(response) = source.request_from(block_hash, receipts.len() as u64).await else {
            return false;
        };
        let mut lists = response.receipts.into_iter();
        let (Some(rest), None) = (lists.next(), lists.next()) else {
            return false;
        };
        if response.last_block_incomplete && rest.is_empty() {
            return false;
        }
        if !budget.spend(&rest) {
            return false;
        }
        receipts.extend(rest);
        if !response.last_block_incomplete {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::Log;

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

    #[test]
    fn single_chain_is_kept() {
        let mut headers = chain(H256::zero(), 10, 5, 0);
        assert_eq!(truncate_to_single_chain(&mut headers), 0);
        assert_eq!(headers.len(), 5);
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

    #[test]
    fn foreign_tail_is_dropped() {
        // Ours: 10..=14. A peer on another chain with the same history served 15..=19,
        // forked off at 12: its 15 does not link to our 14.
        let mut headers = chain(H256::zero(), 10, 5, 0);
        let fork_parent = headers[2].hash();
        let foreign = chain(fork_parent, 13, 7, 1);
        headers.extend(foreign.into_iter().skip(2));
        assert_eq!(truncate_to_single_chain(&mut headers), 5);
        assert_eq!(headers.last().map(|h| h.number), Some(14));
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

    /// Serves the continuation requests of one block from a fixed list of
    /// responses, recording the block hash and first index of each request.
    struct ScriptedReceipts {
        responses: VecDeque<Receipts70>,
        requests: Vec<(H256, u64)>,
    }

    impl ReceiptsContinuationSource for ScriptedReceipts {
        async fn request_from(&mut self, block_hash: H256, first_index: u64) -> Option<Receipts70> {
            self.requests.push((block_hash, first_index));
            self.responses.pop_front()
        }
    }

    fn scripted(responses: Vec<(bool, Vec<Vec<Receipt>>)>) -> ScriptedReceipts {
        ScriptedReceipts {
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

    /// Gas used by a block with room for every receipt in these tests.
    const AMPLE_GAS: u64 = 30_000_000;

    /// The rest of a split block SHALL be requested from its first missing index
    /// until a response marks the list complete.
    #[tokio::test]
    async fn split_block_receipts_are_completed_from_the_first_missing_index() {
        let block = block(1, AMPLE_GAS);
        let mut partial = receipts(0..2);
        let mut source = scripted(vec![
            (true, vec![receipts(2..5)]),
            (false, vec![receipts(5..6)]),
        ]);
        assert!(complete_block_receipts(&mut partial, &block, &mut source).await);
        assert_eq!(partial, receipts(0..6));
        assert_eq!(source.requests, vec![(block.hash(), 2), (block.hash(), 5)]);
    }

    /// A peer that ends its continuation response before the block, answers with
    /// another block too, or stops making progress leaves the block incomplete.
    #[tokio::test]
    async fn split_block_receipts_stay_incomplete_without_progress() {
        for responses in [
            vec![],
            vec![(false, vec![])],
            vec![(false, vec![receipts(2..3), receipts(0..1)])],
            vec![(true, vec![vec![]])],
            vec![(true, vec![receipts(2..3)]); MAX_RECEIPTS_CONTINUATIONS],
        ] {
            let mut partial = receipts(0..2);
            let mut source = scripted(responses);
            assert!(
                !complete_block_receipts(&mut partial, &block(1, AMPLE_GAS), &mut source).await
            );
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
            let mut source = scripted(vec![(false, vec![receipts(3..4)])]);
            assert!(!complete_block_receipts(&mut partial, &block(1, gas_used), &mut source).await);
            assert!(source.requests.is_empty());
        }
    }

    /// A continuation part that would take the block past the receipts, or the bytes
    /// of them, that its gas used allows ends the continuation and is not kept.
    #[tokio::test]
    async fn split_block_receipts_stop_at_a_part_over_the_gas_budget() {
        // Room for four receipts
        let block = block(1, 4 * MIN_TX_GAS);
        let mut partial = receipts(0..2);
        let mut source = scripted(vec![
            (true, vec![receipts(2..4)]),
            (false, vec![receipts(4..5)]),
        ]);
        assert!(!complete_block_receipts(&mut partial, &block, &mut source).await);
        assert_eq!(partial, receipts(0..4));
        assert_eq!(source.requests, vec![(block.hash(), 2), (block.hash(), 4)]);

        // A single receipt with all of the block's bytes, on top of the one already there
        let mut partial = receipts(0..1);
        let mut source = scripted(vec![(
            false,
            vec![vec![receipt_with_log_data(
                4 * MIN_TX_GAS / GAS_PER_RECEIPT_BYTE,
            )]],
        )]);
        assert!(!complete_block_receipts(&mut partial, &block, &mut source).await);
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
            let mut source = scripted(vec![(false, vec![receipts(1..2)])]);
            assert_eq!(
                eth70_block_receipts(response, &blocks, &mut source).await,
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
        let mut source = scripted(vec![(false, vec![receipts(3..4)])]);
        assert_eq!(
            eth70_block_receipts(response, &blocks, &mut source).await,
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
        let mut source = scripted(vec![(false, vec![receipts(1..3)])]);
        assert_eq!(
            eth70_block_receipts(response, &blocks, &mut source).await,
            Some(vec![receipts(0..2), receipts(0..3)])
        );
        assert_eq!(source.requests, vec![(blocks[1].hash(), 1)]);
    }
}
