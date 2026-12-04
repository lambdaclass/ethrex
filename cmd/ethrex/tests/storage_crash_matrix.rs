//! Crash-point matrix for the storage write path, in the spirit of geth's
//! `core/blockchain_repair_test.go`.
//!
//! Each row runs a workload (a chain shape) in a child process on a RocksDB datadir,
//! with one [`CrashPoint`] armed: when the storage write path reaches it, the child
//! aborts on the spot, leaving what a `SIGKILL` there would leave. The test then
//! reopens the datadir the way the node boots and asserts that
//!
//! - (a) the offline integrity checker finds the database consistent;
//! - (b) startup recovery reaches the expected head, on the expected chain, and the
//!   state at that head, rebuilt from its leaves, has the root its header commits to,
//!   which is the root a run without a crash reaches;
//! - (c) the next blocks import on top, and the database is consistent again after a
//!   clean shutdown and reopen.
//!
//! The chain shapes are a short chain whose state never reaches disk, a long chain
//! whose state on disk trails the head by `DB_COMMIT_THRESHOLD` (128) blocks, a deep
//! reorg in flight, and a full-sync batch. Some rows crash a second time while the
//! node recovers.
//!
//! Run one row by name with `CRASH_MATRIX_ONLY=<row>`.

#![cfg(feature = "rocksdb")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    collections::HashMap,
    fs::File,
    io::Write as _,
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use bytes::Bytes;
use ethrex::{
    decode::chain_file,
    initializers::{init_blockchain, init_store, regenerate_head_state},
};
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    fork_choice::apply_fork_choice_with_deep_reorg,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256,
    types::{
        Block, BlockHeader, BlockNumber, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
        Withdrawal,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode as _;
use ethrex_storage::{
    EngineType, Store,
    failpoint::{self, CrashPoint},
    integrity::IntegrityOptions,
};
use ethrex_trie::{EMPTY_TRIE_HASH, Trie};
use tokio_util::sync::CancellationToken;

/// Blocks on the main chain `A`.
const MAIN_LEN: BlockNumber = 310;
/// The block the side chain `B` forks from. It is below the state on disk once `A`
/// is 140 blocks long, so a reorg onto `B` is a deep one.
const PIVOT: BlockNumber = 5;
/// Blocks on `B`, above the pivot.
const SIDE_LEN: BlockNumber = 150;
/// How far behind the head the safe and the finalized blocks are, when the shape
/// finalizes. Two and three epochs, as on mainnet.
const SAFE_LAG: BlockNumber = 64;
const FINALIZED_LAG: BlockNumber = 96;
/// Blocks imported after recovery.
const NEXT_BLOCKS: BlockNumber = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Branch {
    /// The main chain.
    A,
    /// The side chain: `A` up to [`PIVOT`], then its own blocks.
    B,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// `newPayload` then `forkchoiceUpdated` for each block, as the engine API drives a
    /// synced node. `wait` waits for the persist worker after each payload, which fixes
    /// the order of the block-data flush and the forkchoice write; without it they race,
    /// as they do in production. `finalize` moves safe and finalized along.
    Live {
        branch: Branch,
        from: BlockNumber,
        to: BlockNumber,
        wait: bool,
        finalize: bool,
    },
    /// One full-sync batch: `add_blocks_in_batch`, then the forkchoice update full sync
    /// makes when the batch ends.
    Batch { from: BlockNumber, to: BlockNumber },
    /// Store the side chain's blocks without executing them, as payloads received
    /// while their parent state is unknown.
    StoreSideChain,
    /// `forkchoiceUpdated` to the side chain's block `to`, which is a deep reorg.
    DeepReorg { to: BlockNumber },
}

const fn live(branch: Branch, from: BlockNumber, to: BlockNumber, finalize: bool) -> Step {
    Step::Live {
        branch,
        from,
        to,
        wait: true,
        finalize,
    }
}

const fn live_racing(branch: Branch, from: BlockNumber, to: BlockNumber) -> Step {
    Step::Live {
        branch,
        from,
        to,
        wait: false,
        finalize: true,
    }
}

/// The chain shapes. `setup` runs before the crash point is armed, `workload` after.
struct Shape {
    setup: &'static [Step],
    workload: &'static [Step],
    /// Whether the shape moves finality along, for the blocks imported after recovery.
    finalize: bool,
}

/// Eight blocks: the state on disk stays at genesis, every block is replayed.
const SHORT: Shape = Shape {
    setup: &[],
    workload: &[live(Branch::A, 1, 8, true)],
    finalize: true,
};

/// 200 blocks, then ten more: the state on disk trails the head by 128 blocks, and
/// every block commits one layer.
const LONG: Shape = Shape {
    setup: &[live(Branch::A, 1, 200, true)],
    workload: &[live(Branch::A, 201, 210, true)],
    finalize: true,
};

/// `A` is canonical up to 140, with its state on disk at block 12; a forkchoice update
/// moves to `B`'s block 15, forking at block 5 below the state on disk, then `B` goes on.
const REORG_SHORT: Shape = Shape {
    setup: &[live(Branch::A, 1, 140, false), Step::StoreSideChain],
    workload: &[Step::DeepReorg { to: 15 }, live(Branch::B, 16, 20, false)],
    finalize: false,
};

/// As [`REORG_SHORT`], but onto `B`'s block 140, far enough above the pivot that the
/// forkchoice update commits `B`'s first layer, the reconciliation commit that folds the
/// reorg overlay into disk.
const REORG_LONG: Shape = Shape {
    setup: &[live(Branch::A, 1, 140, false), Step::StoreSideChain],
    workload: &[
        Step::DeepReorg { to: 140 },
        live(Branch::B, 141, 145, false),
    ],
    finalize: false,
};

/// A full-sync batch of 300 blocks: layers commit by depth while the canonical head
/// stays at genesis until the batch ends.
const FULL_SYNC: Shape = Shape {
    setup: &[],
    workload: &[Step::Batch { from: 1, to: 300 }],
    finalize: true,
};

/// After this many blocks the forkchoice update cannot land before the block-data
/// flush, for the rows that stall the flush.
const SHORT_STALLED: Shape = Shape {
    setup: &[live(Branch::A, 1, 3, true)],
    workload: &[live_racing(Branch::A, 4, 8)],
    finalize: true,
};

const LONG_STALLED: Shape = Shape {
    setup: &[live(Branch::A, 1, 200, true)],
    workload: &[live_racing(Branch::A, 201, 210)],
    finalize: true,
};

/// One row of the matrix.
struct Case {
    name: &'static str,
    shape: &'static Shape,
    /// Abort at the `nth` time the write path reaches this point after `setup`.
    crash: (CrashPoint, u32),
    /// Block every thread that reaches this point, so later writes overtake it.
    stall: Option<CrashPoint>,
    /// Arm before the first boot instead of after `setup`.
    at_first_boot: bool,
    /// Crash again, at the `nth` time this point is reached while the node boots on
    /// the crashed datadir.
    recovery_crash: Option<(CrashPoint, u32)>,
    /// The head startup recovery must reach.
    head: (Branch, BlockNumber),
    /// How many blocks below `head` recovery may also stop, for rows whose crash
    /// races the persist worker the way it does in production.
    head_slack: BlockNumber,
    /// A known recovery bug: the row runs only with `--ignored`.
    known_bug: Option<&'static str>,
}

const fn case(
    name: &'static str,
    shape: &'static Shape,
    crash: CrashPoint,
    nth: u32,
    head: (Branch, BlockNumber),
) -> Case {
    Case {
        name,
        shape,
        crash: (crash, nth),
        stall: None,
        at_first_boot: false,
        recovery_crash: None,
        head,
        head_slack: 0,
        known_bug: None,
    }
}

use CrashPoint::*;

const CASES: &[Case] = &[
    // Short chain. Nothing commits to disk; the durable head is the lower of the
    // forkchoice head and the flushed blocks.
    case(
        "short/block-data-before-write",
        &SHORT,
        BlockDataBeforeWrite,
        4,
        (Branch::A, 3),
    ),
    case(
        "short/block-data-after-write",
        &SHORT,
        BlockDataAfterWrite,
        4,
        (Branch::A, 3),
    ),
    case(
        "short/forkchoice-before-write",
        &SHORT,
        ForkchoiceBeforeWrite,
        4,
        (Branch::A, 3),
    ),
    case(
        "short/forkchoice-after-write",
        &SHORT,
        ForkchoiceAfterWrite,
        4,
        (Branch::A, 4),
    ),
    // The forkchoice update is durable, block 4's header, body and number are not:
    // startup must rewind past the canonical pointer that resolves to nothing.
    Case {
        stall: Some(BlockDataBeforeWrite),
        ..case(
            "short/canonical-before-block-data",
            &SHORT_STALLED,
            ForkchoiceAfterWrite,
            1,
            (Branch::A, 3),
        )
    },
    Case {
        at_first_boot: true,
        ..case(
            "short/flat-key-value-before-write",
            &SHORT,
            FlatKeyValueBeforeWrite,
            1,
            (Branch::A, 0),
        )
    },
    // Long chain: the state on disk trails the head by 128 blocks.
    // The first layer of the workload commits when forkchoice moves to block 201.
    case(
        "long/trie-before-write",
        &LONG,
        TrieBeforeWrite,
        1,
        (Branch::A, 201),
    ),
    case(
        "long/trie-after-write",
        &LONG,
        TrieAfterWrite,
        1,
        (Branch::A, 201),
    ),
    case(
        "long/trie-after-write-3",
        &LONG,
        TrieAfterWrite,
        3,
        (Branch::A, 203),
    ),
    case(
        "long/block-data-after-write",
        &LONG,
        BlockDataAfterWrite,
        3,
        (Branch::A, 202),
    ),
    case(
        "long/forkchoice-before-write",
        &LONG,
        ForkchoiceBeforeWrite,
        3,
        (Branch::A, 202),
    ),
    case(
        "long/forkchoice-after-write",
        &LONG,
        ForkchoiceAfterWrite,
        3,
        (Branch::A, 203),
    ),
    Case {
        stall: Some(BlockDataBeforeWrite),
        ..case(
            "long/canonical-before-block-data",
            &LONG_STALLED,
            ForkchoiceAfterWrite,
            1,
            (Branch::A, 200),
        )
    },
    // A second crash while startup replays the 128 blocks above the state on disk.
    // The replay commits by depth, so a 128-block gap commits no layer: the replay's
    // only writes are block data.
    Case {
        recovery_crash: Some((BlockDataBeforeWrite, 64)),
        ..case(
            "long/trie-after-write+replay-block-data-before-write",
            &LONG,
            TrieAfterWrite,
            1,
            (Branch::A, 201),
        )
    },
    Case {
        recovery_crash: Some((BlockDataAfterWrite, 5)),
        ..case(
            "long/forkchoice-after-write+replay-block-data-after-write",
            &LONG,
            ForkchoiceAfterWrite,
            3,
            (Branch::A, 203),
        )
    },
    // Deep reorg in flight.
    case(
        "reorg/forkchoice-before-write",
        &REORG_SHORT,
        ForkchoiceBeforeWrite,
        1,
        (Branch::A, 140),
    ),
    case(
        "reorg/replay-block-data-after-write",
        &REORG_SHORT,
        BlockDataAfterWrite,
        3,
        (Branch::A, 140),
    ),
    Case {
        known_bug: Some(
            "the forkchoice update makes B canonical while the state on disk is still A's \
             block 12, above the pivot; startup walks B down to genesis without finding a \
             state on disk and fails with \"Unknown state found in DB\"",
        ),
        ..case(
            "reorg/forkchoice-after-write",
            &REORG_SHORT,
            ForkchoiceAfterWrite,
            1,
            (Branch::B, 15),
        )
    },
    Case {
        known_bug: Some("same as reorg/forkchoice-after-write"),
        ..case(
            "reorg-long/forkchoice-after-write",
            &REORG_LONG,
            ForkchoiceAfterWrite,
            1,
            (Branch::B, 140),
        )
    },
    case(
        "reorg-long/trie-after-write",
        &REORG_LONG,
        TrieAfterWrite,
        1,
        (Branch::B, 140),
    ),
    // Full-sync batch: the canonical head stays at genesis while layers commit by depth,
    // so startup adopts the journaled block whose state is on disk.
    case(
        "full-sync/trie-after-write",
        &FULL_SYNC,
        TrieAfterWrite,
        1,
        (Branch::A, 1),
    ),
    case(
        "full-sync/trie-after-write-50",
        &FULL_SYNC,
        TrieAfterWrite,
        50,
        (Branch::A, 50),
    ),
    case(
        "full-sync/trie-before-write-50",
        &FULL_SYNC,
        TrieBeforeWrite,
        50,
        (Branch::A, 49),
    ),
    case(
        "full-sync/block-data-after-write-200",
        &FULL_SYNC,
        BlockDataAfterWrite,
        200,
        (Branch::A, 71),
    ),
    // The final forkchoice update races the worker's commit of the last due layer.
    Case {
        head_slack: 1,
        ..case(
            "full-sync/forkchoice-before-write",
            &FULL_SYNC,
            ForkchoiceBeforeWrite,
            1,
            (Branch::A, 172),
        )
    },
    case(
        "full-sync/forkchoice-after-write",
        &FULL_SYNC,
        ForkchoiceAfterWrite,
        1,
        (Branch::A, 300),
    ),
    // A crash between the adoption's forkchoice update and its marker write.
    Case {
        recovery_crash: Some((ForkchoiceAfterWrite, 1)),
        ..case(
            "full-sync/trie-after-write-50+adopt-forkchoice-after-write",
            &FULL_SYNC,
            TrieAfterWrite,
            50,
            (Branch::A, 50),
        )
    },
];

// ---------------------------------------------------------------------------
// Fixture: the two chains, built once per test process and handed to the children
// as RLP files.
// ---------------------------------------------------------------------------

struct Chains {
    /// `a[n]` is block `n`; `a[0]` is genesis.
    a: Vec<Block>,
    /// `b[i]` is block `PIVOT + 1 + i`.
    b: Vec<Block>,
}

impl Chains {
    fn block(&self, branch: Branch, number: BlockNumber) -> &Block {
        match branch {
            Branch::B if number > PIVOT => &self.b[(number - PIVOT - 1) as usize],
            _ => &self.a[number as usize],
        }
    }

    fn load(dir: &Path) -> Chains {
        let genesis = genesis().get_block();
        let mut a = vec![genesis];
        a.extend(chain_file(File::open(dir.join("a.rlp")).unwrap()).unwrap());
        let b = chain_file(File::open(dir.join("b.rlp")).unwrap()).unwrap();
        Chains { a, b }
    }
}

fn genesis() -> Genesis {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/genesis/execution-api.json");
    serde_json::from_reader(File::open(path).unwrap()).unwrap()
}

/// Builds `count` blocks on `parent`. Each pays one withdrawal, so every block changes
/// accounts as well as the beacon-roots contract's storage. `step` and `salt` keep the
/// two chains apart.
fn build_on(
    store: &Store,
    blockchain: &Blockchain,
    parent: &BlockHeader,
    count: u64,
    step: u64,
    salt: u64,
) -> Vec<Block> {
    let mut parent = parent.clone();
    let mut blocks = Vec::new();
    for _ in 0..count {
        let number = parent.number + 1;
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + step,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(vec![Withdrawal {
                index: number,
                validator_index: number,
                address: Address::from_low_u64_be(salt + number % 37),
                amount: 1_000 + number,
            }]),
            beacon_root: Some(H256::from_low_u64_be(number)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let payload = create_payload(&args, store, Bytes::new()).unwrap();
        let block = blockchain.build_payload(payload).unwrap().payload;
        blockchain.add_block(block.clone()).unwrap();
        parent = block.header.clone();
        blocks.push(block);
    }
    blocks
}

fn write_chain(path: &Path, blocks: &[Block]) {
    let mut file = File::create(path).unwrap();
    for block in blocks {
        file.write_all(&block.encode_to_vec()).unwrap();
    }
}

/// The directory holding `a.rlp` and `b.rlp`.
fn fixture_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut store = Store::new("", EngineType::InMemory).unwrap();
                store.add_initial_state(genesis()).await.unwrap();
                let blockchain = Blockchain::default_with_store(store.clone());
                let genesis_header = store.get_block_header(0).unwrap().unwrap();
                let a = build_on(&store, &blockchain, &genesis_header, MAIN_LEN, 12, 0x1000);
                let pivot = a[(PIVOT - 1) as usize].header.clone();
                let b = build_on(&store, &blockchain, &pivot, SIDE_LEN, 13, 0x2000);
                let dir = tempfile::Builder::new()
                    .prefix("ethrex-crash-matrix-chains")
                    .tempdir()
                    .unwrap()
                    .keep();
                write_chain(&dir.join("a.rlp"), &a);
                write_chain(&dir.join("b.rlp"), &b);
                dir
            })
        })
        .join()
        .unwrap()
    })
}

