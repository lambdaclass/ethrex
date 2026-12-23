//! Regression tests for deep-reorg and side-fork soundness bugs (U1, U2, U4).
//!
//! - U1: a read at a side fork whose branch point is below the disk layer must never return
//!   the canonical chain's values from disk (must return the branch's exact state or
//!   `StoreError::StateUnavailable`), including on `N+1` reads and after store reopen.
//! - U2: a deep-reorg overlay install racing the persist worker's forkchoice commit, whose
//!   reconciliation clears the previous overlay, must never lose the new overlay.
//! - U4: a deep-reorg overlay install racing the persist worker's layer install for a
//!   block must never lose the overlay.
//!
//! U2 and U4 are the same race seen from two messages: `install_overlay_for_reorg`
//! rendezvouses with the persist worker and then swaps the layer cache, but nothing stops
//! the worker from taking its copy-on-write snapshot of the old cache between the second
//! rendezvous and the swap, and publishing it after. #7754 closes it with a persist gate
//! that the worker holds while it handles a message and that every cache swap takes.
//!
//! U2 and U4 test that store-level guarantee: they hand the worker its message directly,
//! without the callers' own serialization. In the node, the live deep reorg holds the
//! forkchoice lock across the install and a forkchoice update queues its commit under
//! the same lock, so the live U2 interleaving also needs a caller that installs without
//! that lock or a commit already queued past it; U4 needs a block past `newPayload`'s
//! deep-reorg guard. Both show that `install_overlay_for_reorg`'s own claim, that a
//! rendezvous before the swap makes it safe, does not hold.
//!
//! Each round of U2 and U4 forces that ordering through test-only hooks: the install's
//! swap hook (`Store::overlay_swap_hook`) sends the message inside the swap window and
//! waits for the worker's publish hook (`store::publish_hook`), which holds the worker's
//! pre-swap result until it has seen the swap. Each round is classified by what the hooks
//! saw: `Raced`, or one of the two serialized orderings a persist gate allows. Every round
//! must keep the overlay, and a round the hooks cannot classify fails the test. On main,
//! the hooks make the worker publish after the swap: in a run of 20 rounds each, all 20
//! were `Raced` and lost the overlay.

use super::*;
use crate::api::tables::STATE_HISTORY;
use ethrex_common::Bytes;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, Genesis};
use std::sync::Mutex;
use std::sync::atomic::AtomicU8;
use std::time::{Duration, Instant};

fn account(byte: u8) -> Address {
    Address::repeat_byte(byte)
}

fn balance_update(address: Address, balance: u64) -> AccountUpdate {
    AccountUpdate {
        address,
        removed: false,
        info: Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(balance),
            nonce: 0,
        }),
        code: None,
        added_storage: Default::default(),
        removed_storage: false,
    }
}

/// Executes nothing: builds the block on `parent` that applies `updates` to its state and
/// stores it as `newPayload` would, waiting for the persist worker to install its layer.
fn store_block(store: &Store, parent: &BlockHeader, updates: &[AccountUpdate]) -> BlockHeader {
    let mut trie = store.open_state_trie(parent.state_root).unwrap();
    let list = store
        .apply_account_updates_from_trie_batch(&mut trie, updates)
        .unwrap();
    let header = BlockHeader {
        parent_hash: parent.hash(),
        number: parent.number + 1,
        gas_limit: parent.gas_limit,
        timestamp: parent.timestamp + 12,
        state_root: list.state_trie_hash,
        // Siblings at one height differ by `extra_data` as well as by state.
        extra_data: Bytes::copy_from_slice(&updates.len().to_be_bytes()),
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
            parent.state_root,
        )
        .unwrap();
    header
}

