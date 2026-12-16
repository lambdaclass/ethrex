use crate::{
    discovery::{
        MAX_DISCOVERY_PACKET_SIZE,
        codec::{IngressDatagram, MAX_BUFFERED_DISCOVERY_PACKETS},
        ip_predictor::IpPredictor,
    },
    discv4::{
        messages::Packet as Discv4Packet,
        server::{Discv4Message, Discv4State},
    },
    discv5::{
        messages::{Packet as Discv5Packet, PacketCodecError},
        server::{Discv5Message, Discv5State, update_local_ip},
    },
    peer_table::{DiscoveryProtocol, PeerTable, PeerTableServerProtocol as _},
    types::{Node, NodeRecord, SharedLocalNode},
};
use ethrex_common::types::ForkId;
use ethrex_common::utils::keccak;
use futures::{Stream, StreamExt};
use secp256k1::SecretKey;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{
        Actor, ActorRef, ActorStart as _, Context, Handler, send_after, send_interval,
        send_message_on, spawn_listener,
    },
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::net::UdpSocket;
use tokio::sync::{Semaphore, watch};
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
    #[error(transparent)]
    RlpDecode(#[from] ethrex_rlp::error::RLPDecodeError),
    #[error("Outbound discovery packet of {0} bytes exceeds the maximum datagram size")]
    OversizedPacket(usize),
}

#[protocol]
pub trait DiscoveryServerProtocol: Send + Sync {
    fn raw_packet(&self, packet: IngressDatagram, from: SocketAddr) -> Result<(), ActorError>;
    fn revalidate_v4(&self) -> Result<(), ActorError>;
    fn revalidate_v5(&self) -> Result<(), ActorError>;
    fn lookup_v4(&self) -> Result<(), ActorError>;
    fn lookup_v5(&self) -> Result<(), ActorError>;
    fn enr_lookup(&self) -> Result<(), ActorError>;
    fn prune(&self) -> Result<(), ActorError>;
    fn shutdown(&self) -> Result<(), ActorError>;
}

