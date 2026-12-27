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
    branch(count, Bytes::new()).await
}

async fn branch(count: u64, extra: Bytes) -> Vec<Block> {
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
        let payload = create_payload(&args, &store, extra.clone()).expect("payload");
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

#[cfg(unix)]
async fn journal_node(dir: &Path, create: bool) -> (Arc<Blockchain>, Store, StoreRollup) {
    let store = Store::new_from_genesis(dir, EngineType::EthrexDbPureRust, GENESIS)
        .await
        .expect("open chain");
    let sql = StoreRollup::new(&dir.join("rollup_store"), EngineTypeRollup::SQL).expect("open SQL");
    sql.init().await.expect("initialize SQL");
    let chain = Arc::new(Blockchain::new(
        store.clone(),
        BlockchainOptions {
            r#type: BlockchainType::L2(L2Config::default()),
            ..Default::default()
        },
    ));
    ethrex::l2::recover_l2_chain(
        &store,
        &sql,
        &chain,
        &dir.join("ethrexdb.journal"),
        Some(create),
    )
    .await
    .expect("recover journal and SQL");
    (chain, store, sql)
}

#[cfg(unix)]
async fn publish_import(
    node: &(Arc<Blockchain>, Store, StoreRollup),
    block: &Block,
    publish: bool,
) {
    let (chain, store, sql) = node;
    let fee = FeeConfig {
        base_fee_vault: Some(Address::repeat_byte(7)),
        ..Default::default()
    };
    sql.store_fee_config_by_block(block.hash(), fee)
        .await
        .expect("durable SQL fee");
    chain.add_l2_block(block.clone(), fee).expect("execute");
    store.journal_import(block).expect("sync");
    if publish {
        let n = block.header.number;
        store
            .forkchoice_update(vec![(n, block.hash())], n, block.hash(), Some(n), Some(n))
            .await
            .expect("publish");
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "child killed during SQL-backed publication or leadership change"]
async fn journal_boundary_child() {
    let Some(dir) = std::env::var_os("ETHREX_TEST_L2_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    let boundary = std::env::var("ETHREX_TEST_L2_BOUNDARY").expect("boundary");
    let fixture = blocks(2).await;
    let node = journal_node(dir, true).await;
    let store = &node.1;
    let sql = &node.2;
    let first = fixture.first().expect("block");
    publish_import(&node, first, boundary != "sync").await;
    if boundary != "sync" {
        sql.seal_batch(ethrex_common::types::batch::Batch {
            number: 1,
            first_block: 1,
            last_block: 1,
            last_block_hash: Some(first.hash()),
            state_root: first.header.state_root,
            ..Default::default()
        })
        .await
        .expect("seal");
        if boundary == "unsealed" {
            publish_import(&node, fixture.last().expect("child"), true).await;
            store
                .begin_l2_rewind(1, &first.header)
                .expect("rewind above durable head");
        } else {
            store
                .begin_l2_rewind(
                    0,
                    &store.get_block_header(0).expect("read").expect("genesis"),
                )
                .expect("journal rollback");
        }
        if matches!(boundary.as_str(), "history" | "sql") {
            store
                .forkchoice_update(vec![], 0, first.header.parent_hash, Some(0), Some(0))
                .await
                .expect("rewind history");
        }
        if boundary == "sql" {
            sql.revert_to_batch(0)
                .await
                .expect("revert SQL before intent clear");
        }
    }
    std::fs::write(dir.join("observed"), boundary).expect("boundary reached");
    std::process::abort();
}

#[cfg(unix)]
#[tokio::test]
async fn journal_recovers_sql_fees_and_never_resurrects_an_abandoned_suffix() {
    use std::os::unix::process::ExitStatusExt;
    let fixture = blocks(2).await;
    let first = fixture.first().expect("first");
    for boundary in ["sync", "journal", "history", "sql", "unsealed"] {
        let tmp = tempfile::tempdir().expect("directory");
        let dir = tmp.path();
        let output = Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--ignored",
                "--exact",
                "journal_boundary_child",
                "--nocapture",
            ])
            .env("ETHREX_TEST_L2_DIR", dir)
            .env("ETHREX_TEST_L2_BOUNDARY", boundary)
            .output()
            .expect("run child");
        assert_eq!(output.status.signal(), Some(6), "{output:?}");
        assert_eq!(
            std::fs::read_to_string(dir.join("observed")).expect("boundary"),
            boundary
        );
        let competing = branch(2, Bytes::from_static(b"new leader")).await;
        let keep_first = matches!(boundary, "sync" | "unsealed");
        let canonical = if keep_first { &fixture } else { &competing };
        let replacement = canonical.first().expect("new block");
        assert_ne!(first.hash(), competing.first().expect("competitor").hash());
        for round in 0..2 {
            let node = journal_node(dir, false).await;
            let (_, store, sql) = &node;
            assert!(store.pending_l2_rewind().expect("intent").is_none());
            assert_eq!(
                sql.get_batch_number().await.expect("SQL"),
                Some(u64::from(boundary == "unsealed"))
            );
            if !keep_first && round == 0 {
                assert_eq!(store.get_latest_block_number().expect("rewound"), 0);
                publish_import(&node, replacement, true).await;
            }
            let hash = replacement.hash();
            assert_eq!(
                store.get_canonical_block_hash_sync(1).expect("canonical"),
                Some(hash)
            );
            assert_eq!(
                store.inline_merkle_v2_head_block(),
                Some((1, hash, replacement.header.state_root))
            );
            assert_eq!(
                sql.get_fee_config_by_block(hash)
                    .await
                    .expect("SQL")
                    .expect("fee")
                    .base_fee_vault,
                Some(Address::repeat_byte(7))
            );
            assert!(
                store
                    .get_receipts_for_block(&hash)
                    .await
                    .expect("receipts")
                    .is_empty()
            );
            if round == 1 {
                publish_import(&node, canonical.last().expect("child"), true).await;
                assert_eq!(store.get_latest_block_number().expect("extended"), 2);
            }
            store.shutdown().await.expect("shutdown");
        }
    }
}
