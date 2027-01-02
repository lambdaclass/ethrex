//! Unified peer table for both discv4 and discv5 discovery protocols.
//!
//! This module provides a protocol-agnostic peer table that stores contact
//! information discovered through either discv4 or discv5. The key abstraction
//! is using `Bytes` for ping identifiers:
//! - discv4: converts H256 ping hash to Bytes
//! - discv5: already uses Bytes for req_id
//!
//! Each contact is tagged with the protocol that discovered it, allowing
//! protocol-specific lookups to only query compatible contacts.

use crate::{
    metrics::METRICS,
    peer_filter::{EthForkIdFilter, PeerFilter},
    rlpx::{
        connection::server::{ConnectionId, PeerConnection},
        p2p::Capability,
    },
    snap::peer_scheduler::{
        HedgeGuard, PeerRequestTuning, SnapInFlightGuard, SnapPeerScheduler, SnapSlotReservation,
    },
    types::{Node, NodeError, NodeRecord, VerifiedNodeRecord},
    utils::distance,
};
use bytes::Bytes;
use ethrex_common::{H256, U256};
use ethrex_storage::Store;
use indexmap::IndexMap;
use rand::distributions::WeightedIndex;
use rand::prelude::Distribution;
use rand::seq::SliceRandom;
use rustc_hash::{FxHashMap, FxHashSet};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{ActorRef, ActorStart as _, Context, Response, send_message_on},
};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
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
#[cfg(all(test, feature = "ethrexdb"))]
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
const MAX_SNAP_PRIORITY_POOL_SIZE: usize = 4_096;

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
            self.insert_replacement(node_id, contact);
            false
        }
    }

    /// Add a contact to the replacement list, evicting the oldest if full.
    fn insert_replacement(&mut self, node_id: H256, contact: Contact) {
        if self.replacements.len() >= MAX_REPLACEMENTS_PER_BUCKET {
            self.replacements.remove(0);
        }
        self.replacements.push((node_id, contact));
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

#[derive(Debug, Clone)]
pub struct Contact {
    pub node: Node,
    /// Whether this contact is reachable via discv4 protocol.
    pub is_discv4: bool,
    /// Whether this contact is reachable via discv5 protocol.
    pub is_discv5: bool,
    /// The timestamp when the contact was last sent a discv4 ping.
    /// If None, the contact has never been pinged over discv4.
    pub validation_timestamp: Option<Instant>,
    /// The identifier of the last unacknowledged discv4 ping sent to this contact, or
    /// None if no discv4 ping was sent yet or it was already acknowledged.
    pub ping_id: Option<Bytes>,
    /// The timestamp when the contact was last sent a discv5 ping.
    pub discv5_validation_timestamp: Option<Instant>,
    /// The request ID of the last unacknowledged discv5 ping sent to this contact.
    pub discv5_ping_id: Option<Bytes>,

    /// The hash of the last unacknowledged ENRRequest sent to this contact, or
    /// None if no request was sent yet or it was already acknowledged.
    pub enr_request_hash: Option<H256>,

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
    /// Session information for discv5 (None for discv4 contacts)
    session: Option<Session>,
}

impl Contact {
    pub fn was_validated(&self) -> bool {
        self.was_validated_for(DiscoveryProtocol::Discv4)
            || self.was_validated_for(DiscoveryProtocol::Discv5)
    }

    pub fn was_validated_for(&self, protocol: DiscoveryProtocol) -> bool {
        match protocol {
            DiscoveryProtocol::Discv4 => {
                self.validation_timestamp.is_some() && self.ping_id.is_none()
            }
            DiscoveryProtocol::Discv5 => {
                self.discv5_validation_timestamp.is_some() && self.discv5_ping_id.is_none()
            }
        }
    }

    pub fn validation_timestamp_for(&self, protocol: DiscoveryProtocol) -> Option<Instant> {
        match protocol {
            DiscoveryProtocol::Discv4 => self.validation_timestamp,
            DiscoveryProtocol::Discv5 => self.discv5_validation_timestamp,
        }
    }

    pub fn has_pending_ping_for(&self, protocol: DiscoveryProtocol) -> bool {
        match protocol {
            DiscoveryProtocol::Discv4 => self.ping_id.is_some(),
            DiscoveryProtocol::Discv5 => self.discv5_ping_id.is_some(),
        }
    }

    pub fn record_ping_sent_for(&mut self, protocol: DiscoveryProtocol, ping_id: Bytes) {
        let now = Instant::now();
        match protocol {
            DiscoveryProtocol::Discv4 => {
                self.validation_timestamp = Some(now);
                self.ping_id = Some(ping_id);
            }
            DiscoveryProtocol::Discv5 => {
                self.discv5_validation_timestamp = Some(now);
                self.discv5_ping_id = Some(ping_id);
            }
        }
    }

    pub fn record_pong_received_for(&mut self, protocol: DiscoveryProtocol, ping_id: &Bytes) {
        match protocol {
            DiscoveryProtocol::Discv4 => {
                if self.ping_id.as_ref().is_some_and(|value| value == ping_id) {
                    self.ping_id = None;
                }
            }
            DiscoveryProtocol::Discv5 => {
                if self
                    .discv5_ping_id
                    .as_ref()
                    .is_some_and(|value| value == ping_id)
                {
                    self.discv5_ping_id = None;
                }
            }
        }
    }

    pub fn clear_validation(&mut self) {
        self.validation_timestamp = None;
        self.ping_id = None;
        self.discv5_validation_timestamp = None;
        self.discv5_ping_id = None;
    }

    pub fn record_enr_request_sent(&mut self, request_hash: H256) {
        self.enr_request_hash = Some(request_hash);
    }

    /// Stores `record` if it answers the ENR request we have outstanding.
    ///
    /// Returns whether it was stored, so the caller knows whether the contact's
    /// cached [`Self::passes_filter`] still describes the record it holds. A
    /// response whose hash does not match is ignored outright: letting it
    /// through would let a peer restate its own standing from a record we
    /// refused to keep.
    pub fn record_enr_response_received(&mut self, request_hash: H256, record: NodeRecord) -> bool {
        if self
            .enr_request_hash
            .take_if(|h| *h == request_hash)
            .is_some()
        {
            if self
                .record
                .as_ref()
                .is_some_and(|existing| record.seq <= existing.seq)
            {
                return false;
            }
            self.record = Some(record);
            return true;
        }
        false
    }

    pub fn has_pending_enr_request(&self) -> bool {
        self.enr_request_hash.is_some()
    }
}

impl Contact {
    pub fn new(node: Node, protocol: DiscoveryProtocol) -> Self {
        Self {
            node,
            is_discv4: protocol == DiscoveryProtocol::Discv4,
            is_discv5: protocol == DiscoveryProtocol::Discv5,
            validation_timestamp: None,
            ping_id: None,
            discv5_validation_timestamp: None,
            discv5_ping_id: None,
            enr_request_hash: None,
            record: None,
            disposable: false,
            knows_us: true,
            unwanted: false,
            passes_filter: None,
            session: None,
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

/// Live predicate bound to `blockchain.is_state_sync_active()` so `PeerTableServer` enforces the
/// 25% snap-peer slot reserve iff the node currently advertises `snap` in RLPx `Hello`.
#[derive(Clone)]
pub struct SnapSlotReserveCheck(pub Arc<dyn Fn() -> bool + Send + Sync>);

impl std::fmt::Debug for SnapSlotReserveCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SnapSlotReserveCheck(..)")
    }
}

#[protocol]
pub trait PeerTableServerProtocol: Send + Sync {
    // Send (cast) methods
    fn new_contacts(&self, nodes: Vec<Node>, protocol: DiscoveryProtocol)
    -> Result<(), ActorError>;
    /// Dials these nodes, which are contacts already, once before any other contact. Replaces the
    /// nodes of an earlier call that were not dialed yet.
    fn dial_first(&self, nodes: Vec<Node>) -> Result<(), ActorError>;
    /// Adds or updates the contacts of the records whose signature verifies.
    fn new_contact_records(&self, node_records: Vec<NodeRecord>) -> Result<(), ActorError>;
    /// [`Self::new_contact_records`] for records verified before they are sent here.
    fn new_verified_contact_records(
        &self,
        node_records: Vec<VerifiedNodeRecord>,
    ) -> Result<(), ActorError>;
    /// Re-enqueues previously tried, still-disconnected, filter-passing snap-capable contacts
    /// back into the snap priority dial queue so DNS discovery wraparound can retry peers whose
    /// slots opened up without waiting for a full random connection-pool cycle.
    fn requeue_snap_candidates(&self) -> Result<(), ActorError>;
    fn set_session_info(&self, node_id: H256, session: Session) -> Result<(), ActorError>;
    /// Removes `node_id`'s entry if it was registered for `connection_id`, and drops
    /// the node's discv5 session unless another connection still holds the entry.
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
    fn record_ping_sent(
        &self,
        node_id: H256,
        ping_id: Bytes,
        protocol: DiscoveryProtocol,
        endpoint: SocketAddr,
    ) -> Result<(), ActorError>;
    fn record_pong_received(
        &self,
        node_id: H256,
        ping_id: Bytes,
        protocol: DiscoveryProtocol,
        endpoint: SocketAddr,
    ) -> Result<(), ActorError>;
    fn record_enr_request_sent(&self, node_id: H256, request_hash: H256) -> Result<(), ActorError>;
    fn record_enr_response_received(
        &self,
        node_id: H256,
        request_hash: H256,
        record: NodeRecord,
    ) -> Result<(), ActorError>;
    fn set_disposable(&self, node_id: H256) -> Result<(), ActorError>;
    fn mark_knows_us(&self, node_id: H256) -> Result<(), ActorError>;
    fn prune_table(&self) -> Result<(), ActorError>;
    fn disconnect_non_snap_peers(&self) -> Result<(), ActorError>;
    /// Disconnects every connected peer that did not negotiate snap/1, including peers that
    /// negotiated snap/2, which has no trie nodes, so a sync that heals the trie can fill their
    /// slots.
    fn disconnect_non_snap1_peers(&self) -> Result<(), ActorError>;
    /// Binds a live predicate (typically `|| blockchain.is_state_sync_active()`) controlling the
    /// 25% (min 1) snap-peer slot reserve so the reserve tracks the exact same condition as RLPx
    /// `Hello` snap capability advertisement with zero mode-transition lag or drift.
    fn bind_snap_slot_reserve_check(&self, check: SnapSlotReserveCheck) -> Result<(), ActorError>;
    /// Binds a live predicate (`|| blockchain.state_sync_needs_trie_nodes()`) that says whether the
    /// running sync takes snap/1. While it does, a peer that negotiated snap/2 is not registered.
    fn bind_needs_snap1_check(&self, check: SnapSlotReserveCheck) -> Result<(), ActorError>;
    /// Disconnects every connected peer that did not negotiate snap/2, including peers that
    /// negotiated only snap/1, so a sync that needs snap/2 can fill their slots.
    fn disconnect_non_snap2_peers(&self) -> Result<(), ActorError>;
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
    /// Batch-fetch up to `max_count` contacts to dial in a single actor round-trip.
    fn get_contacts_to_initiate_batch(&self, max_count: usize) -> Response<Vec<Contact>>;
    fn get_contact_for_enr_lookup(&self) -> Response<Option<Box<Contact>>>;
    /// Batch-fetch up to `max_count` validated discv4 contacts missing an ENR.
    fn get_contacts_for_enr_lookup_batch(&self, max_count: usize) -> Response<Vec<Contact>>;
    fn get_closest_from_pool(&self, target: H256, count: usize) -> Response<Vec<(H256, Node)>>;
    /// Fetch up to `count` closest nodes for iterative lookup, preferring already-validated
    /// (`bonded == true`) contacts supporting `protocol` before falling back to unvalidated
    /// `connection_pool` entries (`bonded == false`).
    fn get_closest_bonded_for_lookup(
        &self,
        target: H256,
        count: usize,
        protocol: DiscoveryProtocol,
    ) -> Response<Vec<(H256, Node, bool)>>;
    fn get_contact(&self, node_id: H256) -> Response<Option<Box<Contact>>>;
    fn get_contact_to_revalidate(
        &self,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
    ) -> Response<Option<Box<Contact>>>;
    /// Batch-fetch up to `max_count` contacts needing Ping revalidation, prioritizing
    /// never-pinged contacts first so cold-start discovery establishes bonds rapidly.
    fn get_contacts_to_revalidate_batch(
        &self,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
        max_count: usize,
    ) -> Response<Vec<Contact>>;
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
        reservation: SnapSlotReservation,
    ) -> Response<Option<SnapPeerSelection>>;
    /// Selects a strictly higher-ranked peer than `primary_peer` to hedge a lingering snap request
    /// evaluated at `probe_bytes` (e.g. 1 MiB for AccountRange, 512 KiB for StorageRanges).
    fn get_snap_hedge_peer(
        &self,
        capabilities: Vec<Capability>,
        scheduler: Arc<SnapPeerScheduler>,
        primary_peer: H256,
        probe_bytes: u64,
    ) -> Response<Option<SnapHedgeSelection>>;
    /// Read-only predicate: is there any eligible peer matching `capabilities`?
    /// Does not reserve a slot; use for capacity/rotation probes only.
    fn has_eligible_peer(&self, capabilities: Vec<Capability>) -> Response<bool>;
    fn get_score(&self, node_id: H256) -> Response<i64>;
    fn get_connected_nodes(&self) -> Response<Vec<Node>>;
    /// Every connected peer with the eth version negotiated for its session and its connection id.
    fn get_connected_peers(&self) -> Response<Vec<ConnectedPeer>>;
    fn insert_if_new(&self, node: Node, protocol: DiscoveryProtocol) -> Response<bool>;
    fn validate_contact(
        &self,
        node_id: H256,
        sender_ip: IpAddr,
        protocol: DiscoveryProtocol,
    ) -> Response<ContactValidation>;
    fn get_closest_nodes(&self, node_id: H256) -> Response<Vec<Node>>;
    fn get_nodes_at_distances(&self, distances: Vec<u32>) -> Response<Vec<NodeRecord>>;
    fn get_peers_data(&self) -> Response<Vec<PeerData>>;
    fn get_random_peer(&self, capabilities: Vec<Capability>) -> Response<Option<SelectedPeer>>;
    fn get_session_info(&self, node_id: H256) -> Response<Option<Session>>;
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
    /// Standalone session store, independent of contacts.
    /// Allows sessions to be stored even before the contact's ENR is known/parseable.
    sessions: FxHashMap<H256, Session>,
    /// Flat pool of discovered contacts for RLPx connection initiation.
    /// Decoupled from the k-bucket routing table so that connection initiation
    /// has access to a much larger candidate pool than the k-bucket structure
    /// allows (k-buckets: 256 × 16 = 4,096 max; this pool: up to 50,000).
    /// K-buckets are still used for all Kademlia protocol operations.
    connection_pool: IndexMap<H256, Node>,
    /// Highest accepted ENR sequence per node in [`Self::connection_pool`] so re-admitted ENRs
    /// after K-bucket eviction never regress a pooled endpoint to an older sequence.
    connection_pool_seqs: FxHashMap<H256, u64>,
    /// FIFO priority queue of fork-valid ENRs advertising the `snap` capability so
    /// outbound dialing connects to productive snap peers first during bootstrap.
    snap_priority_pool: VecDeque<H256>,
    /// The bootnodes, among them the peers of the last run, which most likely take the node back.
    /// Dialed once before the other contacts: the pool is drawn at random, and DNS discovery fills
    /// it with more than a thousand nodes at once, while a node that restarts may need one peer to
    /// fetch the blocks it missed.
    first_dials: VecDeque<H256>,
    /// O(1) membership index mirroring [`Self::snap_priority_pool`] to avoid duplicate entries.
    snap_priority_set: FxHashSet<H256>,
    /// Bounded index of known fork-valid snap-capable node IDs so DNS wraparound can re-queue
    /// eligible snap candidates retained in [`Self::connection_pool`] even if evicted from a
    /// full K-bucket.
    known_snap_candidates: IndexMap<H256, ()>,
    /// Strictly monotonic sequence assigned on every accepted `new_connected_peer` call.
    next_broadcaster_session_id: u64,
    /// Interleaving counter in `do_get_contact_to_initiate` (3:1 `snap_priority_pool` vs
    /// `connection_pool`) so a large snap-priority queue can never starve fresh `discv4`/`discv5`
    /// or `all.mainnet.ethdisco.net.` peers in `connection_pool`.
    dial_pick_counter: u64,
    /// Live predicate bound to `blockchain.is_state_sync_active()` so the 25% snap-peer slot
    /// reserve is active iff this node currently advertises `snap` in RLPx `Hello`. `None`
    /// disables the reserve (default for standalone tests and Full-mode nodes).
    snap_slot_reserve_check: Option<SnapSlotReserveCheck>,
    /// Live predicate bound to `blockchain.state_sync_needs_trie_nodes()`. Recovery with snap/1 sets
    /// it before it asks for [`Self::handle_disconnect_non_snap1_peers`], and this actor handles
    /// one message at a time. So a connection that agreed on snap/2 before that is either
    /// registered when the rotation runs and disconnected by it, or refused afterwards.
    needs_snap1_check: Option<SnapSlotReserveCheck>,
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
            .field("sessions", &self.sessions)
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
        PeerTableServer::new(local_node_id, target_peers, Box::new(filter)).spawn()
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
            sessions: Default::default(),
            connection_pool: IndexMap::with_capacity(MAX_CONNECTION_POOL_SIZE),
            connection_pool_seqs: FxHashMap::default(),
            snap_priority_pool: VecDeque::new(),
            first_dials: VecDeque::new(),
            snap_priority_set: FxHashSet::default(),
            known_snap_candidates: IndexMap::new(),
            next_broadcaster_session_id: 0,
            dial_pick_counter: 0,
            snap_slot_reserve_check: None,
            needs_snap1_check: None,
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
    async fn handle_dial_first(
        &mut self,
        msg: peer_table_server_protocol::DialFirst,
        _ctx: &Context<Self>,
    ) {
        self.do_dial_first(&msg.nodes);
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
    async fn handle_new_verified_contact_records(
        &mut self,
        msg: peer_table_server_protocol::NewVerifiedContactRecords,
        _ctx: &Context<Self>,
    ) {
        self.do_new_verified_contact_records(msg.node_records).await;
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
        if self.negotiated_too_late(&msg.negotiated_capabilities) {
            // It can be dialled again, and then negotiates snap/1.
            self.already_tried_peers.remove(&new_peer_id);
            return RegisterPeerOutcome::TooManyPeers;
        }
        // Atomically enforce the snap-slot reserve at peer registration so concurrent outbound
        // ETH-only handshakes completing before pending snap handshakes can never fill every slot
        // while snap candidates remain queued.
        let is_snap_peer = msg
            .negotiated_capabilities
            .iter()
            .any(|cap| cap.protocol() == "snap");
        if !is_snap_peer && self.non_snap_registration_would_violate_snap_reserve() {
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
    async fn handle_set_session_info(
        &mut self,
        msg: peer_table_server_protocol::SetSessionInfo,
        _ctx: &Context<Self>,
    ) {
        // Store in the standalone sessions map (always succeeds, no contact required).
        self.sessions.insert(msg.node_id, msg.session.clone());
        // Also update the contact's cached session if the contact exists.
        if let Some(contact) = self.get_contact_mut(&msg.node_id) {
            contact.session = Some(msg.session);
        }
    }

    #[send_handler]
    async fn handle_remove_peer(
        &mut self,
        msg: peer_table_server_protocol::RemovePeer,
        _ctx: &Context<Self>,
    ) {
        // The entry belongs to the connection that registered it. Another connection to
        // the same node, such as a refused duplicate, leaves the entry and its discv5
        // session alone.
        if let Some(peer) = self.peers.get(&msg.node_id) {
            if peer.connection_id != Some(msg.connection_id) {
                return;
            }
            self.peers.swap_remove(&msg.node_id);
        }
        // Also drop the standalone discv5 session so it isn't retained after the peer leaves
        // (the sessions map was previously insert-only and grew per handshake).
        self.sessions.remove(&msg.node_id);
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
    async fn handle_bind_snap_slot_reserve_check(
        &mut self,
        msg: peer_table_server_protocol::BindSnapSlotReserveCheck,
        _ctx: &Context<Self>,
    ) {
        self.snap_slot_reserve_check = Some(msg.check);
    }

    #[send_handler]
    async fn handle_bind_needs_snap1_check(
        &mut self,
        msg: peer_table_server_protocol::BindNeedsSnap1Check,
        _ctx: &Context<Self>,
    ) {
        self.needs_snap1_check = Some(msg.check);
    }

    #[send_handler]
    async fn handle_set_unwanted(
        &mut self,
        msg: peer_table_server_protocol::SetUnwanted,
        _ctx: &Context<Self>,
    ) {
        if let Some(contact) = self.get_contact_mut(&msg.node_id) {
            contact.unwanted = true;
        }
        self.demote_snap_candidate(&msg.node_id);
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
        if let Some(contact) = self.get_contact_mut(&msg.node_id)
            && contact.node.ip.to_canonical() == msg.endpoint.ip().to_canonical()
            && contact.node.udp_port == msg.endpoint.port()
        {
            contact.record_ping_sent_for(msg.protocol, msg.ping_id);
        }
    }

    #[send_handler]
    async fn handle_record_pong_received(
        &mut self,
        msg: peer_table_server_protocol::RecordPongReceived,
        _ctx: &Context<Self>,
    ) {
        if let Some(contact) = self.get_contact_mut(&msg.node_id)
            && contact.node.ip.to_canonical() == msg.endpoint.ip().to_canonical()
            && contact.node.udp_port == msg.endpoint.port()
        {
            contact.record_pong_received_for(msg.protocol, &msg.ping_id);
        }
    }

    #[send_handler]
    async fn handle_record_enr_request_sent(
        &mut self,
        msg: peer_table_server_protocol::RecordEnrRequestSent,
        _ctx: &Context<Self>,
    ) {
        self.do_record_enr_request_sent(msg.node_id, msg.request_hash);
    }

    #[send_handler]
    async fn handle_record_enr_response_received(
        &mut self,
        msg: peer_table_server_protocol::RecordEnrResponseReceived,
        _ctx: &Context<Self>,
    ) {
        self.do_record_enr_response_received(msg.node_id, msg.request_hash, msg.record);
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
        let to_disconnect = self.take_connected_peers_without(negotiated_snap);
        Self::request_disconnect(to_disconnect).await;
    }

    #[send_handler]
    async fn handle_disconnect_non_snap1_peers(
        &mut self,
        _msg: peer_table_server_protocol::DisconnectNonSnap1Peers,
        _ctx: &Context<Self>,
    ) {
        let to_disconnect = self.take_connected_peers_without(negotiated_snap1);
        Self::request_disconnect(to_disconnect).await;
    }

    #[send_handler]
    async fn handle_disconnect_non_snap2_peers(
        &mut self,
        _msg: peer_table_server_protocol::DisconnectNonSnap2Peers,
        _ctx: &Context<Self>,
    ) {
        let to_disconnect = self.take_connected_peers_without(negotiated_snap2);
        Self::request_disconnect(to_disconnect).await;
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
    async fn handle_get_contacts_to_initiate_batch(
        &mut self,
        msg: peer_table_server_protocol::GetContactsToInitiateBatch,
        _ctx: &Context<Self>,
    ) -> Vec<Contact> {
        let cap = msg.max_count.min(64);
        let mut out = Vec::with_capacity(cap);
        for _ in 0..cap {
            let Some(contact) = self.do_get_contact_to_initiate() else {
                break;
            };
            out.push(contact);
        }
        out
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
    async fn handle_get_closest_bonded_for_lookup(
        &mut self,
        msg: peer_table_server_protocol::GetClosestBondedForLookup,
        _ctx: &Context<Self>,
    ) -> Vec<(H256, Node, bool)> {
        self.do_get_closest_bonded_for_lookup(msg.target, msg.count, msg.protocol)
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
    async fn handle_get_contacts_for_enr_lookup_batch(
        &mut self,
        msg: peer_table_server_protocol::GetContactsForEnrLookupBatch,
        _ctx: &Context<Self>,
    ) -> Vec<Contact> {
        self.do_get_contacts_for_enr_lookup_batch(msg.max_count)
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
    async fn handle_get_contacts_to_revalidate_batch(
        &mut self,
        msg: peer_table_server_protocol::GetContactsToRevalidateBatch,
        _ctx: &Context<Self>,
    ) -> Vec<Contact> {
        self.do_get_contacts_to_revalidate_batch(
            msg.revalidation_interval,
            msg.protocol,
            msg.max_count,
        )
    }

    #[request_handler]
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
    async fn handle_get_best_peer(
        &mut self,
        msg: peer_table_server_protocol::GetBestPeer,
        ctx: &Context<Self>,
    ) -> Option<(H256, PeerConnection, RequestPermit)> {
        #[cfg(all(test, feature = "ethrexdb"))]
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
        #[cfg(all(test, feature = "ethrexdb"))]
        SELECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidates = self.snap_candidates_with_capacity(&msg.capabilities, &msg.excluded);
        let (peer_id, tuning, guard) = msg.scheduler.select_peer_with_reservation_and_capacity(
            &candidates,
            msg.reservation,
            Instant::now(),
        )?;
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
        let candidates = self.snap_candidates_with_capacity(&msg.capabilities, &[]);
        let (peer_id, tuning, guard, hedge_guard) =
            msg.scheduler.select_hedge_peer_for_bytes_with_capacity(
                &candidates,
                msg.primary_peer,
                msg.probe_bytes,
                Instant::now(),
            )?;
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
    ) -> bool {
        let node_id = msg.node.node_id();
        // Always add to the connection pool
        self.insert_to_connection_pool(node_id, msg.node.clone());
        if self.contact_exists(&node_id) {
            return false;
        }
        let contact = Contact::new(msg.node, msg.protocol);
        // Return true for any genuinely new node, even if it overflows to the
        // replacement list.  This ensures the caller sends a reciprocal ping
        // which establishes the bond needed for FindNode validation.
        self.insert_contact(node_id, contact);
        METRICS.record_new_discovery().await;
        true
    }

    #[request_handler]
    async fn handle_validate_contact(
        &mut self,
        msg: peer_table_server_protocol::ValidateContact,
        _ctx: &Context<Self>,
    ) -> ContactValidation {
        self.do_validate_contact(msg.node_id, msg.sender_ip, msg.protocol)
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
        self.do_get_nodes_at_distances(&msg.distances)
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
    async fn handle_get_session_info(
        &mut self,
        msg: peer_table_server_protocol::GetSessionInfo,
        _ctx: &Context<Self>,
    ) -> Option<Session> {
        // Check standalone sessions map first; fall back to contact.session.
        self.sessions
            .get(&msg.node_id)
            .cloned()
            .or_else(|| self.get_contact(&msg.node_id)?.session.clone())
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

    /// Insert a node into the flat connection pool for RLPx initiation.
    /// Evicts the oldest entry when the pool is at capacity.
    fn insert_to_connection_pool(&mut self, node_id: H256, node: Node) {
        if self.connection_pool.contains_key(&node_id) {
            return;
        }
        if self.connection_pool.len() >= MAX_CONNECTION_POOL_SIZE
            && let Some((evicted_id, _)) = self.connection_pool.shift_remove_index(0)
        {
            self.connection_pool_seqs.remove(&evicted_id);
            self.already_tried_peers.remove(&evicted_id);
        }
        self.connection_pool.insert(node_id, node);
    }

    /// Sequence-aware connection pool upsert for authenticated ENRs: inserts if absent, or
    /// refreshes the endpoint only when `seq` is strictly newer than any previously recorded
    /// ENR sequence for `node_id` (preventing older re-admitted ENRs from regressing endpoints).
    fn upsert_connection_pool_enr(&mut self, node_id: H256, node: Node, seq: u64) {
        if let Some(&prev_seq) = self.connection_pool_seqs.get(&node_id)
            && seq <= prev_seq
        {
            if !self.connection_pool.contains_key(&node_id) {
                self.insert_to_connection_pool(node_id, node);
            }
            return;
        }
        if !self.connection_pool.contains_key(&node_id)
            && self.connection_pool.len() >= MAX_CONNECTION_POOL_SIZE
            && let Some((evicted_id, _)) = self.connection_pool.shift_remove_index(0)
        {
            self.connection_pool_seqs.remove(&evicted_id);
            self.already_tried_peers.remove(&evicted_id);
        }
        self.connection_pool.insert(node_id, node);
        self.connection_pool_seqs.insert(node_id, seq);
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

    fn snap_candidates_with_capacity(
        &self,
        capabilities: &[Capability],
        excluded: &[H256],
    ) -> Vec<(H256, usize)> {
        // SnapPeerScheduler owns quarantine/ban expiration windows for snap selection,
        // so we do not permanently filter peers here on MIN_SCORE_CRITICAL. Keep peers with
        // `remaining_permits == 0` in the snapshot so reservation accounting still sees their
        // in-flight Snap slots without allowing them to be selected for new dispatches.
        self.peers
            .iter()
            .filter_map(|(id, peer_data)| {
                let remaining_permits = usize::try_from(
                    MAX_CONCURRENT_REQUESTS_PER_PEER.saturating_sub(peer_data.requests),
                )
                .unwrap_or(0);
                if excluded.contains(id)
                    || peer_data.connection.is_none()
                    || !capabilities
                        .iter()
                        .any(|cap| peer_data.negotiated_capabilities.contains(cap))
                {
                    None
                } else {
                    Some((*id, remaining_permits))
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
        if self.known_snap_candidates.len() >= MAX_SNAP_PRIORITY_POOL_SIZE
            && let Some((evicted, _)) = self.known_snap_candidates.shift_remove_index(0)
            && self.snap_priority_set.remove(&evicted)
        {
            self.snap_priority_pool.retain(|id| *id != evicted);
        }
        self.known_snap_candidates.insert(node_id, ());
    }

    fn demote_snap_candidate(&mut self, node_id: &H256) {
        self.known_snap_candidates.shift_remove(node_id);
        if self.snap_priority_set.remove(node_id) {
            self.snap_priority_pool.retain(|id| id != node_id);
        }
    }

    fn do_requeue_snap_candidates(&mut self) {
        let mut eligible_set = FxHashSet::default();
        for bucket in &self.buckets {
            for (node_id, contact) in bucket.contacts.iter().chain(bucket.replacements.iter()) {
                if self.peers.contains_key(node_id)
                    || !contact.knows_us
                    || contact.unwanted
                    || contact.passes_filter != Some(true)
                    || !self.connection_pool.contains_key(node_id)
                {
                    continue;
                }
                if contact
                    .record
                    .as_ref()
                    .is_some_and(|r| r.pairs().snap.is_some())
                {
                    eligible_set.insert(*node_id);
                }
            }
        }
        // Also re-queue snap candidates evicted from full K-buckets while still present in
        // `connection_pool` and not rejected by any retained contact state.
        let mut stale_known = Vec::new();
        for &node_id in self.known_snap_candidates.keys() {
            if !self.connection_pool.contains_key(&node_id) {
                stale_known.push(node_id);
                continue;
            }
            if self.peers.contains_key(&node_id) {
                continue;
            }
            if let Some(contact) = self.get_contact_or_replacement(&node_id) {
                let retained_has_snap = contact
                    .record
                    .as_ref()
                    .is_some_and(|r| r.pairs().snap.is_some());
                if !contact.knows_us
                    || contact.unwanted
                    || contact.passes_filter != Some(true)
                    || !retained_has_snap
                {
                    stale_known.push(node_id);
                    continue;
                }
            }
            eligible_set.insert(node_id);
        }
        for id in stale_known {
            self.known_snap_candidates.shift_remove(&id);
        }
        let mut eligible: Vec<H256> = eligible_set.into_iter().collect();
        eligible.shuffle(&mut rand::thread_rng());
        eligible.truncate(MAX_SNAP_PRIORITY_POOL_SIZE);
        for node_id in eligible {
            self.already_tried_peers.remove(&node_id);
            self.record_known_snap_candidate(node_id);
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
    fn pop_snap_priority_contact(&mut self) -> Option<Contact> {
        while let Some(node_id) = self.snap_priority_pool.pop_front() {
            self.snap_priority_set.remove(&node_id);
            if self.peers.contains_key(&node_id)
                || self.already_tried_peers.contains(&node_id)
                || !self.known_snap_candidates.contains_key(&node_id)
                || self
                    .get_contact_or_replacement(&node_id)
                    .map(|c| {
                        !c.knows_us
                            || c.unwanted
                            || c.passes_filter == Some(false)
                            || c.record.as_ref().is_some_and(|r| r.pairs().snap.is_none())
                    })
                    .unwrap_or(false)
            {
                continue;
            }
            let Some(node) = self.connection_pool.get(&node_id).cloned() else {
                continue;
            };
            self.already_tried_peers.insert(node_id);
            let contact = self
                .get_contact_or_replacement(&node_id)
                .cloned()
                .unwrap_or_else(|| Contact::new(node, DiscoveryProtocol::Discv5));
            return Some(contact);
        }
        None
    }

    /// Replaces what an earlier start of the discovery, which may have failed, left.
    fn do_dial_first(&mut self, nodes: &[Node]) {
        self.first_dials = nodes.iter().map(Node::node_id).collect();
    }

    /// The next of [`Self::first_dials`] that can be dialed.
    fn pop_first_dial(&mut self) -> Option<Contact> {
        while let Some(node_id) = self.first_dials.pop_front() {
            if self.peers.contains_key(&node_id) || self.already_tried_peers.contains(&node_id) {
                continue;
            }
            // A node whose bucket is full is in the pool only.
            let contact = match self.get_contact_or_replacement(&node_id) {
                Some(contact) => contact.clone(),
                None => match self.connection_pool.get(&node_id) {
                    Some(node) => Contact::new(node.clone(), DiscoveryProtocol::Discv4),
                    None => continue,
                },
            };
            if !contact.knows_us || contact.unwanted || contact.passes_filter == Some(false) {
                continue;
            }
            self.already_tried_peers.insert(node_id);
            return Some(contact);
        }
        None
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn pick_connection_pool_contact(&mut self, skip_snap_priority: bool) -> Option<Contact> {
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
            let Some((node_id, node)) = self.connection_pool.get_index(idx) else {
                continue;
            };
            let node_id = *node_id;

            if self.peers.contains_key(&node_id)
                || self.already_tried_peers.contains(&node_id)
                || (skip_snap_priority && self.snap_priority_set.contains(&node_id))
                || self
                    .get_contact_or_replacement(&node_id)
                    .map(|c| !c.knows_us || c.unwanted || c.passes_filter == Some(false))
                    .unwrap_or(false)
            {
                continue;
            }

            let node = node.clone();
            self.already_tried_peers.insert(node_id);
            let contact = self
                .get_contact_or_replacement(&node_id)
                .cloned()
                .unwrap_or_else(|| Contact::new(node, DiscoveryProtocol::Discv4));
            return Some(contact);
        }
        None
    }

    /// Number of currently connected peers that negotiated the `snap` capability.
    fn connected_snap_peer_count(&self) -> usize {
        self.peers
            .values()
            .filter(|peer| {
                peer.negotiated_capabilities
                    .iter()
                    .any(|cap| cap.protocol() == "snap")
            })
            .count()
    }

    /// Whether a peer agreed on snap/2 before this node began to sync with snap/1. It would take a
    /// slot, and count as a snap peer, without being of use. See [`Self::needs_snap1_check`].
    fn negotiated_too_late(&self, negotiated: &[Capability]) -> bool {
        let needs_snap1 = self.needs_snap1_check.as_ref();
        needs_snap1.is_some_and(|check| (check.0)())
            && negotiated_snap(negotiated)
            && !negotiated_snap1(negotiated)
    }

    /// Number of additional snap-capable peer slots still reserved out of `target_peers`
    /// (at least 25% of `target_peers` via `div_ceil(4)`, minimum 1) whenever this node is
    /// actively advertising/running Snap sync (`snap_slot_reserve_check()`) and snap candidates
    /// are known or queued. Always `0` on Full-mode nodes and immediately `0` the instant
    /// `blockchain.set_state_sync_active(false)` runs on any mode transition.
    fn reserved_snap_slots_remaining(&self) -> usize {
        let reserve_active = self
            .snap_slot_reserve_check
            .as_ref()
            .is_some_and(|check| (check.0)());
        if !reserve_active
            || (self.snap_priority_pool.is_empty() && self.known_snap_candidates.is_empty())
        {
            return 0;
        }
        let min_snap_reserve = self.target_peers.div_ceil(4).max(1);
        min_snap_reserve.saturating_sub(self.connected_snap_peer_count())
    }

    /// Returns `true` if accepting one more non-snap peer right now would consume a slot reserved
    /// for snap-capable peers.
    fn non_snap_registration_would_violate_snap_reserve(&self) -> bool {
        let reserved_for_snap = self.reserved_snap_slots_remaining();
        if reserved_for_snap == 0 {
            return false;
        }
        let remaining_after_insert = self
            .target_peers
            .saturating_sub(self.peers.len().saturating_add(1));
        remaining_after_insert < reserved_for_snap
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn do_get_contact_to_initiate(&mut self) -> Option<Contact> {
        if let Some(contact) = self.pop_first_dial() {
            return Some(contact);
        }
        let reserved_for_snap = self.reserved_snap_slots_remaining();
        let remaining_slots = self.target_peers.saturating_sub(self.peers.len());
        let allow_general_interleave =
            self.snap_priority_pool.is_empty() || remaining_slots > reserved_for_snap;

        // Interleave `snap_priority_pool` and `connection_pool` 3:1 while spare slots above the
        // snap reserve remain so fork-validated snap ENRs keep 75% priority while fresh
        // `all.mainnet.ethdisco.net.` / discv4 / discv5 peers in `connection_pool` are never
        // starved.
        let pick_idx = self.dial_pick_counter;
        self.dial_pick_counter = self.dial_pick_counter.wrapping_add(1);
        let prefer_general_pool = allow_general_interleave && pick_idx % 4 == 3;

        if prefer_general_pool {
            if let Some(contact) = self.pick_connection_pool_contact(true) {
                return Some(contact);
            }
            if let Some(contact) = self.pop_snap_priority_contact() {
                return Some(contact);
            }
            if let Some(contact) = self.pick_connection_pool_contact(false) {
                return Some(contact);
            }
        } else {
            if let Some(contact) = self.pop_snap_priority_contact() {
                return Some(contact);
            }
            if let Some(contact) = self.pick_connection_pool_contact(false) {
                return Some(contact);
            }
        }

        // Exhausted all candidates — reset tried set for next cycle.
        tracing::trace!("Resetting list of tried peers.");
        self.already_tried_peers.clear();
        None
    }

    /// Get the `count` closest nodes from the connection pool, sorted by XOR distance to `target`.
    #[allow(clippy::indexing_slicing)]
    fn do_get_closest_from_pool(&self, target: H256, count: usize) -> Vec<(H256, Node)> {
        let count = count.min(64);
        let mut nodes: Vec<(H256, Node, H256)> = Vec::with_capacity(count);

        for (node_id, node) in &self.connection_pool {
            let dist = xor_distance(&target, node_id);
            if nodes.len() < count {
                nodes.push((*node_id, node.clone(), dist));
            } else if let Some((farthest_idx, _)) =
                nodes.iter().enumerate().max_by_key(|(_, (_, _, d))| *d)
                && dist < nodes[farthest_idx].2
            {
                nodes[farthest_idx] = (*node_id, node.clone(), dist);
            }
        }

        nodes.sort_by_key(|a| a.2);
        nodes.into_iter().map(|(id, node, _)| (id, node)).collect()
    }

    /// Prefer already-validated (`bonded == true`) contacts supporting `protocol` closest to
    /// `target`, falling back to unvalidated `connection_pool` entries (`bonded == false`) only
    /// when fewer than `count` validated contacts exist yet.
    #[allow(clippy::indexing_slicing)]
    fn do_get_closest_bonded_for_lookup(
        &self,
        target: H256,
        count: usize,
        protocol: DiscoveryProtocol,
    ) -> Vec<(H256, Node, bool)> {
        let count = count.min(64);
        if count == 0 {
            return Vec::new();
        }
        let mut bonded: Vec<(H256, Node, H256)> = Vec::with_capacity(count);
        for (node_id, contact) in self.iter_contacts() {
            if contact.disposable
                || !contact.supports_protocol(protocol)
                || !contact.was_validated_for(protocol)
            {
                continue;
            }
            let dist = xor_distance(&target, node_id);
            if bonded.len() < count {
                bonded.push((*node_id, contact.node.clone(), dist));
            } else if let Some((farthest_idx, _)) =
                bonded.iter().enumerate().max_by_key(|(_, (_, _, d))| *d)
                && dist < bonded[farthest_idx].2
            {
                bonded[farthest_idx] = (*node_id, contact.node.clone(), dist);
            }
        }
        bonded.sort_by_key(|a| a.2);
        let mut out: Vec<(H256, Node, bool)> = bonded
            .into_iter()
            .map(|(id, node, _)| (id, node, true))
            .collect();
        if out.len() < count {
            let mut seen: FxHashSet<H256> = out.iter().map(|(id, _, _)| *id).collect();
            for (id, node) in self.do_get_closest_from_pool(target, count) {
                if out.len() >= count {
                    break;
                }
                if seen.insert(id) {
                    out.push((id, node, false));
                }
            }
        }
        out
    }

    /// Get contact for ENR lookup (discv4 only)
    fn do_get_contact_for_enr_lookup(&mut self) -> Option<Contact> {
        self.do_get_contacts_for_enr_lookup_batch(1)
            .into_iter()
            .next()
    }

    fn do_get_contacts_for_enr_lookup_batch(&self, max_count: usize) -> Vec<Contact> {
        let cap = max_count.min(16);
        if cap == 0 {
            return Vec::new();
        }
        let mut candidates: Vec<&Contact> = self
            .iter_contacts()
            .filter(|(_, c)| {
                c.is_discv4
                    && c.was_validated_for(DiscoveryProtocol::Discv4)
                    && !c.has_pending_enr_request()
                    && c.record.is_none()
                    && !c.disposable
            })
            .map(|(_, c)| c)
            .collect();
        candidates.shuffle(&mut rand::rngs::OsRng);
        candidates.into_iter().take(cap).cloned().collect()
    }

    fn do_get_contact_to_revalidate(
        &self,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
    ) -> Option<Box<Contact>> {
        self.do_get_contacts_to_revalidate_batch(revalidation_interval, protocol, 1)
            .into_iter()
            .next()
            .map(Box::new)
    }

    fn do_get_contacts_to_revalidate_batch(
        &self,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
        max_count: usize,
    ) -> Vec<Contact> {
        let cap = max_count.min(32);
        if cap == 0 {
            return Vec::new();
        }
        let mut fresh: Vec<&Contact> = Vec::new();
        let mut stale: Vec<&Contact> = Vec::new();
        for (_, c) in self.iter_contacts() {
            if c.supports_protocol(protocol)
                && Self::is_validation_needed(c, revalidation_interval, protocol)
            {
                if c.validation_timestamp_for(protocol).is_none() {
                    fresh.push(c);
                } else {
                    stale.push(c);
                }
            }
        }
        let mut rng = rand::rngs::OsRng;
        if cap == 1 {
            // Steady-state single-contact pick: draw uniformly across all contacts needing
            // validation so a continuous influx of fresh contacts never starves timed-out or
            // expired contacts.
            fresh.extend(stale);
            fresh.shuffle(&mut rng);
            return fresh.into_iter().take(1).cloned().collect();
        }
        // Cold-ramp batch pick: prioritize fresh contacts while reserving 1 slot for stale
        // contacts whenever any exist so revalidation never starves under heavy discovery.
        fresh.shuffle(&mut rng);
        stale.shuffle(&mut rng);
        let fresh_quota = if stale.is_empty() {
            cap
        } else {
            cap.saturating_sub(1)
        };
        let mut out: Vec<Contact> = fresh.into_iter().take(fresh_quota).cloned().collect();
        let rem = cap.saturating_sub(out.len());
        out.extend(stale.into_iter().take(rem).cloned());
        out
    }

    fn do_validate_contact(
        &self,
        node_id: H256,
        sender_ip: IpAddr,
        protocol: DiscoveryProtocol,
    ) -> ContactValidation {
        let Some(contact) = self.get_contact(&node_id) else {
            return ContactValidation::UnknownContact;
        };
        if !contact.was_validated_for(protocol) {
            return ContactValidation::InvalidContact;
        }

        // Check that the IP address from which we receive the request matches the one we have stored
        // to prevent amplification attacks.
        if sender_ip != contact.node.ip {
            return ContactValidation::IpMismatch;
        }
        ContactValidation::Valid(Box::new(contact.clone()))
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
    #[allow(clippy::as_conversions)]
    fn do_get_nodes_at_distances(&self, distances: &[u32]) -> Vec<NodeRecord> {
        self.iter_contacts()
            .filter_map(|(contact_id, contact)| {
                let dist = distance(&self.local_node_id, contact_id) as u32;
                if distances.contains(&dist) {
                    contact.record.clone()
                } else {
                    None
                }
            })
            .take(MAX_ENRS_PER_FINDNODE_RESPONSE)
            .collect()
    }

    async fn do_new_contacts(&mut self, nodes: Vec<Node>, protocol: DiscoveryProtocol) {
        for node in nodes {
            let node_id = node.node_id();
            if node_id == self.local_node_id {
                continue;
            }
            #[cfg(feature = "metrics")]
            let insert_start = std::time::Instant::now();

            // Always add to the connection pool (regardless of k-bucket capacity)
            self.insert_to_connection_pool(node_id, node.clone());

            if self.contact_exists(&node_id) {
                // Contact already exists (main or replacement list), update protocol
                if let Some(contact) = self.get_contact_or_replacement_mut(&node_id) {
                    contact.add_protocol(protocol);
                }
            } else {
                let contact = Contact::new(node, protocol);
                self.insert_contact(node_id, contact);
                METRICS.record_new_discovery().await;
            }

            #[cfg(feature = "metrics")]
            {
                use ethrex_metrics::p2p::METRICS_P2P;
                METRICS_P2P.observe_insert_contact_duration(insert_start.elapsed().as_secs_f64());
            }
        }
    }

    fn do_record_enr_request_sent(&mut self, node_id: H256, request_hash: H256) {
        if let Some(contact) = self.get_contact_mut(&node_id) {
            contact.record_enr_request_sent(request_hash);
        }
    }

    fn do_record_enr_response_received(
        &mut self,
        node_id: H256,
        request_hash: H256,
        record: NodeRecord,
    ) {
        // The ENRResponse packet is signed by the sender, but the record inside
        // carries its own signature and key. Keep it only if it is the sender's
        // own, validly signed record: otherwise a bonded peer could make us store,
        // and serve to others in discv5 NODES, an unsigned or forged record, or
        // one naming a different node.
        if !is_signed_record_of(&record, node_id) {
            return;
        }
        let parsed_node = match Node::from_verified_enr(&record) {
            Ok(node) => Some(node),
            // EIP-778 allows a record that states no endpoint. It is kept, with the ports it has.
            Err(NodeError::MissingField(_)) => None,
            // An entry of the record is malformed, such as a `tcp6` or `udp6` that is not a port:
            // neither the record nor any of its other entries is taken.
            Err(_) => return,
        };
        // Guard against stale discv4 ENR responses regressing a newer DNS/discv5 record.
        let enr_seq = record.seq;
        let known_max_seq = self
            .connection_pool_seqs
            .get(&node_id)
            .copied()
            .into_iter()
            .chain(
                self.get_contact_or_replacement(&node_id)
                    .and_then(|c| c.record.as_ref().map(|r| r.seq)),
            )
            .max();
        let is_stale_vs_pool = known_max_seq.is_some_and(|prev_seq| enr_seq < prev_seq);
        if is_stale_vs_pool {
            // Consume matching pending request without mutating stored record, filter, or snap
            // priority.
            if let Some(contact) = self.get_contact_mut(&node_id) {
                let _ = contact.enr_request_hash.take_if(|h| *h == request_hash);
            }
            return;
        }
        // Filtered here, before the mutable borrow, so a record that reaches us
        // over discv4 is judged by the same filter as one that arrives over
        // discv5. The verdict is recorded only if the record was actually
        // stored, so it always describes the record the contact holds.
        let passes_filter = self.filter.accepts(&record);
        let pairs = record.pairs();
        let has_snap = pairs.snap.is_some();
        let advertised_tcp = pairs.tcp_port;
        let advertised_udp = pairs.udp_port;
        let mut accepted = false;
        let mut is_unwanted = false;
        let mut updated_node: Option<Node> = None;
        if let Some(contact) = self.get_contact_mut(&node_id)
            && contact.record_enr_response_received(request_hash, record)
        {
            if let Some(node) = parsed_node.as_ref() {
                if contact.node.ip != node.ip || contact.node.udp_port != node.udp_port {
                    contact.clear_validation();
                }
                contact.node = node.clone();
            } else {
                // Partial (IP-less) ENRs may still advertise updated TCP/UDP ports.
                if let Some(tcp_port) = advertised_tcp {
                    contact.node.tcp_port = tcp_port;
                }
                if let Some(udp_port) = advertised_udp
                    && contact.node.udp_port != udp_port
                {
                    contact.node.udp_port = udp_port;
                    contact.clear_validation();
                }
            }
            updated_node = Some(contact.node.clone());
            contact.passes_filter = Some(passes_filter);
            is_unwanted = contact.unwanted;
            accepted = true;
        }
        if accepted {
            if let Some(node) = updated_node {
                self.upsert_connection_pool_enr(node_id, node, enr_seq);
            }
            if has_snap && passes_filter && !is_unwanted {
                self.record_known_snap_candidate(node_id);
                self.enqueue_snap_priority(node_id);
            } else {
                self.demote_snap_candidate(&node_id);
            }
        }
    }

    async fn do_new_contact_records(&mut self, node_records: Vec<NodeRecord>) {
        let verified = node_records
            .into_iter()
            .filter_map(|record| VerifiedNodeRecord::verify(record).ok())
            .collect();
        self.do_new_verified_contact_records(verified).await;
    }

    async fn do_new_verified_contact_records(&mut self, node_records: Vec<VerifiedNodeRecord>) {
        for verified in node_records {
            let (node, node_record) = verified.into_parts();
            let node_id = node.node_id();
            if node_id == self.local_node_id {
                continue;
            }

            let enr_seq = node_record.seq;
            let has_snap = node_record.pairs().snap.is_some();

            // Reject stale ENRs strictly older than the highest sequence already retained in
            // EITHER `connection_pool_seqs` OR the K-bucket `Contact` so neither pool eviction
            // nor K-bucket eviction can ever allow an older ENR to regress the dial endpoint.
            let known_max_seq = self
                .connection_pool_seqs
                .get(&node_id)
                .copied()
                .into_iter()
                .chain(
                    self.get_contact_or_replacement(&node_id)
                        .and_then(|c| c.record.as_ref().map(|r| r.seq)),
                )
                .max();
            if known_max_seq.is_some_and(|prev_seq| enr_seq < prev_seq) {
                continue;
            }

            // Sequence-aware upsert into `connection_pool` (updates endpoint only on newer seq).
            self.upsert_connection_pool_enr(node_id, node.clone(), enr_seq);

            if self.contact_exists(&node_id) {
                // Check if we need to evaluate fork_id before taking
                // the mutable borrow.
                let should_update = self
                    .get_contact_or_replacement(&node_id)
                    .map(|c| match c.record.as_ref() {
                        None => true,
                        Some(r) => node_record.seq > r.seq,
                    })
                    .unwrap_or(false);
                // Filtered here, before the mutable borrow, and only when
                // the record is newer than the one we already hold.
                let passes_filter = should_update.then(|| self.filter.accepts(&node_record));
                if let Some(contact) = self.get_contact_or_replacement_mut(&node_id) {
                    contact.add_protocol(DiscoveryProtocol::Discv5);
                    if node.udp_port > 0 {
                        contact.add_protocol(DiscoveryProtocol::Discv4);
                    }
                    if should_update {
                        if contact.node.ip != node.ip || contact.node.udp_port != node.udp_port {
                            contact.clear_validation();
                        }
                        contact.node = node;
                        contact.record = Some(node_record);
                        contact.passes_filter = passes_filter;
                    }
                }
                let (retained_has_snap, effective_passes, is_unwanted) = self
                    .get_contact_or_replacement(&node_id)
                    .map(|c| {
                        (
                            c.record.as_ref().is_some_and(|r| r.pairs().snap.is_some()),
                            c.passes_filter,
                            c.unwanted,
                        )
                    })
                    .unwrap_or((false, None, false));
                if retained_has_snap && effective_passes == Some(true) && !is_unwanted {
                    self.record_known_snap_candidate(node_id);
                    self.enqueue_snap_priority(node_id);
                } else if should_update {
                    self.demote_snap_candidate(&node_id);
                }
            } else {
                let passes_filter = self.filter.accepts(&node_record);
                let has_udp = node.udp_port > 0;
                let mut contact = Contact::new(node, DiscoveryProtocol::Discv5);
                if has_udp {
                    contact.add_protocol(DiscoveryProtocol::Discv4);
                }
                contact.passes_filter = Some(passes_filter);
                contact.record = Some(node_record);
                self.insert_contact(node_id, contact);
                if has_snap && passes_filter {
                    self.record_known_snap_candidate(node_id);
                    self.enqueue_snap_priority(node_id);
                } else {
                    self.demote_snap_candidate(&node_id);
                }
                METRICS.record_new_discovery().await;
            }
        }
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

    /// The connected peers whose negotiated capabilities `keep` rejects, forgotten as already
    /// tried so the node may dial them again later.
    fn take_connected_peers_without(
        &mut self,
        keep: fn(&[Capability]) -> bool,
    ) -> Vec<(H256, PeerConnection)> {
        let to_disconnect: Vec<(H256, PeerConnection)> = self
            .peers
            .iter()
            .filter(|(_, peer)| !keep(&peer.negotiated_capabilities))
            .filter_map(|(node_id, peer)| peer.connection.clone().map(|conn| (*node_id, conn)))
            .collect();
        for (node_id, _) in &to_disconnect {
            self.already_tried_peers.remove(node_id);
        }
        to_disconnect
    }

    /// Asks each peer in `peers` to disconnect, which frees its slot once its connection closes.
    async fn request_disconnect(peers: Vec<(H256, PeerConnection)>) {
        for (_, mut conn) in peers {
            let _ = conn
                .outgoing_message(crate::rlpx::message::Message::Disconnect(
                    crate::rlpx::p2p::DisconnectMessage {
                        reason: Some(crate::rlpx::p2p::DisconnectReason::DisconnectRequested),
                    },
                ))
                .await;
        }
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

    fn is_validation_needed(
        contact: &Contact,
        revalidation_interval: Duration,
        protocol: DiscoveryProtocol,
    ) -> bool {
        if contact.disposable {
            return false;
        }

        let sent_ping_ttl = Duration::from_secs(30);

        if contact.has_pending_ping_for(protocol) {
            // Outstanding ping — only re-ping if it timed out (stale).
            contact
                .validation_timestamp_for(protocol)
                .map(|ts| Instant::now().saturating_duration_since(ts) > sent_ping_ttl)
                .unwrap_or(false)
        } else {
            // No pending ping — check if never validated or validation expired.
            !contact.was_validated_for(protocol)
                || contact
                    .validation_timestamp_for(protocol)
                    .map(|ts| Instant::now().saturating_duration_since(ts) > revalidation_interval)
                    .unwrap_or(false)
        }
    }
}

pub type PeerTable = ActorRef<PeerTableServer>;

/// Whether `record` is validly signed and its `secp256k1` key belongs to `node_id`.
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
        && record.verify_signature()
}

/// Whether a peer negotiated any snap version.
fn negotiated_snap(negotiated: &[Capability]) -> bool {
    negotiated.iter().any(|cap| cap.protocol() == "snap")
}

/// Whether a peer negotiated snap/1. One that also knows snap/2 did not, if both were offered.
fn negotiated_snap1(negotiated: &[Capability]) -> bool {
    negotiated.contains(&Capability::snap(1))
}

/// Whether a peer negotiated snap/2.
fn negotiated_snap2(negotiated: &[Capability]) -> bool {
    negotiated.contains(&Capability::snap(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{NodeRecordPairs, SIGNATURE_CHECKS};
    use ethrex_common::{H264, H512};
    use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
    use std::net::{Ipv4Addr, Ipv6Addr};

    /// Helper: build a dummy contact with a unique node derived from `seed`.
    fn dummy_contact(seed: u8) -> (H256, Contact) {
        let pk = H512::from_low_u64_be(seed as u64 + 1);
        let node = Node::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, seed)), 30303, 30303, pk);
        let node_id = node.node_id();
        let contact = Contact::new(node, DiscoveryProtocol::Discv4);
        (node_id, contact)
    }

    /// The peers of the last run come before the contacts that DNS discovery found, once each.
    #[tokio::test]
    async fn first_dials_come_before_the_pool() {
        let mut table = PeerTableServer::new(H256::zero(), 100, Box::new(FixedAnswer(true)));
        let contacts: Vec<_> = (1..=200).map(dummy_contact).collect();
        let nodes = contacts.iter().map(|(_, contact)| contact.node.clone());
        table
            .do_new_contacts(nodes.collect(), DiscoveryProtocol::Discv4)
            .await;
        let known: Vec<_> = [150, 20, 0, 199, 3].map(|i: usize| contacts[i].0).to_vec();
        // A start that failed: its nodes are forgotten.
        table.do_dial_first(&[contacts[77].1.node.clone()]);
        // Each given twice, as a stored peer can also be a bootnode.
        let nodes = [150, 20, 0, 199, 3].map(|i: usize| contacts[i].1.node.clone());
        table.do_dial_first(&[nodes.clone(), nodes].concat());
        assert_eq!(table.first_dials.len(), 10);
        // One of them is connected already, one is not wanted any more.
        let connected = contacts[20].1.node.clone();
        table
            .peers
            .insert(known[1], PeerData::new(connected, None, None, vec![], None));
        table
            .get_contact_or_replacement_mut(&known[2])
            .expect("contact")
            .unwanted = true;

        let picks: Vec<_> = (0..198)
            .filter_map(|_| table.do_get_contact_to_initiate())
            .map(|contact| contact.node.node_id())
            .collect();
        assert_eq!(picks[..3], [known[0], known[3], known[4]]);
        // The rest of the pool follows, and nobody is dialed twice.
        assert_eq!(picks.len(), 198);
        assert_eq!(picks.iter().collect::<FxHashSet<_>>().len(), 198);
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

    /// A sync that needs snap/2 SHALL rotate out every connected peer that
    /// cannot serve it, a peer that negotiated only snap/1 included, and forget
    /// those peers as tried so they can be dialled again. The rotation for any
    /// snap version keeps the snap/1 peer.
    #[tokio::test]
    async fn the_snap2_rotation_also_drops_peers_that_negotiated_only_snap1() {
        let mut table = table_with(FixedAnswer(true));
        let mut add = |seed, negotiated: Vec<Capability>| {
            let (id, contact) = dummy_contact(seed);
            let mut peer = PeerData::new(
                contact.node,
                None,
                Some(PeerConnection::unestablished()),
                negotiated.clone(),
                None,
            );
            peer.negotiated_capabilities = negotiated;
            table.peers.insert(id, peer);
            table.already_tried_peers.insert(id);
            id
        };
        let eth_only = add(1, vec![Capability::eth(71)]);
        let snap1_only = add(2, vec![Capability::eth(71), Capability::snap(1)]);
        let snap2 = add(3, vec![Capability::eth(71), Capability::snap(2)]);
        let rotated = |table: &mut PeerTableServer, keep: fn(&[Capability]) -> bool| {
            let mut ids: Vec<H256> = table
                .take_connected_peers_without(keep)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            ids.sort();
            ids
        };

        let mut expected = vec![eth_only, snap1_only];
        expected.sort();
        assert_eq!(rotated(&mut table, negotiated_snap2), expected);
        assert!(table.already_tried_peers.contains(&snap2));
        assert!(!table.already_tried_peers.contains(&eth_only));
        assert!(!table.already_tried_peers.contains(&snap1_only));

        assert_eq!(rotated(&mut table, negotiated_snap), vec![eth_only]);
    }

    /// A synced node offers snap/1 and snap/2, so all of its peers may have negotiated snap/2.
    /// When it has to recover with snap/1 and the table is full, their slots SHALL become free.
    #[tokio::test]
    async fn the_snap1_rotation_empties_a_table_full_of_snap2_peers() {
        let mut table = table_with(FixedAnswer(true));
        let mut add = |seed, snap| {
            let (id, contact) = dummy_contact(seed);
            let negotiated = vec![Capability::eth(71), Capability::snap(snap)];
            let mut peer = PeerData::new(
                contact.node,
                None,
                Some(PeerConnection::unestablished()),
                vec![Capability::snap(1), Capability::snap(2)],
                None,
            );
            peer.negotiated_capabilities = negotiated;
            table.peers.insert(id, peer);
            table.already_tried_peers.insert(id);
            id
        };
        let snap1 = add(1, 1);
        for seed in 2..=10 {
            add(seed, 2);
        }
        assert_eq!(table.peers.len(), table.target_peers);
        assert!(
            table
                .take_connected_peers_without(negotiated_snap)
                .is_empty()
        );
        let rotated = table.take_connected_peers_without(negotiated_snap1);
        assert_eq!(rotated.len(), 9);
        assert!(rotated.iter().all(|(id, _)| *id != snap1));
        // They can be dialled again, and then negotiate snap/1.
        assert_eq!(table.already_tried_peers.len(), 1);
    }

    /// A connection that agreed on snap/2 before recovery with snap/1 began, and registers after the
    /// rotation, SHALL NOT take a slot. Nor SHALL it stay if it registers just before.
    #[tokio::test]
    async fn a_snap2_handshake_in_progress_does_not_escape_the_snap1_rotation() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let table = PeerTableServer::spawn_with_filter(H256::zero(), 3, FixedAnswer(true));
        let needs_snap1 = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&needs_snap1);
        table
            .bind_needs_snap1_check(SnapSlotReserveCheck(Arc::new(move || {
                flag.load(Ordering::Acquire)
            })))
            .unwrap();
        let register = async |seed, snap: u8| {
            let (_, contact) = dummy_contact(seed);
            let negotiated = vec![Capability::eth(71), Capability::snap(snap)];
            table
                .try_register_connected_peer(
                    contact.node,
                    PeerConnection::unestablished(),
                    ConnectionId::next(),
                    vec![Capability::snap(1), Capability::snap(2)],
                    negotiated,
                    Some(Capability::eth(71)),
                    false,
                )
                .await
                .unwrap()
        };
        assert!(matches!(
            register(1, 2).await,
            RegisterPeerOutcome::Registered(_)
        ));

        // As `enter_snap_recovery_on_commit` and the rotation after it do.
        needs_snap1.store(true, Ordering::Release);
        table.disconnect_non_snap1_peers().unwrap();
        assert!(matches!(
            register(2, 2).await,
            RegisterPeerOutcome::TooManyPeers
        ));
        assert_eq!(
            table.peer_count().await.unwrap(),
            1,
            "only the one to disconnect"
        );
        assert!(matches!(
            register(3, 1).await,
            RegisterPeerOutcome::Registered(_)
        ));

        // Once the sync is over, snap/2 peers are welcome again.
        needs_snap1.store(false, Ordering::Release);
        assert!(matches!(
            register(4, 2).await,
            RegisterPeerOutcome::Registered(_)
        ));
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
                ..Default::default()
            },
        )
        .unwrap();
        (Node::from_enr(&record).unwrap().node_id(), record)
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
        table.do_record_enr_request_sent(node_id, request_hash);
        table.do_record_enr_response_received(node_id, request_hash, record);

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
        table.do_record_enr_request_sent(node_id, H256::repeat_byte(0x01));
        table.do_record_enr_response_received(node_id, H256::repeat_byte(0x02), record);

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
        table.do_record_enr_request_sent(node_id, request_hash);
        table.do_record_enr_response_received(node_id, request_hash, other_record);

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
        let forged =
            NodeRecord::new(record.signature, record.seq + 1, record.pairs().clone()).unwrap();

        table
            .do_new_contacts(
                vec![Node::from_enr(&record).unwrap()],
                DiscoveryProtocol::Discv4,
            )
            .await;
        table.do_record_enr_request_sent(node_id, request_hash);
        table.do_record_enr_response_received(node_id, request_hash, forged);

        let contact = table.get_contact(&node_id).unwrap();
        assert!(
            contact.record.is_none(),
            "an unsigned record must not be stored"
        );
        assert_eq!(contact.passes_filter, None);
    }

    /// A record for `seed`'s node holding `pairs`, as it decodes from its encoding: signed
    /// without the checks a record of the local node has to pass.
    fn peer_record(seed: u8, seq: u64, pairs: NodeRecordPairs) -> NodeRecord {
        let signer = secp256k1::SecretKey::from_slice(&[seed.max(1); 32]).unwrap();
        let public_key =
            secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &signer).serialize();
        let pairs = NodeRecordPairs {
            id: Some("v4".to_string()),
            secp256k1: Some(H264(public_key)),
            ..pairs
        };
        let mut record = NodeRecord::new_unchecked(H512::zero(), seq, pairs);
        record.signature = record.sign_record(&signer).unwrap();
        let received = NodeRecord::decode(&record.encode_to_vec()).unwrap();
        assert_eq!(received, record);
        assert!(received.verify_signature());
        received
    }

    /// The addresses a record may have: IPv6 only, both, IPv4 only and none.
    const RECORD_ADDRESSES: [(Option<Ipv4Addr>, Option<Ipv6Addr>); 4] = [
        (None, Some(Ipv6Addr::LOCALHOST)),
        (Some(Ipv4Addr::LOCALHOST), Some(Ipv6Addr::LOCALHOST)),
        (Some(Ipv4Addr::LOCALHOST), None),
        (None, None),
    ];

    /// The entries of a record that moves its node to TCP port 1 and UDP port 2, with `key`
    /// set to `value`, given RLP-encoded.
    fn moved_pairs(
        (ip, ip6): (Option<Ipv4Addr>, Option<Ipv6Addr>),
        key: &'static [u8],
        value: &'static [u8],
    ) -> NodeRecordPairs {
        NodeRecordPairs {
            ip,
            ip6,
            tcp_port: Some(1),
            udp_port: Some(2),
            extra_fields: vec![(Bytes::from_static(key), Bytes::from_static(value))],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_discv4_enr_response_with_a_malformed_port_changes_nothing() {
        // The record is the sender's own and validly signed, but its `tcp6` or `udp6` entry
        // is not a port. It must not pass for a record without an address, whose ports are
        // taken as they are, nor for one whose IPv4 endpoint can be used all the same.
        let malformed: &[u8] = &[0x83, 0x01, 0x00, 0x00];
        for addresses in RECORD_ADDRESSES {
            for key in [b"tcp6".as_slice(), b"udp6"] {
                let mut table = table_with(FixedAnswer(true));
                let (node_id, known) = record_for(12, 1);
                let known_node = Node::from_enr(&known).unwrap();
                // Fills in the cached id, which the comparisons of nodes below take in.
                assert_eq!(known_node.node_id(), node_id);
                let request_hash = H256::repeat_byte(0x12);
                table.do_new_contact_records(vec![known.clone()]).await;
                table.do_record_enr_request_sent(node_id, request_hash);

                let record = peer_record(12, 2, moved_pairs(addresses, key, malformed));
                table.do_record_enr_response_received(node_id, request_hash, record);

                let contact = table.get_contact(&node_id).unwrap();
                assert_eq!(contact.record, Some(known), "{addresses:?} {key:?}");
                assert_eq!(contact.node, known_node, "{addresses:?} {key:?}");
                assert_eq!(table.connection_pool.get(&node_id), Some(&known_node));
                assert_eq!(table.connection_pool_seqs.get(&node_id), Some(&1));
            }
        }
    }

    #[tokio::test]
    async fn a_discv4_enr_response_with_well_formed_ports_updates_the_contact() {
        for addresses in RECORD_ADDRESSES {
            let mut table = table_with(FixedAnswer(true));
            let (node_id, known) = record_for(13, 1);
            let known_node = Node::from_enr(&known).unwrap();
            let request_hash = H256::repeat_byte(0x13);
            table.do_new_contact_records(vec![known]).await;
            table.do_record_enr_request_sent(node_id, request_hash);

            let record = peer_record(13, 2, moved_pairs(addresses, b"udp6", &[5]));
            table.do_record_enr_response_received(node_id, request_hash, record.clone());

            let contact = table.get_contact(&node_id).unwrap();
            assert_eq!(contact.record, Some(record), "{addresses:?}");
            let (ip, udp_port) = match addresses {
                (Some(ip), _) => (IpAddr::V4(ip), 2),
                (None, Some(ip6)) => (IpAddr::V6(ip6), 5),
                // The record states no address: the known one is kept.
                (None, None) => (known_node.ip, 2),
            };
            assert_eq!(
                (
                    contact.node.ip,
                    contact.node.tcp_port,
                    contact.node.udp_port
                ),
                (ip, 1, udp_port)
            );
            assert_eq!(table.connection_pool.get(&node_id), Some(&contact.node));
        }
    }

    #[tokio::test]
    async fn a_record_with_a_malformed_port_makes_no_contact() {
        for addresses in RECORD_ADDRESSES {
            for key in [b"tcp6".as_slice(), b"udp6"] {
                let mut table = table_with(FixedAnswer(true));
                let (node_id, _) = record_for(14, 1);
                let malformed = moved_pairs(addresses, key, &[0x83, 0x01, 0x00, 0x00]);
                table
                    .do_new_contact_records(vec![peer_record(14, 1, malformed)])
                    .await;
                assert!(
                    table.get_contact(&node_id).is_none(),
                    "{addresses:?} {key:?}"
                );
                assert!(!table.connection_pool.contains_key(&node_id));
            }
        }
    }

    /// The `seq` of the record the contact of `node_id` holds.
    fn stored_seq(table: &PeerTableServer, node_id: &H256) -> Option<u64> {
        Some(table.get_contact(node_id)?.record.as_ref()?.seq)
    }

    #[tokio::test]
    async fn the_signature_of_a_received_record_is_checked_once() {
        let mut table = table_with(FixedAnswer(true));
        let (node_id, first) = record_for(15, 1);
        let (_, second) = record_for(15, 2);
        let request_hash = H256::repeat_byte(0x15);

        let before = SIGNATURE_CHECKS.get();
        table.do_new_contact_records(vec![first]).await;
        assert_eq!(stored_seq(&table, &node_id), Some(1));
        assert_eq!(SIGNATURE_CHECKS.get() - before, 1);

        table.do_record_enr_request_sent(node_id, request_hash);
        let before = SIGNATURE_CHECKS.get();
        table.do_record_enr_response_received(node_id, request_hash, second);
        assert_eq!(stored_seq(&table, &node_id), Some(2));
        assert_eq!(SIGNATURE_CHECKS.get() - before, 1);
    }

    #[tokio::test]
    async fn a_record_with_a_bad_signature_makes_no_contact() {
        let mut table = table_with(FixedAnswer(true));
        let (node_id, record) = record_for(16, 1);
        let forged = NodeRecord::new(record.signature, 2, record.pairs().clone()).unwrap();

        table.do_new_contact_records(vec![forged]).await;

        assert!(table.get_contact(&node_id).is_none());
        assert!(!table.connection_pool.contains_key(&node_id));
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
        // snap peers without duplicating entries. Because outbound dialing interleaves 3 snap
        // picks with 1 general-pool pick (to avoid starving general discovery peers), pick #4
        // draws from the general pool and picks #5..#6 return the two non-unwanted snap peers.
        table.set_unwanted(snap_ids[0]).unwrap();
        table.requeue_snap_candidates().unwrap();

        let interleaved_general = table
            .get_contact_to_initiate()
            .await
            .unwrap()
            .expect("4th pick should interleave a general connection_pool peer");
        assert!(
            !snap_ids.contains(&interleaved_general.node.node_id()),
            "4th pick should come from general connection_pool"
        );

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

    #[tokio::test]
    async fn snap_priority_pool_interleaves_with_connection_pool_without_starvation() {
        use crate::types::INITIAL_ENR_SEQ;
        use secp256k1::SecretKey;
        use std::net::Ipv4Addr;

        struct AlwaysAccept;
        impl PeerFilter for AlwaysAccept {
            fn accepts(&self, _record: &NodeRecord) -> bool {
                true
            }
        }

        let local_id = H256::from_low_u64_be(99);
        let table = PeerTableServer::spawn_with_filter(local_id, 50, AlwaysAccept);

        // Seed 10 general (non-snap-tagged) peers into `connection_pool`.
        let mut general_ids = FxHashSet::default();
        let mut general_nodes = Vec::new();
        for i in 1u8..=10 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            let node = Node::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)), 30303, 30303, pk);
            general_ids.insert(node.node_id());
            general_nodes.push(node);
        }
        table
            .new_contacts(general_nodes, DiscoveryProtocol::Discv4)
            .unwrap();

        // Seed 6 snap-tagged ENRs into `snap_priority_pool`.
        let mut snap_ids = FxHashSet::default();
        let mut snap_records = Vec::new();
        for i in 20u8..26 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            let node = Node::new(IpAddr::V4(Ipv4Addr::new(10, 0, 1, i)), 30303, 30303, pk);
            let mut record = NodeRecord::from_node(&node, INITIAL_ENR_SEQ, &sk).unwrap();
            record
                .edit(&sk, |pairs| {
                    pairs.snap = Some(vec![1]);
                })
                .unwrap();
            snap_ids.insert(node.node_id());
            snap_records.push(record);
        }
        table.new_contact_records(snap_records).unwrap();

        // Over 4 picks, the first 3 must come from `snap_priority_pool` and the 4th MUST come
        // from `connection_pool` (general peers), proving zero starvation.
        let mut picks = Vec::new();
        for _ in 0..4 {
            let c = table
                .get_contact_to_initiate()
                .await
                .unwrap()
                .expect("contact");
            picks.push(c.node.node_id());
        }
        assert!(snap_ids.contains(&picks[0]));
        assert!(snap_ids.contains(&picks[1]));
        assert!(snap_ids.contains(&picks[2]));
        assert!(
            general_ids.contains(&picks[3]),
            "4th dial pick must draw from general connection_pool instead of starving it"
        );
    }

    #[tokio::test]
    async fn snap_slot_reserve_protects_final_slot_from_general_pool_exhaustion() {
        use crate::types::INITIAL_ENR_SEQ;
        use secp256k1::SecretKey;
        use std::net::Ipv4Addr;

        struct AlwaysAccept;
        impl PeerFilter for AlwaysAccept {
            fn accepts(&self, _record: &NodeRecord) -> bool {
                true
            }
        }

        let local_id = H256::from_low_u64_be(100);
        let mut server = PeerTableServer::new(local_id, 4, Box::new(AlwaysAccept));

        // Connect 3 ETH-only peers (occupying 3 of 4 slots -> remaining_slots = 1 == min_snap_reserve).
        for i in 1u8..=3 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            let node = Node::new(IpAddr::V4(Ipv4Addr::new(10, 1, 0, i)), 30303, 30303, pk);
            let node_id = node.node_id();
            let mut peer = PeerData::new(
                node,
                None,
                None,
                vec![Capability::eth(68)],
                Some(Capability::eth(68)),
            );
            peer.negotiated_capabilities = vec![Capability::eth(68)];
            server.peers.insert(node_id, peer);
        }

        // Seed general non-snap peers and snap-tagged ENRs.
        let mut general_nodes = Vec::new();
        for i in 10u8..16 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            general_nodes.push(Node::new(
                IpAddr::V4(Ipv4Addr::new(10, 2, 0, i)),
                30303,
                30303,
                pk,
            ));
        }
        server
            .do_new_contacts(general_nodes, DiscoveryProtocol::Discv4)
            .await;

        let mut snap_ids = FxHashSet::default();
        let mut snap_records = Vec::new();
        for i in 20u8..25 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            let node = Node::new(IpAddr::V4(Ipv4Addr::new(10, 3, 0, i)), 30303, 30303, pk);
            let mut record = NodeRecord::from_node(&node, INITIAL_ENR_SEQ, &sk).unwrap();
            record
                .edit(&sk, |pairs| {
                    pairs.snap = Some(vec![1]);
                })
                .unwrap();
            snap_ids.insert(node.node_id());
            snap_records.push(record);
        }
        server.do_new_contact_records(snap_records).await;

        // Full-mode guard: while `snap_slot_reserve_check` is unbound or returns `false`
        // (Full-mode EthrexDB node that does not advertise `snap`), the reserve MUST stay
        // disabled so non-snap peers can fill every slot (including `--p2p.target-peers 1`).
        assert_eq!(server.reserved_snap_slots_remaining(), 0);
        assert!(!server.non_snap_registration_would_violate_snap_reserve());

        // Bind live predicate (active Snap sync). Also verify `div_ceil(4)` gives >= 25%
        // for non-multiples of 4 (e.g. target_peers = 7 -> 2 reserved slots = 28.6%).
        let active_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag_ref = Arc::clone(&active_flag);
        server.snap_slot_reserve_check = Some(SnapSlotReserveCheck(Arc::new(move || {
            flag_ref.load(std::sync::atomic::Ordering::Acquire)
        })));
        server.target_peers = 7;
        assert_eq!(server.reserved_snap_slots_remaining(), 2);
        // Clearing the live flag immediately disables the reserve with zero message lag.
        active_flag.store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(server.reserved_snap_slots_remaining(), 0);
        active_flag.store(true, std::sync::atomic::Ordering::Release);
        server.target_peers = 4;

        // Even across 5 picks (including pick index 3 which would normally interleave
        // `connection_pool`), every pick MUST come from `snap_priority_pool` while the last
        // reserved snap slot is unfilled.
        for pick_i in 0..5 {
            let c = server
                .do_get_contact_to_initiate()
                .expect("should return snap contact");
            assert!(
                snap_ids.contains(&c.node.node_id()),
                "pick {pick_i} must stay in snap_priority_pool while final snap slot is reserved"
            );
        }

        // Atomic peer-registration guard: a 4th concurrent ETH-only handshake finishing before a
        // snap handshake MUST be rejected (`non_snap_registration_would_violate_snap_reserve`),
        // keeping the final slot open for a negotiated snap peer!
        assert!(
            server.non_snap_registration_would_violate_snap_reserve(),
            "4th ETH-only peer must be rejected at registration while snap reserve is unfilled"
        );
        // Once a snap peer connects and occupies the reserved slot, reserve is satisfied.
        let snap_sk = SecretKey::from_byte_array(&[99u8; 32]).unwrap();
        let snap_pk = crate::utils::public_key_from_signing_key(&snap_sk);
        let snap_node = Node::new(
            IpAddr::V4(Ipv4Addr::new(10, 4, 0, 1)),
            30303,
            30303,
            snap_pk,
        );
        let snap_id = snap_node.node_id();
        let mut snap_peer = PeerData::new(
            snap_node,
            None,
            None,
            vec![Capability::eth(68), Capability::snap(1)],
            Some(Capability::eth(68)),
        );
        snap_peer.negotiated_capabilities = vec![Capability::eth(68), Capability::snap(1)];
        server.peers.insert(snap_id, snap_peer);
        assert_eq!(server.reserved_snap_slots_remaining(), 0);
        assert!(!server.non_snap_registration_would_violate_snap_reserve());
    }

    #[tokio::test]
    async fn bonded_lookup_seeding_batch_revalidation_and_discv4_enr_snap_promotion() {
        use secp256k1::SecretKey;
        use std::net::Ipv4Addr;

        let mut server = table_with(FixedAnswer(true));

        // 1. Add 4 discv4 contacts: validate 2 of them (bonded) and leave 2 unvalidated.
        let mut bonded_ids = FxHashSet::default();
        let mut unbonded_ids = FxHashSet::default();
        for i in 1u8..=4 {
            let sk = SecretKey::from_byte_array(&[i; 32]).unwrap();
            let pk = crate::utils::public_key_from_signing_key(&sk);
            let node = Node::new(IpAddr::V4(Ipv4Addr::new(10, 5, 0, i)), 30303, 30303, pk);
            let id = node.node_id();
            server
                .do_new_contacts(vec![node], DiscoveryProtocol::Discv4)
                .await;
            if i <= 2 {
                let contact = server.get_contact_mut(&id).expect("contact stored");
                let ping_id = Bytes::from_static(b"ping");
                contact.record_ping_sent_for(DiscoveryProtocol::Discv4, ping_id.clone());
                contact.record_pong_received_for(DiscoveryProtocol::Discv4, &ping_id);
                bonded_ids.insert(id);
            } else {
                unbonded_ids.insert(id);
            }
        }

        // `do_get_closest_bonded_for_lookup` must return the 2 bonded contacts first (`bonded == true`),
        // followed by unbonded pool fallbacks (`bonded == false`), and clamp oversized counts.
        let seeds = server.do_get_closest_bonded_for_lookup(
            H256::zero(),
            10_000,
            DiscoveryProtocol::Discv4,
        );
        assert_eq!(seeds.len(), 4);
        assert!(seeds[0].2 && seeds[1].2, "first 2 seeds must be bonded");
        assert!(bonded_ids.contains(&seeds[0].0) && bonded_ids.contains(&seeds[1].0));
        assert!(
            !seeds[2].2 && !seeds[3].2,
            "remaining 2 seeds must be unbonded fallbacks"
        );

        // `do_get_contacts_to_revalidate_batch` with cap > 1 includes both fresh and stale
        // contacts (reserving a slot for stale so revalidation never starves).
        let stale_id = *bonded_ids.iter().next().unwrap();
        server
            .get_contact_mut(&stale_id)
            .unwrap()
            .validation_timestamp = Some(Instant::now() - Duration::from_secs(7200));
        let reval = server.do_get_contacts_to_revalidate_batch(
            Duration::from_secs(3600),
            DiscoveryProtocol::Discv4,
            2,
        );
        assert_eq!(reval.len(), 2);
        let reval_ids: FxHashSet<H256> = reval.iter().map(|c| c.node.node_id()).collect();
        assert!(
            reval_ids.contains(&stale_id),
            "batch revalidation must reserve a slot for stale contacts"
        );
        assert!(
            reval_ids.iter().any(|id| unbonded_ids.contains(id)),
            "batch revalidation must also include fresh contacts"
        );

        // 2. Discv4 ENRResponse with `snap` tag must promote the peer into `snap_priority_pool`.
        let snap_sk = SecretKey::from_byte_array(&[1u8; 32]).unwrap();
        let snap_pk = crate::utils::public_key_from_signing_key(&snap_sk);
        let snap_node = Node::new(
            IpAddr::V4(Ipv4Addr::new(10, 5, 0, 1)),
            30303,
            30303,
            snap_pk,
        );
        let snap_id = snap_node.node_id();
        let mut snap_enr = NodeRecord::from_node(&snap_node, 5, &snap_sk).unwrap();
        snap_enr
            .edit(&snap_sk, |p| {
                p.snap = Some(vec![1]);
            })
            .unwrap();
        let req_hash = H256::from_low_u64_be(77);
        server.do_record_enr_request_sent(snap_id, req_hash);
        server.do_record_enr_response_received(snap_id, req_hash, snap_enr.clone());
        assert!(
            server.snap_priority_set.contains(&snap_id),
            "discv4 ENRResponse advertising snap must promote peer to snap_priority_pool"
        );

        // 2b. A stale ENRResponse (lower seq, without `snap`) MUST NOT overwrite record or demote.
        let stale_enr = NodeRecord::from_node(&snap_node, 2, &snap_sk).unwrap();
        let req_hash_stale = H256::from_low_u64_be(78);
        server.do_record_enr_request_sent(snap_id, req_hash_stale);
        server.do_record_enr_response_received(snap_id, req_hash_stale, stale_enr);
        assert_eq!(
            server
                .get_contact(&snap_id)
                .unwrap()
                .record
                .as_ref()
                .unwrap()
                .seq,
            snap_enr.seq,
            "stale discv4 ENRResponse must not overwrite a newer stored record"
        );
        assert!(
            server.snap_priority_set.contains(&snap_id),
            "stale discv4 ENRResponse must not demote snap priority"
        );

        // 2c. A strictly newer non-snap ENR with a new TCP port MUST update `contact.node` AND
        // demote from BOTH known_snap_candidates AND snap_priority_pool / snap_priority_set.
        let moved_snap_node = Node::new(
            IpAddr::V4(Ipv4Addr::new(10, 5, 0, 1)),
            30303,
            30444,
            snap_pk,
        );
        let newer_non_snap =
            NodeRecord::from_node(&moved_snap_node, snap_enr.seq + 1, &snap_sk).unwrap();
        let req_hash_demote = H256::from_low_u64_be(79);
        server.do_record_enr_request_sent(snap_id, req_hash_demote);
        server.do_record_enr_response_received(snap_id, req_hash_demote, newer_non_snap);
        assert_eq!(
            server.get_contact(&snap_id).unwrap().node.tcp_port,
            30444,
            "newer discv4 ENRResponse must update contact.node endpoint"
        );
        assert!(!server.known_snap_candidates.contains_key(&snap_id));
        assert!(!server.snap_priority_set.contains(&snap_id));
        assert!(!server.snap_priority_pool.contains(&snap_id));

        // 3. DNS/ENR contact records with valid UDP port must be tagged for BOTH Discv4 and Discv5,
        // and validating on Discv5 must NOT suppress Discv4 revalidation or qualify as a Discv4 seed.
        let dns_sk = SecretKey::from_byte_array(&[44u8; 32]).unwrap();
        let dns_pk = crate::utils::public_key_from_signing_key(&dns_sk);
        let dns_node = Node::new(IpAddr::V4(Ipv4Addr::new(10, 6, 0, 1)), 30303, 30303, dns_pk);
        let dns_id = dns_node.node_id();
        let dns_enr = NodeRecord::from_node(&dns_node, 1, &dns_sk).unwrap();
        server.do_new_contact_records(vec![dns_enr]).await;
        {
            let dns_contact = server.get_contact_mut(&dns_id).expect("dns contact stored");
            assert!(dns_contact.is_discv4 && dns_contact.is_discv5);
            let v5_ping = Bytes::from_static(b"v5ping");
            dns_contact.record_ping_sent_for(DiscoveryProtocol::Discv5, v5_ping.clone());
            dns_contact.record_pong_received_for(DiscoveryProtocol::Discv5, &v5_ping);
            assert!(dns_contact.was_validated_for(DiscoveryProtocol::Discv5));
            assert!(!dns_contact.was_validated_for(DiscoveryProtocol::Discv4));
        }
        let v4_reval = server.do_get_contacts_to_revalidate_batch(
            Duration::from_secs(3600),
            DiscoveryProtocol::Discv4,
            32,
        );
        assert!(
            v4_reval.iter().any(|c| c.node.node_id() == dns_id),
            "discv5 validation must not suppress discv4 revalidation"
        );
        // `do_validate_contact` must honor the requested protocol independently.
        assert!(matches!(
            server.do_validate_contact(dns_id, dns_node.ip, DiscoveryProtocol::Discv5),
            ContactValidation::Valid(_)
        ));
        assert!(matches!(
            server.do_validate_contact(dns_id, dns_node.ip, DiscoveryProtocol::Discv4),
            ContactValidation::InvalidContact
        ));
    }
}
