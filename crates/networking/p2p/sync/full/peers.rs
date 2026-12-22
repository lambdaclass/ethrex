//! The requests full sync makes to peers, behind a trait so a sync cycle can be driven from
//! memory in tests: the network serves them through [`PeerHandler`].

use std::future::Future;

use ethrex_common::{
    H256,
    types::{BlockBody, BlockHeader, block_access_list::BlockAccessList},
};
use tracing::debug;

use crate::{
    peer_handler::{BlockRequestOrder, HeaderFetchOutcome, PeerHandler, PeerHandlerError},
    peer_table::{PeerTableServerProtocol as _, RequestPermit},
    rlpx::{
        connection::server::PeerConnection,
        eth::blocks::{BlockBodies, BlockHeaders, GetBlockBodies, GetBlockHeaders, HashOrNumber},
        message::Message as RLPxMessage,
        p2p::SUPPORTED_ETH_CAPABILITIES,
    },
    snap::constants::PEER_REPLY_TIMEOUT,
};

/// Most body requests full sync keeps in flight to one peer at a time: enough for the few
/// peers that still hold old blocks to have several on their way over the round trip, and
/// few enough that a handful of fast peers are not left serving every request while the
/// rest sit idle.
pub(super) const MAX_INFLIGHT_PER_PEER: usize = 4;

/// The peers full sync downloads headers, bodies and block access lists from.
pub(crate) trait SyncPeers: Clone + Send + Sync + 'static {
    /// A peer reserved for one request. Its request slot is held until it is dropped,
    /// which the request does once the peer answers.
    type Peer: Send + 'static;

    /// The node id of `peer`.
    fn peer_id(peer: &Self::Peer) -> H256;

    /// Reserves the best eth peer outside `excluded`; `None` when every other one is busy
    /// or none is connected.
    fn reserve_peer(
        &self,
        excluded: Vec<H256>,
    ) -> impl Future<Output = Result<Option<Self::Peer>, PeerHandlerError>> + Send;

    /// Asks `peer` for up to `limit` consecutive headers from `start`, toward older blocks
    /// when `reverse`. `None` when it does not answer with headers.
    fn request_headers(
        &self,
        peer: Self::Peer,
        start: HashOrNumber,
        limit: u64,
        reverse: bool,
    ) -> impl Future<Output = Option<Vec<BlockHeader>>> + Send + 'static;

    /// Asks `peer` for the bodies of the blocks `hashes`. `None` when it does not answer
    /// with at most that many.
    fn request_bodies(
        &self,
        peer: Self::Peer,
        hashes: Vec<H256>,
    ) -> impl Future<Output = Option<Vec<BlockBody>>> + Send + 'static;

    /// Asks a peer for the headers from the one with `hash` down, newest first: as many as one
    /// reply holds, checked to be one chain starting at `hash`.
    fn request_headers_down_from(
        &self,
        hash: H256,
    ) -> impl Future<Output = Result<HeaderFetchOutcome, PeerHandlerError>> + Send;

    /// Asks a peer for the access lists of `headers`' blocks, in order and possibly fewer, each
    /// one matching its header. `None` when no peer answers.
    fn request_access_lists(
        &self,
        headers: Vec<BlockHeader>,
    ) -> impl Future<Output = Option<Vec<Option<BlockAccessList>>>> + Send;

    /// Number of peers able to serve full sync.
    fn eth_peer_count(&self) -> impl Future<Output = usize> + Send;

    /// Credits `peer` for a usable answer.
    fn record_success(&self, peer: H256) -> Result<(), PeerHandlerError>;

    /// Charges `peer` for an answer that could not be used.
    fn record_failure(&self, peer: H256) -> Result<(), PeerHandlerError>;

    /// Charges `peer` for data no honest peer sends.
    fn record_critical_failure(&self, peer: H256) -> Result<(), PeerHandlerError>;

    /// The network's peer handler, which [`SyncTargetGuard`](super::SyncTargetGuard) asks for
    /// the headers between a newer sync target and the one the cycle follows. Without one, only
    /// the headers the node holds can tie the two.
    fn handler(&mut self) -> Option<&mut PeerHandler>;
}

