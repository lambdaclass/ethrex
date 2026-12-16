use bytes::Bytes;
use ethrex_common::H256;
use ethrex_p2p::discovery::DiscoveryServer;
use ethrex_p2p::discovery::address::DiscoveryEndpoint;
use ethrex_p2p::discovery::ip_predictor::IP_VOTE_THRESHOLD;
use ethrex_p2p::discv5::messages::PongMessage;
use ethrex_p2p::discv5::session::Session;
use ethrex_p2p::peer_table::{PeerTable, PeerTableServer, PeerTableServerProtocol as _, PingToken};
use ethrex_p2p::types::{Node, NodeRecord, NodeRecordPairs};
use ethrex_storage::{EngineType, Store};
use rand::{SeedableRng, rngs::StdRng};
use secp256k1::SecretKey;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Instant,
};
use tokio::net::UdpSocket;

async fn test_server(peer_table: Option<PeerTable>) -> DiscoveryServer {
    let local_node = Node::from_enode_url(
        "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@18.138.108.67:30303",
    ).expect("Bad enode url");
    let signer = SecretKey::new(&mut rand::rngs::OsRng);
    let local_node_record = NodeRecord::from_node(&local_node, 1, &signer).unwrap();
    let peer_table = peer_table.unwrap_or_else(|| {
        PeerTableServer::spawn(
            local_node.node_id(),
            10,
            Store::new("", EngineType::InMemory).expect("Failed to create store"),
        )
    });
    DiscoveryServer::new_for_discv5_test(
        local_node,
        local_node_record,
        signer,
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        peer_table,
    )
}

/// Helper to get a mutable reference to the discv5 state.
fn discv5(server: &mut DiscoveryServer) -> &mut ethrex_p2p::discv5::server::Discv5State {
    server.discv5.as_mut().expect("discv5 state must exist")
}

#[tokio::test]
async fn test_next_nonce_counter() {
    let mut rng = StdRng::seed_from_u64(7);
    let mut server = test_server(None).await;

    let n1 = discv5(&mut server).next_nonce(&mut rng);
    let n2 = discv5(&mut server).next_nonce(&mut rng);

    assert_eq!(&n1[..4], &[0, 0, 0, 0]);
    assert_eq!(&n2[..4], &[0, 0, 0, 1]);
    assert_ne!(&n1[4..], &n2[4..]);
}

#[tokio::test]
async fn test_whoareyou_rate_limiting() {
    let mut server = test_server(None).await;

    let nonce = [0u8; 12];
    let addr: SocketAddr = "8.8.8.8:30303".parse().unwrap();
    let src_id1 = H256::from_low_u64_be(1);
    let src_id2 = H256::from_low_u64_be(2);
    let src_id3 = H256::from_low_u64_be(3);

    assert!(discv5(&mut server).whoareyou_rate_limit.is_empty());

    let _ = server.discv5_send_who_are_you(nonce, src_id1, addr).await;

    // Rate limit is keyed by (IP, node_id)
    assert!(
        discv5(&mut server)
            .whoareyou_rate_limit
            .peek(&(addr.ip(), src_id1))
            .is_some()
    );
    assert!(
        discv5(&mut server)
            .pending_challenges
            .contains(&(src_id1, DiscoveryEndpoint::from_socket(addr)))
    );

    // Same IP but different node_id should NOT be rate limited
    let _ = server.discv5_send_who_are_you(nonce, src_id2, addr).await;

    assert!(
        discv5(&mut server)
            .pending_challenges
            .contains(&(src_id2, DiscoveryEndpoint::from_socket(addr)))
    );

    // Same node_id and same IP should be rate limited
    let _ = server.discv5_send_who_are_you(nonce, src_id1, addr).await;

    let addr2: SocketAddr = "8.8.4.4:30303".parse().unwrap();
    let _ = server.discv5_send_who_are_you(nonce, src_id3, addr2).await;

    assert!(
        discv5(&mut server)
            .pending_challenges
            .contains(&(src_id3, DiscoveryEndpoint::from_socket(addr2)))
    );
    assert_eq!(discv5(&mut server).whoareyou_rate_limit.len(), 3);
}

