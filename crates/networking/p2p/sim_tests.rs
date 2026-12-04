//! Deterministic simulator tests for the transaction broadcaster and the peer
//! table.
//!
//! Built only under Spawned's simulator:
//!
//! ```sh
//! make test-sim
//! # or one test, one seed:
//! SPAWNED_SIM_SEED=3 RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable" \
//!   cargo test -p ethrex-p2p --lib sim_tests::peer_leases_under_contention_and_churn
//! ```
//!
//! Each `#[sim_test]` runs its scenario once per seed (`SPAWNED_SIM_SEEDS`,
//! default 8) on one thread with virtual time; the seed chooses which ready
//! task runs next and drives the scenario's own random choices, so a failing
//! seed replays exactly. Peers are [`PeerConnection::fake`] connections: real
//! connection actors whose socket is replaced by a [`FakeWire`] that records
//! what is sent and holds requests until the scenario answers them.
//!
//! Every scenario returns a fingerprint of what it observed. The
//! `same_seed_same_run` test runs each scenario twice per seed and compares
//! the fingerprints and the simulator's decision tapes; CI also runs the
//! suite twice in separate processes and compares the printed
//! `sim-fingerprint` lines (`make test-sim`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ethrex_blockchain::Blockchain;
use ethrex_common::types::{EIP1559Transaction, MempoolTransaction, Transaction, TxKind};
use ethrex_common::{Address, H256, H512, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{EngineType, Store};
use rand::{Rng, SeedableRng, rngs::StdRng};
use spawned_concurrency::ActorId;
use spawned_rt::tasks as rt;

use crate::peer_filter::PeerFilter;
use crate::peer_table::{PeerTable, PeerTableServer, PeerTableServerProtocol as _};
use crate::rlpx::Message;
use crate::rlpx::connection::server::{ConnectionId, FakeWire, PeerConnection, SharedFakeWire};
use crate::rlpx::eth::blocks::{BlockHeaders, GetBlockHeaders, HashOrNumber};
use crate::rlpx::p2p::Capability;
use crate::snap::constants::PEER_REPLY_TIMEOUT;
use crate::tx_broadcaster::{BROADCAST_INTERVAL_MS, TxBroadcaster, TxBroadcasterProtocol as _};
use crate::types::{Node, NodeRecord};

const ETH: Capability = Capability::eth(69);

/// Accepts every peer, so tests do not need a chain behind the peer table.
struct AcceptAll;

impl PeerFilter for AcceptAll {
    fn accepts(&self, _record: &NodeRecord) -> bool {
        true
    }
}

fn node(n: u64) -> Node {
    let ip = IpAddr::V4(Ipv4Addr::new(10, 0, (n >> 8) as u8, n as u8));
    Node::new(ip, 30303, 30303, H512::from_low_u64_be(n + 1))
}

/// One registration of a node in the peer table, with its fake far end.
#[derive(Clone)]
struct FakePeer {
    node_id: H256,
    connection: PeerConnection,
    connection_id: ConnectionId,
    wire: SharedFakeWire,
}

impl FakePeer {
    fn wire(&self) -> std::sync::MutexGuard<'_, FakeWire> {
        self.wire.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Registers a new connection to node `n`, as a finished handshake does.
async fn connect(table: &PeerTable, n: u64) -> FakePeer {
    let node = node(n);
    let wire = SharedFakeWire::default();
    let connection = PeerConnection::fake(wire.clone());
    let connection_id = ConnectionId::next();
    let registered = table
        .new_connected_peer(
            node.clone(),
            connection.clone(),
            connection_id,
            vec![ETH],
            vec![ETH],
            Some(ETH),
            false,
        )
        .await
        .expect("peer table is running");
    assert!(registered, "node {n} had no live connection");
    FakePeer {
        node_id: node.node_id(),
        connection,
        connection_id,
        wire,
    }
}

/// Closes a connection the way the connection actor's `stopped` does: the
/// socket is gone, then the peer table and the broadcaster are told.
fn disconnect(table: &PeerTable, broadcaster: Option<&TxBroadcasterRef>, peer: &FakePeer) {
    peer.wire().closed = true;
    table
        .remove_peer(peer.node_id, peer.connection_id)
        .expect("peer table is running");
    if let Some(broadcaster) = broadcaster {
        broadcaster
            .remove_peer(peer.node_id)
            .expect("broadcaster is running");
    }
}

type TxBroadcasterRef = spawned_concurrency::tasks::ActorRef<TxBroadcaster>;

fn fingerprint(value: impl Hash) -> u64 {
    // `DefaultHasher::new` uses fixed keys, so this is stable across runs.
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn report(test: &str, seed: u64, fingerprint: u64) {
    eprintln!("sim-fingerprint {test} seed={seed} {fingerprint:016x}");
}

// ---------------------------------------------------------------------------
// Transaction broadcaster
// ---------------------------------------------------------------------------

/// A transaction from a distinct sender, so the pool admits each one as an
/// executable nonce-0 transaction.
fn transaction(i: u64) -> (H256, Address, MempoolTransaction) {
    let sender = Address::from_low_u64_be(0x1000 + i);
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        nonce: 0,
        gas_limit: 21_000,
        to: TxKind::Call(Address::from_low_u64_be(1)),
        value: U256::from(i + 1),
        ..Default::default()
    });
    let hash = tx.hash(&NativeCrypto);
    (hash, sender, MempoolTransaction::new(tx, sender))
}

/// Hashes a connection was told about, in order: full bodies and
/// announcements alike.
fn hashes_received(wire: &FakeWire) -> Vec<H256> {
    let mut out = Vec::new();
    for message in &wire.sent {
        match message {
            Message::Transactions(txs) => {
                out.extend(txs.transactions.iter().map(|tx| tx.hash(&NativeCrypto)))
            }
            Message::NewPooledTransactionHashes(msg) => {
                out.extend(msg.transaction_hashes.iter().copied())
            }
            Message::NewPooledTransactionHashes72(msg) => {
                out.extend(msg.transaction_hashes.iter().copied())
            }
            _ => {}
        }
    }
    out
}

/// What a broadcast scenario observed.
struct BroadcastRun {
    /// Every registration, in connection order.
    peers: Vec<FakePeer>,
    /// Registrations that stayed connected for the whole run.
    stable: Vec<usize>,
    /// Transactions a peer sent us: hash -> index of the sending registration.
    from_peer: HashMap<H256, usize>,
    /// Every transaction added to the pool.
    all_txs: Vec<H256>,
    /// Transactions still queued for broadcast when the run ended.
    left_in_pool: usize,
}

/// Peers connect and leave while local and remote transactions arrive and
/// the broadcaster's 1 s timer runs, for 40 s of virtual time.
///
/// A remote transaction follows the connection actor's path for an incoming
/// `Transactions` message (`rlpx/connection/server.rs`): `add_txs` marks the
/// sender as knowing it, then a spawned task inserts it into the pool.
async fn broadcast_during_churn(seed: u64) -> BroadcastRun {
    let mut rng = StdRng::seed_from_u64(seed);
    let store = Store::new("memory", EngineType::InMemory).expect("in-memory store");
    let blockchain = Arc::new(Blockchain::default_with_store(store));
    let table = PeerTableServer::spawn_with_filter(H256::zero(), 50, AcceptAll);
    let broadcaster =
        TxBroadcaster::spawn(table.clone(), blockchain.clone(), BROADCAST_INTERVAL_MS)
            .expect("broadcaster starts");
    // The broadcaster's timer ticks every interval from here.
    let ticks_from = spawned_rt::time::Instant::now();

    let mut peers: Vec<FakePeer> = Vec::new();
    let mut live: Vec<usize> = Vec::new();
    let mut next_node = 0u64;
    // Three peers stay for the whole run.
    for _ in 0..3 {
        peers.push(connect(&table, next_node).await);
        live.push(peers.len() - 1);
        next_node += 1;
    }
    let stable: Vec<usize> = live.clone();

    let mut from_peer = HashMap::new();
    let mut all_txs = Vec::new();
    let mut next_tx = 0u64;
    let mut inserts = Vec::new();
    let end = spawned_rt::time::Instant::now() + Duration::from_secs(40);
    while spawned_rt::time::Instant::now() < end {
        rt::sleep(Duration::from_millis(rng.gen_range(0..700))).await;
        match rng.gen_range(0..10) {
            // A new peer, sometimes a node that was connected before.
            0..=1 if live.len() < 12 => {
                let n = if next_node > 3 && rng.gen_bool(0.3) {
                    rng.gen_range(3..next_node)
                } else {
                    next_node += 1;
                    next_node - 1
                };
                let already = live.iter().any(|&i| peers[i].node_id == node(n).node_id());
                if !already {
                    peers.push(connect(&table, n).await);
                    live.push(peers.len() - 1);
                }
            }
            // A churning peer leaves.
            2 => {
                let churning: Vec<usize> = live
                    .iter()
                    .copied()
                    .filter(|i| !stable.contains(i))
                    .collect();
                if !churning.is_empty() {
                    let gone = churning[rng.gen_range(0..churning.len())];
                    disconnect(&table, Some(&broadcaster), &peers[gone]);
                    live.retain(|&i| i != gone);
                }
            }
            // A transaction submitted locally.
            3..=5 => {
                let (hash, sender, tx) = transaction(next_tx);
                next_tx += 1;
                blockchain
                    .mempool
                    .add_transaction(hash, sender, tx, None, None)
                    .expect("pool admits it");
                all_txs.push(hash);
            }
            // A transaction a connected peer sent us; sometimes it arrives at
            // the same moment as a broadcast tick.
            _ => {
                if rng.gen_bool(0.3) {
                    let elapsed = ticks_from.elapsed().as_millis() as u64;
                    let next = (elapsed / BROADCAST_INTERVAL_MS + 1) * BROADCAST_INTERVAL_MS;
                    rt::sleep_until(ticks_from + Duration::from_millis(next)).await;
                }
                let origin = live[rng.gen_range(0..live.len())];
                let (hash, sender, tx) = transaction(next_tx);
                next_tx += 1;
                broadcaster
                    .add_txs(vec![hash], peers[origin].node_id)
                    .expect("broadcaster is running");
                let blockchain = blockchain.clone();
                inserts.push(rt::spawn(async move {
                    blockchain
                        .mempool
                        .add_transaction(hash, sender, tx, None, None)
                        .expect("pool admits it");
                }));
                from_peer.insert(hash, origin);
                all_txs.push(hash);
            }
        }
    }
    for insert in inserts {
        insert.await.expect("insert task finishes");
    }
    // Let the timer flush whatever is still queued.
    rt::sleep(Duration::from_millis(3 * BROADCAST_INTERVAL_MS)).await;
    let left_in_pool = blockchain
        .mempool
        .get_txs_for_broadcast()
        .expect("pool readable")
        .len();
    BroadcastRun {
        peers,
        stable,
        from_peer,
        all_txs,
        left_in_pool,
    }
}

fn broadcast_fingerprint(run: &BroadcastRun) -> u64 {
    let received: Vec<Vec<H256>> = run
        .peers
        .iter()
        .map(|p| hashes_received(&p.wire()))
        .collect();
    fingerprint((&run.all_txs, received))
}

/// Delivery under churn: every transaction leaves the broadcast queue, each
/// connection hears about a transaction at most once, and every transaction
/// reaches every peer that stayed connected for the whole run (other than
/// the one that sent it to us).
#[spawned_concurrency::sim_test]
async fn tx_broadcast_during_churn(seed: u64) {
    let run = broadcast_during_churn(seed).await;
    report(
        "tx_broadcast_during_churn",
        seed,
        broadcast_fingerprint(&run),
    );

    assert_eq!(
        run.left_in_pool, 0,
        "transactions left in the broadcast queue"
    );
    for (i, peer) in run.peers.iter().enumerate() {
        let received = hashes_received(&peer.wire());
        let mut seen = HashSet::new();
        for hash in &received {
            assert!(
                seen.insert(*hash),
                "connection {i} was told about {hash:#x} twice"
            );
        }
    }
    for &i in &run.stable {
        let received: HashSet<H256> = hashes_received(&run.peers[i].wire()).into_iter().collect();
        for hash in &run.all_txs {
            if run.from_peer.get(hash) == Some(&i) {
                continue;
            }
            assert!(
                received.contains(hash),
                "stable connection {i} never heard of {hash:#x}"
            );
        }
    }
}

/// No echo: a peer is never sent a transaction it sent us.
///
/// Fails on some seeds: the connection actor calls `add_txs` before the pool
/// insert, but a `BroadcastTxs` tick already queued in the broadcaster's
/// mailbox ahead of that `AddTxs` runs first, reads the new transaction from
/// the pool and sends it to every peer, its sender included. Seeds and replay
/// commands: https://github.com/lambdaclass/ethrex/pull/7734
#[spawned_concurrency::sim_test]
#[ignore = "known race, https://github.com/lambdaclass/ethrex/pull/7734: a queued BroadcastTxs echoes a transaction to its sender"]
async fn tx_broadcast_never_echoes_to_sender(seed: u64) {
    let run = broadcast_during_churn(seed).await;
    for (hash, &origin) in &run.from_peer {
        let echoed = hashes_received(&run.peers[origin].wire()).contains(hash);
        assert!(
            !echoed,
            "connection {origin} sent us {hash:#x} and was sent it back"
        );
    }
}

// ---------------------------------------------------------------------------
// Peer table
// ---------------------------------------------------------------------------

/// How a fake peer answers requests.
#[derive(Clone, Copy, Debug, Hash)]
enum Behaviour {
    /// Answers within 50 ms.
    Fast,
    /// Answers within 8 s: past the 5 s reply timeout about a third of the time.
    Slow,
    /// Never answers.
    Silent,
}

/// Answers the requests waiting on `peer`'s wire, each after a delay its
/// behaviour picks.
fn answer_pending(peer: &FakePeer, behaviour: Behaviour, rng: &mut StdRng) {
    if let Behaviour::Silent = behaviour {
        // Keep the reply senders, as a peer that never answers does.
        return;
    }
    let pending = std::mem::take(&mut peer.wire().pending);
    for (request, reply) in pending {
        let Message::GetBlockHeaders(GetBlockHeaders { id, .. }) = request else {
            continue;
        };
        let delay = match behaviour {
            Behaviour::Fast => Duration::from_millis(rng.gen_range(1..50)),
            Behaviour::Slow => Duration::from_millis(rng.gen_range(100..8_000)),
            Behaviour::Silent => unreachable!("silent peers return above"),
        };
        rt::spawn(async move {
            rt::sleep(delay).await;
            let _ = reply.send(Message::BlockHeaders(BlockHeaders {
                id,
                block_headers: vec![],
            }));
        });
    }
}

/// Live leases (by lease number), keyed by the connection actor they were
/// granted on.
type Leases = Arc<Mutex<HashMap<ActorId, HashSet<u64>>>>;

fn leases(leases: &Leases) -> std::sync::MutexGuard<'_, HashMap<ActorId, HashSet<u64>>> {
    leases.lock().unwrap_or_else(|p| p.into_inner())
}

