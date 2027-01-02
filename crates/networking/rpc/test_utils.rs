//! Test utilities for the ethrex-rpc crate.
//!
//! This module provides helper functions and test fixtures for testing RPC functionality.
//! It is primarily intended for use in integration tests.

#![allow(clippy::unwrap_used)]

use crate::{
    eth::gas_tip_estimator::GasTipEstimator,
    rpc::{
        AUTHRPC_BODY_READ_TIMEOUT, AUTHRPC_BUDGET_WAIT_TIMEOUT, ClientVersion,
        DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE, DEFAULT_RPC_GAS_CAP, ExecutorDequeueGateState,
        NodeData, RpcApiContext, authrpc_router, authrpc_router_with_ingress_notify,
        handle_authrpc_request, serve_public_body, start_api, start_block_executor,
        start_block_executor_with_gate,
    },
    utils::RpcNamespace,
};
use axum::{extract::State, response::IntoResponse};
use axum_extra::TypedHeader;
use axum_extra::headers::{Authorization, authorization::Bearer};
use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, Bloom, H256, H512, U256,
    constants::DEFAULT_REQUESTS_HASH,
    types::{
        Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, Genesis,
        LegacyTransaction, Transaction, TxKind,
    },
};
use ethrex_p2p::{
    network::P2PContext,
    peer_handler::PeerHandler,
    peer_table::{PeerTable, PeerTableServer, TARGET_PEERS},
    rlpx::initiator::RLPxInitiator,
    sync::{BackfillConfig, HistoryChain, SyncMode},
    sync_manager::SyncManager,
    tx_broadcaster::TxBroadcaster,
    types::{LocalNode, NetworkConfig, Node, NodeRecord, SharedLocalNode},
};
use ethrex_storage::{EngineType, Store};
use hex_literal::hex;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use secp256k1::SecretKey;
use serde_json::{Value, value::RawValue};
use spawned_concurrency::tasks::ActorRef;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{collections::HashSet, net::SocketAddr, str::FromStr};
use tokio::sync::Mutex as TokioMutex;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
// Base price for each test transaction.
pub const BASE_PRICE_IN_WEI: u64 = 10_u64.pow(9);
pub const TEST_GENESIS: &str = include_str!("../../../fixtures/genesis/l1.json");

pub(crate) fn test_header(block_num: u64) -> BlockHeader {
    BlockHeader {
        parent_hash: H256::from_str(
            "0x1ac1bf1eef97dc6b03daba5af3b89881b7ae4bc1600dc434f450a9ec34d44999",
        )
        .unwrap(),
        ommers_hash: H256::from_str(
            "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        )
        .unwrap(),
        coinbase: Address::from_str("0x2adc25665018aa1fe0e6bc666dac8fc2697ff9ba").unwrap(),
        state_root: H256::from_str(
            "0x9de6f95cb4ff4ef22a73705d6ba38c4b927c7bca9887ef5d24a734bb863218d9",
        )
        .unwrap(),
        transactions_root: H256::from_str(
            "0x578602b2b7e3a3291c3eefca3a08bc13c0d194f9845a39b6f3bcf843d9fed79d",
        )
        .unwrap(),
        receipts_root: H256::from_str(
            "0x035d56bac3f47246c5eed0e6642ca40dc262f9144b582f058bc23ded72aa72fa",
        )
        .unwrap(),
        logs_bloom: Bloom::from([0; 256]),
        difficulty: U256::zero(),
        number: block_num,
        gas_limit: 0x016345785d8a0000,
        gas_used: 0xa8de,
        timestamp: 0x03e8,
        extra_data: Bytes::new(),
        prev_randao: H256::zero(),
        nonce: 0x0000000000000000,
        base_fee_per_gas: Some(BASE_PRICE_IN_WEI),
        withdrawals_root: Some(
            H256::from_str("0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421")
                .unwrap(),
        ),
        blob_gas_used: Some(0x00),
        excess_blob_gas: Some(0x00),
        parent_beacon_block_root: Some(H256::zero()),
        requests_hash: Some(*DEFAULT_REQUESTS_HASH),
        ..Default::default()
    }
}

pub async fn add_blocks_with_transactions(
    storage: &Store,
    block_count: u64,
    txs_per_block: Vec<Transaction>,
) {
    let mut new_canonical_blocks = vec![];
    for block_num in 1..=block_count {
        let block_body = BlockBody {
            transactions: txs_per_block.clone(),
            ommers: Default::default(),
            withdrawals: Default::default(),
        };
        let block_header = test_header(block_num);
        let block = Block::new(block_header.clone(), block_body);
        storage.add_block(block).await.unwrap();
        new_canonical_blocks.push((block_num, block_header.hash()));
    }
    let Some((last_number, last_hash)) = new_canonical_blocks.pop() else {
        return;
    };
    storage
        .forkchoice_update(new_canonical_blocks, last_number, last_hash, None, None)
        .await
        .unwrap();
}

pub(crate) fn legacy_tx_for_test(nonce: u64) -> Transaction {
    Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(nonce) * U256::from(BASE_PRICE_IN_WEI),
        gas: 10000,
        to: TxKind::Create,
        value: 100.into(),
        data: Default::default(),
        v: U256::from(0x1b),
        r: U256::from_big_endian(&hex!(
            "7e09e26678ed4fac08a249ebe8ed680bf9051a5e14ad223e4b2b9d26e0208f37"
        )),
        s: U256::from_big_endian(&hex!(
            "5f6e3f188e3e6eab7d7d3b6568f5eac7d687b08d307d3154ccd8c87b4630509b"
        )),
        ..Default::default()
    })
}
fn eip1559_tx_for_test(nonce: u64) -> Transaction {
    Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        nonce,
        max_fee_per_gas: U256::from(nonce * BASE_PRICE_IN_WEI),
        // This is less than gas_price in legacy txs because we should add base_fee to it
        // base_fee is 10^9, so (nonce - 1) * 10^9 + base_fee equals the legacy gas_price
        // for the same nonce. For consistency, we use the same value here.
        max_priority_fee_per_gas: U256::from((nonce - 1) * BASE_PRICE_IN_WEI),
        gas_limit: 10000,
        to: TxKind::Create,
        value: 100.into(),
        data: Default::default(),
        access_list: vec![],
        signature_y_parity: 1u8.into(),
        signature_r: U256::default(),
        signature_s: U256::default(),
        ..Default::default()
    })
}

