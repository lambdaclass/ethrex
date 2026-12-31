use super::*;
use ethrex_storage::EngineType;

#[tokio::test]
async fn competing_target_blocks_superseded_snap_pivot_and_clears_checkpoint() {
    use crate::sync::full::SyncTargetGuard;
    use crate::sync_manager::SyncTargetState;
    use bytes::Bytes;
    use ethrex_common::types::{Block, BlockBody, Genesis};

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let pivot_a = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        extra_data: Bytes::from(vec![0xaa]),
        ..Default::default()
    };
    let target_a2 = BlockHeader {
        parent_hash: pivot_a.hash(),
        number: 2,
        state_root: genesis.state_root,
        timestamp: pivot_a.timestamp + 12,
        extra_data: Bytes::from(vec![0xa2]),
        ..Default::default()
    };
    let competing_b = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        extra_data: Bytes::from(vec![0xbb]),
        ..Default::default()
    };
    store
        .add_block_headers(vec![
            pivot_a.clone(),
            target_a2.clone(),
            competing_b.clone(),
        ])
        .await
        .expect("store headers");
    store
        .set_header_download_checkpoint(pivot_a.hash())
        .await
        .expect("checkpoint");
    store.set_snap_sync_active(true);

    let epoch = store.fcu_epoch();
    let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 1,
        epoch,
        head: pivot_a.hash(),
        is_explicit_fcu: true,
    }));
    let guard = SyncTargetGuard::with_shared_target(epoch, 1, pivot_a.hash(), true, shared.clone());

    // Competing branch B supersedes pivot A at the same `fcu_epoch` (`rev = 2`).
    shared.store(Arc::new(SyncTargetState {
        rev: 2,
        epoch,
        head: competing_b.hash(),
        is_explicit_fcu: true,
    }));
    let published_stale = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &pivot_a,
        Block::new(pivot_a.clone(), BlockBody::default()),
        vec![(1, pivot_a.hash())],
        true,
        Some((1, pivot_a.hash())),
        Some((0, genesis.hash())),
        None,
    )
    .await
    .expect("competing pivot check");
    assert!(!published_stale);
    assert_eq!(store.get_latest_block_number().unwrap(), 0);
    assert!(
        store
            .get_header_download_checkpoint()
            .await
            .unwrap()
            .is_none(),
        "incompatible snap checkpoint must be cleared on competing supersession"
    );

    // Extending target A2 (`rev = 3`) positively proves ancestry to pivot A and publishes it!
    shared.store(Arc::new(SyncTargetState {
        rev: 3,
        epoch,
        head: target_a2.hash(),
        is_explicit_fcu: true,
    }));
    let published_ext = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &pivot_a,
        Block::new(pivot_a.clone(), BlockBody::default()),
        vec![(1, pivot_a.hash())],
        true,
        Some((1, pivot_a.hash())),
        Some((0, genesis.hash())),
        None,
    )
    .await
    .expect("extending pivot check");
    assert!(published_ext);
    assert_eq!(store.get_latest_block_number().unwrap(), 1);
    assert_eq!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(pivot_a.hash())
    );
    assert_eq!(
        store.fcu_epoch(),
        epoch,
        "snap pivot publication must not advance Engine API fcu_epoch"
    );
}

