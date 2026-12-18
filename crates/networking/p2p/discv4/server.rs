use crate::{
    discovery::lookup::IterativeLookup,
    discv4::messages::{Message, Packet},
    peer_table::xor_distance,
    types::Node,
    utils::node_id,
};
use bytes::BytesMut;
use ethrex_common::{H256, H512};
use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

pub const EXPIRATION_SECONDS: u64 = 20;

/// Discv4-specific state held within the unified DiscoveryServer.
/// Maximum bonded peer timestamps cached locally inside [`Discv4State`].
pub const MAX_BONDED_V4_CACHE: usize = 8_192;
/// Maximum age of an unanswered discv4 Ping before it expires and may be retried.
pub const DISCV4_PING_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub struct Discv4State {
    /// Tracks pending FindNode requests by node_id -> sent_at.
    /// Used to reject unsolicited Neighbors responses.
    pub pending_find_node: HashMap<H256, Instant>,
    /// Tracks pending outgoing discv4 Pings by `node_id -> (ping_hash, node, sent_at)`.
    /// Used both to authenticate Pong hashes before bonding and to throttle repeat Pings.
    pub pending_pings: HashMap<H256, (H256, Node, Instant)>,
    /// Bounded cache of peers that have completed a verified discv4 Ping/Pong bond with us
    /// (`node_id -> (node, last_pong_at)`). Strictly populated only when a Pong echoes the
    /// exact hash of an outstanding discv4 Ping from the expected IP.
    pub bonded_peers: HashMap<H256, (Node, Instant)>,
    /// Currently active iterative lookups, each with its cached signed FindNode message.
    pub active_lookups: Vec<(IterativeLookup, BytesMut)>,
}

impl Discv4State {
    pub fn record_ping_sent(&mut self, node: Node, ping_hash: H256, now: Instant) {
        let id = node.node_id();
        if self.pending_pings.len() >= MAX_BONDED_V4_CACHE && !self.pending_pings.contains_key(&id)
        {
            self.pending_pings.retain(|_, (_, _, sent_at)| {
                now.saturating_duration_since(*sent_at) < DISCV4_PING_TTL
            });
            if self.pending_pings.len() >= MAX_BONDED_V4_CACHE
                && let Some(oldest_id) = self
                    .pending_pings
                    .iter()
                    .min_by_key(|(_, (_, _, sent_at))| *sent_at)
                    .map(|(k, _)| *k)
            {
                self.pending_pings.remove(&oldest_id);
            }
        }
        self.pending_pings.insert(id, (ping_hash, node, now));
    }

    pub fn has_recent_ping(&self, node_id: &H256, cooldown: Duration) -> bool {
        self.pending_pings
            .get(node_id)
            .is_some_and(|(_, _, sent_at)| sent_at.elapsed() < cooldown)
    }

    /// Confirms a Pong against our pending discv4 Ping for `node_id` (matching exact `ping_hash`,
    /// source IP + UDP port, and `< DISCV4_PING_TTL`) and records the verified discv4 bond
    /// timestamp.
    pub fn confirm_pong(
        &mut self,
        node_id: H256,
        ping_hash: H256,
        from: SocketAddr,
        now: Instant,
    ) -> bool {
        let matched =
            self.pending_pings
                .get(&node_id)
                .is_some_and(|(expected_hash, node, sent_at)| {
                    *expected_hash == ping_hash
                        && node.ip.to_canonical() == from.ip().to_canonical()
                        && node.udp_port == from.port()
                        && now.saturating_duration_since(*sent_at) < DISCV4_PING_TTL
                });
        if !matched {
            return false;
        }
        if let Some((_, node, _)) = self.pending_pings.remove(&node_id) {
            self.mark_bonded(node_id, node, now);
            return true;
        }
        false
    }

