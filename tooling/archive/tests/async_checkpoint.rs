//! EthrexDB seals its durable checkpoints on a background thread that follows forkchoice
//! updates. These tests drive that thread, and every other path that seals, over a real archive
//! and check that the archive is always durable first: `ethrexdb.dat`'s durable head never passes
//! what Archive RocksDB holds, however the commit goes and whenever the node dies.

mod common;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::{
    full_sync::{FullSync, ServingNode},
    load_genesis, sender_address, sender_key, sign,
};
use ethrex::initializers::regenerate_head_state;
use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
use ethrex_blockchain::{
    Blockchain, error::ChainError, fork_choice::apply_fork_choice_with_deep_reorg,
    vm::StoreVmDatabase,
};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::EMPTY_TRIE_HASH,
    types::{
        Block, BlockBody, BlockHeader, BlockNumber, EIP1559Transaction, Fork, Genesis,
        GenesisAccount, TxKind, compute_receipts_root_and_logs_bloom, compute_transactions_root,
        requests::compute_requests_hash,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{
    ArchiveBackend, ArchiveCommitLayer, ArchiveCommitLayerRef, EngineType, HistoricalStateView,
    IntermediateStateRoots, Store, StoreConfig,
    api::{NativeSubtreeSummary, StorageReadView},
    archive::{NativeMerkleCommitBatch, NativeMerkleSnapshotInput},
    error::StoreError,
};
use ethrex_vm::Evm;

/// Longer than anything here takes unless it is stuck.
const STUCK: Duration = Duration::from_secs(60);
const RECEIVER: Address = H160([0x42; 20]);

/// A checkpoint commit the archive received, as seen from inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Commit {
    thread: String,
    first_block: BlockNumber,
    last_block: BlockNumber,
    /// EthrexDB's durable head when the commit was on disk, right before the seal.
    durable_after_commit: BlockNumber,
    archived_after_commit: Option<BlockNumber>,
}

/// Holds the archive commits that reach it until released.
#[derive(Default)]
struct Gate {
    state: Mutex<(bool, usize)>,
    changed: Condvar,
}

impl Gate {
    fn close(&self) {
        self.state.lock().expect("gate").0 = true;
    }

    fn open(&self) {
        self.state.lock().expect("gate").0 = false;
        self.changed.notify_all();
    }

    fn pass(&self) {
        let mut state = self.state.lock().expect("gate");
        state.1 += 1;
        self.changed.notify_all();
        while state.0 {
            state = self.changed.wait(state).expect("gate");
        }
        state.1 -= 1;
    }

    fn wait_until_held(&self) {
        let state = self.state.lock().expect("gate");
        let (_state, timeout) = self
            .changed
            .wait_timeout_while(state, STUCK, |(_, held)| *held == 0)
            .expect("gate");
        assert!(!timeout.timed_out(), "no archive commit arrived");
    }
}

/// A real archive that records the commits it receives, and can hold or refuse them.
struct WatchedArchive {
    inner: RocksDbArchiveStore,
    /// The store this archive is attached to, until the node closes: it holds the archive too.
    store: Mutex<Option<Store>>,
    commits: Mutex<Vec<Commit>>,
    refuse: AtomicBool,
    gate: Gate,
}

impl std::fmt::Debug for WatchedArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchedArchive").finish_non_exhaustive()
    }
}

impl WatchedArchive {
    fn commits(&self) -> Vec<Commit> {
        self.commits.lock().expect("commits").clone()
    }
}

impl ArchiveBackend for WatchedArchive {
    fn on_before_commit(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayer],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        self.inner
            .on_before_commit(reorg_heights, layers, disk_edge_block, irreversible_upto)
    }

    fn on_before_commit_with_native_merkle(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayerRef<'_>],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
        native_merkle: Option<&NativeMerkleCommitBatch>,
    ) -> Result<(), StoreError> {
        self.gate.pass();
        if self.refuse.load(Ordering::SeqCst) {
            return Err(StoreError::Custom("the archive disk is full".to_string()));
        }
        self.inner.on_before_commit_with_native_merkle(
            reorg_heights,
            layers,
            disk_edge_block,
            irreversible_upto,
            native_merkle,
        )?;
        let number = |layer: Option<&ArchiveCommitLayerRef<'_>>| {
            layer.map(|layer| layer.block_number).expect("a layer")
        };
        let commit = Commit {
            thread: std::thread::current()
                .name()
                .unwrap_or_default()
                .to_string(),
            first_block: number(layers.first()),
            last_block: number(layers.last()),
            durable_after_commit: durable(
                self.store.lock().expect("store").as_ref().expect("open"),
            ),
            archived_after_commit: self.inner.highest_archived_block()?,
        };
        self.commits.lock().expect("commits").push(commit);
        Ok(())
    }

    fn encode_native_block_root_summary_from_level1(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        level1: &[NativeSubtreeSummary; 16],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner
            .encode_native_block_root_summary_from_level1(block_number, state_root, level1)
    }

    fn encode_native_block_root_summary(
        &self,
        snapshot: &NativeMerkleSnapshotInput,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.encode_native_block_root_summary(snapshot)
    }

    fn on_after_commit(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
    ) -> Result<(), StoreError> {
        self.inner.on_after_commit(reorg_heights)
    }

    fn reconcile_to(
        &self,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
    ) -> Result<(), StoreError> {
        self.inner.reconcile_to(disk_edge_block, disk_edge_hash)
    }

    fn oldest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError> {
        self.inner.oldest_archived_block()
    }

    fn highest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError> {
        self.inner.highest_archived_block()
    }

    fn supports_proofs(&self) -> bool {
        self.inner.supports_proofs()
    }

    fn needs_trie_diffs(&self) -> bool {
        self.inner.needs_trie_diffs()
    }

    fn deferred_merkle_stride(&self) -> Option<u64> {
        self.inner.deferred_merkle_stride()
    }

    fn known_storage_slot_hashes(&self, hashed_address: H256) -> Result<Vec<H256>, StoreError> {
        self.inner.known_storage_slot_hashes(hashed_address)
    }

    fn has_historical_state(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: &dyn StorageReadView,
    ) -> Result<bool, StoreError> {
        self.inner.has_historical_state(
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )
    }

    fn state_view(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: Arc<dyn StorageReadView>,
    ) -> Result<Option<Box<dyn HistoricalStateView>>, StoreError> {
        self.inner.state_view(
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )
    }
}