/// An EIP-1559 transaction that offers `tip` and any fee cap.
pub fn tx_with_tip(tip: U256) -> Transaction {
    Transaction::EIP1559Transaction(EIP1559Transaction {
        max_priority_fee_per_gas: tip,
        max_fee_per_gas: U256::MAX,
        ..Default::default()
    })
}

/// A store on the Amsterdam-activated genesis, for tests that need EIP-7928 (BAL) or
/// EIP-8037 (2D gas) behaviour. Flipping `amsterdam_time` on [`setup_store`]'s genesis is
/// not enough: that fixture lacks the Amsterdam system predeploys, so the first
/// pre-execution system call fails with "has no code after deployment".
pub async fn setup_store_amsterdam() -> Store {
    let genesis: &str = include_str!("../../../fixtures/genesis/l1-bal.json");
    let genesis: Genesis = serde_json::from_str(genesis).expect("Fatal: test config is invalid");
    let mut store =
        Store::new("test-store", EngineType::InMemory).expect("Fail to create in-memory db test");
    store.add_initial_state(genesis).await.unwrap();
    store
}

pub async fn setup_store() -> Store {
    let genesis: &str = include_str!("../../../fixtures/genesis/l1.json");
    let genesis: Genesis = serde_json::from_str(genesis).expect("Fatal: test config is invalid");
    let mut store =
        Store::new("test-store", EngineType::InMemory).expect("Fail to create in-memory db test");
    store.add_initial_state(genesis).await.unwrap();
    store
}

pub async fn add_legacy_tx_blocks(storage: &Store, block_count: u64, tx_count: u64) {
    for block_num in 1..=block_count {
        let mut txs = vec![];
        for nonce in 1..=tx_count {
            txs.push(legacy_tx_for_test(nonce));
        }
        add_blocks_with_transactions(storage, block_num, txs).await;
    }
}

pub async fn add_eip1559_tx_blocks(storage: &Store, block_count: u64, tx_count: u64) {
    for block_num in 1..=block_count {
        let mut txs = vec![];
        for nonce in 1..=tx_count {
            txs.push(eip1559_tx_for_test(nonce));
        }
        add_blocks_with_transactions(storage, block_num, txs).await;
    }
}

pub async fn add_mixed_tx_blocks(storage: &Store, block_count: u64, tx_count: u64) {
    for block_num in 1..=block_count {
        let mut txs = vec![];
        for nonce in 1..=tx_count {
            if nonce % 2 == 0 {
                txs.push(legacy_tx_for_test(nonce));
            } else {
                txs.push(eip1559_tx_for_test(nonce));
            }
        }
        add_blocks_with_transactions(storage, block_num, txs).await;
    }
}

pub async fn add_empty_blocks(storage: &Store, block_count: u64) {
    for block_num in 1..=block_count {
        add_blocks_with_transactions(storage, block_num, vec![]).await;
    }
}

pub fn example_p2p_node() -> Node {
    let public_key_1 = H512::from_str("d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666").unwrap();
    Node::new("127.0.0.1".parse().unwrap(), 30303, 30303, public_key_1)
}

pub fn example_local_node_record() -> NodeRecord {
    let public_key_1 = H512::from_str("d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666").unwrap();
    let node = Node::new("127.0.0.1".parse().unwrap(), 30303, 30303, public_key_1);
    let signer = SecretKey::new(&mut rand::rngs::OsRng);

    NodeRecord::from_node(&node, 1, &signer).unwrap()
}

pub fn example_shared_local_node() -> SharedLocalNode {
    let node = example_p2p_node();
    let record = example_local_node_record();
    SharedLocalNode::new(LocalNode { node, record })
}

