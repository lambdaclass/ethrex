//! A deep reorg past the disk edge: the archived blocks of the abandoned chain must give way
//! to the new chain's, with nothing of the old chain left behind.

mod common;

use common::{
    BEACON_ROOTS, HISTORY_STORAGE, Snapshot, Tracked, extend_chain, new_node, snapshot,
    system_contract_slots,
};
use ethrex_archive::ArchiveMode;
use ethrex_blockchain::{Blockchain, fork_choice::apply_fork_choice_with_deep_reorg};
use ethrex_common::{H256, types::BlockHeader};
use ethrex_storage::{ArchiveBackend, DB_COMMIT_THRESHOLD, Store};

/// Chain A's head. Its canonicalization commits blocks up to `A_HEAD - 128`.
const A_HEAD: u64 = 150;
/// Chain B's head, forked at block 1. After the reorg, its commits reach `B_HEAD - 128`.
const B_HEAD: u64 = 165;

fn record(store: &Store, header: &BlockHeader, tracked: &Tracked) -> Snapshot {
    let view = store
        .state_view(header.state_root)
        .expect("open view")
        .expect("state is live right after execution");
    snapshot(&view, tracked)
}

async fn canonicalize(store: &Store, headers: &[BlockHeader]) {
    let head = headers.last().expect("non-empty");
    let canonical = headers[..headers.len() - 1]
        .iter()
        .map(|header| (header.number, header.hash()))
        .collect();
    store
        .forkchoice_update(canonical, head.number, head.hash(), None, None)
        .await
        .expect("forkchoice update");
    store
        .wait_for_persistence_idle()
        .await
        .expect("wait for persistence");
}

