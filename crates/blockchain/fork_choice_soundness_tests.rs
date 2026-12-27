use super::*;

#[tokio::test]
async fn sibling_reorg_rejects_old_canonical_safe_at_same_height() {
    use ethrex_common::{Bytes, types::Genesis};
    use ethrex_storage::EngineType;

    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(Genesis::default()).await.unwrap();
    let genesis = store.get_block_header(0).unwrap().unwrap();

    let make_block = |parent: &BlockHeader, tag: u8| BlockHeader {
        parent_hash: parent.hash(),
        number: parent.number + 1,
        state_root: parent.state_root,
        timestamp: parent.timestamp + 12,
        extra_data: Bytes::from(vec![tag]),
        ..Default::default()
    };

    let a1 = make_block(&genesis, 0xa1);
    let a2 = make_block(&a1, 0xa2);
    let b2 = make_block(&a1, 0xb2);
    for h in [&a1, &a2, &b2] {
        store.add_block_header(h.hash(), h.clone()).await.unwrap();
    }
    store
        .forkchoice_update(
            vec![(1, a1.hash()), (2, a2.hash())],
            2,
            a2.hash(),
            None,
            None,
        )
        .await
        .unwrap();

    // Reorging from A2 to sibling B2 with safe = A2 (old fork at height 2) MUST be
    // rejected as Disconnected (-38002), NOT accepted!
    let err = apply_fork_choice(&store, b2.hash(), a2.hash(), H256::zero(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            InvalidForkChoice::Disconnected(ForkChoiceElement::Head, ForkChoiceElement::Safe)
        ),
        "expected Disconnected(Head, Safe), got {err:?}"
    );

    // Unknown finalized hash with safe_hash == 0 MUST be rejected as ElementNotFound (-38002).
    let err = apply_fork_choice(
        &store,
        a2.hash(),
        H256::zero(),
        H256::repeat_byte(0xff),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err,
            InvalidForkChoice::ElementNotFound(ForkChoiceElement::Finalized)
        ),
        "expected ElementNotFound(Finalized), got {err:?}"
    );
}

#[test]
fn map_chain_error_for_fcu_preserves_local_storage_and_decode_errors() {
    let valid_parent = H256::repeat_byte(0x42);
    // Recoverable missing-state variants stay StateNotReachable (SYNCING).
    assert!(matches!(
        map_chain_error_for_fcu(ChainError::ParentNotFound, valid_parent),
        InvalidForkChoice::StateNotReachable
    ));
    assert!(matches!(
        map_chain_error_for_fcu(ChainError::ParentStateNotFound, valid_parent),
        InvalidForkChoice::StateNotReachable
    ));
    assert!(matches!(
        map_chain_error_for_fcu(
            ChainError::StoreError(StoreError::state_unavailable(H256::zero(), "pruned")),
            valid_parent
        ),
        InvalidForkChoice::StateNotReachable
    ));

    // Local storage, trie, and RLP decode errors MUST surface as StoreError (never SYNCING/INVALID).
    assert!(matches!(
        map_chain_error_for_fcu(
            ChainError::StoreError(StoreError::Custom("disk I/O failure".into())),
            valid_parent
        ),
        InvalidForkChoice::StoreError(_)
    ));
    assert!(matches!(
        map_chain_error_for_fcu(
            ChainError::RLPDecodeError(ethrex_rlp::error::RLPDecodeError::InvalidLength),
            valid_parent
        ),
        InvalidForkChoice::StoreError(StoreError::RLPDecode(_))
    ));
    assert!(matches!(
        map_chain_error_for_fcu(
            ChainError::TrieError(ethrex_trie::TrieError::Verify("corrupt trie node".into())),
            valid_parent
        ),
        InvalidForkChoice::StoreError(StoreError::Trie(_))
    ));
}

