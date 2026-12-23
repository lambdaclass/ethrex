//! An in-memory network of peers for the header and body download tests: each peer serves
//! a chain of headers and bodies, and the network records every request.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use ethrex_common::{
    Address, H256,
    constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH},
    types::{
        Block, BlockBody, BlockHeader, BlockNumber, Withdrawal, block_access_list::BlockAccessList,
        compute_withdrawals_root,
    },
};
use ethrex_crypto::NativeCrypto;

use super::peers::SyncPeers;
use crate::peer_handler::{HeaderFetchOutcome, PeerHandler, PeerHandlerError};
use crate::rlpx::eth::blocks::{BLOCK_HEADER_LIMIT, HashOrNumber};

/// Headers and bodies of blocks `0..=last`.
#[derive(Debug)]
pub(super) struct TestChain {
    headers: Vec<BlockHeader>,
    by_hash: HashMap<H256, BlockNumber>,
    bodies: HashMap<H256, BlockBody>,
}

/// Header of block `number` on `parent`, tagged `tag`, committing to `body`.
fn header_for(
    number: BlockNumber,
    parent: H256,
    tag: u8,
    body: &BlockBody,
    gas_used: u64,
) -> BlockHeader {
    BlockHeader {
        number,
        parent_hash: parent,
        extra_data: Bytes::from(vec![tag]),
        transactions_root: *EMPTY_TRIE_HASH,
        ommers_hash: *DEFAULT_OMMERS_HASH,
        withdrawals_root: body
            .withdrawals
            .as_ref()
            .map(|withdrawals| compute_withdrawals_root(withdrawals, &NativeCrypto)),
        gas_used,
        ..Default::default()
    }
}

/// The body of block `number`: one withdrawal every `withdrawal_every` blocks (when not 0),
/// none otherwise.
fn body_for(number: BlockNumber, withdrawal_every: u64) -> BlockBody {
    let withdrawals = if withdrawal_every != 0 && number.is_multiple_of(withdrawal_every) {
        vec![Withdrawal {
            index: number,
            validator_index: 1,
            address: Address::repeat_byte(0x42),
            amount: number,
        }]
    } else {
        Vec::new()
    };
    BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        withdrawals: Some(withdrawals),
    }
}

impl TestChain {
    /// Blocks `0..=last`, tagged `tag`, with a withdrawal every `withdrawal_every` blocks
    /// (none when 0) and `gas_used` each.
    pub(super) fn with_bodies(
        last: BlockNumber,
        tag: u8,
        withdrawal_every: u64,
        gas_used: u64,
    ) -> Self {
        let mut chain = Self {
            headers: Vec::new(),
            by_hash: HashMap::new(),
            bodies: HashMap::new(),
        };
        chain.extend(
            0,
            H256::repeat_byte(0x01),
            last,
            tag,
            withdrawal_every,
            gas_used,
        );
        chain
    }

    /// Blocks `0..=last` with empty bodies, tagged `tag`.
    pub(super) fn new(last: BlockNumber, tag: u8) -> Self {
        Self::with_bodies(last, tag, 0, 0)
    }

    /// `blocks`, from block 0 on.
    pub(super) fn of_blocks(blocks: &[Block]) -> Self {
        let mut chain = Self {
            headers: Vec::new(),
            by_hash: HashMap::new(),
            bodies: HashMap::new(),
        };
        for block in blocks {
            chain.push(block.header.clone(), block.body.clone());
        }
        chain
    }

    /// `base` up to block `fork`, then blocks of its own, tagged `tag`, up to `last`.
    pub(super) fn fork_of(base: &TestChain, fork: BlockNumber, last: BlockNumber, tag: u8) -> Self {
        let mut chain = Self {
            headers: Vec::new(),
            by_hash: HashMap::new(),
            bodies: HashMap::new(),
        };
        for header in base
            .headers
            .iter()
            .take_while(|header| header.number <= fork)
        {
            chain.push(header.clone(), base.bodies[&header.hash()].clone());
        }
        chain.extend(fork + 1, base.hash(fork), last, tag, 0, 0);
        chain
    }

