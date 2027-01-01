use crate::{
    discovery::ip_predictor::IpPredictor,
    discv4::{
        messages::{MAX_PACKET_SIZE, Packet as Discv4Packet},
        server::{Discv4Message, Discv4State},
    },
    discv5::{
        messages::{Packet as Discv5Packet, PacketCodecError},
        server::{Discv5Message, Discv5State, update_local_ip},
    },
    peer_table::{DiscoveryProtocol, PeerTable, PeerTableServerProtocol as _},
    types::{Node, SharedLocalNode, Updated, record_key},
    utils::public_key_from_signing_key,
};
use bytes::BytesMut;
use ethrex_common::H256;
use ethrex_common::types::ForkId;
use ethrex_common::utils::keccak;
use futures::StreamExt;
use secp256k1::SecretKey;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{
        ActorRef, ActorStart as _, Context, StartError, send_after, send_interval, send_message_on,
        spawn_listener,
    },
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio_util::udp::UdpFramed;
use tracing::{debug, error, info, trace, warn};

use super::{DiscoveryConfig, codec::DiscriminatingCodec, lookup_interval_function};

/// Minimum packet size for a valid discv4 packet.
/// hash (32) + signature (65) + type (1) = 98 bytes
const DISCV4_MIN_PACKET_SIZE: usize = 98;

// Shared constants
const REVALIDATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const PRUNE_INTERVAL: Duration = Duration::from_secs(5);

/// Lookup interval bounds for iterative lookups. Each iterative lookup
/// generates ~16 FindNode messages (vs 1 in the old approach), so we use
/// longer intervals to produce similar per-second traffic.
const ITERATIVE_LOOKUP_INITIAL_MS: f64 = 250.0; // 12 FindNode/sec at cold startup (alpha=3 × 4 ticks/sec)
const ITERATIVE_LOOKUP_INTERVAL_MS: f64 = 10_000.0; // ~6 lookups/min at steady-state
/// Brisk cold-ramp iterative discovery cadence while peer slots are still mostly empty,
/// discovering fresh live peers quickly without extra FDs (reuses the single UDP discovery socket).
const COLD_RAMP_LOOKUP_FAST_MS: u64 = 100;
const COLD_RAMP_LOOKUP_MEDIUM_MS: u64 = 200;
/// Cold-ramp completion threshold below which discovery runs parallel bonding, multi-lookup
/// concurrency, and brisk lookup ticks before reverting smoothly to steady-state cadence.
pub(crate) const COLD_RAMP_COMPLETION_THRESHOLD: f64 = 0.75;
/// TTL for caching `peer_table.target_peers_completion()` inside `DiscoveryServer`, cutting
/// redundant actor RPC round-trips from 30+/sec down to 1/sec.
const PEER_COMPLETION_CACHE_TTL: Duration = Duration::from_secs(1);