/// U1. The canonical chain `A` runs from genesis to `A6`; with a commit threshold of 4,
/// the forkchoice update to `A6` commits `A1` and `A2` to disk. `B1` is a side block on
/// genesis, executed after `A6` and before that forkchoice update, so its layer has a newer
/// id than the committed ones and is not pruned with them. Its branch point, genesis, is
/// now below the disk layer (`A2`).
///
/// `B1` only changes account `x`. Account `w` at `B1` therefore has its genesis balance,
/// 1. Disk holds `A2`'s, 102. A read at `B1` must give 1 or report that `B1`'s state is
/// unavailable; it must not give 102.
#[tokio::test]
async fn reorg_known_bugs_u1_side_fork_below_disk_layer_does_not_read_canonical_disk() {
    let (x, w) = (account(0x10), account(0x20));
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend.clone(),
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    let mut genesis = Genesis::default();
    for address in [x, w] {
        genesis.alloc.insert(
            address,
            ethrex_common::types::GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(1),
                nonce: 0,
            },
        );
    }
    store.add_initial_state(genesis).await.unwrap();
    // A synced node: complete flat key-value tables.
    store.generate_flatkeyvalue().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !store.flat_key_values_complete() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(store.flat_key_values_complete());

    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let mut canonical = Vec::new();
    let mut parent = genesis_header.clone();
    for n in 1..=6u64 {
        let header = store_block(&store, &parent, &[balance_update(w, 100 + n)]);
        canonical.push((n, header.hash()));
        parent = header;
    }
    let a2_hash = canonical[1].1;
    let a2_root = store
        .get_block_header_by_hash(a2_hash)
        .unwrap()
        .unwrap()
        .state_root;
    let b1 = store_block(&store, &genesis_header, &[balance_update(x, 999)]);
    let b2 = store_block(&store, &b1, &[balance_update(x, 1_000)]);

    store
        .forkchoice_update(canonical, 6, parent.hash(), None, None)
        .await
        .unwrap();
    store.rendezvous_persist_worker("u1").unwrap();

    // Precondition: disk is at A2. B1's layer outlives the commit today (its id is newer
    // than the committed layers'); a fix may instead drop it, and then both reads must
    // report B1's state unavailable.
    assert_eq!(
        disk_state_root(store.backend.begin_read().unwrap().as_ref()).unwrap(),
        a2_root,
        "the forkchoice update must have committed A1 and A2"
    );

    // Each read must give w's balance at B1 (genesis, 1) or report B1's state specifically
    // unavailable (`StoreError::StateUnavailable` for `b1.state_root`). Any other error,
    // missing w, or A2's balance (102) is wrong. Both readers are checked before failing.
    fn judge(
        reader: &str,
        expected_root: H256,
        read: Result<Option<U256>, StoreError>,
    ) -> Option<String> {
        match read {
            Ok(Some(balance)) if balance == U256::from(1) => None,
            Err(StoreError::StateUnavailable(err)) if err.state_root == expected_root => None,
            Err(e) => Some(format!("{reader}: unexpected error {e}")),
            Ok(other) => Some(format!("{reader} at B1 returned w = {other:?}, expected 1")),
        }
    }
    let wrong: Vec<String> = [
        judge(
            "get_account_state_by_root",
            b1.state_root,
            store
                .get_account_state_by_root(b1.state_root, w)
                .map(|s| s.map(|s| s.balance)),
        ),
        judge(
            "get_account_info_by_hash",
            b1.state_root,
            store
                .get_account_info_by_hash(b1.hash(), w)
                .map(|i| i.map(|i| i.balance)),
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    assert!(
        wrong.is_empty(),
        "reads at B1 return disk's canonical state or unexpected error: {wrong:?}"
    );
    // Storage reads, locked openers, and unreachable side-fork descendants (B2) must all
    // report StateUnavailable for their respective state roots instead of falling through to disk.
    assert!(matches!(
        store.get_storage_at_root(b1.state_root, w, H256::zero()),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    assert!(matches!(
        store.open_locked_state_trie(b1.state_root),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    assert!(matches!(
        store.open_storage_trie(hash_address_fixed(&w), b1.state_root, EMPTY_TRIE_HASH),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    assert!(matches!(
        store.open_snap_range_read_context(b1.state_root),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    assert!(matches!(
        store.get_account_state_by_root(b2.state_root, w),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b2.state_root
    ));
    assert!(matches!(
        store.get_account_info_by_hash(b2.hash(), w),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b2.state_root
    ));

    // Canonical head (A6) repeated reads (exercising the O(1) verified_flat_root fast path)
    // and N+1 (A7) reads still succeed through both readers.
    for _ in 0..3 {
        assert_eq!(
            store
                .get_account_state_by_root(parent.state_root, w)
                .unwrap()
                .map(|s| s.balance),
            Some(U256::from(106))
        );
    }
    assert_eq!(
        store
            .get_account_info_by_hash(parent.hash(), w)
            .unwrap()
            .map(|i| i.balance),
        Some(U256::from(106))
    );
    let a7 = store_block(&store, &parent, &[balance_update(w, 107)]);
    assert_eq!(
        store
            .get_account_state_by_root(a7.state_root, w)
            .unwrap()
            .map(|s| s.balance),
        Some(U256::from(107))
    );
    assert_eq!(
        store
            .get_account_info_by_hash(a7.hash(), w)
            .unwrap()
            .map(|i| i.balance),
        Some(U256::from(107))
    );

    // Reopen parity: after reopening the store over the same backend (disk at A2, empty
    // in-memory layer cache), reading B1 MUST strictly report StateUnavailable for b1.state_root
    // (never A2's 102), while reading A2 returns 102.
    let reopened = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    assert!(matches!(
        reopened.get_account_state_by_root(b1.state_root, w),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    assert!(matches!(
        reopened.get_account_info_by_hash(b1.hash(), w),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    assert!(matches!(
        reopened.open_snap_range_read_context(b1.state_root),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    let snap_ctx = reopened.open_snap_range_read_context(a2_root).unwrap();
    let snap_accounts: Vec<_> = snap_ctx.iter_accounts_from(H256::zero()).unwrap().collect();
    assert!(
        snap_accounts
            .iter()
            .any(|(h, acc)| *h == hash_address_fixed(&w) && acc.balance == U256::from(102))
    );
    assert_eq!(
        reopened
            .get_account_state_by_root(a2_root, w)
            .unwrap()
            .map(|s| s.balance),
        Some(U256::from(102))
    );
    assert_eq!(
        reopened
            .get_account_info_by_hash(a2_hash, w)
            .unwrap()
            .map(|i| i.balance),
        Some(U256::from(102))
    );
}

/// Journal entries for blocks 10 and 11 of an old chain above pivot root `0x09`, enough for
/// `install_overlay_for_reorg(11, 10, ..)` to build an overlay.
fn write_overlay_journal(backend: &Arc<dyn StorageBackend>, pivot_root: H256, first: u64) {
    let mut tx = backend.begin_write().unwrap();
    for (n, parent_root) in [
        (first, pivot_root),
        (first + 1, H256::from_low_u64_be(first)),
    ] {
        let entry = JournalEntry {
            block_hash: H256::from_low_u64_be(n),
            parent_state_root: parent_root,
            account_trie_diff: vec![(vec![0x00, n as u8], None)],
            storage_trie_diff: vec![],
            account_flat_diff: vec![],
            storage_flat_diff: vec![],
        };
        tx.put(STATE_HISTORY, &n.to_be_bytes(), &entry.encode())
            .unwrap();
    }
    tx.commit().unwrap();
}

/// A layer install for a block on an unrelated parent, with `nodes` trie nodes so the
/// worker spends a while between taking its snapshot of the cache and publishing it.
fn block_job(n: u64, nodes: usize) -> Box<BlockPersist> {
    let account_updates = (0..nodes)
        .map(|i| {
            let i = i as u32;
            (
                Nibbles::from_raw(&[(n >> 8) as u8, n as u8, (i >> 8) as u8, i as u8], false),
                vec![0xaa; 32],
            )
        })
        .collect();
    Box::new(BlockPersist {
        blocks: Vec::new(),
        codes: Vec::new(),
        blocks_already_staged: true,
        staged_entries: Vec::new(),
        persist_gen: 0,
        parent_state_root: H256::repeat_byte(0x77),
        child_state_root: H256::from_low_u64_be(0x1_0000_0000 + n),
        account_updates,
        storage_updates: Vec::new(),
        wiped_storages: Vec::new(),
        commit_depth: None,
        wait_for_flush: false,
        block_number: 1_000 + n,
        block_hash: H256::from_low_u64_be(0x2_0000_0000 + n),
        enqueued_at: None,
        ack: None,
    })
}

fn send(store: &Store, message: PersistMessage) {
    let guard = store.persist_tx.lock().unwrap();
    guard.as_ref().unwrap().send(message).unwrap();
}

fn overlay_installed(store: &Store) -> bool {
    store.trie_cache.read().unwrap().overlay().is_some()
}

/// How a round of U2 or U4 ordered the install's swap and the worker's handling of the
/// message, from what the worker's test hooks saw at its snapshot and its publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Round {
    /// The worker built its result from a snapshot taken before the swap and published it
    /// after the swap: the ordering that loses the overlay on main.
    Raced,
    /// The worker built from a pre-swap snapshot and published before the swap.
    WorkerFirst,
    /// The worker took its snapshot after the swap.
    InstallFirst,
    /// The worker took no snapshot, or did not publish what it built from a pre-swap one.
    /// It shows no ordering, so the tests fail on it.
    Inconclusive,
}

/// The swap window is open and the worker has not reached its publication.
const OPEN: u8 = 0;
/// The worker reached its publication inside the window.
const REACHED: u8 = 1;
/// The install gave up waiting and closed the window.
const CLOSED: u8 = 2;

/// Sets up the next `install_overlay_for_reorg` on `store` to race `message` against its
/// swap, and returns a function that, once the install and the worker are done, reports
/// how the round went (see `Round`). Inside the swap window, the install's swap hook
/// records the cache it is about to replace, sends `message`, and waits up to `WINDOW` for
/// the worker to reach its publication; the worker's publish hook, if it gets there while
/// the window is open, holds the worker's result until it sees the swap or `SWAP_WAIT`
/// passes. That forces the racy ordering when nothing serializes the two. The timeouts
/// only release those waits: the round is classified by whether the worker's snapshot is
/// the pre-swap cache, and whether the swap had happened when the worker published.
fn race_in_swap_window(store: &Store, message: PersistMessage) -> impl FnOnce() -> Round {
    use crate::store::publish_hook::{self, Point};
    const WINDOW: Duration = Duration::from_millis(500);
    const SWAP_WAIT: Duration = Duration::from_secs(1);
    let state = Arc::new(AtomicU8::new(OPEN));
    let pre_swap: Arc<Mutex<Option<Arc<TrieLayerCache>>>> = Arc::default();
    // `None` until the worker takes its snapshot, then whether it is the pre-swap cache.
    let snapshot_pre_swap: Arc<Mutex<Option<bool>>> = Arc::default();
    // `None` until the worker publishes, then whether the swap had happened by then.
    let swapped_at_publish: Arc<Mutex<Option<bool>>> = Arc::default();

    let (seen_pre_swap, seen) = (pre_swap.clone(), snapshot_pre_swap.clone());
    publish_hook::set(&store.trie_cache, Point::Snapshot, move |_, snapshot| {
        let pre_swap = seen_pre_swap.lock().unwrap();
        let is_pre_swap = pre_swap
            .as_ref()
            .is_some_and(|pre_swap| Arc::ptr_eq(pre_swap, snapshot));
        *seen.lock().unwrap() = Some(is_pre_swap);
    });
    let (worker_state, published) = (state.clone(), swapped_at_publish.clone());
    publish_hook::set(
        &store.trie_cache,
        Point::Publish,
        move |trie_cache, snapshot| {
            let swapped = || !Arc::ptr_eq(&trie_cache.read().unwrap(), snapshot);
            if worker_state
                .compare_exchange(OPEN, REACHED, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let start = Instant::now();
                while !swapped() && start.elapsed() < SWAP_WAIT {
                    std::thread::yield_now();
                }
            }
            *published.lock().unwrap() = Some(swapped());
        },
    );
    let sender = store.clone();
    let (install_state, install_pre_swap) = (state, pre_swap);
    store.overlay_swap_hook.set(move || {
        *install_pre_swap.lock().unwrap() = Some(sender.trie_cache.read().unwrap().clone());
        send(&sender, message);
        let start = Instant::now();
        while install_state.load(Ordering::SeqCst) == OPEN && start.elapsed() < WINDOW {
            std::thread::yield_now();
        }
        let _ = install_state.compare_exchange(OPEN, CLOSED, Ordering::SeqCst, Ordering::SeqCst);
    });
    let trie_cache = store.trie_cache.clone();
    move || {
        publish_hook::clear(&trie_cache);
        let snapshot_pre_swap = *snapshot_pre_swap.lock().unwrap();
        let swapped_at_publish = *swapped_at_publish.lock().unwrap();
        match (snapshot_pre_swap, swapped_at_publish) {
            (Some(true), Some(true)) => Round::Raced,
            (Some(true), Some(false)) => Round::WorkerFirst,
            (Some(false), _) => Round::InstallFirst,
            _ => Round::Inconclusive,
        }
    }
}

/// U4. A block arrives while a deep reorg installs its overlay. The block's layer install
/// takes a snapshot of the cache, adds the layer and publishes the result. Once
/// `install_overlay_for_reorg` has returned and the worker has handled every message, the
/// overlay must still be installed: a block handled before the swap is in the cache the
/// install replaces, and one handled after it is added on top of the overlay. A block whose
/// snapshot predates the swap must not publish a cache without the overlay, or reads at
/// the pivot skip it and read the old chain from disk.
///
/// Every round races the block against the install's swap (see `race_in_swap_window`).
#[test]
fn reorg_known_bugs_u4_block_layer_install_does_not_drop_a_concurrent_overlay() {
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = Store::from_backend(
        backend.clone(),
        dir.path().to_path_buf(),
        10_000,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    write_overlay_journal(&backend, H256::repeat_byte(0x09), 10);
    // Deterministic interleaving A (forcing TRUE `persist_gate` contention):
    // 1. Installer runs `install_overlay_for_reorg`, completes `rendezvous_persist_worker`,
    //    and pauses at `after_rendezvous_hook` (immediately BEFORE `persist_gate.lock()`).
    // 2. Main thread sends `PersistMessage::Block`. The worker acquires `persist_gate`, clones
    //    the pre-swap `trie_cache`, builds `trie_mut`, and pauses at `persist_before_swap_hook`.
    // 3. Main thread releases the installer so it contends directly on `persist_gate` (NOT on
    //    `Ping`!). Without `persist_gate`, the installer would swap immediately and be
    //    clobbered when the worker resumes; with `persist_gate`, the installer blocks until
    //    the worker writes back and releases `persist_gate`, then installs the overlay cleanly.
    {
        store.abort_reorg().unwrap();
        let (inst_past_rend_tx, inst_past_rend_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (inst_go_tx, inst_go_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let inst_past_rend_tx = Mutex::new(Some(inst_past_rend_tx));
        let inst_go_rx = Mutex::new(Some(inst_go_rx));
        *store.after_rendezvous_hook.0.lock().unwrap() = Some(Arc::new(move || {
            if let Some(tx) = inst_past_rend_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = inst_go_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }));

        let (worker_before_swap_tx, worker_before_swap_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (worker_go_tx, worker_go_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let worker_before_swap_tx = Mutex::new(Some(worker_before_swap_tx));
        let worker_go_rx = Mutex::new(Some(worker_go_rx));
        *store.persist_before_swap_hook.0.lock().unwrap() = Some(Arc::new(move || {
            if let Some(tx) = worker_before_swap_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = worker_go_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }));

        let (contended_tx, contended_rx) = std::sync::mpsc::sync_channel::<()>(1);
        *store.persist_gate_contended_hook.0.lock().unwrap() = Some(Arc::new(move || {
            let _ = contended_tx.send(());
        }));

        let installed_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let installer = {
            let store = store.clone();
            let flag = installed_flag.clone();
            std::thread::spawn(move || {
                store.install_overlay_for_reorg(11, 10, |_| None).unwrap();
                flag.store(true, Ordering::SeqCst);
            })
        };
        // Wait until installer has COMPLETED `rendezvous_persist_worker`.
        inst_past_rend_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("installer must finish rendezvous and reach after_rendezvous_hook");
        // Now enqueue Block so worker grabs `persist_gate` and snapshots the pre-swap cache.
        send(&store, PersistMessage::Block(block_job(0xdead, 32)));
        worker_before_swap_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("persist worker must reach before-swap hook while holding persist_gate");
        // Release installer and deterministically rendezvous on actual `persist_gate`
        // `WouldBlock` contention (no sleep!). If `persist_gate` were removed, this times out.
        inst_go_tx.send(()).unwrap();
        contended_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("installer must deterministically hit persist_gate WouldBlock contention");
        assert!(
            !installed_flag.load(Ordering::SeqCst),
            "install_overlay_for_reorg must remain blocked on persist_gate while worker holds it"
        );
        // Release worker: it finishes its write-back and drops `persist_gate`, allowing
        // installer to acquire `persist_gate` and install the overlay.
        worker_go_tx.send(()).unwrap();
        installer.join().unwrap();
        *store.after_rendezvous_hook.0.lock().unwrap() = None;
        *store.persist_gate_contended_hook.0.lock().unwrap() = None;
        *store.persist_before_swap_hook.0.lock().unwrap() = None;
        store.rendezvous_persist_worker("u4-det-a").unwrap();
        assert!(
            overlay_installed(&store),
            "deterministic U4 interleaving A must keep overlay installed"
        );
    }

    // Deterministic interleaving B: overlay installed first, then block layer arrives after.
    {
        store.abort_reorg().unwrap();
        store.install_overlay_for_reorg(11, 10, |_| None).unwrap();
        send(&store, PersistMessage::Block(block_job(0xbeef, 32)));
        store.rendezvous_persist_worker("u4-det-b").unwrap();
        assert!(
            overlay_installed(&store),
            "deterministic U4 interleaving B must keep overlay installed"
        );
    }

    const ROUNDS: u32 = 20;
    let mut rounds = Vec::new();
    let mut lost = 0u32;
    for round in 0..ROUNDS {
        // Start each round from a cache without an overlay.
        store.abort_reorg().unwrap();
        assert!(!overlay_installed(&store));
        let outcome = race_in_swap_window(
            &store,
            PersistMessage::Block(block_job(u64::from(round), 2_000)),
        );
        store.install_overlay_for_reorg(11, 10, |_| None).unwrap();
        store.rendezvous_persist_worker("u4").unwrap();
        rounds.push(outcome());
        if !overlay_installed(&store) {
            lost += 1;
        }
    }
    assert!(
        !rounds.contains(&Round::Inconclusive),
        "rounds that showed neither ordering: {rounds:?}"
    );
    assert_eq!(
        lost, 0,
        "{lost} of {ROUNDS} overlay installs were overwritten by a block whose layer install \
         was built from a snapshot taken before the swap (rounds: {rounds:?})"
    );
}

/// U2. A deep reorg's overlay `A` is installed and the first block on it, `T`, is a layer.
/// The forkchoice update that makes `T` canonical sends the persist worker a commit of `T`,
/// whose reconciliation folds `A` into disk and clears it. Meanwhile a second deep reorg
/// installs overlay `B`. Whichever goes first, `B` must be installed once both are done: a
/// commit before the swap leaves `B` to be installed over the reconciled cache, and a
/// commit after it finds no `T` in the fresh cache and does nothing. A commit whose
/// snapshot predates the swap must not publish its cleared cache over `B`.
///
/// Every round races the commit against `B`'s swap (see `race_in_swap_window`). A commit
/// built from a snapshot that still holds `T` must have reconciled `T`, and one built after
/// the swap must have left A's journal alone; every round must end with `B` installed.
#[test]
fn reorg_known_bugs_u2_forkchoice_reconciliation_does_not_drop_a_concurrent_overlay() {
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = Store::from_backend(
        backend.clone(),
        dir.path().to_path_buf(),
        10_000,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    let pivot_a = H256::repeat_byte(0x09);
    let pivot_b = H256::repeat_byte(0x13);
    let t_root = H256::repeat_byte(0x0a);

    // Overlay A, and T, the first new-chain block on it, as a layer.
    let install_a_and_t = || {
        write_overlay_journal(&backend, pivot_a, 10);
        write_overlay_journal(&backend, pivot_b, 20);
        store.install_overlay_for_reorg(11, 10, |_| None).unwrap();
        let mut guard = store.trie_cache.write().unwrap();
        let mut updated = (**guard).clone();
        updated.put_batch(
            pivot_a,
            t_root,
            10,
            H256::repeat_byte(0x0a),
            vec![(Nibbles::from_raw(&[0x01, 0x0a], false), vec![0x0a])],
        );
        *guard = Arc::new(updated);
    };

    // Deterministic interleaving A (forcing TRUE `persist_gate` contention on Commit):
    // 1. Installer starts `install_overlay_for_reorg(21, 20, ..)`, finishes its
    //    `rendezvous_persist_worker`, and pauses at `after_rendezvous_hook`.
    // 2. Main thread sends `PersistMessage::Commit(t_root)`. Worker acquires `persist_gate`,
    //    snapshots overlay A + layer T, and pauses at `persist_before_swap_hook`.
    // 3. Main thread releases installer -> installer contends directly on `persist_gate` (NOT
    //    on `Ping`!). Verify installer blocks while worker holds `persist_gate`.
    // 4. Main thread releases worker -> worker reconciles overlay A and drops `persist_gate`
    //    -> installer installs overlay B. Assert BOTH reconciliation AND overlay B intact!
    {
        install_a_and_t();
        let (inst_past_rend_tx, inst_past_rend_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (inst_go_tx, inst_go_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let inst_past_rend_tx = Mutex::new(Some(inst_past_rend_tx));
        let inst_go_rx = Mutex::new(Some(inst_go_rx));
        *store.after_rendezvous_hook.0.lock().unwrap() = Some(Arc::new(move || {
            if let Some(tx) = inst_past_rend_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = inst_go_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }));

        let (worker_before_swap_tx, worker_before_swap_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (worker_go_tx, worker_go_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let worker_before_swap_tx = Mutex::new(Some(worker_before_swap_tx));
        let worker_go_rx = Mutex::new(Some(worker_go_rx));
        *store.persist_before_swap_hook.0.lock().unwrap() = Some(Arc::new(move || {
            if let Some(tx) = worker_before_swap_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = worker_go_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }));

        let (contended_tx, contended_rx) = std::sync::mpsc::sync_channel::<()>(1);
        *store.persist_gate_contended_hook.0.lock().unwrap() = Some(Arc::new(move || {
            let _ = contended_tx.send(());
        }));

        let installed_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let installer = {
            let store = store.clone();
            let flag = installed_flag.clone();
            std::thread::spawn(move || {
                store.install_overlay_for_reorg(21, 20, |_| None).unwrap();
                flag.store(true, Ordering::SeqCst);
            })
        };
        inst_past_rend_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("installer must finish rendezvous and reach after_rendezvous_hook");
        send(&store, PersistMessage::Commit(t_root));
        worker_before_swap_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("persist worker must reach Commit before-swap hook while holding persist_gate");
        inst_go_tx.send(()).unwrap();
        contended_rx.recv_timeout(Duration::from_secs(5)).expect(
            "installer must deterministically hit persist_gate WouldBlock contention on Commit",
        );
        assert!(
            !installed_flag.load(Ordering::SeqCst),
            "install_overlay_for_reorg must remain blocked on persist_gate while Commit holds it"
        );
        worker_go_tx.send(()).unwrap();
        installer.join().unwrap();
        *store.after_rendezvous_hook.0.lock().unwrap() = None;
        *store.persist_gate_contended_hook.0.lock().unwrap() = None;
        *store.persist_before_swap_hook.0.lock().unwrap() = None;
        store.rendezvous_persist_worker("u2-det-a").unwrap();
        let has_overlay_b = store
            .trie_cache
            .read()
            .unwrap()
            .overlay()
            .is_some_and(|ov| ov.to_block() == 20 && ov.serves_root() == pivot_b);
        assert!(
            has_overlay_b,
            "deterministic U2 interleaving A must keep overlay B installed"
        );
        let entry = store
            .backend
            .begin_read()
            .unwrap()
            .get(STATE_HISTORY, &10u64.to_be_bytes())
            .unwrap()
            .map(|bytes| JournalEntry::decode(&bytes).unwrap());
        assert!(
            entry.is_none_or(|e| e.block_hash != H256::from_low_u64_be(10)),
            "deterministic U2 interleaving A must have reconciled overlay A"
        );
    }

    // Deterministic interleaving B: overlay B installed first, then stale Commit(t_root) runs.
    {
        write_overlay_journal(&backend, pivot_a, 10);
        write_overlay_journal(&backend, pivot_b, 20);
        store.install_overlay_for_reorg(11, 10, |_| None).unwrap();
        store.install_overlay_for_reorg(21, 20, |_| None).unwrap();
        send(&store, PersistMessage::Commit(t_root));
        store.rendezvous_persist_worker("u2-det-b").unwrap();
        let has_overlay_b = store
            .trie_cache
            .read()
            .unwrap()
            .overlay()
            .is_some_and(|ov| ov.to_block() == 20 && ov.serves_root() == pivot_b);
        assert!(
            has_overlay_b,
            "deterministic U2 interleaving B must keep overlay B installed"
        );
    }

    const ROUNDS: u32 = 20;
    let mut rounds = Vec::new();
    let mut failures = Vec::new();
    for round in 0..ROUNDS {
        install_a_and_t();
        let outcome = race_in_swap_window(&store, PersistMessage::Commit(t_root));
        store.install_overlay_for_reorg(21, 20, |_| None).unwrap();
        store.rendezvous_persist_worker("u2").unwrap();
        let outcome = outcome();
        rounds.push(outcome);
        // B (pivot at block 20) must be the installed overlay.
        let overlay = store.trie_cache.read().unwrap().overlay().cloned();
        if !overlay
            .as_ref()
            .is_some_and(|ov| ov.to_block() == 20 && ov.serves_root() == pivot_b)
        {
            failures.push(format!(
                "round {round} ({outcome:?}): the overlay is {:?}, not B (to_block=20, root={pivot_b:#x})",
                overlay.as_ref().map(|ov| (ov.to_block(), ov.serves_root()))
            ));
        }
        // A commit built before the swap reconciles: it journals T at block 10 over the
        // entry for A's block 10 this round wrote. Commit errors are only logged, so check.
        // One built after it finds no T in B's fresh cache and leaves A's entry.
        if outcome != Round::Inconclusive {
            let entry = store
                .backend
                .begin_read()
                .unwrap()
                .get(STATE_HISTORY, &10u64.to_be_bytes())
                .unwrap()
                .map(|bytes| JournalEntry::decode(&bytes).unwrap());
            let journaled = entry.map(|entry| entry.block_hash);
            let expected = if outcome == Round::InstallFirst {
                H256::from_low_u64_be(10)
            } else {
                H256::repeat_byte(0x0a)
            };
            if journaled != Some(expected) {
                failures.push(format!(
                    "round {round} ({outcome:?}): block 10 journals {journaled:?}, not \
                     {expected:?}"
                ));
            }
        }
    }
    assert!(
        !rounds.contains(&Round::Inconclusive),
        "rounds that showed neither ordering: {rounds:?}"
    );
    assert!(
        failures.is_empty(),
        "{} of {ROUNDS} rounds went wrong (rounds: {rounds:?}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn install_overlay_at_current_edge_rejects_stale_edge_and_abort_clears_despite_flush_error() {
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = Store::from_backend(
        backend.clone(),
        dir.path().to_path_buf(),
        10_000,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    let pivot = H256::repeat_byte(0x09);
    write_overlay_journal(&backend, pivot, 10);

    // Calling with a stale edge (10 when STATE_HISTORY holds 11) must fail and leave no overlay.
    let empty_hashes = HashMap::new();
    assert!(
        store
            .install_overlay_for_reorg_at_current_edge(10, 10, &empty_hashes)
            .is_err()
    );
    assert!(!overlay_installed(&store));

    // Calling with the current edge (11) succeeds.
    store
        .install_overlay_for_reorg_at_current_edge(11, 10, &empty_hashes)
        .unwrap();
    assert!(overlay_installed(&store));

    // Even if the persist worker has a deferred flush error, `abort_reorg` must STILL clear
    // the overlay before propagating the drain error.
    record_flush_error(
        &store.last_flush_error,
        StoreError::Custom("injected deferred flush error".to_string()),
    );
    assert!(store.abort_reorg().is_err());
    assert!(
        !overlay_installed(&store),
        "abort_reorg must clear the overlay even when rendezvous reports a deferred flush error"
    );
}

#[tokio::test]
async fn speculative_depth_commit_suppression_prevents_losing_branch_from_promoting_to_disk() {
    let (x, w) = (account(0x10), account(0x20));
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        2,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    let mut genesis = Genesis::default();
    for address in [x, w] {
        genesis.alloc.insert(
            address,
            ethrex_common::types::GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(1),
                nonce: 0,
            },
        );
    }
    store.add_initial_state(genesis).await.unwrap();
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let initial_disk_root = disk_state_root(store.backend.begin_read().unwrap().as_ref()).unwrap();

    // Canonical A1 is resident in memory (commit_threshold = 2).
    let a1 = store_block(&store, &genesis_header, &[balance_update(w, 42)]);
    store
        .forkchoice_update(vec![(1, a1.hash())], 1, a1.hash(), None, None)
        .await
        .unwrap();

    // Speculative full sync holds depth-commit suppression (outer + detached blocking worker
    // clone). Even WITHOUT any concurrent FCU bumping `fcu_epoch`, executing competing branch
    // B1..B4 past `commit_depth: Some(2)` MUST NOT promote B1/B2 to disk or prune A1!
    store.suppress_speculative_depth_commits();
    store.suppress_speculative_depth_commits();

    let mut parent = genesis_header.clone();
    for n in 1..=4u64 {
        let mut trie = store.open_state_trie(parent.state_root).unwrap();
        let list = store
            .apply_account_updates_from_trie_batch(&mut trie, &[balance_update(x, 100 + n)])
            .unwrap();
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            gas_limit: parent.gas_limit,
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
                    wait_for_flush: true,
                },
                parent.state_root,
            )
            .unwrap();
        parent = header;
    }

    // Dropping the outer suppressor (simulating async future cancellation while a blocking
    // thread still holds its clone) MUST keep suppression active for B5 as well!
    store.release_speculative_depth_commits();
    {
        let mut trie = store.open_state_trie(parent.state_root).unwrap();
        let list = store
            .apply_account_updates_from_trie_batch(&mut trie, &[balance_update(x, 105)])
            .unwrap();
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            gas_limit: parent.gas_limit,
            timestamp: parent.timestamp + 12,
            state_root: list.state_trie_hash,
            extra_data: Bytes::from(vec![0xb5]),
            ..Default::default()
        };
        let block = Block::new(header, BlockBody::default());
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
                    wait_for_flush: true,
                },
                parent.state_root,
            )
            .unwrap();
    }
    store.rendezvous_persist_worker("depth_suppress").unwrap();
    store.release_speculative_depth_commits();

    // Disk must STILL be at genesis, and canonical A1 must remain readable and extendable!
    assert_eq!(
        disk_state_root(store.backend.begin_read().unwrap().as_ref()).unwrap(),
        initial_disk_root,
        "suppressed speculative depth commits must not promote losing branch to disk"
    );
    assert!(store.can_extend_state_root(a1.state_root).unwrap());
    assert_eq!(
        store
            .get_account_state_by_root(a1.state_root, w)
            .unwrap()
            .map(|s| s.balance),
        Some(U256::from(42))
    );
}

#[tokio::test]
async fn verified_flat_roots_memo_caches_multiple_roots_and_invalidates_on_commit() {
    let w = account(0x20);
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        2,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    let mut genesis = Genesis::default();
    genesis.alloc.insert(
        w,
        ethrex_common::types::GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(1),
            nonce: 0,
        },
    );
    store.add_initial_state(genesis).await.unwrap();
    store.generate_flatkeyvalue().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !store.flat_key_values_complete() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(store.flat_key_values_complete());

    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    // Prime cached_disk_root at genesis so `apply_trie_phase1` propagates verification in O(1)
    // as each subsequent block layer is installed.
    assert_eq!(
        store
            .get_account_state_by_root(genesis_header.state_root, w)
            .unwrap()
            .map(|s| s.balance),
        Some(U256::from(1))
    );
    let a1 = store_block(&store, &genesis_header, &[balance_update(w, 11)]);
    let a2 = store_block(&store, &a1, &[balance_update(w, 12)]);
    let a3 = store_block(&store, &a2, &[balance_update(w, 13)]);
    let a4 = store_block(&store, &a3, &[balance_update(w, 14)]);
    let a5 = store_block(&store, &a4, &[balance_update(w, 15)]);
    let b1 = store_block(&store, &genesis_header, &[balance_update(w, 21)]);
    let b2 = store_block(&store, &b1, &[balance_update(w, 22)]);

    let memo_gen = store.trie_commits.generation();
    // All 7 newly installed layered roots (>4!) were propagated in O(1) on layer install
    // without thrashing or repeating ancestry walks.
    for (root, expected) in [
        (a1.state_root, 11u64),
        (a2.state_root, 12),
        (a3.state_root, 13),
        (a4.state_root, 14),
        (a5.state_root, 15),
        (b1.state_root, 21),
        (b2.state_root, 22),
    ] {
        assert!(
            store.trie_commits.is_verified_flat_root(memo_gen, root),
            "root {root:#x} must be pre-verified in O(1) across >4 layered roots"
        );
        assert_eq!(
            store
                .get_account_state_by_root(root, w)
                .unwrap()
                .map(|s| s.balance),
            Some(U256::from(expected))
        );
    }
    // Cycling repeatedly across all 7 roots leaves every single one verified (zero FIFO thrash).
    for _ in 0..3 {
        for (root, expected) in [
            (a1.state_root, 11u64),
            (a2.state_root, 12),
            (a3.state_root, 13),
            (a4.state_root, 14),
            (a5.state_root, 15),
            (b1.state_root, 21),
            (b2.state_root, 22),
        ] {
            assert!(store.trie_commits.is_verified_flat_root(memo_gen, root));
            assert_eq!(
                store
                    .get_account_state_by_root(root, w)
                    .unwrap()
                    .map(|s| s.balance),
                Some(U256::from(expected))
            );
        }
    }

    // Committing A1 to disk advances commit generation; previously memoized B1 is no longer
    // reachable from disk (A1) and MUST immediately report `StateUnavailable`.
    store
        .forkchoice_update(
            vec![(1, a1.hash()), (2, a2.hash()), (3, a3.hash())],
            3,
            a3.hash(),
            None,
            None,
        )
        .await
        .unwrap();
    store.rendezvous_persist_worker("memo_invalidate").unwrap();
    let new_gen = store.trie_commits.generation();
    assert_ne!(new_gen, memo_gen);
    assert!(
        !store
            .trie_commits
            .is_verified_flat_root(new_gen, b1.state_root)
    );
    assert!(matches!(
        store.get_account_state_by_root(b1.state_root, w),
        Err(StoreError::StateUnavailable(err)) if err.state_root == b1.state_root
    ));
    assert_eq!(
        store
            .get_account_state_by_root(a3.state_root, w)
            .unwrap()
            .map(|s| s.balance),
        Some(U256::from(13))
    );
}

#[tokio::test]
async fn fcu_epoch_subscription_skips_notify_when_idle_and_wakes_active_waiters() {
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();

    // With zero subscribers, `bump_fcu_epoch` advances `fcu_epoch` without touching the watch
    // channel (waiter counter stays 0).
    assert_eq!(store.fcu_epoch_waiters.load(Ordering::SeqCst), 0);
    let e1 = store.bump_fcu_epoch();
    assert_eq!(e1, 1);
    assert_eq!(*store.fcu_epoch_tx.borrow(), 0);

    // Subscribing increments waiters and wakes cleanly on the next `bump_fcu_epoch`.
    let mut sub = store.subscribe_fcu_epoch();
    assert_eq!(store.fcu_epoch_waiters.load(Ordering::SeqCst), 1);
    let e2 = store.bump_fcu_epoch();
    assert_eq!(e2, 2);
    tokio::time::timeout(Duration::from_secs(2), sub.changed())
        .await
        .expect("subscriber must wake on bump_fcu_epoch")
        .expect("channel open");
    assert_eq!(store.fcu_epoch(), 2);

    // Dropping the subscription returns waiter count to 0 so ordinary FCUs stay lock-free.
    drop(sub);
    assert_eq!(store.fcu_epoch_waiters.load(Ordering::SeqCst), 0);
    let e3 = store.bump_fcu_epoch();
    assert_eq!(e3, 3);
    assert_eq!(*store.fcu_epoch_tx.borrow(), 2);
}

#[tokio::test]
async fn verified_flat_root_cannot_pair_with_older_pre_install_snapshot() {
    let w = account(0x30);
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    let mut genesis = Genesis::default();
    genesis.alloc.insert(
        w,
        ethrex_common::types::GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(1),
            nonce: 0,
        },
    );
    store.add_initial_state(genesis).await.unwrap();
    store.generate_flatkeyvalue().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !store.flat_key_values_complete() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(store.flat_key_values_complete());

    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    // Prime `cached_disk_root` so `get_account_state_by_root` enters the direct flat-KV path.
    assert_eq!(
        store
            .get_account_state_by_root(genesis_header.state_root, w)
            .unwrap()
            .map(|s| s.balance),
        Some(U256::from(1))
    );

    // Pre-compute child block A1's updates (balance 1 -> 999) WITHOUT installing it yet.
    let mut trie = store.open_state_trie(genesis_header.state_root).unwrap();
    let a1_list = store
        .apply_account_updates_from_trie_batch(&mut trie, &[balance_update(w, 999)])
        .unwrap();
    let a1_header = BlockHeader {
        parent_hash: genesis_header.hash(),
        number: 1,
        gas_limit: genesis_header.gas_limit,
        timestamp: genesis_header.timestamp + 12,
        state_root: a1_list.state_trie_hash,
        extra_data: Bytes::from(vec![0xa1]),
        ..Default::default()
    };
    let a1_root = a1_header.state_root;

    // Pause a reader for `a1_root` immediately AFTER `gated_snapshot(a1_root)` (holding the
    // pre-install snapshot that does NOT contain A1), install A1 (publishing A1 into
    // `trie_cache` AND `verified_flat_roots` at the same commit_gen), then resume the reader.
    let (paused_tx, paused_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let resume_rx = Arc::new(Mutex::new(resume_rx));
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    *store.flat_read_after_snapshot_hook.0.lock().unwrap() = Some(Arc::new(move || {
        if !fired.swap(true, Ordering::SeqCst) {
            let _ = paused_tx.send(());
            let _ = resume_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    }));

    let reader = {
        let store = store.clone();
        std::thread::spawn(move || store.get_account_state_by_root(a1_root, w))
    };

    paused_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reader must pause right after acquiring pre-install snapshot");

    // Install A1 while reader holds the old pre-install snapshot; `apply_trie_phase1`
    // publishes A1 into `verified_flat_roots` without changing `commit_gen`.
    let gen_before = store.trie_commits.generation();
    store
        .store_block_updates_with_parent_state_root(
            UpdateBatch {
                account_updates: a1_list.state_updates,
                storage_updates: a1_list.storage_updates,
                wiped_storages: a1_list.wiped_storages,
                blocks: vec![Block::new(a1_header, BlockBody::default())],
                receipts: vec![],
                code_updates: a1_list.code_updates,
                commit_depth: None,
                wait_for_flush: true,
            },
            genesis_header.state_root,
        )
        .unwrap();
    assert_eq!(store.trie_commits.generation(), gen_before);
    assert!(
        store
            .trie_commits
            .is_verified_flat_root(gen_before, a1_root)
    );

    // Resume reader: it MUST NOT pair the newly published verification with its pre-install
    // snapshot to return canonical disk balance 1; it must return A1's exact balance 999!
    resume_tx.send(()).unwrap();
    let balance = reader
        .join()
        .unwrap()
        .expect("reader must succeed on newly installed root")
        .map(|s| s.balance);
    *store.flat_read_after_snapshot_hook.0.lock().unwrap() = None;
    assert_eq!(
        balance,
        Some(U256::from(999)),
        "reader holding pre-install snapshot must never return stale disk balance 1"
    );
}

#[tokio::test]
async fn wait_for_persistence_idle_since_detects_error_consumed_by_another_caller() {
    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();

    let prior_epoch = store.persistence_error_epoch();
    record_flush_error(
        &store.last_flush_error,
        StoreError::Custom("simulated async block flush failure".to_string()),
    );
    // Simulate a concurrent `newPayload` caller draining `last_flush_error` first.
    assert!(take_last_flush_error(&store.last_flush_error).is_err());
    // Plain `wait_for_persistence_idle` no longer sees the drained slot, but
    // `wait_for_persistence_idle_since(prior_epoch)` MUST still fail via `flush_error_epoch`!
    assert!(
        store
            .wait_for_persistence_idle_since(prior_epoch)
            .await
            .is_err(),
        "batch waiter must still observe deferred persistence error even if another caller consumed the slot"
    );
}

#[tokio::test]
async fn snap_publication_advances_flushed_upto_and_survives_reopen() {
    use ethrex_common::types::{Block, BlockBody, BlockHeader, Genesis};

    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend.clone(),
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    store
        .add_initial_state(Genesis::default())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).unwrap().unwrap();

    // Seed preexisting canonical chain 1..=2 with state root R_A and lower durable watermark 2.
    let state_root_a = H256::from_low_u64_be(0xaaaa);
    let mut a_parent = genesis.hash();
    let mut a_chain = Vec::new();
    for num in 1..=2 {
        let hdr = BlockHeader {
            parent_hash: a_parent,
            number: num,
            state_root: state_root_a,
            timestamp: genesis.timestamp + num * 12,
            ..Default::default()
        };
        a_parent = hdr.hash();
        store
            .add_block(Block::new(hdr.clone(), BlockBody::default()))
            .await
            .unwrap();
        a_chain.push((num, hdr.hash()));
    }
    a_chain.reverse();
    store
        .forkchoice_update(a_chain, 2, a_parent, None, None)
        .await
        .unwrap();
    store.advance_flushed_upto(2).unwrap();
    assert_eq!(store.read_flushed_upto().unwrap(), 2);

    // Begin destructive Snap recovery, then publish recovered pivot at height 5 with distinct
    // state root R_B via `forkchoice_update_from_snap_locked`.
    store
        .invalidate_flatkeyvalue_for_snap_recovery()
        .await
        .unwrap();
    assert!(store.is_snap_recovery_in_progress().unwrap());

    let state_root_b = H256::from_low_u64_be(0xbbbb);
    let mut b_parent = genesis.hash();
    let mut b_headers = Vec::new();
    for num in 1..=5 {
        let hdr = BlockHeader {
            parent_hash: b_parent,
            number: num,
            state_root: state_root_b,
            timestamp: genesis.timestamp + num * 12 + 1,
            ..Default::default()
        };
        b_parent = hdr.hash();
        b_headers.push(hdr);
    }
    let pivot = b_headers.last().unwrap().clone();
    store.add_block_headers(b_headers.clone()).await.unwrap();
    store
        .add_block(Block::new(pivot.clone(), BlockBody::default()))
        .await
        .unwrap();
    let b_chain: Vec<(u64, H256)> = b_headers
        .iter()
        .rev()
        .map(|h| (h.number, h.hash()))
        .collect();
    let fcu_guard = store.lock_fcu().await;
    store
        .forkchoice_update_from_snap_locked(fcu_guard, b_chain, 5, pivot.hash(), None, None)
        .await
        .unwrap();
    assert!(!store.is_snap_recovery_in_progress().unwrap());
    assert_eq!(
        store.read_flushed_upto().unwrap(),
        5,
        "Snap publication must advance durable flushed_upto watermark atomically to pivot height"
    );
    drop(store);

    // Reopen on the same backend (simulating restart before any subsequent block flush):
    // `load_initial_state` -> `anchor_to_durable_head` MUST anchor at height 5 (NOT rewind to 2).
    let reopened = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    reopened.load_initial_state().await.unwrap();
    assert_eq!(reopened.get_latest_block_number().unwrap(), 5);
    assert_eq!(
        reopened.get_canonical_block_hash_sync(5).unwrap(),
        Some(pivot.hash())
    );
    assert_eq!(reopened.get_latest_block_header().state_root, state_root_b);
    assert!(!reopened.is_snap_recovery_in_progress().unwrap());
}

#[tokio::test]
async fn failed_same_head_fcu_advancing_finalized_returns_store_error_not_success() {
    use crate::api::{StorageLockedView, StorageReadView, StorageWriteBatch};
    use crate::backend::in_memory::InMemoryBackend;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct FailNextCommitBackend {
        inner: InMemoryBackend,
        fail_next_commit: Arc<AtomicBool>,
    }

    struct FailNextCommitTx {
        inner: Box<dyn StorageWriteBatch>,
        fail_next_commit: Arc<AtomicBool>,
        buffered_puts: Vec<(&'static str, Vec<u8>, Vec<u8>)>,
        saw_chain_data: bool,
    }

    impl StorageWriteBatch for FailNextCommitTx {
        fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
            if self.fail_next_commit.load(Ordering::SeqCst) {
                if table == CHAIN_DATA {
                    self.saw_chain_data = true;
                }
                self.buffered_puts
                    .push((table, key.to_vec(), value.to_vec()));
                return Ok(());
            }
            self.inner.put(table, key, value)
        }
        fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
            if self.fail_next_commit.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.inner.delete(table, key)
        }
        fn delete_range(
            &mut self,
            table: &'static str,
            start: &[u8],
            end: &[u8],
        ) -> Result<(), StoreError> {
            if self.fail_next_commit.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.inner.delete_range(table, start, end)
        }
        fn put_batch(
            &mut self,
            table: &'static str,
            batch: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), StoreError> {
            if self.fail_next_commit.load(Ordering::SeqCst) {
                if table == CHAIN_DATA {
                    self.saw_chain_data = true;
                }
                for (k, v) in batch {
                    self.buffered_puts.push((table, k, v));
                }
                return Ok(());
            }
            self.inner.put_batch(table, batch)
        }
        fn merge(
            &mut self,
            table: &'static str,
            key: &[u8],
            operand: &[u8],
        ) -> Result<(), StoreError> {
            if self.fail_next_commit.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.inner.merge(table, key, operand)
        }
        fn commit(&mut self) -> Result<(), StoreError> {
            if self.saw_chain_data && self.fail_next_commit.swap(false, Ordering::SeqCst) {
                self.buffered_puts.clear();
                return Err(StoreError::Custom("simulated pre-commit rejection".into()));
            }
            for (table, key, value) in self.buffered_puts.drain(..) {
                self.inner.put(table, &key, &value)?;
            }
            self.inner.commit()
        }
    }

    impl StorageBackend for FailNextCommitBackend {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }
        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            self.inner.begin_read()
        }
        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch>, StoreError> {
            Ok(Box::new(FailNextCommitTx {
                inner: self.inner.begin_write()?,
                fail_next_commit: self.fail_next_commit.clone(),
                buffered_puts: Vec::new(),
                saw_chain_data: false,
            }))
        }
        fn begin_locked(
            &self,
            table: &'static str,
        ) -> Result<Box<dyn StorageLockedView>, StoreError> {
            self.inner.begin_locked(table)
        }
        fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }
    }

    let fail_next_commit = Arc::new(AtomicBool::new(false));
    let backend: Arc<dyn StorageBackend> = Arc::new(FailNextCommitBackend {
        inner: InMemoryBackend::open().unwrap(),
        fail_next_commit: fail_next_commit.clone(),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    store.add_initial_state(Genesis::default()).await.unwrap();
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let h1 = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        ..Default::default()
    };
    store
        .add_block(Block::new(h1.clone(), BlockBody::default()))
        .await
        .unwrap();
    store
        .forkchoice_update(vec![(1, h1.hash())], 1, h1.hash(), Some(0), Some(0))
        .await
        .unwrap();
    let epoch_before = store.fcu_epoch();

    // Arm pre-commit write rejection on a same-head FCU that advances finalized 0 -> 1.
    // Ambiguous-commit reconciliation MUST detect that finalized did not land on disk and
    // return `Err(StoreError)`, without advancing `fcu_epoch` or in-memory finalized state.
    fail_next_commit.store(true, Ordering::SeqCst);
    let err = store
        .forkchoice_update(vec![], 1, h1.hash(), Some(1), Some(1))
        .await
        .expect_err("rejected same-head finality update must return StoreError, never Ok");
    assert!(
        err.to_string().contains("simulated pre-commit rejection"),
        "unexpected error: {err:?}"
    );
    assert_eq!(store.fcu_epoch(), epoch_before);
    assert_eq!(store.get_finalized_block_number().await.unwrap(), Some(0));
}

#[tokio::test]
async fn ambiguous_stash_commit_error_forces_durable_marker_lookup() {
    use crate::api::{StorageLockedView, StorageReadView, StorageWriteBatch};
    use crate::backend::in_memory::InMemoryBackend;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct ApplyThenErrorCommitBackend {
        inner: InMemoryBackend,
        error_next_commit: Arc<AtomicBool>,
    }

    struct ApplyThenErrorCommitTx {
        inner: Box<dyn StorageWriteBatch>,
        error_next_commit: Arc<AtomicBool>,
        saw_misc_values: bool,
    }

    impl StorageWriteBatch for ApplyThenErrorCommitTx {
        fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
            if table == MISC_VALUES {
                self.saw_misc_values = true;
            }
            self.inner.put(table, key, value)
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
        fn put_batch(
            &mut self,
            table: &'static str,
            batch: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), StoreError> {
            self.inner.put_batch(table, batch)
        }
        fn merge(
            &mut self,
            table: &'static str,
            key: &[u8],
            operand: &[u8],
        ) -> Result<(), StoreError> {
            self.inner.merge(table, key, operand)
        }
        fn commit(&mut self) -> Result<(), StoreError> {
            self.inner.commit()?;
            if self.saw_misc_values && self.error_next_commit.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Custom(
                    "simulated ambiguous post-write error".into(),
                ));
            }
            Ok(())
        }
    }

    impl StorageBackend for ApplyThenErrorCommitBackend {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }
        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            self.inner.begin_read()
        }
        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch>, StoreError> {
            Ok(Box::new(ApplyThenErrorCommitTx {
                inner: self.inner.begin_write()?,
                error_next_commit: self.error_next_commit.clone(),
                saw_misc_values: false,
            }))
        }
        fn begin_locked(
            &self,
            table: &'static str,
        ) -> Result<Box<dyn StorageLockedView>, StoreError> {
            self.inner.begin_locked(table)
        }
        fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }
    }

    let error_next_commit = Arc::new(AtomicBool::new(false));
    let backend: Arc<dyn StorageBackend> = Arc::new(ApplyThenErrorCommitBackend {
        inner: InMemoryBackend::open().unwrap(),
        error_next_commit: error_next_commit.clone(),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    store.add_initial_state(Genesis::default()).await.unwrap();
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let pivot = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        ..Default::default()
    };

    // Simulate an ambiguous commit where `BODIES` + durable `STASHED_ACCEPTED` marker landed
    // on disk while `tx.commit()` still returned `Err`: `stash_accepted_block` MUST latch
    // overflow so `try_is_block_stashed_accepted` consults disk and returns `Ok(true)`.
    error_next_commit.store(true, Ordering::SeqCst);
    let err = store
        .stash_accepted_block(Block::new(pivot.clone(), BlockBody::default()))
        .await
        .expect_err("ambiguous stash commit must propagate error");
    assert!(err.to_string().contains("ambiguous post-write error"));
    assert!(
        store.has_block_body_sync(pivot.hash()).unwrap(),
        "body landed on disk during ambiguous commit"
    );
    assert!(
        store.try_is_block_stashed_accepted(pivot.hash()).unwrap(),
        "durable stash marker must be observed after ambiguous stash commit error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indeterminate_fcu_commit_preserves_quiesce_and_fails_closed_on_reads() {
    use crate::api::{StorageLockedView, StorageReadView, StorageWriteBatch};
    use crate::backend::in_memory::InMemoryBackend;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct IndeterminateFcuBackend {
        inner: InMemoryBackend,
        fail_next_chain_commit: Arc<AtomicBool>,
        fail_next_snapshot_read: Arc<AtomicBool>,
        reconcile_entered: Arc<std::sync::Barrier>,
        reconcile_release: Arc<std::sync::Barrier>,
        arm_barrier: Arc<AtomicBool>,
    }

    struct IndeterminateFcuTx {
        inner: Box<dyn StorageWriteBatch>,
        fail_next_chain_commit: Arc<AtomicBool>,
        saw_chain_data: bool,
    }

    impl StorageWriteBatch for IndeterminateFcuTx {
        fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
            if table == CHAIN_DATA {
                self.saw_chain_data = true;
            }
            self.inner.put(table, key, value)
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
        fn put_batch(
            &mut self,
            table: &'static str,
            batch: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), StoreError> {
            self.inner.put_batch(table, batch)
        }
        fn merge(
            &mut self,
            table: &'static str,
            key: &[u8],
            operand: &[u8],
        ) -> Result<(), StoreError> {
            self.inner.merge(table, key, operand)
        }
        fn commit(&mut self) -> Result<(), StoreError> {
            self.inner.commit()?;
            if self.saw_chain_data && self.fail_next_chain_commit.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Custom("simulated ambiguous fcu commit".into()));
            }
            Ok(())
        }
    }

    impl StorageBackend for IndeterminateFcuBackend {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }
        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            self.inner.begin_read()
        }
        fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            if self.arm_barrier.swap(false, Ordering::SeqCst) {
                self.reconcile_entered.wait();
                self.reconcile_release.wait();
            }
            if self.fail_next_snapshot_read.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Custom("simulated snapshot read failure".into()));
            }
            self.inner.begin_snapshot_read()
        }
        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch>, StoreError> {
            Ok(Box::new(IndeterminateFcuTx {
                inner: self.inner.begin_write()?,
                fail_next_chain_commit: self.fail_next_chain_commit.clone(),
                saw_chain_data: false,
            }))
        }
        fn begin_locked(
            &self,
            table: &'static str,
        ) -> Result<Box<dyn StorageLockedView>, StoreError> {
            self.inner.begin_locked(table)
        }
        fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }
    }

    let fail_next_chain_commit = Arc::new(AtomicBool::new(false));
    let fail_next_snapshot_read = Arc::new(AtomicBool::new(false));
    let reconcile_entered = Arc::new(std::sync::Barrier::new(2));
    let reconcile_release = Arc::new(std::sync::Barrier::new(2));
    let arm_barrier = Arc::new(AtomicBool::new(false));
    let backend: Arc<dyn StorageBackend> = Arc::new(IndeterminateFcuBackend {
        inner: InMemoryBackend::open().unwrap(),
        fail_next_chain_commit: fail_next_chain_commit.clone(),
        fail_next_snapshot_read: fail_next_snapshot_read.clone(),
        reconcile_entered: reconcile_entered.clone(),
        reconcile_release: reconcile_release.clone(),
        arm_barrier: arm_barrier.clone(),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::from_backend(
        backend,
        dir.path().to_path_buf(),
        4,
        DEFAULT_PERSIST_CHANNEL_CAPACITY,
    )
    .unwrap();
    store.add_initial_state(Genesis::default()).await.unwrap();
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let h1 = BlockHeader {
        parent_hash: genesis.hash(),
        number: 1,
        state_root: genesis.state_root,
        timestamp: genesis.timestamp + 12,
        ..Default::default()
    };
    store
        .add_block(Block::new(h1.clone(), BlockBody::default()))
        .await
        .unwrap();
    let sync_epoch = store.sync_inputs_epoch();
    store.remember_synced(sync_epoch);
    assert!(store.is_known_synced());

    // Seed a non-zero safe_commit_root and quiesce it, then trigger an indeterminate FCU commit
    // (both commit error and snapshot-reconciliation read failure), while a concurrent reader
    // calls `get_canonical_block_hash_sync(1)` mid-reconciliation.
    *store.safe_commit_root.write().unwrap() = genesis.state_root;
    let fcu_guard = store.lock_fcu().await;
    let quiesce_guard = store
        .quiesce_safe_commits_for_reorg(&fcu_guard)
        .await
        .unwrap();
    fail_next_chain_commit.store(true, Ordering::SeqCst);
    fail_next_snapshot_read.store(true, Ordering::SeqCst);
    arm_barrier.store(true, Ordering::SeqCst);

    // Spawn a concurrent reader BEFORE starting FCU and park it via two deterministic hooks:
    // 1. `set_canonical_read_after_gen_hook`: parks strictly AFTER sampling even `gen_before`
    //    and BEFORE invoking `read_canonical_block_hash_raw`.
    // 2. `set_canonical_read_after_read_hook`: acknowledges that `read_canonical_block_hash_raw`
    //    finished reading the mutated DB BEFORE reconciliation is released to latch indeterminate.
    let reader_sampled_even_gen = Arc::new(std::sync::Barrier::new(2));
    let reader_release = Arc::new(std::sync::Barrier::new(2));
    let reader_finished_read = Arc::new(std::sync::Barrier::new(2));
    let sampled_bg = reader_sampled_even_gen.clone();
    let release_bg = reader_release.clone();
    let finished_read_bg = reader_finished_read.clone();
    let store_for_reader = store.clone();
    let reader_handle = std::thread::spawn(move || {
        let mut fired_before = false;
        set_canonical_read_after_gen_hook(Some(Box::new(move || {
            if !fired_before {
                fired_before = true;
                sampled_bg.wait();
                release_bg.wait();
            }
        })));
        let mut fired_after = false;
        set_canonical_read_after_read_hook(Some(Box::new(move || {
            if !fired_after {
                fired_after = true;
                finished_read_bg.wait();
            }
        })));
        let res = store_for_reader.get_canonical_block_hash_sync(1);
        set_canonical_read_after_gen_hook(None);
        set_canonical_read_after_read_hook(None);
        res
    });

    // Wait until the reader has sampled even `gen_before` and is parked before `read_fn`.
    reader_sampled_even_gen.wait();

    let store_for_fcu = store.clone();
    let h1_for_fcu = h1.clone();
    let fcu_handle = tokio::spawn(async move {
        store_for_fcu
            .forkchoice_update_locked_with_head_and_quiesce(
                fcu_guard,
                vec![(1, h1_for_fcu.hash())],
                1,
                h1_for_fcu.hash(),
                h1_for_fcu,
                None,
                None,
                None,
                Some(quiesce_guard),
            )
            .await
    });

    // Wait until FCU commit landed on disk, returned Err, and entered snapshot reconciliation.
    reconcile_entered.wait();
    // Release the reader to read the mutated DB while reconciliation is paused, wait until the
    // reader confirms `read_fn()` completed, and THEN release reconciliation to latch indeterminate.
    reader_release.wait();
    reader_finished_read.wait();
    reconcile_release.wait();

    let err = fcu_handle
        .await
        .unwrap()
        .expect_err("ambiguous commit + failed reconciliation must return error");
    assert!(
        err.to_string()
            .contains("ambiguous forkchoice commit outcome")
    );
    assert!(
        reader_handle.join().unwrap().is_err(),
        "concurrent canonical read overlapping indeterminate reconciliation must fail closed"
    );
    assert!(
        store.canonical.get(1).is_none(),
        "unconfirmed canonical mapping for block 1 must never populate the canonical cache"
    );
    assert!(store.is_fcu_state_indeterminate());
    assert!(
        !store.is_known_synced(),
        "is_known_synced must return false once fcu_state_indeterminate is latched"
    );

    // Safe commits MUST remain quiesced (`H256::zero()`), never restored to `genesis.state_root`.
    assert_eq!(*store.safe_commit_root.read().unwrap(), H256::zero());

    // Provisional header `h1` MUST NOT have been installed into `latest_block_header`.
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());

    // All canonical read paths and subsequent canonical writes MUST fail closed.
    assert!(store.try_get_latest_block_header().is_err());
    assert!(store.get_latest_block_number().is_err());
    assert!(store.get_latest_canonical_block_hash().await.is_err());
    assert!(store.get_canonical_block_hash_sync(0).is_err());
    assert!(store.get_canonical_block_hash(0).await.is_err());
    assert!(store.get_canonical_block_hash_no_cache(0).is_err());
    assert!(store.get_block_header(0).is_err());
    assert!(store.get_block_bodies(0, 0).await.is_err());
    assert!(store.get_finalized_block_number().await.is_err());
    assert!(store.get_safe_block_number().await.is_err());
    assert!(store.get_transaction_location_sync(H256::zero()).is_err());
    assert!(store.get_transaction_location(H256::zero()).await.is_err());
    assert!(
        store
            .get_block_headers_sync_skipping(0, 0, |_, _| false, |_| true)
            .is_err()
    );
    assert!(
        store
            .forkchoice_update(vec![(1, h1.hash())], 1, h1.hash(), None, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sync_reorg_with_unspecified_safe_finalized_clamps_to_preserved_ancestor() {
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    let genesis = Genesis::default();
    store.add_initial_state(genesis.clone()).await.unwrap();
    let g_hash = genesis.get_block().hash();

    let a1 = BlockHeader {
        parent_hash: g_hash,
        number: 1,
        extra_data: Bytes::from_static(b"a1"),
        ..Default::default()
    };
    let a2 = BlockHeader {
        parent_hash: a1.hash(),
        number: 2,
        extra_data: Bytes::from_static(b"a2"),
        ..Default::default()
    };
    let a3 = BlockHeader {
        parent_hash: a2.hash(),
        number: 3,
        extra_data: Bytes::from_static(b"a3"),
        ..Default::default()
    };
    let b2 = BlockHeader {
        parent_hash: a1.hash(),
        number: 2,
        extra_data: Bytes::from_static(b"b2"),
        ..Default::default()
    };
    let b3 = BlockHeader {
        parent_hash: b2.hash(),
        number: 3,
        extra_data: Bytes::from_static(b"b3"),
        ..Default::default()
    };
    store
        .add_block_headers(vec![
            a1.clone(),
            a2.clone(),
            a3.clone(),
            b2.clone(),
            b3.clone(),
        ])
        .await
        .unwrap();

    // Establish canonical A1 -> A2 -> A3 with safe = A2 (2) and finalized = A1 (1).
    store
        .forkchoice_update(
            vec![(1, a1.hash()), (2, a2.hash()), (3, a3.hash())],
            3,
            a3.hash(),
            Some(2),
            Some(1),
        )
        .await
        .unwrap();
    assert_eq!(store.get_safe_block_number().await.unwrap(), Some(2));
    assert_eq!(store.get_finalized_block_number().await.unwrap(), Some(1));

    // Sync publishes competing branch A1 -> B2 -> B3 with safe=None, finalized=None.
    // Stored safe (2) MUST clamp down to preserved ancestor 1 (A1) instead of pointing to B2.
    let fcu_guard = store.lock_fcu().await;
    store
        .forkchoice_update_from_sync_locked(
            fcu_guard,
            vec![(2, b2.hash()), (3, b3.hash())],
            3,
            b3.hash(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store.get_safe_block_number().await.unwrap(),
        Some(1),
        "sync reorg must clamp safe height to preserved ancestor A1, never transfer to B2"
    );
    assert_eq!(
        store.get_finalized_block_number().await.unwrap(),
        Some(1),
        "finalized at preserved ancestor A1 remains intact"
    );
}

/// Settling a deep reorg in the archive deletes the abandoned chain's history for good, so the
/// commit that left that chain has to be on disk first. The backend and the archive note what is
/// asked of them, in order, and the sync fails when told to.
#[test]
fn a_deep_reorg_is_durable_before_the_archive_applies_it() {
    #[derive(Debug)]
    struct Steps {
        inner: InMemoryBackend,
        steps: Mutex<Vec<&'static str>>,
        sync_fails: bool,
    }

    impl StorageBackend for Steps {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }
        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            self.inner.begin_read()
        }
        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch>, StoreError> {
            self.inner.begin_write()
        }
        fn begin_locked(
            &self,
            table: &'static str,
        ) -> Result<Box<dyn crate::api::StorageLockedView>, StoreError> {
            self.inner.begin_locked(table)
        }
        fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }
        fn sync_wal(&self) -> Result<(), StoreError> {
            self.steps.lock().unwrap().push("sync");
            if self.sync_fails {
                return Err(StoreError::Custom("simulated sync error".into()));
            }
            Ok(())
        }
    }

    impl crate::archive::ArchiveBackend for Steps {
        fn on_before_commit(
            &self,
            _reorg_heights: Option<(BlockNumber, BlockNumber)>,
            _layers: &[crate::archive::ArchiveCommitLayer],
            _disk_edge_block: Option<BlockNumber>,
            _irreversible_upto: Option<BlockNumber>,
        ) -> Result<(), StoreError> {
            unreachable!("only settles")
        }
        fn on_after_commit(
            &self,
            _reorg_heights: Option<(BlockNumber, BlockNumber)>,
        ) -> Result<(), StoreError> {
            self.steps.lock().unwrap().push("apply");
            Ok(())
        }
        fn reconcile_to(
            &self,
            _disk_edge_block: BlockNumber,
            _disk_edge_hash: Option<H256>,
        ) -> Result<(), StoreError> {
            unreachable!("only settles")
        }
        fn oldest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError> {
            Ok(None)
        }
        fn highest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError> {
            Ok(None)
        }
        fn supports_proofs(&self) -> bool {
            false
        }
        fn has_historical_state(
            &self,
            _block_number: BlockNumber,
            _state_root: H256,
            _disk_edge_block: BlockNumber,
            _disk_edge_hash: Option<H256>,
            _live_snapshot: &dyn StorageReadView,
        ) -> Result<bool, StoreError> {
            Ok(false)
        }
        fn state_view(
            &self,
            _block_number: BlockNumber,
            _state_root: H256,
            _disk_edge_block: BlockNumber,
            _disk_edge_hash: Option<H256>,
            _live_snapshot: Arc<dyn StorageReadView>,
        ) -> Result<Option<Box<dyn crate::archive::HistoricalStateView>>, StoreError> {
            Ok(None)
        }
    }

    let settle = |reorg_heights, sync_fails| {
        let both = Steps {
            inner: InMemoryBackend::open().unwrap(),
            steps: Mutex::default(),
            sync_fails,
        };
        let settled = settle_archive_reorg(&both, &both, reorg_heights).is_ok();
        (settled, both.steps.into_inner().unwrap())
    };

    assert_eq!(
        settle(Some((3, 5)), false),
        (true, vec!["sync", "apply"]),
        "a reorg"
    );
    assert_eq!(
        settle(Some((3, 5)), true),
        (false, vec!["sync"]),
        "a reorg that could not be made durable"
    );
    // A commit that only extends the chain is not worth a sync of its own.
    assert_eq!(settle(None, true), (true, vec!["apply"]), "no reorg");
}