#[tokio::test]
async fn test_global_whoareyou_rate_limiting() {
    let mut server = test_server(None).await;
    let nonce = [0u8; 12];

    discv5(&mut server).whoareyou_global_window_start = Instant::now();

    // Send 100 WHOAREYOU packets to different IPs (hits global limit)
    for i in 0..100u32 {
        let ip = format!("10.0.{}.{}", i / 256, i % 256);
        let addr: SocketAddr = format!("{ip}:30303").parse().unwrap();
        let src_id = H256::from_low_u64_be(i as u64 + 1);
        let _ = server.discv5_send_who_are_you(nonce, src_id, addr).await;
    }
    assert_eq!(discv5(&mut server).pending_challenges.len(), 100);

    // The 101st packet from a new IP should be dropped by the global limit
    let addr_over_limit: SocketAddr = "10.1.0.0:30303".parse().unwrap();
    let src_id_over = H256::from_low_u64_be(1000);
    let _ = server
        .discv5_send_who_are_you(nonce, src_id_over, addr_over_limit)
        .await;
    assert!(
        !discv5(&mut server)
            .pending_challenges
            .contains(&(src_id_over, DiscoveryEndpoint::from_socket(addr_over_limit)))
    );
    assert_eq!(discv5(&mut server).pending_challenges.len(), 100);
}

#[tokio::test]
async fn test_whoareyou_rate_limit_lru_cache_works() {
    let mut server = test_server(None).await;
    let nonce = [0u8; 12];

    // Bypass the global rate limit so we can insert many entries
    discv5(&mut server).whoareyou_global_window_start =
        Instant::now() - std::time::Duration::from_secs(10);

    for i in 0..200u32 {
        discv5(&mut server).whoareyou_global_count = 0;
        let ip = format!("10.{}.{}.{}", i / 65536, (i / 256) % 256, i % 256);
        let addr: SocketAddr = format!("{ip}:30303").parse().unwrap();
        let src_id = H256::from_low_u64_be(i as u64 + 1);
        let _ = server.discv5_send_who_are_you(nonce, src_id, addr).await;
    }

    assert_eq!(discv5(&mut server).whoareyou_rate_limit.len(), 200);
    assert!(discv5(&mut server).whoareyou_rate_limit.len() <= 10_000);
}

/// A signed record for a remote node at `ip`, and the node it describes.
fn remote(seed: u8, ip: Ipv4Addr, seq: u64) -> (NodeRecord, Node) {
    let signer = SecretKey::from_slice(&[seed.max(1); 32]).unwrap();
    let record = NodeRecord::from_pairs(
        seq,
        &signer,
        NodeRecordPairs {
            ip: Some(ip),
            udp_port: Some(30303),
            tcp_port: Some(30303),
            ..Default::default()
        },
    )
    .unwrap();
    let node = Node::from_enr(&record).unwrap();
    (record, node)
}

/// Registers an outstanding discv5 PING to `node` with request id `req_id`.
fn ping_sent(peer_table: &PeerTable, node: &Node, req_id: &Bytes) {
    peer_table
        .record_ping_sent(
            node.node_id(),
            PingToken::V5(req_id.clone()),
            DiscoveryEndpoint::of_node(node),
            Instant::now(),
        )
        .unwrap();
}

