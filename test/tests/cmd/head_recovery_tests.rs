//! Recovery of the head state when a node starts on a database that keeps some blocks'
//! payloads only to execute them again.

use ethrex::{
    cli::{Options, compute_effective_datadir},
    initializers::{get_network, init_l1, init_store, regenerate_head_state},
};
use ethrex_blockchain::{
    Blockchain,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction,
        ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, Transaction, TxKind,
    },
};
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_p2p::sync::{HistoryChain, SyncMode};
use ethrex_storage::{DB_COMMIT_THRESHOLD, EngineType, Store};
use secp256k1::SecretKey;
use std::{collections::BTreeSet, fs::File, path::PathBuf, sync::Arc};

/// Blocks the node executed before it stopped: more than it keeps the state of in memory.
const HEAD: u64 = DB_COMMIT_THRESHOLD as u64 + 100;
/// The first block whose payload the database keeps for good, above the head.
const FIRST_KEPT: u64 = HEAD + 100;

fn sender() -> LocalSigner {
    LocalSigner::new(SecretKey::from_slice(&[0x42; 32]).unwrap())
}

fn genesis_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures/genesis/perf-ci.json")
}

/// The genesis of the chain, where [`sender`] holds 100 ether.
fn genesis() -> Genesis {
    let mut genesis: Genesis =
        serde_json::from_reader(File::open(genesis_path()).unwrap()).unwrap();
    genesis.alloc.insert(
        sender().address,
        GenesisAccount {
            code: Default::default(),
            storage: Default::default(),
            balance: U256::from(10).pow(U256::from(20)),
            nonce: 0,
        },
    );
    genesis
}

/// A chain of `HEAD` blocks on `genesis`, each with a transfer, so no two share a state.
async fn chain_on(genesis: &Genesis) -> Vec<Block> {
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(genesis.clone()).await.unwrap();
    let blockchain = Blockchain::default_with_store(store.clone());
    let signer = Signer::from(sender());
    let mut parent = store.get_block_header(0).unwrap().unwrap();
    let mut blocks = Vec::new();
    while parent.number < HEAD {
        let mut transfer = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: genesis.config.chain_id,
            nonce: parent.number,
            max_fee_per_gas: U256::from(10_000_000_000u64),
            gas_limit: 100_000,
            to: TxKind::Call(Address::from_low_u64_be(0xbeef)),
            value: U256::one(),
            ..Default::default()
        });
        transfer.sign_inplace(&signer).await.unwrap();
        blockchain.add_transaction_to_pool(transfer).await.unwrap();
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let payload = create_payload(&args, &store, bytes::Bytes::new()).unwrap();
        let block = blockchain.build_payload(payload).unwrap().payload;
        assert_eq!(
            block.body.transactions.len(),
            1,
            "block {}",
            block.header.number
        );
        blockchain.add_block(block.clone()).unwrap();
        blockchain
            .remove_block_transactions_from_pool(&block)
            .unwrap();
        parent = block.header.clone();
        blocks.push(block);
    }
    let roots: BTreeSet<H256> = blocks.iter().map(|block| block.header.state_root).collect();
    assert_eq!(roots.len(), blocks.len(), "every block changes the state");
    blocks
}

