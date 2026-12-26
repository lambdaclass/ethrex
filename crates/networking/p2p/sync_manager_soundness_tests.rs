use super::*;

#[tokio::test]
async fn payload_download_hint_cannot_supersede_active_explicit_fcu_target() {
    use crate::{
        network::P2PContext,
        peer_handler::PeerHandler,
        peer_table::{PeerTableServer, TARGET_PEERS},
        rlpx::initiator::RLPxInitiator,
        types::{NetworkConfig, Node},
    };
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;

    let store = Store::new("", EngineType::InMemory).expect("in-memory store");
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store.clone());
    let local_node = Node::new(
        "127.0.0.1".parse().expect("valid address"),
        30303,
        30303,
        Default::default(),
    );
    let p2p_ctx = P2PContext::new(
        local_node.clone(),
        NetworkConfig::from_node(&local_node),
        TaskTracker::default(),
        SecretKey::from_byte_array(&[0xcd; 32]).expect("valid secret key"),
        peer_table.clone(),
        store.clone(),
        blockchain.clone(),
        String::new(),
        None,
        1000,
        100.0,
    )
    .expect("p2p context");
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_ctx));
    let peer_handler_clone = peer_handler.clone();
    let cancel_token = CancellationToken::new();
    cancel_token.cancel(); // prevent spawned cycles from spinning on empty peers
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = SyncManager::new(
        peer_handler,
        &SyncMode::Full,
        cancel_token,
        blockchain,
        store.clone(),
        dir.path().to_path_buf(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        TaskTracker::new(),
    )
    .await;

    let fcu_a = H256::repeat_byte(0xaa);
    let hint_b = H256::repeat_byte(0xbb);
    let fcu_c = H256::repeat_byte(0xcc);

    // Explicit FCU target A takes ownership and is immediately visible to snap pivot selection.
    assert!(manager.set_head(fcu_a, true));
    let state_after_a = **manager.fcu_head.load();
    assert_eq!(state_after_a.head, fcu_a);
    assert!(state_after_a.is_explicit_fcu);
    assert_eq!(
        peer_handler_clone
            .shared_sync_target
            .get()
            .expect("shared sync target bound")
            .load()
            .head,
        fcu_a
    );

    // Repeated identical explicit FCU A at the same epoch MUST deduplicate `rev` (so an
    // in-flight walk or unrecoverable-state check is never discarded as superseded) while
    // returning `true` to wake an idle syncer.
    let active_guard = crate::sync::SyncTargetGuard::with_shared_target(
        state_after_a.epoch,
        state_after_a.rev,
        fcu_a,
        true,
        manager.fcu_head.clone(),
    );
    assert!(manager.set_head(fcu_a, true));
    assert_eq!(**manager.fcu_head.load(), state_after_a);
    assert!(manager.retry_requested.load(Ordering::Acquire));
    // Simulate the sync loop consuming the retry flag before testing an unrelated hint.
    manager.retry_requested.store(false, Ordering::Release);
    {
        let fcu_guard = store.lock_fcu().await;
        assert!(!active_guard.is_replaced_under_fcu_lock(&store, &fcu_guard));
    }

    // Unrelated missing-parent `newPayload` hint B MUST NOT overwrite, bump rev, or wake
    // while explicit FCU A is active at the same FCU epoch.
    assert!(!manager.set_head(hint_b, false));
    let state_after_hint = **manager.fcu_head.load();
    assert_eq!(state_after_hint, state_after_a);
    assert!(!manager.retry_requested.load(Ordering::Acquire));

    // Late matching missing-parent `newPayload` hint for A MUST preserve explicit ownership
    // and `rev`, set `retry_requested`, and return `true` so an idle syncer restarts.
    assert!(manager.set_head(fcu_a, false));
    assert_eq!(**manager.fcu_head.load(), state_after_a);
    assert!(manager.retry_requested.load(Ordering::Acquire));

    // A newer explicit FCU target C DOES supersede A cleanly and clears `retry_requested`.
    assert!(manager.set_head(fcu_c, true));
    let state_after_c = **manager.fcu_head.load();
    assert_eq!(state_after_c.head, fcu_c);
    assert!(state_after_c.rev > state_after_a.rev);
    assert!(state_after_c.is_explicit_fcu);
    assert!(!manager.retry_requested.load(Ordering::Acquire));
    assert_eq!(
        peer_handler_clone
            .shared_sync_target
            .get()
            .unwrap()
            .load()
            .head,
        fcu_c
    );

    // Once cleared by a settled authoritative FCU, a fresh download hint B is accepted again.
    manager.clear_sync_target();
    assert!(manager.set_head(hint_b, false));
    let state_after_clear_hint = **manager.fcu_head.load();
    assert_eq!(state_after_clear_hint.head, hint_b);
    assert!(!state_after_clear_hint.is_explicit_fcu);

    // Simulate an authoritative FCU commit bumping `fcu_epoch` to `E + 1`, followed by a
    // concurrent missing-parent `newPayload` registering a hint at `E + 1` BEFORE the FCU
    // continuation runs `clear_superseded_sync_target()`:
    // - A pre-commit target (at epoch `E < E + 1`) IS cleared.
    store.bump_fcu_epoch();
    manager.clear_superseded_sync_target();
    assert!(manager.get_last_fcu_head().is_zero());

    // - A post-commit hint registered at epoch `E + 1` MUST be preserved!
    let post_commit_hint = H256::repeat_byte(0xdd);
    assert!(manager.set_head(post_commit_hint, false));
    manager.clear_superseded_sync_target();
    assert_eq!(manager.get_last_fcu_head(), post_commit_hint);
}

