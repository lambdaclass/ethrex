//! Crash-point matrix for the storage write path, in the spirit of geth's
//! `core/blockchain_repair_test.go`.
//!
//! Each row runs a workload (a chain shape) in a child process on an EthrexDB datadir,
//! with one [`CrashPoint`] armed: when the storage write path reaches it, the child
//! aborts on the spot, leaving what a process crash there would leave. The child writes
//! a report of the write it crashed around. The test then
//!
//! - opens the datadir read-only, before anything boots on it, and checks that exactly
//!   that write is on disk (after-write points) or is not (before-write points), and
//!   that safe and finalized are what the last durable forkchoice update set;
//! - reopens it the way the node boots and asserts (a) the offline integrity checker
//!   finds it consistent, (b) startup recovery reaches the expected head on the
//!   expected chain, with the state at that head rebuilding to the root its header
//!   commits to (the root a run without a crash reaches), and safe and finalized
//!   unchanged, and (c) the next blocks import on top, with their receipts and
//!   transaction lookups, and the database is consistent again after a clean shutdown
//!   and reopen.
//!
//! Process aborts preserve the OS page cache. The soundness history_power_loss
//! suite separately exercises lost WAL writes.
//!
//! Run one row by name with `CRASH_MATRIX_ONLY=<row>`.

#![cfg(feature = "ethrexdb")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod random_kill;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{Read as _, Write as _},
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, OnceLock},
    time::Instant,
};

use bytes::Bytes;
use ethrex::{
    decode::chain_file,
    initializers::{init_blockchain, init_store, regenerate_head_state},
};
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    error::InvalidForkChoice,
    fork_choice::apply_fork_choice_with_deep_reorg,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        Block, BlockHeader, BlockNumber, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction,
        ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, Receipt, Transaction, TxKind, TxType,
        Withdrawal,
    },
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::{decode::RLPDecode as _, encode::RLPEncode as _};
use ethrex_storage::{
    Store,
    api::{
        StorageBackend as _,
        tables::{
            BLOCK_NUMBERS, BODIES, CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS, MISC_VALUES,
            RECEIPTS_V2, TABLES, TRANSACTION_LOCATIONS,
        },
    },
    backend::pure_rust_history::HistorySnapshot,
    failpoint::{self, CrashPoint, Trigger},
    integrity::IntegrityOptions,
    utils::ChainDataIndex,
};
use random_kill::{Ledger, Rng};
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};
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
/// Transactions in every block, so receipts and transaction lookups are written.
const TXS_PER_BLOCK: u64 = 2;
/// Spread the genesis state over multiple pages.
const FILLER_ACCOUNTS: u64 = 128;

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
    /// Move the headers below `end` to a compact file, as the node does with old finalized ones.
    ArchiveHeaders { end: BlockNumber },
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
    /// Whether the forkchoice updates of `setup` and `workload` set safe and finalized.
    finalizes: bool,
    /// Whether the blocks imported after recovery do.
    finalize_after: bool,
}

/// Eight blocks: the state on disk stays at genesis, every block is replayed.
const SHORT: Shape = Shape {
    setup: &[],
    workload: &[live(Branch::A, 1, 8, true)],
    finalizes: true,
    finalize_after: true,
};

/// 200 blocks, then ten more: the state on disk trails the head by 128 blocks, and
/// every block commits one layer.
const LONG: Shape = Shape {
    setup: &[live(Branch::A, 1, 200, true)],
    workload: &[live(Branch::A, 201, 210, true)],
    finalizes: true,
    finalize_after: true,
};

/// Finalized headers move to a compact file between live blocks, the second time together with the
/// ones of the first.
const ARCHIVE: Shape = Shape {
    setup: &[
        live(Branch::A, 1, 200, true),
        Step::ArchiveHeaders { end: 50 },
    ],
    workload: &[
        live(Branch::A, 201, 202, true),
        Step::ArchiveHeaders { end: 104 },
        live(Branch::A, 203, 210, true),
    ],
    finalizes: true,
    finalize_after: true,
};

/// Switch from A120 to B15 at pivot 5, within the native rollback window.
const REORG_SHORT: Shape = Shape {
    setup: &[live(Branch::A, 1, 120, false), Step::StoreSideChain],
    workload: &[Step::DeepReorg { to: 15 }, live(Branch::B, 16, 20, false)],
    finalizes: false,
    finalize_after: false,
};

/// Replay the longer branch through B140.
const REORG_LONG: Shape = Shape {
    setup: &[live(Branch::A, 1, 120, false), Step::StoreSideChain],
    workload: &[
        Step::DeepReorg { to: 140 },
        live(Branch::B, 141, 145, false),
    ],
    finalizes: false,
    finalize_after: false,
};

/// Advance finality on B beyond the fork point.
const REORG_FINALIZING: Shape = Shape {
    setup: &[live(A, 1, 120, false), Step::StoreSideChain],
    workload: &[Step::DeepReorg { to: 15 }, live(B, 16, 120, true)],
    finalizes: true,
    finalize_after: true,
};

// Cross both the checkpoint lag and the native overlay window with successive batches.
const CHECKPOINT_SYNC: Shape = Shape {
    setup: &[
        Step::Batch { from: 1, to: 120 },
        Step::Batch { from: 121, to: 240 },
    ],
    workload: &[Step::Batch { from: 241, to: 300 }],
    finalizes: false,
    finalize_after: true,
};

/// A full-sync batch of 120 blocks: layers commit by depth while the canonical head
/// stays at genesis until the batch ends.
const FULL_SYNC: Shape = Shape {
    setup: &[],
    workload: &[Step::Batch { from: 1, to: 120 }],
    finalizes: false,
    finalize_after: true,
};

/// After this many blocks the forkchoice update cannot land before the block-data
/// flush, for the rows that stall the flush.
const SHORT_STALLED: Shape = Shape {
    setup: &[live(Branch::A, 1, 3, true)],
    workload: &[live_racing(Branch::A, 4, 8)],
    finalizes: true,
    finalize_after: true,
};

const LONG_STALLED: Shape = Shape {
    setup: &[live(Branch::A, 1, 200, true)],
    workload: &[live_racing(Branch::A, 201, 210)],
    finalizes: true,
    finalize_after: true,
};