fn durable(store: &Store) -> BlockNumber {
    let (number, _, _) = store
        .inline_merkle_v2_durable_head_block()
        .expect("an EthrexDB store");
    number
}

/// A node on EthrexDB with an archive attached, and the canonical chain it executed.
struct Node {
    store: Store,
    blockchain: Arc<Blockchain>,
    archive: Arc<WatchedArchive>,
    headers: Vec<BlockHeader>,
}

impl Drop for Node {
    fn drop(&mut self) {
        // A failed assertion must not leave a checkpoint held: dropping the store joins it.
        self.archive.gate.open();
        self.archive.store.lock().expect("store").take();
    }
}

fn genesis() -> Genesis {
    let mut genesis = load_genesis();
    genesis.alloc.insert(
        sender_address(&sender_key()),
        GenesisAccount {
            balance: U256::from(10u128.pow(24)),
            nonce: 0,
            code: Default::default(),
            storage: BTreeMap::new(),
        },
    );
    genesis
}

impl Node {
    async fn open(dir: &Path, mode: ArchiveMode) -> Self {
        let stride = (mode == ArchiveMode::Sparse).then_some(4);
        let inner = RocksDbArchiveStore::open_with_options(
            dir.join("archive"),
            mode,
            32 * 1024 * 1024,
            stride,
        )
        .expect("open archive");
        let archive = Arc::new(WatchedArchive {
            inner,
            store: Mutex::default(),
            commits: Mutex::default(),
            refuse: AtomicBool::new(false),
            gate: Gate::default(),
        });
        let config = StoreConfig {
            archive: Some(archive.clone()),
            ..StoreConfig::with_rocksdb_block_cache_size(32 * 1024 * 1024)
        };
        let mut store = Store::new_with_config(dir.join("db"), EngineType::EthrexDbHybrid, config)
            .expect("open store");
        store
            .add_initial_state(genesis())
            .await
            .expect("genesis state");
        *archive.store.lock().expect("store") = Some(store.clone());
        let genesis_header = store.get_block_header(0).expect("read").expect("genesis");
        Self {
            blockchain: Arc::new(Blockchain::default_with_store(store.clone())),
            store,
            archive,
            headers: vec![genesis_header],
        }
    }

    fn head(&self) -> &BlockHeader {
        self.headers.last().expect("genesis at least")
    }

    fn header(&self, number: BlockNumber) -> &BlockHeader {
        &self.headers[number as usize]
    }

    /// Builds a child of `parent` that sends `value` to [`RECEIVER`].
    fn build(&self, parent: &BlockHeader, value: u64) -> Block {
        build_block(&self.store, parent, value)
    }

    /// Executes `block` and stores it, as `engine_newPayload` does.
    fn import(&mut self, block: Block) {
        let header = block.header.clone();
        self.blockchain
            .add_block_pipeline(block, None)
            .expect("import");
        self.headers.truncate(header.number as usize);
        self.headers.push(header);
    }

    /// Makes the last block imported the head, as `engine_forkchoiceUpdated` does.
    async fn forkchoice(&self) -> Result<(), StoreError> {
        let head = self.head();
        self.store
            .forkchoice_update(
                vec![(head.number, head.hash())],
                head.number,
                head.hash(),
                None,
                None,
            )
            .await
    }

    /// Executes `block` and stores it, leaving the chain the node follows as it is.
    fn validate(&self, block: &Block) {
        self.blockchain
            .add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|error| panic!("block {}: {error}", block.header.number));
    }

    /// Makes `head`, a block already executed, the head, as the Engine API does.
    async fn switch_to(&self, head: &BlockHeader) {
        apply_fork_choice_with_deep_reorg(
            &self.blockchain,
            head.hash(),
            H256::zero(),
            H256::zero(),
        )
        .await
        .unwrap_or_else(|error| panic!("block {}: {error}", head.number));
    }

    /// Builds blocks on `parent` that send each of `values`, making each one the head.
    async fn extend(&self, parent: &BlockHeader, values: &[u64]) -> Vec<Block> {
        let mut blocks: Vec<Block> = Vec::new();
        for value in values {
            let parent = blocks.last().map_or(parent, |block| &block.header);
            let block = self.build(parent, *value);
            self.validate(&block);
            self.switch_to(&block.header).await;
            blocks.push(block);
        }
        blocks
    }

    /// Imports blocks up to `tip`, each made the head.
    async fn advance_to(&mut self, tip: BlockNumber) {
        while self.head().number < tip {
            let block = self.build(self.head(), self.head().number + 1);
            self.import(block);
            self.forkchoice().await.expect("forkchoice");
        }
    }

    /// Waits for the checkpoints asked for so far, returning the last one's error.
    async fn settle(&self) -> Option<String> {
        tokio::time::timeout(
            STUCK,
            self.store.wait_for_inline_merkle_v2_checkpoints_for_test(),
        )
        .await
        .expect("checkpoints settle")
    }

    fn archived(&self) -> Option<BlockNumber> {
        self.archive.highest_archived_block().expect("bounds")
    }

    /// Checks what [`RECEIVER`] had at every block up to the head: from live state above the
    /// durable head, and from the archive at and below it.
    fn assert_every_state_reads_back(&self) {
        let mut expected = 0;
        for header in &self.headers {
            expected += header.number;
            assert_eq!(
                self.balance_at(header),
                U256::from(expected),
                "block {}",
                header.number
            );
        }
    }

    fn balance_at(&self, header: &BlockHeader) -> U256 {
        balance_at(&self.store, header)
    }

    /// Ends the process as a crash does: nothing is flushed or sealed.
    async fn crash(self) {
        self.store
            .wait_for_persistence_idle()
            .await
            .expect("persist worker");
    }
}

