//! Block sync over the L2 `based` capability.
//!
//! A follower must keep importing new blocks whatever connections deliver them: after the
//! sequencer or the follower restarts, and when it holds several connections at once. The
//! sequencer should only re-send what the follower is missing.

use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, RwLock},
    time::Duration,
};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions, BlockchainType, L2Config,
    fork_choice::apply_fork_choice,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, Signature, U256,
    types::{
        Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
        GenesisAccount, fee_config::FeeConfig,
    },
};
use ethrex_l2::sequencer::block_producer::build_payload;
use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus, TrustedSequencer};
use ethrex_l2_rpc::signer::{LocalSigner, Signer};
use ethrex_p2p::rlpx::l2::{
    block_importer::L2BlockImporter,
    l2_connection::peer_head_on_local_chain,
    messages::{ChainIdentity, NewBlock},
    signed_queue::Admission,
};
use ethrex_rlp::encode::RLPEncode as _;
use ethrex_storage::{EngineType, Store};
use ethrex_storage_rollup::{EngineTypeRollup, StoreRollup};
use secp256k1::SecretKey;

/// The follower already has blocks 1..=5, as after the sequencer or the follower restarts. It
/// imports 6 and 7 as they arrive, whatever the order.
#[tokio::test]
async fn importer_extends_the_local_head() {
    let sequencer_chain = build_chain(7).await;
    let (store, blockchain) = follower_with(&sequencer_chain[..5]).await;
    let store_rollup = rollup_store();
    let importer = following_importer();

    // Block 7 arrives first: it has to wait for 6.
    assert!(submit(&importer, &sequencer_chain[6]));
    importer
        .import_ready_blocks(&store, &blockchain, &store_rollup)
        .await
        .unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), 5);
    assert!(importer.is_queued(7));

    assert!(submit(&importer, &sequencer_chain[5]));
    importer
        .import_ready_blocks(&store, &blockchain, &store_rollup)
        .await
        .unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), 7);
    assert_eq!(
        store.get_block_header(7).unwrap().unwrap().hash(),
        sequencer_chain[6].hash()
    );
    assert!(!importer.is_queued(7));
}

/// Blocks at or below the head, e.g. stored some other way since they were queued, are dropped
/// instead of blocking the queue.
#[tokio::test]
async fn blocks_at_or_below_the_head_are_dropped() {
    let sequencer_chain = build_chain(7).await;
    let (store, blockchain) = follower_with(&sequencer_chain[..5]).await;
    let importer = following_importer();

    for block in &sequencer_chain[2..] {
        submit(&importer, block);
    }
    import_block(&blockchain, &store, sequencer_chain[5].clone()).await;

    importer
        .import_ready_blocks(&store, &blockchain, &rollup_store())
        .await
        .unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), 7);
    assert!((3..=7).all(|number| !importer.is_queued(number)));
}

/// A block delivered again while it's still queued, e.g. by another connection, isn't queued
/// twice, so the connection that got the duplicate doesn't re-broadcast it.
#[tokio::test]
async fn a_queued_block_is_not_queued_again() {
    let sequencer_chain = build_chain(1).await;
    let importer = following_importer();

    assert!(submit(&importer, &sequencer_chain[0]));
    assert!(!submit(&importer, &sequencer_chain[0]));
}

