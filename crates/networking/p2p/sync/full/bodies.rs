//! Full sync's body download: the bodies of consecutive batches of headers, fetched from
//! several peers at once, several batches at a time, and handed back batch by batch in block
//! order. Blocks whose headers commit to an empty body get one without asking anyone.

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use ethrex_common::{
    H256,
    constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH},
    types::{Block, BlockBody, BlockHeader, BlockNumber},
};
use tokio::{task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::peers::{MAX_INFLIGHT_PER_PEER, SyncPeers};
use crate::peer_handler::{BlockBodiesCheck, check_block_bodies};
use crate::snap::constants::MAX_BLOCK_BODIES_TO_REQUEST;
use crate::sync::SyncError;

/// Most body requests in flight at once.
const MAX_BODY_REQUESTS: usize = 32;
/// Batches a [`BodyWindow`] fetches at once while they are light: their requests about fill
/// [`MAX_BODY_REQUESTS`].
const LIGHT_WINDOW_BATCHES: usize = 4;
/// Batches a [`BodyWindow`] fetches at once while one of them is dense: dense blocks are
/// asked for in smaller requests, so two batches already fill [`MAX_BODY_REQUESTS`], and
/// their bodies take the most memory.
const DENSE_WINDOW_BATCHES: usize = 2;
/// Average gas used above which a batch's blocks are asked for in smaller requests, so a
/// reply of dense blocks fits the peer's response size limit.
const DENSE_BLOCK_GAS: u64 = 10_000_000;
/// Bodies asked for in one request when the blocks are dense.
const DENSE_BODIES_PER_REQUEST: usize = 64;
/// How long a peer that answered a body request with nothing is left out.
const EMPTY_PEER_TIMEOUT: Duration = Duration::from_secs(60);
/// Blocks the download moves on before a peer that answered with nothing is asked again
/// anyway: it may have answered for a stretch of history it no longer holds.
const EMPTY_PEER_SPAN: BlockNumber = 100_000;

/// The body `header` commits to when that body is empty: no transactions, no ommers, and no
/// withdrawals (none at all before they existed, an empty list after). `None` when the
/// header commits to anything else.
pub(super) fn empty_body_for(header: &BlockHeader) -> Option<BlockBody> {
    let empty = header.transactions_root == *EMPTY_TRIE_HASH
        && header.ommers_hash == *DEFAULT_OMMERS_HASH
        && header
            .withdrawals_root
            .is_none_or(|root| root == *EMPTY_TRIE_HASH);
    empty.then(|| BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        withdrawals: header.withdrawals_root.map(|_| Vec::new()),
    })
}

/// Sizes and patience of the body download; tests shrink them.
#[derive(Debug, Clone)]
pub(super) struct BodyDownloadConfig {
    /// Bodies asked for in one request, unless the blocks are dense.
    pub per_request: usize,
    /// Requests for one stretch before the batch is given up.
    pub attempts: usize,
    /// How long to wait for a peer to be free.
    pub peer_wait: Duration,
    /// Waits for a free peer before the batch is given up.
    pub max_peer_waits: u32,
}

impl BodyDownloadConfig {
    pub(super) const PRODUCTION: Self = Self {
        per_request: MAX_BLOCK_BODIES_TO_REQUEST,
        attempts: 20,
        peer_wait: Duration::from_millis(500),
        max_peer_waits: 60,
    };
}

/// How fetching a batch's bodies ended.
#[cfg(test)]
#[derive(Debug)]
pub(super) enum BodyFetch {
    /// Every block of the batch, in order.
    Blocks(Vec<Block>),
    /// Peers would not serve some of the bodies.
    Unavailable,
    Cancelled,
}

/// How waiting for the oldest batch of a [`BodyWindow`] ended.
#[derive(Debug)]
pub(super) enum NextBatch {
    /// The oldest batch's blocks, in order, and whether it was admitted as the last one.
    Blocks(Vec<Block>, bool),
    /// No batch is left to wait for.
    Drained,
    /// Peers would not serve some of the bodies of the oldest batch.
    Unavailable,
    Cancelled,
}

