use super::*;
use ethrex_common::{Bytes, types::Genesis};
use ethrex_storage::EngineType;

async fn setup_store_with_genesis() -> (Store, BlockHeader) {
    let mut store = Store::new("", EngineType::InMemory).expect("open in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("init genesis");
    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis present");
    (store, genesis)
}

async fn store_header(store: &Store, parent: &BlockHeader, tag: u8) -> BlockHeader {
    let header = BlockHeader {
        parent_hash: parent.hash(),
        number: parent.number + 1,
        state_root: parent.state_root,
        timestamp: parent.timestamp + 12,
        extra_data: Bytes::from(vec![tag]),
        ..Default::default()
    };
    store
        .add_block_header(header.hash(), header.clone())
        .await
        .expect("store header");
    header
}

#[tokio::test]
async fn publish_synced_batch_rejects_stale_batch_after_concurrent_fcu() {
    let (store, genesis) = setup_store_with_genesis().await;
    // Branch A (engine FCU winner) and Branch B (stale full-sync batch) both fork from genesis.
    let a1 = store_header(&store, &genesis, 0xa1).await;
    let a2 = store_header(&store, &a1, 0xa2).await;
    let b1 = store_header(&store, &genesis, 0xb1).await;
    let b2 = store_header(&store, &b1, 0xb2).await;

    // Full sync captured FCU epoch at genesis before executing [b1, b2].
    let expected_epoch = store.fcu_epoch();

    // Meanwhile, an Engine API FCU advances canonical head to A2.
    store
        .forkchoice_update(
            vec![(1, a1.hash()), (2, a2.hash())],
            2,
            a2.hash(),
            None,
            None,
        )
        .await
        .expect("FCU to A2");
    assert_eq!(store.get_latest_block_number().unwrap(), 2);
    assert_eq!(
        store.get_canonical_block_hash_sync(2).unwrap(),
        Some(a2.hash())
    );

    // Now the stale full-sync batch [b1, b2] attempts to publish.
    let target = SyncTargetGuard::from_epoch(expected_epoch, b2.hash());
    let outcome = publish_synced_batch(
        &store,
        None,
        &target,
        1,
        genesis.hash(),
        vec![(1, b1.hash()), (2, b2.hash())],
        2,
        b2.hash(),
        b2.state_root,
        None,
    )
    .await
    .expect("publish_synced_batch");

    assert_eq!(outcome, BatchPublishOutcome::Stale);
    // Canonical chain must remain on A1 -> A2 (never overwritten by stale B1 -> B2).
    assert_eq!(store.get_latest_block_number().unwrap(), 2);
    assert_eq!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(a1.hash())
    );
    assert_eq!(
        store.get_canonical_block_hash_sync(2).unwrap(),
        Some(a2.hash())
    );
}

#[tokio::test]
async fn publish_synced_batch_rejects_stale_batch_after_noop_fcu_reaffirmation() {
    let (store, genesis) = setup_store_with_genesis().await;
    let a1 = store_header(&store, &genesis, 0xa1).await;
    let b1 = store_header(&store, &genesis, 0xb1).await;

    // First FCU sets canonical head to A1.
    store
        .forkchoice_update(vec![(1, a1.hash())], 1, a1.hash(), None, None)
        .await
        .expect("FCU to A1");

    // A competing sync target for B1 captures epoch after first FCU.
    let expected_epoch = store.fcu_epoch();

    // A no-op FCU reaffirming A1 MUST still advance `fcu_epoch` and revoke B1's authority.
    store
        .forkchoice_update(vec![(1, a1.hash())], 1, a1.hash(), None, None)
        .await
        .expect("no-op FCU reaffirming A1");

    let target = SyncTargetGuard::from_epoch(expected_epoch, b1.hash());
    let outcome = publish_synced_batch(
        &store,
        None,
        &target,
        1,
        genesis.hash(),
        vec![(1, b1.hash())],
        1,
        b1.hash(),
        b1.state_root,
        None,
    )
    .await
    .expect("publish_synced_batch");

    assert_eq!(outcome, BatchPublishOutcome::Stale);
    assert_eq!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(a1.hash())
    );
}

#[tokio::test]
async fn publish_synced_batch_enforces_max_reorg_depth() {
    let (store, genesis) = setup_store_with_genesis().await;
    let a1 = store_header(&store, &genesis, 0xa1).await;
    let a2 = store_header(&store, &a1, 0xa2).await;
    let b1 = store_header(&store, &genesis, 0xb1).await;
    let b2 = store_header(&store, &b1, 0xb2).await;
    let b3 = store_header(&store, &b2, 0xb3).await;

    store
        .forkchoice_update(
            vec![(1, a1.hash()), (2, a2.hash())],
            2,
            a2.hash(),
            None,
            None,
        )
        .await
        .expect("FCU to A2");
    let expected_epoch = store.fcu_epoch();

    // Reorg depth from A2 to genesis is 2, which exceeds `max_reorg_depth = Some(1)`.
    let target = SyncTargetGuard::from_epoch(expected_epoch, b3.hash());
    let outcome = publish_synced_batch(
        &store,
        None,
        &target,
        1,
        genesis.hash(),
        vec![(1, b1.hash()), (2, b2.hash()), (3, b3.hash())],
        3,
        b3.hash(),
        b3.state_root,
        Some(1),
    )
    .await
    .expect("publish_synced_batch");

    assert_eq!(outcome, BatchPublishOutcome::Stale);
    assert_eq!(store.get_latest_block_number().unwrap(), 2);
    assert_eq!(
        store.get_canonical_block_hash_sync(2).unwrap(),
        Some(a2.hash())
    );
}