/// A node that stops with its head above the state on disk SHALL rebuild the head state when
/// it starts again from the replay rows of the blocks in between, which the permanent tables
/// do not hold, and go on from there.
#[tokio::test]
async fn the_head_state_is_rebuilt_from_replay_rows() {
    let genesis = genesis();
    let blocks = chain_on(&genesis).await;
    let dir = tempfile::tempdir().unwrap();

    let store = init_store(dir.path(), genesis.clone()).await.unwrap();
    store.request_post_merge_retention().await.unwrap();
    store
        .resolve_post_merge_retention(FIRST_KEPT)
        .await
        .unwrap();
    let blockchain = Blockchain::default_with_store(store.clone());
    {
        let _journal_skip = store.skip_state_history_upto(HEAD);
        for block in &blocks {
            blockchain
                .add_block_pipeline_bounded(block.clone(), None, DB_COMMIT_THRESHOLD)
                .unwrap();
            store
                .forkchoice_update(vec![], block.header.number, block.hash(), None, None)
                .await
                .unwrap();
        }
        store.wait_for_persistence_idle().await.unwrap();
    }
    let edge = store.disk_edge_block().unwrap().unwrap();
    store.shutdown().await.unwrap();
    drop((blockchain, store));

    let store = init_store(dir.path(), genesis).await.unwrap();
    let head = blocks.last().unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), HEAD);
    assert!(edge < HEAD, "the state of block {edge} is on disk");
    let on_disk = blocks[edge as usize - 1].header.state_root;
    assert_ne!(on_disk, head.header.state_root);
    assert!(store.has_state_root(on_disk).unwrap());
    assert!(!store.has_state_root(head.header.state_root).unwrap());
    let pruned = store.fullsync_replay_pruned_through().unwrap().unwrap();
    assert!(
        pruned + 7 <= edge,
        "rows up to {pruned} are gone, with the state of block {edge} on disk"
    );
    for block in &blocks {
        assert_eq!(
            store.get_block_body_by_hash(block.hash()).await.unwrap(),
            (block.header.number > pruned).then(|| block.body.clone()),
            "block {}",
            block.header.number
        );
    }

    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    regenerate_head_state(&store, &blockchain).await.unwrap();
    assert!(store.has_state_root(head.header.state_root).unwrap());
    assert_eq!(store.get_latest_block_number().unwrap(), HEAD);
}

/// A node stopped within a batch that had committed a proof-of-stake block below the first one
/// the database recorded SHALL refuse to start: its head, proof-of-work when it stopped, only
/// moves up to that block while the node starts.
#[tokio::test]
async fn a_start_that_recovers_a_proof_of_stake_head_below_the_recorded_block_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let opts = Options {
        network: Some(genesis_path().into()),
        datadir: dir.path().to_path_buf(),
        dev: false,
        syncmode: SyncMode::Full,
        history_chain: HistoryChain::PostMerge,
        p2p_disabled: true,
        authrpc_jwtsecret: dir.path().join("jwt.hex").to_string_lossy().into_owned(),
        ..Options::default_l1()
    };
    let network = get_network(&opts);
    let datadir = compute_effective_datadir(&opts.datadir, &network, opts.dev);

    let store = init_store(&datadir, network.get_genesis().unwrap())
        .await
        .unwrap();
    store.request_post_merge_retention().await.unwrap();
    store.resolve_post_merge_retention(10).await.unwrap();
    let mut parent = store.get_block_header(0).unwrap().unwrap();
    for (number, difficulty) in [(1, 2), (2, 2), (3, 2), (4, 0)] {
        let header = BlockHeader {
            hash: Default::default(),
            number,
            parent_hash: parent.hash(),
            difficulty: U256::from(difficulty),
            ..parent
        };
        let hash = header.hash();
        if number <= 2 {
            let block = Block::new(header.clone(), BlockBody::default());
            store.add_block(block).await.unwrap();
            store
                .forkchoice_update(vec![], number, hash, None, None)
                .await
                .unwrap();
        } else {
            store.add_block_header(hash, header.clone()).await.unwrap();
        }
        parent = header;
    }
    store.put_disk_edge_for_test(4, parent.hash()).unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), 2);
    store.shutdown().await.unwrap();
    drop(store);

    let Err(refused) = init_l1(opts, None).await else {
        panic!("the node started");
    };
    let refused = refused.to_string();
    assert!(
        refused.contains("block 10 as its first proof-of-stake block")
            && refused.contains("its head, block 4, is already proof-of-stake"),
        "{refused}"
    );
}