/// Bodies still to fetch for one batch: positions in the batch and their headers.
struct BodyRequest {
    /// The batch's id in its [`BodyWindow`].
    batch: u64,
    positions: Vec<usize>,
    headers: Vec<BlockHeader>,
    /// Peers that failed it, not asked for it again.
    failed: Vec<H256>,
    /// The peer that sent the bodies right before these and stopped there. Peers limit their
    /// replies, so it may be asked again, but only when no other one is free.
    stopped: Option<H256>,
    attempts: usize,
}

/// A batch admitted to a [`BodyWindow`]: its headers and the bodies fetched so far.
struct PendingBatch {
    /// Number of its first block.
    start: BlockNumber,
    headers: Vec<BlockHeader>,
    bodies: Vec<Option<BlockBody>>,
    /// Bodies still to fetch.
    missing: usize,
    /// Whether its blocks are asked for in the smaller requests of dense blocks.
    dense: bool,
    /// Whether it was admitted as the last batch.
    last: bool,
}

/// Consecutive batches whose bodies are fetched together: a peer done with the oldest
/// batch's requests starts on the next batches' instead of waiting for that batch's slowest
/// reply. Batches are admitted while [`Self::has_room`] and come back oldest first from
/// [`BodyDownloader::next_batch`]. The requests in flight keep going between calls, and are
/// aborted when the window is dropped.
pub(super) struct BodyWindow {
    /// Admitted batches not handed back yet, oldest first.
    batches: VecDeque<PendingBatch>,
    /// Id of the oldest batch in `batches`.
    first_id: u64,
    /// Id of the next batch admitted. Ids are never reused, so a late reply for a batch
    /// given up on finds nothing.
    next_id: u64,
    /// Requests to make, the oldest batch's first.
    queue: VecDeque<BodyRequest>,
    in_flight: JoinSet<(BodyRequest, H256, Option<Vec<BlockBody>>)>,
    /// Requests in flight per peer.
    per_peer: HashMap<H256, usize>,
    /// Waits for a free peer since a reply was last usable.
    waits: u32,
    /// Set once a batch after the oldest proved unavailable: the batches before it are
    /// still handed back, and no more are admitted.
    stopped: bool,
}

impl BodyWindow {
    pub(super) fn new() -> Self {
        Self {
            batches: VecDeque::new(),
            first_id: 0,
            next_id: 0,
            queue: VecDeque::new(),
            in_flight: JoinSet::new(),
            per_peer: HashMap::new(),
            waits: 0,
            stopped: false,
        }
    }

    /// Whether another batch may be admitted: up to [`LIGHT_WINDOW_BATCHES`], or
    /// [`DENSE_WINDOW_BATCHES`] while one of them is dense, and none once a batch proved
    /// unavailable.
    pub(super) fn has_room(&self) -> bool {
        let limit = if self.batches.iter().any(|batch| batch.dense) {
            DENSE_WINDOW_BATCHES
        } else {
            LIGHT_WINDOW_BATCHES
        };
        !self.stopped && self.batches.len() < limit
    }

    /// Whether no admitted batch is left to hand back.
    pub(super) fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    /// The admitted batch `id`, unless it was handed back or given up on.
    fn batch_mut(&mut self, id: u64) -> Option<&mut PendingBatch> {
        let index = usize::try_from(id.checked_sub(self.first_id)?).ok()?;
        self.batches.get_mut(index)
    }

    /// Queues `request` with the rest of its batch's, after the earlier batches' and before
    /// the later ones': first of its batch's when `first`, last otherwise.
    fn requeue(&mut self, request: BodyRequest, first: bool) {
        let at = self
            .queue
            .iter()
            .position(|queued| {
                if first {
                    queued.batch >= request.batch
                } else {
                    queued.batch > request.batch
                }
            })
            .unwrap_or(self.queue.len());
        self.queue.insert(at, request);
    }

