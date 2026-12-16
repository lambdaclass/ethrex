use crate::{
    discovery::{
        MAX_FINDNODE_RECORDS,
        address::DiscoveryEndpoint,
        admission::VerifiedCandidate,
        lookup::{IterativeLookup, LookupId},
    },
    discv4::messages::{Message, Packet},
    types::Node,
    utils::node_id,
};
use bytes::BytesMut;
use ethrex_common::{H256, H512};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

pub const EXPIRATION_SECONDS: u64 = 20;
/// How long a PING waits for its PONG.
pub const PING_RESPONSE_TIMEOUT: Duration = Duration::from_secs(EXPIRATION_SECONDS);
/// How long a FindNode waits for its Neighbors. Also the cooldown, counted from the
/// request, during which a node that already answered in full receives no new FindNode.
/// Neighbors names no request, so the cooldown only keeps packets that arrive before that
/// deadline from being credited to a later request; one delayed past it still could be.
pub const PENDING_FINDNODE_TIMEOUT: Duration = Duration::from_secs(EXPIRATION_SECONDS);
/// Most Neighbors packets accepted for one FindNode.
pub const MAX_NEIGHBORS_RESPONSES: usize = 2;
/// Most FindNode requests outstanding at once.
pub const MAX_PENDING_FINDNODES: usize = 1024;

/// A FindNode we sent and what its Neighbors answer has used so far.
///
/// Neighbors carries neither a request id nor a packet count, so only one FindNode
/// per node is ever outstanding, and the entry outlives an early completion until
/// the original deadline.
#[derive(Debug, Clone)]
pub struct PendingNeighbors {
    pub endpoint: DiscoveryEndpoint,
    pub created_at: Instant,
    pub received_packets: usize,
    pub received_records: usize,
    pub seen: FxHashSet<H256>,
    pub owner: LookupId,
    /// Whether the answer is complete (or refused) and the entry is only cooling down.
    pub completed: bool,
}

/// What a Neighbors packet did to the FindNode it claims to answer.
#[derive(Debug, Clone)]
pub enum NeighborsOutcome {
    /// It answers no live request from that node and socket.
    Unsolicited,
    /// It answered a live request but was refused whole; the request ended.
    Rejected { owner: LookupId },
    /// Its usable, distinct entries. `completed` tells whether the request ended.
    Accepted {
        candidates: Vec<VerifiedCandidate>,
        owner: LookupId,
        completed: bool,
    },
}

/// Discv4-specific state held within the unified DiscoveryServer.
#[derive(Debug, Default)]
pub struct Discv4State {
    /// Outstanding and cooling-down FindNode requests, one per node.
    /// Used to reject unsolicited Neighbors responses.
    pub pending_find_node: FxHashMap<H256, PendingNeighbors>,
    /// Currently active iterative lookups, each with its cached signed FindNode message.
    pub active_lookups: Vec<(IterativeLookup, BytesMut)>,
    next_lookup_id: u64,
}

impl Discv4State {
    /// A fresh identifier for a new iterative lookup.
    pub fn next_lookup_id(&mut self) -> LookupId {
        self.next_lookup_id = self.next_lookup_id.wrapping_add(1);
        LookupId(self.next_lookup_id)
    }

    /// Whether a FindNode may be sent to `node_id` now: none is outstanding or
    /// cooling down for it, and the table has room.
    pub fn can_send_find_node(&self, node_id: &H256) -> bool {
        !self.pending_find_node.contains_key(node_id)
            && self.pending_find_node.len() < MAX_PENDING_FINDNODES
    }

    /// Registers a FindNode just sent to `node_id` at `endpoint` for lookup `owner`.
    /// An existing entry is never overwritten.
    pub fn register_find_node(
        &mut self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
        owner: LookupId,
        now: Instant,
    ) -> bool {
        if !self.can_send_find_node(&node_id) {
            return false;
        }
        self.pending_find_node.insert(
            node_id,
            PendingNeighbors {
                endpoint,
                created_at: now,
                received_packets: 0,
                received_records: 0,
                seen: FxHashSet::default(),
                owner,
                completed: false,
            },
        );
        true
    }