fn balance_at(store: &Store, header: &BlockHeader) -> U256 {
    store
        .state_view_at(header.number, header.state_root)
        .expect("open state")
        .unwrap_or_else(|| panic!("the state of block {} is held", header.number))
        .account_state(RECEIVER)
        .expect("read account")
        .map(|account| account.balance)
        .unwrap_or_default()
}

/// Checks what [`RECEIVER`] had at every block of the chain made of `branches`, each its blocks
/// and what they send, from block 1 on.
fn assert_chain_reads_back(store: &Store, branches: &[(&[Block], &[u64])]) {
    let mut expected = 0;
    let mut number = 0;
    for (blocks, values) in branches {
        assert_eq!(blocks.len(), values.len());
        for (block, value) in blocks.iter().zip(*values) {
            number += 1;
            expected += value;
            assert_eq!(block.header.number, number);
            assert_eq!(
                balance_at(store, &block.header),
                U256::from(expected),
                "block {number}"
            );
        }
    }
}

/// Seals the chain made of `branches` whole, and checks every state of it, all from the archive
/// but the last, before and after a restart.
async fn assert_chain_is_archived(node: Node, dir: &Path, branches: &[(&[Block], &[u64])]) {
    let tip = branches.iter().map(|(blocks, _)| blocks.len() as u64).sum();
    node.store.flush_all_cfs().expect("flush");
    assert_eq!((durable(&node.store), node.archived()), (tip, Some(tip)));
    assert_eq!(node.store.v6_archive_buffer_usage(), (0, 0));
    assert_chain_reads_back(&node.store, branches);
    node.store.shutdown().await.expect("shutdown");
    drop(node);
    let node = Node::open(dir, ArchiveMode::Sparse).await;
    assert_eq!((durable(&node.store), node.archived()), (tip, Some(tip)));
    assert_chain_reads_back(&node.store, branches);
}

fn build_block(store: &Store, parent: &BlockHeader, value: u64) -> Block {
    let config = store.get_chain_config();
    let timestamp = parent.timestamp + 12;
    let fork = config.get_fork(timestamp);
    let nonce = store
        .state_view_at(parent.number, parent.state_root)
        .expect("open parent")
        .expect("parent state")
        .account_state(sender_address(&sender_key()))
        .expect("sender")
        .map_or(0, |sender| sender.nonce);
    let transaction = sign(
        EIP1559Transaction {
            chain_id: config.chain_id,
            nonce,
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            max_fee_per_gas: U256::from(10_000_000_000u64),
            gas_limit: 21_000,
            to: TxKind::Call(RECEIVER),
            value: U256::from(value),
            ..Default::default()
        },
        &sender_key(),
    );
    let transactions = vec![transaction];
    let base_fee_per_gas = ethrex_common::types::calculate_base_fee_per_gas(
        parent.gas_limit,
        parent.gas_limit,
        parent.gas_used,
        parent.base_fee_per_gas.unwrap_or(1_000_000_000),
        ethrex_common::types::ELASTICITY_MULTIPLIER,
    );
    let header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
        number: parent.number + 1,
        gas_limit: parent.gas_limit,
        timestamp,
        base_fee_per_gas,
        withdrawals_root: (fork >= Fork::Shanghai).then_some(*EMPTY_TRIE_HASH),
        blob_gas_used: (fork >= Fork::Cancun).then_some(0),
        excess_blob_gas: (fork >= Fork::Cancun).then_some(0),
        parent_beacon_block_root: (fork >= Fork::Cancun).then_some(H256::zero()),
        requests_hash: (fork >= Fork::Prague).then(|| compute_requests_hash(&[])),
        transactions_root: compute_transactions_root(&transactions, &NativeCrypto),
        ..Default::default()
    };
    let body = BlockBody {
        transactions,
        ommers: Vec::new(),
        withdrawals: (fork >= Fork::Shanghai).then(Vec::new),
    };
    let mut block = Block::new(header, body);

    let db = StoreVmDatabase::new_read_only(store.clone(), parent.clone()).expect("parent state");
    let mut evm = Evm::new_for_l1(db, Arc::new(NativeCrypto));
    let (result, _) = evm.execute_block(&block).expect("execute");
    let updates = evm.get_state_transitions().expect("state transitions");
    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&result.receipts, &NativeCrypto);
    block.header.receipts_root = receipts_root;
    block.header.logs_bloom = logs_bloom;
    block.header.gas_used = result
        .receipts
        .last()
        .map_or(0, |receipt| receipt.cumulative_gas_used);
    let mut roots = IntermediateStateRoots::new_for_parent_hash(
        store,
        parent.number,
        parent.hash(),
        parent.state_root,
    )
    .expect("open roots")
    .expect("parent state");
    block.header.state_root = roots.apply(&updates).expect("state root");
    block
}