// Util to start an api for testing on ports 8500 and 8501,
// mostly for when hive is missing some endpoints to test
// like eth_uninstallFilter.
// Here's how you would use it:
// ```
// let server_handle = start_stest_api().await;
// ...
// assert!(something_that_needs_the_server);
// ...
// server_handle.abort();
// ```
pub async fn start_test_api() -> tokio::task::JoinHandle<()> {
    let http_addr: SocketAddr = "127.0.0.1:8500".parse().unwrap();
    let authrpc_addr: SocketAddr = "127.0.0.1:8501".parse().unwrap();
    let mut storage =
        Store::new("", EngineType::InMemory).expect("Failed to create in-memory storage");
    storage
        .add_initial_state(serde_json::from_str(TEST_GENESIS).unwrap())
        .await
        .expect("Failed to build test genesis");
    let blockchain = Arc::new(Blockchain::for_test_harness(storage.clone()));
    let jwt_secret = Default::default();
    let shared_local_node = example_shared_local_node();
    tokio::spawn(async move {
        start_api(
            http_addr,
            None,
            authrpc_addr,
            storage.clone(),
            blockchain.clone(),
            jwt_secret,
            shared_local_node,
            dummy_sync_manager().await,
            dummy_peer_handler(storage).await,
            ClientVersion::new(
                "ethrex".to_string(),
                "0.1.0".to_string(),
                "test".to_string(),
                "abcd1234".to_string(),
                "x86_64-unknown-linux".to_string(),
                "1.70.0".to_string(),
            ),
            None,
            DEFAULT_BUILDER_GAS_CEIL,
            DEFAULT_RPC_GAS_CAP,
            String::new(),
            all_namespaces_for_tests(),
            DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap()
    })
}

/// All known namespaces, used in tests so handlers from any namespace can be exercised.
pub fn all_namespaces_for_tests() -> HashSet<RpcNamespace> {
    HashSet::from([
        RpcNamespace::Eth,
        RpcNamespace::Net,
        RpcNamespace::Web3,
        RpcNamespace::Debug,
        RpcNamespace::Admin,
        RpcNamespace::Mempool,
        RpcNamespace::Testing,
        #[cfg(feature = "quote")]
        RpcNamespace::Quote,
    ])
}

/// An [`RpcApiContext`] that reclaims its threads when it drops.
///
/// A context owns a `block_executor` OS thread, and that thread holds a strong
/// reference to the `Blockchain` (and so to any merkleization pool it built). The
/// thread does exit once every sender is dropped, but asynchronously: a full
/// test-binary run creates threads faster than the OS reaps them, and the backlog
/// can cross the macOS runner's per-task thread cap, aborting the whole process
/// with `libc++abi: terminating`.
///
/// Dropping this guard is synchronous instead: it releases the context (dropping
/// the last sender) and then joins the executor thread, so a test's threads are
/// gone before the next test starts.
///
/// Derefs to [`RpcApiContext`], so field access and method calls work unchanged.
/// Note that cloning the inner context out and storing it past the guard's own
/// lifetime keeps a sender alive; the join is bounded by
/// [`TEARDOWN_JOIN_TIMEOUT`] so that mistake panics with an explanation instead
/// of hanging the test with no output.
pub struct TestContext {
    /// `Option` so `Drop` can release the context strictly before joining.
    context: Option<RpcApiContext>,
    executor: Option<std::thread::JoinHandle<()>>,
    /// `None` for a context without P2P.
    p2p: Option<P2pTasks>,
}

/// The tasks behind a context's dummy sync manager and peer handlers.
///
/// Dropping the handles to an actor does not end it, because its own task keeps its mailbox
/// open. Unless stopped, the actors keep their stores and their P2P contexts' broadcast
/// buffers (megabytes each) until the test's runtime ends, which adds up in a test that
/// builds a context per request.
struct P2pTasks {
    sync_cancel: CancellationToken,
    /// The sync manager's peers and the context's own.
    peers: [(PeerHandler, ActorRef<TxBroadcaster>); 2],
}

impl P2pTasks {
    /// Tells every task to stop, without waiting: each ends when the runtime next polls it.
    fn stop(&self) {
        self.sync_cancel.cancel();
        for (peer_handler, tx_broadcaster) in &self.peers {
            peer_handler.initiator.child_handle().stop();
            tx_broadcaster.child_handle().stop();
            peer_handler.peer_table.child_handle().stop();
        }
    }
}

impl TestContext {
    /// Consume the guard and return the inner context, leaving the
    /// `block_executor` thread detached and the P2P tasks running.
    ///
    /// For the rare test that must *own* an [`RpcApiContext`] by value — e.g. to
    /// embed it in another struct — where holding the guard alongside it would
    /// mean depending on drop order to avoid a hang. Teardown reverts to being
    /// asynchronous here, so prefer holding the guard wherever a test can.
    pub fn into_detached(mut self) -> RpcApiContext {
        // Dropping the handle detaches the thread; `Drop` then has nothing to join.
        self.executor = None;
        // The returned context still uses these tasks, so `Drop` must not stop them.
        self.p2p = None;
        self.context
            .take()
            .expect("TestContext is only taken apart in Drop")
    }
}

impl std::ops::Deref for TestContext {
    type Target = RpcApiContext;

    fn deref(&self) -> &RpcApiContext {
        self.context
            .as_ref()
            .expect("TestContext is only taken apart in Drop")
    }
}

impl std::ops::DerefMut for TestContext {
    fn deref_mut(&mut self) -> &mut RpcApiContext {
        self.context
            .as_mut()
            .expect("TestContext is only taken apart in Drop")
    }
}

/// How long [`TestContext`]'s drop waits for the `block_executor` thread before
/// giving up and reporting a leaked context.
///
/// An idle executor exits as soon as its last sender drops, so the normal wait is
/// microseconds; this only has to be longer than the slowest in-flight block
/// import in the suite. Generous, because the cost is paid only when a test is
/// already broken.
pub const TEARDOWN_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl Drop for TestContext {
    fn drop(&mut self) {
        if let Some(p2p) = self.p2p.take() {
            p2p.stop();
        }
        // Order matters: the executor loop ends when its last sender goes away, so
        // the context has to be released before the join can return.
        drop(self.context.take());
        let Some(executor) = self.executor.take() else {
            return;
        };
        // An unbounded `join` here is a hang, not a failure: a surviving clone of the
        // inner `RpcApiContext` holds a `block_worker_channel` sender open, so the
        // executor loop never ends. On the default single-threaded `#[tokio::test]`
        // runtime it can never end, because a spawned task holding that clone cannot
        // be polled while this thread blocks. Bound the wait so the mistake reports
        // itself with a diagnosis instead of a silent timeout.
        let deadline = std::time::Instant::now() + TEARDOWN_JOIN_TIMEOUT;
        while !executor.is_finished() {
            if std::time::Instant::now() >= deadline {
                // Already unwinding: a second panic would abort the process and bury
                // the failure the test was actually reporting. Leave the thread
                // detached and let the real error through.
                if std::thread::panicking() {
                    return;
                }
                panic!(
                    "TestContext teardown timed out after {TEARDOWN_JOIN_TIMEOUT:?}: the \
                     block_executor thread is still alive, so a clone of the inner \
                     RpcApiContext outlived the guard and is holding its \
                     block_worker_channel sender open. Keep the guard alive for the whole \
                     test, or call `into_detached()` if the context must be owned by value."
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // A panicking executor thread is reported by whatever test awaited its
        // result; failing here would mask that with a teardown panic.
        let _ = executor.join();
    }
}

pub async fn default_context_with_storage(storage: Store) -> TestContext {
    context_with_p2p(storage, None).await
}

/// A context with a dummy sync manager and peer handler, whose tasks stop when it drops.
async fn context_with_p2p(
    storage: Store,
    dequeue_gate: Option<Arc<ExecutorDequeueGateState>>,
) -> TestContext {
    let sync_store = Store::new("", EngineType::InMemory).expect("Failed to start Store Engine");
    let sync_peers = dummy_peers(sync_store).await;
    let sync_cancel = CancellationToken::new();
    let syncer = dummy_sync_manager_with(sync_peers.0.clone(), sync_cancel.clone()).await;
    let peers = dummy_peers(storage.clone()).await;
    let mut context = context_with(
        storage,
        Some(Arc::new(syncer)),
        Some(peers.0.clone()),
        dequeue_gate,
    );
    context.p2p = Some(P2pTasks {
        sync_cancel,
        peers: [sync_peers, peers],
    });
    context
}

/// Test-only handle that pauses `block_executor` *before* calling `blocking_recv()` on the
/// block worker channel so a subsequent payload genuinely resides in the channel until
/// released, enabling deterministic channel queue-wait and persist-backlog assertions.
/// Automatically releases on drop so panics never deadlock [`TestContext`] teardown.
pub struct ExecutorGate {
    state: Arc<ExecutorDequeueGateState>,
}

impl ExecutorGate {
    /// Arm the gate so `block_executor` pauses *before* its next `blocking_recv()` call
    /// right after finishing the next block.
    pub fn arm_pause_after_next_block(&self) {
        let mut guard = self.state.paused.lock().unwrap_or_else(|e| e.into_inner());
        guard.2 = true;
    }

    /// Wait up to `timeout` until `block_executor` is paused before `blocking_recv()`
    /// without blocking the current Tokio runtime worker.
    pub async fn wait_entered(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.state.entered_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self
                .state
                .paused
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .1
            {
                return;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!("block_executor did not reach pre-recv gate within {timeout:?}")
                });
        }
    }

    /// Release `block_executor` to call `blocking_recv()`, capture dequeue telemetry, and
    /// execute the queued block.
    pub fn release(&self) {
        let mut guard = self.state.paused.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = false;
        guard.2 = false;
        self.state.condvar.notify_all();
    }
}

impl Drop for ExecutorGate {
    fn drop(&mut self) {
        self.release();
    }
}

/// Like [`default_context_with_storage`], returning an [`ExecutorGate`] to deterministically
/// pause `block_executor` before `blocking_recv()`.
pub async fn default_context_with_gated_executor(storage: Store) -> (TestContext, ExecutorGate) {
    let gate_state = Arc::new(ExecutorDequeueGateState {
        paused: std::sync::Mutex::new((false, false, false)),
        condvar: std::sync::Condvar::new(),
        entered_notify: tokio::sync::Notify::new(),
    });
    let ctx = context_with_p2p(storage, Some(Arc::clone(&gate_state))).await;
    (ctx, ExecutorGate { state: gate_state })
}

/// Like [`default_context_with_storage`], without a sync manager or peer handler, for
/// tests that need neither.
pub fn context_without_p2p(storage: Store) -> TestContext {
    context_with(storage, None, None, None)
}

fn context_with(
    storage: Store,
    syncer: Option<Arc<SyncManager>>,
    peer_handler: Option<PeerHandler>,
    dequeue_gate: Option<Arc<ExecutorDequeueGateState>>,
) -> TestContext {
    let blockchain = Arc::new(Blockchain::for_test_harness(storage.clone()));
    let (block_worker_channel, executor) = match dequeue_gate {
        Some(gate) => start_block_executor_with_gate(blockchain.clone(), gate),
        None => start_block_executor(blockchain.clone()),
    };
    let context = RpcApiContext {
        storage,
        blockchain,
        active_filters: Default::default(),
        syncer,
        peer_handler,
        node_data: NodeData {
            jwt_secret: Default::default(),
            shared_local_node: example_shared_local_node(),
            client_version: ClientVersion::new(
                "ethrex".to_string(),
                "0.1.0".to_string(),
                "test".to_string(),
                "abcd1234".to_string(),
                "x86_64-unknown-linux".to_string(),
                "1.70.0".to_string(),
            ),
            extra_data: Bytes::new(),
        },
        gas_tip_estimator: Arc::new(TokioMutex::new(GasTipEstimator::new())),
        log_filter_handler: None,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        rpc_gas_cap: DEFAULT_RPC_GAS_CAP,
        block_worker_channel,
        ws: None,
        log_query_limits: Default::default(),
        allowed_namespaces: Arc::new(all_namespaces_for_tests()),
        result_cache: Default::default(),
        quotes: Default::default(),
        mip16: None,
    };
    TestContext {
        context: Some(context),
        executor: Some(executor),
        p2p: None,
    }
}

/// Creates a dummy SyncManager for tests where syncing is not needed
/// This should only be used in tests as it won't be able to connect to the p2p network
pub async fn dummy_sync_manager() -> SyncManager {
    let store = Store::new("", EngineType::InMemory).expect("Failed to start Store Engine");
    dummy_sync_manager_with(dummy_peer_handler(store).await, CancellationToken::new()).await
}

/// [`dummy_sync_manager`] over `peer_handler`, its tasks stopped by `cancel_token`: a
/// caller that builds many can share one peer handler and cancel each manager it drops.
pub async fn dummy_sync_manager_with(
    peer_handler: PeerHandler,
    cancel_token: CancellationToken,
) -> SyncManager {
    let store = Store::new("", EngineType::InMemory).expect("Failed to start Store Engine");
    let blockchain = Arc::new(Blockchain::for_test_harness(store.clone()));
    SyncManager::new(
        peer_handler,
        &SyncMode::Full,
        cancel_token,
        blockchain,
        Store::new("temp.db", ethrex_storage::EngineType::InMemory)
            .expect("Failed to start Storage Engine"),
        ".".into(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        TaskTracker::new(),
    )
    .await
}

/// Creates a dummy PeerHandler for tests where interacting with peers is not needed
/// This should only be used in tests as it won't be able to interact with the node's connected peers
pub async fn dummy_peer_handler(store: Store) -> PeerHandler {
    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store);
    PeerHandler::new(peer_table.clone(), dummy_actor(peer_table).await)
}

/// [`dummy_peer_handler`] and the transaction broadcaster its P2P context spawns, which the
/// handler gives no access to, for a caller that stops them.
async fn dummy_peers(store: Store) -> (PeerHandler, ActorRef<TxBroadcaster>) {
    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store);
    let p2p_context = dummy_p2p_context(peer_table.clone()).await;
    let tx_broadcaster = p2p_context.tx_broadcaster.clone();
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_context));
    (peer_handler, tx_broadcaster)
}