#[tokio::test]
async fn fcu_blocked_on_lock_during_snap_escalation_returns_syncing() {
    use ethrex_common::types::{Block, BlockBody, Genesis};
    use ethrex_storage::EngineType;

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    let genesis = Genesis::default();
    store
        .add_initial_state(genesis)
        .await
        .expect("genesis state");
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let genesis_hash = genesis_header.hash();

    let b1_header = BlockHeader {
        parent_hash: genesis_hash,
        number: 1,
        state_root: genesis_header.state_root,
        timestamp: genesis_header.timestamp + 12,
        ..Default::default()
    };
    let b1 = Block::new(b1_header.clone(), BlockBody::default());
    store.add_block(b1).await.expect("store b1");
    let b1_hash = b1_header.hash();
    let initial_epoch = store.fcu_epoch();

    // Simulate Syncer holding `fcu_lock` while escalating from Full -> Snap.
    let escalation_guard = store.lock_fcu().await;

    // An Engine FCU observed Full mode before escalation and now blocks on `fcu_lock`.
    let store_for_fcu = store.clone();
    let fcu_task = tokio::spawn(async move {
        apply_fork_choice(&store_for_fcu, b1_hash, H256::zero(), H256::zero(), None).await
    });
    tokio::task::yield_now().await;

    // Escalation activates Snap recovery under `fcu_lock` and releases the lock.
    store.set_snap_sync_active(true);
    drop(escalation_guard);

    // The racing FCU MUST observe active Snap recovery under `fcu_lock`, return `Syncing`,
    // and leave both canonical head and `fcu_epoch` untouched.
    let res = fcu_task.await.expect("fcu task join");
    assert!(
        matches!(res, Err(InvalidForkChoice::Syncing)),
        "expected Syncing when Snap escalated under fcu_lock, got {res:?}"
    );
    assert_eq!(store.get_latest_block_number().unwrap(), 0);
    assert_eq!(store.fcu_epoch(), initial_epoch);

    // Once Snap recovery is no longer active (or on a fresh L2 sequencer store with
    // `SyncMode::Snap` configured but idle), direct `apply_fork_choice` MUST canonicalize
    // block #1 cleanly.
    store.set_snap_sync_active(false);
    let head = apply_fork_choice(&store, b1_hash, H256::zero(), H256::zero(), None)
        .await
        .expect("first-block canonicalization must succeed when Snap recovery is inactive");
    assert_eq!(head.number, 1);
    assert_eq!(store.get_latest_block_number().unwrap(), 1);
}

#[tokio::test]
async fn deep_reorg_cancellation_between_spawn_and_first_poll_keeps_rpc_and_store_locks_held() {
    use ethrex_common::types::{Block, BlockBody, BlockHeader, Genesis};
    use ethrex_storage::EngineType;

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();

    // Store a full block with an unreachable state root so shallow FCU passes the body check,
    // returns `StateNotReachable`, and enters the owned deep-reorg spawn path.
    let unexecuted_header = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: H256::from_low_u64_be(0xdead_beef),
        timestamp: genesis.timestamp + 12,
        ..Default::default()
    };
    store
        .add_block(Block::new(unexecuted_header.clone(), BlockBody::default()))
        .await
        .expect("store unreachable-state block");

    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    let rpc_fcu_lock = Arc::new(tokio::sync::Mutex::new(()));
    let rpc_guard = rpc_fcu_lock.clone().lock_owned().await;

    // Poll `apply_fork_choice_with_deep_reorg_given_head_arc` once via a manual waker or
    // select-cancel right after spawn: on a single-threaded current_thread runtime, polling
    // until the spawned task is scheduled and immediately dropping the outer future tests
    // cancellation strictly BEFORE the child task's first poll!
    let mut fut = Box::pin(apply_fork_choice_with_deep_reorg_given_head_arc(
        blockchain.clone(),
        rpc_guard,
        unexecuted_header.hash(),
        Some(unexecuted_header.clone()),
        H256::zero(),
        H256::zero(),
    ));
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    // Poll once so the future parks on the spawned child task's JoinHandle (which means
    // `tokio::spawn` has ALREADY transferred both `rpc_fcu_guard` and `store_fcu_guard`
    // into the child task, while the child task has NOT yet been polled on this runtime).
    match fut.as_mut().poll(&mut cx) {
        std::task::Poll::Pending => {}
        std::task::Poll::Ready(other) => {
            panic!("expected Pending while waiting on spawned deep-reorg child, got {other:?}");
        }
    }

    // Cancel/drop the outer RPC future BEFORE the child task's first poll!
    drop(fut);

    // Immediately after dropping the outer future, `rpc_fcu_lock` MUST still be held by the
    // spawned child task (preventing any newer FCU from reordering ahead of it!).
    assert!(
        rpc_fcu_lock.try_lock().is_err(),
        "rpc_fcu_lock must remain held by the spawned deep-reorg task after outer cancellation"
    );

    // Once the runtime polls the spawned child task to completion, both locks are released.
    let _reacquired = tokio::time::timeout(std::time::Duration::from_secs(5), rpc_fcu_lock.lock())
        .await
        .expect("rpc_fcu_lock must be released once detached deep-reorg task finishes");
    assert!(!blockchain.is_reorg_in_progress());
}

