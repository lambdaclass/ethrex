//! Crash-point matrix for the storage write path, in the spirit of geth's
//! `core/blockchain_repair_test.go`.
//!
//! Each row runs a workload (a chain shape) in a child process on a RocksDB datadir,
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
//! The abort models a process crash, not a power loss: the node writes with
//! `sync = false` and `use_fsync = false`, so a write that returned is in the operating
//! system's page cache, which survives the process but not the machine. See
//! [`ethrex_storage::failpoint`].
//!
//! Run one row by name with `CRASH_MATRIX_ONLY=<row>`.

#![cfg(feature = "rocksdb")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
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
    error::{ForkChoiceElement, InvalidForkChoice},
    fork_choice::{apply_fork_choice_with_deep_reorg, with_after_reorg_replay_hook},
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
            ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BODIES, CANONICAL_BLOCK_HASHES, CHAIN_DATA,
            HEADERS, MISC_VALUES, RECEIPTS_V3, STATE_HISTORY, STORAGE_FLATKEYVALUE, TABLES,
            TRANSACTION_LOCATIONS,
        },
    },
    backend::rocksdb::RocksDBBackend,
    failpoint::{self, CrashPoint, Trigger},
    integrity::IntegrityOptions,
    utils::ChainDataIndex,
};
use ethrex_trie::{EMPTY_TRIE_HASH, Trie};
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
/// Extra genesis accounts: more than the flat key-value generator's 10 000-entry
/// chunk, so generation writes a chunk that is not its last.
const FILLER_ACCOUNTS: u64 = 10_500;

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

/// `A` is canonical up to 140, with its state on disk at block 12; a forkchoice update
/// moves to `B`'s block 15, forking at block 5 below the state on disk, then `B` goes on.
const REORG_SHORT: Shape = Shape {
    setup: &[live(Branch::A, 1, 140, false), Step::StoreSideChain],
    workload: &[Step::DeepReorg { to: 15 }, live(Branch::B, 16, 20, false)],
    finalizes: false,
    finalize_after: false,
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
    finalizes: false,
    finalize_after: false,
};

/// As [`REORG_SHORT`], then `B` goes on to block 120 with safe and finalized moving
/// along: finality passes the pivot before the reconciliation commit (at block 134),
/// so the journal entries a restart needs must survive finality pruning.
const REORG_FINALIZING: Shape = Shape {
    setup: &[live(A, 1, 140, false), Step::StoreSideChain],
    workload: &[Step::DeepReorg { to: 15 }, live(B, 16, 120, true)],
    finalizes: true,
    finalize_after: true,
};

/// A full-sync batch of 300 blocks: layers commit by depth while the canonical head
/// stays at genesis until the batch ends.
const FULL_SYNC: Shape = Shape {
    setup: &[],
    workload: &[Step::Batch { from: 1, to: 300 }],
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
    /// The highest journaled block on disk, on `A`, which an interrupted full-sync batch
    /// is adopted at. It is read from the crashed datadir and must be within the bounds:
    /// which layer is the last to commit before the crash depends on how the persist
    /// worker grouped the blocks, as it does in production.
    JournalTip { min: BlockNumber, max: BlockNumber },
    /// The durable head on `A`: the forkchoice head, clamped to the flushed blocks. Read
    /// from the crashed datadir and required within the bounds: the forkchoice update can
    /// land while the persist worker is still flushing the last blocks, as in production.
    Durable { min: BlockNumber, max: BlockNumber },
}

/// One row of the matrix.
struct Case {
    name: &'static str,
    shape: &'static Shape,
    /// Abort when this point's trigger fires after `setup`.
    crash: (CrashPoint, Trigger),
    /// Block every thread that reaches this point, so later writes overtake it.
    stall: Option<CrashPoint>,
    /// Arm before the first boot instead of after `setup`.
    at_first_boot: bool,
    /// Crash again, when this point's trigger fires while the node boots on the crashed
    /// datadir.
    recovery_crash: Option<(CrashPoint, Trigger)>,
    head: Head,
    /// A known recovery bug: the row runs only with `--ignored`.
    known_bug: Option<&'static str>,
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
        at_first_boot: false,
        recovery_crash: None,
        head,
        known_bug: None,
    }
}