#[tokio::test]
async fn test_enr_update_request_on_pong() {
    let local_node = Node::from_enode_url(
        "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@18.138.108.67:30303",
    ).expect("Bad enode url");
    let signer = SecretKey::new(&mut rand::rngs::OsRng);
    let local_node_record = NodeRecord::from_node(&local_node, 1, &signer).unwrap();

    let (remote_record, remote_node) = remote(7, Ipv4Addr::LOCALHOST, 5);
    let remote_node_id = remote_node.node_id();
    let remote_addr = remote_node.udp_addr();

    let peer_table = PeerTableServer::spawn(
        local_node.node_id(),
        10,
        Store::new("", EngineType::InMemory).expect("Failed to create store"),
    );

    peer_table.new_contact_records(vec![remote_record]).unwrap();

    let mut server = DiscoveryServer::new_for_discv5_test(
        local_node,
        local_node_record,
        signer,
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        peer_table.clone(),
    );
    discv5(&mut server).insert_session(
        remote_node_id,
        DiscoveryEndpoint::of_node(&remote_node),
        Session {
            outbound_key: [0u8; 16],
            inbound_key: [0u8; 16],
        },
        Instant::now(),
    );

    let contact = server.peer_table.get_contact(remote_node_id).await.unwrap();
    assert!(
        contact.is_some(),
        "Contact should have been added to peer_table"
    );
    let contact = contact.unwrap();
    assert_eq!(
        contact.record.as_ref().map(|r| r.seq),
        Some(5),
        "Contact should have ENR with seq=5"
    );

    // Test 1: PONG with same enr_seq should NOT trigger FINDNODE
    let req_id = Bytes::from(vec![1, 2, 3]);
    ping_sent(&peer_table, &remote_node, &req_id);
    let pong_same_seq = PongMessage {
        req_id,
        enr_seq: 5,
        recipient_addr: "127.0.0.1:30303".parse().unwrap(),
    };
    let initial_pending_count = discv5(&mut server).pending_by_nonce.len();
    server
        .discv5_handle_pong(pong_same_seq, remote_node_id, remote_addr)
        .await
        .expect("handle_pong failed for matching enr_seq");
    assert_eq!(
        discv5(&mut server).pending_by_nonce.len(),
        initial_pending_count
    );

    // Test 2: PONG with higher enr_seq should trigger FINDNODE
    let req_id = Bytes::from(vec![4, 5, 6]);
    ping_sent(&peer_table, &remote_node, &req_id);
    let pong_higher_seq = PongMessage {
        req_id,
        enr_seq: 10,
        recipient_addr: "127.0.0.1:30303".parse().unwrap(),
    };
    server
        .discv5_handle_pong(pong_higher_seq, remote_node_id, remote_addr)
        .await
        .expect("handle_pong failed for higher enr_seq");
    assert_eq!(
        discv5(&mut server).pending_by_nonce.len(),
        initial_pending_count + 1
    );
    assert!(discv5(&mut server).has_pending_refresh(remote_node_id));

    // Test 3: PONG with lower enr_seq should NOT trigger FINDNODE
    let req_id = Bytes::from(vec![7, 8, 9]);
    ping_sent(&peer_table, &remote_node, &req_id);
    let pong_lower_seq = PongMessage {
        req_id,
        enr_seq: 3,
        recipient_addr: "127.0.0.1:30303".parse().unwrap(),
    };
    server
        .discv5_handle_pong(pong_lower_seq, remote_node_id, remote_addr)
        .await
        .expect("handle_pong failed for lower enr_seq");
    assert_eq!(
        discv5(&mut server).pending_by_nonce.len(),
        initial_pending_count + 1
    );

    // Test 4: a second newer-seq PONG while the refresh is outstanding sends nothing.
    let req_id = Bytes::from(vec![10, 11, 12]);
    ping_sent(&peer_table, &remote_node, &req_id);
    let pong_again = PongMessage {
        req_id,
        enr_seq: 11,
        recipient_addr: "127.0.0.1:30303".parse().unwrap(),
    };
    server
        .discv5_handle_pong(pong_again, remote_node_id, remote_addr)
        .await
        .unwrap();
    assert_eq!(
        discv5(&mut server).pending_by_nonce.len(),
        initial_pending_count + 1,
        "at most one refresh may be outstanding per peer"
    );
}

/// Sends the four kinds of uncorrelated PONG for `node`: no PING outstanding, a
/// forged request id, the right id from another socket, and an unknown identity.
/// Leaves the genuine PING (`real`) outstanding.
async fn send_uncorrelated_pongs(
    server: &mut DiscoveryServer,
    peer_table: &PeerTable,
    node: &Node,
    enr_seq: u64,
) {
    let pong = |req_id: &'static [u8]| PongMessage {
        req_id: Bytes::from_static(req_id),
        enr_seq,
        recipient_addr: "81.2.69.160:30303".parse().unwrap(),
    };
    server
        .discv5_handle_pong(pong(b"none"), node.node_id(), node.udp_addr())
        .await
        .unwrap();
    ping_sent(peer_table, node, &Bytes::from_static(b"real"));
    server
        .discv5_handle_pong(pong(b"forged"), node.node_id(), node.udp_addr())
        .await
        .unwrap();
    let wrong_port = SocketAddr::new(node.ip, node.udp_port.wrapping_add(1));
    server
        .discv5_handle_pong(pong(b"real"), node.node_id(), wrong_port)
        .await
        .unwrap();
    server
        .discv5_handle_pong(pong(b"real"), H256::repeat_byte(0x42), node.udp_addr())
        .await
        .unwrap();
}