#[tokio::test]
async fn shallow_fcu_rejects_header_only_sibling_and_multiblock_reorg_heads() {
    use ethrex_common::types::{Block, BlockBody, BlockHeader, Genesis};
    use ethrex_storage::EngineType;

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));

    // Canonical block A1 (with body + reachable state root).
    let a1_hdr = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        extra_data: bytes::Bytes::from_static(b"canon-a1"),
        ..Default::default()
    };
    store
        .add_block(Block::new(a1_hdr.clone(), BlockBody::default()))
        .await
        .unwrap();
    // Canonicalize A1 via the store-only path (synthetic header is not executed via EVM).
    apply_fork_choice(&store, a1_hdr.hash(), H256::zero(), H256::zero(), None)
        .await
        .expect("A1 must canonicalize cleanly via store-only FCU");
    let rpc_lock = Arc::new(tokio::sync::Mutex::new(()));
    let guard = rpc_lock.clone().lock_owned().await;

    // 1. Sibling reorg B1 (header-only, no body, SAME reachable state root as genesis!):
    //    `new_canonical_blocks` is empty for a sibling of the tip, so `head_hash` MUST NOT
    //    canonicalize as `VALID`; with #7792 it reports `MissingBodies([b1])` (SYNCING + fetch).
    let b1_hdr = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 13,
        extra_data: bytes::Bytes::from_static(b"header-only-b1"),
        ..Default::default()
    };
    store.add_block_headers(vec![b1_hdr.clone()]).await.unwrap();
    let (res_b1, guard) = apply_fork_choice_with_deep_reorg_given_head_arc(
        blockchain.clone(),
        guard,
        b1_hdr.hash(),
        Some(b1_hdr.clone()),
        H256::zero(),
        H256::zero(),
    )
    .await
    .expect("b1 join");
    assert!(
        matches!(&res_b1, Err(InvalidForkChoice::MissingBodies(missing)) if missing == &vec![b1_hdr.hash()]),
        "header-only sibling reorg head must return MissingBodies([b1]), got {res_b1:?}"
    );
    assert_eq!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(a1_hdr.hash())
    );

    // 2. Multi-block reorg C1 (has body) -> C2 (header-only, no body, reachable state root):
    //    `new_canonical_blocks` has C1 (which has a body), while head C2 has NO body -> MUST
    //    return `MissingBodies([c2])` and keep `rpc_fcu_guard` held through error return!
    let c1_hdr = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 14,
        extra_data: bytes::Bytes::from_static(b"body-c1"),
        ..Default::default()
    };
    store
        .add_block(Block::new(c1_hdr.clone(), BlockBody::default()))
        .await
        .unwrap();
    let c2_hdr = BlockHeader {
        parent_hash: c1_hdr.hash(),
        number: 2,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 26,
        extra_data: bytes::Bytes::from_static(b"header-only-c2"),
        ..Default::default()
    };
    store.add_block_headers(vec![c2_hdr.clone()]).await.unwrap();
    let (res_c2, guard) = apply_fork_choice_with_deep_reorg_given_head_arc(
        blockchain.clone(),
        guard,
        c2_hdr.hash(),
        Some(c2_hdr.clone()),
        H256::zero(),
        H256::zero(),
    )
    .await
    .expect("c2 join");
    assert!(
        matches!(&res_c2, Err(InvalidForkChoice::MissingBodies(missing)) if missing == &vec![c2_hdr.hash()]),
        "multi-block reorg with header-only head must return MissingBodies([c2]), got {res_c2:?}"
    );
    // Verify rpc_fcu_guard was returned intact on error (still locked!).
    assert!(rpc_lock.try_lock().is_err());
    drop(guard);
    assert!(rpc_lock.try_lock().is_ok());
    // 3. Multi-block shallow reorg `D1 -> D2` where both bodies exist and `D1`'s state root is
    //    reachable, but `D2`'s post-state root is unreachable -> MUST NOT return `VALID`!
    let d1_hdr = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 15,
        extra_data: bytes::Bytes::from_static(b"body-d1"),
        ..Default::default()
    };
    let d2_hdr = BlockHeader {
        parent_hash: d1_hdr.hash(),
        number: 2,
        state_root: H256::from_low_u64_be(0x9999_dead),
        timestamp: genesis.timestamp + 27,
        extra_data: bytes::Bytes::from_static(b"unreachable-head-d2"),
        ..Default::default()
    };
    store
        .add_block(Block::new(d1_hdr.clone(), BlockBody::default()))
        .await
        .unwrap();
    store
        .add_block(Block::new(d2_hdr.clone(), BlockBody::default()))
        .await
        .unwrap();
    let res_d2 = apply_fork_choice_with_hook(
        &store,
        d2_hdr.hash(),
        Some(d2_hdr.clone()),
        H256::zero(),
        H256::zero(),
        None,
        Some(blockchain.as_ref()),
        true,
        None,
    )
    .await;
    assert!(
        matches!(res_d2, Err(InvalidForkChoice::StateNotReachable)),
        "multi-block reorg with unreachable head state root must return StateNotReachable, got {res_d2:?}"
    );

    // 4. Stashed `ACCEPTED` block sharing a reachable state root (with body persisted via
    //    `stash_accepted_block`): body check precedes synchronized stash check -> MUST NOT
    //    canonicalize as `VALID`!
    let e1_hdr = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 16,
        extra_data: bytes::Bytes::from_static(b"stashed-e1"),
        ..Default::default()
    };
    store
        .stash_accepted_block(Block::new(e1_hdr.clone(), BlockBody::default()))
        .await
        .unwrap();
    let res_e1 = apply_fork_choice_with_hook(
        &store,
        e1_hdr.hash(),
        Some(e1_hdr.clone()),
        H256::zero(),
        H256::zero(),
        None,
        Some(blockchain.as_ref()),
        true,
        None,
    )
    .await;
    assert!(
        matches!(res_e1, Err(InvalidForkChoice::StateNotReachable)),
        "stashed ACCEPTED block sharing reachable state root must not return VALID, got {res_e1:?}"
    );
    assert_eq!(store.get_latest_block_number().unwrap(), 1);
    assert_eq!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(a1_hdr.hash())
    );
}

