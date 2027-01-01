//! Runs `ethrex l2 revert-batch` on a node with some batches and blocks.

// Without `l2-sql` the rollup store isn't on disk.
#![cfg(all(feature = "l2", feature = "l2-sql"))]

use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
};

use clap::Parser as _;
use ethrex::{initializers::init_store, l2::command::L2Command};
use ethrex_common::{
    H256,
    types::{Block, BlockHeader, batch::Batch},
};
use ethrex_config::networks::Network;
use ethrex_rlp::{decode::RLPDecode as _, encode::RLPEncode as _};
use ethrex_storage::{
    Store,
    api::{
        StorageBackend as _,
        tables::{CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS},
    },
    backend::pure_rust_history::HistorySnapshot,
    failpoint::{self, CrashPoint, Trigger},
    utils::ChainDataIndex,
};
use ethrex_storage_rollup::{EngineTypeRollup, SQLStore, StoreRollup};

const CONTRACT: &str = "0x1111111111111111111111111111111111111111";
const PRIVATE_KEY: &str = "0x0101010101010101010101010101010101010101010101010101010101010101";
/// The one of [`PRIVATE_KEY`].
const PUBLIC_KEY: &str = "0x031b84c5567b126440995d3ed5aaba0565d71e1834604819ff9c17f5e9d5dd078f";
const GENESIS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/genesis/l2.json"
);