#[tokio::test]
async fn refreshed_pivot_above_target_and_inconclusive_and_mixed_branch_and_recovery_fallback() {
    use crate::sync::full::SyncTargetGuard;
    use crate::sync_manager::SyncTargetState;
    use bytes::Bytes;
    use ethrex_common::types::{Block, BlockBody, Genesis};

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();

    // Chain A: genesis -> a1 (height 1) -> p2 (height 2) -> b3 (height 3)
    let a1 = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        extra_data: Bytes::from(vec![0xa1]),
        ..Default::default()
    };
    let p2 = BlockHeader {
        parent_hash: a1.hash(),
        number: 2,
        state_root: genesis.state_root,
        timestamp: a1.timestamp + 12,
        extra_data: Bytes::from(vec![0xa2]),
        ..Default::default()
    };
    let b3 = BlockHeader {
        parent_hash: p2.hash(),
        number: 3,
        state_root: genesis.state_root,
        timestamp: p2.timestamp + 12,
        extra_data: Bytes::from(vec![0xa3]),
        ..Default::default()
    };
    // Fork C: genesis -> c1 (height 1) -> c2 (height 2)
    let c1 = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        extra_data: Bytes::from(vec![0xc1]),
        ..Default::default()
    };
    let c2 = BlockHeader {
        parent_hash: c1.hash(),
        number: 2,
        state_root: genesis.state_root,
        timestamp: c1.timestamp + 12,
        extra_data: Bytes::from(vec![0xc2]),
        ..Default::default()
    };
    store
        .add_block_headers(vec![
            a1.clone(),
            p2.clone(),
            b3.clone(),
            c1.clone(),
            c2.clone(),
        ])
        .await
        .expect("store headers");
    store.set_snap_sync_active(true);

    let epoch = store.fcu_epoch();
    // A -> B -> refreshed pivot P above A -> FCU back to A:
    // Cycle started with `target_head = a1` (`rev = 1`), advanced to `b3` (`rev = 2`),
    // refreshed pivot to `p2` (height 2, ABOVE `a1`!), then FCU returned to `a1` (`rev = 3`).
    let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 1,
        epoch,
        head: a1.hash(),
        is_explicit_fcu: true,
    }));
    let guard = SyncTargetGuard::with_shared_target(epoch, 1, a1.hash(), true, shared.clone());
    shared.store(Arc::new(SyncTargetState {
        rev: 2,
        epoch,
        head: b3.hash(),
        is_explicit_fcu: true,
    }));
    shared.store(Arc::new(SyncTargetState {
        rev: 3,
        epoch,
        head: a1.hash(),
        is_explicit_fcu: true,
    }));
    store
        .set_header_download_checkpoint(p2.hash())
        .await
        .expect("checkpoint p2");
    let published_above_target = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &p2,
        Block::new(p2.clone(), BlockBody::default()),
        vec![(2, p2.hash()), (1, a1.hash())],
        true,
        Some((2, p2.hash())),
        Some((0, genesis.hash())),
        None,
    )
    .await
    .expect("A->B->P->A check");
    assert!(
        !published_above_target,
        "refreshed pivot P above current FCU target A must be rejected"
    );
    assert_eq!(store.get_latest_block_number().unwrap(), 0);
    assert!(
        store
            .get_header_download_checkpoint()
            .await
            .unwrap()
            .is_none(),
        "proven above-target pivot must clear incompatible checkpoint"
    );

    // Inconclusive ancestry check (unknown/unpropagated target):
    // Must NOT publish AND must PRESERVE the valid Snap checkpoint!
    store
        .set_header_download_checkpoint(p2.hash())
        .await
        .expect("checkpoint p2 for inconclusive");
    shared.store(Arc::new(SyncTargetState {
        rev: 4,
        epoch,
        head: H256::repeat_byte(0xee), // unavailable header
        is_explicit_fcu: true,
    }));
    let published_inconclusive = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &p2,
        Block::new(p2.clone(), BlockBody::default()),
        vec![(2, p2.hash()), (1, a1.hash())],
        true,
        Some((2, p2.hash())),
        Some((0, genesis.hash())),
        None,
    )
    .await
    .expect("inconclusive check");
    assert!(!published_inconclusive);
    assert_eq!(
        store.get_header_download_checkpoint().await.unwrap(),
        Some(p2.hash()),
        "inconclusive ancestry check must preserve Snap checkpoint"
    );

    // Mixed-branch prefix `[(2, c2), (1, a1)]` where `c2.parent == c1 != a1`:
    // Must detect discontinuity, rebuild contiguous `[(2, c2), (1, c1)]`, and publish ONLY c1 -> c2!
    shared.store(Arc::new(SyncTargetState {
        rev: 5,
        epoch,
        head: c2.hash(),
        is_explicit_fcu: true,
    }));
    let published_rebuilt = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &c2,
        Block::new(c2.clone(), BlockBody::default()),
        vec![(2, c2.hash()), (1, a1.hash())], // intentionally mixed branch!
        false,
        None,
        None,
        None,
    )
    .await
    .expect("mixed-branch rebuild check");
    assert!(published_rebuilt);
    assert_eq!(store.get_latest_block_number().unwrap(), 2);
    assert_eq!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(c1.hash()),
        "rebuilt canonical mapping must replace old-branch parent a1 with c1"
    );
    assert_eq!(
        store.get_canonical_block_hash_sync(2).unwrap(),
        Some(c2.hash())
    );

    // `max_reorg_depth = Some(0)` enforcement during Snap publication:
    // With canonical head at `c2` (height 2), publishing competing branch `p2` (reorg depth
    // 2 > 0) MUST be blocked while `max_reorg_depth = Some(0)`.
    shared.store(Arc::new(SyncTargetState {
        rev: 6,
        epoch,
        head: p2.hash(),
        is_explicit_fcu: true,
    }));
    let blocked_by_reorg_limit = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &p2,
        Block::new(p2.clone(), BlockBody::default()),
        vec![(2, p2.hash()), (1, a1.hash())],
        true,
        Some((2, p2.hash())),
        Some((0, genesis.hash())),
        Some(0),
    )
    .await
    .expect("reorg limit check");
    assert!(
        !blocked_by_reorg_limit,
        "Snap publication must enforce configured max_reorg_depth = Some(0)"
    );
    assert_eq!(
        store.get_canonical_block_hash_sync(2).unwrap(),
        Some(c2.hash())
    );

    // State-recovery Snap suppresses FullSync fallback even when the old
    // canonical tip is still extendable, because the requested branch may diverge below
    // retained state.
    assert!(
        !should_fallback_to_full_sync(&store, true, 2, true).unwrap(),
        "state-recovery Snap must stay in recovery until publication succeeds"
    );
    // Normal non-recovery initial Snap still falls back on short chains when sync_head is found,
    // but a truncated prefix below MIN_FULL_BLOCKS without finding sync_head must NOT disable Snap.
    assert!(should_fallback_to_full_sync(&store, true, 2, false).unwrap());
    assert!(!should_fallback_to_full_sync(&store, false, 2, false).unwrap());

    // Single-pivot seeding when recovery target equals checkpoint/head height:
    let mut seeded_state = SnapBlockSyncState::new(store.clone());
    seeded_state.seed_single_pivot(&c2);
    assert_eq!(seeded_state.block_hashes, vec![c2.hash()]);
    assert_eq!(seeded_state.verified_tip, Some((2, c2.hash())));
    assert_eq!(seeded_state.verified_base_parent, Some((1, c1.hash())));
    assert!(seeded_state.verified_contiguous);
}