/// A forkchoice update that executes its head's branch reads the finalized block once that
/// replay is done. A header stored meanwhile on another branch, here at the head's own
/// height, is not on the replayed chain whatever its height: the update is rejected as
/// disconnected (-38002) and publishes nothing. A finalized block on that chain is taken.
#[tokio::test]
async fn branch_replay_rejects_a_finalized_block_stored_on_another_branch_during_the_replay() {
    use crate::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::{
        Bytes, H160,
        types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis},
    };
    use ethrex_storage::EngineType;

    let genesis = Genesis::try_from(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/genesis/execution-api.json"
    )))
    .unwrap();
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(genesis).await.unwrap();
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let blockchain = Blockchain::default_with_store(store.clone());

    // Block 1, stored without being executed (a payload answered ACCEPTED): the update
    // executes it, replaying the branch from genesis.
    let args = BuildPayloadArgs {
        parent: genesis_header.hash(),
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, &store, Bytes::new()).unwrap();
    let block_1 = blockchain.build_payload(template).unwrap().payload;
    let head_hash = block_1.hash();
    let other_branch = BlockHeader {
        // Not the cached hash of block 1.
        hash: Default::default(),
        extra_data: Bytes::from_static(b"another branch"),
        ..block_1.header.clone()
    };
    let other_hash = other_branch.hash();
    store.stash_accepted_block(block_1).await.unwrap();
    assert!(
        store
            .get_block_header_by_hash(other_hash)
            .unwrap()
            .is_none()
    );

    let result = with_after_reorg_replay_hook(
        move |store: &Store| {
            store
                .add_block_headers_sync(vec![other_branch.clone()])
                .unwrap()
        },
        apply_fork_choice_with_deep_reorg(&blockchain, head_hash, H256::zero(), other_hash),
    )
    .await;

    assert!(
        matches!(
            result,
            Err(InvalidForkChoice::Disconnected(
                ForkChoiceElement::Head,
                ForkChoiceElement::Finalized
            ))
        ),
        "got: {result:?}"
    );
    assert!(
        store
            .get_block_header_by_hash(other_hash)
            .unwrap()
            .is_some(),
        "the header is stored once the replay is done"
    );
    assert_eq!(store.get_latest_block_number().unwrap(), 0);
    assert_eq!(store.get_finalized_block_number().await.unwrap(), None);
    // Replayed without an overlay, the block keeps the state the replay gave it, so it
    // stays recorded as executed.
    let block_1 = store.get_block_header_by_hash(head_hash).unwrap().unwrap();
    assert!(store.can_extend_state_root(block_1.state_root).unwrap());
    assert!(!store.is_block_stashed_accepted(head_hash));

    let head = apply_fork_choice_with_deep_reorg(
        &blockchain,
        head_hash,
        H256::zero(),
        genesis_header.hash(),
    )
    .await
    .expect("genesis is on the replayed chain");
    assert_eq!(head.hash(), head_hash);
    assert_eq!(store.get_latest_block_number().unwrap(), 1);
    assert_eq!(store.get_finalized_block_number().await.unwrap(), Some(0));
}

