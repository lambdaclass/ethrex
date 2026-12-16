//! Bounded discovery ingress over real UDP sockets, on both the current-thread and
//! the multi-thread runtime: a paused consumer can never hold more than
//! `MAX_BUFFERED_DISCOVERY_PACKETS` datagrams, admission resumes as soon as capacity
//! returns, and a running discovery actor whose permits were all taken by a flood keeps
//! answering and keeps its timers going afterwards.
#![cfg(feature = "test-utils")]
// Test harness code: a failed socket operation or an exceeded deadline is a test
// failure, and the bounds it does arithmetic on are its own.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

use bytes::BytesMut;
use ethrex_common::H256;
use ethrex_p2p::{
    discovery::{
        DiscoveryConfig, DiscoveryServer,
        codec::{DiscriminatingCodec, MAX_BUFFERED_DISCOVERY_PACKETS},
        server::{DiscoveryServerProtocol as _, ingress_stream},
    },
    discv4::messages::{Message, Packet, PingMessage, PongMessage},
    peer_table::{PeerTableServer, TARGET_PEERS},
    types::{Endpoint, INITIAL_ENR_SEQ, LocalNode, Node, NodeRecord},
    utils::{get_msg_expiration_from_seconds, public_key_from_signing_key},
};
use futures::StreamExt;
use secp256k1::SecretKey;
use tokio::{
    net::UdpSocket,
    sync::{Semaphore, mpsc},
    time::{Instant, interval, sleep, sleep_until, timeout},
};

const WAIT: Duration = Duration::from_secs(15);
/// Length of a flood datagram, told apart from [`RECOVERY`] by its length alone.
const FLOOD_LEN: usize = 200;
/// The datagram that shows admission resumed.
const RECOVERY: [u8; 300] = [0xc3; 300];

async fn loopback_socket() -> Arc<UdpSocket> {
    Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
}

/// Sends `count` flood datagrams from `from` to `to`.
async fn flood(from: &UdpSocket, to: SocketAddr, count: usize) {
    for i in 0..count {
        let _ = from.send_to(&[0x5a; FLOOD_LEN], to).await;
        if i % 64 == 63 {
            tokio::task::yield_now().await;
        }
    }
}

/// Waits until `condition` holds, failing the test after [`WAIT`].
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

async fn saturated_listener_holds_at_most_the_budget_and_recovers() {
    let listener = loopback_socket().await;
    let listener_addr = listener.local_addr().unwrap();
    let sender = loopback_socket().await;
    let permits = Arc::new(Semaphore::new(MAX_BUFFERED_DISCOVERY_PACKETS));
    let codec = DiscriminatingCodec::with_permits(permits.clone());

    // The production stream feeding an unbounded queue, like the actor mailbox, whose
    // consumer is paused: nothing reads the queue until the test says so.
    let forwarded = Arc::new(AtomicUsize::new(0));
    let (queue, mut paused_consumer) = mpsc::unbounded_channel();
    let counter = forwarded.clone();
    let forwarder = tokio::spawn(async move {
        let mut stream = Box::pin(ingress_stream(listener, codec));
        while let Some(item) = stream.next().await {
            counter.fetch_add(1, Ordering::SeqCst);
            if queue.send(item).is_err() {
                break;
            }
        }
    });

    // Flood until every permit is taken, then keep flooding.
    let deadline = Instant::now() + WAIT;
    while permits.available_permits() > 0 {
        assert!(
            Instant::now() < deadline,
            "the flood never saturated the listener"
        );
        flood(&sender, listener_addr, 512).await;
        sleep(Duration::from_millis(20)).await;
    }
    flood(&sender, listener_addr, 2048).await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(permits.available_permits(), 0);
    assert_eq!(
        forwarded.load(Ordering::SeqCst),
        MAX_BUFFERED_DISCOVERY_PACKETS,
        "a paused consumer must never hold more than the permit budget"
    );

    // Resume the consumer. Every item it drops frees a permit, and the listener takes it
    // again for flood traffic still queued in the kernel, so how much flood comes through
    // and when it ends is not fixed. Keep draining, under one deadline, until a datagram
    // sent after the saturation gets in. It is resent because it may meet a full kernel
    // buffer, next to datagrams of a size that must never be admitted.
    let deadline = Instant::now() + WAIT;
    let mut resend = interval(Duration::from_millis(100));
    let mut flood_admitted = 0;
    loop {
        tokio::select! {
            item = paused_consumer.recv() => {
                let (datagram, from) = item.expect("the listener must keep running");
                assert_eq!(from, sender.local_addr().unwrap());
                if datagram.data().as_ref() == RECOVERY {
                    break;
                }
                assert_eq!(datagram.data().len(), FLOOD_LEN, "only valid sizes are admitted");
                flood_admitted += 1;
            }
            _ = resend.tick() => {
                for datagram in [&[1u8; 1281][..], &[1u8; 62], &RECOVERY] {
                    let _ = sender.send_to(datagram, listener_addr).await;
                }
            }
            _ = sleep_until(deadline) => panic!("admission never resumed"),
        }
    }
    assert!(
        flood_admitted >= MAX_BUFFERED_DISCOVERY_PACKETS,
        "everything held at saturation is still delivered"
    );

    // Once the rest is drained, every permit is back.
    while permits.available_permits() < MAX_BUFFERED_DISCOVERY_PACKETS {
        assert!(
            Instant::now() < deadline,
            "a drained datagram kept its permit"
        );
        while let Ok((datagram, _)) = paused_consumer.try_recv() {
            assert!([FLOOD_LEN, RECOVERY.len()].contains(&datagram.data().len()));
        }
        sleep(Duration::from_millis(10)).await;
    }

    forwarder.abort();
}