#[tokio::test]
async fn publish_synced_batch_advances_canonical_without_invalidating_pending_targets() {
    let (store, genesis) = setup_store_with_genesis().await;
    let b1 = store_header(&store, &genesis, 0x01).await;
    let b2 = store_header(&store, &b1, 0x02).await;
    let b3 = store_header(&store, &b2, 0x03).await;

    let expected_epoch = store.fcu_epoch();

    let target = SyncTargetGuard::from_epoch(expected_epoch, b3.hash());

    // Batch 1: [b1, b2]
    let out1 = publish_synced_batch(
        &store,
        None,
        &target,
        1,
        genesis.hash(),
        vec![(1, b1.hash()), (2, b2.hash())],
        2,
        b2.hash(),
        b2.state_root,
        None,
    )
    .await
    .expect("batch 1");
    assert_eq!(out1, BatchPublishOutcome::Published);
    assert_eq!(
        store.fcu_epoch(),
        expected_epoch,
        "sync publication must not advance authoritative Engine API fcu_epoch"
    );
    assert_eq!(store.get_latest_block_number().unwrap(), 2);
    assert_eq!(
        store.get_canonical_block_hash_sync(2).unwrap(),
        Some(b2.hash())
    );

    // Batch 2: [b3] chains cleanly at the SAME `expected_epoch`, and any replacement
    // target queued at `expected_epoch` during Batch 1 remains valid.
    let out2 = publish_synced_batch(
        &store,
        None,
        &target,
        3,
        b2.hash(),
        vec![(3, b3.hash())],
        3,
        b3.hash(),
        b3.state_root,
        None,
    )
    .await
    .expect("batch 2");
    assert_eq!(out2, BatchPublishOutcome::Published);
    assert_eq!(store.fcu_epoch(), expected_epoch);
    assert_eq!(store.get_latest_block_number().unwrap(), 3);
    assert_eq!(
        store.get_canonical_block_hash_sync(3).unwrap(),
        Some(b3.hash())
    );
}

#[tokio::test]
async fn publish_synced_batch_does_not_regress_fcu_ahead_canonical_chain() {
    let (store, genesis) = setup_store_with_genesis().await;
    let a1 = store_header(&store, &genesis, 0x11).await;
    let a2 = store_header(&store, &a1, 0x12).await;
    let a3 = store_header(&store, &a2, 0x13).await;

    // FCU already canonicalized A1..A3 before full sync started backfilling [a1, a2].
    store
        .forkchoice_update(
            vec![(1, a1.hash()), (2, a2.hash()), (3, a3.hash())],
            3,
            a3.hash(),
            None,
            None,
        )
        .await
        .expect("FCU to A3");
    let expected_epoch = store.fcu_epoch();

    let target = SyncTargetGuard::from_epoch(expected_epoch, a3.hash());
    let outcome = publish_synced_batch(
        &store,
        None,
        &target,
        1,
        genesis.hash(),
        vec![(1, a1.hash()), (2, a2.hash())],
        2,
        a2.hash(),
        a2.state_root,
        None,
    )
    .await
    .expect("backfill batch");

    assert_eq!(outcome, BatchPublishOutcome::Published);
    // Must NOT regress latest_block_number from 3 down to 2!
    assert_eq!(store.get_latest_block_number().unwrap(), 3);
    assert_eq!(
        store.get_canonical_block_hash_sync(3).unwrap(),
        Some(a3.hash())
    );
}

#[tokio::test]
async fn publish_synced_batch_allows_canonical_backfill_crossing_head_under_max_reorg_depth() {
    let (store, genesis) = setup_store_with_genesis().await;
    let a1 = store_header(&store, &genesis, 0x21).await;
    let a2 = store_header(&store, &a1, 0x22).await;
    let a3 = store_header(&store, &a2, 0x23).await;
    let a4 = store_header(&store, &a3, 0x24).await;

    // FCU already canonicalized A1..A3 before full sync executes [a1, a2, a3, a4]
    // (backfilling canonical-but-stateless blocks A1..A3 and extending to A4).
    store
        .forkchoice_update(
            vec![(1, a1.hash()), (2, a2.hash()), (3, a3.hash())],
            3,
            a3.hash(),
            None,
            None,
        )
        .await
        .expect("FCU to A3");
    let expected_epoch = store.fcu_epoch();

    // With `max_reorg_depth = Some(1)`, `a1..=a3` are already canonical so the true
    // reorg depth is 0 (NOT `3 - 0 = 3`); publishing `[a1, a2, a3, a4]` MUST succeed!
    let target = SyncTargetGuard::from_epoch(expected_epoch, a4.hash());
    let outcome = publish_synced_batch(
        &store,
        None,
        &target,
        1,
        genesis.hash(),
        vec![
            (1, a1.hash()),
            (2, a2.hash()),
            (3, a3.hash()),
            (4, a4.hash()),
        ],
        4,
        a4.hash(),
        a4.state_root,
        Some(1),
    )
    .await
    .expect("canonical backfill extending head");

    assert_eq!(outcome, BatchPublishOutcome::Published);
    assert_eq!(store.get_latest_block_number().unwrap(), 4);
    assert_eq!(
        store.get_canonical_block_hash_sync(4).unwrap(),
        Some(a4.hash())
    );
}

#[tokio::test]
async fn publish_synced_batch_rejects_evicted_tip_state_after_aborted_reorg() {
    let (store, genesis) = setup_store_with_genesis().await;
    let b1 = store_header(&store, &genesis, 0x31).await;
    let expected_epoch = store.fcu_epoch();

    // Simulate a concurrent aborted deep reorg that reset `trie_cache` (evicting the
    // executed tip's state root) without bumping `fcu_epoch`.
    let evicted_state_root = H256::repeat_byte(0xee);
    let target = SyncTargetGuard::from_epoch(expected_epoch, b1.hash());
    let outcome = publish_synced_batch(
        &store,
        None,
        &target,
        1,
        genesis.hash(),
        vec![(1, b1.hash())],
        1,
        b1.hash(),
        evicted_state_root,
        None,
    )
    .await
    .expect("publish_synced_batch");

    assert_eq!(outcome, BatchPublishOutcome::Stale);
    assert_eq!(store.get_latest_block_number().unwrap(), 0);
}