/// The connection each node is registered with, and the leases live on it.
fn snapshot(
    current: &Mutex<Vec<Option<FakePeer>>>,
    live: &Leases,
) -> Vec<(H256, ActorId, HashSet<u64>)> {
    let current = current.lock().unwrap_or_else(|p| p.into_inner());
    let live = leases(live);
    current
        .iter()
        .flatten()
        .map(|peer| {
            let actor = peer.connection.actor_id();
            let held = live.get(&actor).cloned().unwrap_or_default();
            (peer.node_id, actor, held)
        })
        .collect()
}

/// What a lease scenario observed.
struct LeaseRun {
    /// Times the peer table's in-flight count for a node was below the
    /// leases live on that node's current connection: (time ms, node, table, live).
    undercounts: Vec<(u128, H256, i64, i64)>,
    /// In-flight counts the table reports once every lease is released.
    final_inflight: BTreeMap<H256, i64>,
    /// Per worker: (node chosen, outcome) for every request.
    outcomes: Vec<Vec<(H256, &'static str)>>,
    scores: BTreeMap<H256, i64>,
}

/// Six workers lease peers with `get_best_peer`, send each a request with the
/// 5 s reply timeout and score the outcome, the way `PeerHandler` does, while
/// a churn task drops connections and reconnects the same nodes. Eight peers:
/// fast, slow and silent ones.
async fn leases_under_churn(seed: u64) -> LeaseRun {
    let table = PeerTableServer::spawn_with_filter(H256::zero(), 50, AcceptAll);
    let behaviours: Vec<Behaviour> = (0..8)
        .map(|n| match n % 4 {
            0 | 1 => Behaviour::Fast,
            2 => Behaviour::Slow,
            _ => Behaviour::Silent,
        })
        .collect();
    let mut current: Vec<FakePeer> = Vec::new();
    for n in 0..8 {
        current.push(connect(&table, n).await);
    }
    let current = Arc::new(Mutex::new(
        current.into_iter().map(Some).collect::<Vec<_>>(),
    ));
    let live: Leases = Arc::default();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // The far ends: answer requests as they arrive.
    let responder = {
        let current = current.clone();
        let done = done.clone();
        let mut rng = StdRng::seed_from_u64(seed ^ 0x5eed);
        rt::spawn(async move {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                rt::sleep(Duration::from_millis(5)).await;
                let peers: Vec<(usize, FakePeer)> = current
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .iter()
                    .enumerate()
                    .filter_map(|(n, p)| p.clone().map(|p| (n, p)))
                    .collect();
                for (n, peer) in peers {
                    answer_pending(&peer, behaviours[n], &mut rng);
                }
            }
        })
    };