/// The head startup recovery must reach.
#[derive(Clone, Copy, Debug)]
enum Head {
    /// This block of this chain.
    At(Branch, BlockNumber),
}

/// One row of the matrix.
struct Case {
    name: &'static str,
    shape: &'static Shape,
    /// Abort when this point's trigger fires after `setup`.
    crash: (CrashPoint, Trigger),
    /// Block every thread that reaches this point, so later writes overtake it.
    stall: Option<CrashPoint>,
    /// Crash again, when this point's trigger fires while the node boots on the crashed
    /// datadir.
    recovery_crash: Option<(CrashPoint, Trigger)>,
    head: Head,
}

const fn case(
    name: &'static str,
    shape: &'static Shape,
    point: CrashPoint,
    trigger: Trigger,
    head: Head,
) -> Case {
    Case {
        name,
        shape,
        crash: (point, trigger),
        stall: None,
        recovery_crash: None,
        head,
    }
}

use Branch::{A, B};
use CrashPoint::*;
use Trigger::{AtBlock, Nth};

// One row per line, so the table reads as a table.
#[rustfmt::skip]
const CASES: &[Case] = &[
    // Short chain. Nothing commits to disk; the durable head is the lower of the
    // forkchoice head and the flushed blocks.
    case("short/block-data-before-write", &SHORT, BlockDataBeforeWrite, AtBlock(4), Head::At(A, 3)),
    case("short/block-data-after-write", &SHORT, BlockDataAfterWrite, AtBlock(4), Head::At(A, 3)),
    case("short/forkchoice-before-write", &SHORT, ForkchoiceBeforeWrite, AtBlock(4), Head::At(A, 3)),
    case("short/forkchoice-after-write", &SHORT, ForkchoiceAfterWrite, AtBlock(4), Head::At(A, 4)),
    // The forkchoice update is durable, block 4's header, body and number are not:
    // startup must rewind past the canonical pointer that resolves to nothing.
    Case {
        stall: Some(BlockDataBeforeWrite),
        ..case("short/canonical-before-block-data", &SHORT_STALLED, ForkchoiceAfterWrite, Nth(1), Head::At(A, 3))
    },
    // And crash again in the startup write that re-anchors that head.
    Case {
        stall: Some(BlockDataBeforeWrite),
        recovery_crash: Some((AnchorBeforeWrite, Nth(1))),
        ..case("short/canonical-before-block-data+anchor-before-write", &SHORT_STALLED, ForkchoiceAfterWrite, Nth(1), Head::At(A, 3))
    },
    Case {
        stall: Some(BlockDataBeforeWrite),
        recovery_crash: Some((AnchorAfterWrite, Nth(1))),
        ..case("short/canonical-before-block-data+anchor-after-write", &SHORT_STALLED, ForkchoiceAfterWrite, Nth(1), Head::At(A, 3))
    },
    case("long/block-data-after-write", &LONG, BlockDataAfterWrite, AtBlock(203), Head::At(A, 202)),
    case("long/forkchoice-before-write", &LONG, ForkchoiceBeforeWrite, AtBlock(203), Head::At(A, 202)),
    case("long/forkchoice-after-write", &LONG, ForkchoiceAfterWrite, AtBlock(203), Head::At(A, 203)),
    Case {
        stall: Some(BlockDataBeforeWrite),
        ..case("long/canonical-before-block-data", &LONG_STALLED, ForkchoiceAfterWrite, Nth(1), Head::At(A, 200))
    },
    // Headers move to a compact file. That changes no block, wherever it stops, and blocks go on after.
    case("archive/before-publish", &ARCHIVE, HeaderArchiveBeforePublish, Nth(1), Head::At(A, 202)),
    case("archive/after-publish", &ARCHIVE, HeaderArchiveAfterPublish, Nth(1), Head::At(A, 202)),
    case("archive/block-data-after-write", &ARCHIVE, BlockDataAfterWrite, AtBlock(205), Head::At(A, 204)),
    case("archive/forkchoice-after-write", &ARCHIVE, ForkchoiceAfterWrite, AtBlock(205), Head::At(A, 205)),
    // Deep reorg in flight.
    case("reorg/forkchoice-before-write", &REORG_SHORT, ForkchoiceBeforeWrite, AtBlock(15), Head::At(A, 120)),
    // The replayed side-chain blocks are below the flushed marker, so their flushes are
    // counted rather than matched by block.
    case("reorg/replay-block-data-after-write", &REORG_SHORT, BlockDataAfterWrite, Nth(3), Head::At(A, 120)),
    // Replay must recover the published branch even before the next checkpoint.
    case("reorg/forkchoice-after-write", &REORG_SHORT, ForkchoiceAfterWrite, AtBlock(15), Head::At(B, 15)),
    case("reorg/forkchoice-after-write-18", &REORG_SHORT, ForkchoiceAfterWrite, AtBlock(18), Head::At(B, 18)),
    case("reorg-long/forkchoice-after-write", &REORG_LONG, ForkchoiceAfterWrite, AtBlock(140), Head::At(B, 140)),
    case("reorg-finalizing/forkchoice-after-write", &REORG_FINALIZING, ForkchoiceAfterWrite, AtBlock(120), Head::At(B, 120)),
    case("full-sync/checkpoint-before", &CHECKPOINT_SYNC, CheckpointBeforeWrite, Nth(1), Head::At(A,300)),
    case("full-sync/checkpoint-after", &CHECKPOINT_SYNC, CheckpointAfterWrite, Nth(1), Head::At(A,300)),
    // Inline state has no legacy trie journal. Before the batch publication
    // the durable chain is still genesis. Afterwards it includes the batch.
    case("full-sync/forkchoice-before-write", &FULL_SYNC, ForkchoiceBeforeWrite, AtBlock(120), Head::At(A,0)),
    case("full-sync/forkchoice-after-write", &FULL_SYNC, ForkchoiceAfterWrite, AtBlock(120), Head::At(A,120)),
];

// ---------------------------------------------------------------------------
// Fixture: the two chains, built once per test process and handed to the children
// as RLP files.
// ---------------------------------------------------------------------------

