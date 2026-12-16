use crate::discovery::{
    MAX_FINDNODE_RECORDS,
    address::DiscoveryEndpoint,
    lookup::{IterativeLookup, LookupId},
};
use crate::discv5::{
    messages::{Message, Ordinary},
    session::Session,
};
use crate::{
    discv5::messages::Packet,
    types::{Node, NodeRecord},
    utils::distance,
};
use bytes::Bytes;
use ethrex_common::H256;
use lru::LruCache;
use rand::RngCore;
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    net::{IpAddr, SocketAddr},
    num::NonZero,
    time::{Duration, Instant},
};
use tracing::trace;

/// Maximum number of entries in the per-IP WHOAREYOU rate limit cache.
pub const MAX_WHOAREYOU_RATE_LIMIT_ENTRIES: usize = 10_000;
/// How long each side of a handshake waits for the other: a sent message for its
/// WHOAREYOU, and a WHOAREYOU for its handshake. Checked whenever either is used, not
/// only by the periodic cleanup.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long an idle session is kept. Only a message that authenticated under the session
/// counts as use.
pub const SESSION_TTL: Duration = Duration::from_secs(3600);
/// Most sessions held at once; the least recently used one makes room.
pub const MAX_SESSIONS: usize = 1024;
/// Most WHOAREYOU challenges awaiting a handshake at once.
pub const MAX_PENDING_CHALLENGES: usize = 1024;
/// Most handshakes this node sent and awaits the first answer to at once.
pub const MAX_STAGED_SESSIONS: usize = 1024;
/// How long a PING waits for its PONG.
pub const PING_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an outstanding FINDNODE stays eligible to be answered. Generous
/// enough for a multi-packet NODES response over a slow link, short enough that
/// a request id cannot be replayed against us much later.
pub const PENDING_FINDNODE_TIMEOUT: Duration = Duration::from_secs(10);
/// Most FINDNODE requests outstanding at once.
pub const MAX_PENDING_FINDNODES: usize = 1024;
/// Most NODES packets accepted for one FINDNODE, whatever `total` claims.
pub const MAX_NODES_RESPONSES: u64 = 5;
/// Longest request id accepted or generated.
pub const MAX_REQUEST_ID_LEN: usize = 8;

/// An established session and when a message last authenticated under it.
#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub keys: Session,
    pub last_used: Instant,
}

/// A WHOAREYOU challenge awaiting the handshake that answers it.
#[derive(Debug, Clone)]
pub struct PendingChallenge {
    /// Nonce of the packet the challenge answers.
    pub nonce: [u8; 12],
    pub challenge_data: Vec<u8>,
    pub created_at: Instant,
    /// The encoded WHOAREYOU packet, resent verbatim if the same packet arrives again.
    pub raw: Vec<u8>,
}

impl PendingChallenge {
    /// Whether a handshake may still answer the challenge.
    pub fn is_live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) <= HANDSHAKE_TIMEOUT
    }
}

/// Keys from a handshake this node sent, which become the session only once the peer
/// answers under them.
#[derive(Debug, Clone)]
pub struct StagedSession {
    pub keys: Session,
    pub created_at: Instant,
}

impl StagedSession {
    /// Whether the peer may still answer the handshake.
    pub fn is_live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) <= HANDSHAKE_TIMEOUT
    }
}

/// A FINDNODE we sent, with what its answer may contain and what it has used.
#[derive(Debug, Clone)]
pub struct PendingFindNode {
    pub endpoint: DiscoveryEndpoint,
    pub distances: Vec<u32>,
    pub created_at: Instant,
    /// The `total` of the first accepted packet; later packets must repeat it.
    pub expected_total: Option<u64>,
    pub received_packets: usize,
    pub received_records: usize,
    /// Node ids already received in this answer.
    pub seen: FxHashSet<H256>,
    /// The lookup the request belongs to; `None` for an ENR refresh.
    pub owner: Option<LookupId>,
}

/// Key of an outstanding FINDNODE: the recipient and the request id.
pub type FindNodeKey = (H256, Bytes);

/// What a NODES packet did to the request it claims to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodesOutcome {
    /// It answers no live request from that node and endpoint; a legitimate request
    /// is left untouched.
    Unsolicited,
    /// It answered a live request but was refused, without admitting any of its
    /// records. `terminated` tells whether the request ended with it.
    Rejected {
        owner: Option<LookupId>,
        terminated: bool,
    },
    /// Its records satisfy the request: signed, distinct, at requested distances.
    /// `completed` tells whether the request ended with it.
    Accepted {
        records: Vec<(H256, NodeRecord)>,
        owner: Option<LookupId>,
        completed: bool,
    },
}

/// Discv5-specific state held within the unified DiscoveryServer.
#[derive(Debug)]
pub struct Discv5State {
    /// Outgoing message count, used for nonce generation as per the spec.
    pub counter: u32,
    /// Pending outgoing messages awaiting WhoAreYou response, keyed by nonce.
    pub pending_by_nonce: FxHashMap<[u8; 12], (Node, Message, Instant)>,
    /// WHOAREYOU challenges awaiting a handshake, bound to the node and the endpoint
    /// the challenge went to.
    pub pending_challenges: LruCache<(H256, DiscoveryEndpoint), PendingChallenge>,
    /// Established sessions, bound to the node and the endpoint the handshake ran
    /// with. Keys and endpoint share one entry, so they always expire together.
    pub sessions: LruCache<(H256, DiscoveryEndpoint), SessionEntry>,
    /// Keys of handshakes this node sent, by node and endpoint, until the peer answers
    /// under them. A session in [`Self::sessions`] stays in place meanwhile.
    pub staged_sessions: LruCache<(H256, DiscoveryEndpoint), StagedSession>,
    /// Tracks last WHOAREYOU send time per (source IP, node ID) to prevent amplification attacks.
    pub whoareyou_rate_limit: LruCache<(IpAddr, H256), Instant>,
    /// Global WHOAREYOU rate limit: count of packets sent in the current second.
    pub whoareyou_global_count: u32,
    /// Start of the current global rate limit window.
    pub whoareyou_global_window_start: Instant,
    /// Currently active iterative lookups.
    pub active_lookups: Vec<IterativeLookup>,
    /// FINDNODE requests we sent and that have neither completed nor timed out.
    /// A NODES response is only accepted if it matches one of these from the
    /// node and endpoint it was sent to.
    pub pending_findnodes: FxHashMap<FindNodeKey, PendingFindNode>,
    next_lookup_id: u64,
}