// ---------------------------------------------------------------------------
// Node: boot the way `ethrex` does, and run the steps.
// ---------------------------------------------------------------------------

async fn wait_for_flat_tables(store: &Store) {
    let started = Instant::now();
    while !store.flatkeyvalue_fully_generated().unwrap() {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "flat key-value generation did not finish"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Opens the datadir as `ethrex` does on start, running `check` on the store between
/// the open and the first write that is not the open's own. Returns the startup state
/// regeneration's error instead of panicking.
async fn try_boot_with(
    dir: &Path,
    check: impl FnOnce(&Store),
) -> Result<(Store, Arc<Blockchain>), String> {
    let store = init_store(dir, genesis()).await.unwrap();
    check(&store);
    store.generate_flatkeyvalue().unwrap();
    // The node does not wait for the flat tables, but a deep reorg is deferred until
    // they are complete, and waiting keeps the rows deterministic.
    wait_for_flat_tables(&store).await;
    let blockchain = init_blockchain(store.clone(), BlockchainOptions::default());
    regenerate_head_state(&store, &blockchain)
        .await
        .map_err(|e| e.to_string())?;
    Ok((store, blockchain))
}

async fn boot(dir: &Path) -> (Store, Arc<Blockchain>) {
    try_boot_with(dir, |_| {})
        .await
        .expect("startup state regeneration failed")
}

async fn run_steps(store: &Store, blockchain: &Arc<Blockchain>, chains: &Chains, steps: &[Step]) {
    for step in steps {
        run_step(store, blockchain, chains, *step).await;
    }
}

async fn run_step(store: &Store, blockchain: &Arc<Blockchain>, chains: &Chains, step: Step) {
    match step {
        Step::Live {
            branch,
            from,
            to,
            wait,
            finalize,
        } => {
            for number in from..=to {
                let block = chains.block(branch, number).clone();
                let hash = block.hash();
                blockchain.add_block_pipeline(block, None).unwrap();
                if wait {
                    store.wait_for_persistence_idle().await.unwrap();
                }
                let lagging = |lag: BlockNumber| match number.checked_sub(lag) {
                    Some(n) if finalize => chains.block(branch, n).hash(),
                    _ => H256::zero(),
                };
                apply_fork_choice_with_deep_reorg(
                    blockchain,
                    hash,
                    lagging(SAFE_LAG),
                    lagging(FINALIZED_LAG),
                )
                .await
                .unwrap_or_else(|e| panic!("forkchoice update to block {number}: {e:?}"));
            }
        }
        Step::Batch { from, to } => {
            let blocks: Vec<Block> = (from..=to)
                .map(|n| chains.block(Branch::A, n).clone())
                .collect();
            let canonical: Vec<_> = blocks.iter().map(|b| (b.header.number, b.hash())).collect();
            blockchain
                .add_blocks_in_batch(blocks, &[], CancellationToken::new())
                .await
                .map_err(|(e, _)| e)
                .unwrap();
            let (head_number, head_hash) = *canonical.last().unwrap();
            store
                .forkchoice_update(canonical, head_number, head_hash, None, None)
                .await
                .unwrap();
        }
        Step::StoreSideChain => store.add_blocks(chains.b.clone()).await.unwrap(),
        Step::DeepReorg { to } => {
            let hash = chains.block(Branch::B, to).hash();
            apply_fork_choice_with_deep_reorg(blockchain, hash, H256::zero(), H256::zero())
                .await
                .unwrap_or_else(|e| panic!("deep reorg to side-chain block {to}: {e:?}"));
        }
    }
}

// ---------------------------------------------------------------------------
// The crashing child.
// ---------------------------------------------------------------------------

const CHILD_CASE: &str = "ETHREX_CRASH_MATRIX_CASE";
const CHILD_DIR: &str = "ETHREX_CRASH_MATRIX_DIR";
const CHILD_CHAINS: &str = "ETHREX_CRASH_MATRIX_CHAINS";
/// `run` for the workload, `recover` for a crash while booting on a crashed datadir.
const CHILD_PHASE: &str = "ETHREX_CRASH_MATRIX_PHASE";

/// The body of the child processes. Does nothing unless spawned by [`crash`].
#[test]
#[ignore = "entry point of the crash-matrix child processes"]
fn crash_matrix_child() {
    let Ok(name) = std::env::var(CHILD_CASE) else {
        return;
    };
    let case = CASES.iter().find(|c| c.name == name).unwrap();
    let dir = PathBuf::from(std::env::var(CHILD_DIR).unwrap());
    let chains = Chains::load(Path::new(&std::env::var(CHILD_CHAINS).unwrap()));
    let phase = std::env::var(CHILD_PHASE).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        if phase == "recover" {
            let (point, nth) = case.recovery_crash.unwrap();
            failpoint::arm(point, nth, None);
            boot(&dir).await;
            return;
        }
        let arm = || failpoint::arm(case.crash.0, case.crash.1, case.stall);
        if case.at_first_boot {
            arm();
        }
        let (store, blockchain) = boot(&dir).await;
        run_steps(&store, &blockchain, &chains, case.shape.setup).await;
        store.wait_for_persistence_idle().await.unwrap();
        if !case.at_first_boot {
            arm();
        }
        run_steps(&store, &blockchain, &chains, case.shape.workload).await;
        store.wait_for_persistence_idle().await.unwrap();
    });
}

