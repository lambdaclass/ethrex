use crate::{
    discovery::{
        MAX_FINDNODE_RECORDS,
        address::DiscoveryEndpoint,
        admission::{ContactOrigin, VerifiedCandidate},
        lookup::{IterativeLookup, LOOKUP_ALPHA, LOOKUP_BUCKET_SIZE, LookupId},
    },
    discv5::{
        messages::{
            DISTANCES_PER_FIND_NODE_MSG, FindNodeMessage, Handshake, HandshakeAuthdata, Message,
            NodesMessage, Ordinary, Packet, PacketCodecError, PacketTrait as _, PingMessage,
            PongMessage, TalkResMessage, WhoAreYou, decrypt_message,
        },
        server::{
            Discv5Message, MAX_NODES_RESPONSES, MAX_REQUEST_ID_LEN, NodesOutcome, PendingChallenge,
        },
        session::{
            Session, accept_handshake, build_challenge_data, create_id_signature,
            derive_session_keys, handshake_record_pubkey,
        },
    },
    metrics::METRICS,
    peer_table::{DiscoveryProtocol, PeerTableServerProtocol as _, PingToken},
    rlpx::utils::compress_pubkey,
    types::{Node, NodeRecord},
    utils::distance,
};
use bytes::{Bytes, BytesMut};
use ethrex_common::H256;
use rand::{Rng, rngs::OsRng};
use secp256k1::{PublicKey, SecretKey, ecdsa::Signature};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use tracing::{debug, trace, warn};

use super::server::{DiscoveryServer, DiscoveryServerError};

/// Maximum number of ENRs per NODES message (limited by UDP packet size).
const MAX_ENRS_PER_MESSAGE: usize = 3;
/// Nodes not validated within this interval are candidates for revalidation. Half the
/// lifetime of an endpoint proof, so a reachable node proves itself again before the proof
/// it is protected by, and relayed on the strength of, expires.
const REVALIDATION_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60); // 6 hours
/// Minimum interval between WHOAREYOU packets to the same node at the same IP address.
const WHOAREYOU_RATE_LIMIT: Duration = Duration::from_secs(1);
/// Maximum number of WHOAREYOU packets sent globally per second.
const GLOBAL_WHOAREYOU_RATE_LIMIT: u32 = 100;
/// Largest logarithmic distance between two node ids.
const MAX_LOG_DISTANCE: u32 = 256;

