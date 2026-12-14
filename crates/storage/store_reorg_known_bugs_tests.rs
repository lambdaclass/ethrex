//! Known deep-reorg and side-fork bugs on `main`, written down as failing tests.
//!
//! Each test describes a property the store should have and fails today. They are
//! `#[ignore]`d so the suite stays green; run them with
//! `cargo test -p ethrex-storage --lib reorg_known_bugs -- --ignored`. When the fix lands,
//! drop the `#[ignore]`.
//!
//! - U1: a read at a side fork whose branch point is below the disk layer returns the
//!   canonical chain's values from disk.
//! - U2: a deep-reorg overlay install racing the persist worker's forkchoice commit, whose
//!   reconciliation clears the previous overlay, loses the new overlay.
//! - U4: a deep-reorg overlay install racing the persist worker's layer install for a
//!   block loses the overlay, so later reads skip it and fall through to disk.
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
#[ignore = "U1: known bug, fixed by the reorg redesign"]
async fn reorg_known_bugs_u1_side_fork_below_disk_layer_does_not_read_canonical_disk() {
    let (x, w) = (account(0x10), account(0x20));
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
    let a2_root = store
        .get_block_header_by_hash(canonical[1].1)
        .unwrap()
        .unwrap()
        .state_root;
    let b1 = store_block(&store, &genesis_header, &[balance_update(x, 999)]);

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

    // Each read must give w's balance at B1 (genesis, 1) or report the state unavailable.
    // Missing w, a decode error or A2's balance (102) is wrong. Both readers are checked
    // before failing, so the message names every one that is wrong.
    fn judge(reader: &str, read: Result<Option<U256>, StoreError>) -> Option<String> {
        match read {
            Ok(Some(balance)) if balance == U256::from(1) => None,
            Err(StoreError::RLPDecode(e)) => Some(format!("{reader}: decode error {e}")),
            Err(_) => None,
            Ok(other) => Some(format!("{reader} at B1 returned w = {other:?}, expected 1")),
        }
    }
    let wrong: Vec<String> = [
        judge(
            "get_account_state_by_root",
            store
                .get_account_state_by_root(b1.state_root, w)
                .map(|s| s.map(|s| s.balance)),
        ),
        judge(
            "get_account_info_by_hash",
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
        "reads at B1 return disk's canonical state: {wrong:?}"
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
#[ignore = "U4: known bug, fixed by #7754 (persist gate)"]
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
#[ignore = "U2: known bug, fixed by #7754 (persist gate)"]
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
        let overlay_to = store
            .trie_cache
            .read()
            .unwrap()
            .overlay()
            .map(|overlay| overlay.to_block());
        if overlay_to != Some(20) {
            failures.push(format!(
                "round {round} ({outcome:?}): the overlay is {overlay_to:?}, not B"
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