#[tokio::test]
async fn depth_commit_suppression_guard_survives_async_cancellation_with_detached_worker() {
    use ethrex_common::{
        Address, U256,
        constants::EMPTY_KECCAK_HASH,
        types::{AccountInfo, AccountUpdate, GenesisAccount},
    };
    use ethrex_storage::UpdateBatch;
    use std::collections::BTreeMap;

    let (x, w) = (Address::repeat_byte(0x10), Address::repeat_byte(0x20));
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    let mut genesis = Genesis::default();
    for address in [x, w] {
        genesis.alloc.insert(
            address,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(1),
                nonce: 0,
            },
        );
    }
    store.add_initial_state(genesis).await.unwrap();
    let genesis_header = store.get_block_header(0).unwrap().unwrap();

    let make_update = |addr: Address, bal: u64| AccountUpdate {
        address: addr,
        removed: false,
        info: Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(bal),
            nonce: 0,
        }),
        code: None,
        added_storage: Default::default(),
        removed_storage: false,
    };

    // Install canonical A1 on genesis (resident in memory).
    let a1 = {
        let mut trie = store.open_state_trie(genesis_header.state_root).unwrap();
        let list = store
            .apply_account_updates_from_trie_batch(&mut trie, &[make_update(w, 42)])
            .unwrap();
        let header = BlockHeader {
            parent_hash: genesis_header.hash(),
            number: 1,
            timestamp: genesis_header.timestamp + 12,
            state_root: list.state_trie_hash,
            extra_data: Bytes::from(vec![0xa1]),
            ..Default::default()
        };
        let block = Block::new(header.clone(), BlockBody::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: list.state_updates,
                    storage_updates: list.storage_updates,
                    wiped_storages: list.wiped_storages,
                    blocks: vec![block],
                    receipts: vec![],
                    code_updates: list.code_updates,
                    commit_depth: None,
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .unwrap();
        header
    };
    store
        .forkchoice_update(vec![(1, a1.hash())], 1, a1.hash(), None, None)
        .await
        .unwrap();

    // Spawn the REAL production `run_blocks_pipeline` future in an abortable task, pause
    // inside its `spawn_blocking` worker, abort the async task AND drop `outer_guard`, and
    // verify suppression stays active (protecting canonical A1 against `commit_depth: Some(2)`
    // batches) until the detached production worker actually exits.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (exited_tx, exited_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let exited_tx = Arc::new(std::sync::Mutex::new(Some(exited_tx)));
    struct ClearPipelineHooks;
    impl Drop for ClearPipelineHooks {
        fn drop(&mut self) {
            *PIPELINE_WORKER_ENTER_HOOK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            *PIPELINE_WORKER_EXIT_HOOK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }
    let _clear_hooks = ClearPipelineHooks;
    let cancel_token = CancellationToken::new();
    struct WorkerReleaseGuard {
        cancel_token: CancellationToken,
        release_tx: Option<std::sync::mpsc::SyncSender<()>>,
    }
    impl WorkerReleaseGuard {
        fn release(&mut self) {
            self.cancel_token.cancel();
            if let Some(tx) = self.release_tx.take() {
                let _ = tx.send(());
            }
        }
    }
    impl Drop for WorkerReleaseGuard {
        fn drop(&mut self) {
            self.release();
        }
    }
    // Declared AFTER `_clear_hooks` so on any assertion panic it unwinds FIRST,
    // releasing the detached worker before `_clear_hooks` runs.
    let mut release_guard = WorkerReleaseGuard {
        cancel_token: cancel_token.clone(),
        release_tx: Some(release_tx),
    };
    // Other tests of the process run workers too, which must neither signal nor wait here.
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let own = blockchain.clone();
    *PIPELINE_WORKER_ENTER_HOOK.lock().unwrap() = Some(Arc::new(move |chain| {
        if !Arc::ptr_eq(chain, &own) {
            return;
        }
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(5));
    }));
    let own = blockchain.clone();
    *PIPELINE_WORKER_EXIT_HOOK.lock().unwrap() = Some(Arc::new(move |chain| {
        if !Arc::ptr_eq(chain, &own) {
            return;
        }
        if let Some(tx) = exited_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }));

    let auth_epoch = store.fcu_epoch();
    let outer_guard = DepthCommitSuppressionGuard::acquire(store.clone());
    let dummy_block = Block::new(
        BlockHeader {
            parent_hash: genesis_header.hash(),
            number: 1,
            state_root: genesis_header.state_root,
            ..Default::default()
        },
        BlockBody::default(),
    );
    let pipeline_task = tokio::spawn(run_blocks_pipeline(
        blockchain,
        vec![Arc::new(dummy_block)],
        vec![None],
        cancel_token.clone(),
        store.clone(),
        auth_epoch,
        outer_guard.clone(),
    ));

    // Wait asynchronously until the REAL `run_blocks_pipeline` blocking worker is running.
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
        .await
        .expect("production run_blocks_pipeline worker must start")
        .expect("entered channel open");

    // Abort the production async future AND drop the caller's outer guard while the
    // detached blocking worker is still paused mid-execution.
    pipeline_task.abort();
    let _ = pipeline_task.await;
    drop(outer_guard);

    assert!(
        store.is_speculative_depth_commit_suppressed(),
        "depth-commit suppression MUST remain active while detached run_blocks_pipeline worker is alive"
    );

    // While the detached production worker is still alive, submit a 5-block competing
    // branch with `commit_depth: Some(2)`: suppression must keep canonical A1 intact.
    let mut parent = genesis_header.clone();
    for n in 1..=5u64 {
        let mut trie = store.open_state_trie(parent.state_root).unwrap();
        let list = store
            .apply_account_updates_from_trie_batch(&mut trie, &[make_update(x, 100 + n)])
            .unwrap();
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            timestamp: parent.timestamp + 12,
            state_root: list.state_trie_hash,
            extra_data: Bytes::from(vec![0xb0 + n as u8]),
            ..Default::default()
        };
        let block = Block::new(header.clone(), BlockBody::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: list.state_updates,
                    storage_updates: list.storage_updates,
                    wiped_storages: list.wiped_storages,
                    blocks: vec![block],
                    receipts: vec![],
                    code_updates: list.code_updates,
                    commit_depth: Some(2),
                    wait_for_flush: false,
                },
                parent.state_root,
            )
            .unwrap();
        parent = header;
    }
    store.wait_for_persistence_idle().await.unwrap();

    // Winning canonical A1 must STILL be readable & extendable (never pruned by B1..B5).
    assert!(store.can_extend_state_root(a1.state_root).unwrap());
    assert_eq!(
        store
            .get_account_state_by_root(a1.state_root, w)
            .unwrap()
            .map(|s| s.balance),
        Some(U256::from(42))
    );

    // Now cancel & release the detached production worker and verify suppression releases
    // cleanly once it exits.
    release_guard.release();
    tokio::time::timeout(std::time::Duration::from_secs(5), exited_rx)
        .await
        .expect("detached run_blocks_pipeline worker must exit cleanly")
        .expect("exited channel open");
    assert!(
        !store.is_speculative_depth_commit_suppressed(),
        "depth-commit suppression must release once detached run_blocks_pipeline worker exits"
    );
}