#[tokio::test]
async fn saturated_listener_recovers_current_thread() {
    saturated_listener_holds_at_most_the_budget_and_recovers().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saturated_listener_recovers_multi_thread() {
    saturated_listener_holds_at_most_the_budget_and_recovers().await;
}

fn key(seed: u8) -> SecretKey {
    SecretKey::from_slice(&[seed; 32]).unwrap()
}

fn endpoint(addr: SocketAddr) -> Endpoint {
    Endpoint {
        ip: addr.ip(),
        udp_port: addr.port(),
        tcp_port: addr.port(),
    }
}

fn seal(message: Message, signer: &SecretKey) -> BytesMut {
    let mut buf = BytesMut::new();
    message.encode_with_header(&mut buf, signer);
    buf
}

/// Receives on `socket` until a packet matching `wanted` arrives, or `None` at
/// `deadline`.
async fn receive_before(
    socket: &UdpSocket,
    deadline: Instant,
    wanted: impl Fn(&Message) -> bool,
) -> Option<(Packet, BytesMut)> {
    let mut buf = vec![0u8; 2048];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (len, _) = timeout(remaining, socket.recv_from(&mut buf))
            .await
            .ok()?
            .unwrap();
        let wire = BytesMut::from(&buf[..len]);
        if let Ok(packet) = Packet::decode(&wire)
            && wanted(packet.get_message())
        {
            return Some((packet, wire));
        }
    }
}

/// Receives on `socket` until a packet matching `wanted` arrives.
async fn receive_until(
    socket: &UdpSocket,
    wanted: impl Fn(&Message) -> bool,
) -> (Packet, BytesMut) {
    receive_before(socket, Instant::now() + WAIT, wanted)
        .await
        .expect("the expected packet never arrived")
}

/// Sends `request` to `to` and waits for a packet matching `wanted`, resending every
/// half second as any UDP peer does: a datagram sent while the receiver's kernel
/// buffer is still full of flood traffic may be dropped before the actor ever sees it.
async fn request_until(
    socket: &UdpSocket,
    to: SocketAddr,
    request: &[u8],
    wanted: impl Fn(&Message) -> bool,
) -> (Packet, BytesMut) {
    let deadline = Instant::now() + WAIT;
    loop {
        socket.send_to(request, to).await.unwrap();
        let attempt = deadline.min(Instant::now() + Duration::from_millis(500));
        if let Some(answer) = receive_before(socket, attempt, &wanted).await {
            return answer;
        }
        assert!(
            Instant::now() < deadline,
            "the expected packet never arrived"
        );
    }
}

/// Signed PINGs from identities the actor has never seen. Each costs it signature
/// recovery, a signed answer and peer-table round trips, so a flood of them arrives faster
/// than it can be handled; junk would be discarded as fast as it comes in.
fn strangers_pings(from: SocketAddr, to: SocketAddr) -> Vec<BytesMut> {
    let ping = || {
        Message::Ping(PingMessage::new(
            endpoint(from),
            endpoint(to),
            get_msg_expiration_from_seconds(120),
        ))
    };
    (10..74).map(|seed| seal(ping(), &key(seed))).collect()
}