    fn extend(
        &mut self,
        first: BlockNumber,
        parent: H256,
        last: BlockNumber,
        tag: u8,
        withdrawal_every: u64,
        gas_used: u64,
    ) {
        let mut parent = parent;
        for number in first..=last {
            let body = body_for(number, withdrawal_every);
            let header = header_for(number, parent, tag, &body, gas_used);
            parent = header.hash();
            self.push(header, body);
        }
    }

    fn push(&mut self, header: BlockHeader, body: BlockBody) {
        let hash = header.hash();
        self.by_hash.insert(hash, header.number);
        self.bodies.insert(hash, body);
        self.headers.push(header);
    }

    pub(super) fn header(&self, number: BlockNumber) -> &BlockHeader {
        &self.headers[number as usize]
    }

    pub(super) fn hash(&self, number: BlockNumber) -> H256 {
        self.header(number).hash()
    }

    pub(super) fn last(&self) -> BlockNumber {
        self.headers.len() as u64 - 1
    }

    /// Headers `range`, ascending.
    pub(super) fn headers(&self, range: std::ops::RangeInclusive<BlockNumber>) -> Vec<BlockHeader> {
        range.map(|number| self.header(number).clone()).collect()
    }

    /// The first batch of a cycle: the newest `len` headers, newest first.
    pub(super) fn first_batch(&self, len: u64) -> Vec<BlockHeader> {
        let last = self.last();
        (last + 1 - len..=last)
            .rev()
            .map(|number| self.header(number).clone())
            .collect()
    }
}

/// How one test peer behaves.
pub(super) struct TestPeerSpec {
    pub id: H256,
    pub chain: Arc<TestChain>,
    /// Most headers it sends in one reply.
    pub max_headers: usize,
    /// Most bodies it sends in one reply.
    pub max_bodies: usize,
    /// Answers every body request with no body.
    pub no_bodies: bool,
    /// Answers nothing.
    pub silent: bool,
    /// Answers requests by hash with this chain's headers from the height of the asked
    /// hash in its own chain: a peer that does not check what it serves.
    pub lies_by_hash: Option<Arc<TestChain>>,
}

impl TestPeerSpec {
    pub(super) fn honest(index: u8, chain: Arc<TestChain>) -> Self {
        Self {
            id: H256::repeat_byte(index),
            chain,
            max_headers: usize::MAX,
            max_bodies: usize::MAX,
            no_bodies: false,
            silent: false,
            lies_by_hash: None,
        }
    }
}

/// A header request a test peer received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HeaderRequest {
    pub peer: H256,
    pub start: HashOrNumber,
    pub limit: u64,
    pub reverse: bool,
}

#[derive(Default)]
struct NetworkState {
    peers: Vec<TestPeerSpec>,
    next: usize,
    /// The first peer ranks best, and so on, instead of all the same.
    ranked: bool,
    in_flight: HashMap<H256, usize>,
    peak_in_flight: HashMap<H256, usize>,
    header_requests: Vec<HeaderRequest>,
    body_requests: Vec<(H256, Vec<BlockNumber>)>,
    failures: HashMap<H256, usize>,
    critical_failures: HashMap<H256, usize>,
    /// Header requests answered before every peer goes silent.
    header_replies_left: Option<usize>,
}

/// The test network: cheap to clone, every clone sees the same peers and records.
#[derive(Clone, Default)]
pub(super) struct TestPeers {
    state: Arc<Mutex<NetworkState>>,
}

/// A reserved test peer; frees its slot when dropped, as a request permit does.
pub(super) struct TestPeer {
    id: H256,
    state: Arc<Mutex<NetworkState>>,
}

impl Drop for TestPeer {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock()
            && let Some(count) = state.in_flight.get_mut(&self.id)
        {
            *count = count.saturating_sub(1);
        }
    }
}

impl TestPeers {
    pub(super) fn new(peers: Vec<TestPeerSpec>) -> Self {
        Self {
            state: Arc::new(Mutex::new(NetworkState {
                peers,
                ..Default::default()
            })),
        }
    }

