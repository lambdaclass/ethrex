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
//! Each round of U2 and U4 sends its message inside the install's swap window, through
//! the store's test-only swap hook (`Store::overlay_swap_hook`), and holds the window open
//! for a time that sweeps the worker's handling of the message. Each test checks every
//! round did, so a pass means every round raced the install.

use super::*;
use crate::api::tables::STATE_HISTORY;
use ethrex_common::Bytes;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, Genesis};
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

/// Makes the next `install_overlay_for_reorg` on `store` send `message` inside its swap
/// window, between its last persist-worker rendezvous and its layer-cache swap, and hold
/// the window open for `hold` so the worker can take its snapshot of the old cache before
/// the swap. Counts in `sent` the windows the message was sent in.
fn send_in_swap_window(
    store: &Store,
    message: PersistMessage,
    hold: Duration,
    sent: &Arc<std::sync::atomic::AtomicU32>,
) {
    let sender = store.clone();
    let sent = sent.clone();
    store.overlay_swap_hook.set(move || {
        send(&sender, message);
        sent.fetch_add(1, Ordering::SeqCst);
        spin_for(hold);
    });
}

/// How long the persist worker takes to handle `message` on `store`, from the send until a
/// rendezvous returns, to spread the time the swap window is held open over it.
fn handling_duration(store: &Store, message: PersistMessage) -> Duration {
    let started = Instant::now();
    send(store, message);
    store.rendezvous_persist_worker("measure").unwrap();
    started.elapsed().max(Duration::from_micros(50))
}

fn spin_for(delay: Duration) {
    let start = Instant::now();
    while start.elapsed() < delay {
        std::hint::spin_loop();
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
/// Every round sends its block inside the install's swap window, through the store's
/// test-only swap hook, and holds the window open for a time that sweeps the worker's
/// handling of a block, so the worker can take its snapshot before the swap and publish
/// it before or after.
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
    const ROUNDS: u32 = 1_000;
    let handling = handling_duration(
        &store,
        PersistMessage::Block(block_job(ROUNDS.into(), 2_000)),
    );

    let sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut lost = 0u32;
    for round in 0..ROUNDS {
        // Start each round from a cache without an overlay.
        store.abort_reorg().unwrap();
        assert!(!overlay_installed(&store));
        let hold = handling * (round % 100) / 50;
        send_in_swap_window(
            &store,
            PersistMessage::Block(block_job(u64::from(round), 2_000)),
            hold,
            &sent,
        );
        store.install_overlay_for_reorg(11, 10, |_| None).unwrap();
        store.rendezvous_persist_worker("u4").unwrap();
        if !overlay_installed(&store) {
            lost += 1;
        }
    }
    let sent = sent.load(Ordering::SeqCst);
    assert_eq!(
        sent, ROUNDS,
        "only {sent} of {ROUNDS} rounds sent their block inside the swap window"
    );
    assert_eq!(
        lost, 0,
        "{lost} of {ROUNDS} overlay installs were overwritten by a block whose layer install \
         was sent inside the swap window"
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
/// Every round sends its commit inside `B`'s swap window, through the store's test-only
/// swap hook, and holds the window open for a time that sweeps the worker's handling of
/// the commit.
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
    install_a_and_t();
    let handling = handling_duration(&store, PersistMessage::Commit(t_root));

    const ROUNDS: u32 = 1_000;
    let sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut lost = 0u32;
    let mut reconciled = 0u32;
    for round in 0..ROUNDS {
        install_a_and_t();
        let hold = handling * (round % 100) / 50;
        send_in_swap_window(&store, PersistMessage::Commit(t_root), hold, &sent);
        store.install_overlay_for_reorg(21, 20, |_| None).unwrap();
        store.rendezvous_persist_worker("u2").unwrap();
        if !overlay_installed(&store) {
            lost += 1;
        }
        // A reconciliation journals T over A's entry for block 10, which this round wrote.
        // Commit errors are only logged, so count the rounds where it ran: if none did,
        // nothing raced.
        let entry = store
            .backend
            .begin_read()
            .unwrap()
            .get(STATE_HISTORY, &10u64.to_be_bytes())
            .unwrap()
            .map(|bytes| JournalEntry::decode(&bytes).unwrap());
        if entry.is_none_or(|entry| entry.block_hash != H256::from_low_u64_be(10)) {
            reconciled += 1;
        }
    }
    let sent = sent.load(Ordering::SeqCst);
    assert_eq!(
        sent, ROUNDS,
        "only {sent} of {ROUNDS} rounds sent their commit inside the swap window"
    );
    assert!(
        reconciled > 0,
        "no round's commit reconciled overlay A, so no round could race the install"
    );
    assert_eq!(
        lost, 0,
        "{lost} of {ROUNDS} overlay installs were overwritten by a forkchoice reconciliation \
         commit sent inside the swap window ({reconciled} rounds reconciled)"
    );
}
