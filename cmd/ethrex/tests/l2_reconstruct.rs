//! Runs `ethrex l2 reconstruct` with the blobs of some batches.

// Without `l2-sql` the rollup store isn't on disk.
#![cfg(all(feature = "l2", feature = "l2-sql"))]

#[cfg(unix)]
mod random_kill;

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
#[cfg(unix)]
use random_kill::{Ledger, Rng};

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
    import(node, block).await;
    if publish {
        publish_block(&node.1, block).await;
    }
}

/// Imports `block`, which is durable afterwards.
#[cfg(unix)]
async fn import((chain, store, sql): &(Arc<Blockchain>, Store, StoreRollup), block: &Block) {
    let fee = FeeConfig {
        base_fee_vault: Some(Address::repeat_byte(7)),
        ..Default::default()
    };
    sql.store_fee_config_by_block(block.hash(), fee)
        .await
        .expect("durable SQL fee");
    chain.add_l2_block(block.clone(), fee).expect("execute");
    store.journal_import(block).expect("sync");
}

#[cfg(unix)]
async fn publish_block(store: &Store, block: &Block) {
    let n = block.header.number;
    store
        .forkchoice_update(vec![(n, block.hash())], n, block.hash(), Some(n), Some(n))
        .await
        .expect("publish");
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

/// Blocks on each of the two branches the randomly killed node switches between.
#[cfg(unix)]
const KILL_BLOCKS: u64 = 40;
#[cfg(unix)]
const KILL_BATCH: u64 = 5;

#[cfg(unix)]
async fn kill_branches() -> [(char, Vec<Block>); 2] {
    [
        ('A', blocks(KILL_BLOCKS).await),
        (
            'B',
            branch(KILL_BLOCKS, Bytes::from_static(b"new leader")).await,
        ),
    ]
}

/// As for an operator who asks for a journal until there is a complete one, and then no longer sets the mode.
#[cfg(unix)]
fn creates_journal(dir: &Path) -> bool {
    let journal = dir.join("ethrexdb.journal");
    let complete = std::fs::metadata(&journal).is_ok_and(|file| file.len() > 0);
    let mode = (!complete).then_some("create");
    ethrex::l2::l2_journal_mode(mode, &journal)
        .expect("journal mode")
        .expect("a journal")
}

/// The head, which the ledger must allow. Its chain must be complete and on one branch, with
/// the fee config of every block, and the sealed batches must be those of that chain.
#[cfg(unix)]
async fn assert_l2_recovered(
    (_, store, sql): &(Arc<Blockchain>, Store, StoreRollup),
    branches: &[(char, Vec<Block>); 2],
    ledger: &Ledger,
) -> random_kill::Position {
    let head = store.get_latest_block_number().expect("head");
    let canonical = |number| {
        store
            .get_canonical_block_hash_sync(number)
            .expect("canonical")
            .expect("canonical hash")
    };
    assert!(store.pending_l2_rewind().expect("intent").is_none());
    let position = if head == 0 {
        (ledger.last_attempt().map_or('A', |(branch, _)| branch), 0)
    } else {
        let hash = canonical(head);
        let (letter, blocks) = branches
            .iter()
            .find(|(_, blocks)| blocks[head as usize - 1].hash() == hash)
            .unwrap_or_else(|| panic!("head {head} {hash:#x} is on neither branch"));
        for block in &blocks[..head as usize] {
            let hash = block.hash();
            assert_eq!(canonical(block.header.number), hash);
            assert_eq!(
                sql.get_fee_config_by_block(hash)
                    .await
                    .expect("SQL")
                    .expect("fee")
                    .base_fee_vault,
                Some(Address::repeat_byte(7))
            );
        }
        let block = &blocks[head as usize - 1];
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            Some((head, hash, block.header.state_root))
        );
        (*letter, head)
    };
    let allowed = ledger.allowed();
    assert!(
        allowed.contains(&position) || (allowed.is_empty() && head == 0),
        "recovered to {position:?}, but the ledger allows {allowed:?}"
    );
    // A batch is sealed before the block after it is imported.
    let batch = sql.get_batch_number().await.expect("SQL").unwrap_or(0);
    assert!(
        batch == head / KILL_BATCH || (head % KILL_BATCH == 0 && batch + 1 == head / KILL_BATCH),
        "{batch} sealed batches at head {head}"
    );
    assert!(
        head == 0 || batch >= ledger.last_sealed(),
        "{batch} sealed batches, but {} were acknowledged",
        ledger.last_sealed()
    );
    let blocks = &branches[usize::from(position.0 == 'B')].1;
    for number in 1..=batch {
        let stored = sql
            .get_batch(number, Fork::Prague)
            .await
            .expect("SQL")
            .expect("batch");
        let last = &blocks[(number * KILL_BATCH) as usize - 1];
        assert_eq!(
            (
                stored.first_block,
                stored.last_block,
                stored.last_block_hash,
                stored.state_root
            ),
            (
                (number - 1) * KILL_BATCH + 1,
                number * KILL_BATCH,
                Some(last.hash()),
                last.header.state_root
            ),
            "batch {number}"
        );
    }
    position
}