/// Checkpoints that follow forkchoice updates SHALL commit every block they seal to the archive,
/// on the checkpoint thread and durably, while EthrexDB's durable head still stands below the
/// first of them. Every state, sealed or not, then SHALL read back, across a restart too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_checkpoints_commit_the_archive_before_the_superblock() {
    for mode in [ArchiveMode::Plain, ArchiveMode::Sparse] {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut node = Node::open(dir.path(), mode).await;
        let lag = node.store.inline_merkle_v2_fcu_checkpoint_lag();
        node.advance_to(lag + 6).await;
        assert_eq!(node.settle().await, None, "{mode:?}");

        assert_eq!(durable(&node.store), 6, "{mode:?}");
        assert_eq!(node.archived(), Some(6), "{mode:?}");
        let commits = node.archive.commits();
        let mut sealed = 0;
        for commit in &commits {
            assert_eq!(commit.thread, "ethrexdb-checkpoint", "{mode:?}");
            assert_eq!(commit.first_block, sealed + 1, "{mode:?}: {commits:?}");
            assert_eq!(
                commit.durable_after_commit, sealed,
                "{mode:?}: the superblock moved before the archive was durable: {commits:?}"
            );
            assert_eq!(
                commit.archived_after_commit,
                Some(commit.last_block),
                "{mode:?}"
            );
            sealed = commit.last_block;
        }
        assert_eq!(sealed, 6, "{mode:?}: {commits:?}");
        node.assert_every_state_reads_back();

        let headers = node.headers.clone();
        node.crash().await;
        let reopened = Node::open(dir.path(), mode).await;
        assert_eq!(durable(&reopened.store), 6, "{mode:?}");
        assert_eq!(reopened.archived(), Some(6), "{mode:?}");
        for (number, balance) in [(0, 0), (1, 1), (3, 6), (6, 21)] {
            assert_eq!(
                reopened.balance_at(&headers[number]),
                U256::from(balance),
                "{mode:?}: block {number}"
            );
        }
    }
}

/// While the archive cannot commit, no path that seals SHALL advance the durable head, in memory
/// or in `ethrexdb.dat`: neither the checkpoint thread, nor an explicit checkpoint, a flush, a
/// copy of the database or a shutdown. Forkchoice updates SHALL still succeed, and the first one
/// after the archive recovers SHALL seal what is due.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_archive_commit_never_advances_the_durable_head() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    let lag = node.store.inline_merkle_v2_fcu_checkpoint_lag();
    node.advance_to(lag + 2).await;
    assert_eq!(node.settle().await, None);
    assert_eq!(durable(&node.store), 2);

    node.archive.refuse.store(true, Ordering::SeqCst);
    node.advance_to(lag + 5).await;
    let error = node.settle().await;
    assert_eq!(
        durable(&node.store),
        2,
        "the checkpoint thread sealed ahead of the archive"
    );
    let error = error.expect("the checkpoint fails");
    assert!(error.contains("the archive disk is full"), "{error}");

    let tip = node.head().hash();
    let copy = dir.path().join("copy");
    let failures = [
        (
            "explicit checkpoint",
            node.store.checkpoint_inline_merkle_v2_through(tip),
        ),
        ("flush", node.store.flush_all_cfs()),
        ("copy", node.store.create_checkpoint(&copy)),
        ("shutdown", node.store.shutdown().await),
    ];
    for (path, result) in failures {
        let error = result.expect_err(path).to_string();
        assert!(
            error.contains("the archive disk is full"),
            "{path}: {error}"
        );
        assert_eq!(durable(&node.store), 2, "{path} sealed ahead");
        assert_eq!(node.archived(), Some(2), "{path}");
    }

    let headers = node.headers.clone();
    drop(node);
    let mut reopened = Node::open(dir.path(), ArchiveMode::Sparse).await;
    assert_eq!(
        durable(&reopened.store),
        2,
        "ethrexdb.dat was sealed ahead of the archive"
    );
    assert_eq!(reopened.archived(), Some(2));

    // Import the blocks above the durable head again, with the archive refusing at first.
    reopened.archive.refuse.store(true, Ordering::SeqCst);
    for header in &headers[1..] {
        let block = reopened
            .store
            .get_block_by_hash(header.hash())
            .await
            .expect("read block")
            .expect("stored block");
        if header.number > 2 {
            reopened.import(block);
            reopened.forkchoice().await.expect("forkchoice");
        } else {
            reopened.headers.push(header.clone());
        }
    }
    assert!(reopened.settle().await.is_some());
    assert_eq!(durable(&reopened.store), 2);
    reopened.archive.refuse.store(false, Ordering::SeqCst);
    reopened.forkchoice().await.expect("the same forkchoice");
    assert_eq!(reopened.settle().await, None);
    assert_eq!(durable(&reopened.store), 5);
    assert_eq!(reopened.archived(), Some(5));
    reopened.assert_every_state_reads_back();
}