    // Churn: drop a connection, reconnect the same node a little later.
    let churn = {
        let table = table.clone();
        let current = current.clone();
        let mut rng = StdRng::seed_from_u64(seed ^ 0xc4a2);
        rt::spawn(async move {
            for _ in 0..12 {
                rt::sleep(Duration::from_millis(rng.gen_range(200..3_000))).await;
                let n = rng.gen_range(0..8usize);
                let gone = current.lock().unwrap_or_else(|p| p.into_inner())[n].take();
                if let Some(gone) = gone {
                    disconnect(&table, None, &gone);
                }
                rt::sleep(Duration::from_millis(rng.gen_range(0..500))).await;
                let peer = connect(&table, n as u64).await;
                current.lock().unwrap_or_else(|p| p.into_inner())[n] = Some(peer);
            }
        })
    };

    // Checker: the table counts a grant before the worker sees it and a
    // release after the worker drops its permit, so its count for a
    // connection is never below the leases that were live on it both before
    // and after the table answered (they were live throughout), as long as
    // the node kept that connection the whole time.
    let checker = {
        let table = table.clone();
        let current = current.clone();
        let live = live.clone();
        let done = done.clone();
        rt::spawn(async move {
            let start = spawned_rt::time::Instant::now();
            let mut undercounts = Vec::new();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                rt::sleep(Duration::from_millis(20)).await;
                let before = snapshot(&current, &live);
                let diagnostics = table
                    .get_peer_diagnostics()
                    .await
                    .expect("table is running");
                let after = snapshot(&current, &live);
                for (node_id, actor, held_before) in before {
                    let Some((_, _, held_after)) =
                        after.iter().find(|(n, a, _)| *n == node_id && *a == actor)
                    else {
                        continue;
                    };
                    let Some(entry) = diagnostics.iter().find(|d| d.peer_id == node_id) else {
                        continue;
                    };
                    let held = held_before.intersection(held_after).count() as i64;
                    if entry.inflight_requests < held {
                        undercounts.push((
                            start.elapsed().as_millis(),
                            node_id,
                            entry.inflight_requests,
                            held,
                        ));
                    }
                }
            }
            undercounts
        })
    };

    let mut workers = Vec::new();
    for w in 0..6u64 {
        let table = table.clone();
        let live = live.clone();
        let mut rng = StdRng::seed_from_u64(seed.wrapping_mul(31).wrapping_add(w));
        workers.push(rt::spawn(async move {
            let mut outcomes = Vec::new();
            for _ in 0..15 {
                let Some((node_id, mut connection, permit)) = table
                    .get_best_peer(vec![ETH])
                    .await
                    .expect("table is running")
                else {
                    rt::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let actor = connection.actor_id();
                let lease = w * 1_000 + outcomes.len() as u64;
                leases(&live).entry(actor).or_default().insert(lease);
                let id = rng.r#gen::<u64>();
                let request = Message::GetBlockHeaders(GetBlockHeaders::new(
                    id,
                    HashOrNumber::Number(0),
                    1,
                    0,
                    false,
                ));
                let outcome = match connection
                    .outgoing_request(request, PEER_REPLY_TIMEOUT)
                    .await
                {
                    Ok(Message::BlockHeaders(reply)) if reply.id == id => {
                        table.record_success(node_id).expect("table is running");
                        "answered"
                    }
                    Ok(_) => {
                        table.record_failure(node_id).expect("table is running");
                        "wrong reply"
                    }
                    Err(crate::rlpx::error::PeerConnectionError::Timeout) => {
                        table.record_failure(node_id).expect("table is running");
                        "timed out"
                    }
                    Err(_) => {
                        table.record_failure(node_id).expect("table is running");
                        "connection gone"
                    }
                };
                leases(&live).entry(actor).or_default().remove(&lease);
                drop(permit);
                outcomes.push((node_id, outcome));
                rt::sleep(Duration::from_millis(rng.gen_range(0..200))).await;
            }
            outcomes
        }));
    }

    let mut outcomes = Vec::new();
    for worker in workers {
        outcomes.push(worker.await.expect("worker finishes"));
    }
    churn.await.expect("churn finishes");
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let undercounts = checker.await.expect("checker finishes");
    responder.await.expect("responder finishes");
    // Every permit is dropped; let the table process the releases.
    rt::sleep(Duration::from_millis(100)).await;
    let diagnostics = table
        .get_peer_diagnostics()
        .await
        .expect("table is running");
    LeaseRun {
        undercounts,
        final_inflight: diagnostics
            .iter()
            .map(|d| (d.peer_id, d.inflight_requests))
            .collect(),
        scores: diagnostics.iter().map(|d| (d.peer_id, d.score)).collect(),
        outcomes,
    }
}