pub(crate) fn sanitize_peer_completion(peer_completion: f64) -> f64 {
    if peer_completion.is_finite() {
        peer_completion.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn discovery_lookup_interval_for_completion(peer_completion: f64) -> Duration {
    // Guard against NaN (e.g. target_peers == 0 -> 0/0) and out-of-range completion ratios.
    let progress = sanitize_peer_completion(peer_completion);
    let normal = lookup_interval_function(
        progress,
        ITERATIVE_LOOKUP_INITIAL_MS,
        ITERATIVE_LOOKUP_INTERVAL_MS,
    );
    if progress < 0.50 {
        normal.min(Duration::from_millis(COLD_RAMP_LOOKUP_FAST_MS))
    } else if progress < COLD_RAMP_COMPLETION_THRESHOLD {
        normal.min(Duration::from_millis(COLD_RAMP_LOOKUP_MEDIUM_MS))
    } else {
        normal
    }
}

#[derive(Debug, Error)]
pub enum DiscoveryServerError {
    #[error(transparent)]
    IoError(#[from] std::io::Error),
    #[error("Failed to decode discv4 packet")]
    Discv4Decode(#[from] crate::discv4::messages::PacketDecodeErr),
    #[error("Failed to decode discv5 packet")]
    Discv5Decode(#[from] crate::discv5::messages::PacketCodecError),
    #[error("Only partial message was sent")]
    PartialMessageSent,
    #[error("Unknown or invalid contact")]
    InvalidContact,
    #[error(transparent)]
    PeerTable(#[from] ActorError),
    #[error(transparent)]
    Store(#[from] ethrex_storage::error::StoreError),
    #[error("Internal error {0}")]
    InternalError(String),
    #[error("Cryptography Error {0}")]
    CryptographyError(String),
    #[error("The discovery signer does not own the local {0}")]
    ForeignSigner(&'static str),
    #[error("The signature of the local node record does not verify")]
    InvalidRecordSignature,
    #[error(transparent)]
    RlpDecode(#[from] ethrex_rlp::error::RLPDecodeError),
    #[error("Failed to start the discovery server: {0}")]
    Start(#[from] StartError),
}

#[protocol]
pub trait DiscoveryServerProtocol: Send + Sync {
    fn raw_packet(&self, data: BytesMut, from: SocketAddr) -> Result<(), ActorError>;
    fn revalidate_v4(&self) -> Result<(), ActorError>;
    fn revalidate_v5(&self) -> Result<(), ActorError>;
    fn lookup_v4(&self) -> Result<(), ActorError>;
    fn lookup_v5(&self) -> Result<(), ActorError>;
    fn enr_lookup(&self) -> Result<(), ActorError>;
    fn prune(&self) -> Result<(), ActorError>;
    fn shutdown(&self) -> Result<(), ActorError>;
}

pub struct DiscoveryServer {
    /// The live local identity, shared with RPC, shutdown and any consumer that
    /// edits the record. Every packet that carries our record or its `seq`
    /// reads it from here, so an edit made through any clone of the slot is
    /// what peers see next.
    pub local_node: SharedLocalNode,
    /// The identity key never changes, and packet decoding needs the id on
    /// every packet, so it is kept outside the slot.
    pub(crate) local_node_id: H256,
    pub(crate) signer: SecretKey,
    pub(crate) udp_socket: Arc<UdpSocket>,
    pub peer_table: PeerTable,
    pub(crate) config: DiscoveryConfig,
    pub discv4: Option<Discv4State>,
    pub discv5: Option<Discv5State>,
    /// Shared IP predictor fed by both discv4 and discv5 PONGs.
    pub ip_predictor: IpPredictor,
    /// When true the user supplied `--nat extip:<addr>` and we must not override it.
    pub(crate) ip_override_locked: bool,
    /// Current EIP-2124 fork id, published by the network layer. `None` inside the
    /// channel means the chain could not supply one yet.
    ///
    /// Discovery does not read this from storage: the network layer decides what this
    /// node announces about itself, and discovery only republishes. Without a refresh
    /// the `eth` ENR entry goes stale the moment the chain crosses a fork, and geth's
    /// dial-candidate filter (`NewNodeFilter`) drops us outright.
    pub(crate) fork_id: watch::Receiver<Option<ForkId>>,
    /// Cached `(fetched_at, completion)` for `peer_table.target_peers_completion()` so rapid
    /// cold-ramp discovery ticks share 1 actor RPC/sec instead of 30+/sec.
    pub(crate) cached_peer_completion: Option<(std::time::Instant, f64)>,
}

impl std::fmt::Debug for DiscoveryServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscoveryServer")
            .field("local_node", &self.local_node)
            .field("discv4_enabled", &self.discv4.is_some())
            .field("discv5_enabled", &self.discv5.is_some())
            .field("ip_predictor", &self.ip_predictor)
            .field("ip_override_locked", &self.ip_override_locked)
            .finish()
    }
}

#[actor(protocol = DiscoveryServerProtocol)]
impl DiscoveryServer {
    /// Starts the discovery actor, advertising the record in `local_node` as
    /// this node's ENR.
    ///
    /// `local_node` stays live: the server serves whatever the slot holds when
    /// a packet goes out, and writes its own changes (IP voting, fork id) back
    /// into it, so the caller keeps a clone to read or edit the record.
    ///
    /// `signer` must own both halves of the identity: peers address us by the
    /// node's public key, check the record against its `secp256k1` entry, and
    /// complete handshakes with `signer`. A mismatch is refused before anything
    /// starts, since no peer could complete a handshake with such a server. So
    /// is a record whose signature does not cover its content, which every peer
    /// would drop.
    ///
    /// The server runs until Ctrl-C or until it is stopped through the returned
    /// handle; dropping the handle does not stop it.
    pub async fn spawn(
        local_node: SharedLocalNode,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        peer_table: PeerTable,
        bootnodes: Vec<Node>,
        config: DiscoveryConfig,
        fork_id: watch::Receiver<Option<ForkId>>,
    ) -> Result<ActorRef<Self>, DiscoveryServerError> {
        debug!("Starting discovery server");

        let identity = local_node.load();
        if identity.node.public_key != public_key_from_signing_key(&signer) {
            return Err(DiscoveryServerError::ForeignSigner("node"));
        }
        if identity.record.pairs().secp256k1 != Some(record_key(&signer)) {
            return Err(DiscoveryServerError::ForeignSigner("node record"));
        }
        if !identity.record.verify_signature() {
            return Err(DiscoveryServerError::InvalidRecordSignature);
        }
        let local_node_id = identity.node.node_id();

        let discv4 = if config.discv4_enabled {
            info!(
                protocol = "discv4",
                count = bootnodes.len(),
                "Adding bootnodes"
            );
            peer_table.new_contacts(bootnodes.clone(), DiscoveryProtocol::Discv4)?;
            Some(Discv4State::default())
        } else {
            None
        };

        let discv5 = if config.discv5_enabled {
            info!(
                protocol = "discv5",
                count = bootnodes.len(),
                "Adding bootnodes"
            );
            peer_table.new_contacts(bootnodes.clone(), DiscoveryProtocol::Discv5)?;
            Some(Discv5State::default())
        } else {
            None
        };

        peer_table.dial_first(bootnodes.clone())?;

        let ip_override_locked = config.nat_extip_set;
        let mut server = Self {
            local_node,
            local_node_id,
            signer,
            udp_socket: udp_socket.clone(),
            peer_table: peer_table.clone(),
            ip_predictor: IpPredictor::default(),
            ip_override_locked,
            config,
            discv4,
            discv5,
            fork_id,
            cached_peer_completion: None,
        };

        // Ping discv4 bootnodes
        if server.discv4.is_some() {
            for bootnode in &bootnodes {
                server.discv4_send_ping(bootnode).await?;
            }
        }

        Ok(server.start().await?)
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        let local_addr = self.udp_socket.local_addr();
        info!(
            local_addr=?local_addr,
            discv4_enabled=self.config.discv4_enabled,
            discv5_enabled=self.config.discv5_enabled,
            "Discovery server started, listening for UDP packets"
        );

        // Set up UDP listener
        let stream = UdpFramed::new(self.udp_socket.clone(), DiscriminatingCodec::new());
        spawn_listener(
            ctx.clone(),
            stream.filter_map(|result| async move {
                match result {
                    Ok((data, from)) => Some(discovery_server_protocol::RawPacket { data, from }),
                    Err(e) => {
                        debug!(error=?e, "Error receiving packet in discovery server");
                        None
                    }
                }
            }),
        );

        // Discv4 timers
        if self.discv4.is_some() {
            send_interval(
                REVALIDATION_CHECK_INTERVAL,
                ctx.clone(),
                discovery_server_protocol::RevalidateV4,
            );
            let _ = ctx.send(discovery_server_protocol::LookupV4);
            let _ = ctx.send(discovery_server_protocol::EnrLookup);
        }

        // Discv5 timers
        if self.discv5.is_some() {
            send_interval(
                REVALIDATION_CHECK_INTERVAL,
                ctx.clone(),
                discovery_server_protocol::RevalidateV5,
            );
            let _ = ctx.send(discovery_server_protocol::LookupV5);
        }

        // Shared prune timer
        send_interval(
            PRUNE_INTERVAL,
            ctx.clone(),
            discovery_server_protocol::Prune,
        );

        // Shutdown handler
        send_message_on(
            ctx.clone(),
            tokio::signal::ctrl_c(),
            discovery_server_protocol::Shutdown,
        );
    }

    #[send_handler]
    async fn handle_raw_packet(
        &mut self,
        msg: discovery_server_protocol::RawPacket,
        _ctx: &Context<Self>,
    ) {
        self.route_packet(&msg.data, msg.from).await;
    }

    #[send_handler]
    async fn handle_revalidate_v4(
        &mut self,
        _msg: discovery_server_protocol::RevalidateV4,
        _ctx: &Context<Self>,
    ) {
        trace!(protocol = "discv4", received = "Revalidate");
        let _ = self.discv4_revalidate().await.inspect_err(
            |e| error!(protocol = "discv4", err=?e, "Error revalidating discovered peers"),
        );
    }

    #[send_handler]
    async fn handle_revalidate_v5(
        &mut self,
        _msg: discovery_server_protocol::RevalidateV5,
        _ctx: &Context<Self>,
    ) {
        trace!(protocol = "discv5", received = "Revalidate");
        let _ = self.discv5_revalidate().await.inspect_err(
            |e| error!(protocol = "discv5", err=?e, "Error revalidating discovered peers"),
        );
    }

    #[send_handler]
    async fn handle_lookup_v4(
        &mut self,
        _msg: discovery_server_protocol::LookupV4,
        ctx: &Context<Self>,
    ) {
        trace!(protocol = "discv4", received = "Lookup");
        let _ = self.discv4_lookup().await.inspect_err(
            |e| error!(protocol = "discv4", err=?e, "Error performing Discovery lookup"),
        );
        let interval = self.get_lookup_interval().await;
        send_after(interval, ctx.clone(), discovery_server_protocol::LookupV4);
    }

    #[send_handler]
    async fn handle_lookup_v5(
        &mut self,
        _msg: discovery_server_protocol::LookupV5,
        ctx: &Context<Self>,
    ) {
        trace!(protocol = "discv5", received = "Lookup");
        let _ = self.discv5_lookup().await.inspect_err(
            |e| error!(protocol = "discv5", err=?e, "Error performing Discovery lookup"),
        );
        let interval = self.get_lookup_interval().await;
        send_after(interval, ctx.clone(), discovery_server_protocol::LookupV5);
    }

    #[send_handler]
    async fn handle_enr_lookup(
        &mut self,
        _msg: discovery_server_protocol::EnrLookup,
        ctx: &Context<Self>,
    ) {
        trace!(protocol = "discv4", received = "EnrLookup");
        let _ = self.discv4_enr_lookup().await.inspect_err(
            |e| error!(protocol = "discv4", err=?e, "Error performing Discovery lookup"),
        );
        let interval = self.get_lookup_interval().await;
        send_after(interval, ctx.clone(), discovery_server_protocol::EnrLookup);
    }

    #[send_handler]
    async fn handle_prune(&mut self, _msg: discovery_server_protocol::Prune, _ctx: &Context<Self>) {
        trace!(received = "Prune");
        let _ = self
            .prune()
            .await
            .inspect_err(|e| error!(err=?e, "Error Pruning peer table"));
    }

    #[send_handler]
    async fn handle_shutdown(
        &mut self,
        _msg: discovery_server_protocol::Shutdown,
        ctx: &Context<Self>,
    ) {
        ctx.stop();
    }

    // --- Shared logic ---

    async fn route_packet(&mut self, data: &[u8], from: SocketAddr) {
        match datagram_protocol(data) {
            Some(DiscoveryProtocol::Discv4) => self.route_to_discv4(data, from).await,
            Some(DiscoveryProtocol::Discv5) => self.route_to_discv5(data, from).await,
            None => trace!(len = data.len(), %from, "Dropping an oversized discovery datagram"),
        }
    }

    async fn route_to_discv4(&mut self, data: &[u8], from: SocketAddr) {
        if self.discv4.is_none() {
            return;
        }
        match Discv4Packet::decode(data) {
            Ok(packet) => {
                let msg = Discv4Message::from(packet, from);
                let _ = self.discv4_process_message(msg).await.inspect_err(
                    |e| error!(protocol = "discv4", err=?e, "Error handling discovery message"),
                );
            }
            Err(e) => {
                debug!(error=?e, "Failed to decode discv4 packet");
            }
        }
    }

    async fn route_to_discv5(&mut self, data: &[u8], from: SocketAddr) {
        if self.discv5.is_none() {
            return;
        }
        match Discv5Packet::decode(&self.local_node_id, data) {
            Ok(packet) => {
                let msg = Discv5Message::from(packet, from);
                let _ = self.discv5_handle_packet(msg).await.inspect_err(
                    |e| trace!(protocol = "discv5", err=?e, "Error handling discovery message"),
                );
            }
            Err(
                PacketCodecError::InvalidProtocol(_)
                | PacketCodecError::InvalidHeader
                | PacketCodecError::InvalidSize
                | PacketCodecError::CipherError(_),
            ) => {
                trace!(from=?from, "Dropping unrecognized UDP packet");
            }
            Err(e) => {
                debug!(error=?e, "Failed to decode discv5 packet");
            }
        }
    }

    async fn prune(&mut self) -> Result<(), DiscoveryServerError> {
        self.peer_table.prune_table()?;
        if let Some(discv4) = &mut self.discv4 {
            let expiration = Duration::from_secs(crate::discv4::server::EXPIRATION_SECONDS);
            let bond_ttl = Duration::from_secs(12 * 60 * 60);
            discv4.prune_expired(expiration, crate::discv4::server::DISCV4_PING_TTL, bond_ttl);
        }
        if let Some(discv5) = &mut self.discv5 {
            discv5.cleanup_stale_entries();
        }
        self.refresh_fork_id();
        if let Some(ip) = self.ip_predictor.check_timeout() {
            self.apply_predicted_ip(ip, "timeout");
        }
        Ok(())
    }

    /// `source` names the protocol/path that produced the winning vote
    /// ("discv4", "discv5", or "timeout"), purely for the convergence log line.
    #[allow(clippy::expect_used)]
    pub fn apply_predicted_ip(&mut self, winning_ip: IpAddr, source: &str) {
        // `winning_ip` is already routability-filtered upstream: `record_ip_vote`
        // drops only unroutable addresses (loopback/link-local/unspecified) via
        // `is_unroutable_ip`. RFC1918 / IPv6 unique-local are intentionally kept
        // and may be advertised — on a flat private network (e.g. a kurtosis
        // enclave) the private IP is the address peers actually reach us at, and
        // a public winner still takes precedence when one reaches quorum (see
        // a49c779cc). Do not add an `is_private_ip` guard here.
        if self.ip_override_locked {
            return;
        }
        // Swapped in, not written over: a consumer may be editing the record
        // through its own clone of the slot, and neither edit may erase the
        // other. Both checks judge the identity being replaced, not an earlier
        // snapshot, because a retry runs on a newer one: if that one already
        // carries `winning_ip`, re-signing it would bump `seq` for nothing.
        let mut replaced_ip = None;
        let updated = self.local_node.update(|current| {
            replaced_ip = None;
            let local_ip = current.node.ip;
            if winning_ip == local_ip {
                return Ok(None);
            }
            if winning_ip.is_ipv4() != local_ip.is_ipv4() {
                warn!(
                    predicted_ip = %winning_ip,
                    %local_ip,
                    "Predicted external IP has different address family than local IP, ignoring"
                );
                return Ok(None);
            }
            let mut next = current.clone();
            update_local_ip(&mut next.node, &mut next.record, &self.signer, winning_ip)?;
            replaced_ip = Some(local_ip);
            Ok(Some(next))
        });
        match updated {
            Ok(Updated::Swapped(local)) => {
                if let Some(old_ip) = replaced_ip {
                    info!(
                        source,
                        %old_ip,
                        new_ip = %winning_ip,
                        seq = local.record.seq,
                        "External IP detected via PONG voting, updated local ENR"
                    );
                }
            }
            Ok(Updated::Unchanged(_)) => {}
            // Peers keep dialing the old address until a later round succeeds.
            Err(err) => warn!(
                source,
                predicted_ip = %winning_ip,
                %err,
                "Could not update the local ENR with the predicted external IP"
            ),
        }
    }

    pub(crate) async fn get_cached_peer_completion(&mut self) -> f64 {
        let now = std::time::Instant::now();
        if let Some((fetched_at, cached)) = self.cached_peer_completion
            && now.saturating_duration_since(fetched_at) < PEER_COMPLETION_CACHE_TTL
        {
            return cached;
        }
        let fresh = sanitize_peer_completion(
            self.peer_table
                .target_peers_completion()
                .await
                .unwrap_or(1.0),
        );
        self.cached_peer_completion = Some((now, fresh));
        fresh
    }

    pub(crate) async fn is_cold_ramp_active(&mut self) -> bool {
        self.get_cached_peer_completion().await < COLD_RAMP_COMPLETION_THRESHOLD
    }

    pub(crate) async fn get_lookup_interval(&mut self) -> Duration {
        let peer_completion = self.get_cached_peer_completion().await;
        discovery_lookup_interval_for_completion(peer_completion)
    }
    /// Republish the ENR when the network layer reports a new fork id.
    ///
    /// `has_changed` is only true once per send, so a steady chain costs a flag check
    /// per tick. A fork id that could not be set is retried every tick until it is.
    /// A closed channel means the network layer is gone, which is shutdown,
    /// not an error worth logging every tick. A `None` in the channel is the seed for
    /// a chain that could not supply a fork id at startup; there is nothing to
    /// republish until the publisher replaces it.
    #[allow(clippy::expect_used)]
    fn refresh_fork_id(&mut self) {
        if !self.fork_id.has_changed().unwrap_or(false) {
            return;
        }
        let Some(fork_id) = self.fork_id.borrow_and_update().clone() else {
            return;
        };
        // Swapped in on top of the current identity, so it cannot erase a
        // consumer edit or an IP update that landed since the last read.
        let updated = self.local_node.update(|current| {
            // Already advertised, say by a consumer edit: re-signing would
            // bump `seq` for nothing.
            if current.record.get_fork_id() == Some(&fork_id) {
                return Ok(None);
            }
            let mut next = current.clone();
            next.record.set_fork_id(fork_id.clone(), &self.signer)?;
            Ok(Some(next))
        });
        match updated {
            Ok(Updated::Swapped(local)) => info!(
                seq = local.record.seq,
                "Chain crossed a fork; republished the local ENR with the new fork id"
            ),
            Ok(Updated::Unchanged(_)) => {}
            // A record we cannot sign is worth surfacing: peers that require an `eth`
            // entry keep skipping us until this succeeds.
            Err(e) => {
                warn!(error = ?e, "Could not set the new fork id on the local ENR");
                // The fork id was marked seen before the update ran, so a newer one
                // sent meanwhile still flags the channel. Flag it again here, or the
                // next tick finds nothing changed and never retries, even once a
                // consumer frees room in a record that was too large.
                self.fork_id.mark_changed();
            }
        }
    }
}

/// The discovery protocol a received datagram is routed to, or `None` for one larger
/// than the 1280 bytes both discv4 and discv5 allow a packet. The size is checked
/// first, so an oversized datagram is dropped before [`is_discv4_packet`] hashes it.
fn datagram_protocol(data: &[u8]) -> Option<DiscoveryProtocol> {
    if data.len() > MAX_PACKET_SIZE {
        return None;
    }
    Some(if is_discv4_packet(data) {
        DiscoveryProtocol::Discv4
    } else {
        DiscoveryProtocol::Discv5
    })
}

/// Check if a packet is a discv4 packet by verifying the hash.
#[allow(clippy::indexing_slicing)]
pub fn is_discv4_packet(data: &[u8]) -> bool {
    if data.len() < DISCV4_MIN_PACKET_SIZE {
        return false;
    }
    let packet_hash = &data[0..32];
    let computed_hash = keccak(&data[32..]);
    packet_hash == computed_hash.as_bytes()
}

#[cfg(any(test, feature = "test-utils"))]
impl DiscoveryServer {
    /// Builds a DiscoveryServer suitable for unit tests of discv5 handlers.
    /// Only discv5 state is initialized; discv4 is disabled.
    /// Uses a dummy initial lookup interval.
    pub fn new_for_discv5_test(
        local_node: Node,
        local_node_record: crate::types::NodeRecord,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        peer_table: PeerTable,
    ) -> Self {
        use crate::types::LocalNode;

        let local_node_id = local_node.node_id();
        Self {
            local_node: SharedLocalNode::new(LocalNode {
                node: local_node,
                record: local_node_record,
            }),
            local_node_id,
            signer,
            udp_socket,
            peer_table,
            config: DiscoveryConfig {
                discv4_enabled: false,
                discv5_enabled: true,
                nat_extip_set: false,
            },
            discv4: None,
            discv5: Some(Discv5State::default()),
            ip_predictor: IpPredictor::default(),
            ip_override_locked: false,
            // Tests drive the ENR directly; there is no publisher to listen to. The
            // sender is dropped, so `has_changed` errs and the refresh is a no-op.
            fork_id: watch::channel(None).1,
            cached_peer_completion: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        peer_table::{PeerTableServer, TARGET_PEERS},
        types::{INITIAL_ENR_SEQ, LocalNode, NodeRecord},
    };
    use ethrex_common::H256;
    use secp256k1::SecretKey;
    use std::{net::Ipv4Addr, sync::Arc};
    use tokio::net::UdpSocket;

    async fn make_server(ip: IpAddr, ip_override_locked: bool) -> DiscoveryServer {
        let signer = SecretKey::new(&mut rand::rngs::OsRng);
        let pubkey = crate::utils::public_key_from_signing_key(&signer);
        let local_node = Node::new(ip, 30303, 30303, pubkey);
        let local_node_id = local_node.node_id();
        let local_node_record =
            NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &signer).unwrap();
        let udp_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, {
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap()
        });
        DiscoveryServer {
            local_node: SharedLocalNode::new(LocalNode {
                node: local_node,
                record: local_node_record,
            }),
            local_node_id,
            signer,
            udp_socket,
            peer_table,
            config: DiscoveryConfig {
                discv4_enabled: false,
                discv5_enabled: false,
                nat_extip_set: ip_override_locked,
            },
            discv4: None,
            discv5: None,
            ip_predictor: IpPredictor::default(),
            ip_override_locked,
            // No publisher in these tests; the dropped sender makes refresh a no-op.
            fork_id: tokio::sync::watch::channel(None).1,
            cached_peer_completion: None,
        }
    }

    /// Spawning with a signer that does not own the node or its record, or with
    /// a record its signature does not cover, must fail before anything starts.
    #[tokio::test]
    async fn spawn_refuses_an_identity_peers_would_reject() {
        let owner = SecretKey::from_slice(&[7; 32]).unwrap();
        let foreign = SecretKey::from_slice(&[8; 32]).unwrap();
        let node = |key: &SecretKey| {
            let public_key = crate::utils::public_key_from_signing_key(key);
            Node::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 30303, 30303, public_key)
        };
        let record =
            |key: &SecretKey| NodeRecord::from_node(&node(key), INITIAL_ENR_SEQ, key).unwrap();
        let bootnode = node(&SecretKey::from_slice(&[9; 32]).unwrap());
        // The owner's key, under a signature made before `seq` was bumped.
        let signed = record(&owner);
        let stale_signature =
            NodeRecord::new(signed.signature, signed.seq + 1, signed.pairs().clone()).unwrap();

        let foreign_node = "The discovery signer does not own the local node";
        let foreign_record = "The discovery signer does not own the local node record";
        let invalid_signature = "The signature of the local node record does not verify";
        for (node, record, refusal) in [
            (node(&owner), signed, None),
            (node(&foreign), record(&foreign), Some(foreign_node)),
            (node(&foreign), record(&owner), Some(foreign_node)),
            (node(&owner), record(&foreign), Some(foreign_record)),
            (node(&owner), stale_signature, Some(invalid_signature)),
        ] {
            let store =
                ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
            let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store);
            let result = DiscoveryServer::spawn(
                SharedLocalNode::new(LocalNode { node, record }),
                owner,
                Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                peer_table.clone(),
                vec![bootnode.clone()],
                DiscoveryConfig {
                    discv4_enabled: false,
                    discv5_enabled: true,
                    nat_extip_set: false,
                },
                watch::channel(None).1,
            )
            .await;

            assert_eq!(result.err().map(|err| err.to_string()).as_deref(), refusal);
            let bootnode_added = peer_table
                .get_contact(bootnode.node_id())
                .await
                .unwrap()
                .is_some();
            assert_eq!(
                bootnode_added,
                refusal.is_none(),
                "a refused spawn must not touch the peer table"
            );
        }
    }

    /// apply_predicted_ip from unspecified -> public must update the node, bump ENR seq,
    /// and land in the shared slot, where every clone of it sees the new identity.
    #[tokio::test]
    async fn apply_predicted_ip_updates_shared_arc() {
        let unspecified = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let public_ip: IpAddr = "1.2.3.4".parse().unwrap();

        let mut server = make_server(unspecified, false).await;
        let shared = server.local_node.clone();
        let original_seq = shared.load().record.seq;

        server.apply_predicted_ip(public_ip, "test");

        let local = shared.load();
        assert_eq!(local.node.ip, public_ip, "shared node.ip must be updated");
        assert_eq!(
            local.record.pairs().ip,
            Some(Ipv4Addr::new(1, 2, 3, 4)),
            "the served record must carry the new ip"
        );
        assert_eq!(
            local.record.seq,
            original_seq + 1,
            "ENR seq must be bumped once"
        );
        assert!(local.record.verify_signature());
    }

    /// With ip_override_locked=true (--nat.extip set), apply_predicted_ip is a no-op.
    #[tokio::test]
    async fn apply_predicted_ip_noop_when_locked() {
        let unspecified = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let public_ip: IpAddr = "1.2.3.4".parse().unwrap();

        let mut server = make_server(unspecified, true).await;
        let before = server.local_node.load();

        server.apply_predicted_ip(public_ip, "test");

        let local = server.local_node.load();
        assert_eq!(
            local.node.ip, unspecified,
            "node.ip must not change when locked"
        );
        assert_eq!(
            local.record.seq, before.record.seq,
            "ENR seq must not change when locked"
        );
        assert!(
            Arc::ptr_eq(&local, &before),
            "nothing may be swapped into the slot when locked"
        );
    }

    /// A consumer edit and IP voting both write the slot. Whichever swaps in
    /// second must build on the first, or the first is silently lost.
    #[tokio::test]
    async fn consumer_edit_racing_an_ip_update_keeps_both() {
        let public_ip: IpAddr = "1.2.3.4".parse().unwrap();
        let mut server = make_server(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false).await;
        let signer = server.signer;
        let consumer = server.local_node.clone();
        let original_seq = consumer.load().record.seq;

        let mut runs = 0;
        consumer
            .edit_record(&signer, |entries| {
                runs += 1;
                // IP voting swaps a record in after the consumer read the slot
                // and before its own swap, so that swap must fail and retry.
                if runs == 1 {
                    server.apply_predicted_ip(public_ip, "test");
                }
                entries.set_extra(b"eth2", vec![0xab; 16]);
            })
            .unwrap();

        assert_eq!(runs, 2, "the edit must be retried on the newer record");
        let local = consumer.load();
        assert_eq!(local.node.ip, public_ip);
        assert_eq!(local.record.pairs().ip, Some(Ipv4Addr::new(1, 2, 3, 4)));
        assert_eq!(
            local.record.pairs().extra(b"eth2"),
            Some(vec![0xab; 16].into())
        );
        assert_eq!(local.record.seq, original_seq + 2, "one bump per edit");
        assert!(local.record.verify_signature());
    }

    /// IP voting re-signs the record discovery serves. Every entry a consumer
    /// added must survive it, or a consensus client's `eth2` disappears from
    /// the network the first time the external IP is learned.
    #[tokio::test]
    async fn ip_update_after_consumer_edit_preserves_extra_entries() {
        let public_ip: IpAddr = "1.2.3.4".parse().unwrap();
        let mut server = make_server(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false).await;
        let signer = server.signer;
        let consumer = server.local_node.clone();
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32::from_low_u64_be(0xdead_beef),
            fork_next: 42,
        };

        let edited = consumer
            .edit_record(&signer, |entries| {
                entries.set_eth(Some(fork_id.clone()));
                assert!(entries.set_extra(b"eth2", vec![0xab; 16]));
                assert!(entries.set_extra(b"attnets", vec![0xff; 8]));
                assert!(entries.set_extra_int(b"quic", 9001));
                assert!(entries.set_extra_int(b"cgc", 4));
            })
            .unwrap();

        server.apply_predicted_ip(public_ip, "test");

        let local = consumer.load();
        let pairs = local.record.pairs();
        assert_eq!(local.node.ip, public_ip);
        assert_eq!(pairs.ip, Some(Ipv4Addr::new(1, 2, 3, 4)));
        assert_eq!(pairs.eth, Some(fork_id));
        assert_eq!(pairs.extra(b"eth2"), Some(vec![0xab; 16].into()));
        assert_eq!(pairs.extra(b"attnets"), Some(vec![0xff; 8].into()));
        assert_eq!(pairs.extra_int::<u16>(b"quic"), Some(9001));
        assert_eq!(pairs.extra_int::<u64>(b"cgc"), Some(4));
        assert_eq!(local.record.seq, edited.record.seq + 1);
        assert!(local.record.verify_signature());
    }

    /// A fork id that does not fit in the record must stay pending, so it is
    /// published on a later tick once a consumer frees room, instead of being
    /// dropped after the first failure.
    #[tokio::test]
    async fn fork_id_that_does_not_fit_is_published_once_room_is_freed() {
        let mut server = make_server(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false).await;
        let (fork_id_sender, fork_id_receiver) = watch::channel(None);
        server.fork_id = fork_id_receiver;
        let signer = server.signer;
        let consumer = server.local_node.clone();
        let old_fork_id = ForkId {
            fork_hash: ethrex_common::H32::from_low_u64_be(0xdead_beef),
            fork_next: 0,
        };
        let new_fork_id = ForkId {
            fork_hash: ethrex_common::H32::from_low_u64_be(0xcafe_babe),
            fork_next: 1_800_000_000,
        };

        // Pad `eth2` to the longest payload the 300-byte limit allows, so the
        // record has no room for the larger `fork_next` of the new fork id.
        let full = (0..200)
            .rev()
            .find_map(|len| {
                consumer
                    .edit_record(&signer, |entries| {
                        entries.set_eth(Some(old_fork_id.clone()));
                        assert!(entries.set_extra(b"eth2", vec![0xab; len]));
                    })
                    .ok()
            })
            .expect("some `eth2` length fits in the record");

        fork_id_sender.send(Some(new_fork_id.clone())).unwrap();
        server.refresh_fork_id();

        assert!(
            Arc::ptr_eq(&consumer.load(), &full),
            "a fork id that does not fit must leave the slot exactly as it was"
        );
        assert!(
            server.fork_id.has_changed().unwrap(),
            "the fork id must stay pending after a failed update"
        );

        let shrunk = consumer
            .edit_record(&signer, |entries| {
                assert!(entries.set_extra(b"eth2", vec![0xab; 16]));
            })
            .unwrap();
        server.refresh_fork_id();

        let local = consumer.load();
        assert_eq!(local.record.pairs().eth, Some(new_fork_id));
        assert_eq!(
            local.record.pairs().extra(b"eth2"),
            Some(vec![0xab; 16].into())
        );
        assert_eq!(local.record.seq, shrunk.record.seq + 1);
        assert!(local.record.verify_signature());
        assert!(
            !server.fork_id.has_changed().unwrap(),
            "a published fork id must not stay pending"
        );
    }

    /// Shutdown freezes the slot while discovery may still be handling a
    /// message, and stores the record it holds. Neither kind of update may
    /// publish a newer one.
    #[tokio::test]
    async fn a_frozen_record_takes_neither_an_ip_nor_a_fork_id_update() {
        let mut server = make_server(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false).await;
        let (fork_id_sender, fork_id_receiver) = watch::channel(None);
        server.fork_id = fork_id_receiver;
        let slot = server.local_node.clone();
        let last = slot.load();
        slot.freeze();

        server.apply_predicted_ip("1.2.3.4".parse().unwrap(), "test");
        fork_id_sender
            .send(Some(ForkId {
                fork_hash: ethrex_common::H32::from_low_u64_be(0xcafe_babe),
                fork_next: 0,
            }))
            .unwrap();
        server.refresh_fork_id();

        assert!(Arc::ptr_eq(&slot.load(), &last));
    }

    /// A fork id the record already carries is no change, so the refresh must
    /// not re-sign the record and bump `seq`.
    #[tokio::test]
    async fn fork_id_already_advertised_keeps_seq_and_the_slot() {
        let mut server = make_server(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false).await;
        let (fork_id_sender, fork_id_receiver) = watch::channel(None);
        server.fork_id = fork_id_receiver;
        let signer = server.signer;
        let consumer = server.local_node.clone();
        let fork_id = ForkId {
            fork_hash: ethrex_common::H32::from_low_u64_be(0xcafe_babe),
            fork_next: 0,
        };
        let edited = consumer
            .edit_record(&signer, |entries| entries.set_eth(Some(fork_id.clone())))
            .unwrap();

        fork_id_sender.send(Some(fork_id)).unwrap();
        server.refresh_fork_id();

        assert!(
            Arc::ptr_eq(&consumer.load(), &edited),
            "a fork id already advertised must leave the slot exactly as it was"
        );
        assert!(
            !server.fork_id.has_changed().unwrap(),
            "a fork id already advertised must not stay pending"
        );
    }

    /// A datagram of `len` bytes whose first 32 bytes are the keccak of the rest, which
    /// is what marks a discv4 packet.
    fn hashed_datagram(len: usize) -> Vec<u8> {
        let body = vec![0xab; len.saturating_sub(32)];
        let mut datagram = keccak(&body).as_bytes().to_vec();
        datagram.extend_from_slice(&body);
        assert_eq!(datagram.len(), len);
        datagram
    }

    /// A datagram of exactly 1280 bytes, the limit of both discovery protocols, is
    /// routed. One of 1281 bytes is dropped before it is classified, even though its
    /// hash marks it as discv4.
    #[test]
    fn datagrams_over_1280_bytes_are_dropped_before_classification() {
        let at_limit = hashed_datagram(1280);
        assert_eq!(
            datagram_protocol(&at_limit),
            Some(DiscoveryProtocol::Discv4)
        );
        assert_eq!(
            datagram_protocol(&[0; 1280]),
            Some(DiscoveryProtocol::Discv5)
        );

        let over_limit = hashed_datagram(1281);
        assert!(is_discv4_packet(&over_limit));
        assert_eq!(datagram_protocol(&over_limit), None);
        assert_eq!(datagram_protocol(&[0; 1281]), None);
    }

    #[test]
    fn cold_ramp_discovery_lookup_interval_scales_with_peer_completion() {
        assert_eq!(
            discovery_lookup_interval_for_completion(0.0),
            Duration::from_millis(COLD_RAMP_LOOKUP_FAST_MS)
        );
        assert_eq!(
            discovery_lookup_interval_for_completion(0.49),
            Duration::from_millis(COLD_RAMP_LOOKUP_FAST_MS)
        );
        assert_eq!(
            discovery_lookup_interval_for_completion(0.50),
            Duration::from_millis(COLD_RAMP_LOOKUP_MEDIUM_MS)
        );
        assert_eq!(
            discovery_lookup_interval_for_completion(0.74),
            Duration::from_millis(COLD_RAMP_LOOKUP_MEDIUM_MS)
        );
        // At >= 75% peer completion, reverts cleanly to the standard easing curve.
        assert_eq!(
            discovery_lookup_interval_for_completion(0.75),
            lookup_interval_function(
                0.75,
                ITERATIVE_LOOKUP_INITIAL_MS,
                ITERATIVE_LOOKUP_INTERVAL_MS
            )
        );
        assert_eq!(
            discovery_lookup_interval_for_completion(1.0),
            Duration::from_millis(10_000)
        );
        // Non-finite and out-of-range inputs are clamped cleanly instead of returning 0 ms.
        assert_eq!(
            discovery_lookup_interval_for_completion(f64::NAN),
            Duration::from_millis(10_000)
        );
        assert_eq!(
            discovery_lookup_interval_for_completion(-0.5),
            Duration::from_millis(COLD_RAMP_LOOKUP_FAST_MS)
        );
        assert_eq!(
            discovery_lookup_interval_for_completion(2.0),
            Duration::from_millis(10_000)
        );
    }
}