/// While a checkpoint waits for the archive, forkchoice updates, block import and reads of
/// archived and live state SHALL go on, reads by a thread that holds the EthrexDB branch lock
/// included, and a reorg SHALL be refused only below the block being sealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_waits_for_a_checkpoint_committing_to_the_archive() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    let lag = node.store.inline_merkle_v2_fcu_checkpoint_lag();
    node.advance_to(lag + 4).await;
    assert_eq!(node.settle().await, None);
    assert_eq!(durable(&node.store), 4);

    node.archive.gate.close();
    // The checkpoint this asks for seals block 5, and is held committing it to the archive.
    node.advance_to(lag + 5).await;
    node.archive.gate.wait_until_held();

    let archived = node.header(2).clone();
    let fork_parent = node.header(lag + 2).clone();
    let below_the_seal = node.header(4).clone();
    let store = node.store.clone();
    let progress = async {
        node.advance_to(lag + 8).await;
        assert_eq!(node.balance_at(&archived), U256::from(3));
        node.assert_every_state_reads_back();

        // A checkpoint may be waiting for the branch lock while its holder reads the archive.
        let holder = store.clone();
        let read = tokio::task::spawn_blocking(move || {
            let _branch = holder.lock_v2_branch_mutation().expect("branch lock");
            balance_at(&holder, &archived)
        });
        assert_eq!(read.await.expect("read under the lock"), U256::from(3));

        let refused = store
            .forkchoice_update(vec![], 4, below_the_seal.hash(), None, None)
            .await
            .expect_err("a reorg below the block being sealed");
        assert!(refused.to_string().contains("in-flight"), "{refused}");

        // A sibling branch from well above it takes over.
        let sibling = node.build(&fork_parent, 9);
        node.import(sibling);
        {
            // As a forkchoice update to a block of a side branch does first.
            let _branch = store.lock_v2_branch_mutation().expect("branch lock");
            node.blockchain
                .reconcile_v2_state_to_block(node.head())
                .expect("switch to the side branch");
        }
        node.forkchoice().await.expect("reorg");
    };
    tokio::time::timeout(STUCK, progress)
        .await
        .expect("the node waited for the checkpoint");
    assert_eq!(durable(&node.store), 4, "the held checkpoint sealed");

    node.archive.gate.open();
    assert_eq!(node.settle().await, None);
    assert_eq!(durable(&node.store), 5);
    assert_eq!(node.archived(), Some(5));
    // Back to a head whose lag leaves more to seal, on the new branch.
    let base: u64 = (0..=lag + 2).sum::<u64>() + 9;
    assert_eq!(node.balance_at(node.head()), U256::from(base));
}

/// A background seal that fails once the archive holds its blocks leaves either root on disk.
/// The node SHALL refuse every later checkpoint, and the next start SHALL bring the archive in
/// line with the root it finds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_seal_that_fails_after_the_archive_commit_is_settled_by_a_restart() {
    for root_written in [false, true] {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut node = Node::open(dir.path(), ArchiveMode::Sparse).await;
        let lag = node.store.inline_merkle_v2_fcu_checkpoint_lag();
        node.advance_to(lag + 2).await;
        assert_eq!(node.settle().await, None);

        node.store
            .fail_next_inline_merkle_v2_checkpoint(root_written);
        let block = node.build(node.head(), lag + 3);
        node.import(block);
        node.forkchoice().await.expect("forkchoice");
        let error = node.settle().await.expect("the seal fails");
        assert!(error.contains("injected indeterminate"), "{error}");
        assert_eq!(
            node.archived(),
            Some(3),
            "the archived blocks are kept for whichever root won"
        );

        // Forkchoice goes on, and nothing more is sealed or archived.
        node.advance_to(lag + 5).await;
        let error = node.settle().await.expect("later checkpoints are refused");
        assert!(error.contains("fenced"), "{error}");
        assert_eq!(node.archived(), Some(3));
        node.assert_every_state_reads_back();

        let headers = node.headers.clone();
        node.crash().await;
        let reopened = Node::open(dir.path(), ArchiveMode::Sparse).await;
        let expected = if root_written { 3 } else { 2 };
        assert_eq!(durable(&reopened.store), expected);
        assert_eq!(reopened.archived(), Some(expected));
        for number in 0..=expected {
            let balance: u64 = (0..=number).sum();
            assert_eq!(
                reopened.balance_at(&headers[number as usize]),
                U256::from(balance),
                "root written: {root_written}, block {number}"
            );
        }
    }
}

/// A flush, a copy of the database and a shutdown seal up to the canonical tip: each SHALL
/// archive every block it seals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_path_that_seals_the_tip_archives_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    node.advance_to(3).await;
    assert_eq!(durable(&node.store), 0);

    node.store.flush_all_cfs().expect("flush");
    assert_eq!((durable(&node.store), node.archived()), (3, Some(3)));

    node.advance_to(5).await;
    node.store
        .create_checkpoint(dir.path().join("copy"))
        .expect("copy");
    assert_eq!((durable(&node.store), node.archived()), (5, Some(5)));

    node.advance_to(7).await;
    node.store.shutdown().await.expect("shutdown");
    assert_eq!((durable(&node.store), node.archived()), (7, Some(7)));

    let commits: Vec<(BlockNumber, BlockNumber, BlockNumber)> = node
        .archive
        .commits()
        .iter()
        .map(|commit| {
            (
                commit.first_block,
                commit.last_block,
                commit.durable_after_commit,
            )
        })
        .collect();
    assert_eq!(commits, [(1, 3, 0), (4, 5, 3), (6, 7, 5)]);
    node.assert_every_state_reads_back();
}

/// The reverse diffs that wait for a checkpoint SHALL stay within their byte budget however few
/// blocks they belong to: a block that finds it spent is taken once older ones are sealed, and
/// the archive misses none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spent_archive_buffer_seals_older_blocks_before_it_takes_another() {
    for mode in [ArchiveMode::Plain, ArchiveMode::Sparse] {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut node = Node::open(dir.path(), mode).await;
        node.advance_to(2).await;
        let (layers, bytes) = node.store.v6_archive_buffer_usage();
        assert_eq!(layers, 2, "{mode:?}");
        let layer = bytes / 2;
        assert!(layer > 0);
        let budget = 8 * layer;
        node.store.set_v6_archive_buffer_bytes_for_test(budget);

        // Without the checkpoint thread, only the block that is refused makes room.
        let pause = node
            .store
            .pause_inline_merkle_v2_checkpoint_thread_for_test()
            .await
            .expect("pause");
        for tip in 3..=30 {
            node.advance_to(tip).await;
            let (layers, bytes) = node.store.v6_archive_buffer_usage();
            assert!(
                bytes < budget + 2 * layer,
                "{mode:?}: {bytes} bytes in {layers} layers at block {tip}"
            );
        }
        assert!(durable(&node.store) >= 20, "{mode:?}");
        assert_eq!(node.archived(), Some(durable(&node.store)), "{mode:?}");

        // Nor does a block stored without the pipeline get past the budget.
        node.store.set_v6_archive_buffer_bytes_for_test(1);
        let block = node.build(node.head(), 31);
        let header = block.header.clone();
        let db = StoreVmDatabase::new_read_only(node.store.clone(), node.head().clone())
            .expect("parent state");
        let mut evm = Evm::new_for_l1(db, Arc::new(NativeCrypto));
        let (result, _) = evm.execute_block(&block).expect("execute");
        let updates = evm.get_state_transitions().expect("state transitions");
        node.blockchain
            .apply_and_store_block(block, &updates, result)
            .expect("store");
        node.headers.push(header);
        node.forkchoice().await.expect("forkchoice");
        assert_eq!(durable(&node.store), 30, "{mode:?}");
        drop(pause);
        node.assert_every_state_reads_back();
    }
}