    /// `count` honest peers serving `chain`.
    pub(super) fn honest(count: u8, chain: &Arc<TestChain>) -> Self {
        Self::new(
            (1..=count)
                .map(|index| TestPeerSpec::honest(index, chain.clone()))
                .collect(),
        )
    }

    /// Has every request go to the first of the peers that may be asked, in the order they were
    /// given, as when that is the order of their scores.
    pub(super) fn ranked(self) -> Self {
        self.state().ranked = true;
        self
    }

    fn state(&self) -> std::sync::MutexGuard<'_, NetworkState> {
        self.state.lock().expect("test network lock")
    }

    /// Every peer answers `count` more header requests, then nothing.
    pub(super) fn go_silent_after(&self, count: usize) {
        self.state().header_replies_left = Some(count);
    }

    pub(super) fn header_requests(&self) -> Vec<HeaderRequest> {
        self.state().header_requests.clone()
    }

    /// Every block asked for by number, with how often.
    pub(super) fn blocks_requested_by_number(&self) -> HashMap<BlockNumber, usize> {
        let mut blocks = HashMap::new();
        for request in self.state().header_requests.iter() {
            if let HashOrNumber::Number(start) = request.start {
                for number in start..start + request.limit {
                    *blocks.entry(number).or_default() += 1;
                }
            }
        }
        blocks
    }

    pub(super) fn body_requests(&self) -> Vec<(H256, Vec<BlockNumber>)> {
        self.state().body_requests.clone()
    }

    /// Most requests each peer had in flight at once.
    pub(super) fn peak_in_flight(&self) -> HashMap<H256, usize> {
        self.state().peak_in_flight.clone()
    }

    pub(super) fn failures(&self, peer: H256) -> usize {
        self.state()
            .failures
            .get(&peer)
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn critical_failures(&self, peer: H256) -> usize {
        self.state()
            .critical_failures
            .get(&peer)
            .copied()
            .unwrap_or_default()
    }
}

impl SyncPeers for TestPeers {
    type Peer = TestPeer;

    fn peer_id(peer: &Self::Peer) -> H256 {
        peer.id
    }

    fn reserve_peer(
        &self,
        excluded: Vec<H256>,
    ) -> impl Future<Output = Result<Option<Self::Peer>, PeerHandlerError>> + Send {
        let mut state = self.state();
        let count = state.peers.len();
        let picked = (0..count)
            .map(|offset| {
                if state.ranked {
                    offset
                } else {
                    (state.next + offset) % count.max(1)
                }
            })
            .find(|index| !excluded.contains(&state.peers[*index].id));
        let reserved = picked.map(|index| {
            state.next = index + 1;
            let id = state.peers[index].id;
            let in_flight = state.in_flight.entry(id).or_default();
            *in_flight += 1;
            let now = *in_flight;
            let peak = state.peak_in_flight.entry(id).or_default();
            *peak = (*peak).max(now);
            TestPeer {
                id,
                state: self.state.clone(),
            }
        });
        std::future::ready(Ok(reserved))
    }