#[tokio::test]
async fn fresh_snap_configured_store_allows_direct_first_block_canonicalization() {
    use crate::{
        network::P2PContext,
        peer_handler::PeerHandler,
        peer_table::{PeerTableServer, TARGET_PEERS},
        rlpx::initiator::RLPxInitiator,
        types::{NetworkConfig, Node},
    };
    use ethrex_blockchain::fork_choice::apply_fork_choice;
    use ethrex_common::types::{Block, BlockBody, BlockHeader, Genesis};
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let b1_header = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        ..Default::default()
    };
    let b1_hash = b1_header.hash();
    store
        .add_block(Block::new(b1_header, BlockBody::default()))
        .await
        .expect("add b1");

    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store.clone());
    let local_node = Node::new(
        "127.0.0.1".parse().expect("valid address"),
        30303,
        30303,
        Default::default(),
    );
    let p2p_ctx = P2PContext::new(
        local_node.clone(),
        NetworkConfig::from_node(&local_node),
        TaskTracker::default(),
        SecretKey::from_byte_array(&[0xcd; 32]).expect("valid secret key"),
        peer_table.clone(),
        store.clone(),
        blockchain.clone(),
        String::new(),
        None,
        1000,
        100.0,
    )
    .expect("p2p context");
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_ctx));
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();
    let dir = tempfile::tempdir().expect("tempdir");

    // Fresh P2P-enabled L2 sequencer configured with `SyncMode::Snap` (idle, no Snap cycle
    // running): configured mode is Snap, active Snap flag is false, and direct
    // `apply_fork_choice` MUST canonicalize block #1 cleanly.
    let manager = SyncManager::new(
        peer_handler,
        &SyncMode::Snap,
        cancel_token,
        blockchain,
        store.clone(),
        dir.path().to_path_buf(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        TaskTracker::new(),
    )
    .await;
    assert_eq!(manager.sync_mode(), SyncMode::Snap);
    assert!(!store.is_snap_sync_active());

    let head = apply_fork_choice(&store, b1_hash, H256::zero(), H256::zero(), None)
        .await
        .expect("fresh L2 sequencer must canonicalize block #1 with SyncMode::Snap configured");
    assert_eq!(head.number, 1);
    assert_eq!(store.get_latest_block_number().unwrap(), 1);

    // Verify terminal `max_reorg_depth` rejection persists across idle periods:
    // identical repeated explicit FCUs are suppressed until target or FCU epoch changes.
    let rejected_head = H256::from_low_u64_be(0xdead_beef);
    assert!(manager.set_head(rejected_head, true));
    let rejected_rev = manager.fcu_head.load().rev;
    // Transient failure (reorg_rejected_rev unset) still wakes on identical explicit FCU.
    assert!(manager.set_head(rejected_head, true));
    // Terminal rejection suppresses identical repeated explicit FCU.
    manager
        .reorg_rejected_rev
        .store(rejected_rev, Ordering::Release);
    assert!(
        !manager.set_head(rejected_head, true),
        "repeated identical explicit FCU must be suppressed after terminal reorg rejection"
    );
    // A different target head advances `rev` and resumes waking normally.
    let replacement_head = H256::from_low_u64_be(0xcafe_babe);
    assert!(manager.set_head(replacement_head, true));
    assert_ne!(manager.fcu_head.load().rev, rejected_rev);

    // Verify `sync_mode()` reports `SyncMode::Snap` during Full->Snap preflight
    // (`snap_enabled == false`, `store.is_snap_sync_active() == true`), blocking
    // `newPayload` execution before destructive invalidation runs.
    manager.disable_snap();
    assert_eq!(manager.sync_mode(), SyncMode::Full);
    store.set_snap_sync_active(true);
    assert_eq!(manager.sync_mode(), SyncMode::Snap);
    store.set_snap_sync_active(false);
    assert_eq!(manager.sync_mode(), SyncMode::Full);
}