/// An in-memory backend that fails the next `fail_next` writes committed, and nothing of them
/// lands. The error of each tells how many were left to fail, itself included.
#[derive(Debug)]
struct FailingBackend {
    inner: ethrex_storage::backend::in_memory::InMemoryBackend,
    fail_next: Arc<std::sync::atomic::AtomicUsize>,
}

struct FailingBatch {
    inner: Box<dyn ethrex_storage::api::StorageWriteBatch>,
    fail_next: Arc<std::sync::atomic::AtomicUsize>,
}

impl ethrex_storage::api::StorageWriteBatch for FailingBatch {
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        self.inner.put_batch(table, batch)
    }

    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
        self.inner.delete(table, key)
    }

    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError> {
        self.inner.delete_range(table, start, end)
    }

    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError> {
        self.inner.merge(table, key, operand)
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        let ordering = std::sync::atomic::Ordering::SeqCst;
        if let Ok(left) = self
            .fail_next
            .try_update(ordering, ordering, |left| left.checked_sub(1))
        {
            return Err(StoreError::Custom(format!(
                "simulated write failure {left}"
            )));
        }
        self.inner.commit()
    }
}

impl ethrex_storage::api::StorageBackend for FailingBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        self.inner.clear_table(table)
    }

    fn begin_read(&self) -> Result<Arc<dyn ethrex_storage::api::StorageReadView>, StoreError> {
        self.inner.begin_read()
    }

    fn begin_write(
        &self,
    ) -> Result<Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>, StoreError> {
        Ok(Box::new(FailingBatch {
            inner: self.inner.begin_write()?,
            fail_next: self.fail_next.clone(),
        }))
    }

    fn begin_locked(
        &self,
        table: &'static str,
    ) -> Result<Box<dyn ethrex_storage::api::StorageLockedView + 'static>, StoreError> {
        self.inner.begin_locked(table)
    }

    fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
        self.inner.create_checkpoint(path)
    }
}