/// Puts the calling task at the back of the run queue. `yield_now` would instead wait
/// until no other task has anything left to do, hiding every state the listener and the
/// actor go through in between.
async fn reschedule() {
    let mut rescheduled = false;
    std::future::poll_fn(|cx| {
        if rescheduled {
            return Poll::Ready(());
        }
        rescheduled = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Floods `to` with `datagrams` until the actor behind it is seen holding every ingress
/// permit.
///
/// Runs as a task of its own, taking turns with the listener and the actor: a test body
/// is only polled between rounds of task execution. Each turn sends one datagram, of
/// which the actor needs several to handle one.
async fn saturate(
    flooder: &Arc<UdpSocket>,
    to: SocketAddr,
    datagrams: &[BytesMut],
    permits: &Arc<Semaphore>,
) {
    let (flooder, datagrams, permits) = (flooder.clone(), datagrams.to_vec(), permits.clone());
    let flood = tokio::spawn(async move {
        for datagram in datagrams.iter().cycle() {
            let _ = flooder.send_to(datagram, to).await;
            if permits.available_permits() == 0 {
                return;
            }
            reschedule().await;
        }
    });
    timeout(WAIT, flood)
        .await
        .expect("the flood never took every permit of the actor")
        .unwrap();
}

async fn discovery_actor_survives_saturation_and_releases_permits() {
    let socket = loopback_socket().await;
    let actor_addr = socket.local_addr().unwrap();
    let signer = key(1);
    let local_node = Node::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        actor_addr.port(),
        actor_addr.port(),
        public_key_from_signing_key(&signer),
    );
    let record = NodeRecord::from_node(&local_node, INITIAL_ENR_SEQ, &signer).unwrap();
    let shared_local_node = Arc::new(RwLock::new(LocalNode {
        node: local_node.clone(),
        record: record.clone(),
    }));
    let peer_table = PeerTableServer::spawn(
        local_node.node_id(),
        TARGET_PEERS,
        ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap(),
    );

    // A bootnode the test controls.
    let peer_socket = loopback_socket().await;
    let peer_addr = peer_socket.local_addr().unwrap();
    let peer_key = key(2);
    let peer_node = Node::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        peer_addr.port(),
        peer_addr.port(),
        public_key_from_signing_key(&peer_key),
    );

    let permits = Arc::new(Semaphore::new(MAX_BUFFERED_DISCOVERY_PACKETS));
    let actor = DiscoveryServer::spawn_with_ingress_permits(
        local_node,
        record,
        signer,
        socket,
        peer_table,
        vec![peer_node],
        DiscoveryConfig {
            discv4_enabled: true,
            discv5_enabled: true,
            nat_extip_set: false,
        },
        shared_local_node,
        tokio::sync::watch::channel(None).1,
        permits.clone(),
    )
    .await
    .unwrap();

    // The actor bonds with its bootnode first.
    let (ping, ping_wire) = receive_until(&peer_socket, |m| matches!(m, Message::Ping(_))).await;
    let ping_hash = ping.get_hash();
    assert_eq!(H256::from_slice(&ping_wire[..32]), ping_hash);

    // A flood takes every permit, and more of it keeps coming.
    let flooder = loopback_socket().await;
    let strangers = strangers_pings(flooder.local_addr().unwrap(), actor_addr);
    saturate(&flooder, actor_addr, &strangers, &permits).await;
    for datagram in &strangers {
        let _ = flooder.send_to(datagram, actor_addr).await;
    }

    // The bootnode answers the PING: the bond completes after the saturation ...
    let pong = Message::Pong(PongMessage::new(
        endpoint(actor_addr),
        ping_hash,
        get_msg_expiration_from_seconds(20),
    ));
    // ... and the periodic ENR lookup, a timer-driven task, asks the new bond for
    // its record.
    request_until(&peer_socket, actor_addr, &seal(pong, &peer_key), |m| {
        matches!(m, Message::ENRRequest(_))
    })
    .await;

    // A valid exchange still completes after saturation.
    let our_ping = seal(
        Message::Ping(PingMessage::new(
            endpoint(peer_addr),
            endpoint(actor_addr),
            get_msg_expiration_from_seconds(20),
        )),
        &peer_key,
    );
    let (answer, _) = request_until(&peer_socket, actor_addr, &our_ping, |m| {
        matches!(m, Message::Pong(_))
    })
    .await;
    let Message::Pong(answer) = answer.get_message() else {
        unreachable!("filtered on Pong");
    };
    assert_eq!(answer.ping_hash, H256::from_slice(&our_ping[..32]));

    eventually("the actor drained its queue", || {
        permits.available_permits() == MAX_BUFFERED_DISCOVERY_PACKETS
    })
    .await;

    // Stopping a saturated actor releases everything it held, and it answers nothing more.
    saturate(&flooder, actor_addr, &strangers, &permits).await;
    actor.shutdown().unwrap();
    eventually("termination released every permit", || {
        permits.available_permits() == MAX_BUFFERED_DISCOVERY_PACKETS
    })
    .await;
    sleep(Duration::from_millis(200)).await;
    peer_socket.send_to(&our_ping, actor_addr).await.unwrap();
    let mut buf = vec![0u8; 2048];
    let late = timeout(Duration::from_millis(500), async {
        loop {
            let (len, _) = peer_socket.recv_from(&mut buf).await.unwrap();
            if let Ok(packet) = Packet::decode(&buf[..len])
                && matches!(packet.get_message(), Message::Pong(_))
            {
                return;
            }
        }
    })
    .await;
    assert!(late.is_err(), "a stopped actor must not answer");
    assert_eq!(permits.available_permits(), MAX_BUFFERED_DISCOVERY_PACKETS);
}

#[tokio::test]
async fn saturated_actor_recovers_current_thread() {
    discovery_actor_survives_saturation_and_releases_permits().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saturated_actor_recovers_multi_thread() {
    discovery_actor_survives_saturation_and_releases_permits().await;
}