/// The checkpoint thread SHALL seal blocks once their reverse diffs near the byte budget, long
/// before there are enough of them for a checkpoint, so that no block has to be refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_buffer_near_its_budget_asks_for_a_checkpoint() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut node = Node::open(dir.path(), ArchiveMode::Plain).await;
    node.advance_to(2).await;
    let layer = node.store.v6_archive_buffer_usage().1 / 2;
    node.store.set_v6_archive_buffer_bytes_for_test(20 * layer);
    node.advance_to(10).await;
    assert_eq!(node.settle().await, None);
    assert_eq!(durable(&node.store), 0, "nowhere near the budget");

    node.advance_to(17).await;
    assert_eq!(node.settle().await, None);
    let sealed = durable(&node.store);
    assert!(sealed > 0, "{:?}", node.store.v6_archive_buffer_usage());
    assert!(17 < node.store.inline_merkle_v2_fcu_checkpoint_lag());
    assert_eq!(node.archived(), Some(sealed));
    assert_eq!(
        node.archive.commits()[0].thread,
        "ethrexdb-checkpoint",
        "a block was refused first"
    );
    node.assert_every_state_reads_back();
}

/// With nothing canonical to seal, a spent budget SHALL refuse the block as one there is no room
/// for yet, and take it once its parent is canonical.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spent_archive_buffer_with_nothing_to_seal_refuses_the_block_for_now() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut node = Node::open(dir.path(), ArchiveMode::Plain).await;
    node.advance_to(1).await;
    let layer = node.store.v6_archive_buffer_usage().1;
    node.store.set_v6_archive_buffer_bytes_for_test(3 * layer);
    while node.head().number < 3 {
        let block = node.build(node.head(), node.head().number + 1);
        node.import(block);
    }
    // Makes room by sealing block 1, and no more: blocks 2 to 4 are not canonical.
    let block = node.build(node.head(), 4);
    node.import(block);
    assert_eq!(durable(&node.store), 1);
    let block = node.build(node.head(), 5);
    let error = node
        .blockchain
        .add_block_pipeline(block.clone(), None)
        .expect_err("nothing left to seal");
    assert!(
        matches!(&error, ChainError::StoreError(err) if err.is_unsealed_capacity_exhausted()),
        "{error}"
    );
    let canonical = (2..=4).map(|n| (n, node.header(n).hash())).collect();
    let head = node.head().hash();
    node.store
        .forkchoice_update(canonical, 4, head, None, None)
        .await
        .expect("forkchoice");
    node.import(block);
    node.forkchoice().await.expect("forkchoice");
    node.assert_every_state_reads_back();
}

/// A full sync whose chunks need more room than the archive buffer has SHALL run them again in
/// smaller ones, none of which the reverse diffs of the blocks rolled back before get in the way
/// of, down to a budget that holds a single block, and archive every block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_sync_chunks_that_overrun_the_archive_buffer_end_up_archived() {
    const VALUES: [u64; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let origin_dir = tempfile::tempdir().expect("temp dir");
    let origin = Node::open(origin_dir.path(), ArchiveMode::Plain).await;
    let blocks = origin.extend(origin.head(), &VALUES).await;
    let layer = origin.store.v6_archive_buffer_usage().1 / VALUES.len();
    assert!(layer > 0);
    let peer = ServingNode::start(genesis(), &blocks).await;

    for budget in [3 * layer, 1] {
        let dir = tempfile::tempdir().expect("temp dir");
        let node = Node::open(dir.path(), ArchiveMode::Sparse).await;
        node.store.set_v6_archive_buffer_bytes_for_test(budget);
        let head = blocks[7].hash();
        let sync = FullSync::from_peer(&node.store, &node.blockchain, &peer, head).await;
        assert_eq!(sync.finish().await, Vec::<String>::new(), "{budget} bytes");
        assert_eq!(node.store.get_latest_block_number().expect("head"), 8);
        assert_eq!(
            node.store.inline_merkle_v2_head_block().expect("head").1,
            head
        );
        assert_chain_reads_back(&node.store, &[(&blocks, &VALUES)]);
        assert_chain_is_archived(node, dir.path(), &[(&blocks, &VALUES)]).await;
    }
}