    /// Gives up on batch `id` and every later one: their requests are dropped, the replies
    /// still in flight for them are ignored, and no batch is admitted after them.
    fn stop_at(&mut self, id: u64) {
        let kept = usize::try_from(id.saturating_sub(self.first_id)).unwrap_or(usize::MAX);
        self.batches.truncate(kept);
        self.queue.retain(|request| request.batch < id);
        self.stopped = true;
    }
}

/// Fetches bodies for consecutive batches of headers, remembering across batches which
/// peers answered with nothing.
pub(super) struct BodyDownloader<P> {
    peers: P,
    config: BodyDownloadConfig,
    /// Peers that answered with no body at all, with when and from which block: they are
    /// left out for [`EMPTY_PEER_TIMEOUT`] or until the download moves
    /// [`EMPTY_PEER_SPAN`] blocks on, whichever comes first.
    empty_peers: HashMap<H256, (Instant, BlockNumber)>,
}

impl<P: SyncPeers> BodyDownloader<P> {
    pub(super) fn new(peers: P, config: BodyDownloadConfig) -> Self {
        Self {
            peers,
            config,
            empty_peers: HashMap::new(),
        }
    }

    pub(super) fn peers(&self) -> &P {
        &self.peers
    }

    /// Fetches the bodies of `headers` (consecutive blocks) and returns the blocks in the
    /// same order: one batch through a window of its own (see [`Self::admit_batch`] and
    /// [`Self::next_batch`]).
    #[cfg(test)]
    pub(super) async fn fetch_blocks(
        &mut self,
        headers: Vec<BlockHeader>,
        cancel: &CancellationToken,
    ) -> Result<BodyFetch, SyncError> {
        if headers.is_empty() {
            return Ok(BodyFetch::Blocks(Vec::new()));
        }
        let mut window = BodyWindow::new();
        self.admit_batch(&mut window, headers, true);
        Ok(match self.next_batch(&mut window, cancel).await? {
            NextBatch::Blocks(blocks, _) => BodyFetch::Blocks(blocks),
            NextBatch::Drained => BodyFetch::Blocks(Vec::new()),
            NextBatch::Unavailable => BodyFetch::Unavailable,
            NextBatch::Cancelled => BodyFetch::Cancelled,
        })
    }

    /// Admits the batch of `headers` (consecutive blocks, following the window's last batch)
    /// to `window`, `last` when no batch follows it. Empty bodies are made from their header.
    /// The rest are asked for in requests of [`BodyDownloadConfig::per_request`] bodies
    /// ([`DENSE_BODIES_PER_REQUEST`] when the blocks average more than [`DENSE_BLOCK_GAS`]).
    /// A batch without headers is not admitted.
    pub(super) fn admit_batch(
        &self,
        window: &mut BodyWindow,
        headers: Vec<BlockHeader>,
        last: bool,
    ) {
        let Some(start) = headers.first().map(|header| header.number) else {
            return;
        };
        let id = window.next_id;
        window.next_id = window.next_id.saturating_add(1);
        let bodies: Vec<Option<BlockBody>> = headers.iter().map(empty_body_for).collect();
        let missing: Vec<usize> = bodies
            .iter()
            .enumerate()
            .filter_map(|(position, body)| body.is_none().then_some(position))
            .collect();
        let dense = average_gas_used(&headers, &missing) > DENSE_BLOCK_GAS;
        let per_request = if dense {
            DENSE_BODIES_PER_REQUEST.min(self.config.per_request)
        } else {
            self.config.per_request
        }
        .max(1);
        window
            .queue
            .extend(missing.chunks(per_request).map(|positions| {
                BodyRequest {
                    batch: id,
                    positions: positions.to_vec(),
                    headers: positions
                        .iter()
                        .filter_map(|position| headers.get(*position).cloned())
                        .collect(),
                    failed: Vec::new(),
                    stopped: None,
                    attempts: 0,
                }
            }));
        window.batches.push_back(PendingBatch {
            start,
            missing: missing.len(),
            headers,
            bodies,
            dense,
            last,
        });
    }