/// The key that signs the transactions of `branch`, funded in genesis. Each chain has
/// its own sender, so `B`'s nonces start at 0 above the pivot.
fn sender_key(branch: Branch) -> SecretKey {
    SecretKey::from_slice(&[if branch == A { 7 } else { 8 }; 32]).unwrap()
}

fn sender(branch: Branch) -> Address {
    let public =
        PublicKey::from_secret_key(SECP256K1, &sender_key(branch)).serialize_uncompressed();
    Address::from_slice(&keccak_hash(&public[1..])[12..])
}

/// The execution-API genesis, plus the funded senders and [`FILLER_ACCOUNTS`] accounts.
fn genesis() -> Genesis {
    static GENESIS: OnceLock<Genesis> = OnceLock::new();
    GENESIS
        .get_or_init(|| {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/genesis/execution-api.json");
            let mut genesis: Genesis = serde_json::from_reader(File::open(path).unwrap()).unwrap();
            let account = |balance: U256| GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance,
                nonce: 0,
            };
            for branch in [A, B] {
                genesis
                    .alloc
                    .insert(sender(branch), account(U256::from(10u64).pow(24.into())));
            }
            for i in 0..FILLER_ACCOUNTS {
                genesis.alloc.insert(
                    Address::from_low_u64_be(0x0100_0000 + i),
                    account(U256::one()),
                );
            }
            genesis
        })
        .clone()
}

fn genesis_block() -> Block {
    static BLOCK: OnceLock<Block> = OnceLock::new();
    BLOCK.get_or_init(|| genesis().get_block()).clone()
}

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

    fn by_hash(&self, hash: H256) -> &Block {
        self.a
            .iter()
            .chain(&self.b)
            .find(|block| block.hash() == hash)
            .expect("a fixture block")
    }

    fn load(dir: &Path) -> Chains {
        let mut a = vec![genesis_block()];
        a.extend(chain_file(File::open(dir.join("a.rlp")).unwrap()).unwrap());
        let b = chain_file(File::open(dir.join("b.rlp")).unwrap()).unwrap();
        Chains { a, b }
    }
}

/// An EIP-1559 transfer from `branch`'s [`sender`], signed.
fn transfer(branch: Branch, chain_id: u64, nonce: u64, to: Address) -> Transaction {
    let mut tx = EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas_limit: 21_000,
        to: TxKind::Call(to),
        value: U256::from(1_000_000 + nonce),
        ..Default::default()
    };
    let (payload, _) = Transaction::EIP1559Transaction(tx.clone())
        .signing_payload()
        .unwrap()
        .unwrap();
    let message = Message::from_digest(keccak_hash(&payload));
    let (recovery_id, signature) = SECP256K1
        .sign_ecdsa_recoverable(&message, &sender_key(branch))
        .serialize_compact();
    tx.signature_r = U256::from_big_endian(&signature[..32]);
    tx.signature_s = U256::from_big_endian(&signature[32..]);
    tx.signature_y_parity = U256::from(i32::from(recovery_id) as u64);
    Transaction::EIP1559Transaction(tx)
}

/// Builds `count` blocks on `parent`, each with [`TXS_PER_BLOCK`] transfers and one
/// withdrawal, so every block changes accounts, the system contracts' storage,
/// receipts and transaction lookups. `step` and `salt` keep the two chains apart.
async fn build_on(
    store: &Store,
    blockchain: &Blockchain,
    branch: Branch,
    parent: &BlockHeader,
    count: u64,
    step: u64,
    salt: u64,
) -> Vec<Block> {
    let chain_id = store.get_chain_config().chain_id;
    let first = parent.number + 1;
    let mut parent = parent.clone();
    let mut blocks = Vec::new();
    for _ in 0..count {
        let number = parent.number + 1;
        for i in 0..TXS_PER_BLOCK {
            let nonce = (number - first) * TXS_PER_BLOCK + i;
            let to = Address::from_low_u64_be(salt + 0x100 + nonce % 23);
            blockchain
                .add_transaction_to_pool(transfer(branch, chain_id, nonce, to))
                .await
                .unwrap();
        }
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
        assert_eq!(
            block.body.transactions.len() as u64,
            TXS_PER_BLOCK,
            "fixture block {number} must carry its transfers"
        );
        blockchain.add_block(block.clone()).unwrap();
        blockchain
            .remove_block_transactions_from_pool(&block)
            .unwrap();
        store
            .forkchoice_update(vec![], number, block.hash(), None, None)
            .await
            .unwrap();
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
                let mut store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
                store.add_initial_state(genesis()).await.unwrap();
                let genesis_header = store.get_block_header(0).unwrap().unwrap();
                // One mempool per chain: transactions of one must not land in the other.
                let a = build_on(
                    &store,
                    &Blockchain::default_with_store(store.clone()),
                    A,
                    &genesis_header,
                    MAIN_LEN,
                    12,
                    0x1000,
                )
                .await;
                let pivot = a[(PIVOT - 1) as usize].header.clone();
                let b = build_on(
                    &store,
                    &Blockchain::default_with_store(store.clone()),
                    B,
                    &pivot,
                    SIDE_LEN,
                    13,
                    0x2000,
                )
                .await;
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

/// Opens the datadir as `ethrex` does on start, running `check` on the store between
/// the open and the first write that is not the open's own. Returns the startup state
/// regeneration's error instead of panicking.
async fn try_boot_with(
    dir: &Path,
    check: impl FnOnce(&Store),
) -> Result<(Store, Arc<Blockchain>), String> {
    random_kill::wait_for_spawns();
    let store = init_store(dir, genesis()).await.unwrap();
    check(&store);
    assert!(store.is_inline_merkle_v2());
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
            store.wait_for_persistence_idle().await.unwrap();
            let (head_number, head_hash) = *canonical.last().unwrap();
            store
                .forkchoice_update(canonical, head_number, head_hash, None, None)
                .await
                .unwrap();
            if to == 300 {
                store
                    .checkpoint_inline_merkle_v2_through(head_hash)
                    .unwrap();
            }
        }
        Step::ArchiveHeaders { end } => {
            let moved = store.archive_headers(end, &Default::default()).unwrap();
            assert!(moved > 0, "no header below {end} moved");
        }
        Step::StoreSideChain => store.add_blocks(chains.b.clone()).await.unwrap(),
        Step::DeepReorg { to } => {
            let hash = chains.block(Branch::B, to).hash();
            apply_fork_choice_with_deep_reorg(blockchain, hash, H256::zero(), H256::zero())
                .await
                .unwrap_or_else(|e| panic!("deep reorg to side-chain block {to}: {e:?}"));
            assert!(
                !store.holds_displaced_layers(),
                "the layers of the chain left behind outlived the reorg"
            );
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
            let (point, trigger) = case.recovery_crash.unwrap();
            failpoint::arm(point, trigger, None);
            boot(&dir).await;
            return;
        }
        let arm = || failpoint::arm(case.crash.0, case.crash.1, case.stall);
        let (store, blockchain) = boot(&dir).await;
        run_steps(&store, &blockchain, &chains, case.shape.setup).await;
        store.wait_for_persistence_idle().await.unwrap();
        // A checkpoint of the setup flushes block data too. Stalled there, the worker would never get to
        // the block that the workload waits for.
        store.wait_for_inline_merkle_v2_checkpoints_for_test().await;
        // Nor may one start during the workload.
        let _no_checkpoints = match case.stall {
            Some(_) => Some(store.pause_inline_merkle_v2_checkpoints().await.unwrap()),
            None => None,
        };
        arm();
        run_steps(&store, &blockchain, &chains, case.shape.workload).await;
        store.wait_for_persistence_idle().await.unwrap();
    });
}

