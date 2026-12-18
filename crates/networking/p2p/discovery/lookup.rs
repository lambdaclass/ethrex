use crate::peer_table::xor_distance;
use crate::types::Node;
use ethrex_common::H256;
use rustc_hash::FxHashSet;
use std::time::{Duration, Instant};

/// Number of concurrent queries per iteration round.
pub const LOOKUP_ALPHA: usize = 3;
/// Maximum entries in the result set (Kademlia k parameter).
pub const LOOKUP_BUCKET_SIZE: usize = 16;
/// Maximum duration before a lookup is considered timed out.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
/// Hard cardinality bound on `IterativeLookup::seen` so adversarial floods across concurrent
/// lookups cannot grow per-walk memory unboundedly.
pub const MAX_LOOKUP_SEEN: usize = 512;
/// How long a lookup waits for an unbonded candidate to reply to a bonding Ping before marking it
/// timed out so unresponsive peers do not stall convergence.
pub const BOND_PING_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Batch of `(node_id, node)` targets returned by an iterative lookup step.
pub type LookupBatch = Vec<(H256, Node)>;

/// A single entry in the iterative lookup result set.
#[derive(Debug, Clone)]
pub struct LookupEntry {
    pub node_id: H256,
    pub node: Node,
    pub distance: H256,
    pub queried: bool,
    pub bond_ping_sent_at: Option<Instant>,
}

/// Iterative convergence lookup (geth-style).
///
/// Generates a random target, seeds with closest known nodes, queries alpha=3
/// closest not-yet-asked nodes, feeds responses back, and iterates until
/// convergence (no more unqueried entries closer than what we have, or timeout).
#[derive(Debug)]
pub struct IterativeLookup {
    pub target: H256,
    result: Vec<LookupEntry>,
    seen: FxHashSet<H256>,
    in_flight_peers: FxHashSet<H256>,
    queries_in_flight: usize,
    started_at: Instant,
}

impl IterativeLookup {
    /// Create a new iterative lookup seeded with the given nodes.
    pub fn new(target: H256, seed_nodes: Vec<(H256, Node)>) -> Self {
        let mut seen = FxHashSet::default();
        let mut result: Vec<LookupEntry> = Vec::with_capacity(LOOKUP_BUCKET_SIZE);

        for (node_id, node) in seed_nodes {
            if seen.len() >= MAX_LOOKUP_SEEN {
                break;
            }
            if seen.insert(node_id) {
                let distance = xor_distance(&target, &node_id);
                result.push(LookupEntry {
                    node_id,
                    node,
                    distance,
                    queried: false,
                    bond_ping_sent_at: None,
                });
            }
        }

        // Sort by distance (ascending) and truncate to bucket size
        result.sort_by_key(|a| a.distance);
        result.truncate(LOOKUP_BUCKET_SIZE);

        Self {
            target,
            result,
            seen,
            in_flight_peers: FxHashSet::default(),
            queries_in_flight: 0,
            started_at: Instant::now(),
        }
    }