    /// Applies one Neighbors packet from `sender_id` at `from` to the FindNode it
    /// answers.
    ///
    /// The packet must come from the node and socket the request went to, within
    /// [`PENDING_FINDNODE_TIMEOUT`]. At most [`MAX_NEIGHBORS_RESPONSES`] packets and
    /// [`MAX_FINDNODE_RECORDS`] raw entries are accepted; a packet exceeding either
    /// budget is refused whole and ends the request. Entries repeating an earlier
    /// node, naming the local node, or carrying an unusable key or port are dropped.
    pub fn accept_neighbors_packet(
        &mut self,
        sender_id: H256,
        from: DiscoveryEndpoint,
        nodes: Vec<Node>,
        local_node_id: H256,
        now: Instant,
    ) -> NeighborsOutcome {
        let Some(pending) = self.pending_find_node.get_mut(&sender_id) else {
            return NeighborsOutcome::Unsolicited;
        };
        if pending.endpoint != from
            || pending.completed
            || now.saturating_duration_since(pending.created_at) >= PENDING_FINDNODE_TIMEOUT
        {
            return NeighborsOutcome::Unsolicited;
        }
        let owner = pending.owner;
        let received_packets = pending.received_packets.saturating_add(1);
        let received_records = pending.received_records.saturating_add(nodes.len());
        if received_packets > MAX_NEIGHBORS_RESPONSES || received_records > MAX_FINDNODE_RECORDS {
            pending.completed = true;
            return NeighborsOutcome::Rejected { owner };
        }
        pending.received_packets = received_packets;
        pending.received_records = received_records;

        let mut candidates = Vec::with_capacity(nodes.len());
        for node in nodes {
            let node_id = node.node_id();
            if node_id == local_node_id || node.udp_port == 0 || !pending.seen.insert(node_id) {
                continue;
            }
            if let Some(candidate) = VerifiedCandidate::from_node(node) {
                candidates.push(candidate);
            }
        }
        let completed =
            received_packets >= MAX_NEIGHBORS_RESPONSES || received_records >= MAX_FINDNODE_RECORDS;
        pending.completed = completed;
        NeighborsOutcome::Accepted {
            candidates,
            owner,
            completed,
        }
    }

    /// Drops requests past their deadline and returns the lookups whose queries
    /// timed out without completing, one entry per query.
    pub fn expire_find_nodes(&mut self, now: Instant) -> Vec<LookupId> {
        let mut timed_out = Vec::new();
        self.pending_find_node.retain(|_, pending| {
            let live = now.saturating_duration_since(pending.created_at) < PENDING_FINDNODE_TIMEOUT;
            if !live && !pending.completed {
                timed_out.push(pending.owner);
            }
            live
        });
        timed_out
    }
}

#[derive(Debug, Clone)]
pub struct Discv4Message {
    pub(crate) from: SocketAddr,
    pub(crate) message: Message,
    pub(crate) hash: H256,
    pub(crate) sender_public_key: H512,
}

impl Discv4Message {
    pub fn from(packet: Packet, from: SocketAddr) -> Self {
        Self {
            from,
            message: packet.get_message().clone(),
            hash: packet.get_hash(),
            sender_public_key: packet.get_public_key(),
        }
    }