    /// Waits for the oldest batch of `window` and returns its blocks in order, fetching the
    /// bodies of every batch admitted meanwhile: up to [`MAX_BODY_REQUESTS`] requests at once
    /// and [`MAX_INFLIGHT_PER_PEER`] per peer, the oldest batch's first. A reply keeps the
    /// leading bodies that match their headers, and the rest is asked again. When a later
    /// batch's bodies prove unavailable, the batches before it are still handed back, and
    /// then the window reports them unavailable.
    pub(super) async fn next_batch(
        &mut self,
        window: &mut BodyWindow,
        cancel: &CancellationToken,
    ) -> Result<NextBatch, SyncError> {
        loop {
            if window
                .batches
                .front()
                .is_some_and(|batch| batch.missing == 0)
                && let Some(batch) = window.batches.pop_front()
            {
                window.first_id = window.first_id.saturating_add(1);
                let mut blocks = Vec::with_capacity(batch.headers.len());
                for (header, body) in batch.headers.into_iter().zip(batch.bodies) {
                    let body = body.ok_or(SyncError::InvalidRangeReceived)?;
                    blocks.push(Block { header, body });
                }
                return Ok(NextBatch::Blocks(blocks, batch.last));
            }
            let Some(height) = window.batches.front().map(|batch| batch.start) else {
                return Ok(if window.stopped {
                    NextBatch::Unavailable
                } else {
                    NextBatch::Drained
                });
            };
            self.empty_peers.retain(|_, (since, from)| {
                since.elapsed() < EMPTY_PEER_TIMEOUT
                    && height < from.saturating_add(EMPTY_PEER_SPAN)
            });
            while window.in_flight.len() < MAX_BODY_REQUESTS {
                let Some(mut request) = window.queue.pop_front() else {
                    break;
                };
                let skip: Vec<H256> = request
                    .failed
                    .iter()
                    .copied()
                    .chain(self.empty_peers.keys().copied())
                    .chain(
                        window
                            .per_peer
                            .iter()
                            .filter(|(_, count)| **count >= MAX_INFLIGHT_PER_PEER)
                            .map(|(peer, _)| *peer),
                    )
                    .collect();
                let mut reserved = None;
                if let Some(stopped) = request.stopped.take() {
                    let others = skip.iter().copied().chain([stopped]).collect();
                    reserved = self.peers.reserve_peer(others).await?;
                }
                if reserved.is_none() {
                    reserved = self.peers.reserve_peer(skip).await?;
                }
                let Some(peer) = reserved else {
                    if window.in_flight.is_empty() && !request.failed.is_empty() {
                        // No peer left that has not failed this request: let them try again.
                        request.failed.clear();
                        window.queue.push_front(request);
                        continue;
                    }
                    window.queue.push_front(request);
                    break;
                };
                let peer_id = P::peer_id(&peer);
                let in_flight_for_peer = window.per_peer.entry(peer_id).or_default();
                *in_flight_for_peer = in_flight_for_peer.saturating_add(1);
                let hashes: Vec<H256> = request.headers.iter().map(BlockHeader::hash).collect();
                let reply = self.peers.request_bodies(peer, hashes);
                window
                    .in_flight
                    .spawn(async move { (request, peer_id, reply.await) });
            }

            if window.in_flight.is_empty() {
                if window.queue.is_empty() {
                    // The oldest batch misses bodies no request is out for.
                    return Err(SyncError::InvalidRangeReceived);
                }
                if window.waits >= self.config.max_peer_waits {
                    return Ok(NextBatch::Unavailable);
                }
                window.waits = window.waits.saturating_add(1);
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(NextBatch::Cancelled),
                    _ = tokio::time::sleep(self.config.peer_wait) => {}
                }
                continue;
            }

            let joined = tokio::select! {
                _ = cancel.cancelled() => {
                    window.in_flight.abort_all();
                    return Ok(NextBatch::Cancelled);
                }
                joined = window.in_flight.join_next() => joined,
            };
            let Some(joined) = joined else {
                continue;
            };
            let (mut request, peer_id, reply) = joined?;
            if let Some(count) = window.per_peer.get_mut(&peer_id) {
                *count = count.saturating_sub(1);
            }
            // A batch given up on takes nothing more (see `BodyWindow::stop_at`).
            if window.batch_mut(request.batch).is_none() {
                continue;
            }
            // An empty answer leaves its peer out instead: with history expiry most peers
            // may hold none of these blocks, and counting each would give up before
            // reaching one that does. The wait for a free peer still bounds the loop.
            let mut counts_as_attempt = true;
            let usable = match reply {
                Some(reply) if reply.is_empty() => {
                    counts_as_attempt = false;
                    // Allowed for a peer that holds none of these blocks, which after
                    // history expiry is common: leave it out for a while, not for good.
                    debug!(
                        %peer_id,
                        from = ?request.headers.first().map(|header| header.number),
                        "Peer holds none of the requested bodies"
                    );
                    self.empty_peers.insert(peer_id, (Instant::now(), height));
                    self.peers.record_failure(peer_id)?;
                    0
                }
                Some(reply) => {
                    let BlockBodiesCheck { usable, mismatch } =
                        check_block_bodies(&request.headers, &reply);
                    if let Some(mismatch) = mismatch.as_ref() {
                        debug!(
                            %peer_id,
                            index = mismatch.index,
                            fabricated = mismatch.fabricated,
                            error = %mismatch.error,
                            "Block body reply mismatched header"
                        );
                    }
                    if mismatch
                        .as_ref()
                        .is_some_and(|mismatch| mismatch.fabricated)
                    {
                        self.peers.record_critical_failure(peer_id)?;
                    } else if usable == 0 {
                        self.peers.record_failure(peer_id)?;
                    }
                    if usable > 0 {
                        self.peers.record_success(peer_id)?;
                        if let Some(batch) = window.batch_mut(request.batch) {
                            for (position, body) in request.positions.iter().zip(reply).take(usable)
                            {
                                if let Some(slot) = batch.bodies.get_mut(*position) {
                                    if slot.is_none() {
                                        batch.missing = batch.missing.saturating_sub(1);
                                    }
                                    *slot = Some(body);
                                }
                            }
                        }
                    }
                    usable
                }
                None => {
                    self.peers.record_failure(peer_id)?;
                    0
                }
            };
            if usable > 0 {
                window.waits = 0;
                if usable < request.positions.len() {
                    window.requeue(
                        BodyRequest {
                            batch: request.batch,
                            positions: request.positions.split_off(usable),
                            headers: request.headers.split_off(usable),
                            failed: Vec::new(),
                            stopped: Some(peer_id),
                            attempts: 0,
                        },
                        true,
                    );
                }
                continue;
            }
            request.failed.push(peer_id);
            if counts_as_attempt {
                request.attempts = request.attempts.saturating_add(1);
            }
            if request.attempts >= self.config.attempts {
                if request.batch == window.first_id {
                    window.in_flight.abort_all();
                    return Ok(NextBatch::Unavailable);
                }
                // A later batch: the ones before it may still come.
                window.stop_at(request.batch);
                continue;
            }
            window.requeue(request, false);
        }
    }
}