#[tokio::test]
async fn test_uncorrelated_pong_never_votes() {
    let peer_table = PeerTableServer::spawn(
        H256::zero(),
        10,
        Store::new("", EngineType::InMemory).expect("Failed to create store"),
    );
    // A public contact, so an accepted PONG from it is an eligible vote. Its PONGs
    // advertise the cached sequence number, so no refresh is ever sent.
    let (record, node) = remote(9, Ipv4Addr::new(8, 8, 1, 1), 1);
    peer_table.new_contact_records(vec![record]).unwrap();
    let mut server = test_server(Some(peer_table.clone())).await;

    send_uncorrelated_pongs(&mut server, &peer_table, &node, 1).await;
    assert_eq!(
        server.ip_predictor.voter_count(),
        0,
        "no rejected PONG may vote"
    );

    let genuine = PongMessage {
        req_id: Bytes::from_static(b"real"),
        enr_seq: 1,
        recipient_addr: "81.2.69.160:30303".parse().unwrap(),
    };
    server
        .discv5_handle_pong(genuine.clone(), node.node_id(), node.udp_addr())
        .await
        .unwrap();
    assert_eq!(
        server.ip_predictor.voter_count(),
        1,
        "the genuine PONG survives the rejected ones and votes"
    );
    // Replaying it finds no outstanding PING.
    server
        .discv5_handle_pong(genuine, node.node_id(), node.udp_addr())
        .await
        .unwrap();
    assert_eq!(
        server
            .ip_predictor
            .votes_for("81.2.69.160".parse().unwrap()),
        1
    );
}

#[tokio::test]
async fn test_uncorrelated_pong_never_refreshes() {
    let peer_table = PeerTableServer::spawn(
        H256::zero(),
        10,
        Store::new("", EngineType::InMemory).expect("Failed to create store"),
    );
    // A loopback contact, reachable from the test socket, whose PONGs advertise a
    // newer record than the one cached.
    let (record, node) = remote(10, Ipv4Addr::LOCALHOST, 1);
    peer_table.new_contact_records(vec![record]).unwrap();
    let mut server = test_server(Some(peer_table.clone())).await;
    let before = discv5(&mut server).pending_by_nonce.len();

    send_uncorrelated_pongs(&mut server, &peer_table, &node, 99).await;
    assert_eq!(
        discv5(&mut server).pending_by_nonce.len(),
        before,
        "no rejected PONG may trigger a refresh"
    );

    let genuine = PongMessage {
        req_id: Bytes::from_static(b"real"),
        enr_seq: 99,
        recipient_addr: "127.0.0.1:30303".parse().unwrap(),
    };
    server
        .discv5_handle_pong(genuine, node.node_id(), node.udp_addr())
        .await
        .unwrap();
    assert_eq!(discv5(&mut server).pending_by_nonce.len(), before + 1);
    assert!(discv5(&mut server).has_pending_refresh(node.node_id()));
}

#[tokio::test]
async fn test_ip_voting_updates_ip_on_threshold() {
    let mut server = test_server(None).await;
    let original_ip = server.local_node.ip;
    let new_ip: IpAddr = "81.2.69.160".parse().unwrap();
    let threshold = u8::try_from(IP_VOTE_THRESHOLD).unwrap();

    let mut result = None;
    for i in 0..threshold {
        let source = IpAddr::V4(Ipv4Addr::new(8, 8, i, 1));
        assert_eq!(server.local_node.ip, original_ip);
        result = server.ip_predictor.record(source, new_ip, original_ip);
    }
    assert_eq!(result, Some(new_ip));
    assert_eq!(server.ip_predictor.voter_count(), 0);

    // Applying the winner must update the local node IP (the point of the test).
    server.apply_predicted_ip(new_ip, "test");
    assert_eq!(server.local_node.ip, new_ip);
    assert_ne!(server.local_node.ip, original_ip);
}

#[tokio::test]
async fn test_ip_voting_same_prefix_votes_once() {
    let mut server = test_server(None).await;
    let local = server.local_node.ip;
    let new_ip: IpAddr = "81.2.69.160".parse().unwrap();

    for host in 1..=3u8 {
        let source = IpAddr::V4(Ipv4Addr::new(8, 8, 8, host));
        server.ip_predictor.record(source, new_ip, local);
    }

    assert_eq!(server.ip_predictor.votes_for(new_ip), 1);
}

