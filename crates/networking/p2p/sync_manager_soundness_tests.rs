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

/// A side chain with a block whose header commits to an undecodable body can be replayed up to
/// that block only: its fetch SHALL store the bodies before it, and none from it on. It SHALL
/// record nothing as invalid, since the block before it was not executed.
#[tokio::test]
async fn side_chain_bodies_are_stored_up_to_an_undecodable_one() {
    use crate::scripted_peer::{connect, encoded_body, handler, headers_committing_to};
    use ethrex_storage::EngineType;

    let store = Store::new("", EngineType::InMemory).expect("in-memory store");
    let blockchain = Blockchain::default_with_store(store.clone());
    let blocks = [vec![], vec![vec![0x05, 0xc0]], vec![]];
    let headers = headers_committing_to(&blocks);
    let hashes: Vec<H256> = headers.iter().map(|header| header.hash()).collect();
    store
        .add_block_headers(headers.clone())
        .await
        .expect("headers");
    let peers = handler(&store);
    connect(&peers, &store, 1, vec![], move |_| {
        blocks.iter().map(|block| encoded_body(block)).collect()
    })
    .await;

    let fetched = super::fetch_and_store_bodies(&peers, &blockchain, &hashes, hashes[2])
        .await
        .expect("the peer answers");
    let BodyFetch::InvalidBlock(invalid) = fetched else {
        panic!("{fetched:?}");
    };
    assert_eq!(*invalid.header, headers[1]);
    for (position, hash) in hashes.into_iter().enumerate() {
        let body = store.get_block_body_by_hash(hash).await.unwrap();
        assert_eq!(body.is_some(), position == 0);
        assert_eq!(blockchain.is_undecodable(hash), position == 1);
        assert_eq!(store.get_latest_valid_ancestor(hash).await.unwrap(), None);
    }
}