    pub fn get_node_id(&self) -> H256 {
        node_id(&self.sender_public_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(seed: u64, ip: &str) -> Node {
        let mut secret = [0u8; 32];
        secret[24..].copy_from_slice(&seed.saturating_add(1).to_be_bytes());
        let signer = secp256k1::SecretKey::from_slice(&secret).unwrap();
        Node::new(
            ip.parse().unwrap(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        )
    }

    fn endpoint() -> DiscoveryEndpoint {
        DiscoveryEndpoint::new("8.8.8.8".parse().unwrap(), 30303)
    }

    const LOCAL: H256 = H256::repeat_byte(0xee);
    const OWNER: LookupId = LookupId(3);

    fn state_with_request(now: Instant) -> Discv4State {
        let mut state = Discv4State::default();
        assert!(state.register_find_node(H256::zero(), endpoint(), OWNER, now));
        state
    }

    #[test]
    fn neighbors_packet_budget() {
        let now = Instant::now();
        let mut state = state_with_request(now);
        for (i, seed) in [1u64, 2].iter().enumerate() {
            let outcome = state.accept_neighbors_packet(
                H256::zero(),
                endpoint(),
                vec![node(*seed, "1.1.1.1")],
                LOCAL,
                now,
            );
            assert!(
                matches!(outcome, NeighborsOutcome::Accepted { completed, .. } if completed == (i == 1)),
                "V4_NEIGHBORS_BUDGET: packet {i} must be accepted, the second completing the request"
            );
        }
        assert!(
            matches!(
                state.accept_neighbors_packet(
                    H256::zero(),
                    endpoint(),
                    vec![node(3, "1.1.1.1")],
                    LOCAL,
                    now
                ),
                NeighborsOutcome::Unsolicited
            ),
            "V4_NEIGHBORS_BUDGET: no more than {MAX_NEIGHBORS_RESPONSES} Neighbors packets may be accepted for one FindNode"
        );
    }

    #[test]
    fn neighbors_record_budget_is_atomic() {
        let now = Instant::now();
        let mut state = state_with_request(now);
        let first: Vec<Node> = (0..10).map(|i| node(i, "1.1.1.1")).collect();
        let second: Vec<Node> = (10..17).map(|i| node(i, "1.1.1.1")).collect();
        assert!(matches!(
            state.accept_neighbors_packet(H256::zero(), endpoint(), first, LOCAL, now),
            NeighborsOutcome::Accepted { ref candidates, completed: false, .. } if candidates.len() == 10
        ));
        assert!(matches!(
            state.accept_neighbors_packet(H256::zero(), endpoint(), second, LOCAL, now),
            NeighborsOutcome::Rejected { owner: OWNER }
        ));
    }

    #[test]
    fn neighbors_must_come_from_the_queried_socket_in_time() {
        let now = Instant::now();
        let mut state = state_with_request(now);
        let wrong = DiscoveryEndpoint::new("8.8.8.8".parse().unwrap(), 30304);
        assert!(matches!(
            state.accept_neighbors_packet(
                H256::zero(),
                wrong,
                vec![node(1, "1.1.1.1")],
                LOCAL,
                now
            ),
            NeighborsOutcome::Unsolicited
        ));
        assert!(matches!(
            state.accept_neighbors_packet(
                H256::repeat_byte(1),
                endpoint(),
                vec![node(1, "1.1.1.1")],
                LOCAL,
                now
            ),
            NeighborsOutcome::Unsolicited
        ));
        let late = now + PENDING_FINDNODE_TIMEOUT;
        assert!(matches!(
            state.accept_neighbors_packet(
                H256::zero(),
                endpoint(),
                vec![node(1, "1.1.1.1")],
                LOCAL,
                late
            ),
            NeighborsOutcome::Unsolicited
        ));
        assert_eq!(
            state.expire_find_nodes(late),
            vec![OWNER],
            "an unanswered query times out once"
        );
        assert!(state.expire_find_nodes(late).is_empty());
    }

    #[test]
    fn neighbors_drop_duplicates_self_entries_and_unusable_entries() {
        let now = Instant::now();
        let mut state = state_with_request(now);
        let repeated = node(1, "1.1.1.1");
        let mut zero_port = node(2, "1.1.1.1");
        zero_port.udp_port = 0;
        let bad_key = Node::new(
            "1.1.1.1".parse().unwrap(),
            30303,
            30303,
            H512::repeat_byte(0xff),
        );
        let mut myself = node(4, "1.1.1.1");
        let local = myself.node_id();
        myself.udp_port = 30303;
        let outcome = state.accept_neighbors_packet(
            H256::zero(),
            endpoint(),
            vec![repeated.clone(), repeated, zero_port, bad_key, myself],
            local,
            now,
        );
        assert!(
            matches!(outcome, NeighborsOutcome::Accepted { ref candidates, .. } if candidates.len() == 1)
        );
    }

    #[test]
    fn one_find_node_per_node_and_a_cooldown_after_completion() {
        let now = Instant::now();
        let mut state = state_with_request(now);
        assert!(!state.can_send_find_node(&H256::zero()));
        assert!(!state.register_find_node(H256::zero(), endpoint(), LookupId(9), now));
        for seed in [1u64, 2] {
            state.accept_neighbors_packet(
                H256::zero(),
                endpoint(),
                vec![node(seed, "1.1.1.1")],
                LOCAL,
                now,
            );
        }
        assert!(
            !state.can_send_find_node(&H256::zero()),
            "a completed request cools down until its deadline"
        );
        let deadline = now + PENDING_FINDNODE_TIMEOUT;
        assert!(
            state.expire_find_nodes(deadline).is_empty(),
            "a completed query was already accounted"
        );
        assert!(state.can_send_find_node(&H256::zero()));
    }
}