#[tokio::test]
async fn resumed_snap_checkpoint_beyond_65536_headers_rehydrates_and_publishes() {
    use crate::sync::full::SyncTargetGuard;
    use crate::sync_manager::SyncTargetState;
    use ethrex_common::types::{Block, BlockBody, Genesis};

    const CHAIN_LEN: u64 = 70_000;
    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();

    // Store 70,000 chained headers locally (exceeding the old 65,536 ceiling) while genesis
    // remains canonical at height 0, simulating a restart from header checkpoint 69,999.
    let mut headers = Vec::with_capacity(CHAIN_LEN as usize);
    let mut parent_hash = genesis.hash();
    let mut checkpoint_hash = genesis.hash();
    for num in 1..=CHAIN_LEN {
        let hdr = BlockHeader {
            parent_hash,
            number: num,
            state_root: genesis.state_root,
            timestamp: genesis.timestamp + num * 12,
            ..Default::default()
        };
        parent_hash = hdr.hash();
        if num == CHAIN_LEN - 1 {
            checkpoint_hash = parent_hash;
        }
        headers.push(hdr);
    }
    let pivot_header = headers.last().expect("pivot header").clone();
    store
        .add_block_headers(headers)
        .await
        .expect("store 70k headers");
    store
        .set_header_download_checkpoint(checkpoint_hash)
        .await
        .expect("write checkpoint");
    store.set_snap_sync_active(true);

    // Simulate post-restart `SnapBlockSyncState` containing ONLY the single newly downloaded
    // header `70_000` (with `verified_base_parent = (69_999, checkpoint_hash)`).
    let mut resumed_state = SnapBlockSyncState::new(store.clone());
    resumed_state.seed_single_pivot(&pivot_header);
    assert_eq!(resumed_state.block_hashes.len(), 1);

    let epoch = store.fcu_epoch();
    let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 1,
        epoch,
        head: pivot_header.hash(),
        is_explicit_fcu: true,
    }));
    let guard = SyncTargetGuard::with_shared_target(epoch, 1, pivot_header.hash(), true, shared);

    let published = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &pivot_header,
        Block::new(pivot_header.clone(), BlockBody::default()),
        resumed_state.numbers_and_hashes_for_pivot(&pivot_header),
        resumed_state.verified_contiguous,
        resumed_state.verified_tip,
        resumed_state.verified_base_parent,
        Some(0),
    )
    .await
    .expect("publish 70k resumed checkpoint");
    assert!(
        published,
        "resumed checkpoint > 65,536 headers must rehydrate locally and publish cleanly"
    );
    assert_eq!(store.get_latest_block_number().unwrap(), CHAIN_LEN);
    assert_eq!(
        store.get_canonical_block_hash_sync(CHAIN_LEN).unwrap(),
        Some(pivot_header.hash())
    );
    assert_eq!(
        store.get_canonical_block_hash_sync(CHAIN_LEN - 1).unwrap(),
        Some(checkpoint_hash)
    );
}