/// Several connections delivering the same blocks at once, as when the node holds more than one
/// connection to the sequencer. The blocks get imported without overlapping imports, which would
/// deadlock on the merkleization pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_from_several_connections_are_imported() {
    let sequencer_chain = build_chain(10).await;
    let (store, blockchain) = follower_with(&[]).await;
    let importer = L2BlockImporter::spawn(
        store.clone(),
        blockchain,
        rollup_store(),
        SequencerState::from(SequencerStatus::Following),
        TrustedSequencer::new(Some(SEQUENCER)),
    );

    for _ in 0..4 {
        let (importer, blocks) = (importer.clone(), sequencer_chain.clone());
        tokio::spawn(async move {
            for block in &blocks {
                submit(&importer, block);
                tokio::task::yield_now().await;
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(60), async {
        while store.get_latest_block_number().unwrap() < 10 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("blocks were not imported");
}

/// A reconnecting follower that is behind on our chain gets blocks from its head on.
#[tokio::test]
async fn broadcast_starts_at_a_peer_head_on_our_chain() {
    let chain = build_chain(5).await;
    let (store, _) = follower_with(&chain).await;
    let peer_head = &chain[2].header;

    assert_eq!(
        peer_head_on_local_chain(&store, Some(peer_head.number), peer_head.hash()).unwrap(),
        Some(3)
    );
    // eth/68 only advertises the hash.
    assert_eq!(
        peer_head_on_local_chain(&store, None, peer_head.hash()).unwrap(),
        Some(3)
    );
}

/// A peer ahead of us already has every block we could send.
#[tokio::test]
async fn broadcast_starts_at_a_peer_head_ahead_of_ours() {
    let chain = build_chain(5).await;
    let (store, _) = follower_with(&chain[..3]).await;
    let peer_head = &chain[4].header;

    assert_eq!(
        peer_head_on_local_chain(&store, Some(peer_head.number), peer_head.hash()).unwrap(),
        Some(5)
    );
}

/// A peer head that isn't on our chain gives no starting point.
#[tokio::test]
async fn broadcast_ignores_a_peer_head_off_our_chain() {
    let chain = build_chain(5).await;
    let other_chain = build_chain(3).await;
    let (store, _) = follower_with(&chain).await;
    let peer_head = &other_chain[2].header;

    assert_eq!(
        peer_head_on_local_chain(&store, Some(peer_head.number), peer_head.hash()).unwrap(),
        None
    );
    assert_eq!(
        peer_head_on_local_chain(&store, None, peer_head.hash()).unwrap(),
        None
    );
}

/// The importer only gets blocks whose signature is already checked, so these tests don't sign.
const SEQUENCER: Address = Address::repeat_byte(1);

fn following_importer() -> L2BlockImporter {
    L2BlockImporter::new(
        SequencerState::from(SequencerStatus::Following),
        TrustedSequencer::new(Some(SEQUENCER)),
    )
}

/// `ethrex import --l2` of a directory with a file that has a rejected block, followed by the
/// corrected file, SHALL import the latter. An L2 cannot run stored blocks again that were
/// rolled back, so the first file SHALL leave none of its blocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_corrected_file_imports_after_one_with_a_rejected_block() {
    let blocks = build_chain(3).await;
    let mut header = blocks[2].header.clone();
    header.hash = Default::default();
    header.transactions_root = H256::repeat_byte(0xcd);
    let rejected = Block::new(header, blocks[2].body.clone());

    let files = tempfile::tempdir().unwrap();
    for (name, last) in [("0001.rlp", &rejected), ("0002.rlp", &blocks[2])] {
        let bytes = [&blocks[0], &blocks[1], last].map(|block| block.encode_to_vec());
        std::fs::write(files.path().join(name), bytes.concat()).unwrap();
    }
    let datadir = tempfile::tempdir().unwrap();
    let options = BlockchainOptions {
        r#type: BlockchainType::L2(L2Config::default()),
        mempool_prewarm_enabled: false,
        ..BlockchainOptions::default()
    };
    let path = files.path().to_str().unwrap();
    let err = ethrex::cli::import_blocks(path, datadir.path(), GENESIS.clone(), options)
        .await
        .expect_err("one file has a rejected block");
    assert_eq!(err.to_string(), "1 of 2 files failed to import");

    let store = ethrex::initializers::load_store(datadir.path())
        .await
        .unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), 3);
    assert_eq!(
        store.get_canonical_block_hash(3).await.unwrap(),
        Some(blocks[2].hash())
    );
}

/// An L2 whose current fee config is `fee_config`.
pub(super) fn l2_blockchain(store: &Store, fee_config: FeeConfig) -> Arc<Blockchain> {
    l2_blockchain_with(store, Arc::new(RwLock::new(fee_config)))
}

pub(super) fn l2_blockchain_with(
    store: &Store,
    fee_config: Arc<RwLock<FeeConfig>>,
) -> Arc<Blockchain> {
    let l2_config = L2Config { fee_config };
    let options = BlockchainOptions {
        r#type: BlockchainType::L2(l2_config),
        min_tip_wei: 0,
        // Its threads would outlive the test.
        mempool_prewarm_enabled: false,
        ..BlockchainOptions::default()
    };
    Arc::new(Blockchain::new(store.clone(), options))
}

/// Blocks 1..=`length` produced on a separate store, as the sequencer would.
pub(super) async fn build_chain(length: u64) -> Vec<Block> {
    let store = test_store().await;
    let blockchain = l2_blockchain(&store, FeeConfig::default());
    let mut parent = store.get_block_header(0).unwrap().unwrap();
    let mut chain = Vec::new();
    for _ in 0..length {
        let block = new_block(&blockchain, &store, &parent).await;
        parent = block.header.clone();
        import_block(&blockchain, &store, block.clone()).await;
        chain.push(block);
    }
    chain
}

pub(super) async fn follower_with(blocks: &[Block]) -> (Store, Arc<Blockchain>) {
    let store = test_store().await;
    let blockchain = l2_blockchain(&store, FeeConfig::default());
    for block in blocks {
        import_block(&blockchain, &store, block.clone()).await;
    }
    (store, blockchain)
}

pub(super) async fn import_block(blockchain: &Blockchain, store: &Store, block: Block) {
    let hash = block.hash();
    blockchain.add_block_pipeline(block, None).unwrap();
    apply_fork_choice(store, hash, hash, hash, None)
        .await
        .unwrap();
}

fn submit(importer: &L2BlockImporter, block: &Block) -> bool {
    let msg = NewBlock {
        block: Arc::new(block.clone()),
        signature: Signature::default(),
        fee_config: FeeConfig::default(),
    };
    importer.submit(0, msg, SEQUENCER) == Ok(Admission::Queued)
}

fn rollup_store() -> StoreRollup {
    StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory).unwrap()
}