#[tokio::test(flavor = "multi_thread")]
async fn deep_reorg_replaces_the_abandoned_chain_in_the_archive() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let genesis = store.get_block_header(0).expect("read").expect("genesis");

    // Every system-contract slot either chain writes, so each snapshot tells them apart.
    let a_timestamps: Vec<u64> = (1..=A_HEAD).map(|n| genesis.timestamp + 12 * n).collect();
    let b_timestamps: Vec<u64> = (2..=B_HEAD)
        .map(|n| genesis.timestamp + 12 + 13 * (n - 1))
        .collect();
    let numbers: Vec<u64> = (1..=B_HEAD).collect();
    let tracked = Tracked {
        accounts: vec![BEACON_ROOTS, HISTORY_STORAGE],
        slots: system_contract_slots(&[a_timestamps, b_timestamps].concat(), &numbers),
    };

    // Block 1 is shared. Chain B is built first, so chain A's commit later prunes B's
    // layers and the reorg has to go through the journal.
    let block1 = extend_chain(&store, &blockchain, &genesis, 1, 12)
        .pop()
        .expect("block 1");
    let mut truth_b = vec![record(&store, &genesis, &tracked)];
    truth_b.push(record(&store, &block1.header, &tracked));
    let chain_b = extend_chain(&store, &blockchain, &block1.header, B_HEAD, 13);
    for block in &chain_b {
        truth_b.push(record(&store, &block.header, &tracked));
    }

    let chain_a = extend_chain(&store, &blockchain, &genesis, A_HEAD, 12);
    assert_eq!(chain_a[0].hash(), block1.hash(), "block 1 is shared");
    let mut truth_a = vec![truth_b[0].clone()];
    for block in &chain_a {
        truth_a.push(record(&store, &block.header, &tracked));
    }
    let a_headers: Vec<BlockHeader> = chain_a.iter().map(|b| b.header.clone()).collect();
    canonicalize(&store, &a_headers).await;
    let a_edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(a_edge >= 20, "chain A archived up to {a_edge}");
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(a_edge)
    );

    // Chain A is readable from the archive before the reorg.
    for header in &a_headers[..(a_edge as usize) - 1] {
        let view = store
            .state_view_at(header.number, header.state_root)
            .expect("open")
            .expect("chain A archived");
        assert!(view.is_historical());
        assert_eq!(
            snapshot(&view, &tracked),
            truth_a[header.number as usize],
            "chain A block {}",
            header.number
        );
    }

    // Deep reorg onto chain B: pivot block 1, so the reconciliation commit lands at T = 2.
    let head_b = chain_b.last().expect("chain B").header.clone();
    apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero())
        .await
        .expect("deep reorg onto chain B");
    store.wait_for_persistence_idle().await.expect("flush");
    // The replayed blocks flush asynchronously. When one of them reaches the persist worker
    // after the reorg's forkchoice update has moved the safe-commit root to chain B's block
    // `B_HEAD - DB_COMMIT_THRESHOLD`, a second pass drains the backlog up to that block right
    // after the reconciliation commit. Either way the disk and the archive hold chain B.
    let reorg_edge = store.disk_edge_block().expect("edge").expect("committed");
    let b_safe = B_HEAD - DB_COMMIT_THRESHOLD as u64;
    assert!(
        reorg_edge == 2 || reorg_edge == b_safe,
        "the reconciliation commit lands at T, or the backlog drained to {b_safe} after it: \
         {reorg_edge}"
    );
    assert_eq!(
        store
            .get_canonical_block_hash(reorg_edge)
            .await
            .expect("read"),
        Some(chain_b[(reorg_edge - 2) as usize].hash()),
        "disk on chain B"
    );
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(reorg_edge)
    );
    // The backlog above T drains as the chain moves on, the way a live node's next blocks
    // move the safe-commit root.
    let mut b_headers = vec![block1.header.clone()];
    b_headers.extend(chain_b.iter().map(|b| b.header.clone()));
    for _ in 0..3 {
        let parent = b_headers.last().expect("non-empty").clone();
        let next = extend_chain(&store, &blockchain, &parent, parent.number + 1, 13)
            .pop()
            .expect("next block");
        truth_b.push(record(&store, &next.header, &tracked));
        b_headers.push(next.header);
        canonicalize(&store, &b_headers).await;
    }

    let b_edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(
        b_edge > a_edge,
        "chain B committed past chain A's edge: {b_edge}"
    );
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(b_edge)
    );
    assert_eq!(archive.oldest_archived_block().expect("bounds"), Some(0));

    // Every block up to the edge reads as chain B (blocks 0 and 1 are shared).
    for n in 0..=b_edge {
        let header = if n == 0 {
            &genesis
        } else {
            &b_headers[(n - 1) as usize]
        };
        let view = store
            .state_view_at(n, header.state_root)
            .expect("open")
            .unwrap_or_else(|| panic!("chain B block {n} readable"));
        assert_eq!(
            snapshot(&view, &tracked),
            truth_b[n as usize],
            "chain B block {n}"
        );
        if n < b_edge {
            assert!(view.is_historical(), "block {n} served by the archive");
        }
    }

    // Nothing of chain A above the pivot survives.
    for header in &a_headers[1..(a_edge as usize)] {
        assert!(
            store
                .state_view_at(header.number, header.state_root)
                .expect("open")
                .is_none(),
            "chain A block {} must be gone from the archive",
            header.number
        );
        assert!(
            !store
                .has_historical_state_at(header.number, header.state_root)
                .expect("has"),
            "chain A block {}",
            header.number
        );
    }

    // Proofs at chain B's archived blocks are valid against their state roots.
    for header in &b_headers[..(b_edge as usize) - 1] {
        let keys: Vec<H256> = tracked
            .slots
            .iter()
            .filter(|(address, _)| *address == BEACON_ROOTS)
            .map(|(_, slot)| *slot)
            .take(8)
            .collect();
        let proof = store
            .get_account_proof_at(header.number, header.state_root, BEACON_ROOTS, &keys)
            .await
            .expect("proof")
            .expect("proof available");
        common::verify_account_proof(header.state_root, BEACON_ROOTS, &proof);
    }
}

/// What the node reports for every commit attempted after its simulated death.
const DEAD: &str = "the node died after the main commit of a deep reorg";

/// The real archive, except that it never applies a staged reorg after the main commit: as if
/// the process died between the two. A dead process commits nothing more, so every commit
/// attempted after that point is refused, and the main database keeps the reorg's commit as
/// its last one. Without that, a later commit pass (the replayed blocks' own flushes can reach
/// the persist worker after the reorg's forkchoice update has moved the safe-commit root)
/// would archive on top of a reorg that was never applied: a state no crash can produce.
///
/// With `reports` set, the process lives on instead, and is told that applying the reorg failed.
/// What it commits after that is refused all the same, but counted: there must be none.
#[derive(Debug)]
struct DiesAfterMainCommit {
    archive: std::sync::Arc<ethrex_archive::RocksDbArchiveStore>,
    dead: std::sync::atomic::AtomicBool,
    reports: bool,
    commits_after: std::sync::atomic::AtomicU64,
}