/// A node at block 2 of a chain whose state is on disk up to there, and a block 1 of another
/// branch, stashed as `ACCEPTED`: a forkchoice update to that block replays it on a journal
/// overlay.
struct DeepReorg {
    store: Store,
    blockchain: Blockchain,
    backend: Arc<dyn ethrex_storage::api::StorageBackend>,
    fail_next: Arc<std::sync::atomic::AtomicUsize>,
    head: BlockHeader,
    side_block: BlockHeader,
    _dir: tempfile::TempDir,
}

/// Every row on disk, by table and key.
type Rows = std::collections::BTreeMap<(&'static str, Box<[u8]>), Box<[u8]>>;

impl DeepReorg {
    async fn new() -> Self {
        use crate::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::{
            Bytes, H160,
            types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis},
        };

        let fail_next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend: Arc<dyn ethrex_storage::api::StorageBackend> = Arc::new(FailingBackend {
            inner: ethrex_storage::backend::in_memory::InMemoryBackend::open().unwrap(),
            fail_next: fail_next.clone(),
        });
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        let genesis = Genesis::try_from(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        )))
        .unwrap();
        store.add_initial_state(genesis).await.unwrap();
        // No overlay is built from a journal written before the flat tables are generated.
        store.generate_flatkeyvalue().unwrap();
        let generated_by = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !store.flatkeyvalue_fully_generated().unwrap() {
            assert!(std::time::Instant::now() < generated_by);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let blockchain = Blockchain::default_with_store(store.clone());

        let build = |parent: &BlockHeader, seconds: u64| {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + seconds,
                fee_recipient: H160::zero(),
                random: H256::zero(),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::zero()),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &store, Bytes::new()).unwrap();
            blockchain.build_payload(template).unwrap().payload
        };
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        // Another timestamp: another slot of the beacon roots contract, and another state.
        let side_block = build(&genesis_header, 13);
        let block_1 = build(&genesis_header, 12);
        blockchain.add_block(block_1.clone()).unwrap();
        let block_2 = build(&block_1.header, 12);
        blockchain.add_block(block_2.clone()).unwrap();
        let head = block_2.header.clone();
        let canonical = vec![(1, block_1.hash()), (2, head.hash())];
        store
            .forkchoice_update(canonical, 2, head.hash(), None, None)
            .await
            .unwrap();
        for state_root in [block_1.header.state_root, head.state_root] {
            store.commit_state_root_to_disk(state_root).await.unwrap();
        }
        store
            .stash_accepted_block(side_block.clone())
            .await
            .unwrap();

        Self {
            store,
            blockchain,
            backend,
            fail_next,
            head,
            side_block: side_block.header,
            _dir: dir,
        }
    }

    fn rows(&self) -> Rows {
        let read = self.backend.begin_read().unwrap();
        let mut rows = Rows::new();
        for table in ethrex_storage::api::tables::TABLES {
            for row in read.prefix_iterator(table, &[]).unwrap() {
                let (key, value) = row.unwrap();
                rows.insert((table, key), value);
            }
        }
        rows
    }

    /// Asserts that the head stayed where it was, that a block can be imported on it, and that
    /// the side block does not count as executed.
    fn assert_head_kept(&self) {
        assert!(!self.blockchain.is_reorg_in_progress());
        assert_eq!(self.store.reorg_overlay_size_hint().unwrap(), (0, 0));
        assert_eq!(
            self.store.get_latest_block_header().hash(),
            self.head.hash()
        );
        assert!(self.store.can_extend_block_state(&self.head).unwrap());
        assert!(self.store.is_block_stashed_accepted(self.side_block.hash()));
    }
}