#[allow(clippy::expect_used)]
fn lru_capacity(capacity: usize) -> NonZero<usize> {
    NonZero::new(capacity).expect("LRU capacities are non-zero constants")
}

impl Default for Discv5State {
    fn default() -> Self {
        Self {
            counter: 0,
            pending_by_nonce: Default::default(),
            pending_challenges: LruCache::new(lru_capacity(MAX_PENDING_CHALLENGES)),
            sessions: LruCache::new(lru_capacity(MAX_SESSIONS)),
            staged_sessions: LruCache::new(lru_capacity(MAX_STAGED_SESSIONS)),
            pending_findnodes: Default::default(),
            whoareyou_rate_limit: LruCache::new(lru_capacity(MAX_WHOAREYOU_RATE_LIMIT_ENTRIES)),
            whoareyou_global_count: 0,
            whoareyou_global_window_start: Instant::now(),
            active_lookups: Vec::new(),
            next_lookup_id: 0,
        }
    }
}

impl Discv5State {
    /// Generates a 96-bit AES-GCM nonce.
    /// Encodes the current outgoing message count into the first 32 bits
    /// and fills the remaining 64 bits with random data.
    pub fn next_nonce<R: RngCore>(&mut self, rng: &mut R) -> [u8; 12] {
        let counter = self.counter;
        self.counter = self.counter.wrapping_add(1);

        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&counter.to_be_bytes());
        rng.fill_bytes(&mut nonce[4..]);
        nonce
    }

    /// A fresh identifier for a new iterative lookup.
    pub fn next_lookup_id(&mut self) -> LookupId {
        self.next_lookup_id = self.next_lookup_id.wrapping_add(1);
        LookupId(self.next_lookup_id)
    }

    /// The session with `node_id` at `endpoint`, if it has not been idle for
    /// [`SESSION_TTL`]. Looking it up is not use: whoever can send a packet that merely
    /// names the session must not be able to keep it alive.
    pub fn peek_session(
        &self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
        now: Instant,
    ) -> Option<Session> {
        self.sessions
            .peek(&(node_id, endpoint))
            .filter(|entry| now.saturating_duration_since(entry.last_used) < SESSION_TTL)
            .map(|entry| entry.keys.clone())
    }

    /// Records that a message authenticated under the session with `node_id` at
    /// `endpoint`, refreshing its idle timer and its place in the eviction order.
    pub fn touch_session(&mut self, node_id: H256, endpoint: DiscoveryEndpoint, now: Instant) {
        if let Some(entry) = self.sessions.get_mut(&(node_id, endpoint)) {
            entry.last_used = now;
        }
    }

    /// Takes the challenge sent to `node_id` at `endpoint`, if a handshake may still
    /// answer it. A challenge is good for one handshake, valid or not.
    pub fn take_challenge(
        &mut self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
        now: Instant,
    ) -> Option<PendingChallenge> {
        self.pending_challenges
            .pop(&(node_id, endpoint))
            .filter(|challenge| challenge.is_live(now))
    }

    /// Takes the message sent under `nonce`, challenged by a WHOAREYOU from `endpoint`,
    /// if it should still be delivered.
    ///
    /// The challenge must come from the endpoint the packet went to; anything else leaves
    /// the message for the genuine one. It must also come within [`HANDSHAKE_TIMEOUT`],
    /// and a FINDNODE must still be outstanding: one that completed or timed out has no
    /// use for an answer, and no business replacing the session state.
    pub fn take_challenged_message(
        &mut self,
        nonce: &[u8; 12],
        endpoint: DiscoveryEndpoint,
        now: Instant,
    ) -> Option<(Node, Message)> {
        let (node, _, _) = self.pending_by_nonce.get(nonce)?;
        if DiscoveryEndpoint::of_node(node) != endpoint {
            return None;
        }
        let (node, message, sent_at) = self.pending_by_nonce.remove(nonce)?;
        if now.saturating_duration_since(sent_at) > HANDSHAKE_TIMEOUT {
            return None;
        }
        if let Message::FindNode(find_node) = &message
            && !self.is_findnode_outstanding(node.node_id(), &find_node.req_id, now)
        {
            return None;
        }
        Some((node, message))
    }

    /// Whether the FINDNODE sent to `node_id` as `req_id` still waits for an answer.
    fn is_findnode_outstanding(&self, node_id: H256, req_id: &Bytes, now: Instant) -> bool {
        self.pending_findnodes
            .get(&(node_id, req_id.clone()))
            .is_some_and(|pending| {
                now.saturating_duration_since(pending.created_at) < PENDING_FINDNODE_TIMEOUT
            })
    }

    /// Keeps the keys of a handshake just sent to `node_id` at `endpoint` until the peer
    /// answers under them, replacing any earlier staged keys for it.
    pub fn stage_session(
        &mut self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
        keys: Session,
        now: Instant,
    ) {
        self.staged_sessions.put(
            (node_id, endpoint),
            StagedSession {
                keys,
                created_at: now,
            },
        );
    }

    /// The keys to send ordinary messages to `node_id` at `endpoint` with: the
    /// established session's, for as long as there is one.
    ///
    /// The keys of a handshake still awaiting its answer never displace them: the peer may
    /// not have got the handshake, and then still uses the established session. Without
    /// one they are used, since the peer reads them if it got the handshake, and otherwise
    /// challenges them like the random content that would be sent instead.
    pub fn outbound_session(
        &self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
        now: Instant,
    ) -> Option<Session> {
        self.peek_session(node_id, endpoint, now).or_else(|| {
            self.staged_sessions
                .peek(&(node_id, endpoint))
                .filter(|staged| staged.is_live(now))
                .map(|staged| staged.keys.clone())
        })
    }

    /// Decrypts an ordinary packet `src_id` sent from `endpoint`, and returns the message
    /// with the session it authenticated under.
    ///
    /// The established session is tried first, and refreshed if the packet authenticates
    /// under it. Otherwise the keys of a handshake this node sent are tried, and become
    /// the session if the packet authenticates under them: the peer has now proven it
    /// holds them. Nothing changes for a packet that authenticates under neither.
    pub fn authenticate(
        &mut self,
        packet: &Packet,
        src_id: H256,
        endpoint: DiscoveryEndpoint,
        now: Instant,
    ) -> Option<(Ordinary, Session)> {
        if let Some(session) = self.peek_session(src_id, endpoint, now)
            && let Ok(ordinary) = Ordinary::decode(packet, &session.inbound_key)
        {
            self.touch_session(src_id, endpoint, now);
            return Some((ordinary, session));
        }
        let staged = self
            .staged_sessions
            .peek(&(src_id, endpoint))
            .filter(|staged| staged.is_live(now))?
            .keys
            .clone();
        let ordinary = Ordinary::decode(packet, &staged.inbound_key).ok()?;
        self.insert_session(src_id, endpoint, staged.clone(), now);
        Some((ordinary, staged))
    }

    /// Stores the session established with `node_id` at `endpoint`. The keys of a
    /// handshake still awaiting its answer there are superseded, and can no longer become
    /// the session.
    pub fn insert_session(
        &mut self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
        keys: Session,
        now: Instant,
    ) {
        self.staged_sessions.pop(&(node_id, endpoint));
        self.sessions.put(
            (node_id, endpoint),
            SessionEntry {
                keys,
                last_used: now,
            },
        );
    }

    /// Whether a FINDNODE refresh with no owning lookup is outstanding to `node_id`.
    pub fn has_pending_refresh(&self, node_id: H256) -> bool {
        self.pending_findnodes
            .iter()
            .any(|((id, _), pending)| *id == node_id && pending.owner.is_none())
    }

    /// Whether another FINDNODE may be registered.
    pub fn has_findnode_capacity(&self) -> bool {
        self.pending_findnodes.len() < MAX_PENDING_FINDNODES
    }

    /// Registers a FINDNODE that was just sent. Returns `false`, registering nothing,
    /// when its key is already outstanding or there is no capacity left.
    pub fn register_findnode(
        &mut self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
        req_id: Bytes,
        distances: Vec<u32>,
        owner: Option<LookupId>,
        now: Instant,
    ) -> bool {
        let key = (node_id, req_id);
        if !self.has_findnode_capacity() || self.pending_findnodes.contains_key(&key) {
            return false;
        }
        self.pending_findnodes.insert(
            key,
            PendingFindNode {
                endpoint,
                distances,
                created_at: now,
                expected_total: None,
                received_packets: 0,
                received_records: 0,
                seen: FxHashSet::default(),
                owner,
            },
        );
        true
    }

    /// Applies one NODES packet from `sender_id` at `sender` to the FINDNODE it
    /// answers.
    ///
    /// The packet must match a live request from that node and endpoint. A `total`
    /// of zero ends the request; the first packet fixes `total` and later packets
    /// must repeat it, so it can never raise the budget, and at most
    /// `min(total, MAX_NODES_RESPONSES)` packets and [`MAX_FINDNODE_RECORDS`]
    /// records are accepted. Budgets are charged before any signature is checked.
    /// Every record must then be validly signed, distinct, and at a requested
    /// distance from the sender, the sender's own record being the only one at
    /// distance zero; one bad record refuses the whole packet and ends the request.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_nodes_packet(
        &mut self,
        sender_id: H256,
        sender: DiscoveryEndpoint,
        req_id: &Bytes,
        total: u64,
        records: Vec<NodeRecord>,
        local_node_id: H256,
        now: Instant,
    ) -> NodesOutcome {
        let key = (sender_id, req_id.clone());
        let Some(pending) = self.pending_findnodes.get_mut(&key) else {
            return NodesOutcome::Unsolicited;
        };
        if pending.endpoint != sender {
            return NodesOutcome::Unsolicited;
        }
        let owner = pending.owner;
        if now.saturating_duration_since(pending.created_at) >= PENDING_FINDNODE_TIMEOUT {
            self.pending_findnodes.remove(&key);
            return NodesOutcome::Rejected {
                owner,
                terminated: true,
            };
        }
        if total == 0 {
            self.pending_findnodes.remove(&key);
            return NodesOutcome::Rejected {
                owner,
                terminated: true,
            };
        }

        let expected_total = *pending.expected_total.get_or_insert(total);
        let packet_budget =
            usize::try_from(expected_total.min(MAX_NODES_RESPONSES)).unwrap_or(usize::MAX);
        pending.received_packets = pending.received_packets.saturating_add(1);
        let packets_exhausted = pending.received_packets >= packet_budget;
        if total != expected_total || pending.received_packets > packet_budget {
            if packets_exhausted {
                self.pending_findnodes.remove(&key);
            }
            return NodesOutcome::Rejected {
                owner,
                terminated: packets_exhausted,
            };
        }

        let received_records = pending.received_records.saturating_add(records.len());
        if received_records > MAX_FINDNODE_RECORDS {
            self.pending_findnodes.remove(&key);
            return NodesOutcome::Rejected {
                owner,
                terminated: true,
            };
        }
        pending.received_records = received_records;

        let mut accepted = Vec::with_capacity(records.len());
        let mut seen_in_packet = FxHashSet::default();
        for record in records {
            let Some(record_id) =
                nodes_record_identity(&record, sender_id, &pending.distances, &pending.seen)
            else {
                self.pending_findnodes.remove(&key);
                return NodesOutcome::Rejected {
                    owner,
                    terminated: true,
                };
            };
            if !seen_in_packet.insert(record_id) {
                self.pending_findnodes.remove(&key);
                return NodesOutcome::Rejected {
                    owner,
                    terminated: true,
                };
            }
            if record_id != local_node_id {
                accepted.push((record_id, record));
            }
        }
        pending.seen.extend(seen_in_packet);

        let completed = packets_exhausted || pending.received_records >= MAX_FINDNODE_RECORDS;
        if completed {
            self.pending_findnodes.remove(&key);
        }
        NodesOutcome::Accepted {
            records: accepted,
            owner,
            completed,
        }
    }

    /// Remove stale entries from pending caches, accounting each FINDNODE that
    /// timed out to its lookup exactly once.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn cleanup_stale_entries(&mut self) {
        let now = Instant::now();

        let before_messages = self.pending_by_nonce.len();
        self.pending_by_nonce
            .retain(|_nonce, (_node, _message, timestamp)| {
                now.saturating_duration_since(*timestamp) <= HANDSHAKE_TIMEOUT
            });
        let removed_messages = before_messages - self.pending_by_nonce.len();

        let mut timed_out = Vec::new();
        self.pending_findnodes.retain(|_key, pending| {
            let live = now.saturating_duration_since(pending.created_at) < PENDING_FINDNODE_TIMEOUT;
            if !live && let Some(owner) = pending.owner {
                timed_out.push(owner);
            }
            live
        });
        for owner in timed_out {
            if let Some(lookup) = self.active_lookups.iter_mut().find(|l| l.id == owner) {
                lookup.record_timeout();
            }
        }

        let stale_challenges: Vec<_> = self
            .pending_challenges
            .iter()
            .filter(|(_, challenge)| !challenge.is_live(now))
            .map(|(key, _)| *key)
            .collect();
        let removed_challenges = stale_challenges.len();
        for key in stale_challenges {
            self.pending_challenges.pop(&key);
        }

        let expired_staged: Vec<_> = self
            .staged_sessions
            .iter()
            .filter(|(_, staged)| !staged.is_live(now))
            .map(|(key, _)| *key)
            .collect();
        for key in expired_staged {
            self.staged_sessions.pop(&key);
        }

        let idle_sessions: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| now.saturating_duration_since(session.last_used) >= SESSION_TTL)
            .map(|(key, _)| *key)
            .collect();
        let removed_sessions = idle_sessions.len();
        for key in idle_sessions {
            self.sessions.pop(&key);
        }

        let total_removed = removed_messages + removed_challenges + removed_sessions;
        if total_removed > 0 {
            trace!(
                protocol = "discv5",
                "Cleaned up {} stale entries ({} messages, {} challenges, {} sessions)",
                total_removed,
                removed_messages,
                removed_challenges,
                removed_sessions,
            );
        }
    }
}