/// An L1 node, and a remote signer, that closes every connection. It stops when it is dropped.
struct L1 {
    address: SocketAddr,
    connections: Arc<AtomicUsize>,
    is_stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl L1 {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = listener.local_addr().expect("address");
        let connections = Arc::new(AtomicUsize::new(0));
        let is_stopped = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let (connections, is_stopped) = (connections.clone(), is_stopped.clone());
            move || {
                for _connection in listener.incoming() {
                    if is_stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    connections.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        Self {
            address,
            connections,
            is_stopped,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// How many connections there have been since the last time.
    fn take_connections(&self) -> usize {
        self.connections.swap(0, Ordering::SeqCst)
    }
}

impl Drop for L1 {
    fn drop(&mut self) {
        self.is_stopped.store(true, Ordering::SeqCst);
        // The thread waits for a connection.
        if TcpStream::connect(self.address).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

#[test]
fn the_l1_node_does_not_outlive_its_test() {
    let l1 = L1::start();
    let address = l1.address;
    drop(TcpStream::connect(address).expect("it is listening"));
    drop(l1);
    assert!(TcpStream::connect(address).is_err());
}

/// Creates the rollup store of a node with batches 1 to 3, of a block each.
async fn create_batches(datadir: &Path) {
    seal_batches(datadir, |_| Some(H256::zero())).await;
}

/// The same, for a node with these blocks.
async fn create_batches_of(datadir: &Path, blocks: &[H256]) {
    seal_batches(datadir, |number| Some(blocks[number as usize])).await;
}

async fn seal_batches(datadir: &Path, last_block_hash: impl Fn(u64) -> Option<H256>) {
    let rollup_store = open(datadir).await;
    for number in 1..=3 {
        let batch = Batch {
            number,
            first_block: number,
            last_block: number,
            last_block_hash: last_block_hash(number),
            ..Default::default()
        };
        rollup_store.seal_batch(batch).await.expect("batch");
    }
}

fn rollup_store_path(datadir: &Path) -> PathBuf {
    datadir.join("rollup_store")
}

async fn open(datadir: &Path) -> StoreRollup {
    let path = rollup_store_path(datadir);
    let rollup_store = StoreRollup::new(&path, EngineTypeRollup::SQL).expect("rollup store");
    rollup_store.init().await.expect("rollup store");
    rollup_store
}

async fn last_batch(datadir: &Path) -> Option<u64> {
    open(datadir).await.get_batch_number().await.expect("batch")
}

/// Runs a statement in the rollup store.
async fn change_rollup_store(datadir: &Path, statement: &str) {
    let database = SQLStore::new(rollup_store_path(datadir)).expect("rollup store");
    let mut rows = database.query(statement, ()).await.expect(statement);
    assert!(rows.next().await.expect(statement).is_none());
}

async fn open_blockchain(datadir: &Path) -> Store {
    let network = Network::GenesisPath(GENESIS.into());
    let genesis = network.get_genesis().expect("genesis");
    init_store(datadir, genesis).await.expect("store")
}

/// Creates the blockchain store of a node with blocks 1 to 4 after the genesis one, and returns the
/// hashes of all of them.
async fn create_blocks(datadir: &Path, durable: usize) -> Vec<H256> {
    let store = open_blockchain(datadir).await;
    let mut parent_hash = store
        .get_block_header(0)
        .expect("genesis")
        .expect("genesis")
        .hash();
    let state_root = store.inline_merkle_v2_head_root().unwrap();
    let mut hashes = vec![parent_hash];
    let mut canonical = Vec::new();
    for number in 1..=4 {
        let header = BlockHeader {
            number,
            parent_hash,
            state_root,
            ..Default::default()
        };
        let block = Block::new(header, Default::default());
        store
            .commit_flat_v2_block(
                number - 1,
                parent_hash,
                state_root,
                number,
                block.hash(),
                None,
                &[],
            )
            .unwrap();
        parent_hash = block.hash();
        hashes.push(parent_hash);
        canonical.push((number, parent_hash));
        store.add_block(block).await.expect("block");
    }
    store
        .forkchoice_update(canonical, 4, parent_hash, None, None)
        .await
        .expect("head");
    store
        .checkpoint_inline_merkle_v2_through(hashes[durable])
        .unwrap();
    store.shutdown().await.unwrap();
    hashes
}

/// Which of these blocks have anything stored, canonical or not.
async fn stored_blocks(datadir: &Path, blocks: &[H256]) -> Vec<H256> {
    let store = open_blockchain(datadir).await;
    let mut stored = Vec::new();
    for hash in blocks {
        let header = store.get_block_header_by_hash(*hash).expect("header");
        let body = store.get_block_body_by_hash(*hash).await.expect("body");
        let number = store.get_block_number(*hash).await.expect("number");
        assert_eq!(header.is_some(), body.is_some());
        assert_eq!(header.is_some(), number.is_some());
        if header.is_some() {
            stored.push(*hash);
        }
    }
    stored
}

/// The number of the head in the database, and whether its header is there. The node isn't started:
/// it would look for another head if this one is missing.
fn head_on_disk(datadir: &Path) -> (u64, bool) {
    let database = HistorySnapshot::open(datadir).expect("database");
    let view = database.begin_read().expect("database");
    let head = ChainDataIndex::LatestBlockNumber as u8;
    let number = view.get(CHAIN_DATA, &head.encode_to_vec()).expect("head");
    let number = number.expect("head").try_into().expect("8 bytes");
    let number = u64::from_le_bytes(number);
    let hash = view
        .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())
        .expect("hash");
    let has_header = hash.is_some_and(|hash| {
        let hash = H256::decode(&hash).expect("hash");
        let header = view.get(HEADERS, &hash.encode_to_vec()).expect("header");
        header.is_some()
    });
    (number, has_header)
}

/// The number of the head, and the hashes of the first canonical blocks that are stored with their
/// headers.
async fn chain(datadir: &Path) -> (u64, Vec<H256>) {
    let store = open_blockchain(datadir).await;
    let mut hashes = Vec::new();
    while let Some(header) = store
        .get_block_header(hashes.len() as u64)
        .expect("block header")
    {
        hashes.push(header.hash());
    }
    (store.get_latest_block_number().expect("head"), hashes)
}

fn revert_batch(datadir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .args(["l2", "revert-batch", "--datadir"])
        .arg(datadir)
        .args(args)
        .env_clear()
        .env("HOME", datadir)
        .envs(env.iter().copied())
        .output()
        .expect("run the command")
}

/// Whether the command failed and printed this, without panicking.
fn failed_with(output: &Output, message: &str) -> bool {
    let printed = String::from_utf8_lossy(&output.stderr);
    !output.status.success() && printed.contains(message) && !printed.contains("panicked")
}

/// On L1 the batch that the command is given is removed too, and it can be committed already.
#[tokio::test]
async fn nothing_is_sent_to_l1_with_local_only() {
    let l1 = L1::start();
    let url = l1.url();
    let keys = [
        ("RPC_URL", url.as_str()),
        ("OWNER_PRIVATE_KEY", PRIVATE_KEY),
        ("SEQUENCER_PRIVATE_KEY", PRIVATE_KEY),
    ];
    let remote_signers = [
        ("RPC_URL", url.as_str()),
        ("OWNER_REMOTE_SIGNER_URL", &url),
        ("ETHREX_REMOTE_SIGNER_PUBLIC_KEY", PUBLIC_KEY),
        ("SEQUENCER_REMOTE_SIGNER_URL", &url),
        ("SEQUENCER_REMOTE_SIGNER_PUBLIC_KEY", PUBLIC_KEY),
    ];
    let options = [
        "--rpc-url",
        &url,
        "--sequencer-private-key",
        PRIVATE_KEY,
        "1",
        CONTRACT,
    ];
    for (args, env) in [
        (&["1"][..], &keys[..]),
        (&["1", CONTRACT], &keys),
        (&["1"], &remote_signers),
        (&options, &[]),
    ] {
        let dir = tempfile::tempdir().expect("temporary directory");
        create_batches(dir.path()).await;

        // The signers are used without the option, so they are the ones that it has to ignore.
        if args.contains(&CONTRACT) {
            let output = revert_batch(dir.path(), args, env);
            assert!(!output.status.success(), "{output:?}");
            assert_ne!(l1.take_connections(), 0, "{output:?}");
            assert_eq!(last_batch(dir.path()).await, Some(3), "{output:?}");
        }

        let output = revert_batch(dir.path(), &[&["--local-only"], args].concat(), env);

        assert!(output.status.success(), "{output:?}");
        assert_eq!(l1.take_connections(), 0, "{output:?}");
        assert_eq!(last_batch(dir.path()).await, Some(1), "{output:?}");
    }
}

/// Its batches stay, also in a directory called `memory`, where only the chain is not on disk.
#[tokio::test]
async fn a_newer_database_is_refused_and_keeps_its_batches() {
    let base = tempfile::tempdir().expect("temporary directory");
    let version = ethrex_storage::ETHREXDB_STORE_SCHEMA_VERSION + 1;
    let newer = format!("{{\"schema_version\":{version}}}");
    for name in ["l2", "memory"] {
        let dir = base.path().join(name);
        std::fs::create_dir(&dir).expect("directory");
        create_batches(&dir).await;
        std::fs::write(dir.join("metadata.json"), &newer).expect("write");
        for args in [
            &["--local-only", "1"][..],
            &[&DELETE_BLOCKS[..], &["1"]].concat(),
        ] {
            let output = revert_batch(&dir, args, &[]);
            assert!(failed_with(&output, "newer ethrex"), "{name}: {output:?}");
            assert_eq!(last_batch(&dir).await, Some(3), "{name}: {output:?}");
        }
        let kept = std::fs::read_to_string(dir.join("metadata.json")).expect("read");
        assert_eq!(kept, newer);
    }
}

#[tokio::test]
async fn the_options_that_need_l1_are_not_ignored() {
    let dir = tempfile::tempdir().expect("temporary directory");
    create_batches(dir.path()).await;
    let pause = [
        "--local-only",
        "--pause",
        "--owner-private-key",
        PRIVATE_KEY,
    ];
    for args in [&["1"][..], &[&pause[..], &["1", CONTRACT]].concat()] {
        let output = revert_batch(dir.path(), args, &[]);

        assert!(!output.status.success(), "{output:?}");
        assert_eq!(last_batch(dir.path()).await, Some(3), "{output:?}");
    }
}

const DELETE_BLOCKS: [&str; 4] = ["--local-only", "--delete-blocks", "--network", GENESIS];

#[tokio::test]
async fn the_blocks_after_the_batch_are_deleted() {
    // The last block of batch 0, which has no hash, is the genesis one.
    for last_kept in [0, 2, 3] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let blocks = create_blocks(dir.path(), last_kept as usize).await;
        create_batches_of(dir.path(), &blocks).await;
        assert_eq!(chain(dir.path()).await, (4, blocks.clone()));

        let batch = last_kept.to_string();
        let output = revert_batch(dir.path(), &[&DELETE_BLOCKS[..], &[&batch]].concat(), &[]);

        assert!(output.status.success(), "{output:?}");
        assert_eq!(last_batch(dir.path()).await, Some(last_kept));
        let kept = blocks[..=last_kept as usize].to_vec();
        assert_eq!(chain(dir.path()).await, (last_kept, kept.clone()));
        assert_eq!(stored_blocks(dir.path(), &blocks).await, kept);
    }
}

/// A sequencer writes a block to its journal before the block is in the chain. After a crash in
/// between, the next start would bring back a block that was meant to be deleted.
#[tokio::test]
async fn nothing_is_deleted_if_only_the_journal_has_a_later_block() {
    for journaled in [false, true] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let store = open_blockchain(dir.path()).await;
        let genesis = store.get_block_header(0).expect("genesis");
        let mut parent_hash = genesis.expect("genesis").hash();
        let state_root = store.inline_merkle_v2_head_root().expect("root");
        let mut blocks = vec![parent_hash];
        for number in 1..=4 {
            let header = BlockHeader {
                number,
                parent_hash,
                state_root,
                ..Default::default()
            };
            let block = Block::new(header, Default::default());
            if number == 4 {
                let journal = dir.path().join("ethrexdb.journal");
                store.attach_l2_journal(&journal, true).expect("journal");
                if !journaled {
                    break;
                }
            }
            store
                .commit_flat_v2_block(
                    number - 1,
                    parent_hash,
                    state_root,
                    number,
                    block.hash(),
                    None,
                    &[],
                )
                .expect("state");
            if number == 4 {
                store
                    .append_l2_journal(&block.header, &block.encode_to_vec())
                    .expect("journal");
                break;
            }
            parent_hash = block.hash();
            blocks.push(parent_hash);
            store.add_block(block).await.expect("block");
            store
                .forkchoice_update(vec![(number, parent_hash)], number, parent_hash, None, None)
                .await
                .expect("head");
        }
        store.shutdown().await.expect("shutdown");
        drop(store);
        create_batches_of(dir.path(), &blocks).await;

        let output = revert_batch(dir.path(), &[&DELETE_BLOCKS[..], &["3"]].concat(), &[]);

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), !journaled, "{output:?}");
        assert_eq!(
            stderr.contains("journal is present"),
            journaled,
            "{output:?}"
        );
        assert_eq!(last_batch(dir.path()).await, Some(3));
        assert_eq!(chain(dir.path()).await, (3, blocks));
    }
}

/// With the blocks of another chain, the ones after the batch aren't the ones that go on from it.
#[tokio::test]
async fn nothing_is_deleted_if_the_last_block_of_the_batch_is_another_one() {
    let l1 = L1::start();
    let url = l1.url();
    let keys = [
        ("RPC_URL", url.as_str()),
        ("SEQUENCER_PRIVATE_KEY", PRIVATE_KEY),
    ];
    for (last_block_hash, message) in [
        (
            Some(H256::repeat_byte(7)),
            "and the batch was sealed with 0x0707",
        ),
        // Of a peer or of an old release.
        (None, "There is no record of the hash of block 2"),
    ] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let blocks = create_blocks(dir.path(), 2).await;
        seal_batches(dir.path(), |number| match number {
            2 => last_block_hash,
            _ => Some(blocks[number as usize]),
        })
        .await;
        for (args, env) in [
            ([&DELETE_BLOCKS[..], &["2"]].concat(), &[][..]),
            // Not even on L1.
            ([&DELETE_BLOCKS[1..], &["2", CONTRACT]].concat(), &keys),
        ] {
            let output = revert_batch(dir.path(), &args, env);

            assert!(failed_with(&output, message), "{args:?}: {output:?}");
            assert_eq!(l1.take_connections(), 0, "{args:?}");
            assert_eq!(last_batch(dir.path()).await, Some(3), "{args:?}");
            assert_eq!(chain(dir.path()).await, (4, blocks.clone()), "{args:?}");
        }

        let output = revert_batch(dir.path(), &["--local-only", "2"], &[]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(last_batch(dir.path()).await, Some(2));
        assert_eq!(chain(dir.path()).await, (4, blocks));
    }
}

const INTERRUPTED_AT: &str = "ETHREX_REVERT_BATCH_INTERRUPTED_AT";
const INTERRUPTED_DATADIR: &str = "ETHREX_REVERT_BATCH_DATADIR";

/// Reverts to batch 2 in a process that crashes at a point. Does nothing unless it is run by
/// [`interrupt`].
#[tokio::test]
#[ignore = "run by the tests of interrupted commands"]
async fn interrupted_command() {
    let Ok(point) = std::env::var(INTERRUPTED_AT) else {
        return;
    };
    let datadir = std::env::var(INTERRUPTED_DATADIR).expect("datadir");
    let command = [
        &["l2", "revert-batch", "--datadir", &datadir][..],
        &DELETE_BLOCKS,
        &["2"],
    ];
    let command = L2Command::try_parse_from(command.concat()).expect("command");
    let point = CrashPoint::from_name(&point).expect("point");
    failpoint::arm(point, Trigger::AtBlock(2), None);
    command.run(None).await.expect("command");
}

fn interrupt(datadir: &Path, point: CrashPoint) {
    let output = Command::new(std::env::current_exe().expect("this test"))
        .args(["interrupted_command", "--exact", "--ignored", "--nocapture"])
        .env(INTERRUPTED_AT, point.name())
        .env(INTERRUPTED_DATADIR, datadir)
        // As the main thread of the node has. In debug builds the command needs more than the 2 MiB
        // that a test gets.
        .env("RUST_MIN_STACK", (8 << 20).to_string())
        .output()
        .expect("run the command");
    // The one of `abort`, which a stack overflow ends with too.
    assert_eq!(output.status.signal(), Some(6), "{output:?}");
    let crash = format!("failpoint: crashing at point={} ", point.name());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&crash), "{output:?}");
}