    /// Returns up to `count` closest unqueried entries, marks them as queried,
    /// and increments the in-flight counter.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn next_to_query(&mut self, count: usize) -> Vec<(H256, Node)> {
        let mut out = Vec::with_capacity(count);
        for entry in &mut self.result {
            if out.len() >= count {
                break;
            }
            if !entry.queried {
                entry.queried = true;
                if self.in_flight_peers.insert(entry.node_id) {
                    self.queries_in_flight += 1;
                }
                out.push((entry.node_id, entry.node.clone()));
            }
        }
        out
    }

    /// Bond-aware discv4 query selection:
    /// - Already-bonded unqueried entries (including ones that just bonded after an earlier Ping)
    ///   are marked `queried = true` and returned in the first Vec for `FindNode`.
    /// - Unbonded entries that have not yet been pinged in this walk are marked with
    ///   `bond_ping_sent_at = Some(now)` (NOT `queried`) and returned in the second Vec for a
    ///   single bonding `Ping`, so once their Pong arrives they are still eligible for `FindNode`.
    /// - Unbonded entries whose bonding Ping went unanswered for `BOND_PING_WAIT_TIMEOUT` are
    ///   marked `queried = true` so unresponsive peers never stall lookup convergence.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn next_to_query_with_bond<F>(
        &mut self,
        count: usize,
        is_bonded: F,
    ) -> (LookupBatch, LookupBatch)
    where
        F: Fn(&H256, &Node) -> bool,
    {
        let now = Instant::now();
        let mut bonded_out = Vec::with_capacity(count);
        let mut ping_out = Vec::with_capacity(count);

        for entry in &mut self.result {
            if entry.queried {
                continue;
            }
            if is_bonded(&entry.node_id, &entry.node) {
                if bonded_out.len() < count {
                    entry.queried = true;
                    if self.in_flight_peers.insert(entry.node_id) {
                        self.queries_in_flight += 1;
                    }
                    bonded_out.push((entry.node_id, entry.node.clone()));
                }
            } else if let Some(sent_at) = entry.bond_ping_sent_at {
                if now.saturating_duration_since(sent_at) >= BOND_PING_WAIT_TIMEOUT {
                    entry.queried = true;
                }
            } else if ping_out.len() < count {
                entry.bond_ping_sent_at = Some(now);
                ping_out.push((entry.node_id, entry.node.clone()));
            }
        }
        (bonded_out, ping_out)
    }

    /// Feed response nodes into the lookup. Inserts new nodes if they are
    /// closer than the farthest entry (or the result set is not full yet).
    /// Rejects non-improving nodes before mutating `seen` and caps `seen` at [`MAX_LOOKUP_SEEN`].
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn feed_results(&mut self, nodes: Vec<(H256, Node)>) {
        for (node_id, node) in nodes {
            if self.seen.contains(&node_id) {
                continue;
            }
            let distance = xor_distance(&self.target, &node_id);

            let improves = self.result.len() < LOOKUP_BUCKET_SIZE
                || self
                    .result
                    .last()
                    .is_some_and(|farthest| distance < farthest.distance);
            if !improves || self.seen.len() >= MAX_LOOKUP_SEEN {
                continue;
            }
            self.seen.insert(node_id);

            let new_entry = LookupEntry {
                node_id,
                node,
                distance,
                queried: false,
                bond_ping_sent_at: None,
            };
            if self.result.len() < LOOKUP_BUCKET_SIZE {
                self.result.push(new_entry);
            } else {
                // Replace the farthest entry
                let last_idx = self.result.len() - 1;
                self.result[last_idx] = new_entry;
            }

            // Re-sort after insertion
            self.result.sort_by_key(|a| a.distance);
        }
    }

    /// Record that a response was received from `sender_id` (decrements in-flight counter only if
    /// this lookup actually queried `sender_id`).
    pub fn record_response_from(&mut self, sender_id: &H256) -> bool {
        if self.in_flight_peers.remove(sender_id) {
            self.queries_in_flight = self.queries_in_flight.saturating_sub(1);
            true
        } else {
            false
        }
    }

    /// Record that a query to `node_id` failed/timed out.
    pub fn record_timeout_for(&mut self, node_id: &H256) {
        if self.in_flight_peers.remove(node_id) {
            self.queries_in_flight = self.queries_in_flight.saturating_sub(1);
        }
    }

    /// Returns true if the lookup has converged:
    /// - All entries in the result set have been queried (don't wait for
    ///   stragglers — late responses still get processed via handle_neighbors
    ///   and feed into the connection pool / next lookup), OR
    /// - The lookup has timed out.
    pub fn is_finished(&self) -> bool {
        if self.started_at.elapsed() >= LOOKUP_TIMEOUT {
            return true;
        }
        !self.result.iter().any(|e| !e.queried)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::H512;
    use std::net::{IpAddr, Ipv4Addr};

    fn make_node(seed: u8) -> (H256, Node) {
        let pk = H512::from_low_u64_be(seed as u64 + 1);
        let node = Node::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, seed)), 30303, 30303, pk);
        (node.node_id(), node)
    }

    #[test]
    fn new_sorts_by_distance_and_truncates() {
        let target = H256::zero();
        let seeds: Vec<_> = (1..=20).map(make_node).collect();
        let lookup = IterativeLookup::new(target, seeds);

        assert!(lookup.result.len() <= LOOKUP_BUCKET_SIZE);
        for w in lookup.result.windows(2) {
            assert!(w[0].distance <= w[1].distance);
        }
    }

    #[test]
    fn next_to_query_returns_alpha_entries() {
        let target = H256::zero();
        let seeds: Vec<_> = (1..=10).map(make_node).collect();
        let mut lookup = IterativeLookup::new(target, seeds);

        let batch = lookup.next_to_query(LOOKUP_ALPHA);
        assert_eq!(batch.len(), LOOKUP_ALPHA);
        assert_eq!(lookup.queries_in_flight, LOOKUP_ALPHA);
    }

    #[test]
    fn feed_results_deduplicates() {
        let target = H256::zero();
        let seeds: Vec<_> = (1..=3).map(make_node).collect();
        let mut lookup = IterativeLookup::new(target, seeds.clone());

        let initial_len = lookup.result.len();
        // Feed the same nodes again
        lookup.feed_results(seeds);
        assert_eq!(lookup.result.len(), initial_len);
    }

    #[test]
    fn is_finished_when_all_queried() {
        let target = H256::zero();
        let seeds: Vec<_> = (1..=2).map(make_node).collect();
        let mut lookup = IterativeLookup::new(target, seeds);

        assert!(!lookup.is_finished());

        let _ = lookup.next_to_query(10);
        // Finished once all entries are queried (don't wait for in-flight)
        assert!(lookup.is_finished());
    }

    #[test]
    fn next_to_query_with_bond_resumes_after_pong_and_caps_seen() {
        let target = H256::zero();
        let (id1, n1) = make_node(1);
        let (id2, n2) = make_node(2);
        let mut lookup = IterativeLookup::new(target, vec![(id1, n1.clone()), (id2, n2)]);

        // Initially neither node is bonded: both are returned for bonding Ping, neither is marked queried.
        let (bonded, to_ping) = lookup.next_to_query_with_bond(LOOKUP_ALPHA, |_, _| false);
        assert!(bonded.is_empty());
        assert_eq!(to_ping.len(), 2);
        assert!(!lookup.is_finished());

        // Calling again before Pong must NOT re-ping either node.
        let (bonded2, to_ping2) = lookup.next_to_query_with_bond(LOOKUP_ALPHA, |_, _| false);
        assert!(bonded2.is_empty());
        assert!(to_ping2.is_empty());

        // Endpoint mismatch must NOT authorize FindNode even when node_id matches.
        let (bonded_wrong_ep, _) = lookup
            .next_to_query_with_bond(LOOKUP_ALPHA, |id, node| *id == id1 && node.udp_port == 9999);
        assert!(bonded_wrong_ep.is_empty());

        // Once id1 completes Pong at its exact endpoint, it is immediately returned for FindNode in the SAME walk!
        let (bonded3, to_ping3) = lookup.next_to_query_with_bond(LOOKUP_ALPHA, |id, node| {
            *id == id1 && node.ip == n1.ip && node.udp_port == n1.udp_port
        });
        assert_eq!(bonded3.len(), 1);
        assert_eq!(bonded3[0].0, id1);
        assert!(to_ping3.is_empty());
        assert_eq!(lookup.queries_in_flight, 1);

        // Response from an unrelated node must NOT decrement queries_in_flight.
        assert!(!lookup.record_response_from(&id2));
        assert_eq!(lookup.queries_in_flight, 1);
        // Response from id1 decrements accurately.
        assert!(lookup.record_response_from(&id1));
        assert_eq!(lookup.queries_in_flight, 0);

        // Flooding far nodes must NOT grow `seen` beyond MAX_LOOKUP_SEEN.
        let flood: Vec<_> = (0u64..1000)
            .map(|i| {
                let pk = H512::from_low_u64_be(10_000 + i);
                let node = Node::new(
                    IpAddr::V4(Ipv4Addr::new(10, 0, (i / 255) as u8, (i % 255) as u8)),
                    30303,
                    30303,
                    pk,
                );
                (node.node_id(), node)
            })
            .collect();
        lookup.feed_results(flood);
        assert!(lookup.seen.len() <= MAX_LOOKUP_SEEN);
    }
}