/// What the child wrote about the write it crashed around.
#[derive(Debug)]
struct Report {
    point: CrashPoint,
    block: Option<BlockNumber>,
    fields: HashMap<String, String>,
}

impl Report {
    fn field(&self, key: &str) -> &str {
        self.fields
            .get(key)
            .unwrap_or_else(|| panic!("crash report has no {key}: {self:?}"))
    }

    fn number(&self, key: &str) -> Option<BlockNumber> {
        match self.field(key) {
            "-" => None,
            n => Some(n.parse().unwrap()),
        }
    }

    fn hash(&self, key: &str) -> H256 {
        hash_from_hex(self.field(key))
    }

    fn block(&self) -> BlockNumber {
        self.block.expect("the crashed write is about a block")
    }
}

fn hash_from_hex(hex: &str) -> H256 {
    H256::from_slice(&hex::decode(hex.trim_start_matches("0x")).unwrap())
}

/// Runs `phase` of `case` in a child process on `dir`, asserts it crashed at the armed
/// point, and returns its report.
fn crash(case: &Case, dir: &Path, phase: &str) -> Report {
    let report_path = dir.with_file_name(format!("report-{phase}"));
    let output = random_kill::spawn(
        Command::new(std::env::current_exe().unwrap())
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
            .env(failpoint::REPORT_ENV, &report_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        |child| {
            let _some_or_end = child.stdout.as_mut().unwrap().read(&mut [0]).unwrap();
        },
    )
    .wait_with_output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.signal() == Some(6) && stderr.contains("failpoint: crashing at"),
        "{}: the {phase} child did not crash at its crash point ({:?}):\n{}",
        case.name,
        output.status,
        stderr.lines().rev().take(40).collect::<Vec<_>>().join("\n")
    );
    let text = std::fs::read_to_string(&report_path).unwrap();
    let mut fields: HashMap<String, String> = text
        .split_whitespace()
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let point = CrashPoint::from_name(&fields.remove("point").unwrap()).unwrap();
    let block = match fields.remove("block").unwrap().as_str() {
        "-" => None,
        n => Some(n.parse().unwrap()),
    };
    Report {
        point,
        block,
        fields,
    }
}

// ---------------------------------------------------------------------------
// The crashed datadir, read-only, before anything boots on it.
// ---------------------------------------------------------------------------

struct Snapshot(HistorySnapshot);

impl Snapshot {
    fn open(dir: &Path) -> Snapshot {
        random_kill::wait_for_spawns();
        Snapshot(HistorySnapshot::open(dir).unwrap())
    }

    fn get(&self, table: &'static str, key: &[u8]) -> Option<Vec<u8>> {
        self.0.begin_read().unwrap().get(table, key).unwrap()
    }

    fn number(bytes: Vec<u8>) -> BlockNumber {
        BlockNumber::from_le_bytes(bytes.try_into().unwrap())
    }

    fn chain_number(&self, index: ChainDataIndex) -> Option<BlockNumber> {
        self.get(CHAIN_DATA, &(index as u8).encode_to_vec())
            .map(Self::number)
    }

    fn latest(&self) -> BlockNumber {
        self.chain_number(ChainDataIndex::LatestBlockNumber)
            .unwrap()
    }

    fn safe_finalized(&self) -> (Option<BlockNumber>, Option<BlockNumber>) {
        (
            self.chain_number(ChainDataIndex::SafeBlockNumber),
            self.chain_number(ChainDataIndex::FinalizedBlockNumber),
        )
    }

    fn flushed(&self) -> Option<BlockNumber> {
        self.get(MISC_VALUES, b"bodies_flushed_upto")
            .map(Self::number)
    }