/// Runs `phase` of `case` in a child process on `dir` and asserts it crashed at the
/// armed point.
fn crash(case: &Case, dir: &Path, phase: &str) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "crash_matrix_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_CASE, case.name)
        .env(CHILD_DIR, dir)
        .env(CHILD_CHAINS, fixture_dir())
        .env(CHILD_PHASE, phase)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.signal() == Some(6) && stderr.contains("failpoint: crashing at"),
        "{}: the {phase} child did not crash at its crash point ({:?}):\n{}",
        case.name,
        output.status,
        stderr.lines().rev().take(40).collect::<Vec<_>>().join("\n")
    );
}

// ---------------------------------------------------------------------------
// Recovery assertions.
// ---------------------------------------------------------------------------

fn integrity_options() -> IntegrityOptions {
    IntegrityOptions {
        workers: 2,
        progress_interval: None,
        ..Default::default()
    }
}

fn integrity_report(store: &Store) -> Option<String> {
    let report = store.check_integrity(&integrity_options()).unwrap();
    // The head of the report: kinds repeat, and a broken root repeats per worker.
    (!report.is_consistent()).then(|| {
        report
            .to_string()
            .lines()
            .take(16)
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// Boots on `dir` and asserts (a) the integrity check right after the open and that
/// startup recovery succeeds, reporting both when either fails.
async fn reopen(case: &Case, dir: &Path, when: &str) -> (Store, Arc<Blockchain>) {
    let mut problems = None;
    let booted = try_boot_with(dir, |store| problems = integrity_report(store)).await;
    match (booted, problems) {
        (Ok(node), None) => node,
        (booted, problems) => panic!(
            "{}: reopening {when}:\n- startup: {}\n- integrity check: {}",
            case.name,
            booted.as_ref().map_or_else(|e| e.as_str(), |_| "recovered"),
            problems.as_deref().unwrap_or("consistent"),
        ),
    }
}

/// Rebuilds the state root at `root` from the account and storage leaves the store
/// serves for it, checking every storage root on the way.
fn assert_state_rebuilds_to(case: &Case, store: &Store, root: H256) {
    let accounts: Vec<_> = store.iter_accounts(root).unwrap().collect();
    for (hashed, account) in &accounts {
        if account.storage_root == EMPTY_TRIE_HASH {
            continue;
        }
        let slots = store
            .iter_storage(root, *hashed)
            .unwrap()
            .expect("account listed by the iterator")
            .map(|(slot, value)| (slot.0.to_vec(), value.encode_to_vec()));
        let rebuilt = Trie::compute_hash_from_unsorted_iter(slots, &NativeCrypto);
        assert_eq!(
            rebuilt, account.storage_root,
            "{}: storage of account {hashed:?} rebuilds to another root",
            case.name
        );
    }
    let rebuilt = Trie::compute_hash_from_unsorted_iter(
        accounts
            .into_iter()
            .map(|(hashed, account)| (hashed.0.to_vec(), account.encode_to_vec())),
        &NativeCrypto,
    );
    assert_eq!(
        rebuilt, root,
        "{}: the state the store serves at the head rebuilds to another root",
        case.name
    );
}

async fn assert_head(
    case: &Case,
    store: &Store,
    chains: &Chains,
    branch: Branch,
    number: BlockNumber,
    slack: BlockNumber,
) -> BlockNumber {
    let head = store.get_latest_block_number().unwrap();
    let number = if (number.saturating_sub(slack)..=number).contains(&head) {
        head
    } else {
        number
    };
    let expected = chains.block(branch, number);
    assert_eq!(
        (head, store.get_canonical_block_hash(head).await.unwrap()),
        (number, Some(expected.hash())),
        "{}: recovered to the wrong head (expected {branch:?} block {number})",
        case.name
    );
    // The block's own state root is the root a run without a crash reaches.
    assert_state_rebuilds_to(case, store, expected.header.state_root);
    head
}

async fn run_case(case: &Case) {
    let chains = Chains::load(fixture_dir());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("datadir");

    crash(case, &dir, "run");
    if case.recovery_crash.is_some() {
        crash(case, &dir, "recover");
    }

    // (a) and (b): reopen as the node does, check the disk, recover.
    let (store, blockchain) = reopen(case, &dir, "after the crash").await;
    let (branch, head) = case.head;
    let head = assert_head(case, &store, &chains, branch, head, case.head_slack).await;

    // (c): import the next blocks.
    let next = head + NEXT_BLOCKS;
    run_step(
        &store,
        &blockchain,
        &chains,
        live(branch, head + 1, next, case.shape.finalize),
    )
    .await;
    assert_head(case, &store, &chains, branch, next, 0).await;

    // And once more after a clean shutdown.
    store.shutdown().await.unwrap();
    drop(blockchain);
    drop(store);
    let (store, _blockchain) = reopen(case, &dir, "after a clean shutdown").await;
    assert_head(case, &store, &chains, branch, next, 0).await;
}

/// Runs the rows whose name starts with `prefix`: the known bugs when `known_bugs`, the
/// others otherwise. `CRASH_MATRIX_ONLY` narrows them to one row.
async fn run_rows(prefix: &str, known_bugs: bool) {
    let only = std::env::var("CRASH_MATRIX_ONLY").ok();
    let mut ran = HashMap::new();
    for case in CASES.iter().filter(|c| c.name.starts_with(prefix)) {
        if case.known_bug.is_some() != known_bugs || only.as_ref().is_some_and(|o| o != case.name) {
            continue;
        }
        let started = Instant::now();
        run_case(case).await;
        ran.insert(case.name, started.elapsed());
        eprintln!(
            "crash matrix: {} recovered in {:?}",
            case.name,
            started.elapsed()
        );
    }
    if only.is_none() {
        assert!(!ran.is_empty() || known_bugs, "no rows match {prefix}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_short_chain() {
    run_rows("short/", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_long_chain() {
    run_rows("long/", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_reorg() {
    run_rows("reorg", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_full_sync() {
    run_rows("full-sync/", false).await;
}

/// The rows that hit known recovery bugs. See each row's `known_bug`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "known recovery bugs, see the rows' known_bug"]
async fn crash_matrix_known_bugs() {
    run_rows("", true).await;
}
