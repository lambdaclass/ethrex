use crate::{
    discovery::ip_predictor::IpPredictor,
    discv4::{
        messages::Packet as Discv4Packet,
        server::{Discv4Message, Discv4State},
    },
    discv5::{
        messages::{Packet as Discv5Packet, PacketCodecError},
        server::{Discv5Message, Discv5State, update_local_ip},
    },
    peer_filter::PeerFilter,
    types::{Node, NodeRecord, SharedLocalNode},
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
        Actor, ActorRef, ActorStart as _, Context, Handler, Response, send_after, send_interval,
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
use tokio::sync::watch;
use tokio_util::udp::UdpFramed;
use tracing::{debug, error, info, trace, warn};

use super::{
    DiscoveryConfig,
    codec::DiscriminatingCodec,
    contact_table::ContactTable,
    contact_table::DiscoveryProtocol,
    contact_table::PeerEvent,
    lookup_interval_function,
    query::{
        FindNodesError, FindNodesRequest, FindNodesResult, NodePredicate, QUERY_TICK_INTERVAL,
    },
};
use std::sync::OnceLock;
use tokio::sync::oneshot;

/// Minimum packet size for a valid discv4 packet.
/// hash (32) + signature (65) + type (1) = 98 bytes
const DISCV4_MIN_PACKET_SIZE: usize = 98;

// Shared constants
const REVALIDATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const PRUNE_INTERVAL: Duration = Duration::from_secs(5);

/// Lookup interval bounds for iterative lookups. Each iterative lookup
/// generates ~16 FindNode messages (vs 1 in the old approach), so we use
/// longer intervals to produce similar per-second traffic.
const ITERATIVE_LOOKUP_INITIAL_MS: f64 = 500.0; // 6 FindNode/sec at startup (alpha=3 × 2 ticks/sec)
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
    Actor(#[from] ActorError),
    #[error("Internal error {0}")]
    InternalError(String),
    #[error("Cryptography Error {0}")]
    CryptographyError(String),
    #[error(transparent)]
    RlpDecode(#[from] ethrex_rlp::error::RLPDecodeError),
}

#[protocol]
pub trait DiscoveryServerProtocol: Send + Sync {
    fn raw_packet(&self, data: BytesMut, from: SocketAddr) -> Result<(), ActorError>;
    /// Report something that happened to the consumer's relationship with a
    /// peer. See [`PeerEvent`] for what each variant does.
    fn record_peer_event(&self, node_id: H256, event: PeerEvent) -> Result<(), ActorError>;
    fn revalidate_v4(&self) -> Result<(), ActorError>;
    fn revalidate_v5(&self) -> Result<(), ActorError>;
    fn lookup_v4(&self) -> Result<(), ActorError>;
    fn lookup_v5(&self) -> Result<(), ActorError>;
    fn enr_lookup(&self) -> Result<(), ActorError>;
    fn prune(&self) -> Result<(), ActorError>;
    fn shutdown(&self) -> Result<(), ActorError>;
    /// Start a predicate query. Answered on the request's own reply channel,
    /// since the answer only exists several NODES messages later.
    fn find_nodes(&self, request: FindNodesRequest) -> Result<(), ActorError>;
    /// Expire silent requests and deadlines of running predicate queries.
    fn query_tick(&self) -> Result<(), ActorError>;
    /// Ask a known discv5 contact for its current ENR.
    fn refresh_enr(&self, node_id: H256) -> Result<(), ActorError>;

    /// The next node worth dialing, or `None` when nothing in the pool is
    /// eligible right now.
    fn next_dial_candidate(&self) -> Response<Option<Node>>;
    /// Every cached record that passes `predicate`, from contacts the
    /// consumer could dial.
    fn records_matching(&self, predicate: NodePredicate) -> Response<Vec<NodeRecord>>;
}

/// The consumer's handle on a discovery server.
///
/// Discovery is started after the context that reaches it, and is not started
/// at all when p2p is disabled, so the handle is filled in once the server is
/// up and is inert until then.
///
/// Discovery never calls back into its consumer, which is what keeps two
/// actors with sequential mailboxes from deadlocking on each other. Most
/// messages across this boundary are casts; the two requests answer straight
/// from the contact table, and a predicate query answers on a oneshot channel
/// the caller owns.
#[derive(Clone, Debug, Default)]
pub struct DiscoveryHandle(Arc<OnceLock<ActorRef<DiscoveryServer>>>);

impl DiscoveryHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish the running server to every clone of this handle. A second call
    /// is ignored, and reported as `false`.
    pub fn set(&self, server: ActorRef<DiscoveryServer>) -> bool {
        self.0.set(server).is_ok()
    }

    /// Casts are dropped on the floor while discovery is down: there is no
    /// contact table to record them in, and no later moment at which replaying
    /// them would mean anything.
    fn server(&self) -> Option<&ActorRef<DiscoveryServer>> {
        self.0.get()
    }

    /// Report something that happened to a peer. See [`PeerEvent`]: these are
    /// events, not a state machine, and `Rejected` is only ever reported for an
    /// attempt that never became a connection.
    pub fn record_peer_event(&self, node_id: H256, event: PeerEvent) {
        if let Some(server) = self.server() {
            let _ = server.record_peer_event(node_id, event);
        }
    }

    /// Ask discovery to drop the contacts it has written off, so replacements
    /// waiting in the k-buckets get promoted.
    pub fn prune(&self) {
        if let Some(server) = self.server() {
            let _ = server.prune();
        }
    }

    /// The next node discovery thinks is worth dialing. `None` when discovery
    /// is down, has nothing eligible, or the request failed.
    pub async fn next_dial_candidate(&self) -> Option<Node> {
        let server = self.server()?;
        server
            .next_dial_candidate()
            .await
            .inspect_err(|e| debug!(err=?e, "Failed to ask discovery for a dial candidate"))
            .ok()
            .flatten()
    }

    /// Walk the discv5 network for nodes whose ENR passes `predicate`, and
    /// return once `want` of them have answered one of the walk's FINDNODEs,
    /// or at `timeout` (capped at [`MAX_QUERY_TIMEOUT`](super::query::MAX_QUERY_TIMEOUT))
    /// with what was found.
    ///
    /// A match counts only once its node answers us, which keeps dead records
    /// out; see [`FindNodesResult`] for how the query went. Nodes the consumer
    /// is connected to, or has turned down, never match. `predicate` runs on
    /// every record the walk sees, inside the discovery server's loop, so keep
    /// it cheap.
    ///
    /// At most [`MAX_ACTIVE_QUERIES`](super::query::MAX_ACTIVE_QUERIES) run at
    /// once; another is refused with
    /// [`FindNodesError::TooManyQueries`] rather than queued. Dropping the
    /// returned future abandons the query.
    ///
    /// A `want` of zero asks for nothing: it goes through the same checks as
    /// any other query, slot cap included, and one that runs finishes
    /// [`QueryOutcome::Satisfied`](super::QueryOutcome::Satisfied) at once,
    /// with no records and no FINDNODE sent.
    pub async fn find_nodes(
        &self,
        predicate: impl Fn(&NodeRecord) -> bool + Send + 'static,
        want: usize,
        timeout: Duration,
    ) -> Result<FindNodesResult, FindNodesError> {
        let server = self.server().ok_or(FindNodesError::NotRunning)?;
        let (reply, answer) = oneshot::channel();
        server
            .find_nodes(FindNodesRequest {
                predicate: Box::new(predicate),
                want,
                timeout,
                reply,
            })
            .map_err(|_| FindNodesError::NotRunning)?;
        // A dropped sender means the server stopped with the query running.
        answer.await.map_err(|_| FindNodesError::NotRunning)?
    }

    /// Every record discovery already holds that passes `predicate`, from
    /// contacts the consumer is not connected to and has not turned down. For
    /// dialing known matches before walking the network for more. Empty when
    /// discovery is down or the request failed.
    pub async fn records_matching(
        &self,
        predicate: impl Fn(&NodeRecord) -> bool + Send + 'static,
    ) -> Vec<NodeRecord> {
        let Some(server) = self.server() else {
            return Vec::new();
        };
        server
            .records_matching(Box::new(predicate))
            .await
            .inspect_err(|e| debug!(err=?e, "Failed to ask discovery for matching records"))
            .unwrap_or_default()
    }

    /// Ask a known discv5 contact for its current ENR. Any newer record lands
    /// in the contact table and goes through the [`PeerFilter`] like any other.
    pub fn refresh_enr(&self, node_id: H256) {
        if let Some(server) = self.server() {
            let _ = server.refresh_enr(node_id);
        }
    }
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
    /// Everything known about nodes we have merely heard of. Plain state: the
    /// handlers below all run inside this actor, so they reach it directly.
    pub(crate) contacts: ContactTable,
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
}

impl std::fmt::Debug for DiscoveryServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscoveryServer")
            .field("local_node", &self.local_node)
            .field("contacts", &self.contacts)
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
    /// this node's ENR, and returns a handle on the running server.
    ///
    /// `local_node` stays live: the server serves whatever the slot holds when
    /// a packet goes out, and writes its own changes (IP voting, fork id) back
    /// into it, so the caller keeps a clone to read or edit the record.
    /// `signer` must be the key that record is signed with.
    ///
    /// `filter` is what this consumer requires of a discovered peer: every ENR
    /// discovery sees is judged by it. A contact discovered without an ENR is
    /// never screened and stays dialable, so bootnodes are usable before they
    /// have published anything.
    pub async fn spawn(
        local_node: SharedLocalNode,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        filter: Box<dyn PeerFilter>,
        bootnodes: Vec<Node>,
        config: DiscoveryConfig,
        fork_id: watch::Receiver<Option<ForkId>>,
    ) -> Result<ActorRef<DiscoveryServer>, DiscoveryServerError> {
        debug!("Starting discovery server");

        let local_node_id = local_node.load().node.node_id();
        let mut contacts = ContactTable::new(local_node_id, config.target_peers, filter);

        let discv4 = if config.discv4_enabled {
            info!(
                protocol = "discv4",
                count = bootnodes.len(),
                "Adding bootnodes"
            );
            contacts
                .new_contacts(bootnodes.clone(), DiscoveryProtocol::Discv4)
                .await;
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
            contacts
                .new_contacts(bootnodes.clone(), DiscoveryProtocol::Discv5)
                .await;
            Some(Discv5State::default())
        } else {
            None
        };

        let ip_override_locked = config.nat_extip_set;
        let mut server = Self {
            local_node,
            local_node_id,
            signer,
            udp_socket: udp_socket.clone(),
            contacts,
            ip_predictor: IpPredictor::default(),
            ip_override_locked,
            config,
            discv4,
            discv5,
            fork_id,
        };

        // Ping discv4 bootnodes
        if server.discv4.is_some() {
            for bootnode in &bootnodes {
                server.discv4_send_ping(bootnode).await?;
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
        let interval = self.get_lookup_interval();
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
        let interval = self.get_lookup_interval();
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
        let interval = self.get_lookup_interval();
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
    async fn handle_record_peer_event(
        &mut self,
        msg: discovery_server_protocol::RecordPeerEvent,
        _ctx: &Context<Self>,
    ) {
        self.contacts.record_peer_event(msg.node_id, msg.event);
    }

    #[request_handler]
    async fn handle_next_dial_candidate(
        &mut self,
        _msg: discovery_server_protocol::NextDialCandidate,
        _ctx: &Context<Self>,
    ) -> Option<Node> {
        self.contacts.next_dial_candidate()
    }

    #[request_handler]
    async fn handle_records_matching(
        &mut self,
        msg: discovery_server_protocol::RecordsMatching,
        _ctx: &Context<Self>,
    ) -> Vec<NodeRecord> {
        self.contacts.records_matching(&*msg.predicate)
    }

    #[send_handler]
    async fn handle_find_nodes(
        &mut self,
        msg: discovery_server_protocol::FindNodes,
        ctx: &Context<Self>,
    ) {
        self.discv5_start_query(msg.request).await;
        self.arm_query_tick(ctx);
    }

    #[send_handler]
    async fn handle_query_tick(
        &mut self,
        _msg: discovery_server_protocol::QueryTick,
        ctx: &Context<Self>,
    ) {
        if let Some(discv5) = self.discv5.as_mut() {
            discv5.query_tick_armed = false;
        }
        self.discv5_tick_queries().await;
        self.arm_query_tick(ctx);
    }

    #[send_handler]
    async fn handle_refresh_enr(
        &mut self,
        msg: discovery_server_protocol::RefreshEnr,
        _ctx: &Context<Self>,
    ) {
        self.discv5_refresh_enr(msg.node_id).await;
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
        self.contacts.prune();
        if let Some(discv4) = &mut self.discv4 {
            let expiration = Duration::from_secs(crate::discv4::server::EXPIRATION_SECONDS);
            discv4
                .pending_find_node
                .retain(|_, sent_at| sent_at.elapsed() < expiration);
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
            Ok(local) => {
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
            // Peers keep dialing the old address until a later round succeeds.
            Err(err) => warn!(
                source,
                predicted_ip = %winning_ip,
                %err,
                "Could not update the local ENR with the predicted external IP"
            ),
        }
    }

    /// Schedule the next query tick while any predicate query runs. The tick
    /// stops by itself once none do, so an idle server pays nothing for it.
    fn arm_query_tick(&mut self, ctx: &Context<Self>) {
        let Some(discv5) = self.discv5.as_mut() else {
            return;
        };
        if discv5.active_queries.is_empty() || discv5.query_tick_armed {
            return;
        }
        discv5.query_tick_armed = true;
        send_after(
            QUERY_TICK_INTERVAL,
            ctx.clone(),
            discovery_server_protocol::QueryTick,
        );
    }

    pub(crate) fn get_lookup_interval(&self) -> Duration {
        let peer_completion = self.contacts.peer_completion();
        lookup_interval_function(
            peer_completion,
            ITERATIVE_LOOKUP_INITIAL_MS,
            ITERATIVE_LOOKUP_INTERVAL_MS,
        )
    }
    /// Republish the ENR when the network layer reports a new fork id.
    ///
    /// `has_changed` is only true once per send, so a steady chain costs a flag check
    /// per tick. A fork id that could not be set is retried every tick until it is.
    /// A closed channel means the network layer is gone, which is shutdown,
    /// not an error worth logging every tick. A `None` in the channel is the seed for
    /// a chain that could not supply a fork id at startup; there is nothing to
    /// republish until the publisher replaces it.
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
            let mut next = current.clone();
            next.record.set_fork_id(fork_id.clone(), &self.signer)?;
            Ok(Some(next))
        });
        match updated {
            Ok(local) => {
                info!(
                    seq = local.record.seq,
                    "Chain crossed a fork; republished the local ENR with the new fork id"
                );
            }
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

/// Check if a packet is a discv4 packet by verifying the hash.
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
    /// The contact table this server owns, so a test can seed it before driving
    /// the handlers by hand.
    pub fn contacts_mut(&mut self) -> &mut ContactTable {
        &mut self.contacts
    }

    /// Starts a server built by [`Self::new_for_discv5_test`], timers and UDP
    /// listener included, and returns a handle on it, so a test outside this
    /// crate can run real nodes without depending on the actor runtime.
    pub fn start_for_test(self) -> DiscoveryHandle {
        let handle = DiscoveryHandle::new();
        handle.set(self.start());
        handle
    }

    /// Builds a DiscoveryServer suitable for unit tests of discv5 handlers.
    /// Only discv5 state is initialized; discv4 is disabled.
    /// Uses a dummy initial lookup interval.
    pub fn new_for_discv5_test(
        local_node: Node,
        local_node_record: NodeRecord,
        signer: SecretKey,
        udp_socket: Arc<UdpSocket>,
        filter: Box<dyn PeerFilter>,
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
            contacts: ContactTable::new(local_node_id, 10, filter),
            config: DiscoveryConfig {
                discv4_enabled: false,
                discv5_enabled: true,
                target_peers: 10,
                nat_extip_set: false,
            },
            discv4: None,
            discv5: Some(Discv5State::default()),
            ip_predictor: IpPredictor::default(),
            ip_override_locked: false,
            // Tests drive the ENR directly; there is no publisher to listen to. The
            // sender is dropped, so `has_changed` errs and the refresh is a no-op.
            fork_id: watch::channel(None).1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        peer_filter::AcceptAllFilter,
        peer_table::TARGET_PEERS,
        types::{INITIAL_ENR_SEQ, LocalNode},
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
        DiscoveryServer {
            local_node: SharedLocalNode::new(LocalNode {
                node: local_node,
                record: local_node_record,
            }),
            local_node_id,
            signer,
            udp_socket,
            contacts: ContactTable::new(local_node_id, TARGET_PEERS, Box::new(AcceptAllFilter)),
            config: DiscoveryConfig {
                discv4_enabled: false,
                discv5_enabled: false,
                target_peers: TARGET_PEERS,
                nat_extip_set: ip_override_locked,
            },
            discv4: None,
            discv5: None,
            ip_predictor: IpPredictor::default(),
            ip_override_locked,
            // No publisher in these tests; the dropped sender makes refresh a no-op.
            fork_id: tokio::sync::watch::channel(None).1,
        }
    }

    #[tokio::test]
    async fn an_unpublished_handle_is_inert() {
        // Every consumer holds this handle from the moment the P2P context is
        // built, which is before discovery starts and forever if p2p runs
        // without it. Casts must be dropped quietly and the one request must
        // answer `None` rather than wait for a server that may never arrive.
        let handle = DiscoveryHandle::new();

        for event in [
            PeerEvent::Connected,
            PeerEvent::Disconnected,
            PeerEvent::Rejected,
        ] {
            handle.record_peer_event(H256::repeat_byte(1), event);
        }
        handle.prune();

        assert!(handle.next_dial_candidate().await.is_none());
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
        let full = (0..300)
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
}
