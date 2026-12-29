//! Run with cargo test --release -p ethrex-p2p --features ethrexdb,test-utils --lib snap_bench -- --ignored --nocapture --test-threads=1
//! The snap/1 test uses encrypted loopback peers. The snap/2 test starts
//! with downloaded flat state. Both exclude setup and final validation walks.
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

pub(super) fn context(key: u8, store: Store) -> P2PContext {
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

// Keep both protocols on the same fixture, including bytecode deduplication.
fn contract(i: u64, skewed: bool) -> (u64, Option<[u8; 8]>) {
    let slots = if i == 1 {
        if skewed { 500_000 } else { 20_000 }
    } else if i.is_multiple_of(2) {
        4
    } else {
        0
    };
    let id = if skewed { i } else { i % 128 };
    (slots, (slots > 0).then_some(id.to_be_bytes()))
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
    #[cfg(feature = "ethrexdb")]
    let full = std::env::var_os("SNAP_BENCH_HISTORY").is_some();
    #[cfg(not(feature = "ethrexdb"))]
    let full = false;
    let engine = match full {
        #[cfg(feature = "ethrexdb")]
        true => EngineType::EthrexDbPureRust,
        _ => EngineType::EthrexDbPureRust,
    };
    let mut store = Store::new(dir.path().join("client"), engine).expect("client");
    if full {
        assert!(store.is_inline_merkle_v2());
    }
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    let mut pivot = genesis.get_block();
    let accounts = (1..=n)
        .map(|i| {
            let (slots, code) = contract(i, skewed);
            let storage = (1..=slots)
                .map(|j| (U256::from(j), U256::from(i + j)))
                .collect();
            let code = code.map(|bytes| bytes.to_vec().into()).unwrap_or_default();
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
    let count: u64 = if full {
        std::env::var("SNAP_BENCH_HISTORY")
            .unwrap()
            .parse()
            .unwrap()
    } else {
        1
    };
    let now = current_unix_time();
    let mut history = Vec::new();
    for number in 1..count {
        pivot.header.parent_hash = pivot.hash();
        pivot.header.number = number;
        pivot.header.timestamp = now - (count - number) * 12;
        pivot.header.hash = Default::default();
        history.push(pivot.header.clone());
    }
    let mut canonical: Vec<_> = history.iter().map(|h| (h.number, h.hash())).collect();
    if full {
        provider.add_block_headers(history).await.expect("history");
    }
    pivot.header.parent_hash = pivot.hash();
    pivot.header.hash = Default::default();
    pivot.header.number = count;
    pivot.header.state_root = provider
        .setup_genesis_state_trie(accounts)
        .await
        .expect("seed state");
    pivot.header.timestamp = now;
    let hash = pivot.hash();
    provider.add_block(pivot.clone()).await.expect("pivot");
    canonical.push((count, hash));
    provider
        .forkchoice_update(canonical, count, hash, None, None)
        .await
        .expect("fcu");
    let mut state = SnapBlockSyncState::new(store.clone());
    if !full {
        state
            .process_incoming_headers(std::iter::once(pivot.header.clone()))
            .await
            .expect("header");
    }
    let (mut peers, blockchain) = connect_peers(&provider, store.clone()).await;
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
    tokio::time::timeout(Duration::from_secs(120), async {
        store.set_snap_sync_active(true);
        let target = super::full::SyncTargetGuard::from_epoch(store.fcu_epoch(), hash);
        if full {
            let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let recovery = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let probe = super::probe_sync_head(&mut peers, hash)
                .await
                .expect("probe");
            assert!(probe.block_access_list_hash.is_none());
            snap_sync::sync_cycle_snap_with_target(
                &mut peers,
                blockchain,
                enabled.clone(),
                recovery,
                false,
                crate::sync::SnapVersion::Auto,
                tokio_util::sync::CancellationToken::new(),
                hash,
                Some(probe),
                store.clone(),
                dir.path(),
                &diagnostics,
                target,
            )
            .await?;
            assert!(!enabled.load(std::sync::atomic::Ordering::Relaxed));
            Ok::<_, super::SyncError>(())
        } else {
            let _ = snap_sync::snap_sync(
                &mut peers,
                &store,
                &mut state,
                blockchain,
                dir.path(),
                &diagnostics,
                &target,
            )
            .await?;
            Ok::<_, super::SyncError>(())
        }
    })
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
    if full {
        assert!(
            store
                .get_header_download_checkpoint()
                .await
                .unwrap()
                .is_none()
        );
        for height in [1, count / 2, count] {
            assert_eq!(
                store.get_canonical_block_hash(height).await.unwrap(),
                provider.get_canonical_block_hash(height).await.unwrap()
            );
        }
    }
    assert!(snap_sync::validate_state_root(store.clone(), root).await);
    assert!(snap_sync::validate_storage_root(store.clone(), root).await);
    assert!(snap_sync::validate_bytecodes(store, root));
    eprintln!(
        "validated accounts={n} root={root:?} sync_ms={}",
        elapsed.as_millis()
    );
}

pub(super) async fn connect_peers(
    provider: &Store,
    store: Store,
) -> (PeerHandler, Arc<Blockchain>) {
    // A single server cannot serve all 800 account ranges within one
    // rate-limit window. Share the same immutable pivot across six peers.
    let mut targets = Vec::new();
    for key in 1..=6 {
        let server = context(key, provider.clone());
        server.blockchain.set_synced();
        targets.push(server.local_node.clone());
        tokio::spawn(serve_p2p_requests(server));
    }
    let client = context(12, store);
    client.blockchain.set_state_sync_needs_trie_nodes(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let dial_start = Instant::now();
    let initiator = if std::env::var_os("SNAP_BENCH_AUTO_DIAL").is_some() {
        client
            .table
            .new_contacts(targets, crate::peer_table::DiscoveryProtocol::Discv4)
            .expect("seed candidates");
        RLPxInitiator::spawn(client.clone())
    } else {
        let actor = RLPxInitiator::spawn(client.clone());
        for target in targets {
            actor.initiate(target).expect("dial");
        }
        actor
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while client.table.peer_count().await.expect("peer count") < 6 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("connect");
    eprintln!("connected=6 dial_us={}", dial_start.elapsed().as_micros());
    (PeerHandler::new(client.table, initiator), client.blockchain)
}

/// Time the production snap header download, including sync head resolution.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "loopback header download performance benchmark"]
async fn snap_header_loopback() {
    const COUNT: u64 = 32_000;
    let mut genesis = Genesis::try_from(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/genesis/l1.json"
    )))
    .expect("genesis");
    genesis.alloc.clear();
    let mut provider = Store::new("", EngineType::InMemory).expect("provider");
    let mut client = Store::new("", EngineType::InMemory).expect("client");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");
    client
        .add_initial_state(genesis.clone())
        .await
        .expect("client genesis");
    let mut header = genesis.get_block().header;
    let headers: Vec<_> = (1..=COUNT)
        .map(|number| {
            header.parent_hash = header.hash();
            header.number = number;
            header.timestamp += 12;
            header.hash = Default::default();
            header.clone()
        })
        .collect();
    let head = header.hash();
    let hashes = headers.iter().map(|h| (h.number, h.hash())).collect();
    provider.add_block_headers(headers).await.expect("headers");
    provider
        .forkchoice_update(hashes, COUNT, head, None, None)
        .await
        .expect("forkchoice");
    let (mut peers, _) = connect_peers(&provider, client).await;
    let start = Instant::now();
    let received = tokio::time::timeout(
        Duration::from_secs(30),
        peers.request_block_headers(1, head),
    )
    .await
    .expect("timeout")
    .expect("request")
    .expect("headers");
    let micros = start.elapsed().as_micros();
    assert_eq!(received.len() as u64, COUNT);
    assert_eq!(received.last().expect("last header").hash(), head);
    assert!(received.windows(2).all(|w| w[0].hash() == w[1].parent_hash));
    eprintln!(
        "headers={COUNT} elapsed_us={micros} selections={}",
        crate::peer_table::SELECTIONS.load(std::sync::atomic::Ordering::Relaxed)
    );
}

/// Time only the production snap/2 reconstruction from downloaded flat state.
/// Use the snap/1 benchmark's roots as independent checks on storage and accounts.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "snap/2 reconstruction performance benchmark"]
async fn snap2_reconstruction() {
    use super::snap2::{FlatState, reconstruct_and_verify};
    use crate::utils::{dump_accounts_to_file, dump_storages_to_file};
    use ethrex_common::{
        constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
        types::{AccountState, BlockHeader},
        utils::keccak,
    };
    for (n, skewed, expected) in [
        (
            250_000,
            false,
            "0x82df71940d3c50515e43ed936e28c0b197679db6ae4ed0328de9d53d7c79c85a",
        ),
        (
            100_000,
            true,
            "0x0467d96ab81e9eb13aeff67613b152a854d6ac8e154c934d4707d51bb8d36594",
        ),
    ] {
        let mut accounts = Vec::new();
        let mut slots = Vec::new();
        for i in 1..=n {
            let key = keccak(Address::from_low_u64_be(i));
            let (count, code) = contract(i, skewed);
            accounts.push((
                key,
                AccountState {
                    nonce: 1,
                    balance: U256::from(i),
                    // Reconstruction must derive each storage root from its slots.
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: code.map(keccak).unwrap_or(*EMPTY_KECCAK_HASH),
                },
            ));
            if count > 0 {
                slots.push(crate::utils::AccountsWithStorage {
                    accounts: vec![key],
                    storages: (1..=count)
                        .map(|j| (keccak(U256::from(j).to_big_endian()), U256::from(i + j)))
                        .collect(),
                });
            }
        }
        let dir = tempfile::tempdir().expect("flat state directory");
        let flat = FlatState::open(dir.path()).expect("flat state");
        let chunks = tempfile::tempdir_in(dir.path()).expect("account chunks");
        dump_accounts_to_file(&chunks.path().join("accounts.rlp"), accounts).expect("accounts");
        flat.absorb_account_chunks(chunks.path())
            .await
            .expect("ingest accounts");
        let chunks = tempfile::tempdir_in(dir.path()).expect("storage chunks");
        dump_storages_to_file(&chunks.path().join("slots.rlp"), slots).expect("slots");
        flat.absorb_storage_chunks(chunks.path())
            .await
            .expect("ingest slots");
        let pivot = BlockHeader {
            state_root: expected.parse().expect("fixture root"),
            ..Default::default()
        };
        for run in 1..=5 {
            let db = tempfile::tempdir().expect("client directory");
            let store =
                Store::new(db.path().join("client"), EngineType::EthrexDbPureRust).expect("client");
            let start = Instant::now();
            reconstruct_and_verify(&store, &flat, &pivot)
                .await
                .expect("reconstruct");
            let ms = start.elapsed().as_millis();
            assert!(snap_sync::validate_state_root(store.clone(), pivot.state_root).await);
            assert!(snap_sync::validate_storage_root(store, pivot.state_root).await);
            eprintln!("accounts={n} run={run} root={expected} reconstruction_ms={ms}");
        }
        flat.destroy().await.expect("remove flat state");
    }
}