/// Imports, seals and hands over to the other branch until it is killed or done.
#[cfg(unix)]
#[tokio::test]
#[ignore = "entry point of the randomly killed processes"]
async fn random_kill_child() {
    let Some(dir) = std::env::var_os("ETHREX_KILL_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    let stream = std::env::var("ETHREX_KILL_STREAM").expect("stream");
    let mut rng = Rng::new(random_kill::seed(), stream.parse().expect("stream"));
    let branches = kill_branches().await;
    let ledger = Ledger::new(dir.join("ledger"));
    ledger.start();
    let node = journal_node(dir, creates_journal(dir)).await;
    let (_, store, sql) = &node;
    let (mut letter, mut head) = assert_l2_recovered(&node, &branches, &ledger).await;
    ledger.booted((letter, head));
    loop {
        let blocks = &branches[usize::from(letter == 'B')].1;
        let sealed = sql.get_batch_number().await.expect("SQL").unwrap_or(0);
        if sealed < head / KILL_BATCH {
            let last = &blocks[head as usize - 1];
            sql.seal_batch(ethrex_common::types::batch::Batch {
                number: sealed + 1,
                first_block: sealed * KILL_BATCH + 1,
                last_block: head,
                last_block_hash: Some(last.hash()),
                state_root: last.header.state_root,
                ..Default::default()
            })
            .await
            .expect("seal");
            ledger.sealed(sealed + 1);
        }
        if head == KILL_BLOCKS && rng.below(2) == 0 {
            break;
        }
        if head == KILL_BLOCKS || (head > 0 && rng.below(12) == 0) {
            // As `StateUpdater` does when another sequencer takes over.
            letter = if letter == 'A' { 'B' } else { 'A' };
            head = 0;
            ledger.attempt((letter, head));
            let genesis = store.get_block_header(0).expect("read").expect("genesis");
            store.begin_l2_rewind(0, &genesis).expect("rewind");
            // Startup completes it from here on.
            ledger.ack((letter, head));
            store
                .forkchoice_update(vec![], 0, genesis.hash(), Some(0), Some(0))
                .await
                .expect("rewind history");
            sql.revert_to_batch(0).await.expect("revert SQL");
            store.complete_l2_rewind().expect("clear intent");
        } else {
            head += 1;
            ledger.attempt((letter, head));
            let block = &blocks[head as usize - 1];
            import(&node, block).await;
            ledger.ack((letter, head));
            publish_block(store, block).await;
        }
    }
    if rng.below(2) == 0 {
        store.shutdown().await.expect("shutdown");
    }
    ledger.done();
}

/// Kills an L2 node at random moments, see [`random_kill`]: during imports, batch sealing,
/// leadership changes, and the recovery from any of these.
#[cfg(unix)]
#[tokio::test]
async fn random_kills_keep_journal_history_and_sql_together() {
    let seed = random_kill::seed();
    let kills = random_kill::kills();
    let branches = kill_branches().await;
    let mut boot = std::time::Duration::from_millis(20);
    let mut stats = random_kill::Stats::default();
    while stats.kills() < kills {
        let database = stats.databases;
        stats.databases += 1;
        let mut rng = Rng::new(seed, (database << 32) + (1 << 31));
        // Left behind on a failure.
        let dir = tempfile::Builder::new()
            .prefix(&format!("ethrex-kill-l2-{seed}-{database}-"))
            .tempdir()
            .expect("directory")
            .keep();
        let ledger = Ledger::new(dir.join("ledger"));
        for round in 0u64.. {
            let killed = random_kill::run_and_kill(
                &format!(
                    "seed {seed} database {database} round {round} in {}",
                    dir.display()
                ),
                "random_kill_child",
                &[
                    ("ETHREX_KILL_DIR", dir.display().to_string()),
                    ("ETHREX_KILL_STREAM", ((database << 32) + round).to_string()),
                ],
                &ledger,
                &mut rng,
                &mut boot,
                &mut stats,
            );
            if !killed || stats.kills() >= kills {
                break;
            }
        }
        stats.full_checks += 1;
        let node = journal_node(&dir, creates_journal(&dir)).await;
        let (letter, head) = assert_l2_recovered(&node, &branches, &ledger).await;
        let store = &node.1;
        if head > 0 {
            let block = &branches[usize::from(letter == 'B')].1[head as usize - 1];
            store
                .checkpoint_inline_merkle_v2_through(block.hash())
                .expect("checkpoint");
            assert_eq!(
                store.verify_inline_merkle_v2().expect("recompute the root"),
                Some(block.header.state_root),
                "seed {seed} database {database}: durable state"
            );
        }
        store.shutdown().await.expect("shutdown");
        drop(node);
        std::fs::remove_dir_all(&dir).expect("remove");
    }
    eprintln!("random kills: seed {seed}: {stats:?}");
}