/// Creates a dummy RLPx initiator actor for tests
/// This should only be used in tests
///
/// The actor runs on the caller's runtime and ends with it. On a thread of its own it
/// kept a runtime alive for the rest of the test binary, two per test context, and the
/// binary then hit the macOS CI runner's per-task thread cap.
pub async fn dummy_actor(peer_table: PeerTable) -> ActorRef<RLPxInitiator> {
    RLPxInitiator::spawn(dummy_p2p_context(peer_table).await)
}

/// Creates a dummy P2PContext for tests
/// This should only be used in tests as it won't be able to connect to the p2p network
pub async fn dummy_p2p_context(peer_table: PeerTable) -> P2PContext {
    let local_node = Node::from_enode_url(
        "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@18.138.108.67:30303",
    ).expect("Bad enode url");
    let network_config = NetworkConfig::from_node(&local_node);
    let storage = Store::new("./temp", EngineType::InMemory).expect("Failed to create Store");

    P2PContext::new(
        local_node,
        network_config,
        TaskTracker::default(),
        SecretKey::from_byte_array(&[0xcd; 32]).expect("32 bytes, within curve order"),
        peer_table,
        storage.clone(),
        Arc::new(Blockchain::for_test_harness(storage)),
        "".to_string(),
        None,
        1000,
        100.0,
    )
    .unwrap()
}