/// Average gas used by the blocks of `headers` at `positions`, 0 when there are none.
fn average_gas_used(headers: &[BlockHeader], positions: &[usize]) -> u64 {
    let Ok(count) = u64::try_from(positions.len()) else {
        return 0;
    };
    if count == 0 {
        return 0;
    }
    let total: u128 = positions
        .iter()
        .filter_map(|position| headers.get(*position))
        .map(|header| u128::from(header.gas_used))
        .sum();
    total
        .checked_div(u128::from(count))
        .and_then(|avg| u64::try_from(avg).ok())
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ethrex_common::types::validate_block_body;
    use ethrex_crypto::NativeCrypto;

    use super::*;
    use crate::sync::full::test_peers::{TestChain, TestPeerSpec, TestPeers};

    const CONFIG: BodyDownloadConfig = BodyDownloadConfig {
        per_request: 8,
        attempts: 4,
        peer_wait: Duration::from_millis(1),
        max_peer_waits: 3,
    };

    /// The body of a header committing to an empty one SHALL be made from it, matching it,
    /// before withdrawals existed and after; a header committing to anything else SHALL
    /// get none.
    #[test]
    fn empty_bodies_are_made_from_their_headers() {
        let empty = BlockHeader {
            transactions_root: *EMPTY_TRIE_HASH,
            ommers_hash: *DEFAULT_OMMERS_HASH,
            ..Default::default()
        };
        let before_withdrawals = empty_body_for(&empty).expect("empty body");
        assert_eq!(before_withdrawals.withdrawals, None);
        assert!(validate_block_body(&empty, &before_withdrawals, &NativeCrypto).is_ok());

        let with_withdrawals = BlockHeader {
            withdrawals_root: Some(*EMPTY_TRIE_HASH),
            ..empty.clone()
        };
        let after_withdrawals = empty_body_for(&with_withdrawals).expect("empty body");
        assert_eq!(after_withdrawals.withdrawals, Some(Vec::new()));
        assert!(validate_block_body(&with_withdrawals, &after_withdrawals, &NativeCrypto).is_ok());

        for not_empty in [
            BlockHeader {
                transactions_root: H256::repeat_byte(1),
                ..empty.clone()
            },
            BlockHeader {
                ommers_hash: H256::repeat_byte(2),
                ..empty.clone()
            },
            BlockHeader {
                withdrawals_root: Some(H256::repeat_byte(3)),
                ..empty
            },
        ] {
            assert_eq!(empty_body_for(&not_empty), None);
        }
    }

    /// Bodies SHALL come back in block order, every one matching its header, with the
    /// empty ones never asked for and short replies completed by further requests, at most
    /// [`MAX_INFLIGHT_PER_PEER`] requests per peer at a time.
    #[tokio::test]
    async fn bodies_come_back_in_block_order() {
        // Every third block has a withdrawal; the others have empty bodies.
        let chain = Arc::new(TestChain::with_bodies(200, 1, 3, 0));
        let peers = TestPeers::new(
            (1..=3)
                .map(|index| TestPeerSpec {
                    max_bodies: 3,
                    ..TestPeerSpec::honest(index, chain.clone())
                })
                .collect(),
        );
        let mut downloader = BodyDownloader::new(peers.clone(), CONFIG);
        let headers = chain.headers(1..=200);
        let BodyFetch::Blocks(blocks) = downloader
            .fetch_blocks(headers, &CancellationToken::new())
            .await
            .expect("fetch")
        else {
            panic!("bodies unavailable");
        };
        assert_eq!(blocks.len(), 200);
        for (block, number) in blocks.iter().zip(1..) {
            assert_eq!(block.header.number, number);
            assert!(validate_block_body(&block.header, &block.body, &NativeCrypto).is_ok());
        }
        let asked: Vec<BlockNumber> = peers
            .body_requests()
            .into_iter()
            .flat_map(|(_, numbers)| numbers)
            .collect();
        assert!(asked.iter().all(|number| number.is_multiple_of(3)));
        assert!(asked.iter().all(|number| *number >= 3));
        assert!(
            peers
                .peak_in_flight()
                .values()
                .all(|peak| *peak <= MAX_INFLIGHT_PER_PEER)
        );
    }

    /// The rest of a request a peer answered in part SHALL go to another peer while one is free,
    /// however well the first one ranks.
    #[tokio::test]
    async fn the_rest_of_a_short_reply_is_asked_of_another_peer() {
        // Eight requests of eight bodies.
        let chain = Arc::new(TestChain::with_bodies(64, 1, 1, 0));
        let mut specs: Vec<TestPeerSpec> = (1..=3)
            .map(|index| TestPeerSpec::honest(index, chain.clone()))
            .collect();
        specs[0].max_bodies = 1;
        let slow = specs[0].id;
        let peers = TestPeers::new(specs).ranked();
        let mut downloader = BodyDownloader::new(peers.clone(), CONFIG);
        let BodyFetch::Blocks(blocks) = downloader
            .fetch_blocks(chain.headers(1..=64), &CancellationToken::new())
            .await
            .expect("fetch")
        else {
            panic!("bodies unavailable");
        };
        assert_eq!(blocks.len(), 64);
        let to_slow: Vec<BlockNumber> = peers
            .body_requests()
            .into_iter()
            .filter(|(peer, _)| *peer == slow)
            .filter_map(|(_, numbers)| numbers.first().copied())
            .collect();
        assert!(
            !to_slow.is_empty(),
            "the peer that ranks best was never asked"
        );
        assert!(
            to_slow.iter().all(|first| first % 8 == 1),
            "asked again for what it had left out: requests from {to_slow:?}"
        );
    }

    /// A peer answering with no body at all SHALL be left out for the rest of the batch
    /// and the next ones, without being treated as dishonest.
    #[tokio::test]
    async fn peer_answering_with_no_body_is_left_out_for_a_while() {
        let chain = Arc::new(TestChain::with_bodies(200, 2, 1, 0));
        let mut specs = vec![TestPeerSpec {
            no_bodies: true,
            ..TestPeerSpec::honest(1, chain.clone())
        }];
        specs.extend((2..=3).map(|index| TestPeerSpec::honest(index, chain.clone())));
        let peers = TestPeers::new(specs);
        let mut downloader = BodyDownloader::new(peers.clone(), CONFIG);
        let empty_peer = H256::repeat_byte(1);
        let asked = |peers: &TestPeers| {
            peers
                .body_requests()
                .iter()
                .filter(|(peer, _)| *peer == empty_peer)
                .count()
        };
        let mut asked_by_batch = Vec::new();
        for range in [1..=100, 101..=200] {
            let before = asked(&peers);
            let fetched = downloader
                .fetch_blocks(chain.headers(range), &CancellationToken::new())
                .await
                .expect("fetch");
            assert!(matches!(fetched, BodyFetch::Blocks(ref blocks) if blocks.len() == 100));
            asked_by_batch.push(asked(&peers) - before);
        }
        // Only the requests already in flight when its first empty answer came back.
        assert!((1..=MAX_INFLIGHT_PER_PEER).contains(&asked_by_batch[0]));
        assert_eq!(asked_by_batch[1], 0, "still left out in the next batch");
        assert_eq!(peers.critical_failures(empty_peer), 0);
    }

    /// Peers without the bodies, more of them than a request's attempts and asked one after
    /// the other, SHALL not keep the request from the peer that has them.
    #[tokio::test]
    async fn many_peers_without_bodies_do_not_exhaust_a_request() {
        let chain = Arc::new(TestChain::with_bodies(40, 5, 1, 0));
        let mut specs: Vec<TestPeerSpec> = (1..=CONFIG.attempts as u8 + 2)
            .map(|index| TestPeerSpec {
                no_bodies: true,
                ..TestPeerSpec::honest(index, chain.clone())
            })
            .collect();
        // Picked last.
        specs.push(TestPeerSpec::honest(0x40, chain.clone()));
        let peers = TestPeers::new(specs);
        let mut downloader = BodyDownloader::new(peers.clone(), CONFIG);
        // One request's worth of bodies, so its attempts go to the peers in turn.
        let fetched = downloader
            .fetch_blocks(
                chain.headers(1..=CONFIG.per_request as u64),
                &CancellationToken::new(),
            )
            .await
            .expect("fetch");
        assert!(
            matches!(fetched, BodyFetch::Blocks(ref blocks) if blocks.len() == CONFIG.per_request)
        );
        assert_eq!(peers.body_requests().len(), CONFIG.attempts + 3);
    }

    /// Dense blocks SHALL be asked for in requests of at most 64 bodies.
    #[tokio::test]
    async fn dense_blocks_are_asked_for_in_smaller_requests() {
        let config = BodyDownloadConfig {
            per_request: MAX_BLOCK_BODIES_TO_REQUEST,
            ..CONFIG
        };
        for (gas_used, largest) in [
            (1_000_000, MAX_BLOCK_BODIES_TO_REQUEST),
            (15_000_000, DENSE_BODIES_PER_REQUEST),
        ] {
            let chain = Arc::new(TestChain::with_bodies(400, 3, 1, gas_used));
            let peers = TestPeers::honest(2, &chain);
            let mut downloader = BodyDownloader::new(peers.clone(), config.clone());
            let fetched = downloader
                .fetch_blocks(chain.headers(1..=400), &CancellationToken::new())
                .await
                .expect("fetch");
            assert!(matches!(fetched, BodyFetch::Blocks(ref blocks) if blocks.len() == 400));
            let sizes: Vec<usize> = peers
                .body_requests()
                .iter()
                .map(|(_, numbers)| numbers.len())
                .collect();
            assert_eq!(sizes.iter().max(), Some(&largest), "gas used {gas_used}");
        }
    }

    /// Bodies no peer serves SHALL end the batch as unavailable, not loop.
    #[tokio::test]
    async fn bodies_no_peer_serves_are_unavailable() {
        let chain = Arc::new(TestChain::with_bodies(50, 4, 1, 0));
        let peers = TestPeers::new(
            (1..=2)
                .map(|index| TestPeerSpec {
                    silent: true,
                    ..TestPeerSpec::honest(index, chain.clone())
                })
                .collect(),
        );
        let mut downloader = BodyDownloader::new(peers, CONFIG);
        let fetched = downloader
            .fetch_blocks(chain.headers(1..=50), &CancellationToken::new())
            .await
            .expect("fetch");
        assert!(matches!(fetched, BodyFetch::Unavailable));
    }

    /// Batches admitted to one window SHALL come back one by one in block order, each with
    /// the flag it was admitted with, and the window SHALL then be drained.
    #[tokio::test]
    async fn window_batches_come_back_in_block_order() {
        let chain = Arc::new(TestChain::with_bodies(300, 1, 3, 0));
        let peers = TestPeers::honest(3, &chain);
        let mut downloader = BodyDownloader::new(peers, CONFIG);
        let mut window = BodyWindow::new();
        for (range, last) in [(1..=100, false), (101..=200, false), (201..=300, true)] {
            assert!(window.has_room());
            downloader.admit_batch(&mut window, chain.headers(range), last);
        }
        let cancel = CancellationToken::new();
        let mut next: BlockNumber = 1;
        for expected_last in [false, false, true] {
            let NextBatch::Blocks(blocks, last) = downloader
                .next_batch(&mut window, &cancel)
                .await
                .expect("fetch")
            else {
                panic!("bodies unavailable");
            };
            assert_eq!(last, expected_last);
            assert_eq!(blocks.len(), 100);
            for block in &blocks {
                assert_eq!(block.header.number, next);
                assert!(validate_block_body(&block.header, &block.body, &NativeCrypto).is_ok());
                next += 1;
            }
        }
        assert!(matches!(
            downloader
                .next_batch(&mut window, &cancel)
                .await
                .expect("fetch"),
            NextBatch::Drained
        ));
    }

    /// A window SHALL admit fewer batches of dense blocks than of light ones.
    #[tokio::test]
    async fn window_admits_fewer_dense_batches() {
        for (gas_used, admitted) in [
            (1_000_000, LIGHT_WINDOW_BATCHES),
            (15_000_000, DENSE_WINDOW_BATCHES),
        ] {
            let chain = Arc::new(TestChain::with_bodies(600, 3, 1, gas_used));
            let downloader = BodyDownloader::new(TestPeers::honest(1, &chain), CONFIG);
            let mut window = BodyWindow::new();
            let mut start: BlockNumber = 1;
            while window.has_room() {
                downloader.admit_batch(&mut window, chain.headers(start..=start + 99), false);
                start += 100;
            }
            assert_eq!(window.batches.len(), admitted, "gas used {gas_used}");
        }
    }
}