/// A deep reorg rejected once its replay is done is undone before it is answered. If the write
/// that takes back what the replay recorded fails, the store is not as it was before the
/// update: the answer is the storage error, not the rejection, which would hide it.
#[tokio::test]
async fn a_rejected_deep_reorg_that_cannot_be_undone_is_a_storage_error() {
    use ethrex_common::Bytes;

    for undo_fails in [false, true] {
        let setup = DeepReorg::new().await;
        // Stored only once the replay is done, so the update finds then that the finalized
        // block is on neither branch.
        let third_branch = BlockHeader {
            // Not the cached hash of the side block.
            hash: Default::default(),
            extra_data: Bytes::from_static(b"third branch"),
            ..setup.side_block.clone()
        };
        let finalized_hash = third_branch.hash();
        let fail_next = setup.fail_next.clone();
        let result = with_after_reorg_replay_hook(
            move |store: &Store| {
                let (overlay_entries, _) = store.reorg_overlay_size_hint().unwrap();
                assert!(overlay_entries > 0, "replayed without an overlay");
                store
                    .add_block_headers_sync(vec![third_branch.clone()])
                    .unwrap();
                fail_next.store(undo_fails.into(), std::sync::atomic::Ordering::SeqCst);
            },
            apply_fork_choice_with_deep_reorg(
                &setup.blockchain,
                setup.side_block.hash(),
                H256::zero(),
                finalized_hash,
            ),
        )
        .await;

        if undo_fails {
            assert!(
                matches!(&result, Err(InvalidForkChoice::StoreError(error))
                    if error.to_string().contains("simulated write failure")),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(
                    result,
                    Err(InvalidForkChoice::Disconnected(
                        ForkChoiceElement::Head,
                        ForkChoiceElement::Finalized
                    ))
                ),
                "{result:?}"
            );
        }
        setup.assert_head_kept();
    }
}

/// A deep reorg whose canonical commit fails is undone before it is answered, with the error of
/// the commit. If the write that undoes it fails too, the answer reports both errors: the store
/// is not as it was before the update.
#[tokio::test]
async fn a_deep_reorg_that_cannot_commit_reports_a_failed_undo_too() {
    for (failed_writes, answer) in [
        (1, "simulated write failure 1"),
        (
            2,
            "canonical commit failed (simulated write failure 2); \
             deep-reorg rollback also failed (simulated write failure 1)",
        ),
    ] {
        let setup = DeepReorg::new().await;
        let fail_next = setup.fail_next.clone();
        let result = with_after_reorg_replay_hook(
            move |store: &Store| {
                let (overlay_entries, _) = store.reorg_overlay_size_hint().unwrap();
                assert!(overlay_entries > 0, "replayed without an overlay");
                fail_next.store(failed_writes, std::sync::atomic::Ordering::SeqCst);
            },
            apply_fork_choice_with_deep_reorg(
                &setup.blockchain,
                setup.side_block.hash(),
                H256::zero(),
                H256::zero(),
            ),
        )
        .await;

        assert!(
            matches!(&result, Err(InvalidForkChoice::StoreError(error))
                if error.to_string() == answer),
            "{result:?}"
        );
        setup.assert_head_kept();
    }
}

/// A deep reorg whose replayed block cannot be flushed fails, and leaves nothing for a later
/// flush to write: a clean shutdown leaves the rows there were before the update, the marker
/// of the block as stashed among them.
#[tokio::test]
async fn a_deep_reorg_that_cannot_flush_its_replay_leaves_nothing_to_flush() {
    let setup = DeepReorg::new().await;
    let before = setup.rows();
    setup
        .fail_next
        .store(1, std::sync::atomic::Ordering::SeqCst);

    let result = apply_fork_choice_with_deep_reorg(
        &setup.blockchain,
        setup.side_block.hash(),
        H256::zero(),
        H256::zero(),
    )
    .await;

    assert!(
        matches!(&result, Err(InvalidForkChoice::StoreError(error))
            if error.to_string().contains("simulated write failure")),
        "{result:?}"
    );
    setup.assert_head_kept();
    setup.store.shutdown().await.unwrap();
    assert!(setup.rows() == before, "the rows on disk changed");
}