#[tokio::test]
async fn publish_snap_pivot_retires_stashed_accepted_and_marks_reorg_rejected() {
    use crate::sync::full::SyncTargetGuard;
    use crate::sync_manager::SyncTargetState;
    use ethrex_common::types::{Block, BlockBody, Genesis};

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();

    // Canonical chain: 0 -> A1 -> A2 -> A3
    let mut a_parent = genesis.hash();
    let mut a_headers = Vec::new();
    for num in 1..=3 {
        let hdr = BlockHeader {
            parent_hash: a_parent,
            number: num,
            state_root: genesis.state_root,
            timestamp: genesis.timestamp + num * 12,
            extra_data: bytes::Bytes::from_static(b"chain-a"),
            ..Default::default()
        };
        a_parent = hdr.hash();
        a_headers.push(hdr);
    }
    for hdr in &a_headers {
        store
            .add_block(Block::new(hdr.clone(), BlockBody::default()))
            .await
            .unwrap();
    }
    let a_chain: Vec<(u64, H256)> = a_headers
        .iter()
        .rev()
        .map(|h| (h.number, h.hash()))
        .collect();
    let a3 = a_headers.last().unwrap().clone();
    store
        .forkchoice_update(a_chain, a3.number, a3.hash(), None, None)
        .await
        .unwrap();

    // Competing fork from genesis: 0 -> B1 -> B2 -> B3 -> B4 (reorg depth = 3)
    let mut b_parent = genesis.hash();
    let mut b_headers = Vec::new();
    for num in 1..=4 {
        let hdr = BlockHeader {
            parent_hash: b_parent,
            number: num,
            state_root: genesis.state_root,
            timestamp: genesis.timestamp + num * 12,
            extra_data: bytes::Bytes::from_static(b"chain-b"),
            ..Default::default()
        };
        b_parent = hdr.hash();
        b_headers.push(hdr);
    }
    store.add_block_headers(b_headers.clone()).await.unwrap();
    let b4 = b_headers.last().unwrap().clone();
    let b_chain: Vec<(u64, H256)> = b_headers
        .iter()
        .rev()
        .map(|h| (h.number, h.hash()))
        .collect();

    // Stash B4 as ACCEPTED (simulating engine_newPayload on an un-executed side branch),
    // and simulate active destructive Snap recovery marking disk state in progress.
    store
        .stash_accepted_block(Block::new(b4.clone(), BlockBody::default()))
        .await
        .unwrap();
    assert!(store.is_block_stashed_accepted(b4.hash()));
    store
        .invalidate_flatkeyvalue_for_snap_recovery()
        .await
        .unwrap();
    assert!(store.is_snap_recovery_in_progress().unwrap());
    assert!(store.recover_interrupted_deep_reorg().unwrap().is_none());
    store.set_snap_sync_active(true);

    let epoch = store.fcu_epoch();
    let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 1,
        epoch,
        head: b4.hash(),
        is_explicit_fcu: true,
    }));
    let guard = SyncTargetGuard::with_shared_target(epoch, 1, b4.hash(), true, shared);

    // 0. Non-explicit `newPayload` download hint (`is_explicit_fcu: false`) MUST NEVER
    //    authorize Snap pivot publication!
    let hint_shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 1,
        epoch,
        head: b4.hash(),
        is_explicit_fcu: false,
    }));
    let hint_guard = SyncTargetGuard::with_shared_target(epoch, 1, b4.hash(), false, hint_shared);
    let hint_published = publish_snap_pivot_if_current(
        &store,
        None,
        &hint_guard,
        &b4,
        Block::new(b4.clone(), BlockBody::default()),
        b_chain.clone(),
        false,
        None,
        None,
        Some(3),
    )
    .await
    .expect("hint rejection");
    assert!(
        !hint_published,
        "non-explicit newPayload download hint must never authorize Snap pivot publication"
    );
    assert!(store.is_block_stashed_accepted(b4.hash()));
    assert!(store.is_snap_recovery_in_progress().unwrap());

    // 1. max_reorg_depth = 2 < 3 -> must reject, preserve ACCEPTED stash + recovery marker,
    //    and mark rev rejected.
    let rejected = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &b4,
        Block::new(b4.clone(), BlockBody::default()),
        b_chain.clone(),
        false,
        None,
        None,
        Some(2),
    )
    .await
    .expect("max_reorg_depth rejection");
    assert!(!rejected);
    assert!(
        guard.is_rev_reorg_rejected(1),
        "max_reorg_depth rejection must mark revision rejected so sync_manager stops retrying"
    );
    assert!(
        store.is_block_stashed_accepted(b4.hash()),
        "rejected publication must preserve ACCEPTED stash marker"
    );
    assert!(
        store.is_snap_recovery_in_progress().unwrap(),
        "rejected publication must preserve snap_recovery_in_progress marker"
    );
    assert_eq!(store.get_latest_block_number().unwrap(), 3);

    // 2. max_reorg_depth = 3 >= 3 -> must publish AND atomically retire BOTH ACCEPTED stash
    //    and snap_recovery_in_progress markers.
    let published = publish_snap_pivot_if_current(
        &store,
        None,
        &guard,
        &b4,
        Block::new(b4.clone(), BlockBody::default()),
        b_chain,
        false,
        None,
        None,
        Some(3),
    )
    .await
    .expect("allowed reorg publication");
    assert!(published);
    assert_eq!(store.get_latest_block_number().unwrap(), 4);
    assert_eq!(
        store.get_canonical_block_hash_sync(4).unwrap(),
        Some(b4.hash())
    );
    assert!(
        !store.is_block_stashed_accepted(b4.hash()),
        "accepted Snap pivot publication must retire stashed ACCEPTED marker"
    );
    assert!(
        !store.is_snap_recovery_in_progress().unwrap(),
        "accepted Snap pivot publication must atomically retire snap_recovery_in_progress marker"
    );
}

