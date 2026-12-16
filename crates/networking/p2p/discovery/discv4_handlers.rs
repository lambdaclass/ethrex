use crate::{
    discovery::{
        address::DiscoveryEndpoint,
        admission::ContactOrigin,
        lookup::{IterativeLookup, LOOKUP_ALPHA, LOOKUP_BUCKET_SIZE, LookupId},
    },
    discv4::{
        messages::{
            ENRRequestMessage, ENRResponseMessage, FindNodeMessage, Message, NeighborsMessage,
            PingMessage, PongMessage,
        },
        server::{Discv4Message, EXPIRATION_SECONDS, NeighborsOutcome},
    },
    metrics::METRICS,
    peer_table::{ContactValidation, DiscoveryProtocol, PeerTableServerProtocol as _, PingToken},
    types::{Endpoint, Node},
    utils::{
        get_msg_expiration_from_seconds, is_msg_expired, node_id, public_key_from_signing_key,
    },
};
use bytes::BytesMut;
use ethrex_common::{H256, H512};
use rand::rngs::OsRng;
use secp256k1::SecretKey;
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use tracing::{debug, trace};

use super::server::{DiscoveryServer, DiscoveryServerError};

/// Discv4 revalidation interval. Half the lifetime of an endpoint proof, so a reachable
/// node renews its bond before it expires.
const REVALIDATION_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60); // 6 hours