#[tokio::test]
async fn test_handle_pong_same_ip_does_not_bump_enr_seq() {
    let peer_table = PeerTableServer::spawn(
        H256::zero(),
        10,
        Store::new("", EngineType::InMemory).expect("Failed to create store"),
    );
    let mut server = test_server(Some(peer_table.clone())).await;
    let original_ip = server.local_node.ip;
    let original_seq = server.local_node_record.seq;
    let recipient_addr = SocketAddr::new(original_ip, 30303);

    // A genuine correlated quorum: ten contacts on ten public networks, each
    // answering an outstanding PING from its own endpoint with our current address.
    let threshold = u8::try_from(IP_VOTE_THRESHOLD).unwrap();
    for i in 0..threshold {
        let (record, node) = remote(i + 1, Ipv4Addr::new(8, 8, i, 1), 1);
        peer_table.new_contact_records(vec![record]).unwrap();
        let req_id = Bytes::from(vec![i; 8]);
        ping_sent(&peer_table, &node, &req_id);
        let pong = PongMessage {
            req_id,
            enr_seq: 1,
            recipient_addr,
        };
        server
            .discv5_handle_pong(pong, node.node_id(), node.udp_addr())
            .await
            .unwrap();
    }

    // The round must have actually completed; otherwise the guard in
    // apply_predicted_ip is never evaluated and the assertions below would
    // trivially pass.
    assert!(server.ip_predictor.initial_round_completed());
    // The local IP won; apply_predicted_ip must skip update_local_ip and leave the
    // ENR sequence intact.
    assert_eq!(server.local_node.ip, original_ip);
    assert_eq!(server.local_node_record.seq, original_seq);
}

#[tokio::test]
async fn test_ip_voting_split_votes_no_update() {
    let mut server = test_server(None).await;
    let original_ip = server.local_node.ip;
    let ip1: IpAddr = "81.2.69.160".parse().unwrap();
    let ip2: IpAddr = "81.2.69.161".parse().unwrap();

    for i in 0..9u8 {
        server
            .ip_predictor
            .record(IpAddr::V4(Ipv4Addr::new(8, 8, i, 1)), ip1, original_ip);
        server
            .ip_predictor
            .record(IpAddr::V4(Ipv4Addr::new(9, 9, i, 1)), ip2, original_ip);
    }
    assert_eq!(server.local_node.ip, original_ip);
    assert_eq!(server.ip_predictor.votes_for(ip1), 9);
    assert_eq!(server.ip_predictor.votes_for(ip2), 9);
    assert!(!server.ip_predictor.initial_round_completed());
}

#[tokio::test]
async fn test_ip_vote_cleanup() {
    let mut server = test_server(None).await;
    let local = server.local_node.ip;

    server.ip_predictor.record(
        "8.8.8.8".parse().unwrap(),
        "81.2.69.160".parse().unwrap(),
        local,
    );
    assert_eq!(server.ip_predictor.voter_count(), 1);

    server.ip_predictor.check_timeout();
    assert_eq!(server.ip_predictor.voter_count(), 1);
    assert!(!server.ip_predictor.initial_round_completed());
}

#[tokio::test]
async fn test_ip_voting_ignores_non_public_candidates() {
    let mut server = test_server(None).await;
    let local = server.local_node.ip;
    let source: IpAddr = "8.8.8.8".parse().unwrap();

    // Neither unroutable nor private addresses may be predicted as the node's
    // public address: a private deployment keeps the address it detected locally.
    for candidate in [
        "127.0.0.1",
        "169.254.1.1",
        "0.0.0.0",
        "192.168.1.100",
        "10.1.2.3",
    ] {
        let ip: IpAddr = candidate.parse().unwrap();
        server.ip_predictor.record(source, ip, local);
        assert_eq!(
            server.ip_predictor.voter_count(),
            0,
            "{candidate} must not be recorded as a vote"
        );
    }
    // A family mismatch with the advertised address never counts either.
    for candidate in ["::1", "fe80::1", "fd12::1", "2a01:4f8::1"] {
        let ip: IpAddr = candidate.parse().unwrap();
        server.ip_predictor.record(source, ip, local);
        assert_eq!(server.ip_predictor.voter_count(), 0, "{candidate}");
    }
}