impl DiscoveryServer {
    pub(crate) async fn discv5_handle_packet(
        &mut self,
        Discv5Message { packet, from }: Discv5Message,
    ) -> Result<(), DiscoveryServerError> {
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            match packet.header.flag {
                0x01 => METRICS_P2P.inc_discv5_incoming("WhoAreYou"),
                0x02 => METRICS_P2P.inc_discv5_incoming("Handshake"),
                _ => {}
            }
        }
        match packet.header.flag {
            0x00 => self.discv5_handle_ordinary(packet, from).await,
            0x01 => self.discv5_handle_who_are_you(packet, from).await,
            0x02 => self.discv5_handle_handshake(packet, from).await,
            f => {
                tracing::trace!(protocol = "discv5", "Unexpected flag {f}");
                Err(PacketCodecError::MalformedData.into())
            }
        }
    }

    #[allow(clippy::expect_used)]
    async fn discv5_handle_ordinary(
        &mut self,
        packet: Packet,
        addr: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        // Length-checked: a peer can send an ordinary packet with authdata of any length, and
        // reading the src-id before the session lookup must not panic on a short/empty authdata
        // (an unauthenticated single-packet DoS of the discv5 actor).
        let src_id = Ordinary::src_id(&packet)?;
        let endpoint = DiscoveryEndpoint::from_socket(addr);

        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        // Sessions are bound to the endpoint the handshake ran with, so a packet from
        // any other socket finds no session and is challenged afresh.
        let Some((ordinary, session)) =
            discv5.authenticate(&packet, src_id, endpoint, Instant::now())
        else {
            trace!(protocol = "discv5", from = %src_id, %addr, "No session the packet authenticates under, sending WhoAreYou");
            return self
                .discv5_send_who_are_you(packet.header.nonce, src_id, addr)
                .await;
        };

        tracing::trace!(protocol = "discv5", received = %ordinary.message, from = %src_id, %addr);

        self.discv5_handle_message(ordinary, addr, session.outbound_key)
            .await
    }

    #[allow(clippy::expect_used)]
    async fn discv5_handle_who_are_you(
        &mut self,
        packet: Packet,
        addr: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let endpoint = DiscoveryEndpoint::from_socket(addr);
        let whoareyou = WhoAreYou::decode(&packet)?;
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        let Some((node, message)) =
            discv5.take_challenged_message(&packet.header.nonce, endpoint, Instant::now())
        else {
            trace!(protocol = "discv5", %addr, "Ignoring a WhoAreYou that challenges no outstanding packet");
            return Ok(());
        };
        if let Message::Ping(ping) = &message
            && !self.discv5_is_ping_outstanding(&node, &ping.req_id).await?
        {
            trace!(protocol = "discv5", %addr, "Ignoring a WhoAreYou for a Ping that is over");
            return Ok(());
        }
        tracing::trace!(protocol = "discv5", received = "WhoAreYou", from = %node.node_id(), %addr);

        let challenge_data = build_challenge_data(
            &packet.masking_iv,
            &packet.header.static_header,
            &packet.header.authdata,
        );

        let ephemeral_key = SecretKey::new(&mut OsRng);
        let ephemeral_pubkey = ephemeral_key.public_key(secp256k1::SECP256K1).serialize();

        let Some(dest_pubkey) = compress_pubkey(node.public_key) else {
            return Err(DiscoveryServerError::CryptographyError(
                "Invalid public key".to_string(),
            ));
        };

        let session = derive_session_keys(
            &ephemeral_key,
            &dest_pubkey,
            &self.local_node.node_id(),
            &node.node_id(),
            &challenge_data,
            true,
        );

        let signature = create_id_signature(
            &self.signer,
            &challenge_data,
            &ephemeral_pubkey,
            &node.node_id(),
        );

        let record = (self.local_node_record.seq != whoareyou.enr_seq)
            .then(|| self.local_node_record.clone());
        let node_id = node.node_id();
        self.discv5_send_handshake(
            message,
            signature,
            &ephemeral_pubkey,
            node,
            record,
            &session,
        )
        .await?;
        // The keys become the session only once the peer answers under them; a working
        // session stays in place until then, and a handshake that never left stages none.
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        discv5.stage_session(node_id, endpoint, session, Instant::now());
        Ok(())
    }

    #[allow(clippy::expect_used)]
    async fn discv5_handle_handshake(
        &mut self,
        packet: Packet,
        addr: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let authdata = HandshakeAuthdata::decode(&packet.header.authdata)?;
        let src_id = authdata.src_id;
        let endpoint = DiscoveryEndpoint::from_socket(addr);

        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        let Some(PendingChallenge { challenge_data, .. }) =
            discv5.take_challenge(src_id, endpoint, Instant::now())
        else {
            trace!(protocol = "discv5", from = %src_id, %addr, "Received unexpected Handshake packet");
            return Ok(());
        };

        let eph_pubkey = PublicKey::from_slice(&authdata.eph_pubkey).map_err(|_| {
            DiscoveryServerError::CryptographyError("Invalid ephemeral pubkey".into())
        })?;

        // A supplied record must be the sender's own, validly signed, even when a
        // cached key would let the handshake verify without it.
        let record_pubkey = match &authdata.record {
            Some(record) => {
                let Some(pubkey) = handshake_record_pubkey(record, &src_id) else {
                    trace!(from = %src_id, "Handshake ENR is not a valid record of the sender");
                    return Ok(());
                };
                Some(pubkey)
            }
            None => None,
        };
        let src_pubkey = match self.peer_table.get_contact(src_id).await? {
            Some(contact) => compress_pubkey(contact.node.public_key),
            None => record_pubkey,
        };

        let Some(src_pubkey) = src_pubkey else {
            trace!(protocol = "discv5", from = %src_id, "Cannot verify handshake: unknown sender public key");
            return Ok(());
        };

        let Some(session) = accept_handshake(
            &authdata,
            &eph_pubkey,
            &src_pubkey,
            &challenge_data,
            &self.signer,
            &self.local_node.node_id(),
        )
        .map_err(|_| DiscoveryServerError::CryptographyError("Invalid signature format".into()))?
        else {
            trace!(protocol = "discv5", from = %src_id, "Handshake signature verification failed");
            return Ok(());
        };

        let mut encrypted = packet.encrypted_message.clone();
        decrypt_message(&session.inbound_key, &packet, &mut encrypted)?;
        let message = Message::decode(&encrypted)?;

        // The message authenticated under the new keys: only now does anything derived
        // from the handshake take effect, so a bad one leaves a working session alone.
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        discv5.insert_session(src_id, endpoint, session.clone(), Instant::now());
        trace!(protocol = "discv5", received = %message, from = %src_id, %addr, "Handshake completed");

        if let Some(record) = authdata.record {
            match VerifiedCandidate::from_verified_record(src_id, record) {
                Ok(candidate) => {
                    self.peer_table
                        .admit_discovery_batch(
                            ContactOrigin::direct(src_id, addr.ip()),
                            DiscoveryProtocol::Discv5,
                            vec![candidate],
                        )
                        .await?;
                }
                Err(Some(endpointless)) => {
                    self.peer_table
                        .refresh_known_records(vec![(src_id, *endpointless)])
                        .await?;
                }
                Err(None) => {}
            }
        }

        let ordinary = Ordinary { src_id, message };
        self.discv5_handle_message(ordinary, addr, session.outbound_key)
            .await?;
        self.discv5_ping_if_unproven(src_id, endpoint).await
    }

    /// PINGs a node that just completed a handshake from the endpoint its contact holds,
    /// unless that endpoint is already proven or a PING to it is outstanding. Its record
    /// is relayed to others only once the endpoint answered, so this asks at once rather
    /// than at the next revalidation, over the session just established.
    async fn discv5_ping_if_unproven(
        &mut self,
        node_id: H256,
        endpoint: DiscoveryEndpoint,
    ) -> Result<(), DiscoveryServerError> {
        let now = Instant::now();
        let Some(contact) = self.peer_table.get_contact(node_id).await? else {
            return Ok(());
        };
        if contact.endpoint() == endpoint
            && !contact.has_proven_endpoint(now)
            && !contact.has_pending_ping(DiscoveryProtocol::Discv5, now)
        {
            self.discv5_send_ping(&contact.node).await?;
        }
        Ok(())
    }

    pub(crate) async fn discv5_revalidate(&mut self) -> Result<(), DiscoveryServerError> {
        if let Some(contact) = self
            .peer_table
            .get_contact_to_revalidate(REVALIDATION_INTERVAL, DiscoveryProtocol::Discv5)
            .await?
            && let Err(e) = self.discv5_send_ping(&contact.node).await
        {
            trace!(protocol = "discv5", node = %contact.node.node_id(), err = ?e, "Failed to send revalidation PING");
        }
        Ok(())
    }

    #[allow(clippy::expect_used)]
    pub(crate) async fn discv5_lookup(&mut self) -> Result<(), DiscoveryServerError> {
        if self.discv5.is_none() {
            return Ok(());
        }

        // Remove finished lookups
        self.discv5
            .as_mut()
            .expect("discv5 state must exist")
            .active_lookups
            .retain(|l| !l.is_finished());

        // If a lookup is already active, advance it instead of starting a new
        // one. Lookups are timer-driven: each tick sends the next alpha queries.
        // Responses feed results into the lookup but don't trigger new queries,
        // which naturally throttles traffic.
        if !self
            .discv5
            .as_ref()
            .expect("discv5 state must exist")
            .active_lookups
            .is_empty()
        {
            return self.advance_v5_lookup().await;
        }

        let mut rng = OsRng;
        let target_id: H256 = rng.r#gen();

        // Seed with closest known nodes from the connection pool
        let seed = self
            .peer_table
            .get_closest_from_pool(target_id, LOOKUP_BUCKET_SIZE)
            .await?;
        if seed.is_empty() {
            trace!(
                protocol = "discv5",
                "No seeds for lookup, connection pool empty"
            );
            return Ok(());
        }

        trace!(
            protocol = "discv5",
            seeds = seed.len(),
            "Starting new iterative lookup"
        );
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        let lookup = IterativeLookup::new(discv5.next_lookup_id(), target_id, seed);
        discv5.active_lookups.push(lookup);

        // Fire the initial queries for the new lookup
        self.advance_v5_lookup().await
    }

    async fn advance_v5_lookup(&mut self) -> Result<(), DiscoveryServerError> {
        let discv5 = match &mut self.discv5 {
            Some(s) => s,
            None => return Ok(()),
        };

        if discv5.active_lookups.is_empty() {
            return Ok(());
        }

        // Collect queries from all active lookups
        let mut queries: Vec<(LookupId, H256, H256, Node)> = Vec::new();
        for lookup in discv5.active_lookups.iter_mut() {
            let target = lookup.target;
            for (node_id, node) in lookup.next_to_query(LOOKUP_ALPHA) {
                queries.push((lookup.id, target, node_id, node));
            }
        }

        for (owner, target, node_id, node) in queries {
            let distances = find_node_distances(&target, &node_id);
            let sent = match self
                .discv5_send_find_node(&node, distances, Some(owner))
                .await
            {
                Ok(sent) => sent,
                Err(e) => {
                    debug!(protocol = "discv5", sending = "FindNode", addr = ?node.udp_addr(), err=?e, "Error sending message");
                    self.peer_table.set_disposable(node_id)?;
                    METRICS.record_new_discarded_node();
                    false
                }
            };
            if !sent {
                self.discv5_complete_lookup_query(owner, false);
            }
        }
        Ok(())
    }

    /// Sends a FINDNODE for `distances` to `node`, on behalf of lookup `owner` (or of
    /// an ENR refresh when `None`), and registers it once sent.
    ///
    /// Returns `false` without sending when the pending-request table is full.
    #[allow(clippy::expect_used)]
    pub(crate) async fn discv5_send_find_node(
        &mut self,
        node: &Node,
        distances: Vec<u32>,
        owner: Option<LookupId>,
    ) -> Result<bool, DiscoveryServerError> {
        let node_id = node.node_id();
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        if !discv5.has_findnode_capacity() {
            return Ok(false);
        }
        let req_id = loop {
            let candidate = generate_req_id();
            if !discv5
                .pending_findnodes
                .contains_key(&(node_id, candidate.clone()))
            {
                break candidate;
            }
        };
        let message = Message::FindNode(FindNodeMessage {
            req_id: req_id.clone(),
            distances: distances.clone(),
        });
        self.discv5_send_ordinary(message, node).await?;
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        Ok(discv5.register_findnode(
            node_id,
            DiscoveryEndpoint::of_node(node),
            req_id,
            distances,
            owner,
            Instant::now(),
        ))
    }

    /// Ends one query of lookup `owner`: as answered when `responded`, as timed out
    /// otherwise. A finished lookup has nothing left to account.
    fn discv5_complete_lookup_query(&mut self, owner: LookupId, responded: bool) {
        if let Some(lookup) = self
            .discv5
            .as_mut()
            .and_then(|discv5| discv5.active_lookups.iter_mut().find(|l| l.id == owner))
        {
            if responded {
                lookup.record_response();
            } else {
                lookup.record_timeout();
            }
        }
    }

    async fn discv5_handle_ping(
        &mut self,
        ping_message: PingMessage,
        sender_id: H256,
        sender_addr: SocketAddr,
        outbound_key: [u8; 16],
    ) -> Result<(), DiscoveryServerError> {
        trace!(protocol = "discv5", from = %sender_id, enr_seq = ping_message.enr_seq, "Received PING");

        let pong = Message::Pong(PongMessage {
            req_id: ping_message.req_id,
            enr_seq: self.local_node_record.seq,
            recipient_addr: sender_addr,
        });
        self.discv5_send_ordinary_to(pong, &sender_id, sender_addr, &outbound_key)
            .await
    }

    /// Handles a PONG that arrived from `sender_addr` within an authenticated session.
    ///
    /// Only a PONG correlated with our outstanding PING to that node and socket is
    /// acted upon: it then feeds the external-address predictor and, if it advertises
    /// a newer record than the one cached, triggers at most one outstanding
    /// FINDNODE(0) refresh.
    pub async fn discv5_handle_pong(
        &mut self,
        pong_message: PongMessage,
        sender_id: H256,
        sender_addr: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        if pong_message.req_id.len() > MAX_REQUEST_ID_LEN {
            trace!(protocol = "discv5", from = %sender_id, "Dropping PONG with oversized req_id");
            return Ok(());
        }
        let Some(accepted) = self
            .peer_table
            .record_pong_received(
                sender_id,
                PingToken::V5(pong_message.req_id.clone()),
                DiscoveryEndpoint::from_socket(sender_addr),
            )
            .await?
        else {
            trace!(protocol = "discv5", from = %sender_id, "Dropping uncorrelated PONG");
            return Ok(());
        };

        self.observe_external_address(
            accepted.source.ip,
            pong_message.recipient_addr.ip(),
            "discv5",
        );

        let cached_seq = accepted.cached_enr_seq.unwrap_or(0);
        let refresh_outstanding = self
            .discv5
            .as_ref()
            .is_some_and(|discv5| discv5.has_pending_refresh(sender_id));
        if pong_message.enr_seq > cached_seq && !refresh_outstanding {
            trace!(
                protocol = "discv5",
                from = %sender_id,
                cached_seq,
                pong_seq = pong_message.enr_seq,
                "ENR seq mismatch, requesting updated ENR (FINDNODE distance 0)"
            );
            self.discv5_send_find_node(&accepted.node, vec![0], None)
                .await?;
        }
        Ok(())
    }

    /// Answers a FINDNODE within the sender's session: the local record first when
    /// distance zero is asked for, at most [`MAX_FINDNODE_RECORDS`] records in at
    /// most [`MAX_NODES_RESPONSES`] packets, and `total` equal to the packets sent.
    async fn discv5_handle_find_node(
        &mut self,
        find_node_message: FindNodeMessage,
        sender_id: H256,
        sender_addr: SocketAddr,
        outbound_key: [u8; 16],
    ) -> Result<(), DiscoveryServerError> {
        let mut nodes = Vec::with_capacity(MAX_FINDNODE_RECORDS);
        if find_node_message.distances.contains(&0) {
            nodes.push(self.local_node_record.clone());
        }
        nodes.extend(
            self.peer_table
                .get_nodes_at_distances(find_node_message.distances.clone())
                .await?,
        );
        nodes.truncate(MAX_FINDNODE_RECORDS);

        for nodes_message in nodes_response(find_node_message.req_id, &nodes) {
            self.discv5_send_ordinary_to(nodes_message, &sender_id, sender_addr, &outbound_key)
                .await?;
        }
        Ok(())
    }

    /// Handles a NODES packet that arrived from `sender_addr` within an
    /// authenticated session.
    ///
    /// The packet is first checked against the FINDNODE it claims to answer
    /// ([`Discv5State::accept_nodes_packet`]); only records it accepts reach
    /// admission, and only what admission retains reaches the lookup that sent the
    /// query.
    ///
    /// [`Discv5State::accept_nodes_packet`]: crate::discv5::server::Discv5State::accept_nodes_packet
    #[allow(clippy::expect_used)]
    async fn discv5_handle_nodes_message(
        &mut self,
        nodes_message: NodesMessage,
        sender_id: H256,
        sender_addr: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let local_node_id = self.local_node.node_id();
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        let outcome = discv5.accept_nodes_packet(
            sender_id,
            DiscoveryEndpoint::from_socket(sender_addr),
            &nodes_message.req_id,
            nodes_message.total,
            nodes_message.nodes,
            local_node_id,
            Instant::now(),
        );
        let (records, owner, completed) = match outcome {
            NodesOutcome::Unsolicited => {
                trace!(protocol = "discv5", from = %sender_id, "Dropping unsolicited NODES response");
                return Ok(());
            }
            NodesOutcome::Rejected { owner, terminated } => {
                trace!(protocol = "discv5", from = %sender_id, terminated, "Refused NODES response");
                if terminated && let Some(owner) = owner {
                    self.discv5_complete_lookup_query(owner, true);
                }
                return Ok(());
            }
            NodesOutcome::Accepted {
                records,
                owner,
                completed,
            } => (records, owner, completed),
        };

        let mut own_record = Vec::new();
        let mut referred = Vec::with_capacity(records.len());
        let mut endpointless = Vec::new();
        for (record_id, record) in records {
            match VerifiedCandidate::from_verified_record(record_id, record) {
                Ok(candidate) if record_id == sender_id => own_record.push(candidate),
                Ok(candidate) => referred.push(candidate),
                // A record naming no endpoint can only update a node already known, and
                // never reaches the lookup.
                Err(Some(record)) => endpointless.push((record_id, *record)),
                Err(None) => {}
            }
        }
        if !endpointless.is_empty() {
            self.peer_table.refresh_known_records(endpointless).await?;
        }
        let mut admitted = Vec::new();
        if !own_record.is_empty() {
            admitted.extend(
                self.peer_table
                    .admit_discovery_batch(
                        ContactOrigin::direct(sender_id, sender_addr.ip()),
                        DiscoveryProtocol::Discv5,
                        own_record,
                    )
                    .await?,
            );
        }
        if !referred.is_empty() {
            admitted.extend(
                self.peer_table
                    .admit_discovery_batch(
                        ContactOrigin::referral(sender_id, sender_addr.ip()),
                        DiscoveryProtocol::Discv5,
                        referred,
                    )
                    .await?,
            );
        }

        // Feed only the lookup that sent the query (but don't advance it: the timer
        // drives lookup progress so that traffic stays controlled).
        if let Some(owner) = owner {
            if let Some(lookup) = self
                .discv5
                .as_mut()
                .and_then(|discv5| discv5.active_lookups.iter_mut().find(|l| l.id == owner))
            {
                lookup.feed_results(
                    admitted
                        .into_iter()
                        .map(|contact| (contact.node_id, contact.node))
                        .collect(),
                );
            }
            if completed {
                self.discv5_complete_lookup_query(owner, true);
            }
        }
        Ok(())
    }

    /// Whether the PING sent to `node` as `req_id` still waits for its PONG.
    async fn discv5_is_ping_outstanding(
        &self,
        node: &Node,
        req_id: &Bytes,
    ) -> Result<bool, DiscoveryServerError> {
        let contact = self.peer_table.get_contact(node.node_id()).await?;
        Ok(contact.is_some_and(|contact| {
            contact.has_pending_ping(DiscoveryProtocol::Discv5, Instant::now())
                && contact
                    .pending_ping(DiscoveryProtocol::Discv5)
                    .is_some_and(|pending| pending.token == PingToken::V5(req_id.clone()))
        }))
    }

    async fn discv5_send_ping(&mut self, node: &Node) -> Result<(), DiscoveryServerError> {
        let req_id = generate_req_id();

        let ping = Message::Ping(PingMessage {
            req_id: req_id.clone(),
            enr_seq: self.local_node_record.seq,
        });

        self.discv5_send_ordinary(ping, node).await?;
        self.peer_table.record_ping_sent(
            node.node_id(),
            PingToken::V5(req_id),
            DiscoveryEndpoint::of_node(node),
            Instant::now(),
        )?;

        Ok(())
    }

    /// Sends `message` to `node` under the session bound to its endpoint.
    ///
    /// Without a session the packet carries random bytes instead, which make the node
    /// challenge us. The message itself is only kept here and goes out with the handshake,
    /// encrypted under the keys it establishes.
    #[allow(clippy::expect_used)]
    async fn discv5_send_ordinary(
        &mut self,
        message: Message,
        node: &Node,
    ) -> Result<(), DiscoveryServerError> {
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv5_outgoing(message.metric_label());
        }
        let src_id = self.local_node.node_id();
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        let session = discv5.outbound_session(
            node.node_id(),
            DiscoveryEndpoint::of_node(node),
            Instant::now(),
        );

        let mut rng = OsRng;
        let masking_iv: [u8; 16] = rng.r#gen();
        let nonce = discv5.next_nonce(&mut rng);
        let packet = match session {
            Some(session) => {
                let ordinary = Ordinary {
                    src_id,
                    message: message.clone(),
                };
                ordinary.encode(&nonce, masking_iv, &session.outbound_key)?
            }
            None => {
                trace!(protocol = "discv5", node = %node.node_id(), "No session, sending random content to start a handshake");
                Ordinary::random(src_id, &nonce, masking_iv, &mut rng)?
            }
        };

        self.discv5_send_packet(&packet, &node.node_id(), node.udp_addr())
            .await?;
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        discv5
            .pending_by_nonce
            .insert(nonce, (node.clone(), message, Instant::now()));
        Ok(())
    }

    #[allow(clippy::expect_used)]
    async fn discv5_send_ordinary_to(
        &mut self,
        message: Message,
        dest_id: &H256,
        addr: SocketAddr,
        encrypt_key: &[u8; 16],
    ) -> Result<(), DiscoveryServerError> {
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv5_outgoing(message.metric_label());
        }
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        let ordinary = Ordinary {
            src_id: self.local_node.node_id(),
            message,
        };

        let mut rng = OsRng;
        let masking_iv: u128 = rng.r#gen();
        let nonce = discv5.next_nonce(&mut rng);

        let packet = ordinary.encode(&nonce, masking_iv.to_be_bytes(), encrypt_key)?;

        self.discv5_send_packet(&packet, dest_id, addr).await?;
        Ok(())
    }

    /// Answers a WHOAREYOU with a handshake carrying the challenged message again,
    /// encrypted under `session`, the keys derived from that challenge.
    ///
    /// A retransmitted FINDNODE keeps its original registration (distances, deadline,
    /// owner and budgets) and registers nothing new, so a request that already completed
    /// or expired is never reopened.
    #[allow(clippy::expect_used)]
    async fn discv5_send_handshake(
        &mut self,
        message: Message,
        signature: Signature,
        eph_pubkey: &[u8],
        node: Node,
        record: Option<NodeRecord>,
        session: &Session,
    ) -> Result<(), DiscoveryServerError> {
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv5_outgoing("Handshake");
        }
        let handshake = Handshake {
            src_id: self.local_node.node_id(),
            id_signature: signature.serialize_compact().to_vec(),
            eph_pubkey: eph_pubkey.to_vec(),
            record,
            message: message.clone(),
        };
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        let mut rng = OsRng;
        let masking_iv: u128 = rng.r#gen();
        let nonce = discv5.next_nonce(&mut rng);

        let packet = handshake.encode(&nonce, masking_iv.to_be_bytes(), &session.outbound_key)?;

        self.discv5_send_packet(&packet, &node.node_id(), node.udp_addr())
            .await?;
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        discv5
            .pending_by_nonce
            .insert(nonce, (node, message, Instant::now()));
        Ok(())
    }

    /// Challenges the packet `src_id` sent from `addr` under `nonce`, which this node
    /// cannot decrypt.
    ///
    /// Every WHOAREYOU that leaves, repeated or not, counts against one per second for the
    /// node at that address and [`GLOBAL_WHOAREYOU_RATE_LIMIT`] per second overall; beyond
    /// either limit the packet is dropped. Within the limits, the same packet arriving
    /// again gets the same challenge, so a handshake already on its way still matches, and
    /// another packet gets a challenge of its own in place of the pending one. The limit
    /// per node is what gives a pending challenge time to be answered first.
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
    pub async fn discv5_send_who_are_you(
        &mut self,
        nonce: [u8; 12],
        src_id: H256,
        addr: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let endpoint = DiscoveryEndpoint::from_socket(addr);
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");

        let rate_key = (endpoint.ip, src_id);
        let now = Instant::now();

        // Global rate limit
        if now.duration_since(discv5.whoareyou_global_window_start) >= Duration::from_secs(1) {
            discv5.whoareyou_global_count = 0;
            discv5.whoareyou_global_window_start = now;
        }
        if discv5.whoareyou_global_count >= GLOBAL_WHOAREYOU_RATE_LIMIT {
            if discv5.whoareyou_global_count == GLOBAL_WHOAREYOU_RATE_LIMIT {
                discv5.whoareyou_global_count = GLOBAL_WHOAREYOU_RATE_LIMIT + 1;
                warn!(
                    protocol = "discv5",
                    "Global WHOAREYOU rate limit reached ({GLOBAL_WHOAREYOU_RATE_LIMIT}/s), \
                     dropping excess packets. This is normal during initial discovery or \
                     network churn; persistent occurrences may indicate a DoS attempt"
                );
            }
            return Ok(());
        }

        // Per-(IP, node) rate limit
        if let Some(last_sent) = discv5.whoareyou_rate_limit.get(&rate_key)
            && now.duration_since(*last_sent) < WHOAREYOU_RATE_LIMIT
        {
            trace!(
                protocol = "discv5",
                to_ip = %endpoint.ip,
                "Rate limiting WHOAREYOU packet (amplification attack prevention)"
            );
            return Ok(());
        }
        discv5.whoareyou_rate_limit.push(rate_key, now);
        discv5.whoareyou_global_count += 1;
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv5_outgoing("WhoAreYou");
        }

        // Resend the pending challenge if it is for this very packet
        if let Some(challenge) = discv5.pending_challenges.get(&(src_id, endpoint))
            && challenge.nonce == nonce
            && challenge.is_live(now)
        {
            trace!(
                protocol = "discv5",
                to = %src_id,
                %addr,
                "Resending existing WhoAreYou challenge"
            );
            let raw = challenge.raw.clone();
            self.udp_socket.send_to(&raw, addr).await?;
            return Ok(());
        }

        let mut rng = OsRng;

        let enr_seq = self
            .peer_table
            .get_contact(src_id)
            .await?
            .map_or(0, |c| c.record.as_ref().map_or(0, |r| r.seq));

        let who_are_you = WhoAreYou {
            id_nonce: rng.r#gen(),
            enr_seq,
        };

        let masking_iv: u128 = rng.r#gen();
        let packet = who_are_you.encode(&nonce, masking_iv.to_be_bytes(), &[0; 16])?;

        let mut raw_buf = BytesMut::new();
        packet.encode(&mut raw_buf, &src_id)?;
        let raw_bytes = raw_buf.to_vec();

        let challenge_data = build_challenge_data(
            &masking_iv.to_be_bytes(),
            &packet.header.static_header,
            &packet.header.authdata,
        );
        let discv5 = self.discv5.as_mut().expect("discv5 state must exist");
        discv5.pending_challenges.put(
            (src_id, endpoint),
            PendingChallenge {
                nonce,
                challenge_data,
                created_at: Instant::now(),
                raw: raw_bytes.clone(),
            },
        );

        self.udp_socket.send_to(&raw_bytes, addr).await?;
        trace!(protocol = "discv5", to = %src_id, %addr, flag = packet.header.flag, "Sent packet");

        Ok(())
    }

    async fn discv5_send_packet(
        &self,
        packet: &Packet,
        dest_id: &H256,
        addr: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let mut buf = BytesMut::new();
        packet.encode(&mut buf, dest_id)?;
        Self::ensure_outbound_size(&buf)?;
        self.udp_socket.send_to(&buf, addr).await?;
        trace!(protocol = "discv5", to = %dest_id, %addr, flag = packet.header.flag, "Sent packet");
        Ok(())
    }

    async fn discv5_handle_message(
        &mut self,
        ordinary: Ordinary,
        sender_addr: SocketAddr,
        outbound_key: [u8; 16],
    ) -> Result<(), DiscoveryServerError> {
        let sender_id = ordinary.src_id;
        if sender_id == self.local_node.node_id() {
            return Ok(());
        }
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv5_incoming(ordinary.message.metric_label());
        }
        match ordinary.message {
            Message::Ping(ping_message) => {
                if ping_message.req_id.len() > MAX_REQUEST_ID_LEN {
                    trace!(protocol = "discv5", from = %sender_id, "Dropping PING with oversized req_id");
                    return Ok(());
                }
                self.discv5_handle_ping(ping_message, sender_id, sender_addr, outbound_key)
                    .await?
            }
            Message::Pong(pong_message) => {
                self.discv5_handle_pong(pong_message, sender_id, sender_addr)
                    .await?;
            }
            Message::FindNode(find_node_message) => {
                if find_node_message.req_id.len() > MAX_REQUEST_ID_LEN {
                    trace!(protocol = "discv5", from = %sender_id, "Dropping FINDNODE with oversized req_id");
                    return Ok(());
                }
                self.discv5_handle_find_node(
                    find_node_message,
                    sender_id,
                    sender_addr,
                    outbound_key,
                )
                .await?;
            }
            Message::Nodes(nodes_message) => {
                self.discv5_handle_nodes_message(nodes_message, sender_id, sender_addr)
                    .await?;
            }
            Message::TalkReq(talk_req_message) => {
                if talk_req_message.req_id.len() > MAX_REQUEST_ID_LEN {
                    trace!(protocol = "discv5", from = %sender_id, "Dropping TALKREQ with oversized req_id");
                    return Ok(());
                }
                let talk_res = Message::TalkRes(TalkResMessage {
                    req_id: talk_req_message.req_id,
                    response: vec![],
                });
                self.discv5_send_ordinary_to(talk_res, &sender_id, sender_addr, &outbound_key)
                    .await?;
            }
            Message::TalkRes(_talk_res_message) => (),
            Message::Ticket(_ticket_message) => (),
        }
        Ok(())
    }
}