/// With room for a single block, a sibling of the last block SHALL import before either is made
/// canonical, SHALL become the head, and the chain SHALL go on from it, every block archived.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sibling_takes_over_although_the_archive_buffer_is_spent() {
    let origin_dir = tempfile::tempdir().expect("temp dir");
    let origin = Node::open(origin_dir.path(), ArchiveMode::Plain).await;
    let common = origin.extend(origin.head(), &[1, 2, 3]).await;
    let first = origin.extend(&common[2].header, &[4]).await;
    let sibling = origin.extend(&common[2].header, &[40, 50, 60]).await;

    let dir = tempfile::tempdir().expect("temp dir");
    let node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    node.store.set_v6_archive_buffer_bytes_for_test(1);
    // Without the checkpoint thread, only a refused block seals others.
    let pause = node
        .store
        .pause_inline_merkle_v2_checkpoint_thread_for_test()
        .await
        .expect("pause");
    for block in &common {
        node.validate(block);
        node.switch_to(&block.header).await;
    }
    node.validate(&first[0]);
    let staged = node.store.v6_archive_buffer_usage();
    assert_eq!(staged.0, 1);
    node.validate(&sibling[0]);
    assert_eq!(
        node.store.v6_archive_buffer_usage(),
        staged,
        "EthrexDB does not hold the sibling yet, so nothing can seal it"
    );
    for block in &sibling {
        node.validate(block);
        node.switch_to(&block.header).await;
        assert_eq!(node.store.v6_archive_buffer_usage().0, 1);
    }
    let chain: [(&[Block], &[u64]); 2] = [(&common, &[1, 2, 3]), (&sibling, &[40, 50, 60])];
    assert_chain_reads_back(&node.store, &chain);
    drop(pause);
    assert_chain_is_archived(node, dir.path(), &chain).await;
}

/// A side fork above the canonical head that takes the whole archive buffer SHALL not keep the
/// canonical chain from going on: neither its next block, nor the one after, which EthrexDB only
/// takes by leaving the side fork for a moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_canonical_child_imports_although_a_side_fork_spent_the_archive_buffer() {
    let origin_dir = tempfile::tempdir().expect("temp dir");
    let origin = Node::open(origin_dir.path(), ArchiveMode::Plain).await;
    let common = origin.extend(origin.head(), &[1, 2]).await;
    let side = origin.extend(&common[1].header, &[30, 40, 50, 60]).await;
    let canonical = origin.extend(&common[1].header, &[3, 4, 5]).await;

    let dir = tempfile::tempdir().expect("temp dir");
    let node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    let pause = node
        .store
        .pause_inline_merkle_v2_checkpoint_thread_for_test()
        .await
        .expect("pause");
    for block in &common {
        node.validate(block);
        node.switch_to(&block.header).await;
    }
    let layer = node.store.v6_archive_buffer_usage().1 / 2;
    node.store
        .checkpoint_inline_merkle_v2_through(common[1].hash())
        .expect("checkpoint");
    for block in &side {
        node.validate(block);
    }
    assert_eq!(node.store.v6_archive_buffer_usage().0, 4);
    node.store.set_v6_archive_buffer_bytes_for_test(3 * layer);

    let side_head = side[3].header.clone();
    for block in &canonical[..2] {
        node.validate(block);
        assert_eq!(
            node.store.inline_merkle_v2_head_block(),
            Some((side_head.number, side_head.hash(), side_head.state_root)),
            "nothing made the canonical chain go on yet"
        );
        assert_eq!(
            node.store.v6_archive_buffer_usage().0,
            4,
            "those of the blocks EthrexDB holds, and no other"
        );
    }
    for block in &canonical {
        node.validate(block);
        node.switch_to(&block.header).await;
    }
    let chain: [(&[Block], &[u64]); 2] = [(&common, &[1, 2]), (&canonical, &[3, 4, 5])];
    assert_chain_reads_back(&node.store, &chain);
    drop(pause);
    assert_chain_is_archived(node, dir.path(), &chain).await;
}

/// A block that EthrexDB takes again while its reverse diff is still held SHALL be taken whatever
/// the archive buffer holds, with no other block sealed or its reverse diff dropped for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_executed_again_takes_no_more_room() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    node.advance_to(3).await;
    let staged = node.store.v6_archive_buffer_usage();
    assert_eq!(staged.0, 3);
    let last = node.store.get_block_by_hash(node.head().hash()).await;
    let last = last.expect("read").expect("stored");
    let parent = node.header(2);
    node.store
        .rollback_inline_merkle_v2_to_block(parent.number, parent.hash(), parent.state_root)
        .expect("rollback");
    assert_eq!(
        node.store.v6_archive_buffer_usage(),
        staged,
        "the reverse diff of a canonical block is kept"
    );

    node.store.set_v6_archive_buffer_bytes_for_test(1);
    node.validate(&last);
    assert_eq!(node.store.v6_archive_buffer_usage(), staged);
    assert_eq!(durable(&node.store), 0);
    node.store.flush_all_cfs().expect("flush");
    assert_eq!(node.archived(), Some(3));
    node.assert_every_state_reads_back();
}