use Branch::{A, B};
use CrashPoint::*;
use Trigger::{AtBlock, Nth};

const fn first_boot(name: &'static str, point: CrashPoint, nth: u32) -> Case {
    Case {
        at_first_boot: true,
        ..case(name, &SHORT, point, Nth(nth), Head::At(A, 0))
    }
}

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
    // Flat key-value generation on the first boot: the clears, a chunk that is not the
    // last, and the last one.
    first_boot("short/flat-key-value-accounts-cleared", FlatKeyValueAccountsCleared, 1),
    first_boot("short/flat-key-value-storage-cleared", FlatKeyValueStorageCleared, 1),
    first_boot("short/flat-key-value-before-write", FlatKeyValueBeforeWrite, 1),
    first_boot("short/flat-key-value-after-write", FlatKeyValueAfterWrite, 1),
    first_boot("short/flat-key-value-last-before-write", FlatKeyValueBeforeWrite, 2),
    first_boot("short/flat-key-value-last-after-write", FlatKeyValueAfterWrite, 2),
    // Long chain: the state on disk trails the head by 128 blocks. Block 73's layer is
    // the first of the workload; it commits when forkchoice moves to block 201.
    case("long/trie-before-write", &LONG, TrieBeforeWrite, AtBlock(73), Head::At(A, 201)),
    case("long/trie-after-write", &LONG, TrieAfterWrite, AtBlock(73), Head::At(A, 201)),
    case("long/trie-after-write-75", &LONG, TrieAfterWrite, AtBlock(75), Head::At(A, 203)),
    case("long/block-data-after-write", &LONG, BlockDataAfterWrite, AtBlock(203), Head::At(A, 202)),
    case("long/forkchoice-before-write", &LONG, ForkchoiceBeforeWrite, AtBlock(203), Head::At(A, 202)),
    case("long/forkchoice-after-write", &LONG, ForkchoiceAfterWrite, AtBlock(203), Head::At(A, 203)),
    Case {
        stall: Some(BlockDataBeforeWrite),
        ..case("long/canonical-before-block-data", &LONG_STALLED, ForkchoiceAfterWrite, Nth(1), Head::At(A, 200))
    },
    // A second crash while startup replays the 128 blocks above the state on disk.
    // The replay commits by depth, so a 128-block gap commits no layer: the replay's
    // only writes are block data.
    Case {
        recovery_crash: Some((BlockDataBeforeWrite, Nth(64))),
        ..case("long/trie-after-write+replay-block-data-before-write", &LONG, TrieAfterWrite, AtBlock(73), Head::At(A, 201))
    },
    Case {
        recovery_crash: Some((BlockDataAfterWrite, Nth(5))),
        ..case("long/forkchoice-after-write+replay-block-data-after-write", &LONG, ForkchoiceAfterWrite, AtBlock(203), Head::At(A, 203))
    },
    // Deep reorg in flight.
    case("reorg/forkchoice-before-write", &REORG_SHORT, ForkchoiceBeforeWrite, AtBlock(15), Head::At(A, 140)),
    // The replayed side-chain blocks are below the flushed marker, so their flushes are
    // counted rather than matched by block.
    case("reorg/replay-block-data-after-write", &REORG_SHORT, BlockDataAfterWrite, Nth(3), Head::At(A, 140)),
    // The forkchoice update makes B canonical while the state on disk is still A's block
    // 12, above the pivot, until B's first layer commits (the reconciliation). Startup
    // unwinds the disk state to the pivot with the journal and re-executes B.
    case("reorg/forkchoice-after-write", &REORG_SHORT, ForkchoiceAfterWrite, AtBlock(15), Head::At(B, 15)),
    case("reorg/forkchoice-after-write-18", &REORG_SHORT, ForkchoiceAfterWrite, AtBlock(18), Head::At(B, 18)),
    case("reorg-long/forkchoice-after-write", &REORG_LONG, ForkchoiceAfterWrite, AtBlock(140), Head::At(B, 140)),
    case("reorg-finalizing/forkchoice-after-write", &REORG_FINALIZING, ForkchoiceAfterWrite, AtBlock(120), Head::At(B, 120)),
    // The reconciliation write itself.
    case("reorg-long/trie-before-write", &REORG_LONG, TrieBeforeWrite, Nth(1), Head::At(B, 140)),
    // Crashes during that recovery: while it re-executes B, and around the
    // reconciliation commit the re-execution reaches.
    Case {
        recovery_crash: Some((BlockDataAfterWrite, Nth(3))),
        ..case("reorg/forkchoice-after-write+replay-block-data-after-write", &REORG_SHORT, ForkchoiceAfterWrite, AtBlock(15), Head::At(B, 15))
    },
    Case {
        recovery_crash: Some((TrieBeforeWrite, Nth(1))),
        ..case("reorg-long/forkchoice-after-write+reconcile-before-write", &REORG_LONG, ForkchoiceAfterWrite, AtBlock(140), Head::At(B, 140))
    },
    Case {
        recovery_crash: Some((TrieAfterWrite, Nth(1))),
        ..case("reorg-long/forkchoice-after-write+reconcile-after-write", &REORG_LONG, ForkchoiceAfterWrite, AtBlock(140), Head::At(B, 140))
    },
    case("reorg-long/trie-after-write", &REORG_LONG, TrieAfterWrite, Nth(1), Head::At(B, 140)),
    // Full-sync batch: the canonical head stays at genesis while layers commit by depth,
    // so startup adopts the journaled block whose state is on disk.
    case("full-sync/trie-after-write", &FULL_SYNC, TrieAfterWrite, AtBlock(1), Head::JournalTip { min: 1, max: 3 }),
    case("full-sync/trie-after-write-50", &FULL_SYNC, TrieAfterWrite, AtBlock(50), Head::JournalTip { min: 50, max: 52 }),
    case("full-sync/trie-before-write-50", &FULL_SYNC, TrieBeforeWrite, AtBlock(50), Head::JournalTip { min: 47, max: 49 }),
    case("full-sync/block-data-after-write-200", &FULL_SYNC, BlockDataAfterWrite, AtBlock(200), Head::JournalTip { min: 60, max: 80 }),
    // The batch-end forkchoice update races the worker's commit of the last due layers.
    case("full-sync/forkchoice-before-write", &FULL_SYNC, ForkchoiceBeforeWrite, AtBlock(300), Head::JournalTip { min: 160, max: 172 }),
    case("full-sync/forkchoice-after-write", &FULL_SYNC, ForkchoiceAfterWrite, AtBlock(300), Head::Durable { min: 250, max: 300 }),
    // Crashes inside the adoption: after its forkchoice update, and around the marker
    // write that ends it.
    Case {
        recovery_crash: Some((ForkchoiceAfterWrite, Nth(1))),
        ..case("full-sync/trie-after-write-50+adopt-forkchoice-after-write", &FULL_SYNC, TrieAfterWrite, AtBlock(50), Head::JournalTip { min: 50, max: 52 })
    },
    Case {
        recovery_crash: Some((FlushedUptoBeforeWrite, Nth(1))),
        ..case("full-sync/trie-after-write-50+adopt-marker-before-write", &FULL_SYNC, TrieAfterWrite, AtBlock(50), Head::JournalTip { min: 50, max: 52 })
    },
    Case {
        recovery_crash: Some((FlushedUptoAfterWrite, Nth(1))),
        ..case("full-sync/trie-after-write-50+adopt-marker-after-write", &FULL_SYNC, TrieAfterWrite, AtBlock(50), Head::JournalTip { min: 50, max: 52 })
    },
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
        .env(failpoint::REPORT_ENV, &report_path)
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