#[tokio::test]
async fn publish_synced_batch_rejects_superseded_competing_sync_target_under_zero_reorg_depth() {
    use crate::sync_manager::SyncTargetState;

    let (store, genesis) = setup_store_with_genesis().await;
    let a1 = store_header(&store, &genesis, 0xa1).await;
    let b1 = store_header(&store, &genesis, 0xb1).await;
    let b2 = store_header(&store, &b1, 0xb2).await;

    let expected_epoch = store.fcu_epoch();
    // Initial SYNCING FCU queued target A1 at rev=1.
    let shared_target = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 1,
        epoch: expected_epoch,
        head: a1.hash(),
        is_explicit_fcu: true,
    }));
    let target_a1 = SyncTargetGuard::with_shared_target(
        expected_epoch,
        1,
        a1.hash(),
        true,
        shared_target.clone(),
    );

    // Before A1 publishes, a replacement SYNCING FCU arrives for competing B1 (same
    // `fcu_epoch`, rev=2).
    shared_target.store(Arc::new(SyncTargetState {
        rev: 2,
        epoch: expected_epoch,
        head: b1.hash(),
        is_explicit_fcu: true,
    }));

    // Stale A1 cycle MUST be rejected so it cannot publish A1 and lock out B1 under
    // `max_reorg_depth = Some(0)`.
    let out_a1 = publish_synced_batch(
        &store,
        None,
        &target_a1,
        1,
        genesis.hash(),
        vec![(1, a1.hash())],
        1,
        a1.hash(),
        a1.state_root,
        Some(0),
    )
    .await
    .expect("publish A1");
    assert_eq!(out_a1, BatchPublishOutcome::Stale);
    assert_eq!(store.get_latest_block_number().unwrap(), 0);

    // Also verify that `is_replaced_under_fcu_lock` blocks snap escalation when a
    // replacement SYNCING target arrived at the same `fcu_epoch`.
    {
        let fcu_guard = store.lock_fcu().await;
        assert!(target_a1.is_replaced_under_fcu_lock(&store, &fcu_guard));
    }

    // Replacement B1 cycle now starts at rev=2; meanwhile another SYNCING FCU arrives for
    // B2 (rev=3), which demonstrably extends B1. Publishing B1 MUST be allowed!
    let target_b1 = SyncTargetGuard::with_shared_target(
        expected_epoch,
        2,
        b1.hash(),
        true,
        shared_target.clone(),
    );
    shared_target.store(Arc::new(SyncTargetState {
        rev: 3,
        epoch: expected_epoch,
        head: b2.hash(),
        is_explicit_fcu: true,
    }));
    let out_b1 = publish_synced_batch(
        &store,
        None,
        &target_b1,
        1,
        genesis.hash(),
        vec![(1, b1.hash())],
        1,
        b1.hash(),
        b1.state_root,
        Some(0),
    )
    .await
    .expect("publish B1");
    assert_eq!(out_b1, BatchPublishOutcome::Published);
    assert_eq!(store.get_latest_block_number().unwrap(), 1);
    assert_eq!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(b1.hash())
    );

    // Multi-chunk common-prefix test: a cycle targeting B2 receives a replacement target C2
    // that forks off at B1 (C2 -> B1). Common prefix B1 MAY publish, but `verified_rev` MUST
    // NOT cache C2 for the cycle's remaining chunk B2, so B2 is rejected as Stale!
    let c2 = store_header(&store, &b1, 0xc2).await;
    let target_b2_cycle = SyncTargetGuard::with_shared_target(
        expected_epoch,
        3,
        b2.hash(),
        true,
        shared_target.clone(),
    );
    shared_target.store(Arc::new(SyncTargetState {
        rev: 4,
        epoch: expected_epoch,
        head: c2.hash(),
        is_explicit_fcu: true,
    }));
    let out_common_prefix = publish_synced_batch(
        &store,
        None,
        &target_b2_cycle,
        1,
        genesis.hash(),
        vec![(1, b1.hash())],
        1,
        b1.hash(),
        b1.state_root,
        Some(0),
    )
    .await
    .expect("publish common prefix B1 under replacement C2 -> B1");
    assert_eq!(out_common_prefix, BatchPublishOutcome::Published);
    let out_diverged_b2 = publish_synced_batch(
        &store,
        None,
        &target_b2_cycle,
        2,
        b1.hash(),
        vec![(2, b2.hash())],
        2,
        b2.hash(),
        b2.state_root,
        Some(0),
    )
    .await
    .expect("reject diverged chunk B2 under replacement C2 -> B1");
    assert_eq!(out_diverged_b2, BatchPublishOutcome::Stale);
    assert_eq!(store.get_latest_block_number().unwrap(), 1);

    // Also verify that a replacement target stored ONLY in `PENDING_BLOCKS` extending
    // B2 (and an unpropagated advancing target when `max_reorg_depth = None`) both retain
    // progress without discarding downloaded work.
    let b3_header = BlockHeader {
        parent_hash: b2.hash(),
        number: 3,
        state_root: b2.state_root,
        timestamp: b2.timestamp + 12,
        extra_data: Bytes::from(vec![0xb3]),
        ..Default::default()
    };
    store
        .add_pending_block(Block::new(b3_header.clone(), BlockBody::default()))
        .unwrap();
    let target_b2_pending = SyncTargetGuard::with_shared_target(
        expected_epoch,
        5,
        b2.hash(),
        true,
        shared_target.clone(),
    );
    shared_target.store(Arc::new(SyncTargetState {
        rev: 6,
        epoch: expected_epoch,
        head: b3_header.hash(),
        is_explicit_fcu: true,
    }));
    let out_b2 = publish_synced_batch(
        &store,
        None,
        &target_b2_pending,
        2,
        b1.hash(),
        vec![(2, b2.hash())],
        2,
        b2.hash(),
        b2.state_root,
        Some(0),
    )
    .await
    .expect("publish B2 under pending-block replacement B3");
    assert_eq!(out_b2, BatchPublishOutcome::Published);
    assert_eq!(store.get_latest_block_number().unwrap(), 2);

    // Unpropagated replacement target (no positive ancestry proof available) MUST be
    // rejected even when `max_reorg_depth = None` so an unknown competing fork can never
    // advance canonical state or the safe-commit root.
    let b3_stored = store_header(&store, &b2, 0xb3).await;
    let target_b3 = SyncTargetGuard::with_shared_target(
        expected_epoch,
        6,
        b3_stored.hash(),
        true,
        shared_target.clone(),
    );
    shared_target.store(Arc::new(SyncTargetState {
        rev: 7,
        epoch: expected_epoch,
        head: H256::repeat_byte(0xf5),
        is_explicit_fcu: true,
    }));
    let out_b3_unverified = publish_synced_batch(
        &store,
        None,
        &target_b3,
        3,
        b2.hash(),
        vec![(3, b3_stored.hash())],
        3,
        b3_stored.hash(),
        b3_stored.state_root,
        None,
    )
    .await
    .expect("reject B3 under unverified replacement target");
    assert_eq!(out_b3_unverified, BatchPublishOutcome::Stale);
    assert_eq!(store.get_latest_block_number().unwrap(), 2);

    // Long (>512-step) competing fork MUST be walked past 512 steps and rejected even with
    // `max_reorg_depth = None`; a >512-step extending chain MUST be positively verified and
    // published.
    let mut fork_prev = b2.clone();
    for _ in 0..600 {
        fork_prev = store_header(&store, &fork_prev, 0xd1).await;
    }
    shared_target.store(Arc::new(SyncTargetState {
        rev: 8,
        epoch: expected_epoch,
        head: fork_prev.hash(),
        is_explicit_fcu: true,
    }));
    let out_b3_long_fork = publish_synced_batch(
        &store,
        None,
        &target_b3,
        3,
        b2.hash(),
        vec![(3, b3_stored.hash())],
        3,
        b3_stored.hash(),
        b3_stored.state_root,
        None,
    )
    .await
    .expect("reject B3 under 600-block competing fork");
    assert_eq!(out_b3_long_fork, BatchPublishOutcome::Stale);
    assert_eq!(store.get_latest_block_number().unwrap(), 2);

    let mut ext_prev = b3_stored.clone();
    for _ in 0..600 {
        ext_prev = store_header(&store, &ext_prev, 0xe1).await;
    }
    shared_target.store(Arc::new(SyncTargetState {
        rev: 9,
        epoch: expected_epoch,
        head: ext_prev.hash(),
        is_explicit_fcu: true,
    }));
    let out_b3_long_ext = publish_synced_batch(
        &store,
        None,
        &target_b3,
        3,
        b2.hash(),
        vec![(3, b3_stored.hash())],
        3,
        b3_stored.hash(),
        b3_stored.state_root,
        None,
    )
    .await
    .expect("publish B3 under 600-block extending chain");
    assert_eq!(out_b3_long_ext, BatchPublishOutcome::Published);
    assert_eq!(store.get_latest_block_number().unwrap(), 3);

    // Verify that `acquire_fcu_if_extending` retains a completed unrecoverable-state
    // walk across advancing descendant slots (preventing Snap recovery starvation), while
    // continuing to reject competing branches and cancelled tokens.
    let recovery_ext = target_b3
        .acquire_fcu_if_extending(&store, None, b3_stored.hash(), 3)
        .await
        .expect("recovery check under extending target");
    assert!(
        recovery_ext.is_some(),
        "advancing descendant target must retain unrecoverable-state walk for Snap recovery"
    );
    drop(recovery_ext);

    shared_target.store(Arc::new(SyncTargetState {
        rev: 10,
        epoch: expected_epoch,
        head: fork_prev.hash(),
        is_explicit_fcu: true,
    }));
    let recovery_fork = target_b3
        .acquire_fcu_if_extending(&store, None, b3_stored.hash(), 3)
        .await
        .expect("recovery check under competing branch");
    assert!(
        recovery_fork.is_none(),
        "competing branch must block Snap recovery"
    );

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled_guard = target_b3.clone().with_cancel_token(cancel);
    shared_target.store(Arc::new(SyncTargetState {
        rev: 11,
        epoch: expected_epoch,
        head: ext_prev.hash(),
        is_explicit_fcu: true,
    }));
    assert!(
        cancelled_guard
            .acquire_fcu_if_extending(&store, None, b3_stored.hash(), 3)
            .await
            .expect("cancelled recovery check")
            .is_none(),
        "cancelled token must abort ancestry resolution immediately"
    );

    // Multi-chunk FullSync terminal reorg rejection: when the first chunk of a longer
    // prohibited fork is rejected for exceeding `max_reorg_depth` (even though
    // `chunk_last_hash != target_head`), `reorg_rejected_rev` MUST still be recorded.
    let mut alt_1 = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 777,
        ..Default::default()
    };
    let alt_1_hash = alt_1.hash();
    let alt_2 = BlockHeader {
        parent_hash: alt_1_hash,
        number: 2,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 789,
        ..Default::default()
    };
    let alt_2_hash = alt_2.hash();
    alt_1.number = 1;
    store
        .add_block_headers(vec![alt_1.clone(), alt_2.clone()])
        .await
        .expect("add prohibited fork headers");
    let rejected_rev_cell = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let fork_shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 42,
        epoch: store.fcu_epoch(),
        head: alt_2_hash,
        is_explicit_fcu: true,
    }));
    let fork_target =
        SyncTargetGuard::with_shared_target(store.fcu_epoch(), 42, alt_2_hash, true, fork_shared)
            .with_reorg_rejected_rev(rejected_rev_cell.clone());
    // Canonical head is at height 3, fork diverges at genesis (depth 3 > max_reorg_depth 1).
    // Evaluate only prefix chunk `[alt_1]` (`last_block_hash = alt_1_hash != alt_2_hash`).
    let outcome = publish_synced_batch(
        &store,
        None,
        &fork_target,
        1,
        genesis.hash(),
        vec![(1, alt_1_hash)],
        1,
        alt_1_hash,
        alt_1.state_root,
        Some(1),
    )
    .await
    .expect("evaluate prefix chunk reorg depth");
    assert_eq!(outcome, BatchPublishOutcome::Stale);
    assert!(
        fork_target.is_rev_reorg_rejected(42),
        "prefix-chunk ReorgDepthExceeded on non-canonical fork must terminally reject target rev"
    );
}