#[test]
fn a_full_sync_never_needs_trie_nodes() {
    assert!(!state_sync_needs_trie_nodes(
        false,
        crate::sync::SnapVersion::Auto,
        &trie_node_dependency_tests::config_with_amsterdam_at(None),
        1_000
    ));
}

#[tokio::test]
async fn witness_sync_mode_reports_witness_and_triggers_handoff_on_disable_snap() {
    use crate::{
        network::P2PContext,
        peer_handler::PeerHandler,
        peer_table::{PeerTableServer, TARGET_PEERS},
        rlpx::initiator::RLPxInitiator,
        types::{NetworkConfig, Node},
    };
    use ethrex_blockchain::witness_sync::{WitnessSyncConfig, WitnessSyncCoordinator};
    use ethrex_common::types::Genesis;
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let coordinator = Arc::new(WitnessSyncCoordinator::new(
        store.get_chain_config(),
        WitnessSyncConfig::default(),
    ));
    blockchain
        .enable_witness_sync(Arc::clone(&coordinator))
        .expect("enable witness sync");
    assert!(coordinator.is_stateless_live());

    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store.clone());
    let local_node = Node::new(
        "127.0.0.1".parse().expect("valid address"),
        30306,
        30306,
        Default::default(),
    );
    let p2p_ctx = P2PContext::new(
        local_node.clone(),
        NetworkConfig::from_node(&local_node),
        TaskTracker::default(),
        SecretKey::from_byte_array(&[0xdf; 32]).expect("valid secret key"),
        peer_table.clone(),
        store.clone(),
        blockchain.clone(),
        String::new(),
        None,
        1000,
        100.0,
    )
    .expect("p2p context");
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_ctx));
    let cancel_token = CancellationToken::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let tracker = TaskTracker::new();

    let manager = SyncManager::new(
        peer_handler,
        &SyncMode::Witness,
        cancel_token.clone(),
        blockchain.clone(),
        store.clone(),
        dir.path().to_path_buf(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        tracker.clone(),
    )
    .await;

    // On a fresh unsynced store, SyncManager reports SyncMode::Witness and keeps witness mode live.
    assert_eq!(manager.sync_mode(), SyncMode::Witness);
    assert!(coordinator.is_stateless_live());

    // Once background snap sync completes (`complete_snap_to_full_transition`), SyncManager
    // transitions to Full and notifies the FCU-serialized watcher to complete handoff cleanly.
    crate::sync::complete_snap_to_full_transition(&manager.snap_enabled, None, &store, &blockchain);
    assert_eq!(manager.sync_mode(), SyncMode::Full);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while coordinator.is_stateless_live() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("FCU-serialized watcher must complete witness handoff after transition");
    assert!(blockchain.active_witness_sync().is_none());

    cancel_token.cancel();
    tracker.close();
    tracker.wait().await;
}