impl DiscoveryServer {
    pub(crate) async fn discv4_process_message(
        &mut self,
        Discv4Message {
            from,
            message,
            hash,
            sender_public_key,
        }: Discv4Message,
    ) -> Result<(), DiscoveryServerError> {
        // Ignore packets sent by ourselves
        if node_id(&sender_public_key) == self.local_node.node_id() {
            return Ok(());
        }
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv4_incoming(message.metric_label());
        }
        match message {
            Message::Ping(ping_message) => {
                trace!(protocol = "discv4", received = "Ping", msg = ?ping_message, from = %format!("{sender_public_key:#x}"));

                if is_msg_expired(ping_message.expiration) {
                    trace!(protocol = "discv4", "Ping expired, skipped");
                    return Ok(());
                }

                let node = Node::new(
                    from.ip().to_canonical(),
                    from.port(),
                    ping_message.from.tcp_port,
                    sender_public_key,
                );

                let _ = self.discv4_handle_ping(ping_message, hash, sender_public_key, node).await.inspect_err(|e| {
                    debug!(protocol = "discv4", sent = "Ping", to = %format!("{sender_public_key:#x}"), err = ?e, "Error handling message");
                });
            }
            Message::Pong(pong_message) => {
                trace!(protocol = "discv4", received = "Pong", msg = ?pong_message, from = %format!("{:#x}", sender_public_key));
                let node_id = node_id(&sender_public_key);
                self.discv4_handle_pong(pong_message, node_id, from).await?;
            }
            Message::FindNode(find_node_message) => {
                trace!(protocol = "discv4", received = "FindNode", msg = ?find_node_message, from = %format!("{:#x}", sender_public_key));

                if is_msg_expired(find_node_message.expiration) {
                    trace!(protocol = "discv4", "FindNode expired, skipped");
                    return Ok(());
                }

                self.discv4_handle_find_node(sender_public_key, find_node_message.target, from)
                    .await?;
            }
            Message::Neighbors(neighbors_message) => {
                trace!(protocol = "discv4", received = "Neighbors", msg = ?neighbors_message, from = %format!("{sender_public_key:#x}"));

                if is_msg_expired(neighbors_message.expiration) {
                    trace!(protocol = "discv4", "Neighbors expired, skipping");
                    return Ok(());
                }

                self.discv4_handle_neighbors(neighbors_message, sender_public_key, from)
                    .await?;
            }
            Message::ENRRequest(enrrequest_message) => {
                trace!(protocol = "discv4", received = "ENRRequest", msg = ?enrrequest_message, from = %format!("{sender_public_key:#x}"));

                if is_msg_expired(enrrequest_message.expiration) {
                    trace!(protocol = "discv4", "ENRRequest expired, skipping");
                    return Ok(());
                }

                self.discv4_handle_enr_request(sender_public_key, from, hash)
                    .await?;
            }
            Message::ENRResponse(enrresponse_message) => {
                trace!(protocol = "discv4", received = "ENRResponse", msg = ?enrresponse_message, from = %format!("{sender_public_key:#x}"));
                self.discv4_handle_enr_response(sender_public_key, from, *enrresponse_message)
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn discv4_revalidate(&mut self) -> Result<(), DiscoveryServerError> {
        if let Some(contact) = self
            .peer_table
            .get_contact_to_revalidate(REVALIDATION_INTERVAL, DiscoveryProtocol::Discv4)
            .await?
        {
            self.discv4_send_ping(&contact.node).await?;
        }
        Ok(())
    }

    #[allow(clippy::expect_used)]
    pub(crate) async fn discv4_lookup(&mut self) -> Result<(), DiscoveryServerError> {
        if self.discv4.is_none() {
            return Ok(());
        }

        // Remove finished lookups
        self.discv4
            .as_mut()
            .expect("discv4 state must exist")
            .active_lookups
            .retain(|(l, _)| !l.is_finished());

        // If a lookup is already active, advance it instead of starting a new
        // one. Lookups are timer-driven: each tick sends the next alpha queries.
        // Responses feed results into the lookup but don't trigger new queries,
        // which naturally throttles traffic.
        if !self
            .discv4
            .as_ref()
            .expect("discv4 state must exist")
            .active_lookups
            .is_empty()
        {
            return self.advance_v4_lookup().await;
        }

        // Generate random target
        let random_priv_key = SecretKey::new(&mut OsRng);
        let random_pub_key = public_key_from_signing_key(&random_priv_key);
        let target_id = node_id(&random_pub_key);

        // Seed with closest known nodes from the connection pool
        let seed = self
            .peer_table
            .get_closest_from_pool(target_id, LOOKUP_BUCKET_SIZE)
            .await?;
        if seed.is_empty() {
            trace!(
                protocol = "discv4",
                "No seeds for lookup, connection pool empty"
            );
            return Ok(());
        }

        trace!(
            protocol = "discv4",
            seeds = seed.len(),
            "Starting new iterative lookup"
        );
        let lookup_id = self
            .discv4
            .as_mut()
            .expect("discv4 state must exist")
            .next_lookup_id();
        let lookup = IterativeLookup::new(lookup_id, target_id, seed);

        // Sign one FindNode message for this target
        let expiration = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        let msg = Message::FindNode(FindNodeMessage::new(random_pub_key, expiration));
        let mut buf = BytesMut::new();
        msg.encode_with_header(&mut buf, &self.signer);

        let discv4 = self.discv4.as_mut().expect("discv4 state must exist");
        discv4.active_lookups.push((lookup, buf));

        // Fire the initial queries for the new lookup
        self.advance_v4_lookup().await
    }

    #[allow(clippy::expect_used)]
    async fn advance_v4_lookup(&mut self) -> Result<(), DiscoveryServerError> {
        let discv4 = match &mut self.discv4 {
            Some(s) => s,
            None => return Ok(()),
        };

        if discv4.active_lookups.is_empty() {
            return Ok(());
        }

        // Collect queries from all active lookups
        let mut queries: Vec<(LookupId, H256, Node, BytesMut)> = Vec::new();
        for (lookup, message) in discv4.active_lookups.iter_mut() {
            for (node_id, node) in lookup.next_to_query(LOOKUP_ALPHA) {
                queries.push((lookup.id, node_id, node, message.clone()));
            }
        }

        if !queries.is_empty() {
            trace!(
                protocol = "discv4",
                count = queries.len(),
                "Advancing lookups, querying nodes"
            );
        }

        for (owner, node_id, node, message) in queries {
            // Neighbors carries no request id: one FindNode per node at a time, and none
            // while a completed answer's deadline has not passed.
            let can_send = self
                .discv4
                .as_ref()
                .is_some_and(|discv4| discv4.can_send_find_node(&node_id));
            if !can_send {
                self.discv4_complete_lookup_query(owner, false);
                continue;
            }
            if let Err(e) = self.udp_socket.send_to(&message, &node.udp_addr()).await {
                debug!(protocol = "discv4", sending = "FindNode", addr = ?node.udp_addr(), err=?e, "Error sending message");
                self.peer_table.set_disposable(node_id)?;
                METRICS.record_new_discarded_node();
                self.discv4_complete_lookup_query(owner, false);
            } else {
                #[cfg(feature = "metrics")]
                {
                    use ethrex_metrics::p2p::METRICS_P2P;
                    METRICS_P2P.inc_discv4_outgoing("FindNode");
                }
                let registered = self
                    .discv4
                    .as_mut()
                    .expect("discv4 state must exist")
                    .register_find_node(
                        node_id,
                        DiscoveryEndpoint::of_node(&node),
                        owner,
                        Instant::now(),
                    );
                if !registered {
                    self.discv4_complete_lookup_query(owner, false);
                }
            }
        }
        Ok(())
    }

    /// Ends one query of lookup `owner`: as answered when `responded`, as timed out
    /// otherwise. A finished lookup has nothing left to account.
    pub(crate) fn discv4_complete_lookup_query(&mut self, owner: LookupId, responded: bool) {
        if let Some((lookup, _)) = self.discv4.as_mut().and_then(|discv4| {
            discv4
                .active_lookups
                .iter_mut()
                .find(|(l, _)| l.id == owner)
        }) {
            if responded {
                lookup.record_response();
            } else {
                lookup.record_timeout();
            }
        }
    }

    pub(crate) async fn discv4_enr_lookup(&mut self) -> Result<(), DiscoveryServerError> {
        if let Some(contact) = self.peer_table.get_contact_for_enr_lookup().await? {
            self.discv4_send_enr_request(&contact.node).await?;
        }
        Ok(())
    }

    pub(crate) async fn discv4_send_ping(
        &mut self,
        node: &Node,
    ) -> Result<(), DiscoveryServerError> {
        let expiration: u64 = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        let from = Endpoint {
            ip: self.local_node.ip,
            udp_port: self.local_node.udp_port,
            tcp_port: self.local_node.tcp_port,
        };
        let to = Endpoint {
            ip: node.ip,
            udp_port: node.udp_port,
            tcp_port: node.tcp_port,
        };
        let enr_seq = self.local_node_record.seq;
        let ping = Message::Ping(PingMessage::new(from, to, expiration).with_enr_seq(enr_seq));
        let ping_hash = self.discv4_send_else_dispose(ping, node).await?;
        let sent_at = Instant::now();
        trace!(protocol = "discv4", sent = "Ping", to = %format!("{:#x}", node.public_key));
        // Queued before this handler returns, so the peer table applies it before
        // any PONG the discovery actor handles afterwards.
        self.peer_table.record_ping_sent(
            node.node_id(),
            PingToken::V4(ping_hash),
            DiscoveryEndpoint::of_node(node),
            sent_at,
        )?;
        METRICS.record_ping_sent().await;
        Ok(())
    }

    async fn discv4_send_pong(
        &self,
        ping_hash: H256,
        node: &Node,
    ) -> Result<(), DiscoveryServerError> {
        let expiration: u64 = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        let to = Endpoint {
            ip: node.ip,
            udp_port: node.udp_port,
            tcp_port: node.tcp_port,
        };
        let enr_seq = self.local_node_record.seq;
        let pong = Message::Pong(PongMessage::new(to, ping_hash, expiration).with_enr_seq(enr_seq));
        self.discv4_send(pong, node.udp_addr()).await?;
        trace!(protocol = "discv4", sent = "Pong", to = %format!("{:#x}", node.public_key));
        Ok(())
    }

    async fn discv4_send_neighbors(
        &self,
        neighbors: Vec<Node>,
        to: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let expiration: u64 = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        let msg = Message::Neighbors(NeighborsMessage::new(neighbors, expiration));
        self.discv4_send(msg, to).await?;
        trace!(protocol = "discv4", sent = "Neighbors", %to);
        Ok(())
    }

    async fn discv4_send_enr_request(&mut self, node: &Node) -> Result<(), DiscoveryServerError> {
        let expiration: u64 = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        let enr_request = Message::ENRRequest(ENRRequestMessage { expiration });
        let enr_request_hash = self.discv4_send_else_dispose(enr_request, node).await?;
        self.peer_table.record_enr_request_sent(
            node.node_id(),
            enr_request_hash,
            DiscoveryEndpoint::of_node(node),
            Instant::now(),
        )?;
        Ok(())
    }

    async fn discv4_send_enr_response(
        &self,
        request_hash: H256,
        from: std::net::SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let node_record = &self.local_node_record;
        let response = ENRResponseMessage::new(request_hash, node_record.clone());
        let msg = Message::ENRResponse(Box::new(response));
        self.discv4_send(msg, from).await?;
        Ok(())
    }

    async fn discv4_handle_ping(
        &mut self,
        ping_message: PingMessage,
        hash: H256,
        sender_public_key: H512,
        node: Node,
    ) -> Result<(), DiscoveryServerError> {
        self.discv4_send_pong(hash, &node).await?;

        // Bond with a new contact at the endpoint the table holds for it, which is where
        // the PING is registered and the only place its PONG counts from.
        if let Some(retained) = self
            .peer_table
            .insert_if_new(node.clone(), DiscoveryProtocol::Discv4)
            .await
            .unwrap_or(None)
        {
            self.discv4_send_ping(&retained).await?;
            return Ok(());
        }
        let node_id = node_id(&sender_public_key);
        let Some(contact) = self.peer_table.get_contact(node_id).await? else {
            return Ok(());
        };
        let now = Instant::now();
        // Only an existing bond for the address the PING came from vouches for its
        // sequence number; without one, bond the usual way first.
        if !contact.has_live_proof_v4_from(node.ip, now) {
            if !contact.has_pending_ping(DiscoveryProtocol::Discv4, now) {
                self.discv4_send_ping(&contact.node).await?;
            }
            return Ok(());
        }
        let stored_enr_seq = contact.record.as_ref().map(|r| r.seq);
        if let (Some(received), Some(stored)) = (ping_message.enr_seq, stored_enr_seq)
            && received > stored
            && !contact.has_pending_enr_request(now)
        {
            self.discv4_send_enr_request(&contact.node).await?;
        }
        Ok(())
    }

    /// Handles a PONG signed by `node_id` that arrived from `from`.
    ///
    /// Only a live PONG echoing the hash of our outstanding PING to that node and
    /// socket is acted upon: it then feeds the external-address predictor and, if it
    /// advertises a newer record, triggers an ENRRequest unless one is outstanding.
    pub(crate) async fn discv4_handle_pong(
        &mut self,
        message: PongMessage,
        node_id: H256,
        from: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        if is_msg_expired(message.expiration) {
            trace!(protocol = "discv4", "Pong expired, skipped");
            return Ok(());
        }
        let Some(accepted) = self
            .peer_table
            .record_pong_received(
                node_id,
                PingToken::V4(message.ping_hash),
                DiscoveryEndpoint::from_socket(from),
            )
            .await?
        else {
            trace!(protocol = "discv4", "Dropping uncorrelated Pong");
            return Ok(());
        };

        trace!(protocol = "discv4", observed_ip = %message.to.ip, "Recorded discv4 PONG IP vote");
        self.observe_external_address(accepted.source.ip, message.to.ip, "discv4");

        if let (Some(received), Some(stored)) = (message.enr_seq, accepted.cached_enr_seq)
            && received > stored
            && !accepted.enr_request_outstanding
        {
            self.discv4_send_enr_request(&accepted.node).await?;
        }

        Ok(())
    }

    /// Answers a FindNode from a bonded node at the socket it came from. The bond covers
    /// the sender's IP, so behind a NAT that socket may no longer be the one we hold.
    async fn discv4_handle_find_node(
        &mut self,
        sender_public_key: H512,
        target: H512,
        from: std::net::SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let sender_id = node_id(&sender_public_key);
        if self
            .discv4_validate_contact(sender_public_key, sender_id, from, "FindNode")
            .await
            .is_ok()
        {
            let target_id = node_id(&target);
            let neighbors = self.peer_table.get_closest_nodes(target_id).await?;

            for chunk in neighbors.chunks(8) {
                let _ = self.discv4_send_neighbors(chunk.to_vec(), from).await;
            }
        }
        Ok(())
    }

    /// Handles a Neighbors packet signed by the holder of `sender_public_key` that
    /// arrived from `from`.
    ///
    /// The packet is first checked against the FindNode it claims to answer and its
    /// budgets ([`Discv4State::accept_neighbors_packet`]); only entries it accepts
    /// reach admission, and only what admission retains reaches the lookup that sent
    /// the query.
    ///
    /// [`Discv4State::accept_neighbors_packet`]: crate::discv4::server::Discv4State::accept_neighbors_packet
    pub(crate) async fn discv4_handle_neighbors(
        &mut self,
        neighbors_message: NeighborsMessage,
        sender_public_key: H512,
        from: SocketAddr,
    ) -> Result<(), DiscoveryServerError> {
        let sender_id = node_id(&sender_public_key);
        let local_node_id = self.local_node.node_id();
        let Some(discv4) = self.discv4.as_mut() else {
            return Ok(());
        };
        let outcome = discv4.accept_neighbors_packet(
            sender_id,
            DiscoveryEndpoint::from_socket(from),
            neighbors_message.nodes,
            local_node_id,
            Instant::now(),
        );
        let (candidates, owner, completed) = match outcome {
            NeighborsOutcome::Unsolicited => {
                trace!(
                    protocol = "discv4",
                    from = %format!("{sender_public_key:#x}"),
                    "Dropping unsolicited Neighbors (no pending FindNode)"
                );
                return Ok(());
            }
            NeighborsOutcome::Rejected { owner } => {
                trace!(protocol = "discv4", from = %format!("{sender_public_key:#x}"), "Refused over-budget Neighbors");
                self.discv4_complete_lookup_query(owner, true);
                return Ok(());
            }
            NeighborsOutcome::Accepted {
                candidates,
                owner,
                completed,
            } => (candidates, owner, completed),
        };

        let admitted = if candidates.is_empty() {
            Vec::new()
        } else {
            self.peer_table
                .admit_discovery_batch(
                    ContactOrigin::referral(sender_id, from.ip()),
                    DiscoveryProtocol::Discv4,
                    candidates,
                )
                .await?
        };

        // Feed only the lookup that sent the query (but don't advance it: the timer
        // drives lookup progress so that traffic stays controlled).
        if let Some((lookup, _)) = self.discv4.as_mut().and_then(|discv4| {
            discv4
                .active_lookups
                .iter_mut()
                .find(|(l, _)| l.id == owner)
        }) {
            lookup.feed_results(
                admitted
                    .into_iter()
                    .map(|contact| (contact.node_id, contact.node))
                    .collect(),
            );
        }
        if completed {
            self.discv4_complete_lookup_query(owner, true);
        }
        Ok(())
    }

    async fn discv4_handle_enr_request(
        &mut self,
        sender_public_key: H512,
        from: std::net::SocketAddr,
        hash: H256,
    ) -> Result<(), DiscoveryServerError> {
        let node_id = node_id(&sender_public_key);

        if self
            .discv4_validate_contact(sender_public_key, node_id, from, "ENRRequest")
            .await
            .is_err()
        {
            return Ok(());
        }

        if self.discv4_send_enr_response(hash, from).await.is_err() {
            return Ok(());
        }

        self.peer_table.mark_knows_us(node_id)?;
        Ok(())
    }

    async fn discv4_handle_enr_response(
        &mut self,
        sender_public_key: H512,
        from: std::net::SocketAddr,
        enr_response_message: ENRResponseMessage,
    ) -> Result<(), DiscoveryServerError> {
        let node_id = node_id(&sender_public_key);
        let stored = self
            .peer_table
            .accept_enr_response(
                node_id,
                DiscoveryEndpoint::from_socket(from),
                enr_response_message.request_hash,
                enr_response_message.node_record,
            )
            .await?;
        if !stored {
            debug!(protocol = "discv4", received = "ENRResponse", from = %format!("{sender_public_key:#x}"), "ENRResponse not accepted");
        }
        Ok(())
    }

    async fn discv4_validate_contact(
        &mut self,
        sender_public_key: H512,
        node_id: H256,
        from: std::net::SocketAddr,
        message_type: &str,
    ) -> Result<(), DiscoveryServerError> {
        match self.peer_table.validate_contact(node_id, from.ip()).await? {
            ContactValidation::UnknownContact => {
                debug!(protocol = "discv4", received = message_type, to = %format!("{sender_public_key:#x}"), "Unknown contact, skipping");
                Err(DiscoveryServerError::InvalidContact)
            }
            ContactValidation::InvalidContact => {
                debug!(protocol = "discv4", received = message_type, to = %format!("{sender_public_key:#x}"), "Contact not validated, skipping");
                Err(DiscoveryServerError::InvalidContact)
            }
            ContactValidation::IpMismatch => {
                debug!(protocol = "discv4", received = message_type, to = %format!("{sender_public_key:#x}"), "IP address mismatch, skipping");
                Err(DiscoveryServerError::InvalidContact)
            }
            ContactValidation::Valid(_) => Ok(()),
        }
    }

    async fn discv4_send(
        &self,
        message: Message,
        addr: std::net::SocketAddr,
    ) -> Result<usize, DiscoveryServerError> {
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv4_outgoing(message.metric_label());
        }
        let mut buf = BytesMut::new();
        message.encode_with_header(&mut buf, &self.signer);
        Self::ensure_outbound_size(&buf)?;
        Ok(self.udp_socket.send_to(&buf, addr).await.inspect_err(
            |e| debug!(protocol = "discv4", sending = ?message, addr = ?addr, err=?e, "Error sending message"),
        )?)
    }

    #[allow(clippy::expect_used, clippy::indexing_slicing)]
    async fn discv4_send_else_dispose(
        &mut self,
        message: Message,
        node: &Node,
    ) -> Result<H256, DiscoveryServerError> {
        #[cfg(feature = "metrics")]
        {
            use ethrex_metrics::p2p::METRICS_P2P;
            METRICS_P2P.inc_discv4_outgoing(message.metric_label());
        }
        let mut buf = BytesMut::new();
        message.encode_with_header(&mut buf, &self.signer);
        let message_hash: [u8; 32] = buf[..32]
            .try_into()
            .expect("first 32 bytes are the message hash");
        Self::ensure_outbound_size(&buf)?;
        if let Err(e) = self.udp_socket.send_to(&buf, node.udp_addr()).await {
            debug!(protocol = "discv4", sending = ?message, addr = ?node.udp_addr(), to = ?node.node_id(), err=?e, "Error sending message");
            self.peer_table.set_disposable(node.node_id())?;
            METRICS.record_new_discarded_node();
            return Err(e.into());
        }
        Ok(H256::from(message_hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        discovery::admission::VerifiedCandidate,
        discv4::messages::Packet,
        peer_table::{PeerTableServer, TARGET_PEERS},
        types::{INITIAL_ENR_SEQ, NodeRecord},
    };
    use std::{net::Ipv4Addr, sync::Arc};
    use tokio::net::UdpSocket;

    fn key(seed: u8) -> SecretKey {
        SecretKey::from_slice(&[seed; 32]).unwrap()
    }

    async fn socket() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    }

    /// The node of `key` at `addr`.
    fn node_at(key: &SecretKey, addr: SocketAddr) -> Node {
        let public_key = public_key_from_signing_key(key);
        Node::new(addr.ip(), addr.port(), addr.port(), public_key)
    }

    async fn server() -> DiscoveryServer {
        let signer = key(1);
        let local_node = node_at(&signer, (Ipv4Addr::LOCALHOST, 30303).into());
        let record = NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &signer).unwrap();
        let peer_table = PeerTableServer::spawn(local_node.node_id(), TARGET_PEERS, {
            ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap()
        });
        let socket = Arc::new(socket().await.0);
        DiscoveryServer::new_for_dual_protocol_test(local_node, record, signer, socket, peer_table)
    }

    /// Delivers `message`, signed by `key`, as if it came from `from`.
    async fn deliver(
        server: &mut DiscoveryServer,
        message: Message,
        key: &SecretKey,
        from: SocketAddr,
    ) -> H256 {
        let mut wire = BytesMut::new();
        message.encode_with_header(&mut wire, key);
        let packet = Packet::decode(&wire).unwrap();
        let hash = packet.get_hash();
        server
            .discv4_process_message(Discv4Message::from(packet, from))
            .await
            .unwrap();
        hash
    }

    async fn receive(socket: &UdpSocket) -> Packet {
        let mut buf = [0u8; 2048];
        let received = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buf));
        let len = received.await.expect("a packet must arrive").unwrap();
        Packet::decode(&buf[..len]).unwrap()
    }

    fn ping(from: SocketAddr) -> Message {
        let endpoint = Endpoint {
            ip: from.ip(),
            udp_port: from.port(),
            tcp_port: from.port(),
        };
        let expiration = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        Message::Ping(PingMessage::new(endpoint, endpoint, expiration))
    }

    /// Answers the PING the server sent to `socket`, completing the bond.
    async fn answer_ping(
        server: &mut DiscoveryServer,
        socket: &UdpSocket,
        key: &SecretKey,
        from: SocketAddr,
    ) {
        let packet = receive(socket).await;
        assert!(matches!(packet.get_message(), Message::Ping(_)));
        let endpoint = Endpoint {
            ip: from.ip(),
            udp_port: 30303,
            tcp_port: 30303,
        };
        let expiration = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        let pong = Message::Pong(PongMessage::new(endpoint, packet.get_hash(), expiration));
        deliver(server, pong, key, from).await;
    }

    #[tokio::test]
    async fn a_ping_from_elsewhere_is_bonded_at_the_retained_endpoint() {
        let mut server = server().await;
        let peer_key = key(2);
        let (home, home_addr) = socket().await;
        let (elsewhere, elsewhere_addr) = socket().await;
        let record =
            NodeRecord::from_node(&node_at(&peer_key, home_addr), INITIAL_ENR_SEQ, &peer_key)
                .unwrap();
        let node_id = record.node_id().unwrap();

        // A signed record is pooled, and its routing contact then pruned.
        let table = server.peer_table.clone();
        let origin = ContactOrigin::referral(H256::repeat_byte(9), home_addr.ip());
        let candidate = VerifiedCandidate::from_record(record).unwrap();
        table
            .admit_discovery_batch(origin, DiscoveryProtocol::Discv5, vec![candidate])
            .await
            .unwrap();
        table.set_disposable(node_id).unwrap();
        table.prune_table().unwrap();
        assert!(table.get_contact(node_id).await.unwrap().is_none());

        // The node's PING arrives from another socket: that is where the PONG goes, but the
        // bond is sought where the node said it lives, and completes there.
        let hash = deliver(&mut server, ping(elsewhere_addr), &peer_key, elsewhere_addr).await;
        let answer = receive(&elsewhere).await;
        assert!(matches!(answer.get_message(), Message::Pong(pong) if pong.ping_hash == hash));
        answer_ping(&mut server, &home, &peer_key, home_addr).await;
        let contact = table.get_contact(node_id).await.unwrap().unwrap();
        assert_eq!(contact.node.udp_addr(), home_addr);
        assert!(contact.has_live_proof_v4_from(home_addr.ip(), Instant::now()));
        assert!(elsewhere.try_recv(&mut [0; 2048]).is_err());
    }

    #[tokio::test]
    async fn neighbors_go_to_the_socket_that_asked() {
        let mut server = server().await;
        let peer_key = key(3);
        let (bonded, bonded_addr) = socket().await;
        deliver(&mut server, ping(bonded_addr), &peer_key, bonded_addr).await;
        let answer = receive(&bonded).await;
        assert!(matches!(answer.get_message(), Message::Pong(_)));
        answer_ping(&mut server, &bonded, &peer_key, bonded_addr).await;

        // A NAT gave the node another source port since; the bond covers its address.
        let (rebound, rebound_addr) = socket().await;
        let expiration = get_msg_expiration_from_seconds(EXPIRATION_SECONDS);
        let target = public_key_from_signing_key(&key(4));
        let find_node = Message::FindNode(FindNodeMessage::new(target, expiration));
        deliver(&mut server, find_node, &peer_key, rebound_addr).await;
        let answer = receive(&rebound).await;
        assert!(matches!(answer.get_message(), Message::Neighbors(_)));
        assert!(bonded.try_recv(&mut [0; 2048]).is_err());
    }
}
