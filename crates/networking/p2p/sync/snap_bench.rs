//! Run with cargo test --release -p ethrex-p2p --features rocksdb snap_loopback -- --ignored --nocapture
//! Each invocation uses a fresh RocksDB client and a synthetic pivot served
//! over encrypted localhost RLPx. Excludes fixture creation and validation.
use super::{SnapBlockSyncState, SyncDiagnostics, snap_sync};
use crate::{
    network::{P2PContext, serve_p2p_requests},
    peer_handler::PeerHandler,
    peer_table::{PeerTableServer, PeerTableServerProtocol as _},
    rlpx::initiator::{RLPxInitiator, RlpxInitiatorProtocol as _},
    types::{NetworkConfig, Node},
    utils::{current_unix_time, public_key_from_signing_key},
};
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, U256,
    types::{Genesis, GenesisAccount},
};
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;
use std::{
    net::{Ipv4Addr, TcpListener},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;
use tokio_util::task::TaskTracker;

fn context(key: u8, store: Store) -> P2PContext {
    let signer = SecretKey::from_byte_array(&[key; 32]).expect("test key");
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("bind")
        .local_addr()
        .expect("address")
        .port();
    let node = Node::new(
        Ipv4Addr::LOCALHOST.into(),
        port,
        port,
        public_key_from_signing_key(&signer),
    );
    let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    P2PContext::new(
        node.clone(),
        NetworkConfig::from_node(&node),
        TaskTracker::new(),
        signer,
        table,
        store,
        blockchain,
        "ethrex/snap-bench".into(),
        None,
        1000,
        100.0,
    )
    .expect("p2p")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "loopback snap sync performance benchmark"]
async fn snap_loopback() {
    let n: u64 = std::env::var("SNAP_BENCH_ACCOUNTS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000);
    // Exercise proof-bearing ranges and the post-download trie build with
    // a single large contract, plus a longer tail of distinct bytecodes.
    let skewed = std::env::var_os("SNAP_BENCH_SKEWED").is_some();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut genesis = Genesis::try_from(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/genesis/l1.json"
    )))
    .expect("genesis");
    genesis.alloc.clear();
    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    let mut store = Store::new(dir.path().join("client"), EngineType::RocksDB).expect("client");
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    let mut pivot = genesis.get_block();
    let accounts = (1..=n)
        .map(|i| {
            let slots = if i == 1 {
                if skewed { 500_000 } else { 20_000 }
            } else if i % 2 == 0 {
                4
            } else {
                0
            };
            let storage = (1..=slots)
                .map(|j| (U256::from(j), U256::from(i + j)))
                .collect();
            let code = if slots > 0 {
                let id = if skewed { i } else { i % 128 };
                id.to_be_bytes().to_vec().into()
            } else {
                Default::default()
            };
            (
                Address::from_low_u64_be(i),
                GenesisAccount {
                    balance: U256::from(i),
                    nonce: 1,
                    code,
                    storage,
                },
            )
        })
        .collect();
    pivot.header.parent_hash = pivot.hash();
    pivot.header.hash = Default::default();
    pivot.header.number = 1;
    pivot.header.state_root = provider
        .setup_genesis_state_trie(accounts)
        .await
        .expect("seed state");
    pivot.header.timestamp = current_unix_time();
    let hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("pivot");
    provider
        .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
        .await
        .expect("fcu");
    let mut state = SnapBlockSyncState::new(store.clone());
    state
        .process_incoming_headers(std::iter::once(pivot.header.clone()))
        .await
        .expect("header");
    // A single server cannot serve all 800 account ranges within one
    // rate-limit window. Share the same immutable pivot across six peers.
    let mut targets = Vec::new();
    for key in 1..=6 {
        let server = context(key, provider.clone());
        server.blockchain.set_synced();
        targets.push(server.local_node.clone());
        tokio::spawn(serve_p2p_requests(server));
    }
    let client = context(12, store.clone());
    client.blockchain.set_state_sync_needs_trie_nodes(true);
    let initiator = RLPxInitiator::spawn(client.clone());
    tokio::time::sleep(Duration::from_millis(100)).await;
    for target in targets {
        initiator.initiate(target).expect("dial");
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while client.table.peer_count().await.expect("peer count") < 6 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("connect");
    let mut peers = PeerHandler::new(client.table, initiator);
    let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));
    let progress = diagnostics.clone();
    let start = Instant::now();
    let table = peers.peer_table.clone();
    let monitor = tokio::spawn(async move {
        let mut previous = String::new();
        let mut last = Instant::now();
        loop {
            let phase = progress.read().await.current_phase.clone();
            if phase != previous || last.elapsed().as_secs() >= 5 {
                last = Instant::now();
                eprintln!(
                    "peers={:?} downloaded={}",
                    table.peer_count().await,
                    crate::metrics::METRICS
                        .downloaded_account_tries
                        .load(std::sync::atomic::Ordering::Relaxed)
                );
                eprintln!("phase={phase} at_ms={}", start.elapsed().as_millis());
                previous = phase;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    tokio::time::timeout(
        Duration::from_secs(120),
        snap_sync::snap_sync(
            &mut peers,
            &store,
            &mut state,
            client.blockchain,
            dir.path(),
            &diagnostics,
        ),
    )
    .await
    .expect("sync timeout")
    .expect("snap sync");
    let elapsed = start.elapsed();
    monitor.abort();
    eprintln!(
        "peer_selections={}",
        crate::peer_table::SELECTIONS.load(std::sync::atomic::Ordering::Relaxed)
    );
    let root = pivot.header.state_root;
    assert_eq!(
        store.get_latest_canonical_block_hash().await.expect("head"),
        Some(hash)
    );
    assert!(snap_sync::validate_state_root(store.clone(), root).await);
    assert!(snap_sync::validate_storage_root(store.clone(), root).await);
    assert!(snap_sync::validate_bytecodes(store, root));
    eprintln!(
        "validated accounts={n} root={root:?} sync_ms={}",
        elapsed.as_millis()
    );
}