#[tokio::test]
async fn invalidate_flatkeyvalue_for_snap_recovery_is_idempotent_and_rebuilds() {
    use ethrex_common::{
        Address, U256,
        types::{Genesis, GenesisAccount},
    };

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    let mut genesis = Genesis::default();
    genesis.alloc.insert(
        Address::from_low_u64_be(1),
        GenesisAccount {
            code: bytes::Bytes::new(),
            storage: std::collections::BTreeMap::new(),
            balance: U256::from(1),
            nonce: 0,
        },
    );
    store
        .add_initial_state(genesis)
        .await
        .expect("genesis with non-empty account trie");

    // Complete initial flat-KV generation so `flat_key_values_complete()` flips true.
    store.generate_flatkeyvalue().expect("initial fkv start");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !store.flat_key_values_complete() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        store.flat_key_values_complete(),
        "initial flat-KV generation must complete"
    );

    // Call invalidation twice back-to-back (simulating overlapping retries) and verify
    // in-memory flat-KV trust is immediately cleared while the generator thread stays alive.
    store
        .invalidate_flatkeyvalue_for_snap_recovery()
        .await
        .expect("first snap recovery fkv invalidation");
    assert!(
        !store.flat_key_values_complete(),
        "flat-KV completion trust must be cleared immediately on invalidation"
    );
    store
        .invalidate_flatkeyvalue_for_snap_recovery()
        .await
        .expect("second idempotent snap recovery fkv invalidation");
    assert!(!store.flat_key_values_complete());

    // Trigger post-publication clean rebuild and confirm it completes cleanly.
    store
        .generate_flatkeyvalue()
        .expect("post-invalidation fkv rebuild must succeed without disconnecting generator");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !store.flat_key_values_complete() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        store.flat_key_values_complete(),
        "post-invalidation flat-KV rebuild must complete cleanly"
    );
}

#[tokio::test]
async fn superseded_snap_pivot_does_not_leave_unexecuted_body_canonicalizable_by_fcu() {
    use crate::sync::full::SyncTargetGuard;
    use bytes::Bytes;
    use ethrex_blockchain::error::InvalidForkChoice;
    use ethrex_common::types::{Block, BlockBody, Genesis};

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block_q = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        extra_data: Bytes::from(vec![0x11]),
        ..Default::default()
    };
    let pivot_p = BlockHeader {
        parent_hash: block_q.hash(),
        number: 2,
        state_root: genesis.state_root,
        timestamp: block_q.timestamp + 12,
        extra_data: Bytes::from(vec![0x22]),
        ..Default::default()
    };
    store
        .add_block(Block::new(block_q.clone(), BlockBody::default()))
        .await
        .unwrap();
    store
        .forkchoice_update(vec![(1, block_q.hash())], 1, block_q.hash(), None, None)
        .await
        .unwrap();
    store
        .add_block_header(pivot_p.hash(), pivot_p.clone())
        .await
        .unwrap();

    // Publish pivot P with a superseded FCU epoch: must reject publication and leave NO body
    // in `BODIES`.
    store.set_snap_sync_active(true);
    let stale_epoch = store.fcu_epoch();
    store.bump_fcu_epoch();
    let stale_guard = SyncTargetGuard::from_epoch(stale_epoch, pivot_p.hash());
    let published = publish_snap_pivot_if_current(
        &store,
        None,
        &stale_guard,
        &pivot_p,
        Block::new(pivot_p.clone(), BlockBody::default()),
        vec![(2, pivot_p.hash())],
        false,
        None,
        Some((1, block_q.hash())),
        None,
    )
    .await
    .expect("superseded publication check must succeed cleanly");
    assert!(!published);
    assert!(
        !store.has_block_body_sync(pivot_p.hash()).unwrap(),
        "abandoned snap pivot must not persist an unexecuted body into BODIES"
    );

    // Even if the process crashes right after `stash_accepted_block` (before canonical Snap
    // publication commits), once Snap mode is inactive shallow Engine FCU MUST refuse to
    // canonicalize the unexecuted pivot (`StateNotReachable`, NOT merely `Syncing` from active
    // Snap mode) despite it sharing a reachable state root with canonical head Q.
    store
        .stash_accepted_block(Block::new(pivot_p.clone(), BlockBody::default()))
        .await
        .unwrap();
    store.set_snap_sync_active(false);
    let fcu_res = ethrex_blockchain::fork_choice::apply_fork_choice(
        &store,
        pivot_p.hash(),
        H256::zero(),
        H256::zero(),
        None,
    )
    .await;
    assert!(
        matches!(fcu_res, Err(InvalidForkChoice::StateNotReachable)),
        "stashed unexecuted snap pivot sharing reachable state root must return StateNotReachable from shallow FCU, got {fcu_res:?}"
    );
    assert_eq!(
        store.get_latest_canonical_block_hash().await.unwrap(),
        Some(block_q.hash()),
        "canonical head must remain Q after refusing unexecuted snap pivot P"
    );
}

