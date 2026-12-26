//! Full sync driven through the sync manager, as a node runs it, with local history files and
//! either no peer to download from or a node on localhost that serves what it is given.

use std::{
    net::Ipv4Addr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use ethrex_archive::{
    block_source::Era1BlockSource,
    era1::{Era1FileName, Era1ImportOptions, Era1Writer},
};
use ethrex_blockchain::{
    Blockchain,
    history::{HistoricalBlockSource, HistoryError, VerifiedHistoricalBatch},
};
use ethrex_common::{
    H256, U256,
    types::{Block, BlockHeader, BlockNumber, Genesis, Receipt},
};
use ethrex_p2p::{
    network::P2PContext,
    peer_handler::PeerHandler,
    peer_table::{PeerTable, PeerTableServer, PeerTableServerProtocol as _},
    rlpx::initiator::{RLPxInitiator, RlpxInitiatorProtocol as _},
    sync::{BackfillConfig, HistoryChain, HistoryFiles, SyncMode},
    sync_manager::SyncManager,
    test_utils::serve_p2p_requests_on,
    types::{NetworkConfig, Node},
    utils::public_key_from_signing_key,
};
use ethrex_rpc::test_utils::dummy_peer_handler;
use ethrex_storage::{EngineType, RecordedChainHistory, Store};
use secp256k1::SecretKey;
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// The network the era1 files carry in their names.
const NETWORK: &str = "testnet";

/// Writes `blocks`, with their receipts, as the era1 file of epoch `epoch` in `dir`, the total
/// difficulty before them being `total_difficulty`. Returns the file's accumulator and the
/// total difficulty after them.
pub fn write_era1<'a>(
    dir: &Path,
    epoch: u64,
    blocks: impl IntoIterator<Item = (&'a Block, Vec<Receipt>)>,
    mut total_difficulty: U256,
) -> (H256, U256) {
    let staging = dir.join("staging");
    let mut writer = Era1Writer::new(std::io::BufWriter::new(
        std::fs::File::create(&staging).expect("create file"),
    ))
    .expect("start era1 file");
    for (block, receipts) in blocks {
        assert_eq!(receipts.len(), block.body.transactions.len());
        total_difficulty += block.header.difficulty;
        writer
            .add_block(block, &receipts, total_difficulty)
            .expect("write block");
    }
    let (_, accumulator) = writer.finish().expect("finish era1 file");
    std::fs::rename(
        &staging,
        dir.join(Era1FileName::format(NETWORK, epoch, accumulator)),
    )
    .expect("name the file");
    (accumulator, total_difficulty)
}

/// The options that read [`write_era1`]'s files, checked against the trusted roots
/// `accumulators`.
pub fn era1_options(accumulators: &[H256]) -> Era1ImportOptions {
    Era1ImportOptions {
        network: Some(NETWORK.to_string()),
        max_block: None,
        expected_accumulators: Some(accumulators.to_vec()),
    }
}

/// The batches read from era1 files, in order: first and last block.
#[derive(Clone, Default)]
pub struct Reads(Arc<Mutex<Vec<(BlockNumber, BlockNumber)>>>);

impl Reads {
    pub fn all(&self) -> Vec<(BlockNumber, BlockNumber)> {
        self.0.lock().expect("reads").clone()
    }

    /// Asserts the batches cover blocks `first..=last`, each once and in order.
    pub fn assert_cover(&self, first: BlockNumber, last: BlockNumber) {
        let reads = self.all();
        assert_eq!(reads.first().map(|read| read.0), Some(first), "{reads:?}");
        assert_eq!(reads.last().map(|read| read.1), Some(last), "{reads:?}");
        assert!(
            reads.windows(2).all(|pair| pair[0].1 + 1 == pair[1].0),
            "{reads:?}"
        );
    }
}

/// Runs between two batches: see [`SyncSetup::before_batch`].
pub type BetweenBatches = Box<dyn FnOnce(&CancellationToken) + Send>;

/// Era1 files that record what is read from them.
struct RecordedFiles {
    files: Era1BlockSource,
    reads: Reads,
    store: Store,
    recorded_at_first_read: Arc<Mutex<Option<RecordedChainHistory>>>,
    before_batch: Option<(BlockNumber, BetweenBatches)>,
    cancel: CancellationToken,
}

impl RecordedFiles {
    /// Runs what the test asked for before the batch from block `first` is read, every block
    /// before it being canonical by then.
    fn between_batches(&mut self, first: BlockNumber) {
        if let Some((_, run)) = self.before_batch.take_if(|(before, _)| *before == first) {
            let deadline = Instant::now() + Duration::from_secs(300);
            while self.store.get_latest_block_number().expect("head") + 1 < first {
                assert!(Instant::now() < deadline, "the blocks before do not run");
                std::thread::sleep(Duration::from_millis(1));
            }
            run(&self.cancel);
        }
    }
}

impl HistoricalBlockSource for RecordedFiles {
    fn is_authenticated(&self) -> bool {
        self.files.is_authenticated()
    }

    fn header(&mut self, number: BlockNumber) -> Result<BlockHeader, HistoryError> {
        self.files.header(number)
    }

    fn header_links(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<(H256, H256), HistoryError> {
        self.files.header_links(first, last)
    }

    fn reach_from(
        &mut self,
        from: BlockNumber,
        max_block: Option<BlockNumber>,
    ) -> Result<Option<(BlockNumber, H256)>, HistoryError> {
        self.files.reach_from(from, max_block)
    }

    fn read_verified(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<VerifiedHistoricalBatch, HistoryError> {
        self.between_batches(first);
        let mut reads = self.reads.0.lock().expect("reads");
        if reads.is_empty() {
            *self.recorded_at_first_read.lock().expect("record") =
                self.store.recorded_chain_history().expect("record");
        }
        reads.push((first, last));
        drop(reads);
        self.files.read_verified(first, last)
    }
}

/// A node on localhost that serves the headers and bodies of a run of blocks over RLPx, and
/// answers for no other block past genesis: a sync that asked it for one would not get past it.
pub struct ServingNode {
    node: Node,
    genesis: Genesis,
}

impl ServingNode {
    /// Serves `blocks`, consecutive ones of the chain on `genesis`, the last one its head.
    pub async fn start(genesis: Genesis, blocks: &[Block]) -> Self {
        let (context, store, listener) = p2p_context(&genesis).await;
        store.add_blocks(blocks.to_vec()).await.expect("blocks");
        let canonical: Vec<(BlockNumber, H256)> = blocks
            .iter()
            .map(|block| (block.header.number, block.hash()))
            .collect();
        let (head, hash) = *canonical.last().expect("a block");
        store
            .forkchoice_update(canonical, head, hash, None, None)
            .await
            .expect("canonical chain");
        let node = context.local_node.clone();
        tokio::spawn(serve_p2p_requests_on(context, listener));
        Self { node, genesis }
    }

    /// The peers of a node on the same genesis connected to this one alone.
    async fn as_only_peer(&self) -> PeerHandler {
        // It only dials out, so nothing listens on its port.
        let (context, _, _) = p2p_context(&self.genesis).await;
        let table = context.table.clone();
        let initiator = RLPxInitiator::spawn(context);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            // Again until it is up: the first calls can come before it listens.
            initiator.initiate(self.node.clone()).expect("dial");
            for _ in 0..50 {
                if table.peer_count().await.expect("peer count") > 0 {
                    return PeerHandler::new(table, initiator);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                Instant::now() < deadline,
                "the serving node does not answer"
            );
        }
    }
}

/// What a node on `genesis` needs to speak RLPx on localhost, the in-memory database it
/// answers from, and the listener bound to the address it advertises. Every node has a key of
/// its own: one is connected to another only once.
async fn p2p_context(genesis: &Genesis) -> (P2PContext, Store, TcpListener) {
    static NEXT_KEY: AtomicU8 = AtomicU8::new(1);
    let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
    let signer = SecretKey::from_byte_array(&[key; 32]).expect("valid key");
    // Kept bound until the node serves on it: no other test can take the port meanwhile.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("a free port");
    let address = listener.local_addr().expect("a bound address");
    let node = Node::new(
        address.ip(),
        address.port(),
        address.port(),
        public_key_from_signing_key(&signer),
    );
    let mut store = Store::new("memory", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    let table: PeerTable = PeerTableServer::spawn(node.node_id(), 10, store.clone());
    let context = P2PContext::new(
        node.clone(),
        NetworkConfig::from_node(&node),
        TaskTracker::new(),
        signer,
        table,
        store.clone(),
        Arc::new(Blockchain::for_test_harness(store.clone())),
        "ethrex/test".to_string(),
        None,
        1000,
        100.0,
    )
    .expect("p2p context");
    (context, store, listener)
}

/// What a [`FullSync`] runs with besides its files.
#[derive(Default)]
pub struct SyncSetup<'a> {
    /// The trusted roots the files are checked against, if any.
    pub accumulators: Option<&'a [H256]>,
    /// Blocks read at a time: as many as a downloaded batch when `None`.
    pub batch_size: Option<u64>,
    /// The only peer, if any.
    pub peer: Option<&'a ServingNode>,
    /// Runs before the files' batch from this block on is read, once every block before it is
    /// canonical, with the token that cancels the sync.
    pub before_batch: Option<(BlockNumber, BetweenBatches)>,
}

/// A node's full sync with the era1 files in a directory, and what it read from them.
pub struct FullSync {
    manager: SyncManager,
    store: Store,
    cancel: CancellationToken,
    tracker: TaskTracker,
    pub reads: Reads,
    /// What the database recorded of the history it keeps when the first batch was read.
    pub recorded_at_first_read: Arc<Mutex<Option<RecordedChainHistory>>>,
}

impl FullSync {
    /// Starts a sync to `sync_head` with the files in `era_dir`, checked against the trusted
    /// roots `accumulators` when given, read `batch_size` blocks at a time (as many as a
    /// downloaded batch when `None`).
    pub async fn start(
        store: &Store,
        blockchain: &Arc<Blockchain>,
        era_dir: &Path,
        accumulators: Option<&[H256]>,
        batch_size: Option<u64>,
        sync_head: H256,
    ) -> Self {
        let setup = SyncSetup {
            accumulators,
            batch_size,
            ..Default::default()
        };
        Self::start_with(store, blockchain, era_dir, sync_head, setup).await
    }

    /// Same as [`Self::start`], as `setup` says.
    pub async fn start_with(
        store: &Store,
        blockchain: &Arc<Blockchain>,
        era_dir: &Path,
        sync_head: H256,
        setup: SyncSetup<'_>,
    ) -> Self {
        let reads = Reads::default();
        let recorded_at_first_read = Arc::default();
        let cancel = CancellationToken::new();
        let options = Era1ImportOptions {
            expected_accumulators: setup.accumulators.map(<[H256]>::to_vec),
            ..era1_options(&[])
        };
        let source = Box::new(RecordedFiles {
            files: Era1BlockSource::new(era_dir, options).expect("era1 files"),
            reads: reads.clone(),
            store: store.clone(),
            recorded_at_first_read: Arc::clone(&recorded_at_first_read),
            before_batch: setup.before_batch,
            cancel: cancel.clone(),
        });
        let history = match setup.batch_size {
            Some(batch_size) => HistoryFiles::new(source).with_batch_size(batch_size),
            None => HistoryFiles::new(source),
        };
        let tracker = TaskTracker::new();
        let peers = match setup.peer {
            Some(peer) => peer.as_only_peer().await,
            // The peer table holds on to the store it is given: not the one under test, which
            // the test reopens.
            None => {
                let store = Store::new("memory", EngineType::InMemory).expect("in-memory store");
                dummy_peer_handler(store).await
            }
        };
        let sync = Self {
            manager: Self::manager(
                store,
                blockchain,
                peers,
                Some(history),
                cancel.clone(),
                tracker.clone(),
            )
            .await,
            store: store.clone(),
            cancel,
            tracker,
            reads,
            recorded_at_first_read,
        };
        sync.manager.sync_to_fcu_head(sync_head);
        sync
    }

    /// Starts a sync to `sync_head` that downloads every block from `peer`.
    pub async fn from_peer(
        store: &Store,
        blockchain: &Arc<Blockchain>,
        peer: &ServingNode,
        sync_head: H256,
    ) -> Self {
        let cancel = CancellationToken::new();
        let tracker = TaskTracker::new();
        let peers = peer.as_only_peer().await;
        let sync = Self {
            manager: Self::manager(
                store,
                blockchain,
                peers,
                None,
                cancel.clone(),
                tracker.clone(),
            )
            .await,
            store: store.clone(),
            cancel,
            tracker,
            reads: Reads::default(),
            recorded_at_first_read: Arc::default(),
        };
        sync.manager.sync_to_fcu_head(sync_head);
        sync
    }

    async fn manager(
        store: &Store,
        blockchain: &Arc<Blockchain>,
        peers: PeerHandler,
        history: Option<HistoryFiles>,
        cancel: CancellationToken,
        tracker: TaskTracker,
    ) -> SyncManager {
        SyncManager::new_with_history(
            peers,
            &SyncMode::Full,
            cancel,
            blockchain.clone(),
            store.clone(),
            std::env::temp_dir(),
            BackfillConfig {
                mode: HistoryChain::Off,
                tx_index_horizon: 0,
            },
            tracker,
            history,
        )
        .await
    }

    /// Cancels the sync once the head is at or past `block`, as a shutdown does.
    pub async fn cancel_at(&self, block: BlockNumber) {
        wait_until("the head moves", || {
            self.store.get_latest_block_number().expect("head") >= block
        })
        .await;
        self.cancel.cancel();
    }

    /// Waits for the cycle to end, stops the node's sync tasks, and returns the errors the
    /// cycle reported.
    pub async fn finish(self) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(300);
        let diagnostics = loop {
            let diagnostics = self.manager.get_sync_diagnostics().await;
            if diagnostics.sync_cycles_started > 0 && diagnostics.current_phase == "idle" {
                break diagnostics;
            }
            assert!(Instant::now() < deadline, "the cycle did not end");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        self.cancel.cancel();
        self.tracker.close();
        self.tracker.wait().await;
        diagnostics
            .recent_errors
            .into_iter()
            .map(|error| error.error_message)
            .collect()
    }
}

async fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(300);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Runs again the stored blocks whose state a restart left out, as the node does before it
/// syncs: those after the last block committed to disk, up to the head. Returns the head.
pub async fn regenerate_head_state(store: &Store, blockchain: &Blockchain) -> BlockNumber {
    let head = store.get_latest_block_number().expect("head");
    let edge = store.disk_edge_block().expect("edge").unwrap_or(0);
    for number in edge + 1..=head {
        let hash = store
            .get_canonical_block_hash(number)
            .await
            .expect("read")
            .expect("canonical");
        let block = store
            .get_block_by_hash(hash)
            .await
            .expect("read")
            .expect("stored");
        blockchain
            .add_block_pipeline(block, None)
            .unwrap_or_else(|error| panic!("block {number} runs again: {error}"));
    }
    head
}