struct Snapshot(RocksDBBackend);

impl Snapshot {
    fn open(dir: &Path) -> Snapshot {
        Snapshot(RocksDBBackend::open_read_only(dir).unwrap())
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

    fn journal_tip(&self) -> Option<BlockNumber> {
        let key = self
            .0
            .begin_read()
            .unwrap()
            .last_key(STATE_HISTORY)
            .unwrap()?;
        Some(BlockNumber::from_be_bytes(key.try_into().unwrap()))
    }

    fn disk_root(&self) -> H256 {
        match self.get(ACCOUNT_TRIE_NODES, &[]) {
            None => EMPTY_TRIE_HASH,
            Some(row) if row == [0x80] => EMPTY_TRIE_HASH,
            Some(row) => H256(keccak_hash(&row)),
        }
    }

    fn last_written(&self) -> String {
        hex::encode(self.get(MISC_VALUES, b"last_written").unwrap_or_default())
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

    fn is_empty(&self, table: &'static str) -> bool {
        self.0
            .begin_read()
            .unwrap()
            .first_key(table)
            .unwrap()
            .is_none()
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
        // One row holds them all: a version byte, their count, and each one.
        let receipts = self.get(RECEIPTS_V3, hash.as_bytes()).map_or(0, |row| {
            u32::from_be_bytes(row[1..5].try_into().unwrap()) as usize
        });
        assert_eq!(
            receipts,
            block.body.transactions.len(),
            "{name}: receipts of block {} on disk",
            block.header.number
        );
        for (index, tx) in block.body.transactions.iter().enumerate() {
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
            TrieBeforeWrite => {
                assert_eq!(
                    self.disk_root(),
                    report.hash("prev_root"),
                    "{what}: state root"
                );
            }
            TrieAfterWrite => {
                assert_eq!(self.disk_root(), report.hash("root"), "{what}: state root");
                if report.field("journaled") == "true" {
                    assert_eq!(self.journal_tip(), Some(report.block()), "{what}: journal");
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
            FlatKeyValueBeforeWrite => {
                assert_ne!(
                    self.last_written(),
                    report.field("frontier"),
                    "{what}: frontier"
                );
            }
            FlatKeyValueAfterWrite => {
                assert_eq!(
                    self.last_written(),
                    report.field("frontier"),
                    "{what}: frontier"
                );
            }
            FlatKeyValueAccountsCleared => {
                assert!(self.is_empty(ACCOUNT_FLATKEYVALUE), "{what}: flat accounts");
            }
            FlatKeyValueStorageCleared => {
                assert!(
                    self.is_empty(ACCOUNT_FLATKEYVALUE) && self.is_empty(STORAGE_FLATKEYVALUE),
                    "{what}: flat tables"
                );
            }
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

/// Rebuilds the state root at `root` from the account and storage leaves the store
/// serves for it, checking every storage root on the way.
fn assert_state_rebuilds_to(name: &str, store: &Store, root: H256) {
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
            "{name}: storage of account {hashed:?} rebuilds to another root"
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
        "{name}: the state the store serves at the head rebuilds to another root"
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
    let (branch, head) = match case.head {
        Head::At(branch, head) => (branch, head),
        Head::JournalTip { min, max } => {
            let tip = snapshot.journal_tip().expect("a journaled block");
            assert!(
                (min..=max).contains(&tip),
                "{}: journaled up to {tip}, expected {min}..={max}",
                case.name
            );
            (A, tip)
        }
        Head::Durable { min, max } => {
            let latest = snapshot.latest();
            let durable = snapshot.flushed().map_or(latest, |f| f.min(latest));
            assert!(
                (min..=max).contains(&durable),
                "{}: durable head {durable}, expected {min}..={max}",
                case.name
            );
            (A, durable)
        }
    };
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

/// Runs the rows whose name starts with `prefix`: the known bugs when `known_bugs`, the
/// others otherwise. `CRASH_MATRIX_ONLY` narrows them to one row.
async fn run_rows(prefix: &str, known_bugs: bool) {
    let only = std::env::var("CRASH_MATRIX_ONLY").ok();
    let mut ran = 0;
    for case in CASES.iter().filter(|c| c.name.starts_with(prefix)) {
        if case.known_bug.is_some() != known_bugs || only.as_ref().is_some_and(|o| o != case.name) {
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
        assert!(ran > 0 || known_bugs, "no rows match {prefix}");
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

// ---------------------------------------------------------------------------
// A deep reorg rejected once its replay is done.
// ---------------------------------------------------------------------------

/// A deep reorg that the forkchoice update rejects only after replaying it, here because
/// the finalized block it names was stored meanwhile on a third branch, publishes nothing:
/// the head stays `A`'s in memory and on disk, the overlay the replay ran on is dropped,
/// and the disk holds the rows it held before, among them the markers of `B`'s blocks as not
/// executed and the receipts that some of them had. The running node goes on from `A`'s head,
/// whose state only the layers the overlay replaced hold, and so does a node booted on the
/// database.
#[tokio::test(flavor = "multi_thread")]
async fn deep_reorg_rejected_after_its_replay_keeps_the_durable_head() {
    const NAME: &str = "reorg/rejected-after-replay";
    let chains = Chains::load(fixture_dir());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("datadir");
    let (store, blockchain) = boot(&dir).await;
    run_steps(&store, &blockchain, &chains, REORG_SHORT.setup).await;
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

    // `B`'s block 10 on a third branch, stored only once the replay onto `B` is done.
    let third_branch = BlockHeader {
        // Not the cached hash of `B`'s block.
        hash: Default::default(),
        extra_data: Bytes::from_static(b"third branch"),
        ..chains.block(B, 10).header.clone()
    };
    let third_hash = third_branch.hash();
    assert!(
        store
            .get_block_header_by_hash(third_hash)
            .unwrap()
            .is_none()
    );
    let overlay_after_replay = Arc::new(std::sync::Mutex::new(None));
    let seen = overlay_after_replay.clone();
    let result = with_after_reorg_replay_hook(
        move |store: &Store| {
            *seen.lock().unwrap() = Some(store.reorg_overlay_size_hint().unwrap());
            store
                .add_block_headers_sync(vec![third_branch.clone()])
                .unwrap();
        },
        apply_fork_choice_with_deep_reorg(
            &blockchain,
            chains.block(B, 15).hash(),
            H256::zero(),
            third_hash,
        ),
    )
    .await;
    assert!(
        matches!(
            result,
            Err(InvalidForkChoice::Disconnected(
                ForkChoiceElement::Head,
                ForkChoiceElement::Finalized
            ))
        ),
        "{NAME}: {result:?}"
    );
    let (entries, _) = overlay_after_replay
        .lock()
        .unwrap()
        .expect("the update replayed the reorg");
    assert!(entries > 0, "{NAME}: the replay ran without an overlay");
    assert_eq!(
        store.reorg_overlay_size_hint().unwrap(),
        (0, 0),
        "{NAME}: the overlay outlived the rejection"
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

    // Nothing of the replay is left on disk: only the header the hook stored is new.
    let rows_after = Snapshot::open(&dir).rows();
    let changed: Vec<String> = rows_before
        .keys()
        .chain(rows_after.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|row| rows_before.get(*row) != rows_after.get(*row))
        .filter(|(_, key)| *key != third_hash.encode_to_vec())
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