/// A sync that restarts takes the headers it had checked from the rows written with them, and only
/// walks the ones stored without rows. It then writes the missing rows for the next restart.
#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn a_restarted_download_does_not_check_its_headers_again() {
    use crate::sync::full::SyncTargetGuard;
    use crate::sync_manager::SyncTargetState;
    use ethrex_common::types::Genesis;

    let dir = tempfile::tempdir().expect("tempdir");
    let open = async || {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbPureRust).expect("store");
        store
            .add_initial_state(Genesis::default())
            .await
            .expect("genesis");
        store
    };
    let mut store = open().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let mut parent_hash = genesis.hash();
    let headers: Vec<BlockHeader> = (1..=10_000)
        .map(|number| {
            let header = BlockHeader {
                parent_hash,
                number,
                timestamp: genesis.timestamp + number * 12,
                ..Default::default()
            };
            parent_hash = header.hash();
            header
        })
        .collect();
    // One header is only named by its row, so a walk would stop there.
    let missing = 3_000;
    let hashes: Vec<H256> = headers.iter().map(BlockHeader::hash).collect();
    for batch in headers[..6_000].chunks(1_000) {
        let first = batch[0].number;
        if (first..first + 1_000).contains(&missing) {
            let mut stored = batch.to_vec();
            stored.retain(|header| header.number != missing);
            store.add_block_headers(stored).await.unwrap();
            let from = first as usize - 1;
            let staged = store.stage_canonical_hashes(
                first,
                batch[0].parent_hash,
                &hashes[from..from + 1_000],
            );
            assert!(staged.unwrap());
        } else {
            store_downloaded_headers(&store, batch.to_vec())
                .await
                .unwrap();
        }
    }
    // Headers that are not linked get no rows.
    let mut unlinked = headers[6_000..6_010].to_vec();
    unlinked.remove(5);
    store_downloaded_headers(&store, unlinked).await.unwrap();
    assert_eq!(store.staged_canonical_tip(), Some((6_000, hashes[5_999])));
    store
        .add_block_headers(headers[6_000..].to_vec())
        .await
        .unwrap();

    let pivot = headers.last().unwrap();
    for (restart, staged) in [(1, 6_000), (2, 10_000 - UNSTAGED_TAIL)] {
        store.shutdown().await.unwrap();
        drop(store);
        store = open().await;
        let tip = (staged, hashes[staged as usize - 1]);
        assert_eq!(store.staged_canonical_tip(), Some(tip), "restart {restart}");
        let mut state = SnapBlockSyncState::new(store.clone());
        state.seed_single_pivot(pivot);
        let epoch = store.fcu_epoch();
        let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 1,
            epoch,
            head: pivot.hash(),
            is_explicit_fcu: true,
        }));
        let guard = SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared);
        let (chain, anchor) = ensure_contiguous_pivot_chain(
            &store,
            None,
            &guard,
            pivot,
            state.numbers_and_hashes_for_pivot(pivot),
            state.verified_contiguous,
            state.verified_tip,
            state.verified_base_parent,
            false,
        )
        .await
        .unwrap()
        .expect("the chain is known down to genesis");
        assert_eq!(anchor, 0);
        let expected = (1..).zip(hashes.iter().copied());
        assert!(chain.iter().rev().copied().eq(expected));
        state.install_checked_chain(&chain, pivot).unwrap();
        assert_eq!(state.block_hashes, hashes);
        assert_eq!(state.verified_base_parent, Some((0, genesis.hash())));
        stage_checked_chain(&store, &chain).await.unwrap();
        // The publication still reads every header, and finds that one is not there.
        let checked = store.validate_canonical_chain_contiguous(pivot, state.block_hashes.clone());
        assert!(checked.await.unwrap().is_none());
    }
    // Then the rows go, and the next attempt gets to the missing header, which a peer can send.
    store.discard_staged_canonical_hashes().unwrap();
    assert_eq!(store.staged_canonical_tip(), None);
    let rows = store.staged_canonical_hashes(5_000, hashes[4_999]).unwrap();
    assert_eq!(rows, None);
    let header = headers[missing as usize - 1].clone();
    store.add_block_headers(vec![header]).await.unwrap();
    let checked = store.validate_canonical_chain_contiguous(pivot, hashes.clone());
    assert_eq!(checked.await.unwrap().unwrap().hashes(), hashes);

    // Nor does the walk take a stored header that is not the one its key says. It asks a peer for
    // it, and here there is none.
    let walk = async || {
        let epoch = store.fcu_epoch();
        let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 1,
            epoch,
            head: pivot.hash(),
            is_explicit_fcu: true,
        }));
        let guard = SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared);
        let state = {
            let mut state = SnapBlockSyncState::new(store.clone());
            state.seed_single_pivot(pivot);
            state
        };
        ensure_contiguous_pivot_chain(
            &store,
            None,
            &guard,
            pivot,
            state.numbers_and_hashes_for_pivot(pivot),
            state.verified_contiguous,
            state.verified_tip,
            state.verified_base_parent,
            false,
        )
        .await
        .unwrap()
    };
    assert_eq!(walk().await.expect("the whole chain").0.len(), 10_000);
    let mut damaged = headers[4_999].clone();
    damaged.gas_used = 1;
    damaged.hash = Default::default();
    use ethrex_rlp::encode::RLPEncode as _;
    store
        .write(
            ethrex_storage::api::tables::HEADERS,
            hashes[4_999].encode_to_vec(),
            damaged.encode_to_vec(),
        )
        .unwrap();
    assert!(walk().await.is_none());
}