fn generate_req_id() -> Bytes {
    let mut rng = OsRng;
    Bytes::from(rng.r#gen::<u64>().to_be_bytes().to_vec())
}

/// The log-distances to ask `node_id` for, to learn about nodes near `target`:
/// the distance between the two, and its neighbours.
///
/// FINDNODE distances count from the recipient, and the ones near
/// `log2(node_id ^ target)` are where it keeps whoever is close to `target`. The
/// result stays within `1..=256`: half of all random targets sit at 256, which must
/// not wrap, and 0 would return only the recipient's own record.
pub(crate) fn find_node_distances(target: &H256, node_id: &H256) -> Vec<u32> {
    let center = u32::try_from(distance(target, node_id))
        .unwrap_or(MAX_LOG_DISTANCE)
        .clamp(1, MAX_LOG_DISTANCE);
    let mut distances = vec![center];
    for step in 1..=u32::from(DISTANCES_PER_FIND_NODE_MSG / 2) {
        if let Some(above) = center.checked_add(step)
            && above <= MAX_LOG_DISTANCE
        {
            distances.push(above);
        }
        if let Some(below) = center.checked_sub(step)
            && below >= 1
        {
            distances.push(below);
        }
    }
    distances
}

/// The NODES packets answering FINDNODE `req_id` with `records`: at most
/// [`MAX_ENRS_PER_MESSAGE`] records each and at most [`MAX_NODES_RESPONSES`]
/// packets, `total` being the number of packets actually sent. An empty answer is
/// one empty packet.
///
/// Peers accept no more packets than that from one answer, so a record placed past
/// them would never arrive; a full sixteen-record answer therefore carries fifteen.
pub(crate) fn nodes_response(req_id: Bytes, records: &[NodeRecord]) -> Vec<Message> {
    let max_packets = usize::try_from(MAX_NODES_RESPONSES).unwrap_or(usize::MAX);
    let chunks: Vec<&[NodeRecord]> = records
        .chunks(MAX_ENRS_PER_MESSAGE)
        .take(max_packets)
        .collect();
    if chunks.is_empty() {
        return vec![Message::Nodes(NodesMessage {
            req_id,
            total: 1,
            nodes: vec![],
        })];
    }
    let total = u64::try_from(chunks.len()).unwrap_or(MAX_NODES_RESPONSES);
    chunks
        .into_iter()
        .map(|chunk| {
            Message::Nodes(NodesMessage {
                req_id: req_id.clone(),
                total,
                nodes: chunk.to_vec(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        discovery::lookup::IterativeLookup,
        peer_table::{PeerTable, PeerTableServer, TARGET_PEERS},
        types::{INITIAL_ENR_SEQ, NodeRecordPairs},
    };
    use std::{net::Ipv4Addr, sync::Arc};
    use tokio::net::UdpSocket;

    fn signer(seed: u64) -> SecretKey {
        let mut secret = [0u8; 32];
        secret[24..].copy_from_slice(&seed.saturating_add(1).to_be_bytes());
        SecretKey::from_slice(&secret).unwrap()
    }

    async fn server() -> DiscoveryServer {
        let key = signer(1000);
        let local_node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&key),
        );
        let record = NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &key).unwrap();
        let peer_table = PeerTableServer::spawn(local_node.node_id(), TARGET_PEERS, {
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap()
        });
        DiscoveryServer::new_for_discv5_test(
            local_node,
            record,
            key,
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            peer_table,
        )
    }

    fn loopback_record(seed: u64, port: u16) -> NodeRecord {
        NodeRecord::from_pairs(
            1,
            &signer(seed),
            NodeRecordPairs {
                ip: Some(Ipv4Addr::LOCALHOST),
                udp_port: Some(port),
                tcp_port: Some(port),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn find_node_distances_stay_within_the_log_distance_range() {
        let target = H256::zero();
        // Top bit differs: log-distance 256, which must never wrap to 0.
        let mut far = H256::zero();
        far.0[0] = 0x80;
        assert_eq!(find_node_distances(&target, &far), vec![256, 255]);
        // The recipient is the target: nothing to ask for at distance 0.
        assert_eq!(find_node_distances(&target, &target), vec![1, 2]);
        assert_eq!(
            find_node_distances(&target, &H256::from_low_u64_be(0b1000)),
            vec![4, 5, 3]
        );
    }

    #[test]
    fn nodes_answers_fit_five_packets_and_count_what_is_sent() {
        let empty = nodes_response(Bytes::from_static(b"r"), &[]);
        assert!(matches!(&empty[..], [Message::Nodes(m)] if m.total == 1 && m.nodes.is_empty()));

        let records: Vec<NodeRecord> = (0..16).map(|i| loopback_record(i, 30303)).collect();
        let packets = nodes_response(Bytes::from_static(b"r"), &records);
        assert_eq!(packets.len(), 5);
        let mut carried = 0;
        for packet in &packets {
            let Message::Nodes(nodes) = packet else {
                panic!("NODES expected");
            };
            assert_eq!(
                nodes.total, 5,
                "total is the number of packets actually sent"
            );
            assert!(nodes.nodes.len() <= MAX_ENRS_PER_MESSAGE);
            carried += nodes.nodes.len();
        }
        assert_eq!(carried, 15);
    }

    /// The WHOAREYOU a peer would send in answer to the packet sent with `nonce`.
    fn who_are_you_for(nonce: [u8; 12], local_id: &H256) -> Packet {
        let packet = WhoAreYou {
            id_nonce: 7,
            enr_seq: 0,
        }
        .encode(&nonce, [9u8; 16], &[0; 16])
        .unwrap();
        let mut wire = BytesMut::new();
        packet.encode(&mut wire, local_id).unwrap();
        Packet::decode(local_id, &wire).unwrap()
    }

    #[tokio::test]
    async fn a_handshake_retry_keeps_the_request_and_never_reopens_it() {
        let mut server = server().await;
        let local_id = server.local_node.node_id();
        let peer_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_port = peer_socket.local_addr().unwrap().port();
        let peer = Node::from_enr(&loopback_record(5, peer_port)).unwrap();

        assert!(
            server
                .discv5_send_find_node(&peer, vec![256], Some(LookupId(1)))
                .await
                .unwrap()
        );
        let discv5 = server.discv5.as_mut().unwrap();
        let key = discv5.pending_findnodes.keys().next().unwrap().clone();
        let entry = discv5.pending_findnodes.get_mut(&key).unwrap();
        entry.received_packets = 1;
        let created_at = entry.created_at;
        let nonce = *discv5.pending_by_nonce.keys().next().unwrap();

        // The peer has no session with us and challenges the FINDNODE.
        server
            .discv5_handle_who_are_you(who_are_you_for(nonce, &local_id), peer.udp_addr())
            .await
            .unwrap();
        let discv5 = server.discv5.as_mut().unwrap();
        assert_eq!(
            discv5.pending_findnodes.len(),
            1,
            "the retry registers nothing new"
        );
        let entry = discv5.pending_findnodes.get(&key).unwrap();
        assert_eq!(
            entry.created_at, created_at,
            "the deadline survives the retry"
        );
        assert_eq!(entry.received_packets, 1, "the budget survives the retry");

        // Once the request is over, another challenge must neither bring it back nor
        // replace the session.
        discv5.pending_findnodes.clear();
        let nonce = *discv5.pending_by_nonce.keys().next().unwrap();
        let endpoint = DiscoveryEndpoint::of_node(&peer);
        let session = discv5.outbound_session(peer.node_id(), endpoint, Instant::now());
        assert!(session.is_some(), "the first handshake staged its keys");
        while peer_socket.try_recv(&mut [0; 2048]).is_ok() {}
        server
            .discv5_handle_who_are_you(who_are_you_for(nonce, &local_id), peer.udp_addr())
            .await
            .unwrap();
        let discv5 = server.discv5.as_ref().unwrap();
        assert!(discv5.pending_findnodes.is_empty());
        assert!(discv5.pending_by_nonce.is_empty(), "nothing was sent again");
        assert_eq!(
            discv5.outbound_session(peer.node_id(), endpoint, Instant::now()),
            session
        );
    }

    /// A remote node driven by the test over its own socket.
    struct Peer {
        key: SecretKey,
        node: Node,
        socket: UdpSocket,
    }

    impl Peer {
        async fn new(seed: u64) -> Self {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let port = socket.local_addr().unwrap().port();
            let node = Node::from_enr(&loopback_record(seed, port)).unwrap();
            Self {
                key: signer(seed),
                node,
                socket,
            }
        }

        fn id(&self) -> H256 {
            self.node.node_id()
        }

        fn addr(&self) -> SocketAddr {
            self.node.udp_addr()
        }

        fn endpoint(&self) -> DiscoveryEndpoint {
            DiscoveryEndpoint::of_node(&self.node)
        }

        /// The next packet the server sent this peer.
        async fn receive(&self) -> Packet {
            let mut buf = [0u8; 2048];
            let received = tokio::time::timeout(Duration::from_secs(5), self.socket.recv(&mut buf));
            let len = received.await.expect("a packet must arrive").unwrap();
            Packet::decode(&self.id(), &buf[..len]).unwrap()
        }

        /// Whether the server sent this peer nothing more. Loopback delivery is immediate.
        fn received_nothing(&self) -> bool {
            self.socket.try_recv(&mut [0; 2048]).is_err()
        }

        /// A packet this peer sends under a key the server does not have.
        fn undecryptable(&self, nonce: [u8; 12]) -> Packet {
            Ordinary::random(self.id(), &nonce, [3; 16], &mut OsRng).unwrap()
        }

        /// This peer's handshake answering `challenge` with `message` and `record`, and the
        /// session it establishes on this side.
        fn answer(
            &self,
            challenge: &Packet,
            server: &DiscoveryServer,
            message: Message,
            record: NodeRecord,
        ) -> (Packet, crate::discv5::session::Session) {
            let challenge_data = build_challenge_data(
                &challenge.masking_iv,
                &challenge.header.static_header,
                &challenge.header.authdata,
            );
            let ephemeral = signer(7777);
            let eph_pubkey = ephemeral.public_key(secp256k1::SECP256K1).serialize();
            let server_id = server.local_node.node_id();
            let session = derive_session_keys(
                &ephemeral,
                &compress_pubkey(server.local_node.public_key).unwrap(),
                &self.id(),
                &server_id,
                &challenge_data,
                true,
            );
            let signature =
                create_id_signature(&self.key, &challenge_data, &eph_pubkey, &server_id);
            let handshake = Handshake {
                src_id: self.id(),
                id_signature: signature.serialize_compact().to_vec(),
                eph_pubkey: eph_pubkey.to_vec(),
                record: Some(record),
                message,
            };
            let packet = handshake
                .encode(&[8; 12], [4; 16], &session.outbound_key)
                .unwrap();
            (packet, session)
        }
    }

    fn ping(req_id: &'static [u8]) -> Message {
        Message::Ping(PingMessage {
            req_id: Bytes::from_static(req_id),
            enr_seq: 1,
        })
    }

    async fn deliver(
        server: &mut DiscoveryServer,
        peer: &Peer,
        packet: Packet,
    ) -> Result<(), DiscoveryServerError> {
        server
            .discv5_handle_packet(Discv5Message::from(packet, peer.addr()))
            .await
    }

    /// Lets the server challenge `peer` again without waiting out the rate limit.
    fn let_a_second_pass(server: &mut DiscoveryServer, peer: &Peer) {
        let discv5 = server.discv5.as_mut().unwrap();
        let key = (peer.endpoint().ip, peer.id());
        if let Some(last_sent) = discv5.whoareyou_rate_limit.get_mut(&key) {
            *last_sent = last_sent.checked_sub(WHOAREYOU_RATE_LIMIT).unwrap();
        }
    }

    #[tokio::test]
    async fn without_a_session_only_random_bytes_are_sent() {
        let mut server = server().await;
        let peer = Peer::new(21).await;
        let mut contents = Vec::new();
        for _ in 0..2 {
            assert!(
                server
                    .discv5_send_find_node(&peer.node, vec![256], None)
                    .await
                    .unwrap()
            );
            let packet = peer.receive().await;
            assert_eq!(packet.header.flag, Ordinary::TYPE_FLAG);
            assert_eq!(
                Ordinary::src_id(&packet).unwrap(),
                server.local_node.node_id()
            );
            assert!(
                Ordinary::decode(&packet, &[0; 16]).is_err(),
                "no request may be readable under a key everyone knows"
            );
            let discv5 = server.discv5.as_ref().unwrap();
            let (_, message, _) = discv5.pending_by_nonce.get(&packet.header.nonce).unwrap();
            assert!(
                matches!(message, Message::FindNode(_)),
                "the request itself is kept for the handshake"
            );
            contents.push(packet.encrypted_message);
        }
        assert_ne!(contents[0], contents[1]);
    }

    /// The server asks `peer` for nodes at `distances`, the peer challenges the request,
    /// and the server answers with a handshake. Returns the challenge, and the handshake
    /// unless sending it failed.
    async fn challenged_request(
        server: &mut DiscoveryServer,
        peer: &Peer,
        distances: Vec<u32>,
    ) -> (Packet, Result<Packet, DiscoveryServerError>) {
        assert!(
            server
                .discv5_send_find_node(&peer.node, distances, None)
                .await
                .unwrap()
        );
        let request = peer.receive().await;
        let challenge = who_are_you_for(request.header.nonce, &server.local_node.node_id());
        let answered = server
            .discv5_handle_who_are_you(challenge.clone(), peer.addr())
            .await;
        (challenge, answered.map(|()| request))
    }

    /// The keys the recipient of `handshake`, answering `challenge`, derives for `peer`.
    fn recipient_keys(
        server: &DiscoveryServer,
        peer: &Peer,
        challenge: &Packet,
        handshake: &Packet,
    ) -> crate::discv5::session::Session {
        let challenge_data = build_challenge_data(
            &challenge.masking_iv,
            &challenge.header.static_header,
            &challenge.header.authdata,
        );
        let authdata = HandshakeAuthdata::decode(&handshake.header.authdata).unwrap();
        let eph_pubkey = PublicKey::from_slice(&authdata.eph_pubkey).unwrap();
        let server_key = compress_pubkey(server.local_node.public_key).unwrap();
        accept_handshake(
            &authdata,
            &eph_pubkey,
            &server_key,
            &challenge_data,
            &peer.key,
            &peer.id(),
        )
        .unwrap()
        .unwrap()
    }

    fn session_with(
        server: &DiscoveryServer,
        peer: &Peer,
    ) -> Option<crate::discv5::session::Session> {
        let discv5 = server.discv5.as_ref().unwrap();
        discv5
            .sessions
            .peek(&(peer.id(), peer.endpoint()))
            .map(|entry| entry.keys.clone())
    }

    fn working_session(
        server: &mut DiscoveryServer,
        peer: &Peer,
    ) -> crate::discv5::session::Session {
        let keys = crate::discv5::session::Session {
            outbound_key: [0x11; 16],
            inbound_key: [0x22; 16],
        };
        let discv5 = server.discv5.as_mut().unwrap();
        discv5.insert_session(peer.id(), peer.endpoint(), keys.clone(), Instant::now());
        keys
    }

    #[tokio::test]
    async fn a_handshake_that_fails_to_leave_keeps_the_working_session() {
        let mut server = server().await;
        let peer = Peer::new(31).await;
        let working = working_session(&mut server, &peer);

        // 350 distances fit in an ordinary packet, but not once wrapped in a handshake
        // with the node's record.
        let (_, sent) = challenged_request(&mut server, &peer, vec![256; 350]).await;
        assert!(matches!(
            sent,
            Err(DiscoveryServerError::OversizedPacket(_))
        ));
        assert_eq!(session_with(&server, &peer), Some(working));
        assert!(server.discv5.as_ref().unwrap().staged_sessions.is_empty());
        assert!(peer.received_nothing());
    }

    #[tokio::test]
    async fn an_unanswered_handshake_keeps_the_working_session() {
        let mut server = server().await;
        let peer = Peer::new(32).await;
        let working = working_session(&mut server, &peer);
        let (_, sent) = challenged_request(&mut server, &peer, vec![256]).await;
        sent.unwrap();
        let handshake = peer.receive().await;
        assert_eq!(handshake.header.flag, Handshake::TYPE_FLAG);
        assert_eq!(session_with(&server, &peer), Some(working.clone()));

        // The peer keeps using the working session, which keeps working.
        let packet = Ordinary {
            src_id: peer.id(),
            message: ping(b"old"),
        }
        .encode(&[3; 12], [4; 16], &working.inbound_key)
        .unwrap();
        deliver(&mut server, &peer, packet).await.unwrap();
        let answer = Ordinary::decode(&peer.receive().await, &working.outbound_key).unwrap();
        assert!(matches!(answer.message, Message::Pong(_)));

        // The handshake goes unanswered past its deadline: the working session stays.
        let discv5 = server.discv5.as_mut().unwrap();
        let staged = discv5
            .staged_sessions
            .get_mut(&(peer.id(), peer.endpoint()))
            .unwrap();
        staged.created_at = Instant::now()
            .checked_sub(crate::discv5::server::HANDSHAKE_TIMEOUT + Duration::from_millis(1))
            .unwrap();
        let late = Ordinary {
            src_id: peer.id(),
            message: ping(b"late"),
        }
        .encode(&[5; 12], [4; 16], &staged.keys.inbound_key)
        .unwrap();
        deliver(&mut server, &peer, late).await.unwrap();
        assert_eq!(session_with(&server, &peer), Some(working));
    }

    #[tokio::test]
    async fn an_answer_under_the_handshake_keys_makes_them_the_session() {
        let mut server = server().await;
        let peer = Peer::new(33).await;
        let working = working_session(&mut server, &peer);
        let (challenge, sent) = challenged_request(&mut server, &peer, vec![256]).await;
        sent.unwrap();
        let handshake = peer.receive().await;
        let keys = recipient_keys(&server, &peer, &challenge, &handshake);

        // The handshake carries the challenged FINDNODE, readable under the new keys.
        let carried = Handshake::decode(&handshake, &keys.inbound_key).unwrap();
        assert!(matches!(carried.message, Message::FindNode(_)));
        assert_eq!(session_with(&server, &peer), Some(working));

        let packet = Ordinary {
            src_id: peer.id(),
            message: ping(b"new"),
        }
        .encode(&[6; 12], [7; 16], &keys.outbound_key)
        .unwrap();
        deliver(&mut server, &peer, packet).await.unwrap();
        let held = session_with(&server, &peer).unwrap();
        assert_eq!(
            (held.outbound_key, held.inbound_key),
            (keys.inbound_key, keys.outbound_key)
        );
        assert!(server.discv5.as_ref().unwrap().staged_sessions.is_empty());
        let answer = Ordinary::decode(&peer.receive().await, &keys.inbound_key).unwrap();
        assert!(matches!(answer.message, Message::Pong(_)));
    }

    /// Accepts records from sequence number 2 on.
    struct FromSecondSequence;

    impl crate::peer_filter::PeerFilter for FromSecondSequence {
        fn accepts(&self, record: &NodeRecord) -> bool {
            record.seq >= 2
        }
    }

    #[tokio::test]
    async fn a_newer_endpointless_record_refreshes_a_known_node_only() {
        let key = signer(1000);
        let local_node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&key),
        );
        let local_record = NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &key).unwrap();
        let table =
            PeerTableServer::spawn_with_filter(local_node.node_id(), 10, FromSecondSequence);
        let mut server = DiscoveryServer::new_for_discv5_test(
            local_node,
            local_record,
            key,
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            table.clone(),
        );
        let peer = Peer::new(34).await;
        let first = loopback_record(34, peer.node.udp_port);
        table
            .admit_discovery_batch(
                ContactOrigin::Dns,
                DiscoveryProtocol::Discv5,
                vec![VerifiedCandidate::from_record(first.clone()).unwrap()],
            )
            .await
            .unwrap();
        let held = |table: PeerTable| async move {
            let contact = table.get_contact(peer_id(34)).await.unwrap().unwrap();
            (
                contact.record.clone(),
                contact.passes_filter,
                contact.endpoint(),
            )
        };
        assert_eq!(held(table.clone()).await.1, Some(false));

        // The node answers a distance-zero refresh with a newer record naming no endpoint.
        let mut newer = first.clone();
        newer
            .edit(&peer.key, |pairs| {
                pairs.ip = None;
                pairs.udp_port = None;
                pairs.tcp_port = None;
            })
            .unwrap();
        let discv5 = server.discv5.as_mut().unwrap();
        let lookup_id = discv5.next_lookup_id();
        let seed = vec![(peer.id(), peer.node.clone())];
        discv5
            .active_lookups
            .push(IterativeLookup::new(lookup_id, H256::zero(), seed));
        assert!(discv5.register_findnode(
            peer.id(),
            peer.endpoint(),
            Bytes::from_static(b"refresh0"),
            vec![0],
            Some(lookup_id),
            Instant::now(),
        ));
        let nodes = NodesMessage {
            req_id: Bytes::from_static(b"refresh0"),
            total: 1,
            nodes: vec![newer.clone()],
        };
        server
            .discv5_handle_nodes_message(nodes, peer.id(), peer.addr())
            .await
            .unwrap();
        let (record, passes_filter, endpoint) = held(table.clone()).await;
        assert_eq!(record, Some(newer));
        assert_eq!(passes_filter, Some(true), "the newer record was judged");
        assert_eq!(endpoint, peer.endpoint(), "the endpoint stays");

        // Nothing reaches the lookup, and an unknown node is not introduced.
        let lookup = &server.discv5.as_ref().unwrap().active_lookups[0];
        assert_eq!(lookup.queries_in_flight(), 0);
        let mut stranger = loopback_record(35, 40035);
        stranger
            .edit(&signer(35), |pairs| {
                pairs.ip = None;
                pairs.udp_port = None;
                pairs.tcp_port = None;
            })
            .unwrap();
        let stored = table
            .refresh_known_records(vec![(stranger.node_id().unwrap(), stranger.clone())])
            .await
            .unwrap();
        assert_eq!(stored, 0);
        assert!(
            table
                .get_contact(stranger.node_id().unwrap())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_newer_record_with_only_an_ipv6_port_moves_the_node_there() {
        let peer = Peer::new(36).await;
        let first = loopback_record(36, peer.node.udp_port);
        let ipv6 = "2a01:4f8::36".parse().unwrap();
        let mut newer = first.clone();
        newer
            .edit(&peer.key, |pairs| {
                pairs.ip6 = Some(ipv6);
                pairs.udp_port = None;
                pairs.tcp_port = None;
                pairs.set_extra_int(b"udp6", 9000);
            })
            .unwrap();
        assert_eq!(newer.pairs().ip, Some(Ipv4Addr::LOCALHOST));

        // The record arrives in the answer to a refresh, or with a handshake.
        for in_handshake in [false, true] {
            let mut server = server().await;
            server
                .peer_table
                .admit_discovery_batch(
                    ContactOrigin::Dns,
                    DiscoveryProtocol::Discv5,
                    vec![VerifiedCandidate::from_record(first.clone()).unwrap()],
                )
                .await
                .unwrap();
            if in_handshake {
                let packet = peer.undecryptable([1; 12]);
                deliver(&mut server, &peer, packet).await.unwrap();
                let challenge = peer.receive().await;
                let (handshake, _) =
                    peer.answer(&challenge, &server, ping(b"moved"), newer.clone());
                deliver(&mut server, &peer, handshake).await.unwrap();
            } else {
                let discv5 = server.discv5.as_mut().unwrap();
                assert!(discv5.register_findnode(
                    peer.id(),
                    peer.endpoint(),
                    Bytes::from_static(b"refresh0"),
                    vec![0],
                    None,
                    Instant::now(),
                ));
                let nodes = NodesMessage {
                    req_id: Bytes::from_static(b"refresh0"),
                    total: 1,
                    nodes: vec![newer.clone()],
                };
                server
                    .discv5_handle_nodes_message(nodes, peer.id(), peer.addr())
                    .await
                    .unwrap();
            }
            let contact = server.peer_table.get_contact(peer.id()).await.unwrap();
            let contact = contact.unwrap();
            assert_eq!(contact.record, Some(newer.clone()));
            assert_eq!(
                contact.endpoint(),
                DiscoveryEndpoint::new(std::net::IpAddr::V6(ipv6), 9000),
                "the record and the endpoint it names change together"
            );
        }
    }

    #[tokio::test]
    async fn ordinary_traffic_stays_on_the_working_session_while_a_handshake_is_unanswered() {
        let mut server = server().await;
        let peer = Peer::new(37).await;
        let working = working_session(&mut server, &peer);
        let (_, sent) = challenged_request(&mut server, &peer, vec![256]).await;
        sent.unwrap();
        // The peer never gets the handshake, and goes on with the working session.
        let lost = peer.receive().await;
        assert_eq!(lost.header.flag, Handshake::TYPE_FLAG);
        assert_eq!(server.discv5.as_ref().unwrap().staged_sessions.len(), 1);

        server.discv5_send_ping(&peer.node).await.unwrap();
        let sent = Ordinary::decode(&peer.receive().await, &working.outbound_key).unwrap();
        assert!(matches!(sent.message, Message::Ping(_)));
        assert!(
            server
                .discv5_send_find_node(&peer.node, vec![255], None)
                .await
                .unwrap()
        );
        let sent = Ordinary::decode(&peer.receive().await, &working.outbound_key).unwrap();
        assert!(matches!(sent.message, Message::FindNode(_)));
    }

    #[tokio::test]
    async fn a_session_the_peer_opens_retires_the_handshake_it_crossed() {
        let mut server = server().await;
        let peer = Peer::new(38).await;
        // The server's handshake and the peer's own cross on the way.
        let (challenge, sent) = challenged_request(&mut server, &peer, vec![256]).await;
        sent.unwrap();
        let crossed = peer.receive().await;
        let older = recipient_keys(&server, &peer, &challenge, &crossed);
        let packet = peer.undecryptable([1; 12]);
        deliver(&mut server, &peer, packet).await.unwrap();
        let challenge = peer.receive().await;
        let record = loopback_record(38, peer.node.udp_port);
        let (handshake, newer) = peer.answer(&challenge, &server, ping(b"newer"), record);
        deliver(&mut server, &peer, handshake).await.unwrap();
        let held = session_with(&server, &peer).unwrap();
        assert_eq!(held.inbound_key, newer.outbound_key);
        assert!(server.discv5.as_ref().unwrap().staged_sessions.is_empty());

        // A packet under the older keys no longer brings them back.
        let late = Ordinary {
            src_id: peer.id(),
            message: ping(b"older"),
        }
        .encode(&[6; 12], [7; 16], &older.outbound_key)
        .unwrap();
        deliver(&mut server, &peer, late).await.unwrap();
        assert_eq!(session_with(&server, &peer), Some(held));
    }

    fn peer_id(seed: u64) -> H256 {
        crate::utils::node_id(&crate::utils::public_key_from_signing_key(&signer(seed)))
    }

    #[tokio::test]
    async fn only_a_message_that_authenticates_changes_session_state() {
        let mut server = server().await;
        let peer = Peer::new(23).await;
        let port = peer.node.udp_port;
        let record = loopback_record(23, port);

        // The peer completes a handshake and gets its PING answered.
        let packet = peer.undecryptable([1; 12]);
        deliver(&mut server, &peer, packet).await.unwrap();
        let challenge = peer.receive().await;
        let (handshake, session) = peer.answer(&challenge, &server, ping(b"one"), record.clone());
        deliver(&mut server, &peer, handshake).await.unwrap();
        let answer = Ordinary::decode(&peer.receive().await, &session.inbound_key).unwrap();
        assert!(matches!(answer.message, Message::Pong(_)));
        let proof_request = Ordinary::decode(&peer.receive().await, &session.inbound_key).unwrap();
        assert!(matches!(proof_request.message, Message::Ping(_)));
        let held = |server: &DiscoveryServer| {
            let discv5 = server.discv5.as_ref().unwrap();
            let entry = discv5.sessions.peek(&(peer.id(), peer.endpoint())).unwrap();
            (entry.keys.clone(), entry.last_used)
        };
        let idle_since = Instant::now()
            .checked_sub(Duration::from_secs(600))
            .unwrap();
        let sessions = &mut server.discv5.as_mut().unwrap().sessions;
        sessions
            .get_mut(&(peer.id(), peer.endpoint()))
            .unwrap()
            .last_used = idle_since;
        let (keys, _) = held(&server);
        assert_eq!(keys.inbound_key, session.outbound_key);

        // A packet that fails to decrypt is challenged, but is no use of the session.
        let_a_second_pass(&mut server, &peer);
        let packet = peer.undecryptable([2; 12]);
        deliver(&mut server, &peer, packet).await.unwrap();
        let challenge = peer.receive().await;
        assert_eq!(held(&server), (keys.clone(), idle_since));

        // A handshake whose signature is good but whose message does not authenticate
        // takes nothing over: neither the session nor the record it carries.
        let mut newer = record.clone();
        newer.edit(&peer.key, |pairs| pairs.snap = None).unwrap();
        let (mut handshake, _) = peer.answer(&challenge, &server, ping(b"two"), newer.clone());
        *handshake.encrypted_message.last_mut().unwrap() ^= 1;
        assert!(deliver(&mut server, &peer, handshake).await.is_err());
        assert_eq!(held(&server), (keys.clone(), idle_since));
        let contact = server.peer_table.get_contact(peer.id()).await.unwrap();
        assert_eq!(contact.unwrap().record, Some(record));
        assert!(peer.received_nothing());

        // The old session still works, and that does refresh it.
        let packet = Ordinary {
            src_id: peer.id(),
            message: ping(b"three"),
        }
        .encode(&[5; 12], [6; 16], &session.outbound_key)
        .unwrap();
        deliver(&mut server, &peer, packet).await.unwrap();
        assert!(Ordinary::decode(&peer.receive().await, &session.inbound_key).is_ok());
        let (_, last_used) = held(&server);
        assert!(last_used > idle_since);

        // A good handshake replaces both.
        let_a_second_pass(&mut server, &peer);
        let packet = peer.undecryptable([7; 12]);
        deliver(&mut server, &peer, packet).await.unwrap();
        let challenge = peer.receive().await;
        let (handshake, next) = peer.answer(&challenge, &server, ping(b"four"), newer.clone());
        deliver(&mut server, &peer, handshake).await.unwrap();
        assert_eq!(held(&server).0.inbound_key, next.outbound_key);
        let contact = server.peer_table.get_contact(peer.id()).await.unwrap();
        assert_eq!(contact.unwrap().record, Some(newer));
    }

    #[tokio::test]
    async fn a_new_contact_is_pinged_as_soon_as_its_handshake_completes() {
        let mut server = server().await;
        let peer = Peer::new(28).await;
        let record = loopback_record(28, peer.node.udp_port);
        let packet = peer.undecryptable([1; 12]);
        deliver(&mut server, &peer, packet).await.unwrap();
        let challenge = peer.receive().await;
        let (handshake, session) = peer.answer(&challenge, &server, ping(b"hello"), record);
        deliver(&mut server, &peer, handshake).await.unwrap();

        let pong = Ordinary::decode(&peer.receive().await, &session.inbound_key).unwrap();
        assert!(matches!(pong.message, Message::Pong(_)));
        let proof_request = Ordinary::decode(&peer.receive().await, &session.inbound_key).unwrap();
        let Message::Ping(proof_request) = proof_request.message else {
            panic!("the new contact must be asked to prove its endpoint");
        };
        let contact = server
            .peer_table
            .get_contact(peer.id())
            .await
            .unwrap()
            .unwrap();
        let pending = contact.pending_ping(DiscoveryProtocol::Discv5).unwrap();
        assert_eq!(pending.token, PingToken::V5(proof_request.req_id));

        // Its answer proves the endpoint, after which the record is relayed.
        let pong = Message::Pong(PongMessage {
            req_id: pending.token.clone().into_v5().unwrap(),
            enr_seq: 1,
            recipient_addr: "127.0.0.1:30303".parse().unwrap(),
        });
        let packet = Ordinary {
            src_id: peer.id(),
            message: pong,
        }
        .encode(&[2; 12], [6; 16], &session.outbound_key)
        .unwrap();
        deliver(&mut server, &peer, packet).await.unwrap();
        let distances = (1..=256).collect();
        let relayed = server.peer_table.get_nodes_at_distances(distances).await;
        assert_eq!(relayed.unwrap().len(), 1);
        assert!(peer.received_nothing(), "one PING is enough");
    }

    #[tokio::test]
    async fn a_contact_bonded_only_at_its_old_port_is_pinged_after_its_handshake() {
        let mut server = server().await;
        let peer = Peer::new(36).await;
        let table = server.peer_table.clone();
        let old_port = peer.node.udp_port.wrapping_add(1);
        let first = loopback_record(36, old_port);
        let admit = |record: NodeRecord| {
            let candidate = VerifiedCandidate::from_record(record).unwrap();
            table.admit_discovery_batch(
                ContactOrigin::Dns,
                DiscoveryProtocol::Discv5,
                vec![candidate],
            )
        };
        admit(first.clone()).await.unwrap();
        // A discv4 bond at the old port, which survives the move to the new one.
        let old = DiscoveryEndpoint::new(peer.node.ip, old_port);
        let token = PingToken::V4(H256::repeat_byte(6));
        table
            .record_ping_sent(peer.id(), token.clone(), old, Instant::now())
            .unwrap();
        assert!(
            table
                .record_pong_received(peer.id(), token, old)
                .await
                .unwrap()
                .is_some()
        );
        let mut moved = first;
        moved
            .edit(&peer.key, |pairs| pairs.udp_port = Some(peer.node.udp_port))
            .unwrap();
        admit(moved.clone()).await.unwrap();
        let contact = table.get_contact(peer.id()).await.unwrap().unwrap();
        assert!(contact.was_validated(Instant::now()));
        assert!(!contact.has_proven_endpoint(Instant::now()));

        let packet = peer.undecryptable([1; 12]);
        deliver(&mut server, &peer, packet).await.unwrap();
        let challenge = peer.receive().await;
        let (handshake, session) = peer.answer(&challenge, &server, ping(b"moved"), moved);
        deliver(&mut server, &peer, handshake).await.unwrap();
        let pong = Ordinary::decode(&peer.receive().await, &session.inbound_key).unwrap();
        assert!(matches!(pong.message, Message::Pong(_)));
        let proof_request = Ordinary::decode(&peer.receive().await, &session.inbound_key).unwrap();
        assert!(
            matches!(proof_request.message, Message::Ping(_)),
            "the new socket must be proven, whatever the old bond says"
        );
    }

    #[tokio::test]
    async fn a_late_handshake_or_challenge_is_refused_at_use() {
        let mut server = server().await;
        let local_id = server.local_node.node_id();
        let peer = Peer::new(24).await;
        let late = Instant::now()
            .checked_sub(crate::discv5::server::HANDSHAKE_TIMEOUT)
            .unwrap()
            .checked_sub(Duration::from_millis(1))
            .unwrap();

        let packet = peer.undecryptable([1; 12]);
        deliver(&mut server, &peer, packet).await.unwrap();
        let challenge = peer.receive().await;
        let record = loopback_record(24, peer.node.udp_port);
        let (handshake, _) = peer.answer(&challenge, &server, ping(b"late"), record);
        let challenges = &mut server.discv5.as_mut().unwrap().pending_challenges;
        challenges
            .get_mut(&(peer.id(), peer.endpoint()))
            .unwrap()
            .created_at = late;
        deliver(&mut server, &peer, handshake).await.unwrap();
        assert!(peer.received_nothing());
        assert_eq!(server.discv5.as_ref().unwrap().sessions.len(), 0);

        server
            .discv5_send_find_node(&peer.node, vec![256], None)
            .await
            .unwrap();
        let nonce = peer.receive().await.header.nonce;
        let discv5 = server.discv5.as_mut().unwrap();
        discv5.pending_by_nonce.get_mut(&nonce).unwrap().2 = late;
        server
            .discv5_handle_who_are_you(who_are_you_for(nonce, &local_id), peer.addr())
            .await
            .unwrap();
        assert!(peer.received_nothing());
        assert_eq!(server.discv5.as_ref().unwrap().sessions.len(), 0);
    }

    #[tokio::test]
    async fn every_challenge_sent_is_counted_and_names_the_packet_it_answers() {
        let mut server = server().await;
        let peer = Peer::new(25).await;
        let count =
            |server: &DiscoveryServer| server.discv5.as_ref().unwrap().whoareyou_global_count;

        let packet = peer.undecryptable([1; 12]);
        deliver(&mut server, &peer, packet.clone()).await.unwrap();
        let first = peer.receive().await;
        assert_eq!((first.header.nonce, count(&server)), ([1; 12], 1));

        // Within a second, neither the same packet nor another one is answered.
        deliver(&mut server, &peer, packet.clone()).await.unwrap();
        let other = peer.undecryptable([2; 12]);
        deliver(&mut server, &peer, other.clone()).await.unwrap();
        assert!(peer.received_nothing());
        assert_eq!(count(&server), 1);

        // After that the same packet gets the same challenge, at the same price.
        let_a_second_pass(&mut server, &peer);
        deliver(&mut server, &peer, packet.clone()).await.unwrap();
        assert_eq!((peer.receive().await, count(&server)), (first.clone(), 2));
        deliver(&mut server, &peer, packet.clone()).await.unwrap();
        assert!(peer.received_nothing(), "a resend is rate limited too");

        // Another packet gets a challenge of its own.
        let_a_second_pass(&mut server, &peer);
        deliver(&mut server, &peer, other).await.unwrap();
        let second = peer.receive().await;
        assert_eq!((second.header.nonce, count(&server)), ([2; 12], 3));
        assert_ne!(second.header.authdata, first.header.authdata);

        // Resends stop at the global limit as well.
        let_a_second_pass(&mut server, &peer);
        server.discv5.as_mut().unwrap().whoareyou_global_count = GLOBAL_WHOAREYOU_RATE_LIMIT;
        deliver(&mut server, &peer, peer.undecryptable([2; 12]))
            .await
            .unwrap();
        assert!(peer.received_nothing());
    }

    #[tokio::test]
    async fn a_findnode_answer_leaves_out_records_nobody_verified() {
        let mut server = server().await;
        let peer = Peer::new(26).await;
        let referred = Peer::new(27).await;
        let record = loopback_record(27, referred.node.udp_port);
        server
            .peer_table
            .admit_discovery_batch(
                ContactOrigin::referral(H256::repeat_byte(1), referred.node.ip),
                DiscoveryProtocol::Discv5,
                vec![VerifiedCandidate::from_record(record.clone()).unwrap()],
            )
            .await
            .unwrap();
        let find_node = FindNodeMessage {
            req_id: Bytes::from_static(b"find"),
            distances: (0..=256).collect(),
        };
        let mut relayed = Vec::new();
        for verified in [false, true] {
            if verified {
                let token = PingToken::V5(Bytes::from_static(b"alive"));
                let at = referred.endpoint();
                let table = &server.peer_table;
                table
                    .record_ping_sent(referred.id(), token.clone(), at, Instant::now())
                    .unwrap();
                let pong = table.record_pong_received(referred.id(), token, at);
                assert!(pong.await.unwrap().is_some());
            }
            server
                .discv5_handle_find_node(find_node.clone(), peer.id(), peer.addr(), [9; 16])
                .await
                .unwrap();
            let answer = Ordinary::decode(&peer.receive().await, &[9; 16]).unwrap();
            let Message::Nodes(nodes) = answer.message else {
                panic!("NODES expected");
            };
            relayed.push(nodes.nodes);
        }
        let own = server.local_node_record.clone();
        assert_eq!(relayed, [vec![own.clone()], vec![own, record]]);
    }

    #[tokio::test]
    async fn a_challenge_from_another_endpoint_is_ignored() {
        let mut server = server().await;
        let local_id = server.local_node.node_id();
        let peer = Node::from_enr(&loopback_record(6, 40000)).unwrap();
        server
            .discv5_send_find_node(&peer, vec![256], None)
            .await
            .unwrap();
        let nonce = *server
            .discv5
            .as_ref()
            .unwrap()
            .pending_by_nonce
            .keys()
            .next()
            .unwrap();
        let elsewhere = SocketAddr::new(peer.ip, 40001);
        server
            .discv5_handle_who_are_you(who_are_you_for(nonce, &local_id), elsewhere)
            .await
            .unwrap();
        let discv5 = server.discv5.as_ref().unwrap();
        assert!(
            discv5.pending_by_nonce.contains_key(&nonce),
            "the genuine challenge can still arrive"
        );
        assert_eq!(discv5.sessions.len(), 0);
    }

    #[tokio::test]
    async fn a_nodes_response_reaches_only_the_lookup_that_asked() {
        let mut server = server().await;
        let sender_addr: SocketAddr = "127.0.0.1:40100".parse().unwrap();
        // Records at log-distance 256 from the zero id, which is the sender here.
        let mut records = Vec::new();
        let mut seed = 0;
        while records.len() < 2 {
            seed += 1;
            let record = loopback_record(seed, 30303);
            if record.node_id().unwrap().as_bytes()[0] & 0x80 != 0 {
                records.push(record);
            }
        }
        let learned: Vec<H256> = records.iter().map(|r| r.node_id().unwrap()).collect();

        let discv5 = server.discv5.as_mut().unwrap();
        let asked = discv5.next_lookup_id();
        let other = discv5.next_lookup_id();
        let seed_node = |seed| {
            let node = Node::from_enr(&loopback_record(seed, 30400)).unwrap();
            vec![(node.node_id(), node)]
        };
        let mut asking = IterativeLookup::new(asked, H256::zero(), seed_node(900));
        let _ = asking.next_to_query(1);
        discv5.active_lookups.push(asking);
        discv5
            .active_lookups
            .push(IterativeLookup::new(other, H256::zero(), seed_node(901)));
        assert!(discv5.register_findnode(
            H256::zero(),
            DiscoveryEndpoint::from_socket(sender_addr),
            Bytes::from_static(b"lookup01"),
            vec![256],
            Some(asked),
            Instant::now(),
        ));

        server
            .discv5_handle_nodes_message(
                NodesMessage {
                    req_id: Bytes::from_static(b"lookup01"),
                    total: 1,
                    nodes: records,
                },
                H256::zero(),
                sender_addr,
            )
            .await
            .unwrap();

        let discv5 = server.discv5.as_ref().unwrap();
        let asking = discv5
            .active_lookups
            .iter()
            .find(|l| l.id == asked)
            .unwrap();
        let bystander = discv5
            .active_lookups
            .iter()
            .find(|l| l.id == other)
            .unwrap();
        assert!(learned.iter().all(|id| asking.has_seen(id)));
        assert!(learned.iter().all(|id| !bystander.has_seen(id)));
        assert_eq!(
            asking.queries_in_flight(),
            0,
            "the completed query is accounted once"
        );
        assert!(discv5.pending_findnodes.is_empty());
        for id in learned {
            assert!(server.peer_table.get_contact(id).await.unwrap().is_some());
        }
    }
}