pub struct DiscoveryServer {
    pub local_node: Node,
    pub local_node_record: NodeRecord,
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
    /// Live-updated local node identity shared with the RPC layer.
    pub shared_local_node: SharedLocalNode,
    /// Current EIP-2124 fork id, published by the network layer. `None` inside the
    /// channel means the chain could not supply one yet.
    ///
    /// Discovery does not read this from storage: the network layer decides what this
    /// node announces about itself, and discovery only republishes. Without a refresh
    /// the `eth` ENR entry goes stale the moment the chain crosses a fork, and geth's
    /// dial-candidate filter (`NewNodeFilter`) drops us outright.
    pub(crate) fork_id: watch::Receiver<Option<ForkId>>,
    /// Ingress permits bounding the received datagrams outstanding at once.
    pub(crate) ingress_permits: Arc<Semaphore>,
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
    /// Starts the discovery actor, advertising `local_node_record` as this
    /// node's ENR.
    #[expect(
        clippy::too_many_arguments,
        reason = "caller-supplied values; bundling them would only hide the call site"
    )]
    pub async fn spawn(
        local_node: Node,
        local_node_record: NodeRecord,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        peer_table: PeerTable,
        bootnodes: Vec<Node>,
        config: DiscoveryConfig,
        shared_local_node: SharedLocalNode,
        fork_id: watch::Receiver<Option<ForkId>>,
    ) -> Result<(), DiscoveryServerError> {
        Self::spawn_with_ingress_permits(
            local_node,
            local_node_record,
            signer,
            udp_socket,
            peer_table,
            bootnodes,
            config,
            shared_local_node,
            fork_id,
            Arc::new(Semaphore::new(MAX_BUFFERED_DISCOVERY_PACKETS)),
        )
        .await
        .map(|_| ())
    }

    /// Starts the discovery actor with an externally owned ingress permit pool, so
    /// the caller can observe how many received datagrams are outstanding.
    #[expect(
        clippy::too_many_arguments,
        reason = "caller-supplied values; bundling them would only hide the call site"
    )]
    pub async fn spawn_with_ingress_permits(
        local_node: Node,
        local_node_record: NodeRecord,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        peer_table: PeerTable,
        bootnodes: Vec<Node>,
        config: DiscoveryConfig,
        shared_local_node: SharedLocalNode,
        fork_id: watch::Receiver<Option<ForkId>>,
        ingress_permits: Arc<Semaphore>,
    ) -> Result<ActorRef<DiscoveryServer>, DiscoveryServerError> {
        debug!("Starting discovery server");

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

        let ip_override_locked = config.nat_extip_set;
        let mut server = Self {
            local_node: local_node.clone(),
            local_node_record,
            signer,
            udp_socket: udp_socket.clone(),
            peer_table: peer_table.clone(),
            ip_predictor: IpPredictor::default(),
            ip_override_locked,
            config,
            discv4,
            discv5,
            shared_local_node,
            fork_id,
            ingress_permits,
        };

        // Ping the discv4 bootnodes the table admitted, at the endpoint it holds for
        // them. One that cannot be reached does not stop the others or the server.
        if server.discv4.is_some() {
            for bootnode in &bootnodes {
                let Some(contact) = peer_table.get_contact(bootnode.node_id()).await? else {
                    continue;
                };
                if let Err(err) = server.discv4_send_ping(&contact.node).await {
                    warn!(%bootnode, ?err, "Could not ping a bootnode");
                }
            }
        }

        Ok(server.start())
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

        // Set up the bounded UDP listener: the codec admits a datagram only while one
        // of the ingress permits is free, and each admitted datagram keeps its permit
        // until its handler finishes, so the actor mailbox never holds more than
        // `MAX_BUFFERED_DISCOVERY_PACKETS` datagrams.
        let codec = DiscriminatingCodec::with_permits(self.ingress_permits.clone());
        spawn_listener(
            ctx.clone(),
            ingress_stream(self.udp_socket.clone(), codec)
                .map(|(packet, from)| discovery_server_protocol::RawPacket { packet, from }),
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
        self.handle_ingress_datagram(msg.packet, msg.from).await;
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

    /// Routes one admitted datagram, holding its ingress permit until routing has
    /// finished so the permit bounds work in progress as well as queued work.
    pub(crate) async fn handle_ingress_datagram(
        &mut self,
        packet: IngressDatagram,
        from: SocketAddr,
    ) {
        let (data, permit) = packet.into_parts();

        self.route_packet(&data, from).await;

        drop(permit);
    }

    async fn route_packet(&mut self, data: &[u8], from: SocketAddr) {
        if is_discv4_packet(data) {
            self.route_to_discv4(data, from).await;
        } else {
            self.route_to_discv5(data, from).await;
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
        match Discv5Packet::decode(&self.local_node.node_id(), data) {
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
            for owner in discv4.expire_find_nodes(std::time::Instant::now()) {
                self.discv4_complete_lookup_query(owner, false);
            }
        }
        if let Some(discv5) = &mut self.discv5 {
            discv5.cleanup_stale_entries();
        }
        self.refresh_fork_id();
        if !self.ip_override_locked
            && let Some(ip) = self.ip_predictor.check_timeout()
        {
            self.apply_predicted_ip(ip, "timeout");
        }
        Ok(())
    }

    /// Feeds a correlated PONG observation into the external-address predictor:
    /// `source` is the UDP source the PONG came from and `reported` the address it
    /// says our PING came from. Nothing is collected while `--nat.extip` pins the
    /// address.
    pub(crate) fn observe_external_address(
        &mut self,
        source: IpAddr,
        reported: IpAddr,
        label: &str,
    ) {
        if self.ip_override_locked {
            return;
        }
        if let Some(ip) = self
            .ip_predictor
            .record(source, reported, self.local_node.ip)
        {
            self.apply_predicted_ip(ip, label);
        }
    }

    /// Refuses to send a datagram larger than either discovery protocol accepts.
    pub(crate) fn ensure_outbound_size(buf: &[u8]) -> Result<(), DiscoveryServerError> {
        if buf.len() > MAX_DISCOVERY_PACKET_SIZE {
            return Err(DiscoveryServerError::OversizedPacket(buf.len()));
        }
        Ok(())
    }

    /// `source` names the protocol/path that produced the winning vote
    /// ("discv4", "discv5", or "timeout"), purely for the convergence log line.
    ///
    /// `winning_ip` is public: the predictor only counts public observations, so a
    /// locally detected private address is never replaced by another private one.
    /// The shared identity is updated only after the record was re-signed.
    #[allow(clippy::expect_used)]
    pub fn apply_predicted_ip(&mut self, winning_ip: IpAddr, source: &str) {
        if self.ip_override_locked {
            return;
        }
        let winning_ip = winning_ip.to_canonical();
        if winning_ip == self.local_node.ip.to_canonical() {
            return;
        }
        if !crate::discovery::address::same_family(winning_ip, self.local_node.ip) {
            warn!(
                predicted_ip = %winning_ip,
                local_ip = %self.local_node.ip,
                "Predicted external IP has different address family than local IP, ignoring"
            );
            return;
        }
        let old_ip = self.local_node.ip;
        match update_local_ip(
            &mut self.local_node,
            &mut self.local_node_record,
            &self.signer,
            winning_ip,
        ) {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => {
                error!(%winning_ip, %err, "Failed to re-sign ENR for IP update");
                return;
            }
        }
        info!(
            source,
            %old_ip,
            new_ip = %winning_ip,
            "External IP detected via PONG voting, updating local ENR"
        );
        // Propagate to the shared Arc so RPC and shutdown see the current identity.
        let mut guard = self
            .shared_local_node
            .write()
            .expect("shared_local_node poisoned");
        guard.node = self.local_node.clone();
        guard.record = self.local_node_record.clone();
    }

    pub(crate) async fn get_lookup_interval(&self) -> Duration {
        let peer_completion = self
            .peer_table
            .target_peers_completion()
            .await
            .unwrap_or_default();
        lookup_interval_function(
            peer_completion,
            ITERATIVE_LOOKUP_INITIAL_MS,
            ITERATIVE_LOOKUP_INTERVAL_MS,
        )
    }
    /// Republish the ENR when the network layer reports a new fork id.
    ///
    /// `has_changed` is only true once per send, so a steady chain costs a flag check
    /// per tick. A closed channel means the network layer is gone, which is shutdown,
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
        match self.local_node_record.set_fork_id(fork_id, &self.signer) {
            Ok(()) => {
                info!(
                    seq = self.local_node_record.seq,
                    "Chain crossed a fork; republished the local ENR with the new fork id"
                );
                // Mirror the re-signed record into the shared identity, as
                // apply_predicted_ip does: RPC serves the record from there, and
                // without this it would keep answering with the pre-fork ENR.
                let mut guard = self
                    .shared_local_node
                    .write()
                    .expect("shared_local_node poisoned");
                guard.record = self.local_node_record.clone();
            }
            // A record we cannot sign is worth surfacing: peers that require an `eth`
            // entry keep skipping us until this succeeds.
            Err(e) => warn!(error = ?e, "Could not set the new fork id on the local ENR"),
        }
    }
}

/// The bounded stream of admitted datagrams received on `socket`.
///
/// Receive errors are logged and skipped; rejected and dropped datagrams never
/// appear. Each item keeps one of `codec`'s ingress permits until it is dropped.
pub fn ingress_stream(
    socket: Arc<UdpSocket>,
    codec: DiscriminatingCodec,
) -> impl Stream<Item = (IngressDatagram, SocketAddr)> + Send + 'static {
    UdpFramed::new(socket, codec).filter_map(|result| async move {
        match result {
            Ok(admitted) => Some(admitted),
            Err(e) => {
                debug!(error=?e, "Error receiving packet in discovery server");
                None
            }
        }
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
        local_node_record: NodeRecord,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        peer_table: PeerTable,
    ) -> Self {
        use crate::types::LocalNode;
        use std::sync::{Arc, RwLock};
        let shared_local_node = Arc::new(RwLock::new(LocalNode {
            node: local_node.clone(),
            record: local_node_record.clone(),
        }));
        Self {
            local_node,
            local_node_record,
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
            shared_local_node,
            // Tests drive the ENR directly; there is no publisher to listen to. The
            // sender is dropped, so `has_changed` errs and the refresh is a no-op.
            fork_id: watch::channel(None).1,
            ingress_permits: Arc::new(Semaphore::new(MAX_BUFFERED_DISCOVERY_PACKETS)),
        }
    }

    /// Like [`Self::new_for_discv5_test`], with discv4 enabled as well.
    pub fn new_for_dual_protocol_test(
        local_node: Node,
        local_node_record: NodeRecord,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        peer_table: PeerTable,
    ) -> Self {
        let mut server = Self::new_for_discv5_test(
            local_node,
            local_node_record,
            signer,
            udp_socket,
            peer_table,
        );
        server.config.discv4_enabled = true;
        server.discv4 = Some(Discv4State::default());
        server
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        peer_table::{PeerTableServer, TARGET_PEERS},
        types::{INITIAL_ENR_SEQ, LocalNode},
    };
    use ethrex_common::H256;
    use secp256k1::SecretKey;
    use std::{
        net::Ipv4Addr,
        sync::{Arc, RwLock},
    };
    use tokio::net::UdpSocket;

    async fn make_server(ip: IpAddr, ip_override_locked: bool) -> DiscoveryServer {
        let signer = SecretKey::new(&mut rand::rngs::OsRng);
        let pubkey = crate::utils::public_key_from_signing_key(&signer);
        let local_node = Node::new(ip, 30303, 30303, pubkey);
        let local_node_record =
            NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &signer).unwrap();
        let shared_local_node = Arc::new(RwLock::new(LocalNode {
            node: local_node.clone(),
            record: local_node_record.clone(),
        }));
        let udp_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, {
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap()
        });
        DiscoveryServer {
            local_node,
            local_node_record,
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
            shared_local_node,
            ingress_permits: Arc::new(Semaphore::new(MAX_BUFFERED_DISCOVERY_PACKETS)),
        }
    }

    /// apply_predicted_ip from unspecified -> public must update local_node, bump ENR seq,
    /// and propagate the new identity into the shared Arc.
    #[tokio::test]
    async fn apply_predicted_ip_updates_shared_arc() {
        let unspecified = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let public_ip: IpAddr = "1.2.3.4".parse().unwrap();

        let mut server = make_server(unspecified, false).await;
        let original_seq = server.local_node_record.seq;

        server.apply_predicted_ip(public_ip, "test");

        assert_eq!(
            server.local_node.ip, public_ip,
            "local_node.ip must be updated"
        );
        assert!(
            server.local_node_record.seq > original_seq,
            "ENR seq must be bumped"
        );

        let guard = server.shared_local_node.read().unwrap();
        assert_eq!(
            guard.node.ip, public_ip,
            "shared Arc node.ip must be updated"
        );
        assert_eq!(
            guard.record.seq, server.local_node_record.seq,
            "shared Arc record.seq must match"
        );
    }

    /// With ip_override_locked=true (--nat.extip set), apply_predicted_ip is a no-op.
    #[tokio::test]
    async fn apply_predicted_ip_noop_when_locked() {
        let unspecified = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let public_ip: IpAddr = "1.2.3.4".parse().unwrap();

        let mut server = make_server(unspecified, true).await;
        let original_seq = server.local_node_record.seq;

        server.apply_predicted_ip(public_ip, "test");

        assert_eq!(
            server.local_node.ip, unspecified,
            "local_node.ip must not change when locked"
        );
        assert_eq!(
            server.local_node_record.seq, original_seq,
            "ENR seq must not change when locked"
        );

        let guard = server.shared_local_node.read().unwrap();
        assert_eq!(
            guard.node.ip, unspecified,
            "shared Arc must not be updated when locked"
        );
    }

    /// A discv4 PING from `remote_key`, as it arrives from `from` at `to`.
    fn discv4_ping_datagram(
        remote_key: &SecretKey,
        from: SocketAddr,
        to: SocketAddr,
    ) -> bytes::BytesMut {
        use crate::{
            discv4::messages::{Message, PingMessage},
            types::Endpoint,
            utils::get_msg_expiration_from_seconds,
        };
        let endpoint = |addr: SocketAddr| Endpoint {
            ip: addr.ip(),
            udp_port: addr.port(),
            tcp_port: addr.port(),
        };
        let ping = Message::Ping(PingMessage::new(
            endpoint(from),
            endpoint(to),
            get_msg_expiration_from_seconds(20),
        ));
        let mut buf = bytes::BytesMut::new();
        ping.encode_with_header(&mut buf, remote_key);
        buf
    }

    #[tokio::test]
    async fn ingress_holds_permit() {
        let signer = SecretKey::from_slice(&[3u8; 32]).unwrap();
        let local_node = Node::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        );
        let local_node_record =
            NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &signer).unwrap();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let local_addr = socket.local_addr().unwrap();
        let remote_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let remote_addr = remote_socket.local_addr().unwrap();
        let peer_table = PeerTableServer::spawn(local_node.node_id(), TARGET_PEERS, {
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap()
        });
        let mut server = DiscoveryServer::new_for_dual_protocol_test(
            local_node,
            local_node_record,
            signer,
            socket,
            peer_table,
        );

        let permits = Arc::new(Semaphore::new(1));
        let mut codec = DiscriminatingCodec::with_permits(permits.clone());
        let remote_key = SecretKey::from_slice(&[4u8; 32]).unwrap();
        let mut wire = discv4_ping_datagram(&remote_key, remote_addr, local_addr);
        let datagram = codec
            .decode_datagram(&mut wire)
            .expect("a valid PING must be admitted");
        assert_eq!(permits.available_permits(), 0);

        let routing = server.handle_ingress_datagram(datagram, remote_addr);
        tokio::pin!(routing);
        // Routing a PING from an unknown node awaits the peer table, which cannot
        // run before this single-threaded test yields: the first poll stops there.
        assert!(
            futures::poll!(&mut routing).is_pending(),
            "INGRESS_PERMIT_LIFETIME: routing must reach its peer-table round trip"
        );
        assert_eq!(
            permits.available_permits(),
            0,
            "INGRESS_PERMIT_LIFETIME: the permit must be held while routing is in progress"
        );
        routing.await;
        assert_eq!(
            permits.available_permits(),
            1,
            "INGRESS_PERMIT_LIFETIME: the permit must return once routing has finished"
        );

        // The PING was answered with a PONG.
        let mut buf = [0u8; 1280];
        let (len, _) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            remote_socket.recv_from(&mut buf),
        )
        .await
        .expect("a PONG must arrive")
        .unwrap();
        let pong = crate::discv4::messages::Packet::decode(&buf[..len]).unwrap();
        assert!(matches!(
            pong.get_message(),
            crate::discv4::messages::Message::Pong(_)
        ));
    }

    #[tokio::test]
    async fn startup_pings_only_admitted_bootnodes_and_survives_a_failed_ping() {
        let signer = SecretKey::from_slice(&[7u8; 32]).unwrap();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = socket.local_addr().unwrap();
        let local_node = Node::new(
            addr.ip(),
            addr.port(),
            addr.port(),
            crate::utils::public_key_from_signing_key(&signer),
        );
        let record = NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &signer).unwrap();
        let shared = Arc::new(RwLock::new(LocalNode {
            node: local_node.clone(),
            record: record.clone(),
        }));
        let peer_table = PeerTableServer::spawn(local_node.node_id(), TARGET_PEERS, {
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap()
        });
        let bootnode = |seed: u8, addr: SocketAddr| {
            let key = SecretKey::from_slice(&[seed; 32]).unwrap();
            let public_key = crate::utils::public_key_from_signing_key(&key);
            Node::new(addr.ip(), addr.port(), addr.port(), public_key)
        };
        let reachable = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let bootnodes = vec![
            // Documentation space: refused by admission, and unreachable from loopback.
            bootnode(8, "192.0.2.1:30303".parse().unwrap()),
            // Admitted, but a socket bound to loopback cannot send to it.
            bootnode(9, "1.1.1.1:30303".parse().unwrap()),
            bootnode(10, reachable.local_addr().unwrap()),
        ];
        let config = DiscoveryConfig {
            discv4_enabled: true,
            discv5_enabled: false,
            nat_extip_set: false,
        };
        DiscoveryServer::spawn(
            local_node,
            record,
            signer,
            socket,
            peer_table.clone(),
            bootnodes,
            config,
            shared,
            watch::channel(None).1,
        )
        .await
        .expect("an unreachable bootnode must not stop discovery");
        assert!(
            peer_table
                .get_contact(bootnode(8, "192.0.2.1:30303".parse().unwrap()).node_id())
                .await
                .unwrap()
                .is_none()
        );
        let mut buf = [0u8; 1280];
        let (len, _) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reachable.recv_from(&mut buf),
        )
        .await
        .expect("the admitted bootnode must be pinged")
        .unwrap();
        let ping = crate::discv4::messages::Packet::decode(&buf[..len]).unwrap();
        assert!(matches!(
            ping.get_message(),
            crate::discv4::messages::Message::Ping(_)
        ));
    }

    #[tokio::test]
    async fn oversized_outbound_datagrams_are_refused() {
        assert!(DiscoveryServer::ensure_outbound_size(&[0u8; MAX_DISCOVERY_PACKET_SIZE]).is_ok());
        assert!(matches!(
            DiscoveryServer::ensure_outbound_size(&[0u8; MAX_DISCOVERY_PACKET_SIZE + 1]),
            Err(DiscoveryServerError::OversizedPacket(_))
        ));
    }

    #[tokio::test]
    async fn locked_address_collects_no_observations() {
        let mut server = make_server("10.0.0.2".parse().unwrap(), true).await;
        for i in 0..20u8 {
            server.observe_external_address(
                IpAddr::V4(Ipv4Addr::new(8, 8, i, 1)),
                "81.2.69.160".parse().unwrap(),
                "test",
            );
        }
        assert_eq!(server.ip_predictor.voter_count(), 0);
        assert_eq!(server.local_node.ip, "10.0.0.2".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn a_public_quorum_upgrades_a_private_start_once() {
        let mut server = make_server("10.0.0.2".parse().unwrap(), false).await;
        let original_seq = server.local_node_record.seq;
        let public: IpAddr = "81.2.69.160".parse().unwrap();
        for i in 0..crate::discovery::ip_predictor::IP_VOTE_THRESHOLD {
            let third = u8::try_from(i).unwrap();
            server.observe_external_address(
                IpAddr::V4(Ipv4Addr::new(8, 8, third, 1)),
                public,
                "test",
            );
        }
        assert_eq!(server.local_node.ip, public);
        assert_eq!(server.local_node_record.seq, original_seq + 1);
        assert!(server.local_node_record.verify_signature());
        assert_eq!(server.shared_local_node.read().unwrap().node.ip, public);
    }
}