/// The walk down the stored chain does not take a header that is not the one its key says. It asks a
/// peer for it, and here there is none. Before, the publication refused such a chain every time.
#[tokio::test]
async fn a_damaged_stored_header_is_asked_for_again() {
    use crate::sync::full::SyncTargetGuard;
    use crate::sync_manager::SyncTargetState;
    use ethrex_common::types::Genesis;
    use ethrex_rlp::encode::RLPEncode as _;

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let mut parent = store.get_block_header(0).unwrap().unwrap();
    let mut headers = Vec::new();
    // So many that the store does not keep the damaged one in memory.
    for number in 1..=10_000 {
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number,
            timestamp: parent.timestamp + 12,
            state_root: parent.state_root,
            ..Default::default()
        };
        headers.push(header.clone());
        parent = header;
    }
    store.add_block_headers(headers.clone()).await.unwrap();
    store.set_snap_sync_active(true);
    let pivot = headers.last().unwrap();
    let walk = async |staged| {
        let epoch = store.fcu_epoch();
        let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 1,
            epoch,
            head: pivot.hash(),
            is_explicit_fcu: true,
        }));
        let target = SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared);
        ensure_contiguous_pivot_chain(
            &store,
            None,
            &target,
            pivot,
            vec![(pivot.number, pivot.hash())],
            false,
            None,
            None,
            staged,
        )
        .await
        .unwrap()
    };
    assert_eq!(walk(false).await.expect("the whole chain").0.len(), 10_000);

    let damage = |index: usize, number: u64| {
        let mut damaged = headers[index].clone();
        let key = damaged.hash();
        damaged.gas_used = 1;
        damaged.number = number;
        damaged.hash = Default::default();
        store
            .write(
                ethrex_storage::api::tables::HEADERS,
                key.encode_to_vec(),
                damaged.encode_to_vec(),
            )
            .unwrap();
        // Also in memory, if the store keeps it there.
        let stored = store.get_block_header_by_hash(key).unwrap().unwrap();
        assert_eq!((stored.gas_used, stored.hash()), (1, key));
    };
    damage(4_999, 5_000);
    assert!(walk(false).await.is_none());

    // On the way from full to snap sync what a peer sent is kept elsewhere until the switch is made.
    // Then it takes the place of the damaged ones, also of one that the store has in memory.
    damage(9_990, 9_991);
    damage(9_980, 20_000);
    let repaired = [4_999, 9_990, 9_980];
    store
        .add_fullsync_batch(repaired.map(|index| headers[index].clone()).to_vec())
        .await
        .unwrap();
    let (chain, _) = walk(true).await.expect("the whole chain");
    assert_eq!(chain.len(), 10_000);
    promote_staged_fullsync_headers(&store, &chain)
        .await
        .unwrap();
    store.clear_fullsync_headers().await.unwrap();
    for header in repaired.map(|index| &headers[index]) {
        let stored = store
            .get_block_header_by_hash(header.hash())
            .unwrap()
            .unwrap();
        assert_eq!((stored.number, stored.gas_used), (header.number, 0));
    }
    assert_eq!(walk(false).await.expect("the whole chain").0.len(), 10_000);

    // The store does not give the damaged one from memory any more, at whatever height it keeps it.
    for number in [9_991, 20_000] {
        let right = &headers[9_990];
        // So that the right one is not in memory.
        store.add_block_headers(vec![right.clone()]).await.unwrap();
        damage(9_990, number);
        store.add_block_headers(vec![right.clone()]).await.unwrap();
        let stored = store
            .get_block_header_by_hash(right.hash())
            .unwrap()
            .unwrap();
        assert_eq!((stored.number, stored.gas_used), (right.number, 0));
    }
}