/// The head has to be a block that is there whenever the command stops, and the next one has to
/// delete what is left.
#[tokio::test]
async fn an_interrupted_command_can_be_run_again() {
    let states = [
        "before the head is changed",
        "before any block is deleted",
        "with some blocks deleted",
        "with some blocks deleted from the first one on, as old releases did",
        "with every block deleted",
    ];
    for state in states {
        let dir = tempfile::tempdir().expect("temporary directory");
        let blocks = create_blocks(dir.path(), 2).await;
        create_batches_of(dir.path(), &blocks).await;
        let (head, left) = match state {
            "before the head is changed" => {
                interrupt(dir.path(), CrashPoint::ForkchoiceBeforeWrite);
                (4, 5)
            }
            "before any block is deleted" => {
                interrupt(dir.path(), CrashPoint::ForkchoiceAfterWrite);
                (2, 5)
            }
            "with some blocks deleted" => {
                interrupt(dir.path(), CrashPoint::ForkchoiceAfterWrite);
                let store = open_blockchain(dir.path()).await;
                store.remove_blocks_after(3).await.expect("remove a block");
                (2, 4)
            }
            "with every block deleted" => {
                interrupt(dir.path(), CrashPoint::ForkchoiceAfterWrite);
                let store = open_blockchain(dir.path()).await;
                store.remove_blocks_after(2).await.expect("remove blocks");
                (2, 3)
            }
            _ => {
                let store = open_blockchain(dir.path()).await;
                store.remove_block(3).await.expect("remove a block");
                (4, 4)
            }
        };
        assert_eq!(head_on_disk(dir.path()), (head, true), "{state}");
        let stored = stored_blocks(dir.path(), &blocks).await;
        assert_eq!(stored.len(), left, "{state}");

        let output = revert_batch(dir.path(), &[&DELETE_BLOCKS[..], &["2"]].concat(), &[]);

        assert!(output.status.success(), "{state}: {output:?}");
        assert_eq!(last_batch(dir.path()).await, Some(2), "{state}");
        assert_eq!(head_on_disk(dir.path()), (2, true), "{state}");
        let kept = blocks[..3].to_vec();
        assert_eq!(chain(dir.path()).await, (2, kept.clone()), "{state}");
        assert_eq!(stored_blocks(dir.path(), &blocks).await, kept, "{state}");
    }
}