    fn request_headers(
        &self,
        peer: Self::Peer,
        start: HashOrNumber,
        limit: u64,
        reverse: bool,
    ) -> impl Future<Output = Option<Vec<BlockHeader>>> + Send + 'static {
        let reply = {
            let mut state = self.state();
            state.header_requests.push(HeaderRequest {
                peer: peer.id,
                start,
                limit,
                reverse,
            });
            let out_of_replies = match state.header_replies_left.as_mut() {
                Some(0) => true,
                Some(left) => {
                    *left -= 1;
                    false
                }
                None => false,
            };
            let spec = state
                .peers
                .iter()
                .find(|spec| spec.id == peer.id)
                .map(|spec| {
                    (
                        spec.chain.clone(),
                        spec.max_headers,
                        spec.silent || out_of_replies,
                        spec.lies_by_hash.clone(),
                    )
                });
            match spec {
                None | Some((_, _, true, _)) => None,
                Some((chain, max_headers, false, lies)) => {
                    let (chain, first) = match (start, lies) {
                        (HashOrNumber::Number(number), _) => (chain, Some(number)),
                        (HashOrNumber::Hash(hash), Some(lie)) => {
                            let height = chain.by_hash.get(&hash).copied();
                            (lie, height)
                        }
                        (HashOrNumber::Hash(hash), None) => {
                            let first = chain.by_hash.get(&hash).copied();
                            (chain, first)
                        }
                    };
                    let count = limit.min(max_headers as u64);
                    match first {
                        _ if count == 0 => Some(Vec::new()),
                        Some(number) if number <= chain.last() => {
                            let numbers: Vec<BlockNumber> = if reverse {
                                (number.saturating_sub(count - 1)..=number).rev().collect()
                            } else {
                                (number..=chain.last().min(number + count - 1)).collect()
                            };
                            Some(
                                numbers
                                    .into_iter()
                                    .map(|number| chain.header(number).clone())
                                    .collect(),
                            )
                        }
                        _ => Some(Vec::new()),
                    }
                }
            }
        };
        async move {
            tokio::task::yield_now().await;
            drop(peer);
            reply
        }
    }

    fn request_bodies(
        &self,
        peer: Self::Peer,
        hashes: Vec<H256>,
    ) -> impl Future<Output = Option<Vec<BlockBody>>> + Send + 'static {
        let reply = {
            let mut state = self.state();
            let spec = state
                .peers
                .iter()
                .find(|spec| spec.id == peer.id)
                .map(|spec| {
                    (
                        spec.chain.clone(),
                        spec.max_bodies,
                        spec.no_bodies,
                        spec.silent,
                    )
                });
            let numbers = spec
                .as_ref()
                .map(|(chain, ..)| {
                    hashes
                        .iter()
                        .filter_map(|hash| chain.by_hash.get(hash).copied())
                        .collect()
                })
                .unwrap_or_default();
            state.body_requests.push((peer.id, numbers));
            match spec {
                None | Some((_, _, _, true)) => None,
                Some((_, _, true, false)) => Some(Vec::new()),
                Some((chain, max_bodies, false, false)) => Some(
                    hashes
                        .iter()
                        .filter_map(|hash| chain.bodies.get(hash).cloned())
                        .take(max_bodies)
                        .collect(),
                ),
            }
        };
        async move {
            tokio::task::yield_now().await;
            drop(peer);
            reply
        }
    }

    fn request_headers_down_from(
        &self,
        hash: H256,
    ) -> impl Future<Output = Result<HeaderFetchOutcome, PeerHandlerError>> + Send {
        let peers = self.clone();
        async move {
            let Some(peer) = peers.reserve_peer(Vec::new()).await? else {
                return Ok(HeaderFetchOutcome::NoPeerAvailable);
            };
            let headers = peers
                .request_headers(peer, HashOrNumber::Hash(hash), BLOCK_HEADER_LIMIT, true)
                .await;
            Ok(match headers {
                Some(headers) if headers.first().is_some_and(|first| first.hash() == hash) => {
                    HeaderFetchOutcome::Headers(headers)
                }
                _ => HeaderFetchOutcome::PeerFailed,
            })
        }
    }

    fn request_access_lists(
        &self,
        _headers: Vec<BlockHeader>,
    ) -> impl Future<Output = Option<Vec<Option<BlockAccessList>>>> + Send {
        std::future::ready(None)
    }

    fn eth_peer_count(&self) -> impl Future<Output = usize> + Send {
        std::future::ready(self.state().peers.len())
    }

    fn record_success(&self, _peer: H256) -> Result<(), PeerHandlerError> {
        Ok(())
    }

    fn record_failure(&self, peer: H256) -> Result<(), PeerHandlerError> {
        *self.state().failures.entry(peer).or_default() += 1;
        Ok(())
    }

    fn record_critical_failure(&self, peer: H256) -> Result<(), PeerHandlerError> {
        *self.state().critical_failures.entry(peer).or_default() += 1;
        Ok(())
    }

    fn handler(&mut self) -> Option<&mut PeerHandler> {
        None
    }
}