/// A missing header below the pivot is asked for until a peer sends it. Before, one peer that sent
/// other headers or none ended the sync cycle. If no peer has it the walk ends after a limit.
#[tokio::test]
async fn a_bad_peer_does_not_end_the_walk_below_the_pivot() {
    use crate::peer_handler::tests::handler_with_peers;
    use crate::rlpx::{eth::blocks::BlockHeaders, message::Message};
    use crate::sync::full::SyncTargetGuard;
    use crate::sync_manager::SyncTargetState;
    use ethrex_common::types::Genesis;
    use std::sync::atomic::{AtomicU64, Ordering};

    let chain_of = |mut parent: BlockHeader, gas_limit| {
        let mut headers = Vec::new();
        for number in 1..=20 {
            let header = BlockHeader {
                parent_hash: parent.hash(),
                number,
                timestamp: parent.timestamp + 12,
                gas_limit,
                ..Default::default()
            };
            headers.push(header.clone());
            parent = header;
        }
        headers
    };
    for staged in [false, true] {
        for bad_answers in [
            0,
            3,
            MAX_HEADER_FETCH_ATTEMPTS - 1,
            MAX_HEADER_FETCH_ATTEMPTS,
        ] {
            let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
            store
                .add_initial_state(Genesis::default())
                .await
                .expect("genesis");
            let genesis = store.get_block_header(0).unwrap().unwrap();
            let headers = chain_of(genesis.clone(), 1);
            let other_chain = chain_of(genesis, 2);
            // Headers 1 to 10 are missing.
            store
                .add_block_headers(headers[10..].to_vec())
                .await
                .unwrap();
            store.set_snap_sync_active(true);
            let pivot = headers.last().unwrap();

            let asked = Arc::new(AtomicU64::new(0));
            let mut peers = {
                let (asked, headers, other_chain) =
                    (Arc::clone(&asked), headers.clone(), other_chain.clone());
                handler_with_peers(20, move |request| {
                    let Message::GetBlockHeaders(request) = request else {
                        return None;
                    };
                    let number = asked.fetch_add(1, Ordering::SeqCst);
                    let answer = if number >= bad_answers {
                        headers[..10].iter().rev().cloned().collect()
                    } else {
                        match number % 3 {
                            // Linked, but of another chain.
                            0 => other_chain[..10].iter().rev().cloned().collect(),
                            // Not linked.
                            1 => vec![headers[9].clone(), headers[3].clone()],
                            _ => Vec::new(),
                        }
                    };
                    Some(Message::BlockHeaders(BlockHeaders::new(request.id, answer)))
                })
                .await
            };
            let epoch = store.fcu_epoch();
            let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
                rev: 1,
                epoch,
                head: pivot.hash(),
                is_explicit_fcu: true,
            }));
            let target = SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared);
            let walked = ensure_contiguous_pivot_chain(
                &store,
                Some(&mut peers),
                &target,
                pivot,
                vec![(pivot.number, pivot.hash())],
                false,
                None,
                None,
                staged,
            )
            .await
            .unwrap();
            if bad_answers < MAX_HEADER_FETCH_ATTEMPTS {
                let (chain, anchor) = walked.expect("the last peer sent the headers");
                let expected = headers
                    .iter()
                    .rev()
                    .map(|header| (header.number, header.hash()));
                assert!(chain.into_iter().eq(expected));
                assert_eq!(anchor, 0);
                assert_eq!(asked.load(Ordering::SeqCst), bad_answers + 1);
            } else {
                assert!(walked.is_none());
                assert_eq!(asked.load(Ordering::SeqCst), MAX_HEADER_FETCH_ATTEMPTS);
            }
            // Nothing of the other chain is stored.
            for header in &other_chain {
                assert!(
                    store
                        .get_block_header_by_hash(header.hash())
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}

/// One peer that fails, or has too few headers, does not decide that there is no newer pivot.
#[tokio::test]
async fn a_bad_peer_does_not_hide_the_replacement_pivot() {
    use crate::peer_handler::tests::handler_with_peers;
    use crate::rlpx::{eth::blocks::BlockHeaders, message::Message};
    use crate::sync::full::SyncTargetGuard;
    use std::sync::atomic::{AtomicU64, Ordering};

    let now = current_unix_time();
    let distance = usize::try_from(replacement_pivot_distance()).unwrap();
    let mut headers = vec![BlockHeader {
        number: 1,
        ..Default::default()
    }];
    for number in 2..=u64::try_from(distance).unwrap() + 20 {
        headers.push(BlockHeader {
            parent_hash: headers.last().unwrap().hash(),
            number,
            timestamp: now,
            ..Default::default()
        });
    }
    let stale = headers[0].clone();
    headers.reverse();
    let (head, replacement) = (headers[0].hash(), headers[distance].hash());
    let store = Store::new("", EngineType::InMemory).expect("in-memory store");
    let target = SyncTargetGuard::from_epoch(store.fcu_epoch(), head);

    for bad_answers in [0, 4, MAX_HEADER_FETCH_ATTEMPTS] {
        let asked = Arc::new(AtomicU64::new(0));
        let peers = {
            let (asked, headers) = (Arc::clone(&asked), headers.clone());
            handler_with_peers(20, move |request| {
                let Message::GetBlockHeaders(request) = request else {
                    return None;
                };
                let number = asked.fetch_add(1, Ordering::SeqCst);
                let answer = match number % 3 {
                    _ if number >= bad_answers => headers.clone(),
                    // One too few.
                    0 => headers[..distance].to_vec(),
                    // Other headers.
                    1 => headers[1..].to_vec(),
                    _ => Vec::new(),
                };
                Some(Message::BlockHeaders(BlockHeaders::new(request.id, answer)))
            })
            .await
        };
        let found = resolve_escalation_viability_header(true, &stale, head, |head| {
            request_replacement_pivot_headers(peers.clone(), &store, &target, head)
        })
        .await;
        let served = bad_answers < MAX_HEADER_FETCH_ATTEMPTS;
        assert_eq!(
            found.map(|header| header.hash()),
            served.then_some(replacement)
        );
        let requests = MAX_HEADER_FETCH_ATTEMPTS.min(bad_answers + 1);
        assert_eq!(asked.load(Ordering::SeqCst), requests);

        // The header of the target alone, with which a resumed sync compares its checkpoint. The first
        // answer above has it, the second and third do not.
        asked.store(1, Ordering::SeqCst);
        let found = request_enough_headers_below(peers.clone(), &store, &target, head, 1).await;
        assert_eq!(found.first().map(BlockHeader::hash), Some(head));
        let requests = if bad_answers == 0 { 1 } else { 3 };
        assert_eq!(asked.load(Ordering::SeqCst), 1 + requests);
    }
}