/// Which blocks come after a batch that isn't there can't be known. They aren't all of them.
#[tokio::test]
async fn nothing_is_deleted_if_the_batch_is_not_in_the_store() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let blocks = create_blocks(dir.path(), 2).await;
    create_batches_of(dir.path(), &blocks).await;
    let before = chain(dir.path()).await;
    let l1 = L1::start();
    let url = l1.url();
    let keys = [
        ("RPC_URL", url.as_str()),
        ("SEQUENCER_PRIVATE_KEY", PRIVATE_KEY),
    ];

    let too_large = u64::MAX.to_string();
    for batch in ["4", "100", &too_large] {
        for (args, env) in [
            ([&DELETE_BLOCKS[..], &[batch]].concat(), &[][..]),
            (vec!["--local-only", batch], &[]),
            // Not even on L1.
            ([&DELETE_BLOCKS[1..], &[batch, CONTRACT]].concat(), &keys),
        ] {
            let output = revert_batch(dir.path(), &args, env);

            assert!(failed_with(&output, ""), "{args:?}: {output:?}");
            if batch != too_large {
                let message = format!("Batch {batch} isn't in the rollup store");
                assert!(failed_with(&output, &message), "{args:?}: {output:?}");
            }
            assert_eq!(l1.take_connections(), 0, "{args:?}");
            assert_eq!(last_batch(dir.path()).await, Some(3), "{args:?}");
            assert_eq!(chain(dir.path()).await, before, "{args:?}");
        }
    }
}