#[tokio::test]
async fn witness_sync_deferred_handoff_auto_completes_on_canonical_commit_watcher() {
    use crate::{
        network::P2PContext,
        peer_handler::PeerHandler,
        peer_table::{PeerTableServer, TARGET_PEERS},
        rlpx::initiator::RLPxInitiator,
        types::{NetworkConfig, Node},
    };
    use bytes::Bytes;
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_blockchain::witness_sync::{
        WitnessSyncConfig, WitnessSyncCoordinator, WitnessSyncPhase,
    };
    use ethrex_common::Address;
    use ethrex_common::types::{
        ChainConfig, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
    };
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;

    let genesis = Genesis {
        config: ChainConfig {
            chain_id: 1,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            merge_netsplit_block: Some(0),
            shanghai_time: Some(0),
            cancun_time: Some(0),
            terminal_total_difficulty: Some(ethrex_common::U256::zero()),
            terminal_total_difficulty_passed: true,
            ..Default::default()
        },
        gas_limit: DEFAULT_BUILDER_GAS_CEIL,
        timestamp: 1_700_000_000,
        ..Default::default()
    };

    // Produce block #1 and its verified witness on an independent producer chain.
    let mut producer_store = Store::new("", EngineType::InMemory).expect("producer store");
    producer_store
        .add_initial_state(genesis.clone())
        .await
        .expect("producer genesis");
    let producer_bc = Arc::new(Blockchain::default_with_store(producer_store.clone()));
    let g0 = producer_store.get_block_header(0).unwrap().unwrap();
    let args = BuildPayloadArgs {
        parent: g0.hash(),
        timestamp: g0.timestamp + 12,
        fee_recipient: Address::repeat_byte(0x01),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, &producer_store, Bytes::new()).expect("create payload");
    let b1 = producer_bc
        .build_payload_with_transactions(template, Vec::new())
        .expect("build payload")
        .payload;
    producer_bc.add_block(b1.clone()).expect("producer add b1");
    ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg(
        &producer_bc,
        b1.hash(),
        H256::zero(),
        H256::zero(),
    )
    .await
    .expect("producer fcu b1");
    let w1 = producer_bc
        .generate_witness_for_blocks(std::slice::from_ref(&b1))
        .await
        .expect("witness b1");

    // Follower starts at genesis with WitnessSyncCoordinator live at block #1.
    let mut store = Store::new("", EngineType::InMemory).expect("follower store");
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("follower genesis");
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let coordinator = Arc::new(WitnessSyncCoordinator::new(
        genesis.config,
        WitnessSyncConfig::default(),
    ));
    blockchain
        .enable_witness_sync(Arc::clone(&coordinator))
        .expect("enable witness sync");
    coordinator
        .validate_and_apply_witness_block(&b1, w1, ethrex_crypto::native_crypto_arc())
        .expect("validate b1 statelessly");

    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store.clone());
    let local_node = Node::new(
        "127.0.0.1".parse().expect("valid address"),
        30307,
        30307,
        Default::default(),
    );
    let p2p_ctx = P2PContext::new(
        local_node.clone(),
        NetworkConfig::from_node(&local_node),
        TaskTracker::default(),
        SecretKey::from_byte_array(&[0xe1; 32]).expect("valid secret key"),
        peer_table.clone(),
        store.clone(),
        blockchain.clone(),
        String::new(),
        None,
        1000,
        100.0,
    )
    .expect("p2p context");
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_ctx));
    let cancel_token = CancellationToken::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let tracker = TaskTracker::new();

    let manager = SyncManager::new(
        peer_handler,
        &SyncMode::Witness,
        cancel_token.clone(),
        blockchain.clone(),
        store.clone(),
        dir.path().to_path_buf(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        tracker.clone(),
    )
    .await;

    // Trigger Snap->Full completion while follower store is still at genesis (0 < witness head 1).
    // Handoff must defer and arm `handoff_pending`.
    crate::sync::complete_snap_to_full_transition(&manager.snap_enabled, None, &store, &blockchain);
    // Let the watcher consume the initial `arm_handoff_pending()` notification and complete its
    // behind-head probe BEFORE committing block #1 so the subsequent handoff is genuinely driven
    // by `Store::canonical_commit_changes()` (P2-R6-03).
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(20),
            coordinator.handoff_notify().notified(),
        )
        .await
        .is_err(),
        "initial handoff_notify permit must already be consumed by the watcher before commit"
    );
    assert!(coordinator.is_stateless_live());
    assert!(coordinator.is_handoff_pending());

    // Now commit block #1 directly to `store` (bypassing `apply_fork_choice_with_deep_reorg` to
    // prove `SyncManager`'s `canonical_commit_changes()` watcher drives deferred handoff on its own!).
    blockchain.add_block(b1.clone()).expect("follower add b1");
    store
        .forkchoice_update(vec![(1, b1.hash())], 1, b1.hash(), None, None)
        .await
        .expect("direct store canonical commit");

    // Wait briefly for the `canonical_commit_changes()` watcher task to complete the handoff.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while coordinator.is_stateless_live() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("canonical_commit_changes watcher must complete deferred witness handoff");

    assert!(!coordinator.is_handoff_pending());
    assert!(blockchain.active_witness_sync().is_none());
    assert_eq!(
        coordinator.phase(),
        WitnessSyncPhase::HandedOff {
            handoff_block_number: 1,
            handoff_block_hash: b1.hash(),
            handoff_state_root: b1.header.state_root,
        }
    );

    cancel_token.cancel();
    tracker.close();
    tracker.wait().await;
}

