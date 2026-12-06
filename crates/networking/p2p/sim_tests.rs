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

/// What a connection was sent, message by message: the message kind (full
/// bodies or an announcement, and which announcement format) and the hashes
/// it carried.
fn messages_received(wire: &FakeWire) -> Vec<(&'static str, Vec<H256>)> {
    wire.sent
        .iter()
        .map(|message| match message {
            Message::Transactions(txs) => (
                "transactions",
                txs.transactions
                    .iter()
                    .map(|tx| tx.hash(&NativeCrypto))
                    .collect(),
            ),
            Message::NewPooledTransactionHashes(msg) => {
                ("announcement", msg.transaction_hashes.clone())
            }
            Message::NewPooledTransactionHashes72(msg) => {
                ("announcement/72", msg.transaction_hashes.clone())
            }
            _ => ("other", Vec::new()),
        })
        .collect()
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
/// `Transactions` message (`rlpx/connection/server.rs`): `add_txs` asks the
/// broadcaster to mark the sender as knowing it, then a spawned task waits
/// for that and inserts it into the pool.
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
                let marked = broadcaster.add_txs(vec![hash], peers[origin].node_id);
                let blockchain = blockchain.clone();
                inserts.push(rt::spawn(async move {
                    marked.await.expect("broadcaster is running");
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
    let received: Vec<Vec<(&'static str, Vec<H256>)>> = run
        .peers
        .iter()
        .map(|p| messages_received(&p.wire()))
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
/// This failed (seed 0 and others) while `add_txs` was fire-and-forget: a
/// `BroadcastTxs` tick queued in the broadcaster's mailbox ahead of the
/// `AddTxs` ran first, read the new transaction from the pool and sent it to
/// every peer, its sender included. The admission task now waits for the
/// broadcaster to record the sender before inserting.
#[spawned_concurrency::sim_test]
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

/// Checks the lease invariant once: the table counts a grant before the
/// worker sees it and a release after the worker drops its permit, so its
/// count for a connection is never below the leases that were live on it
/// both before and after the table answered (they were live throughout), as
/// long as the node kept that connection the whole time. Returns the
/// violations: (time ms, node, table, live).
async fn check_leases(
    table: &PeerTable,
    current: &Mutex<Vec<Option<FakePeer>>>,
    live: &Leases,
    start: spawned_rt::time::Instant,
) -> Vec<(u128, H256, i64, i64)> {
    let before = snapshot(current, live);
    let diagnostics = table
        .get_peer_diagnostics()
        .await
        .expect("table is running");
    let after = snapshot(current, live);
    let mut undercounts = Vec::new();
    for (node_id, actor, held_before) in before {
        let Some((_, _, held_after)) = after.iter().find(|(n, a, _)| *n == node_id && *a == actor)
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
    undercounts
}

/// The lease scenario's peers, by node number: what each does with requests.
const LEASE_PEERS: [Behaviour; 6] = [
    Behaviour::Fast,
    Behaviour::Fast,
    Behaviour::Slow,
    Behaviour::Silent,
    Behaviour::Fast,
    Behaviour::Silent,
];
/// Nodes the churn task drops and reconnects; the others keep their first
/// connection for the whole run.
const LEASE_CHURNING: [usize; 2] = [4, 5];
/// Enough workers that the peers' request caps (50 each at the starting
/// score, 300 in all) bind: about a quarter of the first wave is refused.
const LEASE_WORKERS: u64 = 400;
const LEASE_ATTEMPTS: usize = 4;

/// What a lease scenario observed.
struct LeaseRun {
    /// Times the peer table's in-flight count for a node was below the
    /// leases live on that node's current connection: (time ms, node, table, live).
    undercounts: Vec<(u128, H256, i64, i64)>,
    /// Requests refused because every peer was at its cap.
    refusals: usize,
    /// In-flight counts the table reports once every lease is released.
    final_inflight: BTreeMap<H256, i64>,
    /// Per worker: (node chosen, selector, outcome) for every request.
    outcomes: Vec<Vec<(H256, &'static str, &'static str)>>,
    scores: BTreeMap<H256, i64>,
}

/// Four hundred workers lease peers with `get_best_peer` or `get_random_peer`,
/// send each a request with the 5 s reply timeout and score the outcome, the
/// way `PeerHandler` does, while a churn task drops connections and
/// reconnects the same nodes. Six peers: fast, slow and silent ones. The
/// lease invariant is checked at every grant and every release.
async fn leases_under_churn(seed: u64) -> LeaseRun {
    let table = PeerTableServer::spawn_with_filter(H256::zero(), 50, AcceptAll);
    let start = spawned_rt::time::Instant::now();
    let mut current: Vec<FakePeer> = Vec::new();
    for n in 0..LEASE_PEERS.len() {
        current.push(connect(&table, n as u64).await);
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
                    answer_pending(&peer, LEASE_PEERS[n], &mut rng);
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
                let n = LEASE_CHURNING[rng.gen_range(0..LEASE_CHURNING.len())];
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

    let mut workers = Vec::new();
    for w in 0..LEASE_WORKERS {
        let table = table.clone();
        let current = current.clone();
        let live = live.clone();
        let mut rng = StdRng::seed_from_u64(seed.wrapping_mul(31).wrapping_add(w));
        workers.push(rt::spawn(async move {
            let mut outcomes = Vec::new();
            let mut undercounts = Vec::new();
            let mut refusals = 0;
            for attempt in 0..LEASE_ATTEMPTS {
                let (selector, granted) = if rng.gen_bool(0.5) {
                    let granted = table
                        .get_best_peer(vec![ETH])
                        .await
                        .expect("table is running");
                    ("best", granted)
                } else {
                    let granted = table
                        .get_random_peer(vec![ETH])
                        .await
                        .expect("table is running")
                        .map(|(node_id, connection, permit, _)| (node_id, connection, permit));
                    ("random", granted)
                };
                let Some((node_id, mut connection, permit)) = granted else {
                    refusals += 1;
                    rt::sleep(Duration::from_millis(rng.gen_range(50..200))).await;
                    continue;
                };
                let actor = connection.actor_id();
                let lease = w * 1_000 + attempt as u64;
                leases(&live).entry(actor).or_default().insert(lease);
                undercounts.extend(check_leases(&table, &current, &live, start).await);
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
                undercounts.extend(check_leases(&table, &current, &live, start).await);
                outcomes.push((node_id, selector, outcome));
                rt::sleep(Duration::from_millis(rng.gen_range(0..200))).await;
            }
            (outcomes, undercounts, refusals)
        }));
    }

    let mut outcomes = Vec::new();
    let mut undercounts = Vec::new();
    let mut refusals = 0;
    for worker in workers {
        let (worker_outcomes, worker_undercounts, worker_refusals) =
            worker.await.expect("worker finishes");
        outcomes.push(worker_outcomes);
        undercounts.extend(worker_undercounts);
        refusals += worker_refusals;
    }
    churn.await.expect("churn finishes");
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    responder.await.expect("responder finishes");
    // Every permit is dropped; let the table process the releases.
    rt::sleep(Duration::from_millis(100)).await;
    let diagnostics = table
        .get_peer_diagnostics()
        .await
        .expect("table is running");
    LeaseRun {
        undercounts,
        refusals,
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
        run.refusals,
        &run.final_inflight,
        &run.scores,
        &run.undercounts,
    ))
}

/// Leases and selection under contention, churn and timeouts: the request
/// caps bind (some requests are refused), every request ends (answered,
/// timed out or failed with its connection), the table's in-flight count for
/// a connection is never below the leases live on it at any grant or
/// release, every count is back to zero once all leases are released, and a
/// silent peer ends up scored strictly below a fast one. (The table itself
/// asserts, in debug builds, that no grant takes a connection past its cap.)
#[spawned_concurrency::sim_test]
async fn peer_leases_under_contention_and_churn(seed: u64) {
    let run = leases_under_churn(seed).await;
    report(
        "peer_leases_under_contention_and_churn",
        seed,
        lease_fingerprint(&run),
    );

    assert!(
        run.refusals > 0,
        "the request caps never bound: raise LEASE_WORKERS"
    );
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
    // Nodes 0 and 1 answer every request quickly and node 3 never answers,
    // and none of them is churned: once each has served a request, every
    // outcome raised the fast nodes' scores and lowered the silent one's.
    let requests_to = |n: u64| {
        let node_id = node(n).node_id();
        run.outcomes
            .iter()
            .flatten()
            .filter(|(id, _, _)| *id == node_id)
            .count()
    };
    let score = |n: u64| {
        run.scores
            .get(&node(n).node_id())
            .copied()
            .expect("stable node is registered")
    };
    for n in [0, 1, 3] {
        assert!(requests_to(n) > 0, "stable node {n} was never chosen");
    }
    for fast in [0, 1] {
        assert!(
            score(3) < score(fast),
            "silent node 3 scored {}, fast node {fast} {}",
            score(3),
            score(fast)
        );
    }
}

/// The request cap holds across a reconnect, for random selection too: a node
/// reconnects while a permit from its old connection is still out, the new
/// connection is filled to its cap through `get_random_peer`, then the old
/// permit is dropped. The new connection's count must stay at the cap (the old
/// release is not counted against it) and one more grant must be refused.
#[spawned_concurrency::sim_test]
async fn random_peer_respects_cap_across_reconnect(_seed: u64) {
    let table = PeerTableServer::spawn_with_filter(H256::zero(), 50, AcceptAll);
    let inflight_and_score = |table: PeerTable, node_id: H256| async move {
        let diagnostics = table
            .get_peer_diagnostics()
            .await
            .expect("table is running");
        let entry = diagnostics
            .iter()
            .find(|d| d.peer_id == node_id)
            .expect("node is registered");
        (entry.inflight_requests, entry.score)
    };

    let old = connect(&table, 0).await;
    let (_, _, old_permit, _) = table
        .get_random_peer(vec![ETH])
        .await
        .expect("table is running")
        .expect("the old connection has room");
    disconnect(&table, None, &old);
    let new = connect(&table, 0).await;

    let (inflight, score) = inflight_and_score(table.clone(), new.node_id).await;
    assert_eq!(inflight, 0, "a new connection starts with no requests");
    assert_eq!(score, 0, "a new connection starts with a neutral score");
    // At score 0 the cap is half of MAX_CONCURRENT_REQUESTS_PER_PEER (100).
    let cap = 50;

    let mut permits = Vec::new();
    while permits.len() <= cap {
        let Some((node_id, _, permit, _)) = table
            .get_random_peer(vec![ETH])
            .await
            .expect("table is running")
        else {
            break;
        };
        assert_eq!(node_id, new.node_id);
        permits.push(permit);
    }
    assert_eq!(
        permits.len(),
        cap,
        "get_random_peer granted past the per-connection cap"
    );

    drop(old_permit);
    // Let the table process the release.
    rt::sleep(Duration::from_millis(10)).await;
    let (inflight, _) = inflight_and_score(table.clone(), new.node_id).await;
    assert_eq!(
        inflight, cap as i64,
        "the old connection's release changed the new connection's count"
    );
    assert!(
        table
            .get_random_peer(vec![ETH])
            .await
            .expect("table is running")
            .is_none(),
        "a grant past the cap was allowed after the old permit was released"
    );

    drop(permits);
    rt::sleep(Duration::from_millis(10)).await;
    let (inflight, _) = inflight_and_score(table.clone(), new.node_id).await;
    assert_eq!(inflight, 0, "releases on the new connection were lost");
}

// ---------------------------------------------------------------------------
// Determinism
// ---------------------------------------------------------------------------

/// Runs `scenario` twice for each seed in `0..SPAWNED_SIM_SEEDS` (default
/// 8), each run in a fresh simulation, and checks both runs made the same
/// scheduling decisions (the decision tape) and observed the same things (the
/// fingerprint). Prints a `sim-tape` line per seed with digests of both, so
/// `scripts/sim_tests.sh` can compare them across processes too.
fn assert_replays<F, Fut>(name: &str, scenario: F)
where
    F: Fn(u64) -> Fut + Sync,
    Fut: std::future::Future<Output = u64>,
{
    use spawned_rt::tasks::sim::run_once;
    let seeds: u64 = std::env::var("SPAWNED_SIM_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    for seed in 0..seeds {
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
        eprintln!(
            "sim-tape {name} seed={seed} {:016x} {:016x}",
            fingerprint(&runs[0].0),
            runs[0].1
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