#[tokio::test]
async fn full_sync_download_hint_cannot_replace_canonical_head() {
    let (store, genesis) = setup_store_with_genesis().await;

    let a1 = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        ..Default::default()
    };
    let a1_hash = a1.hash();
    store
        .add_block(Block::new(a1.clone(), Default::default()))
        .await
        .expect("add a1");
    store
        .forkchoice_update(vec![(1, a1_hash)], 1, a1_hash, None, None)
        .await
        .expect("canonicalize a1");

    let b1 = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 99,
        ..Default::default()
    };
    let b1_hash = b1.hash();
    store
        .add_block(Block::new(b1.clone(), Default::default()))
        .await
        .expect("add b1");

    let hint_shared = Arc::new(arc_swap::ArcSwap::from_pointee(
        crate::sync_manager::SyncTargetState {
            rev: 7,
            epoch: store.fcu_epoch(),
            head: b1_hash,
            is_explicit_fcu: false,
        },
    ));
    let hint_target =
        SyncTargetGuard::with_shared_target(store.fcu_epoch(), 7, b1_hash, false, hint_shared);

    let outcome = publish_synced_batch(
        &store,
        None,
        &hint_target,
        1,
        genesis.hash(),
        vec![(1, b1_hash)],
        1,
        b1_hash,
        b1.state_root,
        None,
    )
    .await
    .expect("publish_synced_batch on hint");

    assert_eq!(outcome, BatchPublishOutcome::Stale);
    assert_eq!(
        store.get_latest_canonical_block_hash().await.unwrap(),
        Some(a1_hash),
        "non-explicit newPayload download hint must never replace canonical head"
    );
}