#[tokio::test]
async fn witness_sync_handoff_notify_completes_even_when_armed_after_final_commit() {
    use crate::{
        network::P2PContext,
        peer_handler::PeerHandler,
        peer_table::{PeerTableServer, TARGET_PEERS},
        rlpx::initiator::RLPxInitiator,
        types::{NetworkConfig, Node},
    };
    use bytes::Bytes;
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_blockchain::witness_sync::{
        WitnessSyncConfig, WitnessSyncCoordinator, WitnessSyncPhase,
    };
    use ethrex_common::Address;
    use ethrex_common::types::{
        ChainConfig, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
    };
    use ethrex_storage::api::{
        StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
    };
    use ethrex_storage::backend::in_memory::InMemoryBackend;
    use ethrex_storage::error::StoreError;
    use secp256k1::SecretKey;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct FlakyWalBackend {
        inner: InMemoryBackend,
        fail_wal: Arc<AtomicBool>,
    }

    impl StorageBackend for FlakyWalBackend {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }
        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            self.inner.begin_read()
        }
        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
            self.inner.begin_write()
        }
        fn begin_locked(
            &self,
            table_name: &'static str,
        ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError> {
            self.inner.begin_locked(table_name)
        }
        fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }
        fn sync_wal(&self) -> Result<(), StoreError> {
            if self.fail_wal.load(Ordering::Acquire) {
                Err(StoreError::Custom("injected WAL sync failure".to_string()))
            } else {
                Ok(())
            }
        }
    }

    let genesis = Genesis {
        config: ChainConfig {
            chain_id: 1,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            merge_netsplit_block: Some(0),
            shanghai_time: Some(0),
            cancun_time: Some(0),
            terminal_total_difficulty: Some(ethrex_common::U256::zero()),
            terminal_total_difficulty_passed: true,
            ..Default::default()
        },
        gas_limit: DEFAULT_BUILDER_GAS_CEIL,
        timestamp: 1_700_000_000,
        ..Default::default()
    };

    let fail_wal = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(FlakyWalBackend {
        inner: InMemoryBackend::open().expect("in-memory backend"),
        fail_wal: Arc::clone(&fail_wal),
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = Store::from_backend_for_test(backend, dir.path()).expect("store");
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let coordinator = Arc::new(WitnessSyncCoordinator::new(
        genesis.config,
        WitnessSyncConfig::default(),
    ));
    blockchain
        .enable_witness_sync(Arc::clone(&coordinator))
        .expect("enable witness sync");

    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store.clone());
    let local_node = Node::new(
        "127.0.0.1".parse().expect("valid address"),
        30308,
        30308,
        Default::default(),
    );
    let p2p_ctx = P2PContext::new(
        local_node.clone(),
        NetworkConfig::from_node(&local_node),
        TaskTracker::default(),
        SecretKey::from_byte_array(&[0xe2; 32]).expect("valid secret key"),
        peer_table.clone(),
        store.clone(),
        blockchain.clone(),
        String::new(),
        None,
        1000,
        100.0,
    )
    .expect("p2p context");
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_ctx));
    let cancel_token = CancellationToken::new();
    let tracker = TaskTracker::new();

    let manager = SyncManager::new(
        peer_handler,
        &SyncMode::Witness,
        cancel_token.clone(),
        blockchain.clone(),
        store.clone(),
        dir.path().to_path_buf(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        tracker.clone(),
    )
    .await;

    // Produce & commit block #1 BEFORE arming `handoff_pending` so NO further commits will arrive.
    let g0 = store.get_block_header(0).unwrap().unwrap();
    let args = BuildPayloadArgs {
        parent: g0.hash(),
        timestamp: g0.timestamp + 12,
        fee_recipient: Address::repeat_byte(0x01),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, &store, Bytes::new()).expect("template");
    let b1 = blockchain
        .build_payload_with_transactions(template, Vec::new())
        .expect("build b1")
        .payload;
    blockchain.add_block(b1.clone()).expect("add b1");
    store
        .forkchoice_update(vec![(1, b1.hash())], 1, b1.hash(), None, None)
        .await
        .expect("commit b1");
    let w1 = blockchain
        .generate_witness_for_blocks(std::slice::from_ref(&b1))
        .await
        .expect("witness b1");
    coordinator
        .validate_and_apply_witness_block(&b1, w1, ethrex_crypto::native_crypto_arc())
        .expect("validate b1");

    // Let the watcher drain the earlier commit while `handoff_pending == false`.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(coordinator.is_stateless_live());

    // Latch REAL `pending_canonical_wal_sync = true` via injected `sync_wal()` failure (P2-R4-03).
    fail_wal.store(true, Ordering::Release);
    assert!(store.confirm_canonical_wal_sync().is_err());
    assert!(
        store.is_canonical_wal_sync_pending(),
        "real WAL failure must latch pending_canonical_wal_sync"
    );

    // Allow WAL retry to succeed and execute the REAL production helper
    // `finalize_pending_canonical_wal_and_notify`. Hold inside `on_wal_synced` while the WAL latch
    // is still set so the watcher deterministically consumes the initial notification and defers,
    // proving the post-clear wakeup completes handoff with zero further commits!
    fail_wal.store(false, Ordering::Release);
    let snap_enabled_cb = manager.snap_enabled.clone();
    let store_cb = store.clone();
    let bc_cb = blockchain.clone();
    let finalized = crate::sync::finalize_pending_canonical_wal_and_notify(
        store.clone(),
        None,
        Some(blockchain.clone()),
        move || {
            crate::sync::complete_snap_to_full_transition(
                &snap_enabled_cb,
                None,
                &store_cb,
                &bc_cb,
            );
            std::thread::sleep(std::time::Duration::from_millis(80));
            assert!(
                store_cb.is_canonical_wal_sync_pending(),
                "WAL latch must still be set during on_wal_synced"
            );
            assert!(
                bc_cb
                    .active_witness_sync()
                    .is_some_and(|ws| ws.is_stateless_live() && ws.is_handoff_pending()),
                "watcher must defer while real WAL latch is still held"
            );
        },
    )
    .await
    .expect("finalize_pending_canonical_wal_and_notify must succeed");
    assert!(finalized);
    assert!(!store.is_canonical_wal_sync_pending());

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while coordinator.is_stateless_live() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(
        "production post-clear handoff_notify must wake watcher and complete handoff without another commit",
    );

    assert_eq!(
        coordinator.phase(),
        WitnessSyncPhase::HandedOff {
            handoff_block_number: 1,
            handoff_block_hash: b1.hash(),
            handoff_state_root: b1.header.state_root,
        }
    );

    cancel_token.cancel();
    tracker.close();
    tracker.wait().await;
}