/// A reorg that makes EthrexDB execute the blocks of its branch again SHALL do so however full
/// the archive buffer is. The reverse diffs of the canonical blocks it leaves SHALL make way for
/// the branch to go on, and be there again if the reorg is undone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reorg_replays_its_branch_although_the_archive_buffer_is_spent() {
    let origin_dir = tempfile::tempdir().expect("temp dir");
    let origin = Node::open(origin_dir.path(), ArchiveMode::Plain).await;
    let common = origin.extend(origin.head(), &[1, 2]).await;
    let left = origin.extend(&common[1].header, &[3, 4, 5, 6, 7, 8]).await;
    let values = [30, 40, 50, 60, 70, 80];
    let taken = origin.extend(&common[1].header, &values).await;

    let dir = tempfile::tempdir().expect("temp dir");
    let node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    let pause = node
        .store
        .pause_inline_merkle_v2_checkpoint_thread_for_test()
        .await
        .expect("pause");
    for block in common.iter().chain(&left) {
        node.validate(block);
        node.switch_to(&block.header).await;
    }
    let layer = node.store.v6_archive_buffer_usage().1 / 8;
    node.store
        .checkpoint_inline_merkle_v2_through(common[1].hash())
        .expect("checkpoint");
    for block in &taken[..4] {
        node.validate(block);
    }
    assert_eq!(node.store.v6_archive_buffer_usage().0, 6);

    let reconcile = |head: &BlockHeader| {
        let _branch = node.store.lock_v2_branch_mutation().expect("branch lock");
        node.blockchain
            .reconcile_v2_state_to_block(head)
            .expect("replay");
    };
    node.store.set_v6_archive_buffer_bytes_for_test(1);
    reconcile(&taken[3].header);
    assert_eq!(node.store.v6_archive_buffer_usage().0, 6 + 4);

    node.store.set_v6_archive_buffer_bytes_for_test(5 * layer);
    node.validate(&taken[4]);
    assert_eq!(node.store.v6_archive_buffer_usage().0, 5);

    node.store.set_v6_archive_buffer_bytes_for_test(1);
    reconcile(&left[5].header);
    assert_eq!(node.store.v6_archive_buffer_usage().0, 6);
    assert_chain_reads_back(
        &node.store,
        &[(&common, &[1, 2]), (&left, &[3, 4, 5, 6, 7, 8])],
    );
    node.store
        .checkpoint_inline_merkle_v2_through(common[1].hash())
        .expect("nothing to seal");

    node.switch_to(&taken[4].header).await;
    // The abandoned branch makes room for the next block.
    node.validate(&taken[5]);
    node.switch_to(&taken[5].header).await;
    assert_eq!(node.store.v6_archive_buffer_usage().0, 1);
    let chain: [(&[Block], &[u64]); 2] = [(&common, &[1, 2]), (&taken, &values)];
    assert_chain_reads_back(&node.store, &chain);
    drop(pause);
    assert_chain_is_archived(node, dir.path(), &chain).await;
}

/// Restarts `node` after a crash, with its last block no longer what its header says, so that
/// the start cannot execute it again.
async fn restart_with_a_broken_tip(node: Node, dir: &Path) -> Node {
    let headers = node.headers.clone();
    node.crash().await;
    let mut node = Node::open(dir, ArchiveMode::Sparse).await;
    node.headers = headers;
    let tip = node.head().clone();
    assert_eq!(
        node.store.get_latest_block_number().expect("head"),
        tip.number
    );
    let empty = BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    node.store
        .add_block(Block::new(tip, empty))
        .await
        .expect("store");
    node
}

/// Goes on as the consensus client makes a node do: a forkchoice update to the block before the
/// tip, which the node has executed and so does not import again, and then the tip, whole. Checks
/// that the chain is archived.
async fn assert_the_chain_is_archived_after_all(node: Node) {
    let (before, tip) = (node.header(node.head().number - 1), node.head());
    node.switch_to(before).await;
    // No checkpoint goes past the last block written since the start, which is this one.
    let again = node.build(before, tip.number);
    assert_eq!(again.hash(), tip.hash());
    node.validate(&again);
    node.switch_to(tip).await;
    node.store.wait_for_persistence_idle().await.expect("flush");
    node.store
        .checkpoint_inline_merkle_v2_through(tip.hash())
        .expect("every block has its reverse diff");
    assert_eq!(
        (durable(&node.store), node.archived()),
        (tip.number, Some(tip.number))
    );
    node.assert_every_state_reads_back();
}

/// A start that cannot execute a block again goes back to the last block on disk, and the blocks
/// it did execute before SHALL be archived like any others once they are canonical again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_replayed_before_a_failed_one_are_archived_once_canonical_again() {
    for sealed in [0, 2] {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut node = Node::open(dir.path(), ArchiveMode::Sparse).await;
        node.advance_to(sealed + 4).await;
        if sealed > 0 {
            node.store
                .checkpoint_inline_merkle_v2_through(node.header(sealed).hash())
                .expect("checkpoint");
        }
        let node = restart_with_a_broken_tip(node, dir.path()).await;
        regenerate_head_state(&node.store, &node.blockchain)
            .await
            .expect("goes back to the block on disk");
        assert_eq!(node.store.get_latest_block_number().expect("head"), sealed);
        assert_eq!(node.store.v6_archive_buffer_usage(), (0, 0));
        assert_the_chain_is_archived_after_all(node).await;
    }
}

/// The same SHALL hold when a checkpoint of those blocks is in progress as the start gives up:
/// it is waited for, and the node goes back to the block it sealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_replay_goes_back_to_the_block_a_checkpoint_in_progress_seals() {
    const TIP: BlockNumber = 8;
    let dir = tempfile::tempdir().expect("temp dir");
    let mut node = Node::open(dir.path(), ArchiveMode::Sparse).await;
    node.advance_to(TIP).await;
    let budget = node.store.v6_archive_buffer_usage().1;
    let mut blocks = Vec::new();
    for header in &node.headers[1..TIP as usize] {
        let block = node.store.get_block_by_hash(header.hash()).await;
        blocks.push(block.expect("read").expect("stored"));
    }
    let node = restart_with_a_broken_tip(node, dir.path()).await;
    // Close to full a few blocks before the tip, which asks for a checkpoint.
    node.store.set_v6_archive_buffer_bytes_for_test(budget);
    node.archive.gate.close();
    for block in &blocks {
        node.validate(block);
    }
    node.archive.gate.wait_until_held();

    // What a start does once a block fails, with the checkpoint going on for a while.
    let release = std::thread::spawn({
        let archive = node.archive.clone();
        move || {
            std::thread::sleep(Duration::from_millis(500));
            archive.gate.open();
        }
    });
    node.store
        .reconcile_v2_head_on_startup(true)
        .expect("goes back to the block on disk");
    release.join().expect("release");
    let sealed = durable(&node.store);
    assert!(sealed > 0 && sealed < TIP, "{sealed}");
    assert_eq!(node.archive.commits().len(), 1);
    assert_eq!(node.store.get_latest_block_number().expect("head"), sealed);
    assert_eq!(node.archived(), Some(sealed));
    assert_the_chain_is_archived_after_all(node).await;
}