impl DiesAfterMainCommit {
    fn new(archive: std::sync::Arc<ethrex_archive::RocksDbArchiveStore>, reports: bool) -> Self {
        Self {
            archive,
            dead: std::sync::atomic::AtomicBool::new(false),
            reports,
            commits_after: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl ArchiveBackend for DiesAfterMainCommit {
    fn on_before_commit(
        &self,
        reorg_heights: Option<(u64, u64)>,
        layers: &[ethrex_storage::ArchiveCommitLayer],
        disk_edge_block: Option<u64>,
        irreversible_upto: Option<u64>,
    ) -> Result<(), ethrex_storage::error::StoreError> {
        if self.dead.load(std::sync::atomic::Ordering::Acquire) {
            self.commits_after
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            return Err(ethrex_storage::error::StoreError::Custom(DEAD.to_string()));
        }
        self.archive
            .on_before_commit(reorg_heights, layers, disk_edge_block, irreversible_upto)
    }

    fn on_after_commit(
        &self,
        reorg_heights: Option<(u64, u64)>,
    ) -> Result<(), ethrex_storage::error::StoreError> {
        if reorg_heights.is_some() {
            self.dead.store(true, std::sync::atomic::Ordering::Release);
            if self.reports {
                return Err(ethrex_storage::error::StoreError::Custom(DEAD.to_string()));
            }
            return Ok(());
        }
        self.archive.on_after_commit(reorg_heights)
    }

    fn reconcile_to(
        &self,
        disk_edge_block: u64,
        disk_edge_hash: Option<H256>,
    ) -> Result<(), ethrex_storage::error::StoreError> {
        self.archive.reconcile_to(disk_edge_block, disk_edge_hash)
    }

    fn oldest_archived_block(&self) -> Result<Option<u64>, ethrex_storage::error::StoreError> {
        self.archive.oldest_archived_block()
    }

    fn highest_archived_block(&self) -> Result<Option<u64>, ethrex_storage::error::StoreError> {
        self.archive.highest_archived_block()
    }

    fn supports_proofs(&self) -> bool {
        self.archive.supports_proofs()
    }

    fn has_historical_state(
        &self,
        block_number: u64,
        state_root: H256,
        disk_edge_block: u64,
        disk_edge_hash: Option<H256>,
        live_snapshot: &dyn ethrex_storage::api::StorageReadView,
    ) -> Result<bool, ethrex_storage::error::StoreError> {
        self.archive.has_historical_state(
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )
    }

    fn state_view(
        &self,
        block_number: u64,
        state_root: H256,
        disk_edge_block: u64,
        disk_edge_hash: Option<H256>,
        live_snapshot: std::sync::Arc<dyn ethrex_storage::api::StorageReadView>,
    ) -> Result<
        Option<Box<dyn ethrex_storage::HistoricalStateView>>,
        ethrex_storage::error::StoreError,
    > {
        self.archive.state_view(
            block_number,
            state_root,
            disk_edge_block,
            disk_edge_hash,
            live_snapshot,
        )
    }
}

/// The node dies after the main database commits a deep reorg and before the archive applies
/// it. On restart the archive sees the disk holds the new chain and applies the staged reorg.
#[tokio::test(flavor = "multi_thread")]
async fn crash_after_the_reorg_commit_is_recovered_on_restart() {
    reorg_the_archive_does_not_apply_is_recovered_on_restart(false).await;
}

/// The archive cannot apply a deep reorg that the main database committed, and the node goes on.
/// The layers it committed are still in its cache, and the values on disk are the ones after
/// them: committing them again would archive those as the values before. So nothing is committed
/// any more, and the restart recovers as after a crash.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_committed_after_the_archive_failed_to_apply_a_reorg() {
    reorg_the_archive_does_not_apply_is_recovered_on_restart(true).await;
}

async fn reorg_the_archive_does_not_apply_is_recovered_on_restart(reports: bool) {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = std::sync::Arc::new(
        ethrex_archive::RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Full)
            .expect("open archive"),
    );
    let dying = std::sync::Arc::new(DiesAfterMainCommit::new(archive.clone(), reports));
    let config = ethrex_storage::StoreConfig {
        archive: Some(dying.clone()),
        ..ethrex_storage::StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
    };
    let mut store = Store::new_with_config(
        dir.path().join("db"),
        ethrex_storage::EngineType::RocksDB,
        config,
    )
    .expect("open store");
    store
        .add_initial_state(common::load_genesis())
        .await
        .expect("genesis");
    common::wait_for_flat_key_values(&store).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let genesis = store.get_block_header(0).expect("read").expect("genesis");

    let tracked = Tracked {
        accounts: vec![BEACON_ROOTS, HISTORY_STORAGE],
        slots: system_contract_slots(
            &(1..=A_HEAD)
                .map(|n| genesis.timestamp + 12 * n)
                .chain((2..=B_HEAD).map(|n| genesis.timestamp + 12 + 13 * (n - 1)))
                .collect::<Vec<_>>(),
            &(1..=B_HEAD).collect::<Vec<_>>(),
        ),
    };
    let block1 = extend_chain(&store, &blockchain, &genesis, 1, 12)
        .pop()
        .expect("block 1");
    let truth = [
        record(&store, &genesis, &tracked),
        record(&store, &block1.header, &tracked),
    ];
    let chain_b = extend_chain(&store, &blockchain, &block1.header, B_HEAD, 13);
    let chain_a = extend_chain(&store, &blockchain, &genesis, A_HEAD, 12);
    let a_headers: Vec<BlockHeader> = chain_a.iter().map(|b| b.header.clone()).collect();
    canonicalize(&store, &a_headers).await;
    let a_edge = store.disk_edge_block().expect("edge").expect("committed");

    let head_b = chain_b.last().expect("chain B").header.clone();
    let reorg =
        apply_fork_choice_with_deep_reorg(&blockchain, head_b.hash(), H256::zero(), H256::zero())
            .await;
    // What the node says of the commits it refuses once the archive failed.
    let is_refusal = |error: &str| {
        error.contains(DEAD)
            || (reports && error.contains("trie persistence state is indeterminate"))
    };
    if let Err(error) = reorg {
        assert!(reports && is_refusal(&error.to_string()), "reorg: {error}");
    }
    // A replayed block flushed after the death reports its refused commit here.
    if let Err(error) = store.wait_for_persistence_idle().await {
        assert!(is_refusal(&error.to_string()), "flush: {error}");
    }
    if reports {
        assert!(
            dying.dead.load(std::sync::atomic::Ordering::Acquire),
            "the archive never got to apply the reorg"
        );
        // Asked for outright, a commit is refused before it reaches the archive.
        let error = store
            .commit_through_head()
            .await
            .expect_err("a commit after the failure");
        assert!(is_refusal(&error.to_string()), "commit: {error}");
        assert_eq!(
            dying
                .commits_after
                .load(std::sync::atomic::Ordering::Acquire),
            0,
            "commits reached the archive after it failed to apply the reorg"
        );
    }
    assert_eq!(
        store.disk_edge_block().expect("edge"),
        Some(2),
        "disk on chain B"
    );
    // The archive never applied the reorg: chain A is still archived, the reorg staged.
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(a_edge)
    );

    if let Err(error) = store.shutdown().await {
        assert!(
            reports && is_refusal(&error.to_string()),
            "shut down: {error}"
        );
    }
    drop(blockchain);
    drop(store);
    drop(dying);
    drop(archive);

    let (store, archive) = common::open_store(dir.path(), ArchiveMode::Full);
    assert_eq!(archive.highest_archived_block().expect("bounds"), Some(2));
    for (n, header) in [(0, &genesis), (1, &block1.header)] {
        let view = store
            .state_view_at(n, header.state_root)
            .expect("open")
            .unwrap_or_else(|| panic!("block {n} readable after recovery"));
        assert!(view.is_historical());
        assert_eq!(snapshot(&view, &tracked), truth[n as usize], "block {n}");
    }
    for header in &a_headers[1..(a_edge as usize)] {
        assert!(
            store
                .state_view_at(header.number, header.state_root)
                .expect("open")
                .is_none(),
            "chain A block {} must be gone",
            header.number
        );
    }
}