/// Verifies that `SyncManager`'s witness watcher cancels immediately even while `Store::lock_fcu()`
/// is held by another task (P2-R4-04).
#[tokio::test]
async fn witness_handoff_watcher_cancels_promptly_while_fcu_lock_is_held() {
    use crate::{
        network::P2PContext,
        peer_handler::PeerHandler,
        peer_table::{PeerTableServer, TARGET_PEERS},
        rlpx::initiator::RLPxInitiator,
        types::{NetworkConfig, Node},
    };
    use ethrex_blockchain::witness_sync::{WitnessSyncConfig, WitnessSyncCoordinator};
    use ethrex_common::types::{ChainConfig, DEFAULT_BUILDER_GAS_CEIL, Genesis};
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;

    let genesis = Genesis {
        config: ChainConfig {
            chain_id: 1,
            terminal_total_difficulty: Some(ethrex_common::U256::zero()),
            terminal_total_difficulty_passed: true,
            shanghai_time: Some(0),
            cancun_time: Some(0),
            ..Default::default()
        },
        gas_limit: DEFAULT_BUILDER_GAS_CEIL,
        timestamp: 1_700_000_000,
        ..Default::default()
    };

    let mut store = Store::new("", EngineType::InMemory).expect("store");
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let coordinator = Arc::new(WitnessSyncCoordinator::new(
        genesis.config,
        WitnessSyncConfig::default(),
    ));
    blockchain
        .enable_witness_sync(Arc::clone(&coordinator))
        .expect("enable witness sync");

    let peer_table = PeerTableServer::spawn(H256::random(), TARGET_PEERS, store.clone());
    let local_node = Node::new(
        "127.0.0.1".parse().expect("valid address"),
        30309,
        30309,
        Default::default(),
    );
    let p2p_ctx = P2PContext::new(
        local_node.clone(),
        NetworkConfig::from_node(&local_node),
        TaskTracker::default(),
        SecretKey::from_byte_array(&[0xe3; 32]).expect("valid secret key"),
        peer_table.clone(),
        store.clone(),
        blockchain.clone(),
        String::new(),
        None,
        1000,
        100.0,
    )
    .expect("p2p context");
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_ctx));
    let cancel_token = CancellationToken::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let tracker = TaskTracker::new();

    let _manager = SyncManager::new(
        peer_handler,
        &SyncMode::Witness,
        cancel_token.clone(),
        blockchain.clone(),
        store.clone(),
        dir.path().to_path_buf(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        tracker.clone(),
    )
    .await;

    // Hold the FCU lock continuously, arm handoff_pending so the watcher blocks awaiting
    // `store.lock_fcu().await`, then cancel and assert prompt shutdown while `_fcu_guard` is held.
    let _fcu_guard = store.lock_fcu().await;
    blockchain.notify_witness_handoff_ready();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    cancel_token.cancel();
    tracker.close();
    tokio::time::timeout(std::time::Duration::from_secs(2), tracker.wait())
        .await
        .expect("watcher must cancel promptly even while Store::lock_fcu() is held");
}