    fn canonical(&self, number: BlockNumber) -> Option<H256> {
        self.get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())
            .map(|bytes| H256::decode(&bytes).unwrap())
    }

    /// Every row on disk, by table and key.
    fn rows(&self) -> BTreeMap<(&'static str, Vec<u8>), Vec<u8>> {
        let read = self.0.begin_read().unwrap();
        let mut rows = BTreeMap::new();
        for table in TABLES {
            for row in read.prefix_iterator(table, &[]).unwrap() {
                let (key, value) = row.unwrap();
                rows.insert((table, key.to_vec()), value.to_vec());
            }
        }
        rows
    }

    /// Asserts `block`'s header, body, receipts and transaction lookups are on disk.
    fn assert_block_data(&self, name: &str, block: &Block) {
        let hash = block.hash();
        let key = hash.encode_to_vec();
        assert!(
            self.get(HEADERS, &key).is_some() && self.get(BODIES, &key).is_some(),
            "{name}: block {} {hash:#x} has no header or body on disk",
            block.header.number
        );
        for (index, tx) in block.body.transactions.iter().enumerate() {
            let mut receipt = hash.as_bytes().to_vec();
            receipt.extend_from_slice(&(index as u64).to_be_bytes());
            assert!(
                self.get(RECEIPTS_V2, &receipt).is_some(),
                "{name}: block {} has no receipt {index} on disk",
                block.header.number
            );
            assert!(
                self.get(TRANSACTION_LOCATIONS, tx.hash(&NativeCrypto).as_bytes())
                    .is_some(),
                "{name}: transaction {index} of block {} has no lookup entry",
                block.header.number
            );
        }
    }

    /// Asserts the write in `report` is on disk at an after-write point and is not at a
    /// before-write point.
    fn assert_crashed_write(&self, name: &str, report: &Report, chains: &Chains) {
        let what = format!("{name}: at {} for {:?}", report.point.name(), report.block);
        match report.point {
            BlockDataBeforeWrite => {
                assert_eq!(
                    self.flushed(),
                    report.number("prev_flushed"),
                    "{what}: marker"
                );
            }
            BlockDataAfterWrite => {
                assert_eq!(self.flushed(), Some(report.block()), "{what}: marker");
                for entry in report.field("blocks").split(',') {
                    let (_, hash) = entry.split_once(':').unwrap();
                    self.assert_block_data(name, chains.by_hash(hash_from_hex(hash)));
                }
            }
            ForkchoiceBeforeWrite => {
                assert_eq!(
                    Some(self.latest()),
                    report.number("prev_latest"),
                    "{what}: head"
                );
            }
            ForkchoiceAfterWrite => {
                assert_eq!(self.latest(), report.block(), "{what}: head");
                assert_eq!(
                    self.canonical(report.block()),
                    Some(report.hash("hash")),
                    "{what}: canonical hash"
                );
                let (safe, finalized) = self.safe_finalized();
                if let Some(written) = report.number("safe") {
                    assert_eq!(safe, Some(written), "{what}: safe");
                }
                if let Some(written) = report.number("finalized") {
                    assert_eq!(finalized, Some(written), "{what}: finalized");
                }
            }
            CheckpointBeforeWrite | CheckpointAfterWrite => assert_eq!(self.latest(), 300),
            HeaderArchiveBeforePublish | HeaderArchiveAfterPublish => {
                for number in 0..=self.latest() {
                    let block = chains.block(A, number);
                    assert_eq!(self.canonical(number), Some(block.hash()), "{what}");
                    let key = block.hash().encode_to_vec();
                    let header = self.get(HEADERS, &key);
                    assert_eq!(header, Some(block.header.encode_to_vec()), "{what}");
                    let found = self.get(BLOCK_NUMBERS, &key).map(Self::number);
                    assert_eq!(found, Some(number), "{what}");
                }
            }
            CanonicalStageBeforeWrite
            | CanonicalStageAfterWrite
            | CanonicalDiscardBeforeWrite
            | CanonicalDiscardAfterWrite => {
                panic!("{what}: these chains fit in one batch, see history_scale_tests")
            }
            TrieBeforeWrite
            | TrieAfterWrite
            | FlatKeyValueBeforeWrite
            | FlatKeyValueAfterWrite
            | FlatKeyValueAccountsCleared
            | FlatKeyValueStorageCleared => panic!("{what}: legacy state write on native backend"),
            AnchorBeforeWrite => {
                assert_eq!(
                    Some(self.latest()),
                    report.number("prev_latest"),
                    "{what}: head"
                );
            }
            AnchorAfterWrite => {
                assert_eq!(self.latest(), report.block(), "{what}: head");
                assert_eq!(self.flushed(), Some(report.block()), "{what}: marker");
            }
            FlushedUptoBeforeWrite => {
                assert!(
                    self.flushed().is_none_or(|f| f < report.block()),
                    "{what}: marker"
                );
            }
            FlushedUptoAfterWrite => {
                assert_eq!(self.flushed(), Some(report.block()), "{what}: marker");
            }
        }
    }
}