/// A batch can have lost its blocks, and its last block can be one that this node doesn't have.
#[tokio::test]
async fn nothing_is_deleted_if_the_last_block_of_the_batch_is_not_known() {
    for (statement, message) in [
        (
            "DELETE FROM blocks WHERE batch = 2",
            "Batch 2 isn't in the rollup store with its blocks",
        ),
        (
            "DELETE FROM state_roots WHERE batch = 2",
            "Batch 2 isn't in the rollup store with its blocks",
        ),
        (
            "INSERT INTO blocks VALUES (9, 2)",
            "Block 9, the last one of the batch, isn't in the blockchain store",
        ),
    ] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let blocks = create_blocks(dir.path(), 2).await;
        create_batches_of(dir.path(), &blocks).await;
        let before = chain(dir.path()).await;
        change_rollup_store(dir.path(), statement).await;

        let output = revert_batch(dir.path(), &[&DELETE_BLOCKS[..], &["2"]].concat(), &[]);

        assert!(failed_with(&output, message), "{statement}: {output:?}");
        assert_eq!(last_batch(dir.path()).await, Some(3), "{statement}");
        assert_eq!(chain(dir.path()).await, before, "{statement}");
    }
}

#[tokio::test]
async fn a_rollup_store_without_a_complete_first_batch_is_an_error() {
    let dir = tempfile::tempdir().expect("temporary directory");
    create_batches(dir.path()).await;
    let statement = "DELETE FROM privileged_transactions WHERE batch = 0";
    change_rollup_store(dir.path(), statement).await;

    let output = revert_batch(dir.path(), &["--local-only", "1"], &[]);

    assert!(failed_with(&output, "no complete batch 0"), "{output:?}");
    let path = rollup_store_path(dir.path());
    let rollup_store = StoreRollup::new(&path, EngineTypeRollup::SQL).expect("rollup store");
    let last_batch = rollup_store.get_batch_number().await;
    assert_eq!(last_batch.expect("batch"), Some(3));
}

#[tokio::test]
async fn operator_revert_cannot_overtake_an_interrupted_handover() {
    let dir = tempfile::tempdir().expect("directory");
    let blocks = create_blocks(dir.path(), 2).await;
    create_batches_of(dir.path(), &blocks).await;
    let store = open_blockchain(dir.path()).await;
    let target = store.get_block_header(2).expect("read").expect("target");
    store.begin_l2_rewind(2, &target).expect("persist intent");
    store.shutdown().await.expect("shutdown");
    drop(store);
    for args in [
        vec!["--local-only", "1"],
        [&DELETE_BLOCKS[..], &["1"]].concat(),
    ] {
        let output = revert_batch(dir.path(), &args, &[]);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("unfinished L2 rewind"),
            "{output:?}"
        );
        assert_eq!(last_batch(dir.path()).await, Some(3));
    }
}