#[tokio::test]
async fn acquire_fcu_for_snap_pivot_retries_transient_inconclusive_and_honors_cancel_and_epoch() {
    use crate::network::P2PContext;
    use crate::peer_table::PeerTableServer;
    use crate::rlpx::initiator::RLPxInitiator;
    use crate::sync_manager::SyncTargetState;
    use crate::types::{NetworkConfig, Node};
    use crate::utils::public_key_from_signing_key;
    use bytes::Bytes;
    use ethrex_common::types::Genesis;
    use ethrex_storage::EngineType;
    use std::net::Ipv4Addr;
    use tokio_util::task::TaskTracker;

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let pivot = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        extra_data: Bytes::from(vec![0x11]),
        ..Default::default()
    };
    let tip = BlockHeader {
        parent_hash: pivot.hash(),
        number: 2,
        state_root: genesis.state_root,
        timestamp: pivot.timestamp + 12,
        extra_data: Bytes::from(vec![0x22]),
        ..Default::default()
    };
    // Only seed `pivot` initially; `tip` is temporarily missing (simulating a peer miss on a
    // brand-new head block right after EthrexDB finished building & verifying).
    store
        .add_block_headers(vec![pivot.clone()])
        .await
        .expect("seed pivot");

    let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
    let node = Node::new(
        Ipv4Addr::LOCALHOST.into(),
        30303,
        30303,
        public_key_from_signing_key(&signer),
    );
    let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let ctx = P2PContext::new(
        node.clone(),
        NetworkConfig::from_node(&node),
        TaskTracker::new(),
        signer,
        table.clone(),
        store.clone(),
        blockchain,
        "ethrex/snap-pivot-retry-test".into(),
        None,
        1000,
        100.0,
    )
    .expect("ctx");
    let initiator = RLPxInitiator::spawn(ctx);
    let mut peers = PeerHandler::new(table, initiator);

    let epoch = store.fcu_epoch();
    let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
        rev: 1,
        epoch,
        head: tip.hash(),
        is_explicit_fcu: true,
    }));
    let target = SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared.clone());

    // 1. Offline peerless lookup (`peers = None`) with unchanged rev returns immediately.
    let t0 = Instant::now();
    let offline = target
        .acquire_fcu_for_snap_pivot(&store, None, pivot.hash(), pivot.number)
        .await
        .expect("offline lookup");
    assert!(matches!(offline, SnapPivotLockOutcome::Inconclusive));
    assert!(
        t0.elapsed() < Duration::from_millis(150),
        "peerless unchanged-rev Inconclusive must not sleep"
    );

    // 2. With peers present, transient missing head recovers cleanly once available on retry
    // instead of immediately discarding a verified Snap DB on attempt 0.
    let store_writer = store.clone();
    let tip_clone = tip.clone();
    let writer_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        store_writer
            .add_block_headers(vec![tip_clone])
            .await
            .expect("insert tip");
    });
    let recovered = target
        .acquire_fcu_for_snap_pivot(&store, Some(&mut peers), pivot.hash(), pivot.number)
        .await
        .expect("transient retry lookup");
    writer_task.await.expect("writer task");
    match recovered {
        SnapPivotLockOutcome::Approved(guard, rev) => {
            assert_eq!(rev, 1);
            drop(guard);
        }
        other => panic!(
            "expected Approved after transient Inconclusive recovery, got {}",
            match other {
                SnapPivotLockOutcome::Approved(_, _) => "Approved",
                SnapPivotLockOutcome::CompetingBranch(_) => "CompetingBranch",
                SnapPivotLockOutcome::Inconclusive => "Inconclusive",
            }
        ),
    }

    // 3. Cancellation exits backoff promptly (well under full retry budget).
    let missing_hash = H256::from_low_u64_be(0xdead_beef);
    shared.store(Arc::new(SyncTargetState {
        rev: 2,
        epoch,
        head: missing_hash,
        is_explicit_fcu: true,
    }));
    let cancel_token = CancellationToken::new();
    let cancel_target = target.clone().with_cancel_token(cancel_token.clone());
    let cancel_clone = cancel_token.clone();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    let t_cancel = Instant::now();
    let cancelled = cancel_target
        .acquire_fcu_for_snap_pivot(&store, Some(&mut peers), pivot.hash(), pivot.number)
        .await
        .expect("cancelled lookup");
    cancel_task.await.expect("cancel task");
    assert!(matches!(cancelled, SnapPivotLockOutcome::Inconclusive));
    assert!(
        t_cancel.elapsed() < Duration::from_millis(180),
        "cancellation must abort the 250ms Inconclusive retry backoff promptly (elapsed={:?})",
        t_cancel.elapsed()
    );

    // 4. Authoritative `fcu_epoch` advance exits the 250ms backoff promptly.
    let store_epoch = store.clone();
    let pivot_hash = pivot.hash();
    let epoch_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        store_epoch
            .forkchoice_update(vec![(1, pivot_hash)], 1, pivot_hash, None, None)
            .await
            .expect("bump fcu_epoch");
    });
    let t_epoch = Instant::now();
    let epoch_out = target
        .acquire_fcu_for_snap_pivot(&store, Some(&mut peers), pivot.hash(), pivot.number)
        .await
        .expect("epoch-bumped lookup");
    epoch_task.await.expect("epoch task");
    assert!(matches!(epoch_out, SnapPivotLockOutcome::Inconclusive));
    assert!(
        t_epoch.elapsed() < Duration::from_millis(180),
        "fcu_epoch advance must abort the 250ms Inconclusive retry backoff promptly (elapsed={:?})",
        t_epoch.elapsed()
    );
}