/// The node id of one NODES record, if it may answer a FINDNODE for `distances`
/// sent to `sender_id` whose answer already named the ids in `seen`.
///
/// The record must be validly signed under the `v4` scheme. The responder's own
/// record is the only possible answer at distance zero and may appear once; any
/// other record must lie at one of the requested distances from the responder.
fn nodes_record_identity(
    record: &NodeRecord,
    sender_id: H256,
    distances: &[u32],
    seen: &FxHashSet<H256>,
) -> Option<H256> {
    if !record.verify_v4_identity() {
        return None;
    }
    let record_id = record.node_id()?;
    if seen.contains(&record_id) {
        return None;
    }
    if record_id == sender_id {
        return distances.contains(&0).then_some(record_id);
    }
    let log_distance = u32::try_from(distance(&sender_id, &record_id)).ok()?;
    if !distances.contains(&log_distance) {
        return None;
    }
    Some(record_id)
}

/// Points `local_node` and its ENR at `new_ip`, bumping `seq` once and re-signing.
///
/// Sets whichever of the record's `ip`/`ip6` entries matches `new_ip` and clears
/// the other. ENRs may carry both, but a [`Node`] holds a single [`IpAddr`], so
/// the record ethrex owns describes one address and a leftover entry from the
/// family we just moved away from would send peers to an address we dropped.
/// Every other entry is left as it is.
///
/// Both addresses are compared canonically, and moving to the address already
/// advertised changes nothing, `seq` included. [`NodeRecord::edit`] commits only
/// once the new signature is in hand, and refuses to wrap `seq`, so a failed edit
/// leaves both the node and the record untouched.
///
/// Returns whether the identity changed.
pub(crate) fn update_local_ip(
    local_node: &mut Node,
    local_node_record: &mut NodeRecord,
    signer: &secp256k1::SecretKey,
    new_ip: IpAddr,
) -> Result<bool, crate::types::NodeError> {
    let new_ip = new_ip.to_canonical();
    if local_node.ip.to_canonical() == new_ip {
        return Ok(false);
    }
    local_node_record.edit(signer, |pairs| match new_ip {
        IpAddr::V4(ip) => {
            pairs.ip = Some(ip);
            pairs.ip6 = None;
        }
        IpAddr::V6(ip) => {
            pairs.ip6 = Some(ip);
            pairs.ip = None;
        }
    })?;
    local_node.ip = new_ip;
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct Discv5Message {
    pub(crate) from: SocketAddr,
    pub(crate) packet: Packet,
}

impl Discv5Message {
    pub fn from(packet: Packet, from: SocketAddr) -> Self {
        Self { from, packet }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::public_key_from_signing_key;
    use ethrex_common::types::ForkId;
    use rand::{SeedableRng, rngs::StdRng};
    use std::net::{Ipv4Addr, Ipv6Addr};

    const NEW_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
    const QUIC_PORT: u16 = 9001;

    /// A local identity whose record advertises `quic`, an entry
    /// [`NodeRecord::from_node`] cannot derive and an IP update must not destroy.
    fn local_identity(eth: Option<ForkId>) -> (Node, NodeRecord, secp256k1::SecretKey) {
        let signer = secp256k1::SecretKey::from_slice(&[
            16, 125, 177, 238, 167, 212, 168, 215, 239, 165, 77, 224, 199, 143, 55, 205, 9, 194,
            87, 139, 92, 46, 30, 191, 74, 37, 68, 242, 38, 225, 104, 246,
        ])
        .unwrap();
        let node = Node::new(
            IpAddr::from(Ipv4Addr::LOCALHOST),
            30303,
            30303,
            public_key_from_signing_key(&signer),
        );
        let mut record = NodeRecord::from_node(&node, 1, &signer).unwrap();
        record
            .edit(&signer, |pairs| {
                pairs.eth = eth;
                assert!(pairs.set_extra_int(b"quic", QUIC_PORT.into()));
            })
            .unwrap();
        (node, record, signer)
    }

    #[test]
    fn update_local_ip_preserves_entries_it_does_not_touch() {
        // Rebuilding the record from the `Node` carries only what `from_node`
        // knows how to derive, so a `quic` entry the caller added separately was
        // silently dropped the first time discv5's IP voting fired.
        let (mut node, mut record, signer) = local_identity(None);

        update_local_ip(&mut node, &mut record, &signer, NEW_IP).unwrap();

        assert_eq!(node.ip, NEW_IP);
        assert_eq!(record.pairs().ip, Some(Ipv4Addr::new(203, 0, 113, 7)));
        assert_eq!(
            record.pairs().extra_int::<u16>(b"quic"),
            Some(QUIC_PORT),
            "an entry the update never mentions must survive it"
        );
        assert!(
            record.verify_signature(),
            "must be re-signed after the edit"
        );
    }

    #[test]
    fn update_local_ip_bumps_seq_exactly_once() {
        // With a fork id present the rebuild path bumped twice: once for the
        // record built at `seq + 1`, then again inside `set_fork_id`. Every extra
        // bump is a wasted signature and a spurious re-gossip.
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32::from_low_u64_be(0xdead_beef),
            fork_next: 42,
        };
        let (mut node, mut record, signer) = local_identity(Some(fork_id.clone()));
        let seq_before = record.seq;

        update_local_ip(&mut node, &mut record, &signer, NEW_IP).unwrap();

        assert_eq!(record.seq, seq_before + 1);
        assert_eq!(record.get_fork_id(), Some(&fork_id));
    }

    #[test]
    fn update_local_ip_clears_the_address_family_it_moves_away_from() {
        // The only case where clearing the other entry is load-bearing: both
        // tests above start from an `ip`-only record, so `pairs.ip6 = None` runs
        // but can never be seen to change anything. Left behind, the stale `ip6`
        // would keep pointing peers at an address we no longer answer on.
        let (mut node, mut record, signer) = local_identity(None);
        let old_ipv6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
        record
            .edit(&signer, |pairs| {
                pairs.ip = None;
                pairs.ip6 = Some(old_ipv6);
            })
            .unwrap();
        assert_eq!(record.pairs().ip6, Some(old_ipv6));

        update_local_ip(&mut node, &mut record, &signer, NEW_IP).unwrap();

        assert_eq!(record.pairs().ip, Some(Ipv4Addr::new(203, 0, 113, 7)));
        assert_eq!(record.pairs().ip6, None, "the stale entry must be cleared");
        assert!(record.verify_signature());
    }

    #[tokio::test]
    async fn test_next_nonce_counter() {
        let mut rng = StdRng::seed_from_u64(7);
        let mut state = Discv5State::default();

        let n1 = state.next_nonce(&mut rng);
        let n2 = state.next_nonce(&mut rng);

        assert_eq!(&n1[..4], &[0, 0, 0, 0]);
        assert_eq!(&n2[..4], &[0, 0, 0, 1]);
        assert_ne!(&n1[4..], &n2[4..]);
    }

    // --- NODES acceptance ---

    fn signer(seed: u64) -> secp256k1::SecretKey {
        let mut secret = [0u8; 32];
        secret[24..].copy_from_slice(&seed.saturating_add(1).to_be_bytes());
        secp256k1::SecretKey::from_slice(&secret).unwrap()
    }

    /// A signed record for `seed` at a loopback endpoint, and its node id.
    fn record(seed: u64) -> (H256, NodeRecord) {
        let record = NodeRecord::from_pairs(
            1,
            &signer(seed),
            crate::types::NodeRecordPairs {
                ip: Some(std::net::Ipv4Addr::LOCALHOST),
                udp_port: Some(30303),
                ..Default::default()
            },
        )
        .unwrap();
        (record.node_id().unwrap(), record)
    }

    /// The id of a sender that sits at log-distance `distance` from `record_id`.
    fn sender_at(record_id: H256, distance: u32) -> H256 {
        let bit = distance - 1;
        let mut flip = [0u8; 32];
        let byte = 31 - usize::try_from(bit / 8).unwrap();
        flip[byte] = 1 << (bit % 8);
        record_id ^ H256(flip)
    }

    /// `count` records all at log-distance 256 from the zero id.
    fn far_records(count: usize) -> Vec<NodeRecord> {
        let mut records = Vec::new();
        let mut seed = 0;
        while records.len() < count {
            seed += 1;
            let (id, record) = record(seed);
            if id.as_bytes()[0] & 0x80 != 0 {
                records.push(record);
            }
        }
        records
    }

    fn endpoint() -> DiscoveryEndpoint {
        DiscoveryEndpoint::new(std::net::Ipv4Addr::LOCALHOST.into(), 30303)
    }

    const REQ: &[u8] = b"request1";

    fn state_with_request(sender: H256, distances: Vec<u32>, now: Instant) -> Discv5State {
        let mut state = Discv5State::default();
        assert!(state.register_findnode(
            sender,
            endpoint(),
            Bytes::from_static(REQ),
            distances,
            Some(LookupId(7)),
            now,
        ));
        state
    }

    fn accept(
        state: &mut Discv5State,
        sender: H256,
        total: u64,
        records: Vec<NodeRecord>,
        now: Instant,
    ) -> NodesOutcome {
        state.accept_nodes_packet(
            sender,
            endpoint(),
            &Bytes::from_static(REQ),
            total,
            records,
            H256::repeat_byte(0xee),
            now,
        )
    }

    #[test]
    fn nodes_zero_requires_sender() {
        let now = Instant::now();
        let (own_id, own) = record(1);
        let (_, foreign) = record(2);

        let mut state = state_with_request(own_id, vec![0], now);
        assert!(
            matches!(
                accept(&mut state, own_id, 1, vec![foreign], now),
                NodesOutcome::Rejected {
                    terminated: true,
                    ..
                }
            ),
            "NODES_ZERO_IDENTITY: a distance-zero answer naming another node must be refused"
        );

        let mut state = state_with_request(own_id, vec![0], now);
        assert!(
            matches!(
                accept(&mut state, own_id, 1, vec![own.clone()], now),
                NodesOutcome::Accepted { ref records, completed: true, .. } if records.len() == 1
            ),
            "NODES_ZERO_IDENTITY: the sender's own record must be accepted at distance zero"
        );

        let mut state = state_with_request(own_id, vec![0], now);
        assert!(
            matches!(
                accept(&mut state, own_id, 1, vec![own.clone(), own], now),
                NodesOutcome::Rejected { .. }
            ),
            "NODES_ZERO_IDENTITY: at most one record may answer distance zero"
        );
    }

    #[test]
    fn nodes_require_requested_distance() {
        let now = Instant::now();
        let (record_id, record) = record(3);

        for distance in [1u32, 255, 256] {
            let sender = sender_at(record_id, distance);
            let mut state = state_with_request(sender, vec![distance], now);
            assert!(
                matches!(
                    accept(&mut state, sender, 1, vec![record.clone()], now),
                    NodesOutcome::Accepted { .. }
                ),
                "NODES_DISTANCE: a record at requested distance {distance} must be accepted"
            );
        }

        let sender = sender_at(record_id, 254);
        let mut state = state_with_request(sender, vec![255], now);
        assert!(
            matches!(
                accept(&mut state, sender, 1, vec![record.clone()], now),
                NodesOutcome::Rejected {
                    terminated: true,
                    ..
                }
            ),
            "NODES_DISTANCE: a record at an unrequested distance must be refused"
        );
        assert!(
            state.pending_findnodes.is_empty(),
            "NODES_DISTANCE: the violation ends the request"
        );

        // Mixed distances: the sender's own record and records at the others.
        let sender = sender_at(record_id, 255);
        let mut state = state_with_request(sender, vec![0, 255, 256], now);
        assert!(matches!(
            accept(&mut state, sender, 1, vec![record], now),
            NodesOutcome::Accepted { .. }
        ));
    }

    #[test]
    fn nodes_packet_budget() {
        let now = Instant::now();
        let records = far_records(6);
        let mut state = state_with_request(H256::zero(), vec![256], now);
        for (i, record) in records.iter().take(5).enumerate() {
            let outcome = accept(&mut state, H256::zero(), 100, vec![record.clone()], now);
            assert!(
                matches!(outcome, NodesOutcome::Accepted { completed, .. } if completed == (i == 4)),
                "NODES_PACKET_BUDGET: packet {i} of a claimed hundred must be accepted, the fifth completing the request"
            );
        }
        assert_eq!(
            accept(&mut state, H256::zero(), 100, vec![records[5].clone()], now),
            NodesOutcome::Unsolicited,
            "NODES_PACKET_BUDGET: no more than {MAX_NODES_RESPONSES} packets may be accepted for one request"
        );
    }

    #[test]
    fn nodes_record_budget() {
        let now = Instant::now();
        let records = far_records(17);
        let mut state = state_with_request(H256::zero(), vec![256], now);
        assert!(
            matches!(
                accept(&mut state, H256::zero(), 2, records[..10].to_vec(), now),
                NodesOutcome::Accepted {
                    completed: false,
                    ..
                }
            ),
            "NODES_RECORD_BUDGET: the first ten records fit the budget"
        );
        assert!(
            matches!(
                accept(&mut state, H256::zero(), 2, records[10..].to_vec(), now),
                NodesOutcome::Rejected {
                    terminated: true,
                    ..
                }
            ),
            "NODES_RECORD_BUDGET: a packet taking the answer past {MAX_FINDNODE_RECORDS} records must be refused whole"
        );
        assert!(state.pending_findnodes.is_empty());
    }

    #[test]
    fn nodes_totals_must_be_positive_and_consistent() {
        let now = Instant::now();
        let records = far_records(3);

        let mut state = state_with_request(H256::zero(), vec![256], now);
        assert!(matches!(
            accept(&mut state, H256::zero(), 0, vec![], now),
            NodesOutcome::Rejected {
                terminated: true,
                ..
            }
        ));
        assert!(
            state.pending_findnodes.is_empty(),
            "a zero total ends the request"
        );

        let mut state = state_with_request(H256::zero(), vec![256], now);
        assert!(matches!(
            accept(&mut state, H256::zero(), 2, vec![records[0].clone()], now),
            NodesOutcome::Accepted {
                completed: false,
                ..
            }
        ));
        assert!(
            matches!(
                accept(&mut state, H256::zero(), 3, vec![records[1].clone()], now),
                NodesOutcome::Rejected { .. }
            ),
            "a later packet may not change the total"
        );

        // A huge total is clamped before any conversion or allocation.
        let mut state = state_with_request(H256::zero(), vec![256], now);
        assert!(matches!(
            accept(
                &mut state,
                H256::zero(),
                u64::MAX,
                vec![records[2].clone()],
                now
            ),
            NodesOutcome::Accepted {
                completed: false,
                ..
            }
        ));
    }

    #[test]
    fn an_empty_answer_completes_and_duplicates_are_refused() {
        let now = Instant::now();
        let records = far_records(2);

        let mut state = state_with_request(H256::zero(), vec![256], now);
        assert!(matches!(
            accept(&mut state, H256::zero(), 1, vec![], now),
            NodesOutcome::Accepted {
                completed: true,
                ..
            }
        ));
        assert!(state.pending_findnodes.is_empty());

        let mut state = state_with_request(H256::zero(), vec![256], now);
        assert!(matches!(
            accept(&mut state, H256::zero(), 2, vec![records[0].clone()], now),
            NodesOutcome::Accepted { .. }
        ));
        assert!(
            matches!(
                accept(&mut state, H256::zero(), 2, vec![records[0].clone()], now),
                NodesOutcome::Rejected {
                    terminated: true,
                    ..
                }
            ),
            "a record repeated across packets must be refused"
        );
    }

    #[test]
    fn unrelated_or_expired_packets_leave_legitimate_requests_alone() {
        let now = Instant::now();
        let records = far_records(1);
        let mut state = state_with_request(H256::zero(), vec![256], now);

        let other_endpoint = DiscoveryEndpoint::new(std::net::Ipv4Addr::LOCALHOST.into(), 30304);
        let outcome = state.accept_nodes_packet(
            H256::zero(),
            other_endpoint,
            &Bytes::from_static(REQ),
            1,
            records.clone(),
            H256::repeat_byte(0xee),
            now,
        );
        assert_eq!(outcome, NodesOutcome::Unsolicited);
        assert_eq!(
            accept(&mut state, H256::repeat_byte(1), 1, records.clone(), now),
            NodesOutcome::Unsolicited
        );
        assert_eq!(
            state.pending_findnodes.len(),
            1,
            "the legitimate request survives"
        );

        let late = now + PENDING_FINDNODE_TIMEOUT;
        assert!(matches!(
            accept(&mut state, H256::zero(), 1, records, late),
            NodesOutcome::Rejected {
                terminated: true,
                ..
            }
        ));
        assert!(state.pending_findnodes.is_empty());
    }

    #[test]
    fn a_forged_record_ends_the_request_and_the_local_node_is_never_learned() {
        let now = Instant::now();
        let (record_id, good) = record(40);
        let sender = sender_at(record_id, 256);
        let forged = NodeRecord::new(good.signature, good.seq + 1, good.pairs().clone());
        let mut state = state_with_request(sender, vec![256], now);
        assert!(matches!(
            accept(&mut state, sender, 1, vec![forged], now),
            NodesOutcome::Rejected {
                terminated: true,
                ..
            }
        ));

        let mut state = state_with_request(sender, vec![256], now);
        let outcome = state.accept_nodes_packet(
            sender,
            endpoint(),
            &Bytes::from_static(REQ),
            1,
            vec![good],
            record_id,
            now,
        );
        assert!(
            matches!(outcome, NodesOutcome::Accepted { ref records, .. } if records.is_empty())
        );
    }

    #[test]
    fn findnode_registrations_are_bounded_and_never_overwritten() {
        let now = Instant::now();
        let mut state = state_with_request(H256::zero(), vec![256], now);
        assert!(!state.register_findnode(
            H256::zero(),
            endpoint(),
            Bytes::from_static(REQ),
            vec![1],
            None,
            now
        ));
        assert_eq!(
            state
                .pending_findnodes
                .get(&(H256::zero(), Bytes::from_static(REQ)))
                .unwrap()
                .distances,
            vec![256]
        );
        for i in 1..MAX_PENDING_FINDNODES {
            let req = Bytes::from(u64::try_from(i).unwrap().to_be_bytes().to_vec());
            assert!(state.register_findnode(H256::zero(), endpoint(), req, vec![256], None, now));
        }
        assert!(!state.has_findnode_capacity());
        assert!(!state.register_findnode(
            H256::repeat_byte(1),
            endpoint(),
            Bytes::from_static(REQ),
            vec![256],
            None,
            now
        ));
    }

    #[test]
    fn sessions_are_bound_to_their_endpoint_and_expire_when_idle() {
        let now = Instant::now();
        let mut state = Discv5State::default();
        let keys = Session {
            outbound_key: [1; 16],
            inbound_key: [2; 16],
        };
        state.insert_session(H256::zero(), endpoint(), keys.clone(), now);
        let held = |state: &Discv5State, at| state.peek_session(H256::zero(), endpoint(), at);
        assert_eq!(held(&state, now), Some(keys.clone()));
        let other_port = DiscoveryEndpoint::new(std::net::Ipv4Addr::LOCALHOST.into(), 30304);
        assert_eq!(state.peek_session(H256::zero(), other_port, now), None);

        // Looking a session up never extends it; authenticated use does.
        let almost = now + SESSION_TTL - Duration::from_secs(1);
        assert_eq!(held(&state, almost), Some(keys.clone()));
        assert_eq!(held(&state, now + SESSION_TTL), None);
        state.touch_session(H256::zero(), endpoint(), almost);
        assert_eq!(held(&state, now + SESSION_TTL), Some(keys));
        assert_eq!(held(&state, almost + SESSION_TTL), None);
    }

    #[test]
    fn only_authenticated_use_keeps_a_session_from_eviction() {
        let now = Instant::now();
        let mut state = Discv5State::default();
        let keys = Session {
            outbound_key: [1; 16],
            inbound_key: [2; 16],
        };
        let id = |i: usize| H256::from_low_u64_be(u64::try_from(i).unwrap());
        for i in 0..MAX_SESSIONS {
            state.insert_session(id(i), endpoint(), keys.clone(), now);
        }
        assert!(state.peek_session(id(0), endpoint(), now).is_some());
        state.touch_session(id(1), endpoint(), now);
        state.insert_session(id(MAX_SESSIONS), endpoint(), keys.clone(), now);
        state.insert_session(id(MAX_SESSIONS + 1), endpoint(), keys, now);
        assert!(
            state.peek_session(id(0), endpoint(), now).is_none(),
            "a looked-up session is still the first to go"
        );
        assert!(state.peek_session(id(1), endpoint(), now).is_some());
    }

    #[test]
    fn staged_keys_become_the_session_only_when_a_packet_authenticates_under_them() {
        use crate::discv5::messages::{PacketTrait as _, PingMessage};
        let now = Instant::now();
        let mut state = Discv5State::default();
        let id = H256::repeat_byte(5);
        let working = Session {
            outbound_key: [1; 16],
            inbound_key: [2; 16],
        };
        let staged = Session {
            outbound_key: [3; 16],
            inbound_key: [4; 16],
        };
        let packet = |key: &[u8; 16]| {
            let message = Message::Ping(PingMessage::new(Bytes::from_static(b"p"), 1));
            Ordinary {
                src_id: id,
                message,
            }
            .encode(&[9; 12], [8; 16], key)
            .unwrap()
        };
        state.insert_session(id, endpoint(), working.clone(), now);
        state.stage_session(id, endpoint(), staged.clone(), now);
        assert_eq!(
            state.outbound_session(id, endpoint(), now),
            Some(working.clone()),
            "a peer that never got the handshake still uses the working keys"
        );

        // Under neither: nothing changes. Under the working keys: still the working ones.
        assert!(
            state
                .authenticate(&packet(&[7; 16]), id, endpoint(), now)
                .is_none()
        );
        let (_, used) = state
            .authenticate(&packet(&[2; 16]), id, endpoint(), now)
            .unwrap();
        assert_eq!(used, working);
        assert_eq!(
            state.peek_session(id, endpoint(), now),
            Some(working.clone())
        );

        // A late answer under the staged keys is no answer.
        let late = now + HANDSHAKE_TIMEOUT + Duration::from_millis(1);
        assert!(
            state
                .authenticate(&packet(&[4; 16]), id, endpoint(), late)
                .is_none()
        );
        assert_eq!(state.outbound_session(id, endpoint(), late), Some(working));

        // In time, it makes them the session.
        let (_, used) = state
            .authenticate(&packet(&[4; 16]), id, endpoint(), now)
            .unwrap();
        assert_eq!(used, staged);
        assert_eq!(state.peek_session(id, endpoint(), now), Some(staged));
        assert!(state.staged_sessions.is_empty());
    }

    #[test]
    fn staged_keys_carry_traffic_only_without_a_session_and_never_outlive_a_newer_one() {
        let now = Instant::now();
        let mut state = Discv5State::default();
        let id = H256::repeat_byte(6);
        let keys = |byte: u8| Session {
            outbound_key: [byte; 16],
            inbound_key: [byte.saturating_add(1); 16],
        };
        let late = now + HANDSHAKE_TIMEOUT + Duration::from_millis(1);
        let elsewhere = DiscoveryEndpoint::new(std::net::Ipv4Addr::LOCALHOST.into(), 30304);
        state.stage_session(id, endpoint(), keys(1), now);
        state.stage_session(id, elsewhere, keys(3), now);
        assert_eq!(
            state.outbound_session(id, endpoint(), now),
            Some(keys(1)),
            "there is no working session to keep"
        );
        assert_eq!(state.outbound_session(id, endpoint(), late), None);

        // The peer opens a session itself: the keys it never answered under are gone.
        state.insert_session(id, endpoint(), keys(5), now);
        assert_eq!(state.outbound_session(id, endpoint(), now), Some(keys(5)));
        assert!(!state.staged_sessions.contains(&(id, endpoint())));
        assert!(
            state.staged_sessions.contains(&(id, elsewhere)),
            "another socket has its own handshake"
        );
        let expired = now + SESSION_TTL;
        assert_eq!(state.outbound_session(id, endpoint(), expired), None);
    }

    #[test]
    fn a_challenge_is_answered_once_and_in_time() {
        let now = Instant::now();
        let mut state = Discv5State::default();
        let key = (H256::zero(), endpoint());
        let challenge = PendingChallenge {
            nonce: [1; 12],
            challenge_data: vec![7],
            created_at: now,
            raw: vec![],
        };
        state.pending_challenges.put(key, challenge.clone());
        assert!(
            state
                .take_challenge(key.0, key.1, now + HANDSHAKE_TIMEOUT)
                .is_some()
        );
        assert!(state.take_challenge(key.0, key.1, now).is_none(), "used");

        state.pending_challenges.put(key, challenge);
        let late = now + HANDSHAKE_TIMEOUT + Duration::from_millis(1);
        assert!(
            state.take_challenge(key.0, key.1, late).is_none(),
            "a late handshake must be refused before any cleanup runs"
        );
    }

    #[test]
    fn a_challenged_message_is_delivered_once_in_time_and_only_if_still_wanted() {
        let now = Instant::now();
        let (_, record) = record(50);
        let node = Node::from_enr(&record).unwrap();
        let mut state = state_with_request(node.node_id(), vec![256], now);
        let find_node = Message::FindNode(crate::discv5::messages::FindNodeMessage {
            req_id: Bytes::from_static(REQ),
            distances: vec![256],
        });
        let nonce = [4u8; 12];
        let send = |state: &mut Discv5State| {
            let sent = (node.clone(), find_node.clone(), now);
            state.pending_by_nonce.insert(nonce, sent);
        };

        send(&mut state);
        let elsewhere = DiscoveryEndpoint::new(std::net::Ipv4Addr::LOCALHOST.into(), 30304);
        assert!(
            state
                .take_challenged_message(&nonce, elsewhere, now)
                .is_none()
        );
        let in_time = now + HANDSHAKE_TIMEOUT;
        assert!(
            state
                .take_challenged_message(&nonce, endpoint(), in_time)
                .is_some(),
            "a challenge from another endpoint leaves the message in place"
        );
        assert!(
            state
                .take_challenged_message(&nonce, endpoint(), now)
                .is_none()
        );

        send(&mut state);
        let late = in_time + Duration::from_millis(1);
        assert!(
            state
                .take_challenged_message(&nonce, endpoint(), late)
                .is_none(),
            "a late challenge must be refused before any cleanup runs"
        );

        send(&mut state);
        state.pending_findnodes.clear();
        assert!(
            state
                .take_challenged_message(&nonce, endpoint(), now)
                .is_none(),
            "a completed FINDNODE must not be sent again"
        );
    }
}