pub(super) async fn new_block(
    blockchain: &Arc<Blockchain>,
    store: &Store,
    parent: &BlockHeader,
) -> Block {
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::random(),
        random: H256::random(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::random()),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let block = create_payload(&args, store, Bytes::new()).unwrap();
    build_payload(
        blockchain.clone(),
        block,
        store,
        &mut Default::default(),
        DEFAULT_BUILDER_GAS_CEIL,
        vec![],
    )
    .await
    .unwrap()
    .0
    .payload
}

/// Has funds since the genesis.
pub(super) fn funded_account() -> Signer {
    LocalSigner::new(SecretKey::from_slice(&[5; 32]).unwrap()).into()
}

static GENESIS: LazyLock<Genesis> = LazyLock::new(|| {
    let file = File::open(workspace_root().join("fixtures/genesis/execution-api.json"))
        .expect("Failed to open genesis file");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("Failed to deserialize genesis file");
    let account = GenesisAccount {
        balance: U256::from(10).pow(18.into()),
        code: Bytes::new(),
        storage: Default::default(),
        nonce: 0,
    };
    genesis.alloc.insert(funded_account().address(), account);
    genesis
});

/// The chain [`build_chain`] and [`follower_with`] use.
pub(super) static CHAIN: LazyLock<ChainIdentity> = LazyLock::new(|| ChainIdentity {
    chain_id: GENESIS.config.chain_id,
    genesis_hash: GENESIS.get_block().hash(),
});

pub(super) async fn test_store() -> Store {
    open_test_store(Path::new("store.db"), EngineType::InMemory).await
}

/// Opens a store of the chain of [`test_store`], and creates it if there is none.
pub(super) async fn open_test_store(path: &Path, engine_type: EngineType) -> Store {
    let mut store = Store::new(path, engine_type).expect("Failed to build DB for testing");
    store
        .add_initial_state(GENESIS.clone())
        .await
        .expect("Failed to add genesis state");
    store
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}