fn shared_snap_target(epoch: u64, rev: u64, head: H256) -> crate::sync_manager::SharedSyncTarget {
    Arc::new(arc_swap::ArcSwap::from_pointee(
        crate::sync_manager::SyncTargetState {
            rev,
            epoch,
            head,
            is_explicit_fcu: true,
        },
    ))
}

fn move_snap_target(
    target: &crate::sync_manager::SharedSyncTarget,
    epoch: u64,
    rev: u64,
    head: H256,
) {
    target.store(Arc::new(crate::sync_manager::SyncTargetState {
        rev,
        epoch,
        head,
        is_explicit_fcu: true,
    }));
}

/// A newer target that ends the pivot's ancestry walk, while the walk waits to ask another peer
/// for a head nobody serves, is walked right away, and the pivot is approved on it.
#[tokio::test(start_paused = true)]
async fn snap_pivot_ancestry_walks_again_from_a_target_that_moved_during_the_walk() {
    let (store, genesis) = setup_store_with_genesis().await;
    let pivot = store_header(&store, &genesis, 0x01).await;
    let child = store_header(&store, &pivot, 0x02).await;
    let epoch = store.fcu_epoch();
    // The consensus client announced a head that neither the store nor any peer has.
    let shared_target = shared_snap_target(epoch, 2, H256::repeat_byte(0xee));
    let target =
        SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared_target.clone());
    let mut peers = crate::sync::code_collector::tests::peerless_handler(&store);

    let started = Instant::now();
    let (outcome, ()) = tokio::join!(
        target.acquire_fcu_for_snap_pivot(&store, Some(&mut peers), pivot.hash(), pivot.number),
        async {
            tokio::time::sleep(ANCESTRY_PEER_RETRY_DELAY / 2).await;
            move_snap_target(&shared_target, epoch, 3, child.hash());
        }
    );

    match outcome.expect("acquire the FCU lock for the pivot") {
        SnapPivotLockOutcome::Approved(_fcu_guard, rev) => assert_eq!(rev, 3),
        SnapPivotLockOutcome::CompetingBranch(_) => panic!("the newer target extends the pivot"),
        SnapPivotLockOutcome::Inconclusive => panic!("the newer target must be walked again"),
    }
    // The first walk ends after one per-peer wait; a backoff before the second would add more.
    assert!(
        started.elapsed() < ANCESTRY_PEER_RETRY_DELAY * 2,
        "the walk from the newer target must start without waiting"
    );
}

/// A target proven to be on another branch is reported at once, without walking again.
#[tokio::test(start_paused = true)]
async fn snap_pivot_ancestry_reports_a_competing_branch_without_waiting() {
    let (store, genesis) = setup_store_with_genesis().await;
    let pivot = store_header(&store, &genesis, 0x01).await;
    let fork = store_header(&store, &genesis, 0xf1).await;
    let fork_head = store_header(&store, &fork, 0xf2).await;
    let epoch = store.fcu_epoch();
    let shared_target = shared_snap_target(epoch, 2, fork_head.hash());
    let target = SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared_target);

    let started = Instant::now();
    let outcome = target
        .acquire_fcu_for_snap_pivot(&store, None, pivot.hash(), pivot.number)
        .await
        .expect("acquire the FCU lock for the pivot");

    assert!(matches!(outcome, SnapPivotLockOutcome::CompetingBranch(_)));
    assert_eq!(started.elapsed(), Duration::ZERO);
}

/// Cancellation, an authoritative FCU and a cleared target each end the pivot's ancestry check
/// at once, even though the target's head is available nowhere.
#[tokio::test(start_paused = true)]
async fn snap_pivot_ancestry_gives_up_at_once_when_cancelled_superseded_or_cleared() {
    let (store, genesis) = setup_store_with_genesis().await;
    let pivot = store_header(&store, &genesis, 0x01).await;
    let epoch = store.fcu_epoch();
    let shared_target = shared_snap_target(epoch, 2, H256::repeat_byte(0xee));
    let target =
        SyncTargetGuard::with_shared_target(epoch, 1, pivot.hash(), true, shared_target.clone());
    let started = Instant::now();

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = target
        .clone()
        .with_cancel_token(cancel)
        .acquire_fcu_for_snap_pivot(&store, None, pivot.hash(), pivot.number)
        .await
        .expect("cancelled check");
    assert!(matches!(cancelled, SnapPivotLockOutcome::Inconclusive));

    move_snap_target(&shared_target, epoch, 3, H256::zero());
    let cleared = target
        .acquire_fcu_for_snap_pivot(&store, None, pivot.hash(), pivot.number)
        .await
        .expect("cleared target check");
    assert!(matches!(cleared, SnapPivotLockOutcome::Inconclusive));

    move_snap_target(&shared_target, epoch, 4, H256::repeat_byte(0xee));
    store.bump_fcu_epoch();
    let superseded = target
        .acquire_fcu_for_snap_pivot(&store, None, pivot.hash(), pivot.number)
        .await
        .expect("superseded check");
    assert!(matches!(superseded, SnapPivotLockOutcome::Inconclusive));

    assert_eq!(started.elapsed(), Duration::ZERO);
}

/// Recovery's ancestry check also walks again from a newer target that ended its walk, instead
/// of reporting that the target does not extend the cycle's head.
#[tokio::test(start_paused = true)]
async fn recovery_ancestry_walks_again_from_a_target_that_moved_during_the_walk() {
    let (store, genesis) = setup_store_with_genesis().await;
    let cycle_head = store_header(&store, &genesis, 0x01).await;
    let child = store_header(&store, &cycle_head, 0x02).await;
    let epoch = store.fcu_epoch();
    let shared_target = shared_snap_target(epoch, 2, H256::repeat_byte(0xee));
    let target = SyncTargetGuard::with_shared_target(
        epoch,
        1,
        cycle_head.hash(),
        true,
        shared_target.clone(),
    );
    let mut peers = crate::sync::code_collector::tests::peerless_handler(&store);

    let (outcome, ()) = tokio::join!(
        target.acquire_fcu_if_extending_with_rev(
            &store,
            Some(&mut peers),
            cycle_head.hash(),
            cycle_head.number
        ),
        async {
            tokio::time::sleep(ANCESTRY_PEER_RETRY_DELAY / 2).await;
            move_snap_target(&shared_target, epoch, 3, child.hash());
        }
    );

    let (_fcu_guard, rev) = outcome
        .expect("acquire the FCU lock for recovery")
        .expect("the newer target extends the cycle's head");
    assert_eq!(rev, 3);
}

