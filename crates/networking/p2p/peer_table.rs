//! Unified peer table for both discv4 and discv5 discovery protocols.
//!
//! This module provides a protocol-agnostic peer table that stores contact
//! information discovered through either discv4 or discv5.
//!
//! Each contact keeps one outstanding PING per protocol, bound to the token it
//! carried, the socket it was sent to and the time it left, and an explicit proof of
//! the last correlated PONG. Only a PONG matching all of these validates a contact,
//! so a discv5 revalidation never disturbs a discv4 bond and an unanswered PING is
//! never mistaken for a successful one.
//!
//! Every learned endpoint passes through provenance-aware admission (see
//! [`crate::discovery::admission`]) before it occupies the connection pool or a
//! routing bucket.

use crate::{
    discovery::{
        address::{DiscoveryEndpoint, DiversityKey},
        admission::{
            AdmittedContact, ContactOrigin, EVICTION_SAMPLE, MAX_BUCKET_PER_PREFIX,
            MAX_BUCKET_PER_SENDER, PoolCounters, PoolEntry, VerifiedCandidate,
        },
    },
    metrics::METRICS,
    peer_filter::{EthForkIdFilter, PeerFilter},
    rlpx::{
        connection::server::{ConnectionId, PeerConnection},
        p2p::Capability,
    },
    snap::peer_scheduler::{HedgeGuard, PeerRequestTuning, SnapInFlightGuard, SnapPeerScheduler},
    types::{Node, NodeError, NodeRecord},
    utils::distance,
};
use bytes::Bytes;
use ethrex_common::{H256, U256};
use ethrex_storage::Store;
use indexmap::IndexMap;
use rand::distributions::WeightedIndex;
use rand::prelude::Distribution;
use rand::seq::{IteratorRandom, SliceRandom};
use rustc_hash::FxHashSet;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorRef, ActorStart as _, Context, Handler, Response, send_message_on},
};
use std::{
    collections::VecDeque,
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_SCORE: i64 = 50;
const MIN_SCORE: i64 = -50;
/// Score assigned to peers who are acting maliciously (e.g., returning a node with wrong hash)
pub(crate) const MIN_SCORE_CRITICAL: i64 = MIN_SCORE * 3;
/// Score weight for the load balancing function.
const SCORE_WEIGHT: i64 = 1;
/// Weight for amount of requests being handled by the peer for the load balancing function.
const REQUESTS_WEIGHT: i64 = 1;
#[cfg(all(test, feature = "rocksdb"))]
pub(crate) static SELECTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Max amount of ongoing requests per peer.
const MAX_CONCURRENT_REQUESTS_PER_PEER: i64 = 100;
/// The target number of RLPx connections to reach.
pub const TARGET_PEERS: usize = 100;
/// Maximum number of ENRs to return in a FindNode response (discv4 compatible).
pub(crate) const MAX_NODES_IN_NEIGHBORS_PACKET: usize = 16;
/// Maximum number of ENRs to return in a discv5 FindNode response.
const MAX_ENRS_PER_FINDNODE_RESPONSE: usize = 16;

/// Number of k-buckets in the Kademlia routing table (one per bit of the 256-bit node ID).
const NUMBER_OF_BUCKETS: usize = 256;
/// Maximum number of contacts per k-bucket (Kademlia k parameter).
pub const MAX_NODES_PER_BUCKET: usize = 16;
/// Maximum number of replacement entries per k-bucket.
const MAX_REPLACEMENTS_PER_BUCKET: usize = 10;
/// Maximum number of entries in the flat connection candidate pool.
/// This pool is separate from the k-bucket routing table and retains
/// more contacts for RLPx connection initiation than the k-bucket
/// structure allows (256 × 16 = 4,096 vs this larger capacity).
/// 10K matches what Reth and Nethermind use for their candidate pools.
const MAX_CONNECTION_POOL_SIZE: usize = 10_000;
/// Maximum number of snap-capable ENR node IDs prioritized ahead of random contacts.
const MAX_SNAP_PRIORITY_POOL_SIZE: usize = 2_048;
/// How long a successful discv4 PONG proves a node at an IP. A proof exactly this
/// old is still valid.
pub const ENDPOINT_PROOF_TTL: Duration = Duration::from_secs(12 * 60 * 60);

/// A single k-bucket in the Kademlia routing table.
/// Each bucket stores contacts at a specific XOR distance range from the local node.
#[derive(Debug, Clone, Default)]
pub struct KBucket {
    pub(crate) contacts: Vec<(H256, Contact)>,
    pub(crate) replacements: Vec<(H256, Contact)>,
}

impl KBucket {
    /// Find a contact by node ID in the main list.
    fn get(&self, node_id: &H256) -> Option<&Contact> {
        self.contacts
            .iter()
            .find(|(id, _)| id == node_id)
            .map(|(_, c)| c)
    }

    /// Find a contact by node ID in either the main or replacement list.
    fn get_any(&self, node_id: &H256) -> Option<&Contact> {
        self.get(node_id).or_else(|| {
            self.replacements
                .iter()
                .find(|(id, _)| id == node_id)
                .map(|(_, c)| c)
        })
    }

    /// Find a mutable reference to a contact by node ID (main or replacement list).
    fn get_mut(&mut self, node_id: &H256) -> Option<&mut Contact> {
        if let Some((_, c)) = self.contacts.iter_mut().find(|(id, _)| id == node_id) {
            return Some(c);
        }
        self.replacements
            .iter_mut()
            .find(|(id, _)| id == node_id)
            .map(|(_, c)| c)
    }

    /// Check if a contact exists in this bucket (main or replacement list).
    fn contains(&self, node_id: &H256) -> bool {
        self.contacts.iter().any(|(id, _)| id == node_id)
            || self.replacements.iter().any(|(id, _)| id == node_id)
    }

    /// Insert a contact into the bucket. Returns true if inserted into main list.
    /// If the bucket is full, the contact is added to the replacement list instead.
    fn insert(&mut self, node_id: H256, contact: Contact) -> bool {
        if self.contacts.len() < MAX_NODES_PER_BUCKET {
            self.contacts.push((node_id, contact));
            true
        } else {
            self.insert_replacement(node_id, contact, Instant::now());
            false
        }
    }

    /// Add a contact to the replacement list. A full list makes room by dropping
    /// its oldest unvalidated entry; a list of validated replacements keeps them
    /// all and refuses the newcomer. Returns whether the contact was inserted.
    fn insert_replacement(&mut self, node_id: H256, contact: Contact, now: Instant) -> bool {
        if self.replacements.len() >= MAX_REPLACEMENTS_PER_BUCKET {
            let Some(idx) = self
                .replacements
                .iter()
                .position(|(_, c)| !c.was_validated(now))
            else {
                return false;
            };
            self.replacements.remove(idx);
        }
        self.replacements.push((node_id, contact));
        true
    }

    /// Remove a contact from either list, promoting a replacement if a main
    /// entry left. Returns whether anything was removed.
    fn remove_any(&mut self, node_id: &H256) -> bool {
        if self.contacts.iter().any(|(id, _)| id == node_id) {
            self.remove_and_promote(node_id);
            return true;
        }
        let before = self.replacements.len();
        self.replacements.retain(|(id, _)| id != node_id);
        self.replacements.len() != before
    }

    /// Main and replacement entries whose endpoint counts against `key`.
    fn endpoint_count(&self, key: DiversityKey) -> usize {
        self.contacts
            .iter()
            .chain(self.replacements.iter())
            .filter(|(_, c)| c.endpoint().diversity_key() == key)
            .count()
    }

    /// Whether one more entry at `endpoint` keeps this bucket within its allowance per
    /// public network or private host.
    fn admits_endpoint(&self, endpoint: &DiscoveryEndpoint) -> bool {
        self.endpoint_count(endpoint.diversity_key()) < MAX_BUCKET_PER_PREFIX
    }

    /// Whether one more contact of `origin` at `endpoint` fits this bucket: the endpoint
    /// must be reachable over UDP, and the bucket within its allowances per referrer, per
    /// endpoint location and per source, counting main and replacement entries together.
    fn admits(&self, origin: &ContactOrigin, endpoint: &DiscoveryEndpoint) -> bool {
        if endpoint.port == 0 {
            return false;
        }
        let entries = || self.contacts.iter().chain(self.replacements.iter());
        if let Some(sender) = origin.referrer()
            && entries()
                .filter(|(_, c)| c.origin.referrer() == Some(sender))
                .count()
                >= MAX_BUCKET_PER_SENDER
        {
            return false;
        }
        if !self.admits_endpoint(endpoint) {
            return false;
        }
        if let Some(source) = origin.source_key()
            && entries()
                .filter(|(_, c)| c.origin.source_key() == Some(source))
                .count()
                >= MAX_BUCKET_PER_PREFIX
        {
            return false;
        }
        true
    }

    /// Remove a contact from the main list and promote a replacement if available.
    /// Returns the promoted replacement's node ID, if any.
    fn remove_and_promote(&mut self, node_id: &H256) -> Option<H256> {
        let idx = self.contacts.iter().position(|(id, _)| id == node_id)?;
        self.contacts.remove(idx);
        if !self.replacements.is_empty() {
            let (replacement_id, replacement) = self.replacements.remove(0);
            self.contacts.push((replacement_id, replacement));
            Some(replacement_id)
        } else {
            None
        }
    }
}

/// Computes the bucket index for a node relative to the local node.
/// Uses XOR distance: bucket = floor(log2(XOR(local, remote))), i.e. the
/// position of the highest set bit minus 1.
/// Returns None for the local node itself (XOR = 0).
#[allow(clippy::arithmetic_side_effects)]
fn bucket_index(local_node_id: &H256, node_id: &H256) -> Option<usize> {
    let xor = *local_node_id ^ *node_id;
    let dist = U256::from_big_endian(xor.as_bytes());
    if dist.is_zero() {
        None
    } else {
        Some(dist.bits() - 1)
    }
}

/// Computes the raw XOR distance between two node IDs.
/// Used for comparing relative closeness: a is closer to target than b
/// iff xor_distance(target, a) < xor_distance(target, b).
pub(crate) fn xor_distance(a: &H256, b: &H256) -> H256 {
    *a ^ *b
}

/// Identifies which discovery protocol was used to find a contact.
/// This allows protocol-specific lookups to only query compatible contacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoveryProtocol {
    /// Contact discovered via discv4 protocol
    Discv4,
    /// Contact discovered via discv5 protocol
    Discv5,
}

/// Session information for discv5 protocol.
/// Contains symmetric keys derived from ECDH for message encryption/decryption.
pub use crate::discv5::session::Session;

/// The identifier a PONG must echo: the discv4 PING packet hash, or the discv5
/// request id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PingToken {
    V4(H256),
    V5(Bytes),
}

impl PingToken {
    /// The discv5 request id, if this is a discv5 token.
    pub fn into_v5(self) -> Option<Bytes> {
        match self {
            PingToken::V4(_) => None,
            PingToken::V5(req_id) => Some(req_id),
        }
    }

    pub fn protocol(&self) -> DiscoveryProtocol {
        match self {
            PingToken::V4(_) => DiscoveryProtocol::Discv4,
            PingToken::V5(_) => DiscoveryProtocol::Discv5,
        }
    }
}

impl DiscoveryProtocol {
    /// How long a PING of this protocol waits for its PONG.
    pub fn ping_response_timeout(self) -> Duration {
        match self {
            DiscoveryProtocol::Discv4 => crate::discv4::server::PING_RESPONSE_TIMEOUT,
            DiscoveryProtocol::Discv5 => crate::discv5::server::PING_RESPONSE_TIMEOUT,
        }
    }
}

/// A PING awaiting its PONG: what it carried, where it went and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPing {
    pub token: PingToken,
    pub endpoint: DiscoveryEndpoint,
    pub sent_at: Instant,
}

/// The last correlated PONG of one protocol: proof that the node answered at `endpoint`.
///
/// For discv4 this is the bond: requests from the node are served while a proof for
/// the sending IP is at most [`ENDPOINT_PROOF_TTL`] old. The port deliberately does not
/// count there, so a NAT rebinding the node's source port does not drop the bond; each
/// outstanding request is still bound to its exact destination socket. Relaying the
/// node's record to others does require the exact socket to be proven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointProof {
    pub endpoint: DiscoveryEndpoint,
    pub received_at: Instant,
}

/// A discv4 ENRRequest awaiting its ENRResponse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEnrRequest {
    pub request_hash: H256,
    pub endpoint: DiscoveryEndpoint,
    pub sent_at: Instant,
}

/// How long a discv4 ENRRequest waits for its response. ENRResponse carries no
/// expiration of its own.
pub const ENR_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// What a correlated PONG established, read from the same contact state that
/// accepted it.
#[derive(Debug, Clone)]
pub struct AcceptedPong {
    pub node: Node,
    pub cached_enr_seq: Option<u64>,
    /// The UDP source the PONG came from, which is the socket the PING went to.
    pub source: DiscoveryEndpoint,
    /// Whether a discv4 ENRRequest to this node is still outstanding.
    pub enr_request_outstanding: bool,
}

#[derive(Debug, Clone)]
pub struct Contact {
    pub node: Node,
    /// Whether this contact is reachable via discv4 protocol.
    pub is_discv4: bool,
    /// Whether this contact is reachable via discv5 protocol.
    pub is_discv5: bool,
    /// How the contact was learned; bounds the routing-bucket capacity it may use.
    pub origin: ContactOrigin,
    /// Outstanding discv4 PING, if any.
    pending_ping_v4: Option<PendingPing>,
    /// Outstanding discv5 PING, if any.
    pending_ping_v5: Option<PendingPing>,
    /// Last correlated discv4 PONG.
    proof_v4: Option<EndpointProof>,
    /// Last correlated discv5 PONG.
    proof_v5: Option<EndpointProof>,
    /// Outstanding discv4 ENRRequest, if any.
    enr_request: Option<PendingEnrRequest>,

    /// ENR associated with this contact, if it was provided by the peer.
    pub record: Option<NodeRecord>,
    /// This contact failed to respond our Ping.
    pub disposable: bool,
    /// Set to true after we send a successful ENRResponse to it.
    pub knows_us: bool,
    /// This is a known-bad peer (on another network, no matching capabilities, etc)
    pub unwanted: bool,
    /// Whether this contact's last known ENR made it through the consumer's
    /// [`PeerFilter`], or `None` while it has never been filtered.
    ///
    /// Unfiltered stays dialable: a contact discovered without an ENR never
    /// reaches the filter at all, and treating that as a rejection would leave
    /// it permanently untriable. That is why bootnodes, which arrive as bare
    /// endpoints, are dialable before they have published anything.
    pub passes_filter: Option<bool>,
}

impl Contact {
    /// The canonical UDP endpoint discovery traffic for this contact goes to.
    pub fn endpoint(&self) -> DiscoveryEndpoint {
        DiscoveryEndpoint::of_node(&self.node)
    }

    fn ping_slot(&self, protocol: DiscoveryProtocol) -> &Option<PendingPing> {
        match protocol {
            DiscoveryProtocol::Discv4 => &self.pending_ping_v4,
            DiscoveryProtocol::Discv5 => &self.pending_ping_v5,
        }
    }

    fn ping_slot_mut(&mut self, protocol: DiscoveryProtocol) -> &mut Option<PendingPing> {
        match protocol {
            DiscoveryProtocol::Discv4 => &mut self.pending_ping_v4,
            DiscoveryProtocol::Discv5 => &mut self.pending_ping_v5,
        }
    }

    fn proof_slot(&self, protocol: DiscoveryProtocol) -> &Option<EndpointProof> {
        match protocol {
            DiscoveryProtocol::Discv4 => &self.proof_v4,
            DiscoveryProtocol::Discv5 => &self.proof_v5,
        }
    }

    /// The outstanding PING of `protocol`, expired or not.
    pub fn pending_ping(&self, protocol: DiscoveryProtocol) -> Option<&PendingPing> {
        self.ping_slot(protocol).as_ref()
    }

    /// Whether a PING of `protocol` is outstanding and still within its deadline.
    pub fn has_pending_ping(&self, protocol: DiscoveryProtocol, now: Instant) -> bool {
        self.pending_ping(protocol).is_some_and(|pending| {
            now.saturating_duration_since(pending.sent_at) <= protocol.ping_response_timeout()
        })
    }

    /// Registers a PING sent to `endpoint` at `sent_at`. A PING to anything other
    /// than the contact's current endpoint is stale and ignored.
    pub fn record_ping_sent(
        &mut self,
        token: PingToken,
        endpoint: DiscoveryEndpoint,
        sent_at: Instant,
    ) {
        if endpoint != self.endpoint() {
            return;
        }
        let protocol = token.protocol();
        *self.ping_slot_mut(protocol) = Some(PendingPing {
            token,
            endpoint,
            sent_at,
        });
    }

    /// Accepts a PONG echoing `token` from `from` at `now`, consuming the matching
    /// PING exactly once and establishing proof of the endpoint at receipt time.
    ///
    /// A PONG with another token, or from any socket other than the one the PING went
    /// to, leaves the legitimate PING in place. An expired PING is removed.
    pub fn accept_pong(
        &mut self,
        token: &PingToken,
        from: DiscoveryEndpoint,
        now: Instant,
    ) -> bool {
        let protocol = token.protocol();
        let current = self.endpoint();
        let Some(pending) = self.ping_slot(protocol).as_ref() else {
            return false;
        };
        if pending.token != *token || pending.endpoint != from {
            return false;
        }
        if now.saturating_duration_since(pending.sent_at) > protocol.ping_response_timeout() {
            *self.ping_slot_mut(protocol) = None;
            return false;
        }
        if pending.endpoint != current {
            *self.ping_slot_mut(protocol) = None;
            return false;
        }
        *self.ping_slot_mut(protocol) = None;
        let proof = Some(EndpointProof {
            endpoint: from,
            received_at: now,
        });
        match protocol {
            DiscoveryProtocol::Discv4 => self.proof_v4 = proof,
            DiscoveryProtocol::Discv5 => self.proof_v5 = proof,
        }
        true
    }

    /// The proof of `protocol` for the contact's current IP, if at most
    /// [`ENDPOINT_PROOF_TTL`] old.
    pub fn live_proof(&self, protocol: DiscoveryProtocol, now: Instant) -> Option<&EndpointProof> {
        let ip = self.endpoint().ip;
        self.proof_slot(protocol).as_ref().filter(|proof| {
            proof.endpoint.ip == ip
                && now.saturating_duration_since(proof.received_at) <= ENDPOINT_PROOF_TTL
        })
    }

    /// Whether a live discv4 proof covers requests arriving from `ip`.
    pub fn has_live_proof_v4_from(&self, ip: IpAddr, now: Instant) -> bool {
        self.live_proof(DiscoveryProtocol::Discv4, now)
            .is_some_and(|proof| proof.endpoint.ip == ip.to_canonical())
    }

    /// Whether a PING of either protocol was answered recently from the contact's exact
    /// current socket. A discv4 bond alone survives a port change; this does not.
    pub fn has_proven_endpoint(&self, now: Instant) -> bool {
        let current = self.endpoint();
        [DiscoveryProtocol::Discv4, DiscoveryProtocol::Discv5]
            .into_iter()
            .filter_map(|protocol| self.live_proof(protocol, now))
            .any(|proof| proof.endpoint == current)
    }

    /// The contact's record, if it may be handed to other nodes: every UDP endpoint it
    /// advertises, in either address family, must be the contact's current one and have
    /// answered a PING recently. Relaying anything else would point strangers at an
    /// address nobody has shown to run a node. The contact holds one endpoint, so a
    /// record advertising two different ones is never relayed.
    pub fn relayable_record(&self, now: Instant) -> Option<&NodeRecord> {
        let current = self.endpoint();
        self.record.as_ref().filter(|record| {
            self.has_proven_endpoint(now)
                && record.udp_endpoints().is_ok_and(|advertised| {
                    !advertised.is_empty()
                        && advertised
                            .iter()
                            .all(|socket| DiscoveryEndpoint::from_socket(*socket) == current)
                })
        })
    }

    /// Whether any protocol currently proves the contact's endpoint.
    pub fn was_validated(&self, now: Instant) -> bool {
        self.live_proof(DiscoveryProtocol::Discv4, now).is_some()
            || self.live_proof(DiscoveryProtocol::Discv5, now).is_some()
    }

    /// When the contact's endpoint was last proven, by either protocol.
    pub fn validated_at(&self, now: Instant) -> Option<Instant> {
        let v4 = self
            .live_proof(DiscoveryProtocol::Discv4, now)
            .map(|p| p.received_at);
        let v5 = self
            .live_proof(DiscoveryProtocol::Discv5, now)
            .map(|p| p.received_at);
        v4.max(v5)
    }

    pub fn record_enr_request_sent(
        &mut self,
        request_hash: H256,
        endpoint: DiscoveryEndpoint,
        sent_at: Instant,
    ) {
        self.enr_request = Some(PendingEnrRequest {
            request_hash,
            endpoint,
            sent_at,
        });
    }

    /// The outstanding ENRRequest, expired or not.
    pub fn pending_enr_request(&self) -> Option<&PendingEnrRequest> {
        self.enr_request.as_ref()
    }

    /// Whether an ENRRequest is outstanding and still within its deadline. An
    /// unanswered request never blocks the next one beyond that.
    pub fn has_pending_enr_request(&self, now: Instant) -> bool {
        self.enr_request.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.sent_at) <= ENR_REQUEST_TIMEOUT
        })
    }

    /// Moves the contact to `node`'s endpoint. An IP change voids every proof and
    /// outstanding request; a port change voids the socket-bound requests and the
    /// discv5 proof, while the discv4 bond, keyed by IP, survives.
    pub fn move_endpoint(&mut self, node: Node) {
        let old = self.endpoint();
        let new = DiscoveryEndpoint::of_node(&node);
        self.node = node;
        if old == new {
            return;
        }
        self.pending_ping_v4 = None;
        self.pending_ping_v5 = None;
        self.enr_request = None;
        self.proof_v5 = None;
        if old.ip != new.ip {
            self.proof_v4 = None;
        }
    }
}

impl Contact {
    pub fn new(node: Node, protocol: DiscoveryProtocol) -> Self {
        Self::with_origin(node, protocol, ContactOrigin::Configured)
    }

    pub fn with_origin(node: Node, protocol: DiscoveryProtocol, origin: ContactOrigin) -> Self {
        Self {
            node,
            is_discv4: protocol == DiscoveryProtocol::Discv4,
            is_discv5: protocol == DiscoveryProtocol::Discv5,
            origin,
            pending_ping_v4: None,
            pending_ping_v5: None,
            proof_v4: None,
            proof_v5: None,
            enr_request: None,
            record: None,
            disposable: false,
            knows_us: true,
            unwanted: false,
            passes_filter: None,
        }
    }

    /// Check if this contact supports the given protocol.
    pub fn supports_protocol(&self, protocol: DiscoveryProtocol) -> bool {
        match protocol {
            DiscoveryProtocol::Discv4 => self.is_discv4,
            DiscoveryProtocol::Discv5 => self.is_discv5,
        }
    }