impl SyncPeers for PeerHandler {
    type Peer = (H256, PeerConnection, RequestPermit);

    fn peer_id(peer: &Self::Peer) -> H256 {
        peer.0
    }

    fn reserve_peer(
        &self,
        excluded: Vec<H256>,
    ) -> impl Future<Output = Result<Option<Self::Peer>, PeerHandlerError>> + Send {
        let peer_table = self.peer_table.clone();
        async move {
            Ok(peer_table
                .get_best_peer_excluding(SUPPORTED_ETH_CAPABILITIES.to_vec(), excluded)
                .await?)
        }
    }

    fn request_headers(
        &self,
        peer: Self::Peer,
        start: HashOrNumber,
        limit: u64,
        reverse: bool,
    ) -> impl Future<Output = Option<Vec<BlockHeader>>> + Send + 'static {
        let (peer_id, mut connection, permit) = peer;
        async move {
            let request = RLPxMessage::GetBlockHeaders(GetBlockHeaders {
                id: rand::random(),
                startblock: start,
                limit,
                skip: 0,
                reverse,
            });
            let response = connection
                .outgoing_request(request, PEER_REPLY_TIMEOUT)
                .await;
            drop(permit);
            match response {
                Ok(RLPxMessage::BlockHeaders(BlockHeaders { block_headers, .. })) => {
                    Some(block_headers)
                }
                _ => {
                    debug!(%peer_id, "No block headers received");
                    None
                }
            }
        }
    }

    fn request_bodies(
        &self,
        peer: Self::Peer,
        hashes: Vec<H256>,
    ) -> impl Future<Output = Option<Vec<BlockBody>>> + Send + 'static {
        let (peer_id, mut connection, permit) = peer;
        let peer_table = self.peer_table.clone();
        async move {
            let requested = hashes.len();
            let request = RLPxMessage::GetBlockBodies(GetBlockBodies {
                id: rand::random(),
                block_hashes: hashes,
            });
            let response = connection
                .outgoing_request(request, PEER_REPLY_TIMEOUT)
                .await;
            drop(permit);
            match response {
                Ok(RLPxMessage::BlockBodies(BlockBodies { block_bodies, .. }))
                    if block_bodies.len() <= requested =>
                {
                    Some(block_bodies)
                }
                Ok(RLPxMessage::BlockBodies(BlockBodies { block_bodies, .. })) => {
                    // More bodies than requested is a protocol violation: drop the peer.
                    debug!(
                        %peer_id,
                        got = block_bodies.len(),
                        requested,
                        "Peer returned more block bodies than requested, disposing"
                    );
                    let _ = peer_table.set_disposable(peer_id);
                    None
                }
                _ => {
                    debug!(%peer_id, "No block bodies received");
                    None
                }
            }
        }
    }

    fn request_headers_down_from(
        &self,
        hash: H256,
    ) -> impl Future<Output = Result<HeaderFetchOutcome, PeerHandlerError>> + Send {
        let mut peers = self.clone();
        async move {
            peers
                .request_block_headers_from_hash(hash, BlockRequestOrder::NewToOld)
                .await
        }
    }

    fn request_access_lists(
        &self,
        headers: Vec<BlockHeader>,
    ) -> impl Future<Output = Option<Vec<Option<BlockAccessList>>>> + Send {
        let mut peers = self.clone();
        async move {
            peers
                .request_block_access_lists(&headers)
                .await
                .ok()
                .flatten()
        }
    }

    fn eth_peer_count(&self) -> impl Future<Output = usize> + Send {
        self.eth_capable_peer_count()
    }

    fn record_success(&self, peer: H256) -> Result<(), PeerHandlerError> {
        Ok(self.peer_table.record_success(peer)?)
    }

    fn record_failure(&self, peer: H256) -> Result<(), PeerHandlerError> {
        Ok(self.peer_table.record_failure(peer)?)
    }

    fn record_critical_failure(&self, peer: H256) -> Result<(), PeerHandlerError> {
        Ok(self.peer_table.record_critical_failure(peer)?)
    }

    fn handler(&mut self) -> Option<&mut PeerHandler> {
        Some(self)
    }
}