/// Mint a valid bearer header for the given context's JWT secret, with a
/// fresh `iat` claim. For integration tests of the engine RPC port.
pub fn jwt_auth_header_for(context: &RpcApiContext) -> Option<TypedHeader<Authorization<Bearer>>> {
    let iat = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let token = encode(
        &Header::new(Algorithm::HS256),
        &serde_json::json!({ "iat": iat }),
        &EncodingKey::from_secret(&context.node_data.jwt_secret),
    )
    .unwrap();
    Some(TypedHeader(Authorization::bearer(&token).unwrap()))
}

/// The real Auth-RPC router (JWT check, body budget, handler) served on an ephemeral
/// local port. Its connections hold clones of the [`RpcApiContext`], so a test must call
/// [`AuthRpcTestServer::shutdown`] before its [`TestContext`] guard drops.
pub struct AuthRpcTestServer {
    pub addr: SocketAddr,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl AuthRpcTestServer {
    /// Stop accepting connections and wait until every open one has closed.
    pub async fn shutdown(self) {
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("Auth-RPC test server did not shut down within 10s")
            .unwrap();
    }
}

/// Serve the Auth-RPC router for `context` with `max_inflight_body_size` as its body
/// budget.
pub async fn spawn_authrpc_server(
    context: &RpcApiContext,
    max_inflight_body_size: usize,
) -> AuthRpcTestServer {
    spawn_authrpc_server_with_timeouts(
        context,
        max_inflight_body_size,
        AUTHRPC_BUDGET_WAIT_TIMEOUT,
        AUTHRPC_BODY_READ_TIMEOUT,
    )
    .await
}

/// Like [`spawn_authrpc_server`], also returning a [`tokio::sync::Notify`] signaled
/// immediately after the server's `reserve_body_budget` layer captures the request's
/// ingress timestamp (before body extraction), so tests can synchronize pauses
/// deterministically after server-side ingress admission.
pub async fn spawn_authrpc_server_with_ingress_notify(
    context: &RpcApiContext,
    max_inflight_body_size: usize,
) -> (AuthRpcTestServer, Arc<tokio::sync::Notify>) {
    let on_ingress = Arc::new(tokio::sync::Notify::new());
    let (consensus_liveness, _) = tokio::sync::watch::channel(());
    let router = authrpc_router_with_ingress_notify(
        context.clone(),
        consensus_liveness,
        max_inflight_body_size,
        AUTHRPC_BUDGET_WAIT_TIMEOUT,
        AUTHRPC_BODY_READ_TIMEOUT,
        Arc::clone(&on_ingress),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let task = tokio::spawn(async move {
        crate::server::serve(
            listener,
            router,
            crate::server::HttpServerConfig::default(),
            stopped.cancelled_owned(),
        )
        .await
        .unwrap()
    });
    (AuthRpcTestServer { addr, stop, task }, on_ingress)
}

/// Like [`spawn_authrpc_server`], with `budget_wait_timeout` and `body_read_timeout` in
/// place of the production limits on waiting for room in the budget and for the body.
pub async fn spawn_authrpc_server_with_timeouts(
    context: &RpcApiContext,
    max_inflight_body_size: usize,
    budget_wait_timeout: Duration,
    body_read_timeout: Duration,
) -> AuthRpcTestServer {
    let (consensus_liveness, _) = tokio::sync::watch::channel(());
    let router = authrpc_router(
        context.clone(),
        consensus_liveness,
        max_inflight_body_size,
        budget_wait_timeout,
        body_read_timeout,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let task = tokio::spawn(async move {
        crate::server::serve(
            listener,
            router,
            crate::server::HttpServerConfig::default(),
            stopped.cancelled_owned(),
        )
        .await
        .unwrap()
    });
    AuthRpcTestServer { addr, stop, task }
}

/// Starts a JSON-RPC server that answers each of the methods in `results` with the result it
/// is paired with, and no other. Returns its URL.
pub async fn spawn_fixed_result_server(results: &[(&'static str, Value)]) -> reqwest::Url {
    let results: std::collections::HashMap<_, _> = results.iter().cloned().collect();
    let answer = move |axum::Json(request): axum::Json<Value>| async move {
        let method = request["method"].as_str().unwrap();
        let answer = match results.get(method) {
            Some(result) => serde_json::json!({"id": 1, "jsonrpc": "2.0", "result": result}),
            None => serde_json::json!({
                "id": 1,
                "jsonrpc": "2.0",
                "error": {"code": -32601, "message": format!("{method} is not served")},
            }),
        };
        axum::Json(answer)
    };
    let router = axum::Router::new().route("/", axum::routing::post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}").parse().unwrap()
}

/// POST `body` to an Auth-RPC server, returning the HTTP status and the response text.
pub async fn post_authrpc(
    addr: SocketAddr,
    auth_header: Option<TypedHeader<Authorization<Bearer>>>,
    body: String,
) -> (u16, String) {
    let mut request = reqwest::Client::new()
        .post(format!("http://{addr}"))
        .header("content-type", "application/json")
        .body(body);
    if let Some(TypedHeader(auth)) = auth_header {
        request = request.bearer_auth(auth.token());
    }
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

/// Drive the Auth-RPC router end to end and return the JSON-RPC response, which must
/// come back with HTTP 200.
pub async fn call_authrpc(
    context: &RpcApiContext,
    auth_header: Option<TypedHeader<Authorization<Bearer>>>,
    body: String,
) -> Value {
    let server = spawn_authrpc_server(context, DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE).await;
    let (status, text) = post_authrpc(server.addr, auth_header, body).await;
    server.shutdown().await;
    assert_eq!(status, 200, "unexpected Auth-RPC status, body: {text}");
    serde_json::from_str(&text).unwrap()
}

/// Open a connection to `addr` and send only the head of a POST request, without any
/// body bytes: declaring a `content_length`-byte body, or a chunked one when `None`. Lets
/// a test observe what the server answers before reading the body, and hold a request
/// in flight.
pub async fn send_request_head(
    addr: SocketAddr,
    auth_header: Option<&TypedHeader<Authorization<Bearer>>>,
    content_length: Option<usize>,
) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let auth = auth_header
        .map(|TypedHeader(auth)| format!("authorization: Bearer {}\r\n", auth.token()))
        .unwrap_or_default();
    let framing = match content_length {
        Some(len) => format!("content-length: {len}"),
        None => "transfer-encoding: chunked".to_string(),
    };
    let head = format!(
        "POST / HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\n{auth}{framing}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

/// Read one HTTP/1.1 response (status code and body text) from `stream`. Panics if
/// none arrives within ten seconds.
pub async fn read_response(stream: &mut tokio::net::TcpStream) -> (u16, String) {
    use tokio::io::AsyncReadExt;
    let read = async {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "connection closed before a full response arrived");
            buffer.extend_from_slice(&chunk[..read]);
            let Some(head_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buffer[..head_end]).to_ascii_lowercase();
            let status: u16 = head[9..12].parse().unwrap();
            let body_len: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|len| len.trim().parse().unwrap())
                .unwrap_or(0);
            if buffer.len() >= head_end + 4 + body_len {
                let body = &buffer[head_end + 4..head_end + 4 + body_len];
                return (status, String::from_utf8_lossy(body).into_owned());
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("no response within 10s")
}

/// Drive the public HTTP RPC handler without needing axum extractor types at
/// the call site.
pub async fn call_http(context: &RpcApiContext, body: String) -> Value {
    let response = serve_public_body(context, serde_json::from_str(&body))
        .await
        .into_vec();
    serde_json::from_slice(&response).expect("the public HTTP handler answers with JSON")
}

/// `context` with fresh, empty RPC result and gas-tip caches (the rest shared), for a
/// harness whose requests must not see the results earlier ones cached.
pub fn with_fresh_caches(context: &RpcApiContext) -> RpcApiContext {
    let mut context = context.clone();
    context.result_cache = Default::default();
    context.gas_tip_estimator = Arc::new(TokioMutex::new(GasTipEstimator::new()));
    context
}

/// Drive the Auth-RPC handler on a body that already passed the JWT and body-budget layers,
/// as [`authrpc_router`] hands it over, and return the response body and whether the
/// request took its body-budget permit. With `with_permit` the request holds a permit, as
/// every request on the live port does, so `engine_newPayloadV3`/`V4`/`V5` take the
/// raw-JSON path, the only one that takes the permit; without one they take the generic
/// dispatch.
pub async fn call_authrpc_body(
    context: &RpcApiContext,
    body: String,
    with_permit: bool,
) -> (Vec<u8>, bool) {
    let (permit, slot) = if with_permit {
        let budget = Arc::new(tokio::sync::Semaphore::new(body.len().max(1)));
        let (permit, slot) = crate::rpc::BodyBudgetPermit::holding_shared(
            budget
                .try_acquire_many_owned(u32::try_from(body.len().max(1)).unwrap_or(u32::MAX))
                .expect("a fresh budget covers the body"),
        );
        (Some(permit), Some(slot))
    } else {
        (None, None)
    };
    // The live server records when a request arrived; it only labels metrics.
    let ingress_at = Some(std::time::Instant::now());
    let response =
        crate::rpc::handle_authrpc_request(State(context.clone()), body, permit, ingress_at)
            .await
            .unwrap_or_else(|status| status.into_response());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map(|bytes| bytes.to_vec())
        .unwrap_or_default();
    (body, slot.is_some_and(|slot| slot.is_taken()))
}

// ── eth/72 (EIP-8070) internal-fn shims ─────────────────────────────────────
//
// These re-expose crate-private parsing/handling internals to the integration
// test crate WITHOUT widening the production public API: the whole `test_utils`
// module is compiled only under `#[cfg(any(test, feature = "test-utils"))]`, so
// these shims do not exist in a normal build.
use crate::engine::blobs::BlobsV4Request;
use crate::types::fork_choice::{ForkChoiceState, PayloadAttributesV4};
use crate::utils::{RpcErr, value_to_raw};

/// Convert `Value` params into the raw form [`crate::RpcHandler::parse`] takes.
pub fn raw_params(params: &Option<Vec<Value>>) -> Option<Vec<Box<RawValue>>> {
    params
        .as_ref()
        .map(|params| params.iter().map(value_to_raw).collect())
}

/// Max blob hashes per `engine_getBlobs*` request (mirror of the crate-private const).
pub const GET_BLOBS_V1_REQUEST_MAX_SIZE: usize =
    crate::engine::blobs::GET_BLOBS_V1_REQUEST_MAX_SIZE;

/// Shim over the crate-private `engine::fork_choice::parse_v4`.
pub fn parse_v4(
    params: &Option<Vec<Value>>,
) -> Result<
    (
        ForkChoiceState,
        crate::engine::fork_choice::ParsedPayloadAttributes<PayloadAttributesV4>,
        Option<u128>,
    ),
    RpcErr,
> {
    crate::engine::fork_choice::parse_v4(&raw_params(params))
}

/// Shim over the crate-private `engine::fork_choice::parse_custody_columns`.
pub fn parse_custody_columns(value: &Value) -> Result<Option<u128>, RpcErr> {
    crate::engine::fork_choice::parse_custody_columns(&value_to_raw(value))
}

/// Shim over the crate-private `engine::fork_choice::apply_custody_update`.
pub fn apply_custody_update(context: &RpcApiContext, custody_columns: Option<u128>) {
    crate::engine::fork_choice::apply_custody_update(context, custody_columns)
}

/// Whether an `engine_newPayload` execution of `block_hash` is running (shim over the
/// crate-private in-flight payload set).
pub fn is_payload_in_flight(context: &RpcApiContext, block_hash: H256) -> bool {
    context
        .block_worker_channel
        .in_flight()
        .get(block_hash)
        .is_some()
}

/// An `engine_newPayload` execution registered by [`hold_payload_in_flight`]. Dropping it
/// abandons the execution, as a cancelled one is: requests waiting on it get an error and
/// the block leaves the in-flight set.
pub struct InFlightPayloadHold {
    completion: crate::engine::in_flight::Completion,
}

impl InFlightPayloadHold {
    /// Current number of watch receivers attached to this in-flight execution (for
    /// deterministic follower synchronization in tests).
    pub fn receiver_count(&self) -> usize {
        self.completion.receiver_count()
    }

    /// Publishes a `VALID` outcome for `block_hash` to every waiting follower request.
    pub fn publish_valid(self, block_hash: H256) {
        self.completion
            .publish(Ok(crate::types::payload::PayloadStatus::valid_with_hash(
                block_hash,
            )));
    }
}

/// Registers `block_hash` as an `engine_newPayload` execution in progress, as the request
/// that enqueues a block does, without enqueuing anything.
///
/// # Panics
///
/// Panics if an execution of `block_hash` is already running.
pub fn hold_payload_in_flight(context: &RpcApiContext, block_hash: H256) -> InFlightPayloadHold {
    let role: Result<crate::engine::in_flight::Role<()>, RpcErr> = context
        .block_worker_channel
        .in_flight()
        .join_or_start(block_hash, || Ok(()));
    match role {
        Ok(crate::engine::in_flight::Role::Leader { completion, .. }) => {
            InFlightPayloadHold { completion }
        }
        _ => panic!("an execution of {block_hash:#x} is already running"),
    }
}

/// Whether an `engine_newPayload` request is receiving `block_hash`: it has read the hash
/// but not yet started or joined the block's execution (shim over the crate-private
/// in-flight payload set).
pub fn is_payload_receiving(context: &RpcApiContext, block_hash: H256) -> bool {
    context
        .block_worker_channel
        .in_flight()
        .is_receiving(block_hash)
}

/// An `engine_newPayload` request receiving its block, registered by
/// [`hold_payload_receiving`]. Dropping it stops receiving, as a request that answers
/// without executing does: forkchoice updates waiting on it look again.
pub struct ReceivingPayloadHold {
    in_flight: Arc<crate::engine::in_flight::InFlightPayloads>,
    block_hash: H256,
    guard: crate::engine::in_flight::ReceivingGuard,
}

impl ReceivingPayloadHold {
    /// How many forkchoice updates wait on the requests receiving the block (for
    /// deterministic synchronization in tests).
    pub fn waiter_count(&self) -> usize {
        self.in_flight.receiving_waiter_count(self.block_hash)
    }

    /// Starts the block's execution from this request, in the same step that stops it
    /// receiving, as the request does once it has checked the block, without enqueuing
    /// anything.
    ///
    /// # Panics
    ///
    /// Panics if `context` is not the one the hold was registered in, or if an execution
    /// of the block is already running.
    pub fn promote_to_executing(self, context: &RpcApiContext) -> InFlightPayloadHold {
        let in_flight = context.block_worker_channel.in_flight();
        assert!(
            Arc::ptr_eq(&self.in_flight, in_flight),
            "the hold was registered in another context"
        );
        let role: Result<crate::engine::in_flight::Role<()>, RpcErr> =
            in_flight.join_or_start_with_receiving(self.block_hash, Some(self.guard), || Ok(()));
        match role {
            Ok(crate::engine::in_flight::Role::Leader { completion, .. }) => {
                InFlightPayloadHold { completion }
            }
            _ => panic!("an execution of {:#x} is already running", self.block_hash),
        }
    }
}

/// Registers an `engine_newPayload` request receiving `block_hash`, as a request does once
/// it has read the hash and before it decodes and checks the payload. A zero hash
/// registers nothing.
pub fn hold_payload_receiving(context: &RpcApiContext, block_hash: H256) -> ReceivingPayloadHold {
    let in_flight = Arc::clone(context.block_worker_channel.in_flight());
    let guard = in_flight.begin_receiving(block_hash);
    ReceivingPayloadHold {
        in_flight,
        block_hash,
        guard,
    }
}

/// Replaces `context`'s block executor channel with a closed channel so tests can exercise
/// failed-enqueue behavior end-to-end over HTTP.
pub fn close_block_executor(context: &mut RpcApiContext) {
    context.block_worker_channel = crate::rpc::BlockWorkerChannel::closed_for_test();
}

/// Drive [`handle_authrpc_request`] directly with a caller-supplied monotonic `ingress_at`
/// timestamp so integration tests can verify exact restart-window label attribution across
/// `cold_0_5m`, `warming_5_15m`, and `warm_15m_plus` boundaries.
pub async fn call_authrpc_with_ingress_at(
    context: &RpcApiContext,
    body: String,
    ingress_at: std::time::Instant,
) -> Value {
    let response = handle_authrpc_request(
        axum::extract::State(context.clone()),
        body,
        None,
        Some(ingress_at),
    )
    .await
    .expect("Auth-RPC handler returned HTTP error");
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Cumulative number of `engine_newPayloadV5` requests handled via the raw fast path
/// (rather than the `new_payload_v5_from_body` fallback).
pub fn v5_raw_fast_path_hits() -> u64 {
    crate::engine::payload::v5_raw_fast_path_hits()
}

/// Sends an `engine_forkchoiceUpdated` without payload attributes that waits at most
/// `wait_timeout` before it applies, instead of the usual 7 s (shim over the crate-private
/// forkchoice handler).
pub async fn forkchoice_updated_with_wait_timeout(
    context: &RpcApiContext,
    fork_choice_state: &ForkChoiceState,
    wait_timeout: Duration,
) -> Result<Value, RpcErr> {
    let (_, response) = crate::engine::fork_choice::handle_forkchoice_with_wait_timeout(
        fork_choice_state,
        context.clone(),
        4,
        false,
        wait_timeout,
    )
    .await?;
    serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
}

/// Shim over the crate-private `engine::blobs::parse_indices_bitarray`.
pub fn parse_indices_bitarray(value: &Value) -> Result<u128, RpcErr> {
    crate::engine::blobs::parse_indices_bitarray(&value_to_raw(value))
}

/// Construct a `BlobsV4Request` from its parts (the struct fields are crate-private).
pub fn blobs_v4_request(
    versioned_blob_hashes: Vec<H256>,
    indices_bitarray: u128,
) -> BlobsV4Request {
    BlobsV4Request {
        versioned_blob_hashes,
        indices_bitarray,
    }
}

/// Executes an empty block on `parent` straight into EthrexDB, as block import does, gives it a
/// state root of its own, and makes it canonical.
#[cfg(feature = "ethrexdb")]
pub async fn add_ethrexdb_block(storage: &Store, parent: &BlockHeader) -> BlockHeader {
    use ethrex_common::types::{AccountInfo, AccountUpdate};

    let number = parent.number + 1;
    let mut update = AccountUpdate::new(Address::repeat_byte(0xe7));
    update.info = Some(AccountInfo {
        balance: U256::from(number),
        ..Default::default()
    });
    let updates = [update];
    let state_root = storage
        .preview_flat_v2_state_root(parent.number, parent.hash(), parent.state_root, &updates)
        .unwrap()
        .expect("parent state is held");
    let header = BlockHeader {
        hash: Default::default(),
        parent_hash: parent.hash(),
        number,
        state_root,
        timestamp: parent.timestamp + 12,
        gas_used: 0,
        ..parent.clone()
    };
    let hash = header.hash();
    storage
        .add_block(Block::new(header.clone(), BlockBody::default()))
        .await
        .unwrap();
    {
        let _v2_guard = storage.lock_v2_branch_mutation().unwrap();
        storage
            .commit_flat_v2_block(
                parent.number,
                parent.hash(),
                parent.state_root,
                number,
                hash,
                None,
                &updates,
            )
            .unwrap();
    }
    storage.advance_flushed_upto(number).unwrap();
    storage
        .forkchoice_update(vec![], number, hash, None, None)
        .await
        .unwrap();
    header
}