fn lease_fingerprint(run: &LeaseRun) -> u64 {
    fingerprint((
        &run.outcomes,
        &run.final_inflight,
        &run.scores,
        &run.undercounts,
    ))
}

/// Leases and selection under contention, churn and timeouts: every request
/// ends (answered, timed out or failed with its connection), the table's
/// in-flight count for a connection never falls below the leases live on it,
/// every count is back to zero once all leases are released, and silent
/// peers end up scored below fast ones.
#[spawned_concurrency::sim_test]
async fn peer_leases_under_contention_and_churn(seed: u64) {
    let run = leases_under_churn(seed).await;
    report(
        "peer_leases_under_contention_and_churn",
        seed,
        lease_fingerprint(&run),
    );

    let requests: usize = run.outcomes.iter().map(Vec::len).sum();
    assert!(requests > 0, "no request was made");
    assert!(
        run.final_inflight.values().all(|&n| n == 0),
        "in-flight counts left after every lease was released: {:?}",
        run.final_inflight
    );
    assert!(
        run.undercounts.is_empty(),
        "the table counted fewer in-flight requests than leases live on the \
         connection (time ms, node, table, live): {:?}",
        run.undercounts
    );
    let score = |n: u64| run.scores.get(&node(n).node_id()).copied();
    // Nodes 3 and 7 never answer; nodes 0, 1, 4 and 5 always do quickly.
    for silent in [3, 7] {
        for fast in [0, 1, 4, 5] {
            if let (Some(s), Some(f)) = (score(silent), score(fast)) {
                assert!(
                    s <= f,
                    "silent node {silent} scored {s}, fast node {fast} {f}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Determinism
// ---------------------------------------------------------------------------

/// Runs `scenario` twice for each of seeds `0..4`, each run in a fresh
/// simulation, and checks both runs made the same scheduling decisions (the
/// decision tape) and observed the same things (the fingerprint).
fn assert_replays<F, Fut>(name: &str, scenario: F)
where
    F: Fn(u64) -> Fut + Sync,
    Fut: std::future::Future<Output = u64>,
{
    use spawned_rt::tasks::sim::run_once;
    for seed in 0..4 {
        let runs: Vec<(String, u64)> = (0..2)
            .map(|_| {
                let seen = Mutex::new(None);
                let outcome = run_once(seed, None, &|seed| {
                    let fut = scenario(seed);
                    let seen = &seen;
                    async move {
                        let value = fut.await;
                        *seen.lock().unwrap_or_else(|p| p.into_inner()) = Some(value);
                    }
                });
                assert!(
                    outcome.failure.is_none(),
                    "{name} seed {seed} failed: {:?}",
                    outcome.failure
                );
                let seen = seen
                    .into_inner()
                    .unwrap_or_else(|p| p.into_inner())
                    .expect("scenario finished");
                (outcome.tape.to_text(), seen)
            })
            .collect();
        assert_eq!(
            runs[0].1, runs[1].1,
            "{name} seed {seed}: two runs observed different things"
        );
        assert!(
            runs[0].0 == runs[1].0,
            "{name} seed {seed}: two runs made different scheduling decisions"
        );
    }
}

/// Same seed, same run: catches a new source of nondeterminism (a direct
/// Tokio call, an OS thread, an unseeded read the simulator does not
/// interpose) in the code these scenarios reach.
#[test]
fn same_seed_same_run() {
    assert_replays("broadcast_during_churn", |seed| async move {
        broadcast_fingerprint(&broadcast_during_churn(seed).await)
    });
    assert_replays("leases_under_churn", |seed| async move {
        lease_fingerprint(&leases_under_churn(seed).await)
    });
}