    pub fn mark_bonded(&mut self, node_id: H256, node: Node, now: Instant) {
        if self.bonded_peers.len() >= MAX_BONDED_V4_CACHE
            && !self.bonded_peers.contains_key(&node_id)
        {
            let bond_ttl = Duration::from_secs(12 * 60 * 60);
            self.bonded_peers
                .retain(|_, (_, ts)| now.saturating_duration_since(*ts) < bond_ttl);
            if self.bonded_peers.len() >= MAX_BONDED_V4_CACHE
                && let Some(oldest_id) = self
                    .bonded_peers
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(k, _)| *k)
            {
                self.bonded_peers.remove(&oldest_id);
            }
        }
        self.bonded_peers.insert(node_id, (node, now));
    }

    /// Returns up to `count.min(64)` currently-bonded discv4 peers closest to `target` by XOR
    /// distance without refreshing their bond timestamps.
    #[allow(clippy::indexing_slicing)]
    pub fn closest_bonded(
        &self,
        target: H256,
        count: usize,
        max_age: Duration,
    ) -> Vec<(H256, Node)> {
        let cap = count.min(64);
        if cap == 0 {
            return Vec::new();
        }
        let mut best: Vec<(H256, Node, H256)> = Vec::with_capacity(cap);
        for (id, (node, ts)) in &self.bonded_peers {
            if ts.elapsed() >= max_age {
                continue;
            }
            let dist = xor_distance(&target, id);
            if best.len() < cap {
                best.push((*id, node.clone(), dist));
            } else if let Some((farthest_idx, _)) =
                best.iter().enumerate().max_by_key(|(_, (_, _, d))| *d)
                && dist < best[farthest_idx].2
            {
                best[farthest_idx] = (*id, node.clone(), dist);
            }
        }
        best.sort_by_key(|a| a.2);
        best.into_iter().map(|(id, node, _)| (id, node)).collect()
    }

    pub fn prune_expired(
        &mut self,
        find_node_ttl: Duration,
        ping_ttl: Duration,
        bond_ttl: Duration,
    ) {
        self.pending_find_node
            .retain(|_, sent_at| sent_at.elapsed() < find_node_ttl);
        self.pending_pings
            .retain(|_, (_, _, sent_at)| sent_at.elapsed() < ping_ttl);
        self.bonded_peers
            .retain(|_, (_, bonded_at)| bonded_at.elapsed() < bond_ttl);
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
    use std::net::{IpAddr, Ipv4Addr};

    fn test_node(seed: u8, ip: Ipv4Addr) -> Node {
        let pk = H512::from_low_u64_be(u64::from(seed) + 1);
        Node::new(IpAddr::V4(ip), 30303, 30303, pk)
    }

    #[test]
    fn confirm_pong_verifies_hash_ip_and_ttl_and_closest_bonded_does_not_refresh_ttl() {
        let mut state = Discv4State::default();
        let ip = Ipv4Addr::new(10, 9, 0, 1);
        let node = test_node(1, ip);
        let id = node.node_id();
        let ping_hash = H256::repeat_byte(0xaa);
        let now = Instant::now();

        let from = SocketAddr::new(IpAddr::V4(ip), 30303);

        // Unsolicited Pong before any Ping must be rejected.
        assert!(!state.confirm_pong(id, ping_hash, from, now));
        assert!(state.bonded_peers.is_empty());

        state.record_ping_sent(node, ping_hash, now);
        assert!(state.has_recent_ping(&id, DISCV4_PING_TTL));

        // Wrong ping hash must be rejected.
        assert!(!state.confirm_pong(id, H256::repeat_byte(0xbb), from, now));
        // Wrong source IP must be rejected.
        assert!(!state.confirm_pong(
            id,
            ping_hash,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 9, 0, 2)), 30303),
            now
        ));
        // Wrong source UDP port must be rejected.
        assert!(!state.confirm_pong(id, ping_hash, SocketAddr::new(IpAddr::V4(ip), 30304), now));
        assert!(state.bonded_peers.is_empty());

        // Matching hash + IP + UDP port bonds the peer and removes the pending ping.
        assert!(state.confirm_pong(id, ping_hash, from, now));
        assert!(!state.pending_pings.contains_key(&id));
        assert_eq!(state.bonded_peers.len(), 1);
        let bonded_ts = state.bonded_peers.get(&id).unwrap().1;

        // `closest_bonded` returns the peer when within max_age, WITHOUT mutating timestamp,
        // and excludes it when max_age is zero.
        let seeds = state.closest_bonded(H256::zero(), 16, Duration::from_secs(3600));
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].0, id);
        assert_eq!(state.bonded_peers.get(&id).unwrap().1, bonded_ts);
        assert!(
            state
                .closest_bonded(H256::zero(), 16, Duration::ZERO)
                .is_empty()
        );
    }
}
