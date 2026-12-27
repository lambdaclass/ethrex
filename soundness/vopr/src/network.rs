#![forbid(unsafe_code)]

//! Deterministic P2P network simulator with hard partitions, virtual-tick message
//! delays/reordering, peer-to-peer sync responses, and Byzantine peers.
//!
//! Honest nodes obtain missing blocks during partition healing and post-reboot catch-up
//! exclusively from connected honest peers through this network (never from the oracle!).
//!
//! Byzantine peers actively serve:
//! - `StalePivot`: an orphaned losing-fork block masquerading as the canonical pivot,
//! - `TruncatedHeaderChain`: a descendant block whose parent link is omitted,
//! - `MalformedProof`: a real snap-sync Merkle-Patricia account range proof with a
//!   corrupted leaf or proof node verified by production `ethrex_trie::verify_range`.

use std::collections::BTreeMap;

use ethrex_common::H256;
use ethrex_common::types::Block;

use crate::corpus::AccountRangeProof;
use crate::rng::VoprRng;

/// Classes of Byzantine P2P peer messages injected during sync and steady state.
#[derive(Debug, Clone)]
pub enum ByzantinePayload {
    /// Announces an orphaned stale fork block as if it were the canonical pivot.
    StalePivot {
        peer_id: usize,
        stale_block: Block,
        claimed_tip_height: u64,
    },
    /// Delivers a block whose parent link was omitted (truncated header chain).
    TruncatedHeaderChain { peer_id: usize, orphan_block: Block },
    /// Delivers a real snap-sync Merkle-Patricia range proof whose leaf or edge node
    /// was corrupted (verified via production `ethrex_trie::verify_range`).
    MalformedProof {
        peer_id: usize,
        corrupted_proof: AccountRangeProof,
    },
}

/// Messages carried across the simulated P2P network.
#[derive(Debug, Clone)]
pub enum NetMessage {
    /// Honest block gossip from another honest peer.
    HonestBlock { from_node: usize, block: Block },
    /// Peer-to-peer sync response carrying ordered blocks served by an honest peer's
    /// real `Store` (used during partition heal & post-reboot catch-up).
    SyncBlockBatch {
        from_node: usize,
        blocks: Vec<Block>,
        target_tip: H256,
    },
    /// Malicious message emitted by a Byzantine peer.
    Byzantine(ByzantinePayload),
}

/// One in-flight network envelope scheduled for deterministic delivery at `deliver_tick`.
#[derive(Debug, Clone)]
pub struct NetEnvelope {
    pub deliver_tick: u64,
    pub seq: u64,
    pub target_node: usize,
    pub message: NetMessage,
}

/// Deterministic simulated network topology + virtual-tick delivery queue.
#[derive(Debug, Clone)]
pub struct SimulatedNetwork {
    num_honest_nodes: usize,
    /// `partitioned[i] == true` means honest node `i` is currently isolated from the
    /// primary honest consensus/gossip quorum (hard partition: drops both enqueue-time
    /// AND delivery-time honest messages!).
    partitioned: Vec<bool>,
    in_flight: BTreeMap<u64, Vec<NetEnvelope>>,
    next_seq: u64,
    pub total_envelopes_sent: u64,
    pub total_envelopes_delivered: u64,
    pub total_envelopes_delayed: u64,
    pub total_envelopes_dropped_by_partition: u64,
    pub total_partitions_triggered: u64,
    pub total_partitions_healed: u64,
}

impl SimulatedNetwork {
    pub fn new(num_honest_nodes: usize) -> Self {
        Self {
            num_honest_nodes,
            partitioned: vec![false; num_honest_nodes],
            in_flight: BTreeMap::new(),
            next_seq: 0,
            total_envelopes_sent: 0,
            total_envelopes_delivered: 0,
            total_envelopes_delayed: 0,
            total_envelopes_dropped_by_partition: 0,
            total_partitions_triggered: 0,
            total_partitions_healed: 0,
        }
    }

    pub fn is_partitioned(&self, node_id: usize) -> bool {
        self.partitioned.get(node_id).copied().unwrap_or(false)
    }

    pub fn any_partitioned(&self) -> bool {
        self.partitioned.iter().any(|&p| p)
    }