/// A chunk with a block EthrexDB refuses for lack of room above its durable checkpoint SHALL run
/// again with half as many blocks, down to one; a refused single block, and any other failure,
/// SHALL end the batch instead.
#[test]
fn a_chunk_refused_for_unsealed_capacity_runs_again_halved() {
    use ethrex_storage::error::StoreError;

    let over_budget =
        || ChainError::StoreError(StoreError::OverlayBudgetExceeded { used: 2, budget: 1 });
    let window_full = ChainError::StoreError(StoreError::RollbackWindowFull {
        block_number: 9,
        durable_number: 1,
        window: 7,
    });
    assert_eq!(shrunk_chunk_limit(64, &over_budget()), Some(32));
    assert_eq!(shrunk_chunk_limit(3, &over_budget()), Some(1));
    assert_eq!(shrunk_chunk_limit(2, &window_full), Some(1));
    assert_eq!(shrunk_chunk_limit(1, &over_budget()), None);
    assert_eq!(
        shrunk_chunk_limit(64, &ChainError::ParentStateNotFound),
        None
    );
    assert_eq!(
        shrunk_chunk_limit(
            64,
            &ChainError::StoreError(StoreError::Custom("io".to_string()))
        ),
        None
    );
}

/// Materializing a chunk's head SHALL run again each time EthrexDB refuses it for lack of room
/// and sealing frees some, SHALL stop with the refusal once sealing frees nothing, and SHALL
/// report a sealing failure as such rather than as the refusal.
#[test]
fn a_refused_chunk_head_runs_again_while_sealing_frees_room() {
    use ethrex_storage::error::StoreError;

    let over_budget =
        || ChainError::StoreError(StoreError::OverlayBudgetExceeded { used: 2, budget: 1 });

    let (mut attempts, mut reliefs) = (0, 0);
    let outcome = retry_after_relief(
        || {
            attempts += 1;
            if attempts < 3 {
                Err(over_budget())
            } else {
                Ok(())
            }
        },
        || {
            reliefs += 1;
            Ok(true)
        },
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!((attempts, reliefs), (3, 2));

    let mut attempts = 0;
    let outcome = retry_after_relief(
        || {
            attempts += 1;
            Err(over_budget())
        },
        || Ok(false),
    );
    assert!(
        matches!(
            outcome,
            Err(ChainError::StoreError(
                StoreError::OverlayBudgetExceeded { .. }
            ))
        ),
        "{outcome:?}"
    );
    assert_eq!(attempts, 1);

    let outcome = retry_after_relief(
        || Err(over_budget()),
        || Err(StoreError::Custom("fsync failed".to_string())),
    );
    assert!(
        matches!(&outcome, Err(ChainError::StoreError(StoreError::Custom(msg))) if msg == "fsync failed"),
        "{outcome:?}"
    );

    let mut reliefs = 0;
    let outcome = retry_after_relief(
        || Err(ChainError::ParentStateNotFound),
        || {
            reliefs += 1;
            Ok(true)
        },
    );
    assert!(
        matches!(outcome, Err(ChainError::ParentStateNotFound)),
        "{outcome:?}"
    );
    assert_eq!(reliefs, 0);
}

/// When EthrexDB has no room for the next chunk, only a chain with no canonical block left to
/// seal below the chunk's fork point SHALL end the batch as unrecoverable, which hands over to
/// snap sync. Checkpoints paused exclusively, as while the database is copied or rewound
/// deeply, a batch superseded while room was being made, and blocks held by other imports
/// that alone leave nothing to seal, SHALL end it as stale, for the next sync cycle to take
/// up; room made SHALL let the chunk run.
#[test]
fn only_a_chain_with_nothing_left_to_seal_ends_a_batch_as_unrecoverable() {
    assert!(batch_end_without_room(CapacityReliefOutcome::Advanced).is_none());
    for outcome in [
        CapacityReliefOutcome::DeferredByPause,
        CapacityReliefOutcome::Withdrawn,
        CapacityReliefOutcome::DeferredByContention,
    ] {
        assert!(
            matches!(
                batch_end_without_room(outcome),
                Some(Ok(BatchPublishOutcome::Stale))
            ),
            "{outcome:?}"
        );
    }
    assert!(matches!(
        batch_end_without_room(CapacityReliefOutcome::NoSealableBlocks),
        Some(Err(SyncError::StateUnrecoverable))
    ));
}

/// A block EthrexDB refuses for lack of room while sealing older canonical blocks to make room
/// was deferred, by an exclusive pause, a batch superseded meanwhile, or blocks held by other
/// imports, SHALL run again in a halved chunk while its chunk has more than one block, and SHALL
/// then end the batch as stale, never as a failed import. Any other failure SHALL not.
#[test]
fn a_single_block_refused_while_sealing_is_deferred_ends_the_batch_as_stale() {
    use ethrex_storage::error::StoreError;

    let deferred = |outcome| {
        ChainError::StoreError(StoreError::UnsealedCapacityReliefDeferred {
            refused: Box::new(StoreError::OverlayBudgetExceeded { used: 2, budget: 1 }),
            outcome,
        })
    };
    for outcome in [
        CapacityReliefOutcome::DeferredByPause,
        CapacityReliefOutcome::Withdrawn,
        CapacityReliefOutcome::DeferredByContention,
    ] {
        assert_eq!(
            shrunk_chunk_limit(8, &deferred(outcome)),
            Some(4),
            "{outcome:?}"
        );
        assert_eq!(
            shrunk_chunk_limit(1, &deferred(outcome)),
            None,
            "{outcome:?}"
        );
        assert!(
            matches!(
                batch_end_after_deferred_relief(&deferred(outcome)),
                Some(Ok(BatchPublishOutcome::Stale))
            ),
            "{outcome:?}"
        );
    }
    let over_budget =
        ChainError::StoreError(StoreError::OverlayBudgetExceeded { used: 2, budget: 1 });
    assert!(batch_end_after_deferred_relief(&over_budget).is_none());
    assert!(batch_end_after_deferred_relief(&ChainError::ParentStateNotFound).is_none());
}
