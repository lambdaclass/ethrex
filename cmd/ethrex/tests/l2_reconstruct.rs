//! Runs `ethrex l2 reconstruct` with the blobs of some batches.

// Without `l2-sql` the rollup store isn't on disk.
#![cfg(all(feature = "l2", feature = "l2-sql"))]

use std::{path::Path, process::Command, sync::Arc};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions, BlockchainType, L2Config,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256,
    types::{Block, ELASTICITY_MULTIPLIER, Fork, fee_config::FeeConfig},
};
use ethrex_l2::sequencer::{block_producer::build_payload, l1_committer::generate_blobs_bundle};
use ethrex_storage::{EngineType, Store};
use ethrex_storage_rollup::{EngineTypeRollup, StoreRollup};

const GENESIS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/genesis/l2.json"
);
const GAS_LIMIT: u64 = 30_000_000;

/// Blocks 1 to `count` of the chain, without transactions.
async fn blocks(count: u64) -> Vec<Block> {
    let store = Store::new_from_genesis(Path::new(""), EngineType::InMemory, GENESIS)
        .await
        .expect("store");
    let options = BlockchainOptions {
        r#type: BlockchainType::L2(L2Config::default()),
        ..Default::default()
    };
    let blockchain = Arc::new(Blockchain::new(store.clone(), options));
    let mut parent = store.get_block_header(0).expect("store").expect("genesis");
    let mut blocks = Vec::new();
    for number in 1..=count {
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 1,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Default::default(),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: GAS_LIMIT,
        };
        let payload = create_payload(&args, &store, Bytes::new()).expect("payload");
        let (result, fee_config) = build_payload(
            blockchain.clone(),
            payload,
            &store,
            &mut Default::default(),
            GAS_LIMIT,
            Vec::new(),
        )
        .await
        .expect("block");
        let block = result.payload;
        blockchain
            .add_l2_block(block.clone(), fee_config)
            .expect("add the block");
        store
            .forkchoice_update(
                vec![(number, block.hash())],
                number,
                block.hash(),
                None,
                None,
            )
            .await
            .expect("head");
        parent = block.header.clone();
        blocks.push(block);
    }
    blocks
}

/// EthrexDB keeps the states of 255 blocks in memory. A blob has room for less than that, but not
/// for much less, and the batches of a chain follow one another.
#[tokio::test]
async fn a_chain_longer_than_what_is_kept_in_memory_is_reconstructed() {
    let blocks = blocks(300).await;
    let dir = tempfile::tempdir().expect("temporary directory");
    let blobs_dir = dir.path().join("blobs");
    std::fs::create_dir(&blobs_dir).expect("directory");
    for (index, batch) in blocks.chunks(150).enumerate() {
        let fee_configs = vec![FeeConfig::default(); batch.len()];
        let (bundle, _) = generate_blobs_bundle(batch, &fee_configs, Fork::Osaka).expect("blob");
        let path = blobs_dir.join(format!("{}.blob", index + 1));
        std::fs::write(path, bundle.blobs[0]).expect("blob");
    }
    let store_path = dir.path().join("store");

    let output = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .args(["l2", "reconstruct", "-g", GENESIS, "-b"])
        .arg(&blobs_dir)
        .arg("-s")
        .arg(&store_path)
        .env_clear()
        .env("HOME", dir.path())
        .output()
        .expect("run the command");

    assert!(output.status.success(), "{output:?}");
    let last = blocks.last().expect("last block");
    let rollup_store =
        StoreRollup::new(&store_path.join("rollup_store"), EngineTypeRollup::SQL).expect("store");
    rollup_store.init().await.expect("rollup store");
    assert_eq!(
        rollup_store.get_batch_number().await.expect("batch"),
        Some(2)
    );
    let state_root = rollup_store.get_state_root_by_batch(2).await;
    assert_eq!(state_root.expect("batch"), Some(last.header.state_root));
    // Both the store and the checkpoint of the last batch end at its last block.
    for path in [store_path.clone(), store_path.join("checkpoint_batch_2")] {
        let store = Store::new_from_genesis(&path, EngineType::EthrexDbPureRust, GENESIS)
            .await
            .expect("store");
        assert_eq!(store.get_latest_block_number().expect("head"), 300);
        let hash = store.get_canonical_block_hash(300).await.expect("head");
        assert_eq!(hash, Some(last.hash()));
    }
    let checkpoint = store_path.join("checkpoint_batch_2");
    let store = Store::new_from_genesis(&checkpoint, EngineType::EthrexDbPureRust, GENESIS)
        .await
        .expect("checkpoint");
    assert!(store.has_block_state(&last.header).expect("state"));
    let mut left: Vec<_> = std::fs::read_dir(dir.path())
        .expect("directory")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["blobs", "store"],
        "the temporary directory is removed"
    );
}