    /// Returns the IDs of all currently connected (non-partitioned) honest nodes.
    pub fn connected_nodes(&self) -> Vec<usize> {
        (0..self.num_honest_nodes)
            .filter(|&id| !self.is_partitioned(id))
            .collect()
    }

    /// Isolates `node_id` from the honest majority (always preserving a non-empty
    /// connected quorum of at least 2 honest nodes when `num_honest_nodes >= 3`).
    pub fn isolate_node(&mut self, node_id: usize) -> bool {
        let currently_connected = self.partitioned.iter().filter(|&&p| !p).count();
        if node_id < self.num_honest_nodes && !self.partitioned[node_id] && currently_connected > 2
        {
            self.partitioned[node_id] = true;
            self.total_partitions_triggered += 1;
            true
        } else {
            false
        }
    }

    /// Heals all active network partitions so every honest node can sync from honest peers.
    pub fn heal_all(&mut self) -> bool {
        if self.any_partitioned() {
            self.partitioned.fill(false);
            self.total_partitions_healed += 1;
            true
        } else {
            false
        }
    }

    /// Enqueues a message for `target_node`, optionally delaying/reordering it across
    /// virtual ticks or dropping honest traffic across an active partition boundary.
    pub fn send(
        &mut self,
        current_tick: u64,
        target_node: usize,
        message: NetMessage,
        delay_prob_pct: u8,
        rng: &mut VoprRng,
    ) {
        if target_node >= self.num_honest_nodes {
            return;
        }
        // Hard partition boundary: honest gossip/sync is dropped across partitions;
        // Byzantine peers can still attempt to eclipse partitioned nodes!
        if self.is_partitioned(target_node) && !matches!(message, NetMessage::Byzantine(_)) {
            self.total_envelopes_dropped_by_partition += 1;
            return;
        }

        let delay = if rng.chance_pct(delay_prob_pct) {
            self.total_envelopes_delayed += 1;
            rng.gen_inclusive(1, 3)
        } else {
            0
        };

        let seq = self.next_seq;
        self.next_seq += 1;
        self.total_envelopes_sent += 1;

        let deliver_tick = current_tick.saturating_add(delay);
        self.in_flight
            .entry(deliver_tick)
            .or_default()
            .push(NetEnvelope {
                deliver_tick,
                seq,
                target_node,
                message,
            });
    }

    /// Drains every envelope scheduled for `<= current_tick` in deterministic order,
    /// re-checking partition isolation at delivery time so hard partitions never leak
    /// previously queued honest messages.
    pub fn drain_ready(&mut self, current_tick: u64, rng: &mut VoprRng) -> Vec<NetEnvelope> {
        let ready_ticks: Vec<u64> = self
            .in_flight
            .keys()
            .copied()
            .take_while(|&t| t <= current_tick)
            .collect();

        let mut out = Vec::new();
        for t in ready_ticks {
            if let Some(mut batch) = self.in_flight.remove(&t) {
                if batch.len() > 1 {
                    for i in (1..batch.len()).rev() {
                        let j = rng.gen_range_u64((i + 1) as u64) as usize;
                        batch.swap(i, j);
                    }
                }
                for env in batch {
                    let sender_isolated = match &env.message {
                        NetMessage::HonestBlock { from_node, .. }
                        | NetMessage::SyncBlockBatch { from_node, .. } => {
                            self.is_partitioned(*from_node)
                        }
                        NetMessage::Byzantine(_) => false,
                    };
                    if !matches!(env.message, NetMessage::Byzantine(_))
                        && (self.is_partitioned(env.target_node) || sender_isolated)
                    {
                        self.total_envelopes_dropped_by_partition += 1;
                        continue;
                    }
                    out.push(env);
                }
            }
        }
        self.total_envelopes_delivered += out.len() as u64;
        out
    }

    /// Drains ALL remaining in-flight envelopes (used during final convergence phase).
    pub fn drain_all(&mut self) -> Vec<NetEnvelope> {
        let mut out = Vec::new();
        let all = std::mem::take(&mut self.in_flight);
        for (_, batch) in all {
            out.extend(batch);
        }
        self.total_envelopes_delivered += out.len() as u64;
        out
    }
}