    /// Mark this contact as supporting the given protocol.
    pub fn add_protocol(&mut self, protocol: DiscoveryProtocol) {
        match protocol {
            DiscoveryProtocol::Discv4 => self.is_discv4 = true,
            DiscoveryProtocol::Discv5 => self.is_discv5 = true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PeerData {
    pub node: Node,
    pub record: Option<NodeRecord>,
    pub supported_capabilities: Vec<Capability>,
    /// The one version per protocol that this connection actually speaks, as settled by
    /// the `Hello` exchange. Peer selection must filter on this rather than on
    /// `supported_capabilities`: a peer advertising both snap/1 and snap/2 negotiates
    /// snap/2, and snap/2 rejects the snap/1-only `GetTrieNodes`/`TrieNodes` codes
    /// (EIP-8189). `supported_capabilities` stays the full advertised list because
    /// `admin_peers` reports it.
    pub negotiated_capabilities: Vec<Capability>,
    /// The eth version in force for this session: the highest version both sides
    /// advertised. Message shapes on the wire must be chosen from this and never
    /// from `supported_capabilities`, which is only what the peer offered and may
    /// name versions we did not advertise back.
    pub negotiated_eth: Option<Capability>,
    /// Set to true if the connection is inbound (aka the connection was started by the peer and not by this node)
    /// It is only valid as long as is_connected is true
    pub is_connection_inbound: bool,
    /// communication channels between the peer data and its active connection
    pub connection: Option<PeerConnection>,
    /// The connection this entry was registered for. Only that connection's
    /// `remove_peer` removes the entry.
    connection_id: Option<ConnectionId>,
    /// Strictly monotonic session sequence assigned by [`PeerTableServer`] when this
    /// connection is registered, used by `TxBroadcaster` to reject stale interleaved
    /// registrations, marks, and removals across rapid reconnects.
    broadcaster_session_id: Option<u64>,
    /// This tracks the score of a peer
    score: i64,
    /// Track the amount of concurrent requests this peer is handling
    requests: i64,
    /// Timestamp (seconds since UNIX epoch) of the last successful response from this peer
    pub last_response_time: Option<u64>,
}

impl PeerData {
    pub fn new(
        node: Node,
        record: Option<NodeRecord>,
        connection: Option<PeerConnection>,
        capabilities: Vec<Capability>,
        negotiated_eth: Option<Capability>,
    ) -> Self {
        Self {
            node,
            record,
            supported_capabilities: capabilities,
            negotiated_capabilities: Vec::new(),
            negotiated_eth,
            is_connection_inbound: false,
            connection,
            connection_id: None,
            broadcaster_session_id: None,
            score: Default::default(),
            requests: Default::default(),
            last_response_time: None,
        }
    }
}

/// Diagnostic snapshot of a peer's state, used by admin RPC endpoints.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PeerDiagnostics {
    pub peer_id: H256,
    pub score: i64,
    pub inflight_requests: i64,
    pub eligible: bool,
    pub capabilities: Vec<String>,
    pub ip: IpAddr,
    pub client_version: String,
    pub connection_direction: String,
    pub last_response_time: Option<u64>,
}

/// Result of contact validation.
#[derive(Debug, Clone)]
pub enum ContactValidation {
    Valid(Box<Contact>),
    InvalidContact,
    UnknownContact,
    IpMismatch,
}

/// Reservation handle for a peer request slot.
///
/// **Contract:** when a `RequestPermit` exists, the `requests` counter for
/// its peer has been incremented by one. Dropping the permit releases the
/// slot via a fire-and-forget `DecRequests` message. The handler that
/// returns the permit also bumps the counter atomically under `&mut self`,
/// so selection and reservation cannot be observed out of order.
///
/// The permit must travel with whatever code owns the outstanding request —
/// move it into spawned tasks, send it through channels alongside results,
/// etc. Dropping early releases the slot early.
#[must_use = "dropping this permit immediately releases the peer's request slot"]
pub struct RequestPermit {
    peer_table: PeerTable,
    peer_id: H256,
    connection_id: Option<ConnectionId>,
}

/// Outcome of atomically registering an established peer connection against `target_peers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterPeerOutcome {
    Registered(u64),
    AlreadyConnected,
    TooManyPeers,
}

/// A peer picked for one request: its node id, a live connection, the permit
/// holding its request slot, and the capabilities it advertised — the last so
/// callers can derive the negotiated protocol version where the wire format
/// depends on it (receipts differ between eth/69 and eth/70).
pub type SelectedPeer = (H256, PeerConnection, RequestPermit, Vec<Capability>);

/// A snap peer selected by [`SnapPeerScheduler`] with its adaptive tuning and RAII guards.
pub type SnapPeerSelection = (
    H256,
    PeerConnection,
    RequestPermit,
    PeerRequestTuning,
    SnapInFlightGuard,
);

/// A strictly higher-ranked snap peer selected for straggler hedging.
pub type SnapHedgeSelection = (
    H256,
    PeerConnection,
    RequestPermit,
    PeerRequestTuning,
    SnapInFlightGuard,
    HedgeGuard,
);

impl RequestPermit {
    pub(crate) fn new(peer_table: PeerTable, peer_id: H256) -> Self {
        Self {
            peer_table,
            peer_id,
            connection_id: None,
        }
    }

    pub(crate) fn for_connection(
        peer_table: PeerTable,
        peer_id: H256,
        connection_id: Option<ConnectionId>,
    ) -> Self {
        Self {
            peer_table,
            peer_id,
            connection_id,
        }
    }
}

impl std::fmt::Debug for RequestPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestPermit")
            .field("peer_id", &self.peer_id)
            .finish_non_exhaustive()
    }
}

impl Drop for RequestPermit {
    fn drop(&mut self) {
        // Fire-and-forget. If the actor mailbox is closed, p2p is already
        // shutting down — the lost decrement is a non-issue.
        if let Some(connection_id) = self.connection_id {
            let _ = self
                .peer_table
                .dec_requests_for_connection(self.peer_id, connection_id);
        } else {
            let _ = self.peer_table.dec_requests(self.peer_id);
        }
    }
}

pub type ConnectedPeer = (H256, PeerConnection, Option<Capability>, Option<u64>);

#[protocol]
pub trait PeerTableServerProtocol: Send + Sync {
    // Send (cast) methods
    fn new_contacts(&self, nodes: Vec<Node>, protocol: DiscoveryProtocol)
    -> Result<(), ActorError>;
    fn new_contact_records(&self, node_records: Vec<NodeRecord>) -> Result<(), ActorError>;
    /// Re-enqueues previously tried, still-disconnected, filter-passing snap-capable contacts
    /// back into the snap priority dial queue so DNS discovery wraparound can retry peers whose
    /// slots opened up without waiting for a full random connection-pool cycle.
    fn requeue_snap_candidates(&self) -> Result<(), ActorError>;
    /// Removes `node_id`'s entry if it was registered for `connection_id`.
    fn remove_peer(&self, node_id: H256, connection_id: ConnectionId) -> Result<(), ActorError>;
    fn dec_requests(&self, node_id: H256) -> Result<(), ActorError>;
    fn dec_requests_for_connection(
        &self,
        node_id: H256,
        connection_id: ConnectionId,
    ) -> Result<(), ActorError>;
    fn set_unwanted(&self, node_id: H256) -> Result<(), ActorError>;
    fn record_success(&self, node_id: H256) -> Result<(), ActorError>;
    fn record_failure(&self, node_id: H256) -> Result<(), ActorError>;
    fn record_critical_failure(&self, node_id: H256) -> Result<(), ActorError>;
    /// Registers a PING that was sent to `endpoint` at `sent_at`. Queued before the
    /// discovery actor handles anything else, so it is always applied before the
    /// matching PONG is checked.
    fn record_ping_sent(
        &self,
        node_id: H256,
        token: PingToken,
        endpoint: DiscoveryEndpoint,
        sent_at: Instant,
    ) -> Result<(), ActorError>;
    fn record_enr_request_sent(
        &self,
        node_id: H256,
        request_hash: H256,
        endpoint: DiscoveryEndpoint,
        sent_at: Instant,
    ) -> Result<(), ActorError>;
    fn set_disposable(&self, node_id: H256) -> Result<(), ActorError>;
    fn mark_knows_us(&self, node_id: H256) -> Result<(), ActorError>;
    fn prune_table(&self) -> Result<(), ActorError>;
    fn disconnect_non_snap_peers(&self) -> Result<(), ActorError>;
    fn shutdown(&self) -> Result<(), ActorError>;

    // Request (call) methods
    /// Registers an established connection to `node`, unless the node already has
    /// one. Returns `Some(broadcaster_session_id)` (a strictly monotonic per-server
    /// sequence) when registered, or `None` if a connection is already listed.
    #[allow(clippy::too_many_arguments)]
    fn new_connected_peer(
        &self,
        node: Node,
        connection: PeerConnection,
        connection_id: ConnectionId,
        capabilities: Vec<Capability>,
        negotiated_capabilities: Vec<Capability>,
        negotiated_eth: Option<Capability>,
        is_inbound: bool,
    ) -> Response<Option<u64>>;
    /// Atomically checks both duplicate peer ID and `target_peers` capacity before registering.
    #[allow(clippy::too_many_arguments)]
    fn try_register_connected_peer(
        &self,
        node: Node,
        connection: PeerConnection,
        connection_id: ConnectionId,
        capabilities: Vec<Capability>,
        negotiated_capabilities: Vec<Capability>,
        negotiated_eth: Option<Capability>,
        is_inbound: bool,
    ) -> Response<RegisterPeerOutcome>;
    fn peer_count(&self) -> Response<usize>;
    fn remaining_peer_slots(&self) -> Response<usize>;
    fn peer_count_by_capabilities(&self, capabilities: Vec<Capability>) -> Response<usize>;
    fn target_reached(&self) -> Response<bool>;
    fn target_peers_reached(&self) -> Response<bool>;
    fn target_peers_completion(&self) -> Response<f64>;
    fn get_contact_to_initiate(&self) -> Response<Option<Box<Contact>>>;
    fn get_contact_for_enr_lookup(&self) -> Response<Option<Box<Contact>>>;
    fn get_closest_from_pool(&self, target: H256, count: usize) -> Response<Vec<(H256, Node)>>;
    fn get_contact(&self, node_id: H256) -> Response<Option<Box<Contact>>>;
    fn get_contact_to_revalidate(
        &self,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
    ) -> Response<Option<Box<Contact>>>;
    fn get_best_peer(
        &self,
        capabilities: Vec<Capability>,
    ) -> Response<Option<(H256, PeerConnection, RequestPermit)>>;
    fn get_best_peer_excluding(
        &self,
        capabilities: Vec<Capability>,
        excluded: Vec<H256>,
    ) -> Response<Option<(H256, PeerConnection, RequestPermit)>>;
    fn get_best_n_peers(
        &self,
        capabilities: Vec<Capability>,
        n: usize,
    ) -> Response<Vec<(H256, PeerConnection, RequestPermit)>>;
    /// Selects the highest-ranked eligible snap peer using [`SnapPeerScheduler`],
    /// atomically reserving both the peer table request permit and scheduler slot.
    fn get_snap_peer(
        &self,
        capabilities: Vec<Capability>,
        scheduler: Arc<SnapPeerScheduler>,
        excluded: Vec<H256>,
    ) -> Response<Option<SnapPeerSelection>>;
    /// Selects a strictly higher-ranked peer than `primary_peer` to hedge a lingering snap request.
    fn get_snap_hedge_peer(
        &self,
        capabilities: Vec<Capability>,
        scheduler: Arc<SnapPeerScheduler>,
        primary_peer: H256,
    ) -> Response<Option<SnapHedgeSelection>>;
    /// Read-only predicate: is there any eligible peer matching `capabilities`?
    /// Does not reserve a slot; use for capacity/rotation probes only.
    fn has_eligible_peer(&self, capabilities: Vec<Capability>) -> Response<bool>;
    fn get_score(&self, node_id: H256) -> Response<i64>;
    fn get_connected_nodes(&self) -> Response<Vec<Node>>;
    /// Every connected peer with the eth version negotiated for its session and its connection id.
    fn get_connected_peers(&self) -> Response<Vec<ConnectedPeer>>;
    /// Admits a node that contacted us directly. If that gave it a routing-table contact
    /// it did not have, returns the node the contact now holds, for the caller to bond
    /// with. Its endpoint may differ from the one the node contacted us from.
    fn insert_if_new(&self, node: Node, protocol: DiscoveryProtocol) -> Response<Option<Node>>;
    /// Checks a discv4 request from `node_id` at `sender_ip` against its bond.
    fn validate_contact(&self, node_id: H256, sender_ip: IpAddr) -> Response<ContactValidation>;
    /// Validates a PONG against the outstanding PING of the token's protocol and, on
    /// success, records the endpoint proof, all in one step.
    fn record_pong_received(
        &self,
        node_id: H256,
        token: PingToken,
        from: DiscoveryEndpoint,
    ) -> Response<Option<AcceptedPong>>;
    /// Validates and conditionally stores a discv4 ENRResponse. Returns whether the
    /// record is now the one the contact holds.
    fn accept_enr_response(
        &self,
        node_id: H256,
        from: DiscoveryEndpoint,
        request_hash: H256,
        record: NodeRecord,
    ) -> Response<bool>;
    /// Admits verified discovery candidates learned with `origin` and returns the
    /// records and endpoints the table retains for those it kept.
    fn admit_discovery_batch(
        &self,
        origin: ContactOrigin,
        protocol: DiscoveryProtocol,
        candidates: Vec<VerifiedCandidate>,
    ) -> Response<Vec<AdmittedContact>>;
    /// Applies records verified as their owners' that name no endpoint. Such a record
    /// can only update a node the table already holds, never introduce one.
    fn refresh_known_records(&self, records: Vec<(H256, NodeRecord)>) -> Response<usize>;
    fn get_closest_nodes(&self, node_id: H256) -> Response<Vec<Node>>;
    fn get_nodes_at_distances(&self, distances: Vec<u32>) -> Response<Vec<NodeRecord>>;
    fn get_peers_data(&self) -> Response<Vec<PeerData>>;
    fn get_random_peer(&self, capabilities: Vec<Capability>) -> Response<Option<SelectedPeer>>;
    fn get_peer_diagnostics(&self) -> Response<Vec<PeerDiagnostics>>;
    fn get_peer_connection(&self, peer_id: H256) -> Response<Option<PeerConnection>>;
}

pub struct PeerTableServer {
    local_node_id: H256,
    buckets: Vec<KBucket>,
    peers: IndexMap<H256, PeerData>,
    already_tried_peers: FxHashSet<H256>,
    target_peers: usize,
    /// What this consumer requires of a discovered peer. Judged as each ENR
    /// arrives, over either discovery protocol; the answer is cached on the
    /// contact as [`Contact::passes_filter`].
    filter: Box<dyn PeerFilter>,
    /// Flat pool of discovered contacts for RLPx connection initiation.
    /// Decoupled from the k-bucket routing table so that connection initiation
    /// has access to a much larger candidate pool than the k-bucket structure
    /// allows (k-buckets: 256 × 16 = 4,096 max; this pool: up to 10,000).
    /// K-buckets are still used for all Kademlia protocol operations. Every
    /// routing-table contact is also a pool entry.
    connection_pool: IndexMap<H256, PoolEntry>,
    /// Resident pool entries per referrer and network, kept in step with
    /// [`Self::connection_pool`].
    pool_counters: PoolCounters,
    /// FIFO priority queue of fork-valid ENRs advertising the `snap` capability so
    /// outbound dialing connects to productive snap peers first during bootstrap.
    snap_priority_pool: VecDeque<H256>,
    /// O(1) membership index mirroring [`Self::snap_priority_pool`] to avoid duplicate entries.
    snap_priority_set: FxHashSet<H256>,
    /// Bounded index of known fork-valid snap-capable node IDs so DNS wraparound can re-queue
    /// eligible snap candidates retained in [`Self::connection_pool`] even if evicted from a
    /// full K-bucket.
    known_snap_candidates: IndexMap<H256, ()>,
    /// Strictly monotonic sequence assigned on every accepted `new_connected_peer` call.
    next_broadcaster_session_id: u64,
}

// Hand-written because `Box<dyn PeerFilter>` is not `Debug`, and requiring that
// of every consumer's filter buys less than keeping the actor's state printable.
impl std::fmt::Debug for PeerTableServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerTableServer")
            .field("local_node_id", &self.local_node_id)
            .field("peers", &self.peers)
            .field("already_tried_peers", &self.already_tried_peers)
            .field("target_peers", &self.target_peers)
            .field("connection_pool", &self.connection_pool)
            .finish_non_exhaustive()
    }
}

#[actor(protocol = PeerTableServerProtocol)]
impl PeerTableServer {
    /// Spawn a peer table for an Ethereum L1 node, screening every ENR it sees
    /// for an EIP-2124 fork id compatible with our chain.
    ///
    /// A contact discovered without an ENR is never screened and stays dialable,
    /// so bootnodes are usable before they have published anything. See
    /// [`Self::spawn_with_filter`] for consumers on other networks.
    pub fn spawn(local_node_id: H256, target_peers: usize, store: Store) -> PeerTable {
        Self::spawn_with_filter(local_node_id, target_peers, EthForkIdFilter::new(store))
    }

    pub fn spawn_with_filter(
        local_node_id: H256,
        target_peers: usize,
        filter: impl PeerFilter + 'static,
    ) -> PeerTable {
        PeerTableServer::new(local_node_id, target_peers, Box::new(filter)).start()
    }

    pub(crate) fn new(
        local_node_id: H256,
        target_peers: usize,
        filter: Box<dyn PeerFilter>,
    ) -> Self {
        Self {
            local_node_id,
            buckets: vec![KBucket::default(); NUMBER_OF_BUCKETS],
            peers: Default::default(),
            already_tried_peers: Default::default(),
            target_peers,
            filter,
            connection_pool: IndexMap::with_capacity(MAX_CONNECTION_POOL_SIZE),
            pool_counters: PoolCounters::default(),
            snap_priority_pool: VecDeque::new(),
            snap_priority_set: FxHashSet::default(),
            known_snap_candidates: IndexMap::new(),
            next_broadcaster_session_id: 0,
        }
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        send_message_on(
            ctx.clone(),
            tokio::signal::ctrl_c(),
            peer_table_server_protocol::Shutdown,
        );
    }

    // === Send handlers ===

    #[send_handler]
    async fn handle_new_contacts(
        &mut self,
        msg: peer_table_server_protocol::NewContacts,
        _ctx: &Context<Self>,
    ) {
        self.do_new_contacts(msg.nodes, msg.protocol).await;
    }

    #[send_handler]
    async fn handle_new_contact_records(
        &mut self,
        msg: peer_table_server_protocol::NewContactRecords,
        _ctx: &Context<Self>,
    ) {
        self.do_new_contact_records(msg.node_records).await;
    }

    #[send_handler]
    async fn handle_requeue_snap_candidates(
        &mut self,
        _msg: peer_table_server_protocol::RequeueSnapCandidates,
        _ctx: &Context<Self>,
    ) {
        self.do_requeue_snap_candidates();
    }

    #[request_handler]
    async fn handle_new_connected_peer(
        &mut self,
        msg: peer_table_server_protocol::NewConnectedPeer,
        _ctx: &Context<Self>,
    ) -> Option<u64> {
        let new_peer_id = msg.node.node_id();
        if self.peers.contains_key(&new_peer_id) {
            return None;
        }
        self.next_broadcaster_session_id = self.next_broadcaster_session_id.saturating_add(1);
        let session_id = self.next_broadcaster_session_id;
        let mut new_peer = PeerData::new(
            msg.node,
            None,
            Some(msg.connection),
            msg.capabilities,
            msg.negotiated_eth,
        );
        new_peer.negotiated_capabilities = msg.negotiated_capabilities;
        new_peer.is_connection_inbound = msg.is_inbound;
        new_peer.connection_id = Some(msg.connection_id);
        new_peer.broadcaster_session_id = Some(session_id);
        self.peers.insert(new_peer_id, new_peer);
        Some(session_id)
    }

    #[request_handler]
    async fn handle_try_register_connected_peer(
        &mut self,
        msg: peer_table_server_protocol::TryRegisterConnectedPeer,
        _ctx: &Context<Self>,
    ) -> RegisterPeerOutcome {
        let new_peer_id = msg.node.node_id();
        if self.peers.contains_key(&new_peer_id) {
            return RegisterPeerOutcome::AlreadyConnected;
        }
        if self.peers.len() >= self.target_peers {
            return RegisterPeerOutcome::TooManyPeers;
        }
        self.next_broadcaster_session_id = self.next_broadcaster_session_id.saturating_add(1);
        let session_id = self.next_broadcaster_session_id;
        let mut new_peer = PeerData::new(
            msg.node,
            None,
            Some(msg.connection),
            msg.capabilities,
            msg.negotiated_eth,
        );
        new_peer.negotiated_capabilities = msg.negotiated_capabilities;
        new_peer.is_connection_inbound = msg.is_inbound;
        new_peer.connection_id = Some(msg.connection_id);
        new_peer.broadcaster_session_id = Some(session_id);
        self.peers.insert(new_peer_id, new_peer);
        RegisterPeerOutcome::Registered(session_id)
    }

    #[send_handler]
    async fn handle_remove_peer(
        &mut self,
        msg: peer_table_server_protocol::RemovePeer,
        _ctx: &Context<Self>,
    ) {
        // The entry belongs to the connection that registered it. Another connection to
        // the same node, such as a refused duplicate, leaves the entry alone.
        if let Some(peer) = self.peers.get(&msg.node_id)
            && peer.connection_id == Some(msg.connection_id)
        {
            self.peers.swap_remove(&msg.node_id);
        }
    }

    #[send_handler]
    async fn handle_dec_requests(
        &mut self,
        msg: peer_table_server_protocol::DecRequests,
        _ctx: &Context<Self>,
    ) {
        self.peers.entry(msg.node_id).and_modify(|peer_data| {
            if peer_data.requests <= 0 {
                // Expected under the reconnect race (stale permit fires
                // after remove_peer + new_connected_peer), self-heals.
                // Otherwise points to a bookkeeping bug worth chasing.
                tracing::debug!(
                    peer_id = ?msg.node_id,
                    requests = peer_data.requests,
                    "dec_requests with counter already <= 0",
                );
            }
            peer_data.requests = peer_data.requests.saturating_sub(1).max(0)
        });
    }

    #[send_handler]
    async fn handle_dec_requests_for_connection(
        &mut self,
        msg: peer_table_server_protocol::DecRequestsForConnection,
        _ctx: &Context<Self>,
    ) {
        if let Some(peer_data) = self.peers.get_mut(&msg.node_id)
            && peer_data.connection_id == Some(msg.connection_id)
        {
            peer_data.requests = peer_data.requests.saturating_sub(1).max(0);
        }
    }

    #[send_handler]
    async fn handle_set_unwanted(
        &mut self,
        msg: peer_table_server_protocol::SetUnwanted,
        _ctx: &Context<Self>,
    ) {
        if let Some(entry) = self.connection_pool.get_mut(&msg.node_id) {
            entry.unwanted = true;
        }
        if let Some(contact) = self.get_contact_mut(&msg.node_id) {
            contact.unwanted = true;
        }
        self.forget_snap_candidate(&msg.node_id);
    }