/// The safe and finalized numbers after forkchoice moves to `head`, when it moves them.
fn safe_finalized_at(
    finalizes: bool,
    head: BlockNumber,
    previous: (Option<BlockNumber>, Option<BlockNumber>),
) -> (Option<BlockNumber>, Option<BlockNumber>) {
    if !finalizes {
        return previous;
    }
    (
        head.checked_sub(SAFE_LAG).or(previous.0),
        head.checked_sub(FINALIZED_LAG).or(previous.1),
    )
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
async fn reopen(name: &str, dir: &Path, when: &str) -> (Store, Arc<Blockchain>) {
    let mut problems = None;
    let booted = try_boot_with(dir, |store| problems = integrity_report(store)).await;
    match (booted, problems) {
        (Ok(node), None) => node,
        (booted, problems) => panic!(
            "{name}: reopening {when}:\n- startup: {}\n- integrity check: {}",
            booted.as_ref().map_or_else(|e| e.as_str(), |_| "recovered"),
            problems.as_deref().unwrap_or("consistent"),
        ),
    }
}

/// Seal the recovered block, then verify the native inline tree against the
/// independently executed fixture's root.
fn assert_state_rebuilds_to(name: &str, store: &Store, root: H256) {
    let (number, hash, actual) = store.inline_merkle_v2_head_block().unwrap();
    assert_eq!(actual, root, "{name}: recovered state");
    store.checkpoint_inline_merkle_v2_through(hash).unwrap();
    assert_eq!(
        store.inline_merkle_v2_durable_head_block(),
        Some((number, hash, root))
    );
    assert_eq!(
        store.verify_inline_merkle_v2().unwrap(),
        Some(root),
        "{name}: durable state"
    );
}

/// Asserts the store's head is `number` on `branch`, with its state, receipts and
/// transaction lookups, and safe and finalized as given.
async fn assert_head(
    name: &str,
    store: &Store,
    chains: &Chains,
    branch: Branch,
    number: BlockNumber,
    safe_finalized: (Option<BlockNumber>, Option<BlockNumber>),
) {
    let expected = chains.block(branch, number);
    let head = store.get_latest_block_number().unwrap();
    assert_eq!(
        (head, store.get_canonical_block_hash(head).await.unwrap()),
        (number, Some(expected.hash())),
        "{name}: recovered to the wrong head (expected {branch:?} block {number})"
    );
    assert_eq!(
        (
            store.get_safe_block_number().await.unwrap(),
            store.get_finalized_block_number().await.unwrap()
        ),
        safe_finalized,
        "{name}: safe and finalized"
    );
    // The block's own state root is the root a run without a crash reaches.
    assert_state_rebuilds_to(name, store, expected.header.state_root);
    assert_receipts_and_lookups(name, store, chains, branch, number).await;
}

async fn assert_receipts_and_lookups(
    name: &str,
    store: &Store,
    chains: &Chains,
    branch: Branch,
    number: BlockNumber,
) {
    for n in 1..=number {
        let block = chains.block(branch, n);
        let receipts = store.get_receipts_for_block(&block.hash()).await.unwrap();
        assert_eq!(
            receipts.len(),
            block.body.transactions.len(),
            "{name}: receipts of block {n}"
        );
        for (index, tx) in block.body.transactions.iter().enumerate() {
            assert_eq!(
                store
                    .get_transaction_location(tx.hash(&NativeCrypto))
                    .await
                    .unwrap(),
                Some((n, block.hash(), index as u64)),
                "{name}: lookup of transaction {index} of block {n}"
            );
        }
    }
}

async fn run_case(case: &Case) {
    let chains = Chains::load(fixture_dir());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("datadir");

    // The crash, and what it left: exactly the crashed write, and safe and finalized as
    // the last forkchoice update that landed set them.
    let report = crash(case, &dir, "run");
    eprintln!("crash matrix: {} crashed at {report:?}", case.name);
    let snapshot = Snapshot::open(&dir);
    snapshot.assert_crashed_write(case.name, &report, &chains);
    let safe_finalized = snapshot.safe_finalized();
    assert_eq!(
        safe_finalized,
        safe_finalized_at(case.shape.finalizes, snapshot.latest(), (None, None)),
        "{}: safe and finalized on disk after the crash",
        case.name
    );
    let Head::At(branch, head) = case.head;
    if case.name.starts_with("full-sync/") {
        // The worker acknowledged all bodies before the child attempted publication.
        // Check the marker against that independent promise, never use it as the oracle.
        let expected = if case.name.contains("checkpoint") {
            300
        } else {
            120
        };
        assert_eq!(snapshot.flushed(), Some(expected));
        snapshot.assert_block_data(case.name, chains.block(A, expected));
    }
    drop(snapshot);

    if case.recovery_crash.is_some() {
        let report = crash(case, &dir, "recover");
        Snapshot::open(&dir).assert_crashed_write(case.name, &report, &chains);
    }

    // (a) and (b): reopen as the node does, check the disk, recover.
    let (store, blockchain) = reopen(case.name, &dir, "after the crash").await;
    assert_head(case.name, &store, &chains, branch, head, safe_finalized).await;

    // (c): import the next blocks.
    let next = head + NEXT_BLOCKS;
    let finalize = case.shape.finalize_after;
    run_step(
        &store,
        &blockchain,
        &chains,
        live(branch, head + 1, next, finalize),
    )
    .await;
    let safe_finalized = safe_finalized_at(finalize, next, safe_finalized);
    assert_head(case.name, &store, &chains, branch, next, safe_finalized).await;

    // And once more after a clean shutdown.
    store.shutdown().await.unwrap();
    drop(blockchain);
    drop(store);
    let (store, _blockchain) = reopen(case.name, &dir, "after a clean shutdown").await;
    assert_head(case.name, &store, &chains, branch, next, safe_finalized).await;
}

/// Run the matching rows, optionally restricted by CRASH_MATRIX_ONLY.
async fn run_rows(prefix: &str) {
    let only = std::env::var("CRASH_MATRIX_ONLY").ok();
    let mut ran = 0;
    for case in CASES.iter().filter(|c| c.name.starts_with(prefix)) {
        if only.as_ref().is_some_and(|o| o != case.name) {
            continue;
        }
        let started = Instant::now();
        run_case(case).await;
        ran += 1;
        eprintln!(
            "crash matrix: {} recovered in {:?}",
            case.name,
            started.elapsed()
        );
    }
    if only.is_none() {
        assert!(ran > 0, "no rows match {prefix}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_short_chain() {
    run_rows("short/").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_long_chain() {
    run_rows("long/").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_header_archive() {
    run_rows("archive/").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_reorg() {
    run_rows("reorg").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_matrix_full_sync() {
    run_rows("full-sync/").await;
}

// ---------------------------------------------------------------------------
// A fork below the durable rollback floor cannot be replayed.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn rejected_reorg_below_rollback_floor_preserves_head_and_history() {
    const NAME: &str = "reorg/below-rollback-floor";
    let chains = Chains::load(fixture_dir());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("datadir");
    let (store, blockchain) = boot(&dir).await;
    run_steps(
        &store,
        &blockchain,
        &chains,
        &[live(A, 1, 140, false), Step::StoreSideChain],
    )
    .await;
    store
        .checkpoint_inline_merkle_v2_through(chains.block(A, 12).hash())
        .unwrap();
    for n in PIVOT + 1..=15 {
        // As a payload answered ACCEPTED leaves it.
        store
            .stash_accepted_block(chains.block(B, n).clone())
            .await
            .unwrap();
    }
    // Receipts of one of the two transactions of a block, and not the ones it executes to.
    for (n, index) in [(9, 0), (10, 1)] {
        let receipt = Receipt::new(TxType::Legacy, false, n, Vec::new());
        store
            .add_receipt(chains.block(B, n).hash(), index, receipt)
            .await
            .unwrap();
    }
    let old_head = chains.block(A, 140).hash();
    assert_eq!(
        store.durable_canonical_head_hash().await.unwrap(),
        Some(old_head)
    );
    store.wait_for_persistence_idle().await.unwrap();
    let rows_before = Snapshot::open(&dir).rows();

    let result = apply_fork_choice_with_deep_reorg(
        &blockchain,
        chains.block(B, 15).hash(),
        H256::zero(),
        H256::zero(),
    )
    .await;
    assert!(
        matches!(result, Err(InvalidForkChoice::TooDeepReorg { .. })),
        "{NAME}: {result:?}"
    );
    assert!(!blockchain.is_reorg_in_progress());

    // Nothing published: `A` stays canonical, in memory and on disk.
    store.wait_for_persistence_idle().await.unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), 140);
    for n in [PIVOT + 1, 10, 15, 140] {
        assert_eq!(
            store.get_canonical_block_hash(n).await.unwrap(),
            Some(chains.block(A, n).hash()),
            "{NAME}: canonical block {n}"
        );
    }
    assert_eq!(
        store.durable_canonical_head_hash().await.unwrap(),
        Some(old_head)
    );
    assert_eq!(
        (
            store.get_safe_block_number().await.unwrap(),
            store.get_finalized_block_number().await.unwrap()
        ),
        (None, None),
        "{NAME}: safe and finalized"
    );
    assert_eq!(integrity_report(&store), None, "{NAME}: integrity check");

    // The rejected fork cannot change any persisted history row.
    let rows_after = Snapshot::open(&dir).rows();
    let changed: Vec<String> = rows_before
        .keys()
        .chain(rows_after.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|row| rows_before.get(*row) != rows_after.get(*row))
        .map(|(table, key)| format!("{table}/{}", hex::encode(key)))
        .collect();
    assert!(
        changed.is_empty(),
        "{NAME}: the rejected reorg changed {} rows on disk: {:#?}",
        changed.len(),
        &changed[..changed.len().min(16)]
    );
    for n in PIVOT + 1..=15 {
        assert!(
            store.is_block_stashed_accepted(chains.block(B, n).hash()),
            "{NAME}: block {n} of the rejected branch counts as executed"
        );
    }

    // The running node goes on from `A`'s head.
    assert_head(NAME, &store, &chains, A, 140, (None, None)).await;
    run_step(&store, &blockchain, &chains, live(A, 141, 141, false)).await;
    assert_head(NAME, &store, &chains, A, 141, (None, None)).await;

    // The node boots on the database at `A`'s head, and `A` goes on.
    store.shutdown().await.unwrap();
    drop(blockchain);
    drop(store);
    let (store, blockchain) = reopen(NAME, &dir, "after the rejected reorg").await;
    assert_head(NAME, &store, &chains, A, 141, (None, None)).await;
    let next = 141 + NEXT_BLOCKS;
    run_step(&store, &blockchain, &chains, live(A, 142, next, false)).await;
    assert_head(NAME, &store, &chains, A, next, (None, None)).await;
}

// ---------------------------------------------------------------------------
// Kills at random moments, many per datadir, including while the node recovers.
// ---------------------------------------------------------------------------

const KILL_DIR: &str = "ETHREX_KILL_DIR";
const KILL_CHAINS: &str = "ETHREX_KILL_CHAINS";
const KILL_DATABASE: &str = "ETHREX_KILL_DATABASE";
const KILL_ROUND: &str = "ETHREX_KILL_ROUND";

/// What the node does on one datadir, from wherever it recovers to until the end.
#[derive(Clone, Copy, Debug)]
enum Plan {
    /// Follow `A` without waiting for the persist worker.
    Racing,
    /// Follow `A`, each block durable before the next.
    Waiting,
    /// Full sync of `A` in batches of random sizes.
    Batches,
    /// Follow `A` to `from`, then switch to `B` at `to` and follow that.
    Reorg { from: BlockNumber, to: BlockNumber },
}

impl Plan {
    fn new(seed: u64, database: u64) -> Self {
        let mut rng = Rng::new(seed, database << 32);
        match database % 4 {
            0 => Plan::Racing,
            1 => Plan::Reorg {
                // Early in every other one, so that short runs get to the reorg too.
                from: 20 + rng.below(if database % 8 == 1 { 10 } else { 100 }),
                to: PIVOT + 1 + rng.below(100),
            },
            2 => Plan::Batches,
            _ => Plan::Waiting,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Plan::Racing => "racing",
            Plan::Waiting => "waiting",
            Plan::Batches => "batches",
            Plan::Reorg { .. } => "reorg",
        }
    }

    fn end(self) -> (Branch, BlockNumber) {
        match self {
            Plan::Reorg { .. } => (B, PIVOT + SIDE_LEN),
            _ => (A, MAIN_LEN),
        }
    }
}

fn letter(branch: Branch) -> char {
    if branch == A { 'A' } else { 'B' }
}

/// The head, which must be a block the ledger allows, on a complete canonical chain with
/// the receipts and transaction lookups of every block and the head's state root.
async fn assert_recovered(
    name: &str,
    store: &Store,
    chains: &Chains,
    ledger: &Ledger,
) -> (Branch, BlockNumber) {
    let head = store.get_latest_block_number().unwrap();
    let hash = store.get_canonical_block_hash(head).await.unwrap();
    let on = |branch| {
        let len = if branch == A {
            MAIN_LEN
        } else {
            PIVOT + SIDE_LEN
        };
        head <= len && hash == Some(chains.block(branch, head).hash())
    };
    let branch = if on(A) {
        A
    } else {
        assert!(on(B), "{name}: head {head} {hash:?} is on neither chain");
        B
    };
    let allowed = ledger.allowed();
    assert!(
        allowed.contains(&(letter(branch), head)) || (allowed.is_empty() && head == 0),
        "{name}: recovered to {branch:?} {head}, but the ledger allows {allowed:?}"
    );
    for number in 0..=head {
        assert_eq!(
            store.get_canonical_block_hash(number).await.unwrap(),
            Some(chains.block(branch, number).hash()),
            "{name}: canonical block {number} below {branch:?} {head}"
        );
    }
    let expected = chains.block(branch, head);
    assert_eq!(
        store.inline_merkle_v2_head_block(),
        Some((head, expected.hash(), expected.header.state_root)),
        "{name}: state at the head"
    );
    assert_receipts_and_lookups(name, store, chains, branch, head).await;
    (branch, head)
}

async fn follow_plan(dir: &Path, plan: Plan, chains: &Chains, ledger: &Ledger, rng: &mut Rng) {
    ledger.start();
    let (store, blockchain) = boot(dir).await;
    let mut at = assert_recovered("restarted process", &store, chains, ledger).await;
    ledger.booted((letter(at.0), at.1));
    while at != plan.end() {
        let (branch, head) = at;
        let live = |wait, finalize| Step::Live {
            branch,
            from: head + 1,
            to: head + 1,
            wait,
            finalize,
        };
        // Finalizing `A` above the pivot would rule the reorg out.
        let (step, next) = match plan {
            Plan::Racing => (live(false, true), (branch, head + 1)),
            Plan::Waiting => (live(true, true), (branch, head + 1)),
            Plan::Batches => {
                let to = (head + 1 + rng.below(40)).min(MAIN_LEN);
                (Step::Batch { from: head + 1, to }, (A, to))
            }
            Plan::Reorg { from, to } if branch == A && head >= from => {
                run_step(&store, &blockchain, chains, Step::StoreSideChain).await;
                (Step::DeepReorg { to }, (B, to))
            }
            Plan::Reorg { .. } => (live(rng.below(2) == 0, branch == B), (branch, head + 1)),
        };
        ledger.attempt((letter(next.0), next.1));
        run_step(&store, &blockchain, chains, step).await;
        at = next;
        let durable = match step {
            Step::Batch { .. } | Step::Live { wait: true, .. } => true,
            _ => rng.below(4) == 0,
        };
        if durable {
            store.wait_for_persistence_idle().await.unwrap();
            ledger.ack((letter(at.0), at.1));
        }
    }
    if rng.below(2) == 0 {
        store.shutdown().await.unwrap();
    }
    ledger.done();
}

/// The body of the processes [`random_kills_lose_no_acknowledged_block`] kills.
#[test]
#[ignore = "entry point of the randomly killed processes"]
fn random_kill_child() {
    let Ok(dir) = std::env::var(KILL_DIR) else {
        return;
    };
    let number = |name| std::env::var(name).unwrap().parse::<u64>().unwrap();
    let (database, round) = (number(KILL_DATABASE), number(KILL_ROUND));
    let dir = PathBuf::from(dir);
    let chains = Chains::load(Path::new(&std::env::var(KILL_CHAINS).unwrap()));
    let ledger = Ledger::new(dir.with_file_name("ledger"));
    let plan = Plan::new(random_kill::seed(), database);
    let mut rng = Rng::new(random_kill::seed(), (database << 32) + (round << 1) + 1);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(follow_plan(&dir, plan, &chains, &ledger, &mut rng));
}

/// Runs whole chains on a few datadirs and kills the node all along, see [`random_kill`].
/// The restarted process checks its head, chain, receipts and state root against the
/// ledger and goes on. After some of the kills, and at the end of each chain, this
/// process also runs the integrity check and recomputes the state root from disk.
#[tokio::test(flavor = "multi_thread")]
async fn random_kills_lose_no_acknowledged_block() {
    let seed = random_kill::seed();
    let kills = random_kill::kills();
    let chains = Chains::load(fixture_dir());
    let mut boot = std::time::Duration::from_millis(20);
    let mut stats = random_kill::Stats::default();
    // Every plan gets its share, also in a short run, and is killed during writes.
    let share = kills.div_ceil(4);
    let mut write_kills = BTreeMap::<&str, u64>::new();
    while stats.kills() < kills || write_kills.values().filter(|kills| **kills > 0).count() < 4 {
        assert!(
            stats.databases < 40 + kills,
            "a plan is never killed during writes: {write_kills:?}"
        );
        let database = stats.databases;
        stats.databases += 1;
        let plan = Plan::new(seed, database);
        let mut rng = Rng::new(seed, (database << 32) + (1 << 31));
        // Left behind on a failure.
        let tmp = tempfile::Builder::new()
            .prefix(&format!("ethrex-kill-{seed}-{database}-"))
            .tempdir()
            .unwrap()
            .keep();
        let dir = tmp.join("datadir");
        let ledger = Ledger::new(tmp.join("ledger"));
        let before = stats.kills();
        for round in 0.. {
            let name = format!(
                "seed {seed} database {database} ({plan:?}) round {round} in {}",
                tmp.display()
            );
            let during_writes = stats.during_writes;
            let killed = random_kill::run_and_kill(
                &name,
                "random_kill_child",
                &[
                    (KILL_DIR, dir.display().to_string()),
                    (KILL_CHAINS, fixture_dir().display().to_string()),
                    (KILL_DATABASE, database.to_string()),
                    (KILL_ROUND, round.to_string()),
                ],
                &ledger,
                &mut rng,
                &mut boot,
                &mut stats,
            );
            *write_kills.entry(plan.name()).or_insert(0) += stats.during_writes - during_writes;
            let last = !killed || stats.kills() - before >= share;
            // The check seals the head, after which `A` cannot be left at the pivot any more.
            let before_reorg = matches!(plan, Plan::Reorg { .. })
                && ledger
                    .allowed()
                    .first()
                    .is_none_or(|(letter, _)| *letter == 'A');
            // Nothing is promised before the first start is over.
            if ledger.allowed().is_empty() || !(last || (!before_reorg && rng.below(5) == 0)) {
                if last {
                    break;
                }
                continue;
            }
            stats.full_checks += 1;
            let snapshot = Snapshot::open(&dir);
            let safe_finalized = snapshot.safe_finalized();
            if matches!(plan, Plan::Racing | Plan::Waiting) {
                // Recovery may move the head below the forkchoice update that set these.
                let possible = snapshot.latest()..=ledger.highest_attempt().max(snapshot.latest());
                let (safe, finalized) = safe_finalized;
                let at = |lag, value| possible.clone().any(|head| head.checked_sub(lag) == value);
                assert!(
                    at(SAFE_LAG, safe) && at(FINALIZED_LAG, finalized),
                    "{name}: safe and finalized {safe_finalized:?} on disk for a head in {possible:?}"
                );
            }
            drop(snapshot);
            let (store, blockchain) = reopen(&name, &dir, "after a random kill").await;
            let (branch, head) = assert_recovered(&name, &store, &chains, &ledger).await;
            assert_head(&name, &store, &chains, branch, head, safe_finalized).await;
            assert_eq!(integrity_report(&store), None, "{name}: integrity check");
            ledger.booted((letter(branch), head));
            if rng.below(2) == 0 {
                store.shutdown().await.unwrap();
            }
            drop(blockchain);
            drop(store);
            if last {
                break;
            }
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }
    eprintln!("random kills: seed {seed}: {stats:?}, during writes {write_kills:?}");
}