    #[send_handler]
    #[allow(clippy::arithmetic_side_effects)]
    async fn handle_record_success(
        &mut self,
        msg: peer_table_server_protocol::RecordSuccess,
        _ctx: &Context<Self>,
    ) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.peers.entry(msg.node_id).and_modify(|peer_data| {
            peer_data.score = (peer_data.score + 1).min(MAX_SCORE);
            peer_data.last_response_time = Some(now);
        });
    }

    #[send_handler]
    #[allow(clippy::arithmetic_side_effects)]
    async fn handle_record_failure(
        &mut self,
        msg: peer_table_server_protocol::RecordFailure,
        _ctx: &Context<Self>,
    ) {
        self.peers
            .entry(msg.node_id)
            .and_modify(|peer_data| peer_data.score = (peer_data.score - 1).max(MIN_SCORE));
    }

    #[send_handler]
    async fn handle_record_critical_failure(
        &mut self,
        msg: peer_table_server_protocol::RecordCriticalFailure,
        _ctx: &Context<Self>,
    ) {
        self.peers
            .entry(msg.node_id)
            .and_modify(|peer_data| peer_data.score = MIN_SCORE_CRITICAL);
    }

    #[send_handler]
    async fn handle_record_ping_sent(
        &mut self,
        msg: peer_table_server_protocol::RecordPingSent,
        _ctx: &Context<Self>,
    ) {
        if let Some(contact) = self.get_contact_mut(&msg.node_id) {
            contact.record_ping_sent(msg.token, msg.endpoint, msg.sent_at);
        }
    }

    #[send_handler]
    async fn handle_record_enr_request_sent(
        &mut self,
        msg: peer_table_server_protocol::RecordEnrRequestSent,
        _ctx: &Context<Self>,
    ) {
        self.do_record_enr_request_sent(msg.node_id, msg.request_hash, msg.endpoint, msg.sent_at);
    }

    #[send_handler]
    async fn handle_set_disposable(
        &mut self,
        msg: peer_table_server_protocol::SetDisposable,
        _ctx: &Context<Self>,
    ) {
        if let Some(contact) = self.get_contact_mut(&msg.node_id) {
            contact.disposable = true;
        }
    }

    #[send_handler]
    async fn handle_mark_knows_us(
        &mut self,
        msg: peer_table_server_protocol::MarkKnowsUs,
        _ctx: &Context<Self>,
    ) {
        if let Some(contact) = self.get_contact_mut(&msg.node_id) {
            contact.knows_us = true;
        }
    }

    #[send_handler]
    async fn handle_prune_table(
        &mut self,
        _msg: peer_table_server_protocol::PruneTable,
        _ctx: &Context<Self>,
    ) {
        self.prune();
    }

    #[send_handler]
    async fn handle_disconnect_non_snap_peers(
        &mut self,
        _msg: peer_table_server_protocol::DisconnectNonSnapPeers,
        _ctx: &Context<Self>,
    ) {
        let to_disconnect: Vec<(H256, PeerConnection)> = self
            .peers
            .iter()
            .filter(|(_, peer)| {
                !peer
                    .negotiated_capabilities
                    .iter()
                    .any(|cap| cap.protocol() == "snap")
            })
            .filter_map(|(node_id, peer)| peer.connection.clone().map(|conn| (*node_id, conn)))
            .collect();
        for (node_id, mut conn) in to_disconnect {
            self.already_tried_peers.remove(&node_id);
            let _ = conn
                .outgoing_message(crate::rlpx::message::Message::Disconnect(
                    crate::rlpx::p2p::DisconnectMessage {
                        reason: Some(crate::rlpx::p2p::DisconnectReason::DisconnectRequested),
                    },
                ))
                .await;
        }
    }

    #[send_handler]
    async fn handle_shutdown(
        &mut self,
        _msg: peer_table_server_protocol::Shutdown,
        ctx: &Context<Self>,
    ) {
        ctx.stop();
    }

    // === Request handlers ===

    #[request_handler]
    async fn handle_peer_count(
        &mut self,
        _msg: peer_table_server_protocol::PeerCount,
        _ctx: &Context<Self>,
    ) -> usize {
        self.peers.len()
    }

    #[request_handler]
    async fn handle_remaining_peer_slots(
        &mut self,
        _msg: peer_table_server_protocol::RemainingPeerSlots,
        _ctx: &Context<Self>,
    ) -> usize {
        self.target_peers.saturating_sub(self.peers.len())
    }

    #[request_handler]
    async fn handle_peer_count_by_capabilities(
        &mut self,
        msg: peer_table_server_protocol::PeerCountByCapabilities,
        _ctx: &Context<Self>,
    ) -> usize {
        self.do_peer_count_by_capabilities(msg.capabilities)
    }

    #[request_handler]
    async fn handle_target_reached(
        &mut self,
        _msg: peer_table_server_protocol::TargetReached,
        _ctx: &Context<Self>,
    ) -> bool {
        self.peers.len() >= self.target_peers
    }

    #[request_handler]
    async fn handle_target_peers_reached(
        &mut self,
        _msg: peer_table_server_protocol::TargetPeersReached,
        _ctx: &Context<Self>,
    ) -> bool {
        self.peers.len() >= self.target_peers
    }

    #[request_handler]
    #[allow(clippy::as_conversions)]
    async fn handle_target_peers_completion(
        &mut self,
        _msg: peer_table_server_protocol::TargetPeersCompletion,
        _ctx: &Context<Self>,
    ) -> f64 {
        self.peers.len() as f64 / self.target_peers as f64
    }

    #[request_handler]
    async fn handle_get_contact_to_initiate(
        &mut self,
        _msg: peer_table_server_protocol::GetContactToInitiate,
        _ctx: &Context<Self>,
    ) -> Option<Box<Contact>> {
        self.do_get_contact_to_initiate().map(Box::new)
    }

    #[request_handler]
    async fn handle_get_closest_from_pool(
        &mut self,
        msg: peer_table_server_protocol::GetClosestFromPool,
        _ctx: &Context<Self>,
    ) -> Vec<(H256, Node)> {
        self.do_get_closest_from_pool(msg.target, msg.count)
    }

    #[request_handler]
    async fn handle_get_contact_for_enr_lookup(
        &mut self,
        _msg: peer_table_server_protocol::GetContactForEnrLookup,
        _ctx: &Context<Self>,
    ) -> Option<Box<Contact>> {
        self.do_get_contact_for_enr_lookup().map(Box::new)
    }

    #[request_handler]
    async fn handle_get_contact(
        &mut self,
        msg: peer_table_server_protocol::GetContact,
        _ctx: &Context<Self>,
    ) -> Option<Box<Contact>> {
        self.get_contact(&msg.node_id).cloned().map(Box::new)
    }

    #[request_handler]
    async fn handle_get_contact_to_revalidate(
        &mut self,
        msg: peer_table_server_protocol::GetContactToRevalidate,
        _ctx: &Context<Self>,
    ) -> Option<Box<Contact>> {
        self.do_get_contact_to_revalidate(msg.revalidation_interval, msg.protocol)
    }

    #[request_handler]
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
    async fn handle_get_best_peer(
        &mut self,
        msg: peer_table_server_protocol::GetBestPeer,
        ctx: &Context<Self>,
    ) -> Option<(H256, PeerConnection, RequestPermit)> {
        #[cfg(all(test, feature = "rocksdb"))]
        SELECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (peer_id, conn) = self.do_get_best_peer(&msg.capabilities)?;
        self.peers
            .get_mut(&peer_id)
            .expect("peer returned by do_get_best_peer must be present in self.peers")
            .requests += 1;
        Some((peer_id, conn, RequestPermit::new(ctx.actor_ref(), peer_id)))
    }

    #[request_handler]
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
    async fn handle_get_best_peer_excluding(
        &mut self,
        msg: peer_table_server_protocol::GetBestPeerExcluding,
        ctx: &Context<Self>,
    ) -> Option<(H256, PeerConnection, RequestPermit)> {
        let (peer_id, conn) = self.do_get_best_peer_excluding(&msg.capabilities, &msg.excluded)?;
        self.peers
            .get_mut(&peer_id)
            .expect("peer returned by do_get_best_peer_excluding must be present in self.peers")
            .requests += 1;
        Some((peer_id, conn, RequestPermit::new(ctx.actor_ref(), peer_id)))
    }

    #[request_handler]
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
    async fn handle_get_best_n_peers(
        &mut self,
        msg: peer_table_server_protocol::GetBestNPeers,
        ctx: &Context<Self>,
    ) -> Vec<(H256, PeerConnection, RequestPermit)> {
        let picks = self.do_get_best_n_peers(&msg.capabilities, msg.n);
        let mut out = Vec::with_capacity(picks.len());
        for (peer_id, conn) in picks {
            self.peers
                .get_mut(&peer_id)
                .expect("peer returned by do_get_best_n_peers must be present in self.peers")
                .requests += 1;
            out.push((peer_id, conn, RequestPermit::new(ctx.actor_ref(), peer_id)));
        }
        out
    }

    #[request_handler]
    async fn handle_get_snap_peer(
        &mut self,
        msg: peer_table_server_protocol::GetSnapPeer,
        ctx: &Context<Self>,
    ) -> Option<SnapPeerSelection> {
        #[cfg(all(test, feature = "rocksdb"))]
        SELECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidates = self.snap_candidate_ids(&msg.capabilities, &msg.excluded);
        let (peer_id, tuning, guard) = msg.scheduler.select_peer(&candidates, Instant::now())?;
        let peer_data = self.peers.get_mut(&peer_id)?;
        let conn = peer_data.connection.clone()?;
        let connection_id = peer_data.connection_id;
        peer_data.requests = peer_data.requests.saturating_add(1);
        Some((
            peer_id,
            conn,
            RequestPermit::for_connection(ctx.actor_ref(), peer_id, connection_id),
            tuning,
            guard,
        ))
    }

    #[request_handler]
    async fn handle_get_snap_hedge_peer(
        &mut self,
        msg: peer_table_server_protocol::GetSnapHedgePeer,
        ctx: &Context<Self>,
    ) -> Option<SnapHedgeSelection> {
        let candidates = self.snap_candidate_ids(&msg.capabilities, &[]);
        let (peer_id, tuning, guard, hedge_guard) =
            msg.scheduler
                .select_hedge_peer(&candidates, msg.primary_peer, Instant::now())?;
        let peer_data = self.peers.get_mut(&peer_id)?;
        let conn = peer_data.connection.clone()?;
        let connection_id = peer_data.connection_id;
        peer_data.requests = peer_data.requests.saturating_add(1);
        Some((
            peer_id,
            conn,
            RequestPermit::for_connection(ctx.actor_ref(), peer_id, connection_id),
            tuning,
            guard,
            hedge_guard,
        ))
    }

    #[request_handler]
    async fn handle_has_eligible_peer(
        &mut self,
        msg: peer_table_server_protocol::HasEligiblePeer,
        _ctx: &Context<Self>,
    ) -> bool {
        self.peers.values().any(|peer_data| {
            peer_data.connection.is_some()
                && self.can_try_more_requests(&peer_data.score, &peer_data.requests)
                && msg
                    .capabilities
                    .iter()
                    .any(|cap| peer_data.negotiated_capabilities.contains(cap))
        })
    }

    #[request_handler]
    async fn handle_get_score(
        &mut self,
        msg: peer_table_server_protocol::GetScore,
        _ctx: &Context<Self>,
    ) -> i64 {
        self.peers
            .get(&msg.node_id)
            .map(|peer_data| peer_data.score)
            .unwrap_or_default()
    }

    #[request_handler]
    async fn handle_get_connected_nodes(
        &mut self,
        _msg: peer_table_server_protocol::GetConnectedNodes,
        _ctx: &Context<Self>,
    ) -> Vec<Node> {
        self.peers
            .values()
            .map(|peer_data| peer_data.node.clone())
            .collect()
    }

    #[request_handler]
    async fn handle_get_connected_peers(
        &mut self,
        _msg: peer_table_server_protocol::GetConnectedPeers,
        _ctx: &Context<Self>,
    ) -> Vec<ConnectedPeer> {
        self.peers
            .iter()
            .filter_map(|(peer_id, peer_data)| {
                peer_data.connection.clone().map(|connection| {
                    (
                        *peer_id,
                        connection,
                        peer_data.negotiated_eth.clone(),
                        peer_data.broadcaster_session_id,
                    )
                })
            })
            .collect()
    }

    #[request_handler]
    async fn handle_insert_if_new(
        &mut self,
        msg: peer_table_server_protocol::InsertIfNew,
        _ctx: &Context<Self>,
    ) -> Option<Node> {
        let (retained, inserted) = self.do_insert_if_new(msg.node, msg.protocol, Instant::now());
        if inserted {
            METRICS.record_new_discovery().await;
        }
        retained
    }

    #[request_handler]
    async fn handle_validate_contact(
        &mut self,
        msg: peer_table_server_protocol::ValidateContact,
        _ctx: &Context<Self>,
    ) -> ContactValidation {
        self.do_validate_contact(msg.node_id, msg.sender_ip, Instant::now())
    }

    #[request_handler]
    async fn handle_record_pong_received(
        &mut self,
        msg: peer_table_server_protocol::RecordPongReceived,
        _ctx: &Context<Self>,
    ) -> Option<AcceptedPong> {
        self.do_record_pong_received(msg.node_id, &msg.token, msg.from, Instant::now())
    }

    #[request_handler]
    async fn handle_accept_enr_response(
        &mut self,
        msg: peer_table_server_protocol::AcceptEnrResponse,
        _ctx: &Context<Self>,
    ) -> bool {
        self.do_accept_enr_response(
            msg.node_id,
            msg.from,
            msg.request_hash,
            msg.record,
            Instant::now(),
        )
    }

    #[request_handler]
    async fn handle_admit_discovery_batch(
        &mut self,
        msg: peer_table_server_protocol::AdmitDiscoveryBatch,
        _ctx: &Context<Self>,
    ) -> Vec<AdmittedContact> {
        let now = Instant::now();
        let mut admitted = Vec::with_capacity(msg.candidates.len());
        let mut inserted_count = 0usize;
        for candidate in msg.candidates {
            let (retained, inserted) =
                self.admit_candidate(msg.origin, msg.protocol, candidate, now);
            if inserted {
                inserted_count = inserted_count.saturating_add(1);
            }
            // Lookups query what they are fed over UDP.
            admitted.extend(retained.filter(|contact| contact.node.udp_port != 0));
        }
        for _ in 0..inserted_count {
            METRICS.record_new_discovery().await;
        }
        admitted
    }

    #[request_handler]
    async fn handle_refresh_known_records(
        &mut self,
        msg: peer_table_server_protocol::RefreshKnownRecords,
        _ctx: &Context<Self>,
    ) -> usize {
        self.do_refresh_known_records(msg.records)
    }

    #[request_handler]
    async fn handle_get_closest_nodes(
        &mut self,
        msg: peer_table_server_protocol::GetClosestNodes,
        _ctx: &Context<Self>,
    ) -> Vec<Node> {
        self.do_get_closest_nodes(msg.node_id)
    }

    #[request_handler]
    async fn handle_get_nodes_at_distances(
        &mut self,
        msg: peer_table_server_protocol::GetNodesAtDistances,
        _ctx: &Context<Self>,
    ) -> Vec<NodeRecord> {
        self.do_get_nodes_at_distances(&msg.distances, Instant::now())
    }

    #[request_handler]
    async fn handle_get_peers_data(
        &mut self,
        _msg: peer_table_server_protocol::GetPeersData,
        _ctx: &Context<Self>,
    ) -> Vec<PeerData> {
        self.peers.values().cloned().collect()
    }

    #[request_handler]
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
    async fn handle_get_random_peer(
        &mut self,
        msg: peer_table_server_protocol::GetRandomPeer,
        ctx: &Context<Self>,
    ) -> Option<SelectedPeer> {
        let (peer_id, conn, capabilities) = self.do_get_random_peer(msg.capabilities)?;
        self.peers
            .get_mut(&peer_id)
            .expect("peer returned by do_get_random_peer must be present in self.peers")
            .requests += 1;
        Some((
            peer_id,
            conn,
            RequestPermit::new(ctx.actor_ref(), peer_id),
            capabilities,
        ))
    }

    #[request_handler]
    async fn handle_get_peer_connection(
        &mut self,
        msg: peer_table_server_protocol::GetPeerConnection,
        _ctx: &Context<Self>,
    ) -> Option<PeerConnection> {
        self.peers
            .get(&msg.peer_id)
            .and_then(|peer_data| peer_data.connection.clone())
    }

    #[request_handler]
    async fn handle_get_peer_diagnostics(
        &mut self,
        _msg: peer_table_server_protocol::GetPeerDiagnostics,
        _ctx: &Context<Self>,
    ) -> Vec<PeerDiagnostics> {
        self.peers
            .iter()
            .map(|(id, peer_data)| PeerDiagnostics {
                peer_id: *id,
                score: peer_data.score,
                inflight_requests: peer_data.requests,
                eligible: self.can_try_more_requests(&peer_data.score, &peer_data.requests),
                capabilities: peer_data
                    .supported_capabilities
                    .iter()
                    .map(|c| format!("{}/{}", c.protocol(), c.version))
                    .collect(),
                ip: peer_data.node.ip,
                client_version: peer_data.node.version.clone().unwrap_or_default(),
                connection_direction: if peer_data.is_connection_inbound {
                    "inbound".to_string()
                } else {
                    "outbound".to_string()
                },
                last_response_time: peer_data.last_response_time,
            })
            .collect()
    }

    // === Private helper methods ===

    // --- K-bucket accessors ---

    /// Get the bucket index for a node ID, or None if it's the local node.
    fn bucket_for(&self, node_id: &H256) -> Option<usize> {
        bucket_index(&self.local_node_id, node_id)
    }

    /// Look up a contact by node ID in main or replacement list (O(K) within the bucket).
    #[allow(clippy::indexing_slicing)]
    fn get_contact(&self, node_id: &H256) -> Option<&Contact> {
        let idx = self.bucket_for(node_id)?;
        self.buckets[idx].get_any(node_id)
    }

    /// Look up a mutable reference to a contact by node ID.
    #[allow(clippy::indexing_slicing)]
    fn get_contact_mut(&mut self, node_id: &H256) -> Option<&mut Contact> {
        let idx = self.bucket_for(node_id)?;
        self.buckets[idx].get_mut(node_id)
    }

    /// Check if a contact exists in any bucket (main or replacement list).
    #[allow(clippy::indexing_slicing)]
    fn contact_exists(&self, node_id: &H256) -> bool {
        let Some(idx) = self.bucket_for(node_id) else {
            return false;
        };
        self.buckets[idx].contains(node_id)
    }

    /// Insert a contact into the appropriate k-bucket. Returns true if inserted
    /// into the main list, false if the node went to the replacement list or is
    /// the local node.
    #[allow(clippy::indexing_slicing)]
    fn insert_contact(&mut self, node_id: H256, contact: Contact) -> bool {
        #[cfg(feature = "metrics")]
        let start = std::time::Instant::now();

        let Some(idx) = self.bucket_for(&node_id) else {
            return false;
        };
        let result = self.buckets[idx].insert(node_id, contact);

        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.observe_insert_contact_duration(start.elapsed().as_secs_f64());
        }

        result
    }

    // --- Admission ---

    /// Admits one verified candidate learned with `origin`.
    ///
    /// The transaction normalizes and checks the endpoint, resolves the record the
    /// table already retains, decides between an insertion and an endpoint move,
    /// checks every applicable quota and reserves capacity before mutating anything,
    /// then commits pool, bucket and counter updates together. A refusal leaves every
    /// index unchanged.
    ///
    /// Returns the record and endpoint the table retains for the candidate (`None`
    /// when refused) and whether it was newly inserted.
    fn admit_candidate(
        &mut self,
        origin: ContactOrigin,
        protocol: DiscoveryProtocol,
        candidate: VerifiedCandidate,
        now: Instant,
    ) -> (Option<AdmittedContact>, bool) {
        let node_id = candidate.node_id();
        let endpoint = candidate.endpoint();
        if node_id == self.local_node_id || !origin.permits_node(candidate.node()) {
            return (None, false);
        }
        if self.connection_pool.contains_key(&node_id) {
            let retained = self.update_admitted(origin, protocol, candidate.clone(), now);
            if !self.contact_exists(&node_id) {
                self.restore_routing_contact(origin, protocol, candidate.node(), now);
                return (self.retained(&node_id), false);
            }
            return (retained, false);
        }
        if self.pool_counters.check(&origin, &endpoint).is_err() {
            return (None, false);
        }
        if self.connection_pool.len() >= MAX_CONNECTION_POOL_SIZE {
            let Some(victim) = self.select_eviction_victim(&origin, now) else {
                return (None, false);
            };
            self.evict_pool_entry(&victim);
        }

        let (node_id, node, record) = candidate.into_parts();
        let mut entry = PoolEntry::new(node.clone(), origin, now);
        entry.passes_filter = record.as_ref().map(|r| self.filter.accepts(r));
        entry.endpoint_is_referral_claim =
            matches!(origin, ContactOrigin::Referral { .. }) && record.is_none();
        entry.record = record;
        let contact = self
            .bucket_for(&node_id)
            .and_then(|idx| self.buckets.get(idx))
            .is_some_and(|bucket| bucket.admits(&origin, &endpoint))
            .then(|| Self::contact_of(&entry, protocol, origin));
        self.pool_counters.add(&entry);
        self.connection_pool.insert(node_id, entry);
        if let Some(contact) = contact {
            self.insert_contact(node_id, contact);
        }
        self.index_snap_candidate(node_id);
        (Some(AdmittedContact { node_id, node }), true)
    }

    /// Admits a node that contacted us from `node`'s endpoint. Returns the node its
    /// routing contact holds if the node had no contact before, and whether the node was
    /// new to the pool.
    fn do_insert_if_new(
        &mut self,
        node: Node,
        protocol: DiscoveryProtocol,
        now: Instant,
    ) -> (Option<Node>, bool) {
        let node_id = node.node_id();
        if let Some(entry) = self.connection_pool.get_mut(&node_id)
            && entry.endpoint() == DiscoveryEndpoint::of_node(&node)
        {
            // Whoever named this endpoint first, the node itself was now seen at it.
            entry.endpoint_is_referral_claim = false;
        }
        if let Some(contact) = self.get_contact_or_replacement_mut(&node_id) {
            contact.add_protocol(protocol);
            return (None, false);
        }
        let origin = ContactOrigin::direct(node_id, node.ip);
        let Some(candidate) = VerifiedCandidate::from_node(node) else {
            return (None, false);
        };
        let (_, inserted) = self.admit_candidate(origin, protocol, candidate, now);
        // Set for any new routing-table contact, even one that went to the replacement
        // list, so the caller sends the reciprocal ping that establishes the bond needed
        // for FindNode validation, to the endpoint its PONG will be checked against.
        let retained = self
            .get_contact_or_replacement(&node_id)
            .map(|contact| contact.node.clone());
        (retained, inserted)
    }

    /// The routing contact for a pool entry: at the entry's endpoint, with its record,
    /// filter verdict and exclusion.
    fn contact_of(
        entry: &PoolEntry,
        protocol: DiscoveryProtocol,
        origin: ContactOrigin,
    ) -> Contact {
        let mut contact = Contact::with_origin(entry.node.clone(), protocol, origin);
        contact.record = entry.record.clone();
        contact.passes_filter = entry.passes_filter;
        contact.unwanted = entry.unwanted;
        contact
    }

    /// Gives a node the pool holds without a routing contact one, if its bucket now
    /// admits it. A node that contacted us itself is attributed to itself; any other
    /// origin keeps the attribution the pool entry already carries.
    ///
    /// The contact goes to the endpoint the pool retains, with the record the pool
    /// retains. Only when that endpoint is an unproven claim of some third party does the
    /// endpoint the node contacted us from replace it, under the usual endpoint checks: a
    /// PING proves who sent it but can be replayed from elsewhere, so it must never
    /// displace an endpoint that is signed, was ever verified, was configured, was learned
    /// from the node itself, or belongs to a connected peer. Whether the endpoint is such
    /// a claim is kept on the pool entry, so it survives the loss of this contact too. A
    /// retained record does not settle it: one that names no endpoint vouches for none.
    /// A refusal changes nothing.
    fn restore_routing_contact(
        &mut self,
        origin: ContactOrigin,
        protocol: DiscoveryProtocol,
        observed: &Node,
        now: Instant,
    ) {
        let node_id = observed.node_id();
        let Some(entry) = self.connection_pool.get(&node_id) else {
            return;
        };
        let direct = matches!(origin, ContactOrigin::Direct { .. });
        let unproven_claim = entry.endpoint_is_referral_claim
            && entry.validated_at.is_none()
            && !self.peers.contains_key(&node_id);
        let observed_endpoint = DiscoveryEndpoint::of_node(observed);
        let moves = direct && unproven_claim && observed_endpoint != entry.endpoint();
        let attribution = if direct { origin } else { entry.origin };
        let endpoint = if moves {
            observed_endpoint
        } else {
            entry.endpoint()
        };
        let admitted = self
            .bucket_for(&node_id)
            .and_then(|idx| self.buckets.get(idx))
            .is_some_and(|bucket| bucket.admits(&attribution, &endpoint));
        if !admitted || (moves && !self.move_endpoint_checked(&node_id, observed, now)) {
            return;
        }
        let Some(entry) = self.connection_pool.get_mut(&node_id) else {
            return;
        };
        if direct && entry.endpoint() == observed_endpoint {
            // The node itself was seen at this endpoint.
            entry.endpoint_is_referral_claim = false;
        }
        let contact = Self::contact_of(entry, protocol, attribution);
        self.insert_contact(node_id, contact);
    }

    /// How `record` relates to the one the pool retains for `node_id`, the authority both
    /// discovery protocols compare against.
    fn compare_record(&self, node_id: &H256, record: &NodeRecord) -> RecordOrder {
        let held = self
            .connection_pool
            .get(node_id)
            .and_then(|entry| entry.record.as_ref());
        match held {
            None => RecordOrder::Newer,
            Some(held) if record.seq > held.seq => RecordOrder::Newer,
            Some(held) if record == held => RecordOrder::Same,
            Some(_) => RecordOrder::Stale,
        }
    }

    /// Makes `record`, already found to be newer, the one retained for `node_id`, and
    /// brings the filter verdict, the routing contact and the dialing indexes in line. The
    /// entry already sits at the endpoint the record names, if it names one.
    fn commit_record(&mut self, node_id: H256, record: NodeRecord) {
        let passes_filter = Some(self.filter.accepts(&record));
        let names_endpoint = record.endpoint().is_ok();
        if let Some(contact) = self.get_contact_or_replacement_mut(&node_id) {
            contact.record = Some(record.clone());
            contact.passes_filter = passes_filter;
        }
        if let Some(entry) = self.connection_pool.get_mut(&node_id) {
            entry.record = Some(record);
            entry.passes_filter = passes_filter;
            if names_endpoint {
                entry.endpoint_is_referral_claim = false;
            }
        }
        self.index_snap_candidate(node_id);
    }

    /// Applies records verified as their owners' that name no endpoint: a newer one
    /// replaces the record a known node holds and its filter verdict, as an endpointless
    /// discv4 ENRResponse does, and leaves the endpoint alone. Records of nodes the table
    /// does not hold are dropped. Returns how many records were stored.
    fn do_refresh_known_records(&mut self, records: Vec<(H256, NodeRecord)>) -> usize {
        let mut stored = 0usize;
        for (node_id, record) in records {
            let known = self.connection_pool.contains_key(&node_id);
            if known && self.compare_record(&node_id, &record) == RecordOrder::Newer {
                self.commit_record(node_id, record);
                stored = stored.saturating_add(1);
            }
        }
        stored
    }

    /// Applies a candidate for a node the pool already holds. Only a strictly newer
    /// signed record may replace the retained record or move the endpoint, and a
    /// move passes the same endpoint checks as an insertion. Attribution never moves
    /// to a different origin.
    fn update_admitted(
        &mut self,
        origin: ContactOrigin,
        protocol: DiscoveryProtocol,
        candidate: VerifiedCandidate,
        now: Instant,
    ) -> Option<AdmittedContact> {
        let node_id = candidate.node_id();
        if let Some(contact) = self.get_contact_or_replacement_mut(&node_id) {
            contact.add_protocol(protocol);
        }
        if origin.is_bootstrap()
            && let Some(entry) = self.connection_pool.get_mut(&node_id)
            && entry.origin.is_bootstrap()
        {
            // The operator's own sources refresh what they vouch for; referrals never do.
            entry.unverified_since = now;
        }
        let newer = candidate
            .record()
            .is_some_and(|record| self.compare_record(&node_id, record) == RecordOrder::Newer);
        if !newer {
            return self.retained(&node_id);
        }
        let (node_id, node, record) = candidate.into_parts();
        let record = record?;
        if !self.move_endpoint_checked(&node_id, &node, now) {
            return self.retained(&node_id);
        }
        self.commit_record(node_id, record);
        self.retained(&node_id)
    }

    /// Moves a pool entry, and its routing contact if any, to `node`'s endpoint, if the
    /// new location has room in the pool and in the contact's bucket. Returns whether the
    /// entry now sits at `node`'s endpoint.
    ///
    /// The entry keeps its protection only as far as a proof of the contact still holds at
    /// the new endpoint. A node that moved, over either transport, gets a fresh dial
    /// attempt. One that no longer advertises a UDP port leaves the routing table and
    /// stays a connection candidate.
    fn move_endpoint_checked(&mut self, node_id: &H256, node: &Node, now: Instant) -> bool {
        let Some(entry) = self.connection_pool.get(node_id) else {
            return false;
        };
        let old = entry.endpoint();
        let new = DiscoveryEndpoint::of_node(node);
        let tcp_changes = entry.node.tcp_port != node.tcp_port;
        if old == new {
            if let Some(entry) = self.connection_pool.get_mut(node_id) {
                entry.node = node.clone();
            }
            if let Some(contact) = self.get_contact_or_replacement_mut(node_id) {
                contact.move_endpoint(node.clone());
            }
            if tcp_changes {
                self.already_tried_peers.remove(node_id);
            }
            return true;
        }
        if old.diversity_key() != new.diversity_key() {
            if self.pool_counters.check_endpoint(&new).is_err() {
                return false;
            }
            if new.port != 0
                && self.contact_exists(node_id)
                && let Some(idx) = self.bucket_for(node_id)
                && !self
                    .buckets
                    .get(idx)
                    .is_some_and(|bucket| bucket.admits_endpoint(&new))
            {
                return false;
            }
        }
        self.pool_counters.move_endpoint(&old, &new);
        let validated_at = self
            .get_contact_or_replacement_mut(node_id)
            .and_then(|contact| {
                contact.move_endpoint(node.clone());
                contact.validated_at(now)
            });
        if let Some(entry) = self.connection_pool.get_mut(node_id) {
            entry.move_endpoint(node.clone(), validated_at, now);
        }
        if new.port == 0 {
            self.remove_contact(node_id);
        }
        self.already_tried_peers.remove(node_id);
        true
    }

    /// What the table retains for `node_id`, whatever the incoming candidate said.
    fn retained(&self, node_id: &H256) -> Option<AdmittedContact> {
        self.connection_pool
            .get(node_id)
            .map(|entry| AdmittedContact {
                node_id: *node_id,
                node: entry.node.clone(),
            })
    }

    /// Whether a pool entry is protected: proven reachable and the proof still live,
    /// configured by the operator, or actively connected.
    fn is_pool_entry_protected(&self, node_id: &H256, entry: &PoolEntry, now: Instant) -> bool {
        entry.is_protected(now) || self.peers.contains_key(node_id)
    }

    /// Whether a pool entry may make room for a newcomer of any origin: unprotected
    /// and expired, rejected by the filter, or failing to answer.
    fn is_pool_entry_disposable(&self, node_id: &H256, entry: &PoolEntry, now: Instant) -> bool {
        !self.is_pool_entry_protected(node_id, entry, now)
            && (entry.is_expired(now)
                || entry.passes_filter == Some(false)
                || self
                    .get_contact_or_replacement(node_id)
                    .is_some_and(|c| c.disposable))
    }

    /// Picks a pool entry a newcomer of `origin` may replace in a full pool, from a
    /// bounded random sample. Protected entries are never picked. An unverified
    /// referral may only replace a disposable entry; other newcomers may also
    /// replace the one sampled that has been unverified the longest.
    #[allow(clippy::arithmetic_side_effects)]
    fn select_eviction_victim(&self, origin: &ContactOrigin, now: Instant) -> Option<H256> {
        let len = self.connection_pool.len();
        if len == 0 {
            return None;
        }
        let referral = origin.referrer().is_some();
        let start = rand::random::<usize>() % len;
        let mut longest_unverified: Option<(H256, Duration)> = None;
        for offset in 0..EVICTION_SAMPLE.min(len) {
            let idx = (start + offset) % len;
            let Some((node_id, entry)) = self.connection_pool.get_index(idx) else {
                continue;
            };
            if self.is_pool_entry_disposable(node_id, entry, now) {
                return Some(*node_id);
            }
            let unverified_for = entry.unverified_for(now);
            if !self.is_pool_entry_protected(node_id, entry, now)
                && longest_unverified.is_none_or(|(_, longest)| unverified_for > longest)
            {
                longest_unverified = Some((*node_id, unverified_for));
            }
        }
        if referral {
            return None;
        }
        longest_unverified.map(|(node_id, _)| node_id)
    }

    /// Removes a pool entry together with its routing contact and every secondary
    /// index that refers to it.
    fn evict_pool_entry(&mut self, node_id: &H256) {
        let Some(entry) = self.connection_pool.swap_remove(node_id) else {
            return;
        };
        self.pool_counters.remove(&entry);
        self.remove_contact(node_id);
        self.forget_snap_candidate(node_id);
        self.already_tried_peers.remove(node_id);
    }

    /// Removes a node's routing contact, leaving its pool entry alone.
    fn remove_contact(&mut self, node_id: &H256) {
        if let Some(bucket) = self
            .bucket_for(node_id)
            .and_then(|idx| self.buckets.get_mut(idx))
        {
            bucket.remove_any(node_id);
        }
    }

    /// Drops unprotected pool entries that went [`UNVERIFIED_POOL_TTL`] without a live
    /// endpoint proof.
    ///
    /// [`UNVERIFIED_POOL_TTL`]: crate::discovery::admission::UNVERIFIED_POOL_TTL
    fn expire_pool_entries(&mut self, now: Instant) {
        let stale: Vec<H256> = self
            .connection_pool
            .iter()
            .filter(|(node_id, entry)| {
                !self.is_pool_entry_protected(node_id, entry, now) && entry.is_expired(now)
            })
            .map(|(node_id, _)| *node_id)
            .collect();
        for node_id in stale {
            self.evict_pool_entry(&node_id);
        }
    }

    /// Look up a contact by node ID in either the main or replacement list.
    #[allow(clippy::indexing_slicing)]
    fn get_contact_or_replacement(&self, node_id: &H256) -> Option<&Contact> {
        let idx = self.bucket_for(node_id)?;
        self.buckets[idx].get_any(node_id)
    }

    /// Look up a mutable reference in either the main or replacement list.
    #[allow(clippy::indexing_slicing)]
    fn get_contact_or_replacement_mut(&mut self, node_id: &H256) -> Option<&mut Contact> {
        let idx = self.bucket_for(node_id)?;
        let bucket = &mut self.buckets[idx];
        // Search main list first, then replacement list.
        // Done inline to avoid borrow-checker issues with or_else closures.
        if let Some(pos) = bucket.contacts.iter().position(|(id, _)| id == node_id) {
            return Some(&mut bucket.contacts[pos].1);
        }
        if let Some(pos) = bucket.replacements.iter().position(|(id, _)| id == node_id) {
            return Some(&mut bucket.replacements[pos].1);
        }
        None
    }

    /// Iterate over all contacts across all buckets (main and replacement lists).
    fn iter_contacts(&self) -> impl Iterator<Item = (&H256, &Contact)> {
        self.buckets.iter().flat_map(|bucket| {
            bucket
                .contacts
                .iter()
                .chain(bucket.replacements.iter())
                .map(|(id, c)| (id, c))
        })
    }

    // --- Peer selection ---

    #[allow(clippy::arithmetic_side_effects)]
    fn weight_peer(&self, score: &i64, requests: &i64) -> i64 {
        score * SCORE_WEIGHT - requests * REQUESTS_WEIGHT
    }

    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    fn can_try_more_requests(&self, score: &i64, requests: &i64) -> bool {
        let score_ratio = (score - MIN_SCORE) as f64 / (MAX_SCORE - MIN_SCORE) as f64;
        let max_requests = (MAX_CONCURRENT_REQUESTS_PER_PEER as f64 * score_ratio).max(1.0);
        (*requests as f64) < max_requests
    }

    fn snap_candidate_ids(&self, capabilities: &[Capability], excluded: &[H256]) -> Vec<H256> {
        // SnapPeerScheduler owns quarantine/ban expiration windows for snap selection,
        // so we do not permanently filter peers here on MIN_SCORE_CRITICAL.
        self.peers
            .iter()
            .filter_map(|(id, peer_data)| {
                if excluded.contains(id)
                    || peer_data.requests >= MAX_CONCURRENT_REQUESTS_PER_PEER
                    || peer_data.connection.is_none()
                    || !capabilities
                        .iter()
                        .any(|cap| peer_data.negotiated_capabilities.contains(cap))
                {
                    None
                } else {
                    Some(*id)
                }
            })
            .collect()
    }

    fn enqueue_snap_priority(&mut self, node_id: H256) {
        if self.peers.contains_key(&node_id)
            || self.already_tried_peers.contains(&node_id)
            || !self.snap_priority_set.insert(node_id)
        {
            return;
        }
        if self.snap_priority_pool.len() >= MAX_SNAP_PRIORITY_POOL_SIZE
            && let Some(evicted) = self.snap_priority_pool.pop_front()
        {
            self.snap_priority_set.remove(&evicted);
        }
        self.snap_priority_pool.push_back(node_id);
    }

    fn record_known_snap_candidate(&mut self, node_id: H256) {
        if self.known_snap_candidates.contains_key(&node_id) {
            return;
        }
        if self.known_snap_candidates.len() >= MAX_SNAP_PRIORITY_POOL_SIZE {
            self.known_snap_candidates.shift_remove_index(0);
        }
        self.known_snap_candidates.insert(node_id, ());
    }

    /// Whether a pooled node's record passed the filter and advertises `snap`, and
    /// nothing rules out dialing it.
    fn is_snap_candidate(&self, node_id: &H256) -> bool {
        !self.is_excluded_from_dialing(node_id)
            && self.connection_pool.get(node_id).is_some_and(|entry| {
                entry.passes_filter == Some(true)
                    && entry
                        .record
                        .as_ref()
                        .is_some_and(|record| record.pairs().snap.is_some())
            })
    }

    /// Brings the snap dialing indexes in line with the node's current record.
    fn index_snap_candidate(&mut self, node_id: H256) {
        if self.is_snap_candidate(&node_id) {
            self.record_known_snap_candidate(node_id);
            self.enqueue_snap_priority(node_id);
        } else {
            self.forget_snap_candidate(&node_id);
        }
    }

    /// Removes a node from every snap dialing index, so neither a later re-admission nor a
    /// record without `snap` inherits its priority.
    fn forget_snap_candidate(&mut self, node_id: &H256) {
        self.known_snap_candidates.shift_remove(node_id);
        if self.snap_priority_set.remove(node_id) {
            self.snap_priority_pool.retain(|queued| queued != node_id);
        }
    }

    fn do_requeue_snap_candidates(&mut self) {
        let mut eligible_set = FxHashSet::default();
        for bucket in &self.buckets {
            for (node_id, _) in bucket.contacts.iter().chain(bucket.replacements.iter()) {
                if !self.peers.contains_key(node_id) && self.is_snap_candidate(node_id) {
                    eligible_set.insert(*node_id);
                }
            }
        }
        // Also re-queue snap candidates that have no routing contact.
        let mut stale_known = Vec::new();
        for &node_id in self.known_snap_candidates.keys() {
            if !self.is_snap_candidate(&node_id) {
                stale_known.push(node_id);
            } else if !self.peers.contains_key(&node_id) {
                eligible_set.insert(node_id);
            }
        }
        for id in stale_known {
            self.known_snap_candidates.shift_remove(&id);
        }
        let mut eligible: Vec<H256> = eligible_set.into_iter().collect();
        eligible.shuffle(&mut rand::thread_rng());
        for node_id in eligible {
            self.already_tried_peers.remove(&node_id);
            self.enqueue_snap_priority(node_id);
        }
    }

    fn do_get_best_peer(&self, capabilities: &[Capability]) -> Option<(H256, PeerConnection)> {
        self.do_get_best_peer_excluding(capabilities, &[])
    }

    /// Like `do_get_best_peer`, but excludes specific peers from selection.
    /// Rank borrowed handles, then clone only the winning actor reference.
    /// Used by `update_pivot` to rotate through peers on repeated failures.
    fn do_get_best_peer_excluding(
        &self,
        capabilities: &[Capability],
        excluded: &[H256],
    ) -> Option<(H256, PeerConnection)> {
        self.peers
            .iter()
            .filter_map(|(id, peer_data)| {
                if excluded.contains(id)
                    || !self.can_try_more_requests(&peer_data.score, &peer_data.requests)
                    || !capabilities
                        .iter()
                        .any(|cap| peer_data.negotiated_capabilities.contains(cap))
                {
                    None
                } else {
                    let connection = peer_data.connection.as_ref()?;
                    Some((id, peer_data.score, peer_data.requests, connection))
                }
            })
            .max_by_key(|(_, score, reqs, _)| self.weight_peer(score, reqs))
            .map(|(id, _, _, conn)| (*id, conn.clone()))
    }

    /// Returns up to `n` best peers with capability overlap, sorted by weight
    /// descending. Excludes peers at capacity. Does NOT mutate state — caller
    /// is responsible for incrementing `requests` on each returned peer. The
    /// sort uses a pre-increment snapshot: later picks don't see earlier
    /// picks' bumps, which is fine for small `n`.
    #[allow(clippy::arithmetic_side_effects)]
    fn do_get_best_n_peers(
        &self,
        capabilities: &[Capability],
        n: usize,
    ) -> Vec<(H256, PeerConnection)> {
        let mut candidates: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(id, peer_data)| {
                if !self.can_try_more_requests(&peer_data.score, &peer_data.requests)
                    || !capabilities
                        .iter()
                        .any(|cap| peer_data.negotiated_capabilities.contains(cap))
                {
                    None
                } else {
                    let connection = peer_data.connection.as_ref()?;
                    Some((id, peer_data.score, peer_data.requests, connection))
                }
            })
            .collect();

        candidates.sort_by_key(|(_, score, reqs, _)| -self.weight_peer(score, reqs));
        candidates
            .into_iter()
            .take(n)
            .map(|(id, _, _, conn)| (*id, conn.clone()))
            .collect()
    }

    // --- Contact operations ---

    /// Prune disposable contacts from both main and replacement lists.
    /// When a main contact is removed, a replacement is automatically promoted.
    /// Pruned contacts remain in the connection pool so they can be retried
    /// later — the RLPx handshake will reject them if they're truly bad.
    fn prune(&mut self) {
        self.expire_pool_entries(Instant::now());
        for bucket in &mut self.buckets {
            // Collect disposable contacts from main list
            let main_disposable: Vec<H256> = bucket
                .contacts
                .iter()
                .filter(|(_, c)| c.disposable)
                .map(|(id, _)| *id)
                .collect();

            // Remove from main list and promote replacements
            for node_id in main_disposable {
                bucket.remove_and_promote(&node_id);
            }

            // Remove disposable contacts from replacement list
            // (these don't get promoted, just removed)
            bucket.replacements.retain(|(_, c)| !c.disposable);
        }
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn do_get_contact_to_initiate(&mut self) -> Option<Contact> {
        // Prefer fork-validated snap-capable ENRs (from DNS discovery or discv5) before
        // drawing randomly from the full discovery pool.
        while let Some(node_id) = self.snap_priority_pool.pop_front() {
            self.snap_priority_set.remove(&node_id);
            if self.peers.contains_key(&node_id)
                || self.already_tried_peers.contains(&node_id)
                || self.is_excluded_from_dialing(&node_id)
            {
                continue;
            }
            let Some(entry) = self.connection_pool.get(&node_id) else {
                continue;
            };
            let fallback = Self::contact_of(entry, DiscoveryProtocol::Discv5, entry.origin);
            self.already_tried_peers.insert(node_id);
            let contact = self
                .get_contact_or_replacement(&node_id)
                .cloned()
                .unwrap_or(fallback);
            return Some(contact);
        }

        // Draw from the flat connection pool using O(1) random index probing.
        // Pick a random start index and scan forward (wrapping) until we find
        // an eligible candidate or complete a full loop.
        let pool_len = self.connection_pool.len();
        if pool_len == 0 {
            return None;
        }

        let start = rand::random::<usize>() % pool_len;
        for offset in 0..pool_len {
            let idx = (start + offset) % pool_len;
            let Some((node_id, entry)) = self.connection_pool.get_index(idx) else {
                continue;
            };
            let node_id = *node_id;

            if self.peers.contains_key(&node_id)
                || self.already_tried_peers.contains(&node_id)
                || self.is_excluded_from_dialing(&node_id)
            {
                continue;
            }

            let fallback = Self::contact_of(entry, DiscoveryProtocol::Discv4, entry.origin);
            self.already_tried_peers.insert(node_id);
            let contact = self
                .get_contact_or_replacement(&node_id)
                .cloned()
                .unwrap_or(fallback);
            return Some(contact);
        }

        // Exhausted all candidates — reset tried set for next cycle.
        tracing::trace!("Resetting list of tried peers.");
        self.already_tried_peers.clear();
        None
    }

    /// Get the `count` closest nodes from the connection pool, sorted by XOR distance to
    /// `target`. They seed lookups, so nodes without a UDP port are left out.
    #[allow(clippy::indexing_slicing)]
    fn do_get_closest_from_pool(&self, target: H256, count: usize) -> Vec<(H256, Node)> {
        let mut nodes: Vec<(H256, Node, H256)> = Vec::with_capacity(count);

        for (node_id, entry) in &self.connection_pool {
            if entry.node.udp_port == 0 {
                continue;
            }
            let dist = xor_distance(&target, node_id);
            if nodes.len() < count {
                nodes.push((*node_id, entry.node.clone(), dist));
            } else if let Some((farthest_idx, _)) =
                nodes.iter().enumerate().max_by_key(|(_, (_, _, d))| *d)
                && dist < nodes[farthest_idx].2
            {
                nodes[farthest_idx] = (*node_id, entry.node.clone(), dist);
            }
        }

        nodes.sort_by_key(|a| a.2);
        nodes.into_iter().map(|(id, node, _)| (id, node)).collect()
    }

    /// Get contact for ENR lookup (discv4 only)
    fn do_get_contact_for_enr_lookup(&mut self) -> Option<Contact> {
        let now = Instant::now();
        self.iter_contacts()
            .filter(|(_, c)| {
                c.is_discv4
                    && c.live_proof(DiscoveryProtocol::Discv4, now).is_some()
                    && !c.has_pending_enr_request(now)
                    && c.record.is_none()
                    && !c.disposable
            })
            .map(|(_, c)| c)
            .collect::<Vec<_>>()
            .choose(&mut rand::rngs::OsRng)
            .cloned()
            .cloned()
    }

    fn do_get_contact_to_revalidate(
        &self,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
    ) -> Option<Box<Contact>> {
        let now = Instant::now();
        self.iter_contacts()
            .filter(|(_, c)| {
                c.supports_protocol(protocol)
                    && Self::is_validation_needed(c, revalidation_interval, protocol, now)
            })
            .map(|(_, c)| c)
            .choose(&mut rand::rngs::OsRng)
            .cloned()
            .map(Box::new)
    }

    /// Checks a discv4 request against the sender's bond: a live discv4 proof for
    /// the sender's identity and the IP the request came from.
    fn do_validate_contact(
        &self,
        node_id: H256,
        sender_ip: IpAddr,
        now: Instant,
    ) -> ContactValidation {
        let Some(contact) = self.get_contact(&node_id) else {
            return ContactValidation::UnknownContact;
        };
        if contact.live_proof(DiscoveryProtocol::Discv4, now).is_none() {
            return ContactValidation::InvalidContact;
        }

        // Check that the IP address from which we receive the request matches the one we have stored
        // to prevent amplification attacks.
        if !contact.has_live_proof_v4_from(sender_ip, now) {
            return ContactValidation::IpMismatch;
        }
        ContactValidation::Valid(Box::new(contact.clone()))
    }

    /// Correlates a PONG with the outstanding PING of the token's protocol and, if it
    /// matches, records the endpoint proof on the contact and its pool entry.
    fn do_record_pong_received(
        &mut self,
        node_id: H256,
        token: &PingToken,
        from: DiscoveryEndpoint,
        now: Instant,
    ) -> Option<AcceptedPong> {
        let contact = self.get_contact_mut(&node_id)?;
        if !contact.accept_pong(token, from, now) {
            return None;
        }
        let accepted = AcceptedPong {
            node: contact.node.clone(),
            cached_enr_seq: contact.record.as_ref().map(|r| r.seq),
            source: from,
            enr_request_outstanding: contact.has_pending_enr_request(now),
        };
        if let Some(entry) = self.connection_pool.get_mut(&node_id) {
            entry.validated_at = Some(now);
            entry.endpoint_is_referral_claim = false;
        }
        Some(accepted)
    }

    /// Get closest nodes using raw XOR distance for accurate ordering.
    #[allow(clippy::indexing_slicing)]
    fn do_get_closest_nodes(&self, node_id: H256) -> Vec<Node> {
        #[cfg(feature = "metrics")]
        let scan_start = std::time::Instant::now();

        let mut nodes: Vec<(Node, H256)> = vec![];

        for (contact_id, contact) in self.iter_contacts() {
            let dist = xor_distance(&node_id, contact_id);
            if nodes.len() < MAX_NODES_IN_NEIGHBORS_PACKET {
                nodes.push((contact.node.clone(), dist));
            } else if let Some((farthest_idx, _)) =
                nodes.iter().enumerate().max_by_key(|(_, (_, d))| *d)
                && dist < nodes[farthest_idx].1
            {
                nodes[farthest_idx] = (contact.node.clone(), dist);
            }
        }

        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.observe_iter_contacts_duration(scan_start.elapsed().as_secs_f64());
        }

        nodes.into_iter().map(|(node, _)| node).collect()
    }

    /// Get nodes at distances for discv5 (returns Vec<NodeRecord>).
    /// Uses the discv5 spec log-distance: `floor(log2(XOR))` for non-zero XOR.
    /// Distance 0 is reserved for the local node itself (handled by the caller),
    /// so contacts start at distance >= 1.
    ///
    /// Only nodes whose advertised endpoint answered a PING recently are returned, as
    /// the protocol requires of relayed records.
    #[allow(clippy::as_conversions)]
    fn do_get_nodes_at_distances(&self, distances: &[u32], now: Instant) -> Vec<NodeRecord> {
        self.iter_contacts()
            .filter_map(|(contact_id, contact)| {
                let dist = distance(&self.local_node_id, contact_id) as u32;
                if distances.contains(&dist) {
                    contact.relayable_record(now).cloned()
                } else {
                    None
                }
            })
            .take(MAX_ENRS_PER_FINDNODE_RESPONSE)
            .collect()
    }

    /// Admits the operator's configured bootnodes.
    async fn do_new_contacts(&mut self, nodes: Vec<Node>, protocol: DiscoveryProtocol) {
        let now = Instant::now();
        for node in nodes {
            #[cfg(feature = "metrics")]
            let insert_start = std::time::Instant::now();

            let Some(candidate) = VerifiedCandidate::from_node(node) else {
                continue;
            };
            let node = candidate.node().clone();
            let (retained, inserted) =
                self.admit_candidate(ContactOrigin::Configured, protocol, candidate, now);
            if inserted {
                METRICS.record_new_discovery().await;
            }
            if retained.is_none() && node.node_id() != self.local_node_id {
                tracing::warn!(
                    %node,
                    "Configured bootnode ignored: its address is not a usable discovery \
                     endpoint, or too many bootnodes share it"
                );
            }

            #[cfg(feature = "metrics")]
            {
                use ethrex_metrics::p2p::METRICS_P2P;
                METRICS_P2P.observe_insert_contact_duration(insert_start.elapsed().as_secs_f64());
            }
        }
    }

    fn do_record_enr_request_sent(
        &mut self,
        node_id: H256,
        request_hash: H256,
        endpoint: DiscoveryEndpoint,
        sent_at: Instant,
    ) {
        if let Some(contact) = self.get_contact_mut(&node_id) {
            contact.record_enr_request_sent(request_hash, endpoint, sent_at);
        }
    }

    /// Validates a discv4 ENRResponse and stores its record if it is new.
    ///
    /// The response must come from a node with a live bond, from the socket the
    /// request went to, within [`ENR_REQUEST_TIMEOUT`], and echo the request hash; the
    /// request is then consumed once. The record must be the sender's own, validly
    /// signed under the `v4` scheme: the packet is signed by the sender, but the
    /// record carries its own signature and key, and storing someone else's would let
    /// a bonded peer make us relay it in NODES. It is then compared with the record the
    /// pool retains: an older one is refused, an identical one is idempotent and a
    /// different one at the same sequence number conflicts. Only a newly stored record
    /// goes through the filter, and a changed endpoint passes the same admission checks
    /// as a discv5 record.
    fn do_accept_enr_response(
        &mut self,
        node_id: H256,
        from: DiscoveryEndpoint,
        request_hash: H256,
        record: NodeRecord,
        now: Instant,
    ) -> bool {
        let Some(contact) = self.get_contact_mut(&node_id) else {
            return false;
        };
        if !contact.has_live_proof_v4_from(from.ip, now) {
            return false;
        }
        let Some(pending) = contact.pending_enr_request() else {
            return false;
        };
        if now.saturating_duration_since(pending.sent_at) > ENR_REQUEST_TIMEOUT {
            contact.enr_request = None;
            return false;
        }
        if pending.endpoint != from || pending.request_hash != request_hash {
            return false;
        }
        contact.enr_request = None;

        if !is_signed_record_of(&record, node_id) {
            return false;
        }
        match self.compare_record(&node_id, &record) {
            RecordOrder::Newer => {}
            RecordOrder::Same => return true,
            RecordOrder::Stale => return false,
        }
        match Node::from_enr(&record) {
            Ok(node) => {
                let origin = ContactOrigin::direct(node_id, from.ip);
                if !origin.permits_node(&node) || !self.move_endpoint_checked(&node_id, &node, now)
                {
                    return false;
                }
            }
            // A validly signed record that names no endpoint still describes the node; it
            // just cannot move it.
            Err(NodeError::MissingEndpoint(_)) => {}
            // One that names a malformed endpoint is not usable at all.
            Err(_) => return false,
        }
        self.commit_record(node_id, record);
        true
    }

    /// Admits records from the signed EIP-1459 DNS tree.
    async fn do_new_contact_records(&mut self, node_records: Vec<NodeRecord>) {
        let now = Instant::now();
        for node_record in node_records {
            let Some(candidate) = VerifiedCandidate::from_record(node_record) else {
                continue;
            };
            let (_, inserted) = self.admit_candidate(
                ContactOrigin::Dns,
                DiscoveryProtocol::Discv5,
                candidate,
                now,
            );
            if inserted {
                METRICS.record_new_discovery().await;
            }
        }
    }

    /// Whether `node_id` must not be dialed: it advertises no TCP port, is unwanted or was
    /// rejected by the filter, all of which its pool entry remembers whether or not it has
    /// a routing contact, or its routing contact does not know us.
    fn is_excluded_from_dialing(&self, node_id: &H256) -> bool {
        self.connection_pool.get(node_id).is_some_and(|entry| {
            entry.node.tcp_port == 0 || entry.unwanted || entry.passes_filter == Some(false)
        }) || self
            .get_contact_or_replacement(node_id)
            .is_some_and(|contact| !contact.knows_us)
    }

    fn do_peer_count_by_capabilities(&self, capabilities: Vec<Capability>) -> usize {
        self.peers
            .values()
            .filter(|peer_data| {
                capabilities
                    .iter()
                    .any(|cap| peer_data.negotiated_capabilities.contains(cap))
            })
            .count()
    }

    /// Picks a random connected peer advertising any of `capabilities`, weighted by
    /// score. Also returns the peer's advertised capabilities so callers can derive
    /// the negotiated protocol version (needed where the wire format differs between
    /// versions, e.g. receipts across eth/69 and eth/70).
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn do_get_random_peer(
        &self,
        capabilities: Vec<Capability>,
    ) -> Option<(H256, PeerConnection, Vec<Capability>)> {
        let peers: Vec<(H256, &PeerConnection, i64, &Vec<Capability>)> = self
            .peers
            .iter()
            .filter_map(|(node_id, peer_data)| {
                if !capabilities
                    .iter()
                    .any(|cap| peer_data.negotiated_capabilities.contains(cap))
                {
                    return None;
                }
                peer_data.connection.as_ref().map(|connection| {
                    (
                        *node_id,
                        connection,
                        peer_data.score,
                        &peer_data.supported_capabilities,
                    )
                })
            })
            .collect();
        if peers.is_empty() {
            return None;
        }
        // Weight by score: maps [-150, 50] to [1, 201] so bad peers are unlikely but not excluded
        let weights: Vec<u64> = peers
            .iter()
            .map(|(_, _, score, _)| {
                (score.max(&MIN_SCORE_CRITICAL) - MIN_SCORE_CRITICAL + 1) as u64
            })
            .collect();
        let dist = WeightedIndex::new(&weights).ok()?;
        let idx = dist.sample(&mut rand::rngs::OsRng);
        Some((peers[idx].0, peers[idx].1.clone(), peers[idx].3.clone()))
    }

    /// Whether `contact` should be pinged over `protocol`: no PING of that protocol is
    /// still within its deadline, and the protocol has no proof younger than
    /// `revalidation_interval`.
    fn is_validation_needed(
        contact: &Contact,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
        now: Instant,
    ) -> bool {
        if contact.disposable || contact.has_pending_ping(protocol, now) {
            return false;
        }
        match contact.live_proof(protocol, now) {
            None => true,
            Some(proof) => now.saturating_duration_since(proof.received_at) > revalidation_interval,
        }
    }
}

pub type PeerTable = ActorRef<PeerTableServer>;

/// How a signed record relates to the one already retained for the same node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordOrder {
    /// There is none yet, or its sequence number is lower.
    Newer,
    /// It is the very same record.
    Same,
    /// It is older, or claims the same sequence number with other content.
    Stale,
}

/// Whether `record` is validly signed under the `v4` identity scheme and its
/// `secp256k1` key belongs to `node_id`.
pub(crate) fn is_signed_record_of(record: &NodeRecord, node_id: H256) -> bool {
    let Some(key) = record
        .pairs()
        .secp256k1
        .and_then(|key| secp256k1::PublicKey::from_slice(key.as_bytes()).ok())
    else {
        return false;
    };
    let uncompressed = key.serialize_uncompressed();
    // The id comparison is the cheap check, so it runs before the signature check.
    crate::utils::node_id(&ethrex_common::H512::from_slice(&uncompressed[1..])) == node_id
        && record.verify_v4_identity()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::admission::{
        MAX_POOL_PER_ENDPOINT_PREFIX, MAX_POOL_PER_SENDER, MAX_POOL_PER_SOURCE_PREFIX,
    };
    use crate::types::NodeRecordPairs;
    use ethrex_common::H512;
    use std::net::Ipv4Addr;

    /// Helper: build a dummy contact with a unique node derived from `seed`.
    fn dummy_contact(seed: u8) -> (H256, Contact) {
        let pk = H512::from_low_u64_be(seed as u64 + 1);
        let node = Node::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, seed)), 30303, 30303, pk);
        let node_id = node.node_id();
        let contact = Contact::new(node, DiscoveryProtocol::Discv4);
        (node_id, contact)
    }

    /// Helper: register a peer that advertises `advertised` and settled on
    /// `negotiated` during the `Hello` exchange.
    fn server_with_peer(
        advertised: Vec<Capability>,
        negotiated: Vec<Capability>,
    ) -> PeerTableServer {
        let mut server = PeerTableServer::new(H256::zero(), 1, Box::new(FixedAnswer(true)));
        let (node_id, contact) = dummy_contact(1);
        let mut peer = PeerData::new(contact.node, None, None, advertised, None);
        peer.negotiated_capabilities = negotiated;
        server.peers.insert(node_id, peer);
        server
    }

    /// snap/2 removes `GetTrieNodes` (EIP-8189), so a peer that advertises both
    /// versions but negotiated snap/2 must not be handed to the trie-node healing
    /// paths, which select on `SNAP1_ONLY_CAPABILITIES`.
    #[test]
    fn peer_count_matches_negotiated_snap_version_not_advertised() {
        let server = server_with_peer(
            vec![
                Capability::eth(71),
                Capability::snap(1),
                Capability::snap(2),
            ],
            vec![Capability::eth(71), Capability::snap(2)],
        );
        assert_eq!(
            server.do_peer_count_by_capabilities(vec![Capability::snap(2)]),
            1
        );
        assert_eq!(
            server.do_peer_count_by_capabilities(vec![Capability::snap(1)]),
            0
        );
        assert_eq!(
            server.do_peer_count_by_capabilities(vec![Capability::eth(71)]),
            1
        );
    }

    #[test]
    fn peer_count_matches_snap1_when_that_is_what_was_negotiated() {
        let server = server_with_peer(
            vec![Capability::eth(71), Capability::snap(1)],
            vec![Capability::eth(71), Capability::snap(1)],
        );
        assert_eq!(
            server.do_peer_count_by_capabilities(vec![Capability::snap(1)]),
            1
        );
        assert_eq!(
            server.do_peer_count_by_capabilities(vec![Capability::snap(2)]),
            0
        );
    }

    /// A filter with a fixed answer, so peer-table behaviour can be exercised
    /// without a storage engine or a real chain behind it.
    struct FixedAnswer(bool);

    impl PeerFilter for FixedAnswer {
        fn accepts(&self, _record: &NodeRecord) -> bool {
            self.0
        }
    }

    fn table_with(filter: impl PeerFilter + 'static) -> PeerTableServer {
        PeerTableServer::new(H256::zero(), 10, Box::new(filter))
    }

    #[tokio::test]
    async fn ranking_respects_negotiated_version_exclusions_and_capacity() {
        let mut table = table_with(FixedAnswer(true));
        let caps = [Capability::snap(1)];
        let mut add = |seed, version, score, requests| {
            let (id, contact) = dummy_contact(seed);
            let mut peer = PeerData::new(
                contact.node,
                None,
                Some(PeerConnection::unestablished()),
                vec![Capability::snap(1), Capability::snap(2)],
                None,
            );
            peer.negotiated_capabilities = vec![Capability::snap(version)];
            peer.score = score;
            peer.requests = requests;
            table.peers.insert(id, peer);
            id
        };
        let first = add(1, 1, 10, 0);
        let second = add(2, 1, 11, 2);
        add(3, 1, MAX_SCORE, MAX_CONCURRENT_REQUESTS_PER_PEER);
        add(4, 2, MAX_SCORE, 0);
        assert_eq!(table.do_get_best_peer(&caps).map(|p| p.0), Some(first));
        assert_eq!(
            table
                .do_get_best_peer_excluding(&caps, &[first])
                .map(|p| p.0),
            Some(second)
        );
        assert!(
            table
                .do_get_best_peer_excluding(&caps, &[first, second])
                .is_none()
        );
        let ranked = table
            .do_get_best_n_peers(&caps, 4)
            .into_iter()
            .map(|p| p.0)
            .collect::<Vec<_>>();
        assert_eq!(ranked, [first, second]);
    }

    /// Measure the Spawned call, selection and permit return together. The
    /// table contains 100 eligible peers with no network requests in flight.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "peer selection latency benchmark"]
    async fn snap_peer_selection() {
        let table = PeerTableServer::spawn_with_filter(H256::zero(), 100, FixedAnswer(true));
        let caps = vec![Capability::snap(1)];
        for i in 0..100 {
            let (_, contact) = dummy_contact(i);
            assert!(
                table
                    .new_connected_peer(
                        contact.node,
                        PeerConnection::unestablished(),
                        ConnectionId::next(),
                        caps.clone(),
                        caps.clone(),
                        None,
                        false,
                    )
                    .await
                    .expect("register")
                    .is_some()
            );
        }
        for workers in [1, 8] {
            let start = std::time::Instant::now();
            let mut requests = tokio::task::JoinSet::new();
            for _ in 0..workers {
                let table = table.clone();
                let caps = caps.clone();
                requests.spawn(async move {
                    for _ in 0..(20000 / workers) {
                        let pick = table
                            .get_best_peer(caps.clone())
                            .await
                            .expect("peer table")
                            .expect("available peer");
                        drop(pick);
                    }
                });
            }
            while let Some(result) = requests.join_next().await {
                result.expect("selection task");
            }
            assert_eq!(table.peer_count().await.expect("drain"), 100);
            eprintln!(
                "workers={workers} selections=20000 elapsed_us={}",
                start.elapsed().as_micros()
            );
        }
    }

    /// A node keeps the connection that registered first. A second connection to
    /// the same node is refused, so closing it cannot take the live entry away.
    #[tokio::test]
    async fn a_second_connection_to_a_connected_node_is_not_registered() {
        let table = PeerTableServer::spawn_with_filter(H256::zero(), 10, FixedAnswer(true));
        let (node_id, contact) = dummy_contact(1);
        let (first, second) = (ConnectionId::next(), ConnectionId::next());
        let register = |connection_id, is_inbound| {
            table.new_connected_peer(
                contact.node.clone(),
                PeerConnection::unestablished(),
                connection_id,
                vec![Capability::eth(69)],
                vec![Capability::eth(69)],
                Some(Capability::eth(69)),
                is_inbound,
            )
        };

        assert!(
            register(first, false).await.unwrap().is_some(),
            "the first connection registers"
        );
        assert!(
            register(second, true).await.unwrap().is_none(),
            "the second connection is refused"
        );

        let peers = table.get_peers_data().await.unwrap();
        assert_eq!(peers.len(), 1);
        assert!(
            !peers[0].is_connection_inbound,
            "the first connection's entry is kept"
        );

        table.remove_peer(node_id, second).unwrap();
        assert_eq!(
            table.peer_count().await.unwrap(),
            1,
            "closing the refused connection leaves the entry"
        );
        table.remove_peer(node_id, first).unwrap();
        assert_eq!(
            table.peer_count().await.unwrap(),
            0,
            "closing the registered connection removes the entry"
        );
    }

    /// A signed record for `seed`'s node at sequence number `seq`.
    fn record_for(seed: u8, seq: u64) -> (H256, NodeRecord) {
        let signer = secp256k1::SecretKey::from_slice(&[seed.max(1); 32]).unwrap();
        let record = NodeRecord::from_pairs(
            seq,
            &signer,
            NodeRecordPairs {
                ip: Some(Ipv4Addr::new(127, 0, 0, seed)),
                udp_port: Some(30303),
                tcp_port: Some(30303),
                ..Default::default()
            },
        )
        .unwrap();
        (Node::from_enr(&record).unwrap().node_id(), record)
    }

    /// Bonds a contact over discv4, as a PING to its endpoint answered by the
    /// matching PONG does, and returns that endpoint.
    fn bond_v4(table: &mut PeerTableServer, node_id: H256, now: Instant) -> DiscoveryEndpoint {
        let endpoint = table.get_contact(&node_id).expect("contact").endpoint();
        let token = PingToken::V4(H256::repeat_byte(0x77));
        table
            .get_contact_mut(&node_id)
            .expect("contact")
            .record_ping_sent(token.clone(), endpoint, now);
        assert!(
            table
                .do_record_pong_received(node_id, &token, endpoint, now)
                .is_some()
        );
        endpoint
    }

    // --- the filter decides which contacts are dialable ---

    #[tokio::test]
    async fn an_arriving_record_is_run_through_the_filter() {
        let mut table = table_with(FixedAnswer(false));
        let (node_id, record) = record_for(1, 1);

        table.do_new_contact_records(vec![record]).await;

        let contact = table.get_contact(&node_id).expect("contact inserted");
        assert_eq!(contact.passes_filter, Some(false));
    }

    #[tokio::test]
    async fn a_rejected_contact_is_never_offered_for_dialing() {
        let mut table = table_with(FixedAnswer(false));
        let (node_id, record) = record_for(2, 1);

        table.do_new_contact_records(vec![record]).await;
        assert!(table.get_contact(&node_id).is_some(), "contact is present");

        assert!(
            table.do_get_contact_to_initiate().is_none(),
            "a rejected contact must not be handed out to dial"
        );
    }

    #[tokio::test]
    async fn an_accepted_contact_is_offered_for_dialing() {
        let mut table = table_with(FixedAnswer(true));
        let (node_id, record) = record_for(3, 1);

        table.do_new_contact_records(vec![record]).await;

        // Asserting the stored answer too, not just dialability: `None` is also
        // dialable, so `is_some()` alone would pass even if the filter never ran.
        assert_eq!(
            table.get_contact(&node_id).unwrap().passes_filter,
            Some(true)
        );
        assert!(table.do_get_contact_to_initiate().is_some());
    }

    #[tokio::test]
    async fn a_contact_discovered_without_a_record_is_never_filtered() {
        // Bootnodes and discv4 neighbours arrive as bare endpoints. They have
        // published nothing to judge, so they must stay dialable rather than be
        // written off by a filter that never saw them.
        let mut table = table_with(FixedAnswer(false));
        let (node_id, record) = record_for(6, 1);
        let node = Node::from_enr(&record).unwrap();

        table
            .do_new_contacts(vec![node], DiscoveryProtocol::Discv4)
            .await;

        assert_eq!(table.get_contact(&node_id).unwrap().passes_filter, None);
        assert!(table.do_get_contact_to_initiate().is_some());
    }

    #[tokio::test]
    async fn a_discv4_enr_response_is_run_through_the_filter() {
        // The discv4 path used to bypass the filter entirely and write a
        // hardcoded fork-id verdict into the same field, so a consumer's own
        // policy was overridden depending on which protocol found the peer.
        let mut table = table_with(FixedAnswer(false));
        let (node_id, record) = record_for(7, 1);
        let node = Node::from_enr(&record).unwrap();
        let request_hash = H256::repeat_byte(0xab);

        table
            .do_new_contacts(vec![node], DiscoveryProtocol::Discv4)
            .await;
        let now = Instant::now();
        let endpoint = bond_v4(&mut table, node_id, now);
        table.do_record_enr_request_sent(node_id, request_hash, endpoint, now);
        table.do_accept_enr_response(node_id, endpoint, request_hash, record, now);

        assert_eq!(
            table.get_contact(&node_id).unwrap().passes_filter,
            Some(false)
        );
    }

    #[tokio::test]
    async fn an_unsolicited_enr_response_does_not_set_the_verdict() {
        // The record is not stored when the hash does not match, so recording a
        // verdict from it would let a peer restate its own standing from a
        // record the table refused to keep.
        let mut table = table_with(FixedAnswer(true));
        let (node_id, record) = record_for(8, 1);
        let node = Node::from_enr(&record).unwrap();

        table
            .do_new_contacts(vec![node], DiscoveryProtocol::Discv4)
            .await;
        let now = Instant::now();
        let endpoint = bond_v4(&mut table, node_id, now);
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(0x01), endpoint, now);
        table.do_accept_enr_response(node_id, endpoint, H256::repeat_byte(0x02), record, now);

        let contact = table.get_contact(&node_id).unwrap();
        assert_eq!(contact.passes_filter, None);
        assert!(contact.record.is_none(), "the record must not be stored");
    }

    #[tokio::test]
    async fn a_discv4_enr_response_naming_another_node_is_not_stored() {
        // The responder signs the packet with its own key, but the record inside
        // is someone else's: storing it would let the responder's contact hold,
        // and our NODES responses relay, a record for a different identity.
        let mut table = table_with(FixedAnswer(true));
        let (node_id, record) = record_for(9, 1);
        let (_, other_record) = record_for(10, 2);
        let request_hash = H256::repeat_byte(0xcd);

        table
            .do_new_contacts(
                vec![Node::from_enr(&record).unwrap()],
                DiscoveryProtocol::Discv4,
            )
            .await;
        let now = Instant::now();
        let endpoint = bond_v4(&mut table, node_id, now);
        table.do_record_enr_request_sent(node_id, request_hash, endpoint, now);
        table.do_accept_enr_response(node_id, endpoint, request_hash, other_record, now);

        let contact = table.get_contact(&node_id).unwrap();
        assert!(
            contact.record.is_none(),
            "another node's record must not be stored"
        );
        assert_eq!(contact.passes_filter, None);
    }

    #[tokio::test]
    async fn a_discv4_enr_response_with_a_bad_signature_is_not_stored() {
        let mut table = table_with(FixedAnswer(true));
        let (node_id, record) = record_for(11, 1);
        let request_hash = H256::repeat_byte(0xef);
        // Same key and pairs, bumped seq, but the signature no longer covers them.
        let forged = NodeRecord::new(record.signature, record.seq + 1, record.pairs().clone());

        table
            .do_new_contacts(
                vec![Node::from_enr(&record).unwrap()],
                DiscoveryProtocol::Discv4,
            )
            .await;
        let now = Instant::now();
        let endpoint = bond_v4(&mut table, node_id, now);
        table.do_record_enr_request_sent(node_id, request_hash, endpoint, now);
        table.do_accept_enr_response(node_id, endpoint, request_hash, forged, now);

        let contact = table.get_contact(&node_id).unwrap();
        assert!(
            contact.record.is_none(),
            "an unsigned record must not be stored"
        );
        assert_eq!(contact.passes_filter, None);
    }

    /// Rejects the first record it is shown and accepts every later one, so a
    /// test can tell whether a second record was filtered at all.
    #[derive(Default)]
    struct AcceptsFromTheSecondRecordOn(std::sync::atomic::AtomicUsize);

    impl PeerFilter for AcceptsFromTheSecondRecordOn {
        fn accepts(&self, _record: &NodeRecord) -> bool {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
        }
    }

    #[tokio::test]
    async fn a_rejection_is_reconsidered_on_a_newer_record() {
        // The reason a rejection is stored rather than acted on once: the peer
        // republishes and we look again, instead of writing it off for the life
        // of the process over a fork id read against a head we had not synced.
        let mut table = table_with(AcceptsFromTheSecondRecordOn::default());
        let (node_id, first) = record_for(4, 1);
        let (_, newer) = record_for(4, 2);

        table.do_new_contact_records(vec![first]).await;
        assert_eq!(
            table.get_contact(&node_id).unwrap().passes_filter,
            Some(false)
        );

        table.do_new_contact_records(vec![newer]).await;
        assert_eq!(
            table.get_contact(&node_id).unwrap().passes_filter,
            Some(true),
            "a higher-seq record must get a fresh hearing"
        );
    }

    #[tokio::test]
    async fn an_older_record_does_not_re_filter_the_contact() {
        // `should_update` false means the record has nothing new to say, so the
        // answer already on the contact has to survive it.
        let mut table = table_with(AcceptsFromTheSecondRecordOn::default());
        let (node_id, first) = record_for(5, 2);
        let (_, older) = record_for(5, 1);

        table.do_new_contact_records(vec![first]).await;
        table.do_new_contact_records(vec![older]).await;

        assert_eq!(
            table.get_contact(&node_id).unwrap().passes_filter,
            Some(false),
            "a stale record must not overwrite the answer we hold"
        );
    }

    // --- KBucket::insert ---

    #[test]
    fn insert_into_empty_bucket() {
        let mut bucket = KBucket::default();
        let (id, contact) = dummy_contact(1);
        assert!(bucket.insert(id, contact));
        assert_eq!(bucket.contacts.len(), 1);
        assert!(bucket.replacements.is_empty());
    }

    #[test]
    fn insert_fills_bucket_then_goes_to_replacements() {
        let mut bucket = KBucket::default();

        // Fill the main list to capacity.
        for i in 0..MAX_NODES_PER_BUCKET as u8 {
            let (id, contact) = dummy_contact(i);
            assert!(bucket.insert(id, contact), "contact {i} should go to main");
        }
        assert_eq!(bucket.contacts.len(), MAX_NODES_PER_BUCKET);

        // The next insert should go to the replacement list.
        let (id, contact) = dummy_contact(200);
        assert!(!bucket.insert(id, contact));
        assert_eq!(bucket.contacts.len(), MAX_NODES_PER_BUCKET);
        assert_eq!(bucket.replacements.len(), 1);
    }

    // --- KBucket::contains ---

    #[test]
    fn contains_checks_main_and_replacement() {
        let mut bucket = KBucket::default();

        let (id_main, contact_main) = dummy_contact(1);
        bucket.insert(id_main, contact_main);
        assert!(bucket.contains(&id_main));

        // Fill bucket so next goes to replacement.
        for i in 2..=(MAX_NODES_PER_BUCKET as u8) {
            let (id, c) = dummy_contact(i);
            bucket.insert(id, c);
        }
        let (id_repl, contact_repl) = dummy_contact(100);
        bucket.insert(id_repl, contact_repl);

        assert!(bucket.contains(&id_repl));
        assert!(!bucket.contains(&H256::zero()));
    }

    // --- KBucket::get / get_any ---

    #[test]
    fn get_returns_main_list_only() {
        let mut bucket = KBucket::default();
        let (id, contact) = dummy_contact(1);
        bucket.insert(id, contact);
        assert!(bucket.get(&id).is_some());
        assert!(bucket.get(&H256::zero()).is_none());
    }

    #[test]
    fn get_any_returns_from_replacement() {
        let mut bucket = KBucket::default();
        // Fill main list.
        for i in 0..MAX_NODES_PER_BUCKET as u8 {
            let (id, c) = dummy_contact(i);
            bucket.insert(id, c);
        }
        // Insert into replacements.
        let (id_repl, c_repl) = dummy_contact(200);
        bucket.insert(id_repl, c_repl);

        assert!(bucket.get(&id_repl).is_none()); // not in main
        assert!(bucket.get_any(&id_repl).is_some()); // found via replacement
    }

    // --- KBucket::remove_and_promote ---

    #[test]
    fn remove_and_promote_with_replacement() {
        let mut bucket = KBucket::default();

        // Fill main list.
        let mut main_ids = Vec::new();
        for i in 0..MAX_NODES_PER_BUCKET as u8 {
            let (id, c) = dummy_contact(i);
            main_ids.push(id);
            bucket.insert(id, c);
        }

        // Add a replacement.
        let (repl_id, repl_contact) = dummy_contact(200);
        bucket.insert(repl_id, repl_contact);

        // Remove a main contact — the replacement should be promoted.
        let promoted = bucket.remove_and_promote(&main_ids[0]);
        assert_eq!(promoted, Some(repl_id));
        assert_eq!(bucket.contacts.len(), MAX_NODES_PER_BUCKET);
        assert!(bucket.replacements.is_empty());
        assert!(!bucket.contains(&main_ids[0]));
        assert!(bucket.contains(&repl_id));
    }

    #[test]
    fn remove_and_promote_without_replacement() {
        let mut bucket = KBucket::default();
        let (id, c) = dummy_contact(1);
        bucket.insert(id, c);

        let promoted = bucket.remove_and_promote(&id);
        assert!(promoted.is_none());
        assert!(bucket.contacts.is_empty());
    }

    #[test]
    fn remove_nonexistent_returns_none() {
        let mut bucket = KBucket::default();
        assert!(bucket.remove_and_promote(&H256::zero()).is_none());
    }

    // --- Replacement eviction ---

    #[test]
    fn replacement_list_evicts_oldest_when_full() {
        let mut bucket = KBucket::default();
        // Fill main list.
        for i in 0..MAX_NODES_PER_BUCKET as u8 {
            let (id, c) = dummy_contact(i);
            bucket.insert(id, c);
        }

        // Fill replacement list beyond capacity.
        let mut repl_ids = Vec::new();
        for i in 0..(MAX_REPLACEMENTS_PER_BUCKET + 2) as u8 {
            let seed = 100 + i;
            let (id, c) = dummy_contact(seed);
            repl_ids.push(id);
            bucket.insert(id, c);
        }

        assert_eq!(bucket.replacements.len(), MAX_REPLACEMENTS_PER_BUCKET);
        // The oldest two should have been evicted.
        assert!(!bucket.contains(&repl_ids[0]));
        assert!(!bucket.contains(&repl_ids[1]));
        // The most recent ones should still be there.
        assert!(bucket.contains(repl_ids.last().unwrap()));
    }

    // --- bucket_index ---

    #[test]
    fn bucket_index_self_is_none() {
        let id = H256::random();
        assert_eq!(bucket_index(&id, &id), None);
    }

    #[test]
    fn bucket_index_minimal_distance() {
        let local = H256::zero();
        // XOR distance = 1 → highest bit is bit 0 → bucket 0
        let mut remote = H256::zero();
        remote.0[31] = 1;
        assert_eq!(bucket_index(&local, &remote), Some(0));
    }

    #[test]
    fn bucket_index_maximal_distance() {
        let local = H256::zero();
        // XOR distance has highest bit at position 255 → bucket 255
        let mut remote = H256::zero();
        remote.0[0] = 0x80;
        assert_eq!(bucket_index(&local, &remote), Some(255));
    }

    #[tokio::test]
    async fn snap_enr_contacts_are_prioritized_for_outbound_dialing() {
        use crate::types::INITIAL_ENR_SEQ;
        use secp256k1::SecretKey;
        use std::net::Ipv4Addr;

        struct AlwaysAccept;
        impl PeerFilter for AlwaysAccept {
            fn accepts(&self, _record: &NodeRecord) -> bool {
                true
            }
        }

        let table = PeerTableServer::spawn_with_filter(H256::zero(), 100, AlwaysAccept);

        // Seed 50 plain non-snap discv4 contacts first.
        let mut plain_nodes = Vec::new();
        for i in 1u8..=50 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            plain_nodes.push(Node::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)),
                30303,
                30303,
                pk,
            ));
        }
        table
            .new_contacts(plain_nodes, DiscoveryProtocol::Discv4)
            .unwrap();

        // Now add 3 signed ENRs advertising `snap` capability (like snap DNS bootstrap).
        let mut snap_ids = Vec::new();
        let mut snap_records = Vec::new();
        for i in 101u8..=103 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            let node = Node::new(IpAddr::V4(Ipv4Addr::new(10, 0, 1, i)), 30303, 30303, pk);
            let mut record = NodeRecord::from_node(&node, INITIAL_ENR_SEQ, &sk).unwrap();
            record
                .edit(&sk, |pairs| {
                    pairs.snap = Some(vec![1]);
                })
                .unwrap();
            snap_ids.push(node.node_id());
            snap_records.push(record);
        }
        table.new_contact_records(snap_records).unwrap();

        // The first 3 contacts drawn for dialing must be the 3 snap-capable ENRs.
        let mut dialed = Vec::new();
        for _ in 0..3 {
            let c = table
                .get_contact_to_initiate()
                .await
                .unwrap()
                .expect("should return snap contact");
            dialed.push(c.node.node_id());
        }
        assert_eq!(dialed, snap_ids);

        // Re-submitting tried snap candidates after DNS wraparound must re-queue non-unwanted
        // snap peers ahead of the random non-snap pool without duplicating entries.
        table.set_unwanted(snap_ids[0]).unwrap();
        table.requeue_snap_candidates().unwrap();

        let mut redialed = Vec::new();
        for _ in 0..2 {
            let c = table
                .get_contact_to_initiate()
                .await
                .unwrap()
                .expect("should return requeued snap contact");
            redialed.push(c.node.node_id());
        }
        redialed.sort();
        let mut expected = vec![snap_ids[1], snap_ids[2]];
        expected.sort();
        assert_eq!(redialed, expected);
    }

    // --- correlated PONG processing ---

    /// A node with a valid key at `ip:30303`.
    fn keyed_node(seed: u64, ip: &str) -> Node {
        let mut secret = [0u8; 32];
        secret[24..].copy_from_slice(&seed.saturating_add(1).to_be_bytes());
        let signer = secp256k1::SecretKey::from_slice(&secret).expect("valid scalar");
        Node::new(
            ip.parse().expect("valid address"),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        )
    }

    fn contact_at(ip: &str) -> Contact {
        Contact::new(keyed_node(1, ip), DiscoveryProtocol::Discv4)
    }

    #[test]
    fn v4_pong_requires_hash() {
        let now = Instant::now();
        let mut contact = contact_at("8.8.8.8");
        let endpoint = contact.endpoint();
        let sent = PingToken::V4(H256::repeat_byte(1));
        contact.record_ping_sent(sent.clone(), endpoint, now);

        assert!(
            !contact.accept_pong(&PingToken::V4(H256::repeat_byte(2)), endpoint, now),
            "V4_PONG_HASH: a PONG echoing another PING hash must be rejected"
        );
        assert!(
            contact.pending_ping(DiscoveryProtocol::Discv4).is_some(),
            "V4_PONG_HASH: a mismatched PONG must leave the legitimate PING pending"
        );
        assert!(
            contact.live_proof(DiscoveryProtocol::Discv4, now).is_none(),
            "V4_PONG_HASH: a mismatched PONG must not validate the contact"
        );
        assert!(
            contact.accept_pong(&sent, endpoint, now),
            "V4_PONG_HASH: the matching PONG must still be accepted"
        );
    }

    #[test]
    fn v5_pong_requires_endpoint() {
        let now = Instant::now();
        let mut contact = contact_at("8.8.8.8");
        let endpoint = contact.endpoint();
        let sent = PingToken::V5(Bytes::from_static(b"12345678"));
        contact.record_ping_sent(sent.clone(), endpoint, now);

        let other_port = DiscoveryEndpoint::new(endpoint.ip, endpoint.port.wrapping_add(1));
        let other_ip = DiscoveryEndpoint::new("8.8.4.4".parse().unwrap(), endpoint.port);
        for wrong in [other_port, other_ip] {
            assert!(
                !contact.accept_pong(&sent, wrong, now),
                "V5_PONG_ENDPOINT: a PONG from another socket must be rejected"
            );
        }
        assert!(
            contact.live_proof(DiscoveryProtocol::Discv5, now).is_none(),
            "V5_PONG_ENDPOINT: a PONG from another socket must not validate the contact"
        );
        assert!(
            contact.accept_pong(&sent, endpoint, now),
            "V5_PONG_ENDPOINT: the PONG from the PING's socket must be accepted"
        );
    }

    #[test]
    fn pong_without_request_expired_or_replayed_is_rejected() {
        let now = Instant::now();
        let mut contact = contact_at("8.8.8.8");
        let endpoint = contact.endpoint();
        let token = PingToken::V4(H256::repeat_byte(3));
        assert!(
            !contact.accept_pong(&token, endpoint, now),
            "no PING outstanding"
        );

        contact.record_ping_sent(token.clone(), endpoint, now);
        let late = now + DiscoveryProtocol::Discv4.ping_response_timeout() + Duration::from_secs(1);
        assert!(!contact.accept_pong(&token, endpoint, late), "expired");
        assert!(
            contact.pending_ping(DiscoveryProtocol::Discv4).is_none(),
            "an expired PING is removed"
        );

        contact.record_ping_sent(token.clone(), endpoint, now);
        assert!(contact.accept_pong(&token, endpoint, now));
        assert!(!contact.accept_pong(&token, endpoint, now), "replayed");
    }

    #[test]
    fn discv4_and_discv5_pings_are_acknowledged_independently() {
        let now = Instant::now();
        let mut contact = contact_at("8.8.8.8");
        let endpoint = contact.endpoint();
        let v4 = PingToken::V4(H256::repeat_byte(4));
        let v5 = PingToken::V5(Bytes::from_static(b"abcdefgh"));
        contact.record_ping_sent(v4.clone(), endpoint, now);
        contact.record_ping_sent(v5.clone(), endpoint, now);

        assert!(contact.accept_pong(&v5, endpoint, now));
        assert!(
            contact.pending_ping(DiscoveryProtocol::Discv4).is_some(),
            "a discv5 PONG must never consume the discv4 PING"
        );
        assert!(contact.live_proof(DiscoveryProtocol::Discv4, now).is_none());
        assert!(contact.accept_pong(&v4, endpoint, now));
        assert!(contact.live_proof(DiscoveryProtocol::Discv4, now).is_some());
    }

    #[test]
    fn a_new_ping_neither_proves_nor_voids_a_live_proof() {
        let now = Instant::now();
        let mut contact = contact_at("8.8.8.8");
        let endpoint = contact.endpoint();
        assert!(!contact.was_validated(now));
        let first = PingToken::V4(H256::repeat_byte(5));
        contact.record_ping_sent(first.clone(), endpoint, now);
        assert!(!contact.was_validated(now), "sending a PING proves nothing");
        assert!(contact.accept_pong(&first, endpoint, now));

        contact.record_ping_sent(PingToken::V4(H256::repeat_byte(6)), endpoint, now);
        assert!(
            contact.was_validated(now),
            "a revalidation PING must not void a live proof"
        );
    }

    #[test]
    fn discv4_proof_lasts_exactly_twelve_hours_for_its_identity_and_ip() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let node = keyed_node(7, "8.8.8.8");
        let node_id = node.node_id();
        let (_, inserted) = table.admit_candidate(
            ContactOrigin::Configured,
            DiscoveryProtocol::Discv4,
            VerifiedCandidate::from_node(node).unwrap(),
            now,
        );
        assert!(inserted);
        let endpoint = bond_v4(&mut table, node_id, now);

        let at_ttl = now + ENDPOINT_PROOF_TTL;
        assert!(matches!(
            table.do_validate_contact(node_id, endpoint.ip, at_ttl),
            ContactValidation::Valid(_)
        ));
        assert!(matches!(
            table.do_validate_contact(node_id, endpoint.ip, at_ttl + Duration::from_secs(1)),
            ContactValidation::InvalidContact
        ));
        assert!(matches!(
            table.do_validate_contact(node_id, "8.8.4.4".parse().unwrap(), now),
            ContactValidation::IpMismatch
        ));
        assert!(matches!(
            table.do_validate_contact(H256::repeat_byte(9), endpoint.ip, now),
            ContactValidation::UnknownContact
        ));
    }

    #[test]
    fn an_endpoint_change_voids_proofs_and_socket_bound_requests() {
        let now = Instant::now();
        let mut contact = contact_at("8.8.8.8");
        let endpoint = contact.endpoint();
        let token = PingToken::V4(H256::repeat_byte(8));
        contact.record_ping_sent(token.clone(), endpoint, now);
        assert!(contact.accept_pong(&token, endpoint, now));

        // A port change keeps the discv4 bond (keyed by IP) but voids pending requests.
        let mut moved = contact.node.clone();
        moved.udp_port = 30304;
        contact.record_ping_sent(PingToken::V4(H256::repeat_byte(9)), endpoint, now);
        contact.move_endpoint(moved);
        assert!(contact.pending_ping(DiscoveryProtocol::Discv4).is_none());
        assert!(contact.live_proof(DiscoveryProtocol::Discv4, now).is_some());

        // An IP change voids the bond too.
        let mut moved = contact.node.clone();
        moved.ip = "8.8.4.4".parse().unwrap();
        contact.move_endpoint(moved);
        assert!(contact.live_proof(DiscoveryProtocol::Discv4, now).is_none());
    }

    #[test]
    fn enr_response_requires_request() {
        let mut table = table_with(FixedAnswer(true));
        let (node_id, record) = record_for(12, 1);
        let node = Node::from_enr(&record).unwrap();
        let now = Instant::now();
        table.admit_candidate(
            ContactOrigin::Configured,
            DiscoveryProtocol::Discv4,
            VerifiedCandidate::from_node(node).unwrap(),
            now,
        );
        let endpoint = bond_v4(&mut table, node_id, now);

        // A request is outstanding, but the response echoes another hash.
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(0x01), endpoint, now);
        assert!(
            !table.do_accept_enr_response(
                node_id,
                endpoint,
                H256::repeat_byte(0x02),
                record.clone(),
                now
            ),
            "V4_ENR_CORRELATION: a response to another request must be rejected"
        );
        assert!(
            table.get_contact(&node_id).unwrap().record.is_none(),
            "V4_ENR_CORRELATION: a response to another request must not be stored"
        );
        // From another socket.
        let other = DiscoveryEndpoint::new(endpoint.ip, endpoint.port.wrapping_add(1));
        assert!(
            !table.do_accept_enr_response(
                node_id,
                other,
                H256::repeat_byte(0x01),
                record.clone(),
                now
            ),
            "V4_ENR_CORRELATION: a response from another socket must be rejected"
        );
        // Too late.
        let late = now + ENR_REQUEST_TIMEOUT + Duration::from_secs(1);
        assert!(
            !table.do_accept_enr_response(
                node_id,
                endpoint,
                H256::repeat_byte(0x01),
                record.clone(),
                late
            ),
            "V4_ENR_CORRELATION: a response after the deadline must be rejected"
        );
        // Nothing outstanding any more.
        assert!(
            !table.do_accept_enr_response(
                node_id,
                endpoint,
                H256::repeat_byte(0x01),
                record.clone(),
                now
            ),
            "V4_ENR_CORRELATION: a response without a request must be rejected"
        );

        // A fresh request is answered exactly once.
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(0x03), endpoint, now);
        assert!(table.do_accept_enr_response(
            node_id,
            endpoint,
            H256::repeat_byte(0x03),
            record.clone(),
            now
        ));
        assert!(
            !table.do_accept_enr_response(node_id, endpoint, H256::repeat_byte(0x03), record, now),
            "V4_ENR_CORRELATION: a replayed response must be rejected"
        );
    }

    #[test]
    fn enr_responses_never_go_back_in_sequence() {
        let mut table = table_with(FixedAnswer(true));
        let (node_id, newer) = record_for(13, 5);
        let (_, older) = record_for(13, 4);
        let now = Instant::now();
        table.admit_candidate(
            ContactOrigin::Configured,
            DiscoveryProtocol::Discv4,
            VerifiedCandidate::from_node(Node::from_enr(&newer).unwrap()).unwrap(),
            now,
        );
        let endpoint = bond_v4(&mut table, node_id, now);
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(1), endpoint, now);
        assert!(table.do_accept_enr_response(
            node_id,
            endpoint,
            H256::repeat_byte(1),
            newer.clone(),
            now
        ));

        table.do_record_enr_request_sent(node_id, H256::repeat_byte(2), endpoint, now);
        assert!(!table.do_accept_enr_response(node_id, endpoint, H256::repeat_byte(2), older, now));
        assert_eq!(
            table
                .get_contact(&node_id)
                .unwrap()
                .record
                .as_ref()
                .map(|r| r.seq),
            Some(5)
        );

        // The identical record again is idempotent.
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(3), endpoint, now);
        assert!(table.do_accept_enr_response(node_id, endpoint, H256::repeat_byte(3), newer, now));
    }

    #[test]
    fn a_rejected_request_does_not_block_the_next_one() {
        let now = Instant::now();
        let mut contact = contact_at("8.8.8.8");
        let endpoint = contact.endpoint();
        contact.record_enr_request_sent(H256::repeat_byte(1), endpoint, now);
        assert!(contact.has_pending_enr_request(now));
        assert!(
            !contact.has_pending_enr_request(now + ENR_REQUEST_TIMEOUT + Duration::from_secs(1))
        );
    }

    // --- provenance-aware admission ---

    fn referral_from(sender_seed: u8, source: &str) -> ContactOrigin {
        ContactOrigin::referral(H256::repeat_byte(sender_seed), source.parse().unwrap())
    }

    /// A public candidate in its own /24 for every `i`.
    fn public_candidate(i: u32) -> VerifiedCandidate {
        let [_, a, b, c] = (i + 1).to_be_bytes();
        VerifiedCandidate::from_node(keyed_node(
            u64::from(i).saturating_add(1000),
            &format!("{}.{b}.{c}.1", 11u8.saturating_add(a)),
        ))
        .unwrap()
    }

    #[test]
    fn pool_limits_referrer() {
        let mut table = table_with(FixedAnswer(true));
        let origin = referral_from(1, "8.8.8.8");
        let now = Instant::now();
        let mut admitted = 0usize;
        for i in 0..40u32 {
            if table
                .admit_candidate(origin, DiscoveryProtocol::Discv5, public_candidate(i), now)
                .0
                .is_some()
            {
                admitted += 1;
            }
        }
        assert_eq!(
            admitted, MAX_POOL_PER_SENDER,
            "POOL_REFERRER_LIMIT: one referrer must keep at most {MAX_POOL_PER_SENDER} referrals"
        );
        assert_eq!(
            table.pool_counters.sender_count(&H256::repeat_byte(1)),
            MAX_POOL_PER_SENDER,
            "POOL_REFERRER_LIMIT: the counter must match the resident referrals"
        );
        // Another referrer still has room.
        assert!(
            table
                .admit_candidate(
                    referral_from(2, "9.9.9.9"),
                    DiscoveryProtocol::Discv5,
                    public_candidate(100),
                    now
                )
                .0
                .is_some()
        );
    }

    #[test]
    fn pool_limits_source_and_endpoint_prefixes() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        // Many referrers on one source /24.
        let mut admitted = 0usize;
        for i in 0..70u32 {
            let sender = u8::try_from(i % 250).unwrap().saturating_add(1);
            let origin = ContactOrigin::referral(
                H256::from_low_u64_be(u64::from(sender)),
                format!("8.8.8.{sender}").parse().unwrap(),
            );
            if table
                .admit_candidate(origin, DiscoveryProtocol::Discv5, public_candidate(i), now)
                .0
                .is_some()
            {
                admitted += 1;
            }
        }
        assert_eq!(admitted, MAX_POOL_PER_SOURCE_PREFIX);

        // Many advertised endpoints in one /24, from distinct sources.
        let mut table = table_with(FixedAnswer(true));
        let mut admitted = 0usize;
        for i in 0..70u64 {
            let [_, _, _, _, _, _, b, c] = i.to_be_bytes();
            let origin = ContactOrigin::referral(
                H256::from_low_u64_be(i.saturating_add(1)),
                format!("9.{b}.{c}.1").parse().unwrap(),
            );
            let host = u8::try_from(i % 250).unwrap();
            let candidate =
                VerifiedCandidate::from_node(keyed_node(i + 5000, &format!("1.1.1.{host}")))
                    .unwrap();
            if table
                .admit_candidate(origin, DiscoveryProtocol::Discv5, candidate, now)
                .0
                .is_some()
            {
                admitted += 1;
            }
        }
        assert_eq!(admitted, MAX_POOL_PER_ENDPOINT_PREFIX);
    }

    #[test]
    fn referrals_cannot_introduce_local_targets_from_public_peers() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let origin = referral_from(1, "8.8.8.8");
        for target in ["127.0.0.1", "10.0.0.1", "192.168.0.1"] {
            let candidate = VerifiedCandidate::from_node(keyed_node(1, target)).unwrap();
            assert!(
                table
                    .admit_candidate(origin, DiscoveryProtocol::Discv5, candidate, now)
                    .0
                    .is_none(),
                "{target} must be refused"
            );
        }
        assert!(table.connection_pool.is_empty());
        // A private deployment learns private endpoints from private peers.
        let private_origin = referral_from(2, "10.0.0.7");
        let candidate = VerifiedCandidate::from_node(keyed_node(2, "10.0.0.1")).unwrap();
        assert!(
            table
                .admit_candidate(private_origin, DiscoveryProtocol::Discv5, candidate, now)
                .0
                .is_some()
        );
    }

    /// Keys whose node ids all fall in the farthest bucket of a table whose local
    /// id is zero.
    fn farthest_bucket_nodes(count: usize, ip: impl Fn(usize) -> String) -> Vec<Node> {
        let mut nodes = Vec::new();
        let mut seed = 0u64;
        while nodes.len() < count {
            seed += 1;
            let node = keyed_node(seed, &ip(nodes.len()));
            if node.node_id().as_bytes()[0] & 0x80 != 0 {
                nodes.push(node);
            }
        }
        nodes
    }

    #[test]
    fn bucket_limits_prefix() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let nodes = farthest_bucket_nodes(8, |i| format!("1.2.3.{}", i + 1));
        for node in nodes {
            table.admit_candidate(
                ContactOrigin::Configured,
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::from_node(node).unwrap(),
                now,
            );
        }
        let bucket = &table.buckets[NUMBER_OF_BUCKETS - 1];
        assert_eq!(
            bucket.contacts.len() + bucket.replacements.len(),
            MAX_BUCKET_PER_PREFIX,
            "BUCKET_PREFIX_LIMIT: one network must hold at most {MAX_BUCKET_PER_PREFIX} bucket entries"
        );
        assert_eq!(
            table.connection_pool.len(),
            8,
            "BUCKET_PREFIX_LIMIT: candidates refused by the bucket must stay pool-eligible"
        );
    }

    #[test]
    fn bucket_limits_referrer() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let origin = referral_from(1, "8.8.8.8");
        let nodes = farthest_bucket_nodes(6, |i| format!("{}.2.3.1", i + 20));
        for node in nodes {
            table.admit_candidate(
                origin,
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::from_node(node).unwrap(),
                now,
            );
        }
        let bucket = &table.buckets[NUMBER_OF_BUCKETS - 1];
        assert_eq!(
            bucket.contacts.len() + bucket.replacements.len(),
            MAX_BUCKET_PER_SENDER
        );
    }

    /// Where `ip` is counted, derived here rather than by the production key: private and
    /// loopback hosts one by one, public addresses by /24.
    fn location(ip: IpAddr) -> String {
        let IpAddr::V4(v4) = ip else {
            panic!("these fixtures are IPv4");
        };
        let [a, b, c, _] = v4.octets();
        if v4.is_private() || v4.is_loopback() {
            v4.to_string()
        } else {
            format!("{a}.{b}.{c}.0/24")
        }
    }

    /// Occupancy recounted from the live entries alone: per referrer, per source and per
    /// advertised location.
    type Occupancy = [std::collections::HashMap<String, usize>; 3];

    fn recount<'a>(entries: impl Iterator<Item = (&'a ContactOrigin, IpAddr)>) -> Occupancy {
        let mut occupancy = Occupancy::default();
        for (origin, ip) in entries {
            let (sender, source) = match origin {
                ContactOrigin::Referral { sender, source } => (Some(*sender), Some(*source)),
                ContactOrigin::Direct { source, .. } => (None, Some(*source)),
                ContactOrigin::Configured | ContactOrigin::Dns => (None, None),
            };
            let keys = [
                sender.map(|id| format!("{id:#x}")),
                source.map(location),
                Some(location(ip)),
            ];
            for (counts, key) in occupancy.iter_mut().zip(keys) {
                if let Some(key) = key {
                    *counts.entry(key).or_default() += 1;
                }
            }
        }
        occupancy
    }

    /// Checks every admission bound against a recount of the live table.
    fn assert_occupancy_within_bounds(table: &PeerTableServer) {
        let within = |occupancy: &Occupancy, limits: [usize; 3], place: &str| {
            for (counts, limit) in occupancy.iter().zip(limits) {
                for (key, count) in counts {
                    assert!(*count <= limit, "{place}: {key} holds {count} of {limit}");
                }
            }
        };
        assert!(table.connection_pool.len() <= 10_000);
        let pool = recount(
            table
                .connection_pool
                .values()
                .map(|entry| (&entry.origin, entry.node.ip)),
        );
        within(&pool, [32, 64, 64], "pool");
        assert_eq!(
            table.pool_counters.key_count(),
            pool.iter().map(|counts| counts.len()).sum::<usize>(),
            "the incremental counters track exactly the live keys"
        );
        for (index, bucket) in table.buckets.iter().enumerate() {
            assert!(bucket.contacts.len() <= 16 && bucket.replacements.len() <= 10);
            let contacts = || bucket.contacts.iter().chain(bucket.replacements.iter());
            within(
                &recount(contacts().map(|(_, c)| (&c.origin, c.node.ip))),
                [2, 4, 4],
                &format!("bucket {index}"),
            );
            assert!(contacts().all(|(id, _)| table.connection_pool.contains_key(id)));
        }
    }

    /// A distinct node at `ip` whose key is not a curve point, which admission has no
    /// reason to look at once a candidate is verified.
    fn bare_node(seed: u32, ip: IpAddr) -> Node {
        Node::new(ip, 30303, 30303, H512::from_low_u64_be(u64::from(seed) + 1))
    }

    /// Fills the pool through admission with nodes that contacted us themselves, each
    /// from its own private host, and marks them proven if `validated`.
    fn fill_pool(table: &mut PeerTableServer, validated: bool, now: Instant) {
        for i in 0..u32::try_from(MAX_CONNECTION_POOL_SIZE).unwrap() {
            let [_, a, b, c] = i.to_be_bytes();
            let node = bare_node(i, Ipv4Addr::new(10, a, b, c).into());
            let origin = ContactOrigin::direct(node.node_id(), node.ip);
            let (_, inserted) = table.admit_candidate(
                origin,
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::assume_verified(node),
                now,
            );
            assert!(inserted, "node {i} must be admitted");
        }
        if validated {
            for entry in table.connection_pool.values_mut() {
                entry.validated_at = Some(now);
            }
        }
        assert_eq!(table.connection_pool.len(), MAX_CONNECTION_POOL_SIZE);
        assert_occupancy_within_bounds(table);
    }

    #[test]
    fn pool_preserves_verified_entries() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        fill_pool(&mut table, true, now);
        let before: Vec<H256> = table.connection_pool.keys().copied().collect();

        let newcomer = keyed_node(77, "10.200.0.1");
        let origin = ContactOrigin::direct(newcomer.node_id(), newcomer.ip);
        let candidate = VerifiedCandidate::from_node(newcomer).unwrap();
        let (retained, inserted) =
            table.admit_candidate(origin, DiscoveryProtocol::Discv4, candidate.clone(), now);
        assert!(
            retained.is_none() && !inserted,
            "POOL_VERIFIED_EVICTION: a full pool of verified entries must refuse a newcomer"
        );
        assert_eq!(table.connection_pool.len(), MAX_CONNECTION_POOL_SIZE);
        assert!(
            before
                .iter()
                .all(|id| table.connection_pool.contains_key(id)),
            "POOL_VERIFIED_EVICTION: no verified entry may be evicted for an unverified one"
        );

        // The protection lasts exactly as long as the proofs behind it.
        assert!(
            !table
                .admit_candidate(
                    origin,
                    DiscoveryProtocol::Discv4,
                    candidate.clone(),
                    now + ENDPOINT_PROOF_TTL
                )
                .1
        );
        let expired = now + ENDPOINT_PROOF_TTL + Duration::from_secs(1);
        assert!(
            table
                .admit_candidate(origin, DiscoveryProtocol::Discv4, candidate, expired)
                .1,
            "an entry whose proof expired must make room"
        );
        assert_eq!(table.connection_pool.len(), MAX_CONNECTION_POOL_SIZE);
        assert_occupancy_within_bounds(&table);
    }

    #[test]
    fn unverified_referral_cannot_evict_live_entries() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        fill_pool(&mut table, false, now);

        let referral = referral_from(3, "10.254.0.1");
        let candidate = VerifiedCandidate::from_node(keyed_node(88, "10.201.0.1")).unwrap();
        assert!(
            table
                .admit_candidate(referral, DiscoveryProtocol::Discv5, candidate.clone(), now)
                .0
                .is_none(),
            "a referral must not evict a live unverified entry"
        );
        // Once those entries outlive their unverified lifetime, they make room.
        let later = now + crate::discovery::admission::UNVERIFIED_POOL_TTL;
        assert!(
            table
                .admit_candidate(referral, DiscoveryProtocol::Discv5, candidate, later)
                .0
                .is_some()
        );
        assert_eq!(table.connection_pool.len(), MAX_CONNECTION_POOL_SIZE);
        assert_occupancy_within_bounds(&table);
    }

    #[test]
    fn concentrated_claims_stay_within_every_bound_up_to_a_full_pool() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let mut admit = |seed: u32, ip: IpAddr, origin: ContactOrigin| {
            let candidate = VerifiedCandidate::assume_verified(bare_node(seed, ip));
            table
                .admit_candidate(origin, DiscoveryProtocol::Discv5, candidate, now)
                .1
        };
        let public = |i: u32| -> IpAddr {
            let [_, a, b, c] = i.to_be_bytes();
            Ipv4Addr::new(a + 11, b, c, 1).into()
        };
        let mut admitted = [0usize; 4];
        for i in 0..500u32 {
            // One referrer naming many networks.
            admitted[0] += usize::from(admit(i, public(i), referral_from(1, "8.8.8.8")));
            // Many referrers on one network naming many networks.
            let neighbour = ContactOrigin::referral(
                H256::from_low_u64_be(u64::from(i) + 1000),
                Ipv4Addr::new(9, 9, 9, u8::try_from(i % 250).unwrap()).into(),
            );
            admitted[1] += usize::from(admit(i + 1000, public(i + 1000), neighbour));
            // Many unrelated nodes on one advertised network.
            let host = Ipv4Addr::new(7, 7, 7, u8::try_from(i % 250).unwrap());
            let unrelated = ContactOrigin::referral(
                H256::from_low_u64_be(u64::from(i) + 2000),
                public(i + 2000),
            );
            admitted[2] += usize::from(admit(i + 2000, host.into(), unrelated));
            // One private host under many identities.
            let lan_host: IpAddr = Ipv4Addr::new(192, 168, 1, 9).into();
            let identity = ContactOrigin::direct(bare_node(i + 3000, lan_host).node_id(), lan_host);
            admitted[3] += usize::from(admit(i + 3000, lan_host, identity));
        }
        assert_eq!(admitted, [32, 64, 64, 64]);

        // Unrelated nodes fill what is left; the pool stays full and within bounds.
        for i in 10_000..22_000u32 {
            let ip = public(i);
            admit(i, ip, ContactOrigin::direct(bare_node(i, ip).node_id(), ip));
        }
        assert_eq!(table.connection_pool.len(), MAX_CONNECTION_POOL_SIZE);
        assert_occupancy_within_bounds(&table);
    }

    #[test]
    fn one_private_host_cannot_fill_a_bucket() {
        for host in ["192.168.1.9", "fd00::9", "127.0.0.1"] {
            let mut table = table_with(FixedAnswer(true));
            let now = Instant::now();
            for node in farthest_bucket_nodes(20, |_| host.to_string()) {
                let origin = ContactOrigin::direct(node.node_id(), node.ip);
                table.admit_candidate(
                    origin,
                    DiscoveryProtocol::Discv4,
                    VerifiedCandidate::from_node(node).unwrap(),
                    now,
                );
            }
            let bucket = &table.buckets[NUMBER_OF_BUCKETS - 1];
            assert_eq!(
                bucket.contacts.len() + bucket.replacements.len(),
                MAX_BUCKET_PER_PREFIX,
                "{host} must not take a bucket over with many identities"
            );
        }
    }

    #[test]
    fn a_flat_private_network_fills_buckets_freely() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let total = MAX_NODES_PER_BUCKET + MAX_REPLACEMENTS_PER_BUCKET;
        for node in farthest_bucket_nodes(total, |i| format!("172.16.0.{}", i + 1)) {
            let origin = ContactOrigin::direct(node.node_id(), node.ip);
            table.admit_candidate(
                origin,
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::from_node(node).unwrap(),
                now,
            );
        }
        let bucket = &table.buckets[NUMBER_OF_BUCKETS - 1];
        assert_eq!(bucket.contacts.len(), MAX_NODES_PER_BUCKET);
        assert_eq!(bucket.replacements.len(), MAX_REPLACEMENTS_PER_BUCKET);
        assert_eq!(table.connection_pool.len(), total);
    }

    #[test]
    fn expired_entries_are_pruned_and_counters_follow() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        for i in 0..10u32 {
            table.admit_candidate(
                referral_from(1, "8.8.8.8"),
                DiscoveryProtocol::Discv5,
                public_candidate(i),
                now,
            );
        }
        assert_eq!(table.connection_pool.len(), 10);
        assert!(table.pool_counters.key_count() > 0);
        table.expire_pool_entries(now + crate::discovery::admission::UNVERIFIED_POOL_TTL);
        assert!(table.connection_pool.is_empty());
        assert_eq!(table.pool_counters.key_count(), 0);
        assert!(
            table.iter_contacts().next().is_none(),
            "routing contacts leave with their pool entry"
        );
    }

    #[test]
    fn repeated_referrals_neither_refresh_nor_move_attribution() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let candidate = public_candidate(1);
        let node_id = candidate.node_id();
        table.admit_candidate(
            referral_from(1, "8.8.8.8"),
            DiscoveryProtocol::Discv5,
            candidate.clone(),
            now,
        );
        let later = now + Duration::from_secs(60);
        table.admit_candidate(
            referral_from(2, "9.9.9.9"),
            DiscoveryProtocol::Discv5,
            candidate,
            later,
        );
        let entry = table.connection_pool.get(&node_id).unwrap();
        assert_eq!(entry.unverified_since, now);
        assert_eq!(entry.origin.referrer(), Some(H256::repeat_byte(1)));
        assert_eq!(table.pool_counters.sender_count(&H256::repeat_byte(2)), 0);
    }

    #[test]
    fn a_newer_record_moves_the_endpoint_and_its_accounting() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let signer = secp256k1::SecretKey::from_slice(&[21u8; 32]).unwrap();
        let record_at = |seq: u64, ip: Ipv4Addr| {
            NodeRecord::from_pairs(
                seq,
                &signer,
                NodeRecordPairs {
                    ip: Some(ip),
                    udp_port: Some(30303),
                    tcp_port: Some(30303),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let first =
            VerifiedCandidate::from_record(record_at(1, Ipv4Addr::new(1, 1, 1, 1))).unwrap();
        let node_id = first.node_id();
        table.admit_candidate(ContactOrigin::Dns, DiscoveryProtocol::Discv5, first, now);
        let endpoint = bond_v4(&mut table, node_id, now);
        assert!(table.get_contact(&node_id).unwrap().was_validated(now));

        let moved =
            VerifiedCandidate::from_record(record_at(2, Ipv4Addr::new(2, 2, 2, 2))).unwrap();
        let retained = table
            .admit_candidate(
                referral_from(1, "8.8.8.8"),
                DiscoveryProtocol::Discv5,
                moved,
                now,
            )
            .0
            .unwrap();
        assert_eq!(retained.node.ip, "2.2.2.2".parse::<IpAddr>().unwrap());
        let contact = table.get_contact(&node_id).unwrap();
        assert!(
            !contact.was_validated(now),
            "a moved endpoint must be validated afresh"
        );
        assert_ne!(contact.endpoint(), endpoint);
        let count_at = |ip: &str| {
            let key = DiversityKey::of(ip.parse().unwrap());
            table.pool_counters.endpoint_count(&key)
        };
        assert_eq!(count_at("1.1.1.1"), 0);
        assert_eq!(count_at("2.2.2.2"), 1);

        // A stale record never moves it back, and lookups get the retained endpoint.
        let stale =
            VerifiedCandidate::from_record(record_at(1, Ipv4Addr::new(1, 1, 1, 1))).unwrap();
        let retained = table
            .admit_candidate(
                referral_from(1, "8.8.8.8"),
                DiscoveryProtocol::Discv5,
                stale,
                now,
            )
            .0
            .unwrap();
        assert_eq!(retained.node.ip, "2.2.2.2".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn a_filter_rejection_survives_the_loss_of_bucket_membership() {
        let mut table = table_with(FixedAnswer(false));
        let (node_id, record) = record_for(30, 1);
        let now = Instant::now();
        table.admit_candidate(
            ContactOrigin::Dns,
            DiscoveryProtocol::Discv5,
            VerifiedCandidate::from_record(record).unwrap(),
            now,
        );
        let idx = table.bucket_for(&node_id).unwrap();
        assert!(table.buckets[idx].remove_any(&node_id));
        assert!(table.connection_pool.contains_key(&node_id));
        assert!(
            table.do_get_contact_to_initiate().is_none(),
            "a rejected pool entry must never be dialed"
        );
    }

    #[test]
    fn a_validated_replacement_is_never_evicted_by_an_unverified_newcomer() {
        let now = Instant::now();
        let mut bucket = KBucket::default();
        for i in 0..MAX_NODES_PER_BUCKET {
            let (id, c) = dummy_contact(u8::try_from(i).unwrap());
            bucket.insert(id, c);
        }
        for i in 0..MAX_REPLACEMENTS_PER_BUCKET {
            let node = keyed_node(u64::try_from(i).unwrap() + 300, "8.8.8.8");
            let mut contact = Contact::new(node.clone(), DiscoveryProtocol::Discv4);
            let token = PingToken::V4(H256::repeat_byte(1));
            contact.record_ping_sent(token.clone(), contact.endpoint(), now);
            assert!(contact.accept_pong(&token, contact.endpoint(), now));
            assert!(bucket.insert_replacement(node.node_id(), contact, now));
        }
        let (newcomer_id, newcomer) = dummy_contact(200);
        assert!(!bucket.insert_replacement(newcomer_id, newcomer, now));
        assert_eq!(bucket.replacements.len(), MAX_REPLACEMENTS_PER_BUCKET);
        assert!(
            bucket
                .replacements
                .iter()
                .all(|(_, c)| c.was_validated(now))
        );
    }

    #[test]
    fn a_pooled_node_gets_a_routing_contact_once_it_contacts_us() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let referral = referral_from(1, "8.8.8.8");
        let nodes = farthest_bucket_nodes(3, |i| format!("{}.2.3.1", i + 40));
        for node in &nodes {
            table.admit_candidate(
                referral,
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::from_node(node.clone()).unwrap(),
                now,
            );
        }
        // The bucket kept the referrer's quota; the third referral is pool-only.
        let pooled = &nodes[2];
        let pooled_id = pooled.node_id();
        assert!(table.connection_pool.contains_key(&pooled_id));
        assert!(!table.contact_exists(&pooled_id));

        // It then pings us from another port: it becomes a routing contact at the
        // endpoint it contacted us from, attributed to itself, and can be bonded.
        let mut observed = pooled.clone();
        observed.udp_port = 30400;
        let (retained, inserted) = table.admit_candidate(
            ContactOrigin::direct(pooled_id, observed.ip),
            DiscoveryProtocol::Discv4,
            VerifiedCandidate::from_node(observed.clone()).unwrap(),
            now,
        );
        assert!(!inserted, "the node was already pooled");
        assert_eq!(retained.unwrap().node.udp_port, 30400);
        let contact = table.get_contact(&pooled_id).expect("routing contact");
        assert_eq!(contact.endpoint(), DiscoveryEndpoint::of_node(&observed));
        assert!(contact.origin.referrer().is_none());
        let endpoint = bond_v4(&mut table, pooled_id, now);
        assert_eq!(endpoint.port, 30400);
        // Pool accounting still belongs to the original referral.
        assert_eq!(
            table
                .connection_pool
                .get(&pooled_id)
                .unwrap()
                .origin
                .referrer(),
            Some(H256::repeat_byte(1))
        );
        assert_eq!(table.pool_counters.sender_count(&H256::repeat_byte(1)), 3);
    }

    /// Signed records, at sequence number `seq`, for nodes in the farthest bucket, the
    /// `i`-th one on network `60 + i`, each with the seed of its owner's key.
    fn farthest_bucket_records(count: usize, seq: u64) -> Vec<(u8, NodeRecord)> {
        let mut records = Vec::new();
        let mut seed = 0u8;
        while records.len() < count {
            seed += 1;
            let network = u8::try_from(records.len()).unwrap() + 60;
            let record = signed_record(
                seed,
                seq,
                NodeRecordPairs {
                    ip: Some(Ipv4Addr::new(network, 2, 3, 1)),
                    udp_port: Some(30303),
                    tcp_port: Some(30303),
                    snap: Some(vec![1]),
                    ..Default::default()
                },
            );
            if record.node_id().unwrap().as_bytes()[0] & 0x80 != 0 {
                records.push((seed, record));
            }
        }
        records
    }

    fn signed_record(seed: u8, seq: u64, pairs: NodeRecordPairs) -> NodeRecord {
        let signer = secp256k1::SecretKey::from_slice(&[seed; 32]).unwrap();
        NodeRecord::from_pairs(seq, &signer, pairs).unwrap()
    }

    /// `record` edited by its owner, whose key is `[seed; 32]`.
    fn edited(
        record: &NodeRecord,
        seed: u8,
        edit: impl FnOnce(&mut NodeRecordPairs),
    ) -> NodeRecord {
        let signer = secp256k1::SecretKey::from_slice(&[seed; 32]).unwrap();
        let mut record = record.clone();
        record.edit(&signer, edit).unwrap();
        record
    }

    /// Admits `record` as learned with `origin` and returns its owner's id.
    fn admit_record(
        table: &mut PeerTableServer,
        origin: ContactOrigin,
        record: &NodeRecord,
        now: Instant,
    ) -> H256 {
        table.admit_candidate(
            origin,
            DiscoveryProtocol::Discv5,
            VerifiedCandidate::from_record(record.clone()).unwrap(),
            now,
        );
        record.node_id().unwrap()
    }

    /// A table holding a signed referral in its pool that has no routing contact, because
    /// its referrer already holds its share of the bucket. Also returns the referral's
    /// record, at sequence number 5, and the seed of its owner's key.
    fn table_with_pool_only_referral(now: Instant) -> (PeerTableServer, u8, NodeRecord) {
        let mut table = table_with(FixedAnswer(true));
        let records = farthest_bucket_records(3, 5);
        for (_, record) in &records {
            admit_record(&mut table, referral_from(1, "8.8.8.8"), record, now);
        }
        let (seed, pooled) = records[2].clone();
        let node_id = pooled.node_id().unwrap();
        assert!(table.connection_pool.contains_key(&node_id));
        assert!(!table.contact_exists(&node_id));
        (table, seed, pooled)
    }

    #[test]
    fn a_restored_contact_carries_the_exact_pooled_record() {
        let now = Instant::now();
        let (mut table, seed, pooled) = table_with_pool_only_referral(now);
        let node = Node::from_enr(&pooled).unwrap();
        let node_id = node.node_id();

        // A bare PING restores the contact with everything the pool knows.
        let (retained, inserted) = table.do_insert_if_new(node, DiscoveryProtocol::Discv4, now);
        assert!(retained.is_some() && !inserted);
        let contact = table.get_contact(&node_id).expect("routing contact");
        assert_eq!(contact.record.as_ref(), Some(&pooled));
        assert_eq!(contact.passes_filter, Some(true));
        let held = |table: &PeerTableServer| {
            let pool = table.connection_pool.get(&node_id).unwrap();
            let contact = table.get_contact(&node_id).unwrap();
            assert_eq!(pool.record, contact.record, "pool and contact agree");
            pool.record.clone().unwrap()
        };

        // A conflicting record at the same sequence number changes neither.
        let conflicting = signed_record(
            seed,
            5,
            NodeRecordPairs {
                ip: Some(Ipv4Addr::new(66, 6, 6, 6)),
                udp_port: Some(30303),
                ..Default::default()
            },
        );
        admit_record(&mut table, ContactOrigin::Dns, &conflicting, now);
        assert_eq!(held(&table), pooled);

        // A newer one replaces both.
        let newer = edited(&pooled, seed, |pairs| pairs.tcp_port = Some(30305));
        admit_record(&mut table, ContactOrigin::Dns, &newer, now);
        assert_eq!(held(&table), newer);
    }

    #[test]
    fn an_enr_response_never_rolls_back_the_pooled_record() {
        let now = Instant::now();
        let (mut table, seed, pooled) = table_with_pool_only_referral(now);
        let node = Node::from_enr(&pooled).unwrap();
        let node_id = node.node_id();
        table.do_insert_if_new(node, DiscoveryProtocol::Discv4, now);
        let endpoint = bond_v4(&mut table, node_id, now);

        let mut respond = |record: &NodeRecord| {
            let hash = H256::random();
            table.do_record_enr_request_sent(node_id, hash, endpoint, now);
            let stored = table.do_accept_enr_response(node_id, endpoint, hash, record.clone(), now);
            let held = table.connection_pool.get(&node_id).unwrap().record.clone();
            assert_eq!(held, table.get_contact(&node_id).unwrap().record);
            (stored, held.unwrap())
        };
        // Older, and same sequence number with other content.
        for seq in [4, 5] {
            let other = signed_record(
                seed,
                seq,
                NodeRecordPairs {
                    ip: pooled.pairs().ip,
                    udp_port: Some(30303),
                    tcp_port: Some(1),
                    ..Default::default()
                },
            );
            assert_eq!(respond(&other), (false, pooled.clone()), "seq {seq}");
        }
        assert_eq!(respond(&pooled), (true, pooled.clone()), "idempotent");
        let newer = edited(&pooled, seed, |pairs| pairs.snap = None);
        assert_eq!(respond(&newer), (true, newer.clone()));
    }

    #[test]
    fn an_enr_response_naming_a_malformed_port_is_refused() {
        let mut table = table_with(FixedAnswer(true));
        let now = Instant::now();
        let seed = 41;
        let node = Node::from_enr(&signed_record(
            seed,
            1,
            NodeRecordPairs {
                ip6: Some("2a01:4f8::1".parse().unwrap()),
                udp_port: Some(30303),
                ..Default::default()
            },
        ))
        .unwrap();
        let node_id = node.node_id();
        table.do_insert_if_new(node, DiscoveryProtocol::Discv4, now);
        let endpoint = bond_v4(&mut table, node_id, now);

        let mut pairs = NodeRecordPairs {
            ip6: Some("2a01:4f8::1".parse().unwrap()),
            udp_port: Some(30303),
            ..Default::default()
        };
        // Three bytes are no port.
        assert!(pairs.set_extra(b"udp6", Bytes::from_static(&[1, 2, 3])));
        let malformed = signed_record(seed, 2, pairs);
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(1), endpoint, now);
        assert!(!table.do_accept_enr_response(
            node_id,
            endpoint,
            H256::repeat_byte(1),
            malformed,
            now
        ));
        let contact = table.get_contact(&node_id).unwrap();
        assert!(contact.record.is_none(), "it must not be cached");
        assert_eq!(contact.passes_filter, None, "nor judged by the filter");

        // One that names no endpoint is kept, and leaves the contact where it is.
        let endpointless = signed_record(seed, 3, Default::default());
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(2), endpoint, now);
        assert!(table.do_accept_enr_response(
            node_id,
            endpoint,
            H256::repeat_byte(2),
            endpointless.clone(),
            now
        ));
        let contact = table.get_contact(&node_id).unwrap();
        assert_eq!(contact.record, Some(endpointless));
        assert_eq!(contact.endpoint(), endpoint);
    }

    #[test]
    fn a_reciprocal_ping_targets_the_retained_endpoint_and_bonds() {
        let now = Instant::now();
        let (mut table, _, pooled) = table_with_pool_only_referral(now);
        let signed = Node::from_enr(&pooled).unwrap();
        let node_id = signed.node_id();

        // The PING arrives from elsewhere; the signed endpoint is kept and is the one to
        // bond with.
        let mut elsewhere = signed.clone();
        elsewhere.ip = "66.6.6.6".parse().unwrap();
        let (to_ping, _) = table.do_insert_if_new(elsewhere, DiscoveryProtocol::Discv4, now);
        let to_ping = to_ping.expect("a new routing contact must be bonded with");
        assert_eq!(to_ping.udp_addr(), signed.udp_addr());

        // A PING sent there is registered, and its PONG completes the bond.
        let target = DiscoveryEndpoint::of_node(&to_ping);
        let token = PingToken::V4(H256::repeat_byte(3));
        table
            .get_contact_mut(&node_id)
            .unwrap()
            .record_ping_sent(token.clone(), target, now);
        assert!(
            table
                .do_record_pong_received(node_id, &token, target, now)
                .is_some()
        );
        assert!(matches!(
            table.do_validate_contact(node_id, signed.ip, now),
            ContactValidation::Valid(_)
        ));
        // An existing contact is not bonded with again.
        assert!(
            table
                .do_insert_if_new(signed, DiscoveryProtocol::Discv4, now)
                .0
                .is_none()
        );
    }

    #[test]
    fn only_an_unproven_claim_of_a_third_party_follows_a_ping() {
        let now = Instant::now();
        let home = keyed_node(501, "20.2.3.1");
        let node_id = home.node_id();
        let mut elsewhere = home.clone();
        elsewhere.ip = "66.6.6.6".parse().unwrap();
        let referral = referral_from(1, "8.8.8.8");
        let direct = ContactOrigin::direct(node_id, home.ip);

        // Where the contact sits after the node pings from elsewhere, for a pool entry of
        // `origin` without a routing contact, prepared by `prepare`.
        let after_ping = |origin: ContactOrigin, prepare: &dyn Fn(&mut PeerTableServer)| {
            let mut table = table_with(FixedAnswer(true));
            let candidate = VerifiedCandidate::from_node(home.clone()).unwrap();
            table.admit_candidate(origin, DiscoveryProtocol::Discv4, candidate, now);
            table.remove_contact(&node_id);
            prepare(&mut table);
            let (retained, _) =
                table.do_insert_if_new(elsewhere.clone(), DiscoveryProtocol::Discv4, now);
            let contact = table.get_contact(&node_id).unwrap();
            assert_eq!(retained.as_ref(), Some(&contact.node));
            contact.node.ip
        };

        assert_eq!(
            after_ping(referral, &|_| {}),
            elsewhere.ip,
            "a bare referral is only a claim"
        );
        for origin in [direct, ContactOrigin::Configured, ContactOrigin::Dns] {
            assert_eq!(after_ping(origin, &|_| {}), home.ip, "{origin:?}");
        }
        let connect = |table: &mut PeerTableServer| {
            let peer = PeerData::new(home.clone(), None, None, vec![], None);
            table.peers.insert(node_id, peer);
        };
        assert_eq!(after_ping(referral, &connect), home.ip, "connected");
        let verify = |table: &mut PeerTableServer| {
            table
                .connection_pool
                .get_mut(&node_id)
                .unwrap()
                .validated_at = Some(now);
        };
        assert_eq!(after_ping(referral, &verify), home.ip, "verified");
    }

    /// A signed node at `8.1.2.3:30303` with a routing contact bonded over discv4.
    fn bonded_signed_contact(now: Instant) -> (PeerTableServer, H256, u8, NodeRecord) {
        let mut table = table_with(FixedAnswer(true));
        let seed = 31;
        let record = signed_record(
            seed,
            1,
            NodeRecordPairs {
                ip: Some(Ipv4Addr::new(8, 1, 2, 3)),
                udp_port: Some(30303),
                tcp_port: Some(30303),
                snap: Some(vec![1]),
                ..Default::default()
            },
        );
        let referral = referral_from(1, "8.8.8.8");
        let node_id = admit_record(&mut table, referral, &record, now);
        bond_v4(&mut table, node_id, now);
        (table, node_id, seed, record)
    }

    #[test]
    fn an_expired_proof_no_longer_protects_an_entry() {
        let now = Instant::now();
        let (mut table, node_id, _, _) = bonded_signed_contact(now);
        let unverified_ttl = crate::discovery::admission::UNVERIFIED_POOL_TTL;

        table.expire_pool_entries(now + ENDPOINT_PROOF_TTL);
        assert!(table.connection_pool.contains_key(&node_id), "live proof");
        let grace = now + ENDPOINT_PROOF_TTL + unverified_ttl - Duration::from_secs(1);
        table.expire_pool_entries(grace);
        assert!(
            table.connection_pool.contains_key(&node_id),
            "time to prove itself again"
        );

        // An active connection protects it whatever its proof.
        let peer = PeerData::new(keyed_node(1, "8.1.2.3"), None, None, vec![], None);
        table.peers.insert(node_id, peer);
        let expired = now + ENDPOINT_PROOF_TTL + unverified_ttl;
        table.expire_pool_entries(expired);
        assert!(table.connection_pool.contains_key(&node_id), "connected");

        table.peers.swap_remove(&node_id);
        table.expire_pool_entries(expired);
        assert!(
            !table.connection_pool.contains_key(&node_id),
            "an unreachable node must not hold its place forever"
        );
        assert_eq!(table.pool_counters.key_count(), 0);
    }

    #[test]
    fn a_udp_port_change_keeps_the_protection_the_bond_still_gives() {
        let now = Instant::now();
        let (mut table, node_id, seed, record) = bonded_signed_contact(now);
        // Well past the unverified lifetime of the original insertion.
        let later = now + Duration::from_secs(60 * 60);
        let moved = edited(&record, seed, |pairs| pairs.udp_port = Some(30399));
        admit_record(&mut table, referral_from(1, "8.8.8.8"), &moved, later);

        let contact = table.get_contact(&node_id).unwrap();
        assert_eq!(contact.endpoint().port, 30399);
        assert!(
            contact
                .live_proof(DiscoveryProtocol::Discv4, later)
                .is_some()
        );
        table.expire_pool_entries(later);
        assert!(
            table.contact_exists(&node_id),
            "a contact that is still bonded must not be pruned"
        );

        // An IP change does void the bond, and starts a full unverified period.
        let moved = edited(&moved, seed, |pairs| {
            pairs.ip = Some(Ipv4Addr::new(8, 1, 2, 4))
        });
        admit_record(&mut table, referral_from(1, "8.8.8.8"), &moved, later);
        assert!(!table.get_contact(&node_id).unwrap().was_validated(later));
        let unverified_ttl = crate::discovery::admission::UNVERIFIED_POOL_TTL;
        table.expire_pool_entries(later + unverified_ttl - Duration::from_secs(1));
        assert!(table.contact_exists(&node_id));
        table.expire_pool_entries(later + unverified_ttl);
        assert!(!table.connection_pool.contains_key(&node_id));
    }

    #[tokio::test]
    async fn an_unwanted_node_stays_excluded_without_its_routing_contact() {
        let now = Instant::now();
        let (server, node_id, _, _) = bonded_signed_contact(now);
        assert!(server.is_snap_candidate(&node_id), "dialable so far");

        let table = server.start();
        table.set_unwanted(node_id).unwrap();
        // The contact becomes disposable and is pruned; the pool entry stays.
        table.set_disposable(node_id).unwrap();
        table.prune_table().unwrap();
        assert!(table.get_contact(node_id).await.unwrap().is_none());
        assert_eq!(
            table
                .get_closest_from_pool(H256::zero(), 1)
                .await
                .unwrap()
                .len(),
            1
        );
        for _ in 0..2 {
            assert!(
                table.get_contact_to_initiate().await.unwrap().is_none(),
                "losing the contact must not make an unwanted node dialable again"
            );
            table.requeue_snap_candidates().unwrap();
        }
    }

    fn snap_indexed(table: &PeerTableServer, node_id: &H256) -> [bool; 4] {
        [
            table.known_snap_candidates.contains_key(node_id),
            table.snap_priority_set.contains(node_id),
            table.snap_priority_pool.contains(node_id),
            table.already_tried_peers.contains(node_id),
        ]
    }

    #[test]
    fn eviction_and_a_lost_capability_clear_every_dialing_index() {
        let now = Instant::now();
        let (mut table, node_id, _, _) = bonded_signed_contact(now);
        assert_eq!(snap_indexed(&table, &node_id), [true, true, true, false]);
        table.already_tried_peers.insert(node_id);
        table.evict_pool_entry(&node_id);
        assert_eq!(snap_indexed(&table, &node_id), [false; 4], "evicted");

        let (mut table, node_id, seed, record) = bonded_signed_contact(now);
        let without_snap = edited(&record, seed, |pairs| pairs.snap = None);
        admit_record(&mut table, referral_from(1, "8.8.8.8"), &without_snap, now);
        assert_eq!(
            snap_indexed(&table, &node_id),
            [false; 4],
            "a record without snap gives up its priority"
        );
        // It is still an ordinary connection candidate.
        assert!(table.do_get_contact_to_initiate().is_some());
    }

    #[test]
    fn a_tcp_port_change_allows_an_immediate_redial() {
        let now = Instant::now();
        let (mut table, node_id, seed, record) = bonded_signed_contact(now);
        let dialed = table.do_get_contact_to_initiate().expect("first attempt");
        assert_eq!(dialed.node.tcp_port, 30303);
        assert!(table.already_tried_peers.contains(&node_id));

        let moved = edited(&record, seed, |pairs| pairs.tcp_port = Some(30310));
        admit_record(&mut table, referral_from(1, "8.8.8.8"), &moved, now);
        let dialed = table
            .do_get_contact_to_initiate()
            .expect("the new listener must be tried at once");
        assert_eq!(dialed.node.tcp_port, 30310);
        assert!(
            table.get_contact(&node_id).unwrap().was_validated(now),
            "the UDP endpoint did not move"
        );
    }

    #[test]
    fn a_record_is_relayed_only_while_its_own_endpoint_is_proven() {
        let now = Instant::now();
        let mut table = table_with(FixedAnswer(true));
        let seed = 31;
        let record = signed_record(
            seed,
            1,
            NodeRecordPairs {
                ip: Some(Ipv4Addr::new(8, 1, 2, 3)),
                udp_port: Some(30303),
                ..Default::default()
            },
        );
        let referral = referral_from(1, "8.8.8.8");
        let node_id = admit_record(&mut table, referral, &record, now);
        let all: Vec<u32> = (1..=256).collect();
        assert!(
            table.do_get_nodes_at_distances(&all, now).is_empty(),
            "a signed referral nobody verified must not be relayed"
        );

        bond_v4(&mut table, node_id, now);
        assert_eq!(
            table.do_get_nodes_at_distances(&all, now),
            std::slice::from_ref(&record)
        );
        let expired = now + ENDPOINT_PROOF_TTL + Duration::from_secs(1);
        assert!(table.do_get_nodes_at_distances(&all, expired).is_empty());

        // The bond survives a port change, but says nothing about the new socket.
        let moved = edited(&record, seed, |pairs| pairs.udp_port = Some(30399));
        admit_record(&mut table, referral, &moved, now);
        assert!(table.get_contact(&node_id).unwrap().was_validated(now));
        assert!(
            !table
                .get_contact(&node_id)
                .unwrap()
                .has_proven_endpoint(now)
        );
        assert!(table.do_get_nodes_at_distances(&all, now).is_empty());
        bond_v4(&mut table, node_id, now);
        assert_eq!(table.do_get_nodes_at_distances(&all, now), [moved]);
    }

    #[test]
    fn a_dual_stack_record_is_not_relayed_on_the_proof_of_one_address() {
        let now = Instant::now();
        let mut table = table_with(FixedAnswer(true));
        let seed = 32;
        let record = signed_record(
            seed,
            1,
            NodeRecordPairs {
                ip: Some(Ipv4Addr::new(8, 1, 2, 3)),
                ip6: Some("2a01:4f8::7".parse().unwrap()),
                udp_port: Some(30303),
                ..Default::default()
            },
        );
        let referral = referral_from(1, "8.8.8.8");
        let node_id = admit_record(&mut table, referral, &record, now);
        bond_v4(&mut table, node_id, now);
        assert!(
            table
                .get_contact(&node_id)
                .unwrap()
                .has_proven_endpoint(now)
        );
        let all: Vec<u32> = (1..=256).collect();
        assert!(
            table.do_get_nodes_at_distances(&all, now).is_empty(),
            "a recipient preferring IPv6 would get an address nobody proved"
        );

        // Once the record names only the proven address, it is relayed.
        let single = edited(&record, seed, |pairs| pairs.ip6 = None);
        admit_record(&mut table, referral, &single, now);
        assert_eq!(table.do_get_nodes_at_distances(&all, now), [single]);
    }

    #[test]
    fn an_endpoint_the_node_was_seen_at_stays_put_through_repeated_restorations() {
        let now = Instant::now();
        let home = keyed_node(601, "20.2.3.1");
        let node_id = home.node_id();
        let mut table = table_with(FixedAnswer(true));
        let candidate = VerifiedCandidate::from_node(home.clone()).unwrap();
        table.admit_candidate(
            referral_from(1, "8.8.8.8"),
            DiscoveryProtocol::Discv4,
            candidate,
            now,
        );
        let ping_from = |table: &mut PeerTableServer, ip: &str| {
            table.remove_contact(&node_id);
            let mut node = home.clone();
            node.ip = ip.parse().unwrap();
            let (retained, _) = table.do_insert_if_new(node, DiscoveryProtocol::Discv4, now);
            retained.expect("a restored contact").ip
        };

        // The referral was a bare claim: the node's own PING moves it.
        let first: IpAddr = "30.3.3.3".parse().unwrap();
        assert_eq!(ping_from(&mut table, "30.3.3.3"), first);
        // Seen once at that address, it no longer follows a PING from elsewhere.
        assert_eq!(ping_from(&mut table, "40.4.4.4"), first);
        assert_eq!(ping_from(&mut table, "50.5.5.5"), first);
        let entry = table.connection_pool.get(&node_id).unwrap();
        assert_eq!(entry.endpoint().ip, first);
        assert_eq!(
            entry.origin.referrer(),
            Some(H256::repeat_byte(1)),
            "the referrer still pays for the entry"
        );
    }

    #[test]
    fn a_ping_pins_the_referred_endpoint_it_came_from_while_the_contact_exists() {
        let now = Instant::now();
        let home = keyed_node(602, "20.2.3.1");
        let node_id = home.node_id();
        let at = |ip: &str| {
            let mut node = home.clone();
            node.ip = ip.parse().unwrap();
            node
        };
        // Seen at the referred endpoint, the node stays there. Seen only elsewhere, the
        // endpoint is still a bare claim, and the node's next PING moves it.
        for (first_ping, then_at) in [("20.2.3.1", "20.2.3.1"), ("30.3.3.3", "40.4.4.4")] {
            let mut table = table_with(FixedAnswer(true));
            table.admit_candidate(
                referral_from(1, "8.8.8.8"),
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::from_node(home.clone()).unwrap(),
                now,
            );
            assert!(table.contact_exists(&node_id));
            let (restored, _) =
                table.do_insert_if_new(at(first_ping), DiscoveryProtocol::Discv4, now);
            assert!(restored.is_none(), "the contact was already there");
            let entry = table.connection_pool.get(&node_id).unwrap();
            assert_eq!(entry.endpoint(), DiscoveryEndpoint::of_node(&home));

            table.remove_contact(&node_id);
            let (restored, _) =
                table.do_insert_if_new(at("40.4.4.4"), DiscoveryProtocol::Discv4, now);
            assert_eq!(restored.unwrap().ip, at(then_at).ip);
            let entry = table.connection_pool.get(&node_id).unwrap();
            assert_eq!(entry.endpoint().ip, at(then_at).ip);
            assert_eq!(
                entry.origin.referrer(),
                Some(H256::repeat_byte(1)),
                "the referrer still pays for the entry"
            );
        }
    }

    #[test]
    fn a_ping_pins_the_referred_endpoint_it_came_from_even_without_bucket_room() {
        let now = Instant::now();
        let mut table = table_with(FixedAnswer(true));
        // One more node of a bucket and network than the bucket holds of that network.
        let nodes: Vec<Node> = (700u64..)
            .map(|seed| keyed_node(seed, "20.2.3.1"))
            .filter(|node| node.node_id().as_bytes()[0] & 0x80 != 0)
            .take(MAX_BUCKET_PER_PREFIX + 1)
            .collect();
        for (i, node) in (1u8..).zip(&nodes) {
            table.admit_candidate(
                referral_from(i, &format!("8.8.{i}.8")),
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::from_node(node.clone()).unwrap(),
                now,
            );
        }
        let home = nodes.last().unwrap();
        let node_id = home.node_id();
        for ip in ["20.2.3.1", "40.4.4.4"] {
            let mut node = home.clone();
            node.ip = ip.parse().unwrap();
            let (restored, _) = table.do_insert_if_new(node, DiscoveryProtocol::Discv4, now);
            assert!(restored.is_none(), "its network has no room in the bucket");
            let entry = table.connection_pool.get(&node_id).unwrap();
            assert_eq!(entry.endpoint(), DiscoveryEndpoint::of_node(home));
        }
    }

    #[test]
    fn only_a_record_naming_an_endpoint_settles_a_referred_one() {
        let now = Instant::now();
        let seed = 33;
        let signed = signed_record(
            seed,
            1,
            NodeRecordPairs {
                ip: Some(Ipv4Addr::new(20, 2, 3, 1)),
                udp_port: Some(30303),
                tcp_port: Some(30303),
                ..Default::default()
            },
        );
        let endpointless = signed_record(seed, 2, NodeRecordPairs::default());
        let home = Node::from_enr(&signed).unwrap();
        let node_id = home.node_id();
        let mut elsewhere = home.clone();
        elsewhere.ip = "40.4.4.4".parse().unwrap();

        for (record, then_at) in [(&endpointless, &elsewhere), (&signed, &home)] {
            let mut table = table_with(FixedAnswer(true));
            let referral = referral_from(1, "8.8.8.8");
            table.admit_candidate(
                referral,
                DiscoveryProtocol::Discv4,
                VerifiedCandidate::from_node(home.clone()).unwrap(),
                now,
            );
            if record.endpoint().is_ok() {
                admit_record(&mut table, referral, record, now);
            } else {
                let stored = table.do_refresh_known_records(vec![(node_id, record.clone())]);
                assert_eq!(stored, 1);
            }
            let entry = table.connection_pool.get(&node_id).unwrap();
            assert_eq!(entry.record.as_ref(), Some(record));
            assert_eq!(
                entry.endpoint_is_referral_claim,
                record.endpoint().is_err(),
                "a record vouches only for the endpoint it names"
            );
            table.remove_contact(&node_id);
            table.do_insert_if_new(elsewhere.clone(), DiscoveryProtocol::Discv4, now);
            let contact = table.get_contact(&node_id).unwrap();
            assert_eq!(contact.node.ip, then_at.ip);
            assert_eq!(contact.record.as_ref(), Some(record));
        }
    }

    #[test]
    fn an_endpointless_record_updates_only_a_known_node() {
        let now = Instant::now();
        let (mut table, node_id, seed, record) = bonded_signed_contact(now);
        let endpoint = table.get_contact(&node_id).unwrap().endpoint();
        let endpointless = edited(&record, seed, |pairs| {
            pairs.ip = None;
            pairs.udp_port = None;
            pairs.tcp_port = None;
            pairs.snap = None;
        });
        assert_eq!(
            table.do_refresh_known_records(vec![(node_id, record.clone())]),
            0,
            "the same record changes nothing"
        );
        assert_eq!(
            table.do_refresh_known_records(vec![(node_id, endpointless.clone())]),
            1
        );
        let contact = table.get_contact(&node_id).unwrap();
        assert_eq!(contact.record, Some(endpointless.clone()));
        assert_eq!(contact.endpoint(), endpoint);
        let entry = table.connection_pool.get(&node_id).unwrap();
        assert_eq!(entry.record, Some(endpointless));
        assert_eq!(
            snap_indexed(&table, &node_id)[..3],
            [false; 3],
            "a record without snap gives up its priority"
        );
        assert_eq!(
            table.do_refresh_known_records(vec![(node_id, record)]),
            0,
            "an older record is refused"
        );

        // A node the table does not hold is never introduced by one.
        let stranger = signed_record(99, 3, NodeRecordPairs::default());
        let stranger_id = stranger.node_id().unwrap();
        assert_eq!(
            table.do_refresh_known_records(vec![(stranger_id, stranger)]),
            0
        );
        assert!(!table.connection_pool.contains_key(&stranger_id));
    }

    #[test]
    fn each_transport_is_used_only_when_advertised() {
        let now = Instant::now();
        let mut table = table_with(FixedAnswer(true));
        let record = |seed: u8, udp_port, tcp_port| {
            signed_record(
                seed,
                1,
                NodeRecordPairs {
                    ip: Some(Ipv4Addr::new(8, 1, seed, 3)),
                    udp_port,
                    tcp_port,
                    snap: Some(vec![1]),
                    ..Default::default()
                },
            )
        };
        let udp_only = record(1, Some(30303), None);
        let tcp_only = record(2, None, Some(30303));
        let udp_only = admit_record(&mut table, ContactOrigin::Dns, &udp_only, now);
        let tcp_only = admit_record(&mut table, ContactOrigin::Dns, &tcp_only, now);

        // Discovery: only the UDP node is a routing contact and a lookup seed.
        assert!(table.contact_exists(&udp_only));
        assert!(!table.contact_exists(&tcp_only));
        let seeds = table.do_get_closest_from_pool(H256::zero(), 16);
        assert_eq!(
            seeds.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [udp_only]
        );

        // Connections: only the TCP node is ever dialed, without burning an attempt on
        // the other.
        let dialed = table.do_get_contact_to_initiate().expect("TCP-only node");
        assert_eq!(dialed.node.node_id(), tcp_only);
        assert!(table.do_get_contact_to_initiate().is_none());
        assert!(!table.already_tried_peers.contains(&udp_only));

        // A node that stops advertising UDP leaves the routing table but not the pool.
        let gone = edited(&record(1, Some(30303), None), 1, |pairs| {
            pairs.udp_port = None;
            pairs.tcp_port = Some(30303);
        });
        admit_record(&mut table, ContactOrigin::Dns, &gone, now);
        assert!(!table.contact_exists(&udp_only));
        assert!(table.connection_pool.contains_key(&udp_only));
        assert_occupancy_within_bounds(&table);
    }
}
