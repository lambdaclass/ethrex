//! Offline database integrity checker.
//!
//! Recomputes the state root from what is actually stored and compares it with the
//! chain, the way geth's `snapshot verify-state`, reth's `db checksum` /
//! `repair-trie` and Nethermind's `VerifyTrie` do. Three independent checks run
//! against one consistent snapshot of the database:
//!
//! - **Chain** ([`IntegrityOptions::chain`]): every canonical block number in range
//!   maps to a stored header whose hash and number match, the parent links chain up,
//!   and the `block_numbers` index agrees. The head pointers are always checked:
//!   latest, safe, finalized and earliest are ordered and resolve to headers, and the
//!   state on disk belongs to a canonical block at or below the head (or to a
//!   journaled block above it), with the bodies needed to replay up to the head.
//! - **Trie** ([`IntegrityOptions::trie`]): walks the account trie from the state
//!   root, reads every node from disk, checks it hashes to the reference its parent
//!   holds, and reports references to nodes that are not stored. Every account's
//!   storage trie gets the same walk, and every code hash must resolve to stored
//!   bytecode that hashes back to it. When the flat key-value tables are on, every
//!   trie leaf is matched against its flat entry, and flat entries no leaf accounts
//!   for are reported too.
//! - **Flat** ([`IntegrityOptions::flat`]): rebuilds every storage root and the
//!   state root from the flat key-value tables alone, without reading a trie node,
//!   and compares them with the account values and the state root.
//!
//! ethrex stores a single version of the state, keyed by trie path. The state on
//! disk is normally a few blocks behind the head (the newest layers live in memory
//! and are re-executed on start), so the checker locates the block that state
//! belongs to instead of assuming it is the head.
//!
//! Everything streams: the trie walk holds one path of nodes per worker, the flat
//! pass holds one root-to-leaf stack per trie, and only the first
//! [`IntegrityOptions::max_problems`] problems are kept. Run it on a stopped node or
//! on a checkpoint copy of its datadir.

use std::{
    fmt,
    num::NonZeroUsize,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use ethrex_common::{
    H256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountState, BlockHeader},
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::decode::{RLPDecode, decode_bytes};
use ethrex_trie::{
    EMPTY_TRIE_HASH, Nibbles, Node, NodeHash, NodeRef,
    node::{BranchNode, ExtensionNode, LeafNode},
};
use lru::LruCache;
use tracing::info;

use crate::{
    api::{
        PrefixResult, StorageReadView,
        tables::{
            ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BLOCK_NUMBERS, BODIES,
            CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS, MISC_VALUES, SNAP_STATE, STATE_HISTORY,
            STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
        },
    },
    error::StoreError,
    journal::JournalEntry,
    layering::apply_prefix,
    store::{FLUSHED_UPTO_KEY, Store, chain_data_key, decode_block_number, root_of_row},
    trie::classify_trie_key,
    utils::ChainDataIndex,
};
/// Number of first-byte groups the trie walk is split into across workers.
const TRIE_GROUPS: usize = 256;
/// Code hashes remembered across workers, so shared bytecode is verified once.
const CODE_CACHE_ENTRIES: usize = 1 << 18;

/// Whether the checker verifies a table, and how or why not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableCoverage {
    /// Verified; the text says by which check.
    Checked(&'static str),
    /// Deliberately not verified; the text says why.
    NotChecked(&'static str),
}

/// Every table of [`crate::api::tables::TABLES`] with the checker's coverage of it.
///
/// A test asserts this lists exactly the tables the storage crate defines, so a new
/// table fails CI until someone decides whether the checker must verify it.
pub const TABLE_COVERAGE: &[(&str, TableCoverage)] = {
    use crate::api::tables::*;
    use TableCoverage::{Checked, NotChecked};
    &[
        (
            CHAIN_DATA,
            Checked("head pointers: latest, safe, finalized, earliest"),
        ),
        (
            ACCOUNT_CODES,
            Checked("trie: every code hash resolves to bytecode hashing to it"),
        ),
        (
            ACCOUNT_CODE_METADATA,
            NotChecked("derived cache of bytecode lengths, rebuilt from account_codes"),
        ),
        (
            BODIES,
            Checked("head: bodies of the blocks re-executed to rebuild the head state"),
        ),
        (
            BLOCK_NUMBERS,
            Checked("chain: every canonical hash maps back to its number"),
        ),
        (
            CANONICAL_BLOCK_HASHES,
            Checked("chain: every number in range has a canonical hash"),
        ),
        (
            HEADERS,
            Checked("chain: headers hash to their key, numbers and parent links agree"),
        ),
        (
            PENDING_BLOCKS,
            NotChecked("blocks received before their parent, not canonical data"),
        ),
        (
            TRANSACTION_LOCATIONS,
            NotChecked("lookup index over bodies; tooling/history_validator covers bodies"),
        ),
        (
            RECEIPTS_V2,
            NotChecked("receipt roots are re-derived by tooling/history_validator"),
        ),
        (
            SNAP_STATE,
            NotChecked("snap-sync checkpoints; their presence is only noted"),
        ),
        (
            INVALID_CHAINS,
            NotChecked("cache of known-bad block hashes"),
        ),
        (
            ACCOUNT_TRIE_NODES,
            Checked("trie: every node hash and reference from the state root"),
        ),
        (
            STORAGE_TRIE_NODES,
            Checked("trie: every node hash and reference from each storage root"),
        ),
        (
            FULLSYNC_HEADERS,
            NotChecked("scratch headers of an in-progress full sync"),
        ),
        (
            ACCOUNT_FLATKEYVALUE,
            Checked("flat: matched leaf by leaf, and the state root rebuilt from it"),
        ),
        (
            STORAGE_FLATKEYVALUE,
            Checked("flat: matched leaf by leaf, and every storage root rebuilt from it"),
        ),
        (
            MISC_VALUES,
            Checked("flat-key-value frontier and the flushed-blocks marker"),
        ),
        (
            EXECUTION_WITNESSES,
            NotChecked("optional cache of execution witnesses served over RPC"),
        ),
        (
            BLOCK_ACCESS_LISTS,
            NotChecked("optional cache of block access lists served over RPC"),
        ),
        (
            STATE_HISTORY,
            Checked("head: the newest entry, when the state is above the head"),
        ),
        (BAD_BLOCKS, NotChecked("debug list of rejected blocks")),
    ]
};

/// What to check and how. The default runs every check over the whole state.
#[derive(Debug, Clone)]
pub struct IntegrityOptions {
    /// Walk the account and storage tries, verifying every node hash, every
    /// reference and every bytecode.
    pub trie: bool,
    /// Use the flat key-value tables: match them leaf by leaf during the trie walk,
    /// and rebuild the storage roots and the state root from them alone.
    pub flat: bool,
    /// Scan the canonical chain: hashes, headers, numbers and parent links. The head
    /// pointers and the head state are checked either way.
    pub chain: bool,
    /// First block of the canonical-chain scan. Defaults to the earliest stored block.
    pub chain_from: Option<u64>,
    /// Skip storage tries and storage flat entries.
    pub accounts_only: bool,
    /// Restrict the trie walk to accounts whose hashed address is in this inclusive
    /// range. The flat root rebuild needs the whole state, so it is skipped when set.
    pub account_range: Option<(H256, H256)>,
    /// Problems kept in the report. All of them are counted.
    pub max_problems: usize,
    /// Threads for the trie walk and the flat rebuild.
    pub workers: usize,
    /// How often to log progress. `None` disables progress output.
    pub progress_interval: Option<Duration>,
}

impl Default for IntegrityOptions {
    fn default() -> Self {
        Self {
            trie: true,
            flat: true,
            chain: true,
            chain_from: None,
            accounts_only: false,
            account_range: None,
            max_problems: 100,
            workers: std::thread::available_parallelism()
                .map(NonZeroUsize::get)
                .unwrap_or(4)
                .min(16),
            progress_interval: Some(Duration::from_secs(10)),
        }
    }
}

/// The kind of inconsistency found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProblemKind {
    /// A node referenced by its parent is not stored.
    MissingNode,
    /// A stored node does not hash to the reference its parent holds.
    NodeHashMismatch,
    /// A stored node is not valid RLP for a trie node.
    UndecodableNode,
    /// A node decodes but its shape is impossible (a leaf at the wrong depth, ...).
    MalformedNode,
    /// An account leaf does not decode as an account.
    UndecodableAccount,
    /// An account's code hash has no stored bytecode.
    MissingCode,
    /// Stored bytecode does not hash to its key, or does not decode.
    CorruptCode,
    /// A trie leaf has no flat key-value entry, although the flat tables cover it.
    FlatMissingEntry,
    /// A flat key-value entry has no trie leaf, or belongs to no account.
    FlatExtraEntry,
    /// A flat key-value entry differs from its trie leaf.
    FlatValueMismatch,
    /// The storage root rebuilt from the flat storage entries differs from the account's.
    FlatStorageRootMismatch,
    /// The state root rebuilt from the flat account entries differs from the state root.
    FlatStateRootMismatch,
    /// A block number in the canonical range has no canonical hash.
    MissingCanonicalHash,
    /// A canonical hash has no stored header.
    MissingHeader,
    /// A stored header does not hash to its key, or does not decode.
    CorruptHeader,
    /// A header's number, or the `block_numbers` index, disagrees with the canonical number.
    BlockNumberMismatch,
    /// A canonical header's parent hash is not the canonical hash one block below.
    BrokenParentLink,
    /// A block that must be re-executed to rebuild the head state has no stored body.
    MissingBody,
    /// The latest/safe/finalized/earliest pointers are missing, unordered or dangling.
    HeadPointer,
    /// The state on disk belongs to no canonical block the node can start from.
    HeadStateUnavailable,
    /// The backend failed to read a value.
    ReadError,
}

/// Where a problem was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// A node of the account trie, by nibble path.
    AccountTrie { path: Vec<u8> },
    /// A node of an account's storage trie, by nibble path within that trie.
    StorageTrie { account: H256, path: Vec<u8> },
    /// An account, by hashed address.
    Account { account: H256 },
    /// A storage slot, by hashed address and hashed slot.
    StorageSlot { account: H256, slot: H256 },
    /// A bytecode, by code hash.
    Code { code_hash: H256 },
    /// A block, by number.
    Block { number: u64 },
    /// The database as a whole (head pointers, state root).
    Database,
}

/// One inconsistency, with where it is and the hashes involved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub kind: ProblemKind,
    pub location: Location,
    /// The hash the referencing side expects, when there is one.
    pub expected: Option<H256>,
    /// The hash actually found, when there is one.
    pub found: Option<H256>,
    pub detail: String,
}

/// Where the state on disk sits relative to the head.
#[derive(Debug, Clone, Default)]
pub struct HeadSummary {
    /// `LatestBlockNumber` as stored.
    pub latest: Option<u64>,
    /// The head the node starts from: `min(latest, flushed_upto)` when the marker exists.
    pub durable_head: Option<u64>,
    pub safe: Option<u64>,
    pub finalized: Option<u64>,
    pub earliest: Option<u64>,
    /// Hash of the account-trie root node stored on disk.
    pub disk_state_root: H256,
    /// The canonical block whose state root is the one on disk.
    pub state_block: Option<u64>,
    /// The root the trie walk and the flat rebuild are compared against.
    pub expected_state_root: H256,
}

/// What the checks covered.
#[derive(Debug, Clone, Default)]
pub struct IntegrityStats {
    pub accounts: u64,
    pub storage_slots: u64,
    pub account_trie_nodes: u64,
    pub storage_trie_nodes: u64,
    pub codes_verified: u64,
    pub flat_accounts: u64,
    pub flat_storage_slots: u64,
    pub blocks_checked: u64,
}

/// The outcome of [`Store::check_integrity`].
#[derive(Debug, Clone, Default)]
pub struct IntegrityReport {
    /// The first [`IntegrityOptions::max_problems`] problems, in discovery order.
    pub problems: Vec<Problem>,
    /// Every problem found, including those not kept.
    pub total_problems: u64,
    /// Remarks that are not failures (checks skipped and why, replay gap, ...).
    pub notes: Vec<String>,
    pub head: HeadSummary,
    pub stats: IntegrityStats,
    /// Wall time per check.
    pub timings: Vec<(&'static str, Duration)>,
}

impl IntegrityReport {
    /// Whether no problem was found.
    pub fn is_consistent(&self) -> bool {
        self.total_problems == 0
    }

    /// Whether a kept problem has this kind.
    pub fn has(&self, kind: ProblemKind) -> bool {
        self.problems.iter().any(|p| p.kind == kind)
    }
}

impl Store {
    /// Checks the database for internal consistency; see the [module docs](crate::integrity).
    ///
    /// Reads the disk only, through one snapshot: state held in the in-memory layer
    /// cache is not consulted, so call it on a store that was just opened (a stopped
    /// node's datadir, or a test that reopens after a simulated crash). Returns `Err`
    /// only when the check itself cannot run; inconsistencies are in the report.
    pub fn check_integrity(&self, opts: &IntegrityOptions) -> Result<IntegrityReport, StoreError> {
        let view = self.backend_for_integrity().begin_snapshot_read()?;
        check_view(view.as_ref(), opts)
    }
}

/// Runs the checks against one read view. See [`Store::check_integrity`].
pub fn check_view(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
) -> Result<IntegrityReport, StoreError> {
    let sink = Sink::new(opts.max_problems);
    let mut report = IntegrityReport::default();
    let counters = Counters::default();

    let started = Instant::now();
    let head = check_head(view, opts, &sink, &mut report.notes)?;
    if opts.chain {
        check_chain(view, opts, &head, &sink, &counters, &mut report.notes)?;
    }
    report.timings.push(("chain", started.elapsed()));

    let frontier = view.get(MISC_VALUES, b"last_written")?.unwrap_or_default();
    let flat_complete = frontier == [0xff];
    if opts.flat {
        if frontier.is_empty() {
            report
                .notes
                .push("flat key-value tables were never generated; flat checks skipped".into());
        } else if !flat_complete {
            report.notes.push(format!(
                "flat key-value generation is in progress (frontier {}); only covered keys are \
                 compared and the flat root rebuild is skipped",
                nibble_string(&frontier)
            ));
        }
    }
    if view.get(SNAP_STATE, &[])?.is_some() || view.first_key(SNAP_STATE)?.is_some() {
        report.notes.push(
            "snap-sync checkpoints are present: if a sync is in progress the state is \
             incomplete and missing nodes are expected"
                .into(),
        );
    }

    if opts.trie {
        let started = Instant::now();
        let flat_frontier = (opts.flat && !frontier.is_empty()).then_some(frontier.as_slice());
        walk_tries(
            view,
            opts,
            head.expected_state_root,
            flat_frontier,
            &sink,
            &counters,
        );
        report.timings.push(("trie", started.elapsed()));
    }

    if opts.flat && flat_complete {
        if opts.account_range.is_some() {
            report
                .notes
                .push("an account range is set; flat root rebuild skipped".into());
        } else {
            let started = Instant::now();
            rebuild_flat_roots(view, opts, head.expected_state_root, &sink, &counters);
            report.timings.push(("flat", started.elapsed()));
        }
    }

    report.head = head;
    report.stats = counters.snapshot();
    let (problems, total) = sink.finish();
    report.problems = problems;
    report.total_problems = total;
    Ok(report)
}

// ---------------------------------------------------------------------------
// Problem collection and counters
// ---------------------------------------------------------------------------

struct Sink {
    max: usize,
    total: AtomicU64,
    kept: Mutex<Vec<Problem>>,
}

impl Sink {
    fn new(max: usize) -> Self {
        Self {
            max,
            total: AtomicU64::new(0),
            kept: Mutex::new(Vec::new()),
        }
    }

    fn report(
        &self,
        kind: ProblemKind,
        location: Location,
        expected: Option<H256>,
        found: Option<H256>,
        detail: impl Into<String>,
    ) {
        self.total.fetch_add(1, Ordering::Relaxed);
        let mut kept = self.kept.lock().unwrap_or_else(|p| p.into_inner());
        if kept.len() < self.max {
            kept.push(Problem {
                kind,
                location,
                expected,
                found,
                detail: detail.into(),
            });
        }
    }

    fn read_error(&self, location: Location, err: &StoreError) {
        self.report(
            ProblemKind::ReadError,
            location,
            None,
            None,
            err.to_string(),
        );
    }

    fn finish(self) -> (Vec<Problem>, u64) {
        let total = self.total.load(Ordering::Relaxed);
        let kept = self.kept.into_inner().unwrap_or_else(|p| p.into_inner());
        (kept, total)
    }
}

#[derive(Default)]
struct Counters {
    accounts: AtomicU64,
    storage_slots: AtomicU64,
    account_trie_nodes: AtomicU64,
    storage_trie_nodes: AtomicU64,
    codes_verified: AtomicU64,
    flat_accounts: AtomicU64,
    flat_storage_slots: AtomicU64,
    blocks_checked: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> IntegrityStats {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        IntegrityStats {
            accounts: get(&self.accounts),
            storage_slots: get(&self.storage_slots),
            account_trie_nodes: get(&self.account_trie_nodes),
            storage_trie_nodes: get(&self.storage_trie_nodes),
            codes_verified: get(&self.codes_verified),
            flat_accounts: get(&self.flat_accounts),
            flat_storage_slots: get(&self.flat_storage_slots),
            blocks_checked: get(&self.blocks_checked),
        }
    }
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Runs `jobs` work items on `workers` threads, logging progress while they run.
fn run_parallel<F>(
    label: &str,
    jobs: usize,
    workers: usize,
    opts: &IntegrityOptions,
    counters: &Counters,
    job: F,
) where
    F: Fn(usize) + Sync,
{
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let finished = AtomicBool::new(false);
    let started = Instant::now();
    let (next, done, finished, job) = (&next, &done, &finished, &job);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..workers.clamp(1, jobs.max(1)) {
            handles.push(scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= jobs {
                        break;
                    }
                    job(index);
                    done.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        if let Some(interval) = opts.progress_interval {
            scope.spawn(move || {
                let mut last = Instant::now();
                while !finished.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    if last.elapsed() < interval {
                        continue;
                    }
                    last = Instant::now();
                    let s = counters.snapshot();
                    info!(
                        "{label}: {}/{jobs} groups, {} accounts, {} slots, {} account nodes, \
                         {} storage nodes, {} flat accounts, {} flat slots, {:.0}s",
                        done.load(Ordering::Relaxed),
                        s.accounts,
                        s.storage_slots,
                        s.account_trie_nodes,
                        s.storage_trie_nodes,
                        s.flat_accounts,
                        s.flat_storage_slots,
                        started.elapsed().as_secs_f64(),
                    );
                }
            });
        }
        for handle in handles {
            let _ = handle.join();
        }
        finished.store(true, Ordering::Relaxed);
    });
}

// ---------------------------------------------------------------------------
// Head pointers and chain
// ---------------------------------------------------------------------------

fn chain_number(
    view: &dyn StorageReadView,
    index: ChainDataIndex,
    sink: &Sink,
) -> Result<Option<u64>, StoreError> {
    let Some(bytes) = view.get(CHAIN_DATA, &chain_data_key(index))? else {
        return Ok(None);
    };
    let number = decode_block_number(bytes).ok();
    if number.is_none() {
        sink.report(
            ProblemKind::HeadPointer,
            Location::Database,
            None,
            None,
            format!("chain data {index:?} is not an 8-byte block number"),
        );
    }
    Ok(number)
}

fn canonical_hash(view: &dyn StorageReadView, number: u64) -> Result<Option<H256>, StoreError> {
    view.get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
        .map(|bytes| H256::decode(&bytes).map_err(StoreError::from))
        .transpose()
}

/// Reads the header stored under `hash`, checking it hashes back to `hash`.
fn stored_header(
    view: &dyn StorageReadView,
    hash: H256,
) -> Result<Option<Result<BlockHeader, String>>, StoreError> {
    let key = ethrex_rlp::encode::RLPEncode::encode_to_vec(&hash);
    let Some(raw) = view.get(HEADERS, &key)? else {
        return Ok(None);
    };
    let actual = H256(keccak_hash(&raw));
    if actual != hash {
        return Ok(Some(Err(format!("header bytes hash to {actual:#x}"))));
    }
    Ok(Some(
        BlockHeader::decode(&raw).map_err(|e| format!("header does not decode: {e}")),
    ))
}

fn canonical_header(
    view: &dyn StorageReadView,
    number: u64,
) -> Result<Option<BlockHeader>, StoreError> {
    let Some(hash) = canonical_hash(view, number)? else {
        return Ok(None);
    };
    Ok(stored_header(view, hash)?.and_then(Result::ok))
}

/// Checks the head pointers and finds the block the state on disk belongs to.
fn check_head(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    sink: &Sink,
    notes: &mut Vec<String>,
) -> Result<HeadSummary, StoreError> {
    let latest = chain_number(view, ChainDataIndex::LatestBlockNumber, sink)?;
    let safe = chain_number(view, ChainDataIndex::SafeBlockNumber, sink)?;
    let finalized = chain_number(view, ChainDataIndex::FinalizedBlockNumber, sink)?;
    let earliest = chain_number(view, ChainDataIndex::EarliestBlockNumber, sink)?;
    let flushed = view
        .get(MISC_VALUES, FLUSHED_UPTO_KEY)?
        .and_then(|b| decode_block_number(b).ok());

    // The root the node itself derives for the state on disk.
    let disk_row = view.get(ACCOUNT_TRIE_NODES, &[])?;
    let disk_state_root = match root_of_row(disk_row.as_deref()) {
        Ok(root) => root,
        Err(e) => {
            sink.report(
                ProblemKind::UndecodableNode,
                Location::AccountTrie { path: Vec::new() },
                None,
                None,
                format!("state root node does not decode: {e}"),
            );
            disk_row
                .as_deref()
                .map_or(EMPTY_TRIE_HASH, |raw| H256(keccak_hash(raw)))
        }
    };
    let mut summary = HeadSummary {
        latest,
        safe,
        finalized,
        earliest,
        disk_state_root,
        expected_state_root: disk_state_root,
        ..Default::default()
    };

    let Some(latest) = latest else {
        sink.report(
            ProblemKind::HeadPointer,
            Location::Database,
            None,
            None,
            "no latest block number is stored",
        );
        return Ok(summary);
    };

    for (name, pointer) in [("safe", safe), ("finalized", finalized)] {
        if let Some(n) = pointer {
            if n > latest {
                sink.report(
                    ProblemKind::HeadPointer,
                    Location::Block { number: n },
                    None,
                    None,
                    format!("{name} block {n} is above the latest block {latest}"),
                );
            } else if canonical_header(view, n)?.is_none() {
                sink.report(
                    ProblemKind::HeadPointer,
                    Location::Block { number: n },
                    None,
                    None,
                    format!("{name} block {n} has no canonical header"),
                );
            }
        }
    }
    if let (Some(s), Some(f)) = (safe, finalized)
        && f > s
    {
        sink.report(
            ProblemKind::HeadPointer,
            Location::Block { number: f },
            None,
            None,
            format!("finalized block {f} is above the safe block {s}"),
        );
    }
    if let Some(e) = earliest
        && e > latest
    {
        sink.report(
            ProblemKind::HeadPointer,
            Location::Block { number: e },
            None,
            None,
            format!("earliest block {e} is above the latest block {latest}"),
        );
    }

    // The node starts from `min(latest, flushed_upto)` and walks down to the highest
    // height whose canonical header is on disk (see `anchor_to_durable_head`).
    let mut durable = flushed.map_or(latest, |f| f.min(latest));
    if durable < latest {
        notes.push(format!(
            "latest block {latest} is above the flushed marker {durable}; the node restarts \
             from {durable} and the consensus client re-sends the rest"
        ));
    }
    let floor = earliest.unwrap_or(0);
    let mut head_header = canonical_header(view, durable)?;
    while head_header.is_none() && flushed.is_some() && durable > floor {
        durable -= 1;
        head_header = canonical_header(view, durable)?;
    }
    let Some(head_header) = head_header else {
        sink.report(
            ProblemKind::HeadPointer,
            Location::Block { number: durable },
            None,
            None,
            format!("head block {durable} has no canonical header"),
        );
        return Ok(summary);
    };
    summary.durable_head = Some(durable);

    // A full-sync batch interrupted before its forkchoice update leaves the state of a
    // journaled block above the head on disk; the node adopts it on start.
    if let Some(key) = view.last_key(STATE_HISTORY)?
        && let Ok(bytes) = <[u8; 8]>::try_from(key.as_slice())
    {
        let journaled = u64::from_be_bytes(bytes);
        if journaled > durable
            && let Some(entry) = view.get(STATE_HISTORY, &key)?
            && let Ok(hash) = JournalEntry::decode_block_hash(&entry)
            && let Some(Ok(header)) = stored_header(view, hash)?
            && header.state_root == disk_state_root
        {
            notes.push(format!(
                "the state on disk belongs to journaled block {journaled}, above head {durable} \
                 (interrupted full-sync batch); the node adopts it on start"
            ));
            summary.state_block = Some(journaled);
            summary.expected_state_root = disk_state_root;
            return Ok(summary);
        }
    }

    // Otherwise the state belongs to the head or to an ancestor the node re-executes from.
    let mut number = durable;
    let mut header = head_header.clone();
    let found = loop {
        if header.state_root == disk_state_root {
            break Some(number);
        }
        if number <= floor {
            break None;
        }
        number -= 1;
        match canonical_header(view, number)? {
            Some(h) => header = h,
            None => break None,
        }
    };

    match found {
        Some(n) => {
            summary.state_block = Some(n);
            summary.expected_state_root = disk_state_root;
            if n < durable {
                notes.push(format!(
                    "the state on disk belongs to block {n}; the node re-executes blocks {}..={durable} on start",
                    n + 1
                ));
                for m in n + 1..=durable {
                    let Some(hash) = canonical_hash(view, m)? else {
                        continue; // reported by the chain scan
                    };
                    let key = ethrex_rlp::encode::RLPEncode::encode_to_vec(&hash);
                    if view.get(BODIES, &key)?.is_none() {
                        sink.report(
                            ProblemKind::MissingBody,
                            Location::Block { number: m },
                            Some(hash),
                            None,
                            "block must be re-executed to rebuild the head state but has no body",
                        );
                    }
                }
            }
        }
        None => {
            sink.report(
                ProblemKind::HeadStateUnavailable,
                Location::Database,
                Some(head_header.state_root),
                Some(disk_state_root),
                format!(
                    "the state on disk matches no canonical block between {floor} and head \
                     {durable}; the node cannot rebuild the head state"
                ),
            );
            summary.expected_state_root = head_header.state_root;
        }
    }
    if !opts.chain {
        notes.push("canonical chain scan skipped".into());
    }
    Ok(summary)
}

/// Scans the canonical chain from `chain_from` (or the earliest block) to the latest.
fn check_chain(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    head: &HeadSummary,
    sink: &Sink,
    counters: &Counters,
    notes: &mut Vec<String>,
) -> Result<(), StoreError> {
    let Some(latest) = head.latest else {
        return Ok(());
    };
    let from = opts.chain_from.or(head.earliest).unwrap_or(0);
    notes.push(format!(
        "canonical chain scanned over blocks {from}..={latest}"
    ));
    let started = Instant::now();
    let mut last_log = Instant::now();
    let mut parent: Option<H256> = None;
    for number in from..=latest {
        bump(&counters.blocks_checked);
        if let Some(interval) = opts.progress_interval
            && last_log.elapsed() >= interval
        {
            last_log = Instant::now();
            info!(
                "chain: block {number}/{latest}, {:.0}s",
                started.elapsed().as_secs_f64()
            );
        }
        let location = Location::Block { number };
        let hash = match canonical_hash(view, number) {
            Ok(Some(hash)) => hash,
            Ok(None) => {
                sink.report(
                    ProblemKind::MissingCanonicalHash,
                    location,
                    None,
                    None,
                    "no canonical hash",
                );
                parent = None;
                continue;
            }
            Err(e) => {
                sink.read_error(location, &e);
                parent = None;
                continue;
            }
        };
        match stored_header(view, hash)? {
            None => sink.report(
                ProblemKind::MissingHeader,
                location.clone(),
                Some(hash),
                None,
                "canonical hash has no header",
            ),
            Some(Err(detail)) => sink.report(
                ProblemKind::CorruptHeader,
                location.clone(),
                Some(hash),
                None,
                detail,
            ),
            Some(Ok(header)) => {
                if header.number != number {
                    sink.report(
                        ProblemKind::BlockNumberMismatch,
                        location.clone(),
                        Some(hash),
                        None,
                        format!("header says block {}", header.number),
                    );
                }
                if let Some(parent) = parent
                    && header.parent_hash != parent
                {
                    sink.report(
                        ProblemKind::BrokenParentLink,
                        location.clone(),
                        Some(parent),
                        Some(header.parent_hash),
                        "parent hash is not the canonical hash of the block below",
                    );
                }
            }
        }
        let key = ethrex_rlp::encode::RLPEncode::encode_to_vec(&hash);
        match view
            .get(BLOCK_NUMBERS, &key)?
            .map(|b| decode_block_number(b).ok())
        {
            Some(Some(n)) if n == number => {}
            other => sink.report(
                ProblemKind::BlockNumberMismatch,
                location,
                Some(hash),
                None,
                match other {
                    None => "block hash has no block_numbers entry".to_string(),
                    Some(Some(n)) => format!("block_numbers maps the hash to {n}"),
                    Some(None) => "block_numbers entry is not an 8-byte number".to_string(),
                },
            ),
        }
        parent = Some(hash);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Flat key-value cursors
// ---------------------------------------------------------------------------

/// A flat key-value entry: nibble-path key and value.
type FlatEntry = (Box<[u8]>, Box<[u8]>);

/// A forward cursor over one flat key-value table, restricted to account keys
/// (first 64 nibbles) at or below `end`, that compares itself with the trie leaves
/// visited in the same order.
struct FlatCursor<'v> {
    iter: Box<dyn Iterator<Item = PrefixResult> + 'v>,
    current: Option<FlatEntry>,
    table: &'static str,
    /// Raw `last_written` marker: keys at or below it are generated (`[0xff]` = all).
    frontier: &'v [u8],
    end: [u8; 64],
}

impl<'v> FlatCursor<'v> {
    fn new(
        view: &'v dyn StorageReadView,
        table: &'static str,
        start: &[u8],
        end: [u8; 64],
        frontier: &'v [u8],
        sink: &Sink,
    ) -> Option<Self> {
        let iter = match view.prefix_iterator(table, start) {
            Ok(iter) => iter,
            Err(e) => {
                sink.read_error(Location::Database, &e);
                return None;
            }
        };
        let mut cursor = Self {
            iter,
            current: None,
            table,
            frontier,
            end,
        };
        cursor.advance(sink);
        Some(cursor)
    }

    fn advance(&mut self, sink: &Sink) {
        self.current = None;
        for item in self.iter.by_ref() {
            match item {
                Ok((key, value)) => {
                    let account = key.get(..64).unwrap_or(&key);
                    if account > self.end.as_slice() {
                        return;
                    }
                    if value.is_empty() {
                        continue; // tombstone
                    }
                    self.current = Some((key, value));
                    return;
                }
                Err(e) => {
                    sink.read_error(Location::Database, &e);
                    return;
                }
            }
        }
    }

    fn covered(&self, key: &[u8]) -> bool {
        key <= self.frontier
    }

    fn report_extra(&self, key: &[u8], sink: &Sink) {
        if !self.covered(key) {
            return;
        }
        let location = flat_location(key);
        let detail = if self.table == STORAGE_FLATKEYVALUE {
            "flat storage entry has no storage trie leaf"
        } else {
            "flat account entry has no account trie leaf"
        };
        sink.report(ProblemKind::FlatExtraEntry, location, None, None, detail);
    }

    /// Reports and drops entries below `key`.
    fn skip_below(&mut self, key: &[u8], sink: &Sink) {
        while let Some((k, _)) = &self.current {
            if k.as_ref() >= key {
                return;
            }
            self.report_extra(&k.clone(), sink);
            self.advance(sink);
        }
    }

    /// Matches the trie leaf at `key` with value `value`.
    fn match_leaf(&mut self, key: &[u8], value: &[u8], sink: &Sink) {
        self.skip_below(key, sink);
        if let Some((k, v)) = &self.current
            && k.as_ref() == key
        {
            if v.as_ref() != value {
                sink.report(
                    ProblemKind::FlatValueMismatch,
                    flat_location(key),
                    Some(H256(keccak_hash(value))),
                    Some(H256(keccak_hash(v))),
                    "flat entry differs from the trie leaf (hashes are of the values)",
                );
            }
            self.advance(sink);
            return;
        }
        if self.covered(key) {
            sink.report(
                ProblemKind::FlatMissingEntry,
                flat_location(key),
                Some(H256(keccak_hash(value))),
                None,
                "trie leaf has no flat entry",
            );
        }
    }

    /// Drops, without reporting, the entries under a subtree that could not be walked.
    fn skip_prefix(&mut self, prefix: &[u8], sink: &Sink) {
        self.skip_below(prefix, sink);
        while let Some((k, _)) = &self.current {
            if !k.starts_with(prefix) {
                return;
            }
            self.advance(sink);
        }
    }

    /// Reports every remaining entry.
    fn drain(&mut self, sink: &Sink) {
        while let Some((k, _)) = &self.current {
            self.report_extra(&k.clone(), sink);
            self.advance(sink);
        }
    }
}

/// The hash whose nibbles start `nibbles` (zero-padded when shorter).
fn hash_from_nibbles(nibbles: &[u8]) -> H256 {
    let mut hex: Vec<u8> = nibbles.iter().copied().take(64).collect();
    hex.resize(64, 0);
    let bytes = Nibbles::from_hex(hex).to_bytes();
    H256::from_slice(bytes.get(..32).unwrap_or(&[0u8; 32]))
}

/// The nibbles of a hashed key, without the leaf flag.
fn nibbles_of(hash: H256) -> [u8; 64] {
    let mut out = [0u8; 64];
    let nibbles = Nibbles::from_bytes(hash.as_bytes());
    for (o, n) in out.iter_mut().zip(nibbles.as_ref()) {
        *o = *n;
    }
    out
}

/// The key prefix that places `account`'s storage trie and flat storage entries.
fn storage_prefix(account: H256) -> Vec<u8> {
    apply_prefix(Some(account), Nibbles::default()).into_vec()
}

/// Whether a full key (path plus leaf partial) is a leaf key of its kind of trie,
/// as the storage layer classifies keys.
fn is_leaf_key(kind: &TrieKind, key_len: usize) -> bool {
    match kind {
        TrieKind::Account => classify_trie_key(key_len) == (true, true),
        TrieKind::Storage { prefix, .. } => {
            classify_trie_key(prefix.len().saturating_add(key_len)) == (true, false)
        }
    }
}

fn flat_location(key: &[u8]) -> Location {
    let account = hash_from_nibbles(key.get(..64).unwrap_or(key));
    match key.get(storage_prefix(account).len()..) {
        Some(slot) if !slot.is_empty() => Location::StorageSlot {
            account,
            slot: hash_from_nibbles(slot),
        },
        _ => Location::Account { account },
    }
}

fn nibble_string(nibbles: &[u8]) -> String {
    if nibbles == [0xff] {
        return "complete".into();
    }
    let digits: String = nibbles
        .iter()
        .filter(|&&n| n < 16)
        .map(|&n| char::from_digit(u32::from(n), 16).unwrap_or('?'))
        .collect();
    format!("0x{digits}")
}

// ---------------------------------------------------------------------------
// Trie walk
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum TrieKind {
    Account,
    Storage { account: H256, prefix: Vec<u8> },
}

impl TrieKind {
    fn location(&self, path: &[u8]) -> Location {
        match self {
            TrieKind::Account => Location::AccountTrie {
                path: path.to_vec(),
            },
            TrieKind::Storage { account, .. } => Location::StorageTrie {
                account: *account,
                path: path.to_vec(),
            },
        }
    }
}

struct TrieWalker<'v, 's> {
    view: &'v dyn StorageReadView,
    opts: &'s IntegrityOptions,
    sink: &'s Sink,
    counters: &'s Counters,
    start: [u8; 64],
    end: [u8; 64],
    accounts_flat: Option<FlatCursor<'v>>,
    storage_flat: Option<FlatCursor<'v>>,
    code_cache: &'s Mutex<LruCache<H256, ()>>,
    buf: Vec<u8>,
}

impl TrieWalker<'_, '_> {
    /// Whether the subtree at `path` can hold an account key in `[start, end]`.
    fn in_range(&self, path: &[u8]) -> bool {
        let n = path.len().min(64);
        let p = &path[..n];
        p >= &self.start[..n] && p <= &self.end[..n]
    }

    fn skip_subtree(&mut self, kind: &TrieKind, path: &[u8]) {
        match kind {
            TrieKind::Account => {
                if let Some(c) = self.accounts_flat.as_mut() {
                    c.skip_prefix(path, self.sink);
                }
                if let Some(c) = self.storage_flat.as_mut() {
                    c.skip_prefix(path, self.sink);
                }
            }
            TrieKind::Storage { prefix, .. } => {
                if let Some(c) = self.storage_flat.as_mut() {
                    let mut full = prefix.clone();
                    full.extend_from_slice(path);
                    c.skip_prefix(&full, self.sink);
                }
            }
        }
    }

    /// Reads the node at `path` and checks it against `expected`. `None` when the
    /// subtree cannot be walked (the problem is already reported).
    fn load(
        &mut self,
        kind: &TrieKind,
        path: &[u8],
        expected: NodeHash,
        is_root: bool,
    ) -> Option<Node> {
        if let NodeHash::Inline(_) = expected {
            return match Node::decode(expected.as_ref()) {
                Ok(node) => Some(node),
                Err(e) => {
                    self.sink.report(
                        ProblemKind::UndecodableNode,
                        kind.location(path),
                        None,
                        None,
                        format!("embedded node does not decode: {e}"),
                    );
                    None
                }
            };
        }
        let (table, counter) = match kind {
            TrieKind::Account => (ACCOUNT_TRIE_NODES, &self.counters.account_trie_nodes),
            TrieKind::Storage { .. } => (STORAGE_TRIE_NODES, &self.counters.storage_trie_nodes),
        };
        self.buf.clear();
        if let TrieKind::Storage { prefix, .. } = kind {
            self.buf.extend_from_slice(prefix);
        }
        self.buf.extend_from_slice(path);
        // Every worker group re-reads the two top levels of the account trie; count
        // each of those nodes once, in the first group that reaches it.
        let owned = match kind {
            TrieKind::Account => self
                .start
                .get(path.len()..2)
                .is_none_or(|rest| rest.iter().all(|&n| n == 0)),
            TrieKind::Storage { .. } => true,
        };
        if owned {
            bump(counter);
        }
        let expected_hash = expected.finalize(&NativeCrypto);
        let raw = match self.view.get(table, &self.buf) {
            Ok(Some(raw)) if !raw.is_empty() => raw,
            Ok(_) => {
                self.sink.report(
                    ProblemKind::MissingNode,
                    kind.location(path),
                    Some(expected_hash),
                    None,
                    "referenced node is not stored",
                );
                return None;
            }
            Err(e) => {
                self.sink.read_error(kind.location(path), &e);
                return None;
            }
        };
        let matches = if is_root {
            H256(keccak_hash(&raw)) == expected_hash
        } else {
            NodeHash::from_encoded(&raw, &NativeCrypto) == expected
        };
        if !matches {
            self.sink.report(
                ProblemKind::NodeHashMismatch,
                kind.location(path),
                Some(expected_hash),
                Some(H256(keccak_hash(&raw))),
                "stored node does not hash to its parent's reference",
            );
            return None;
        }
        match Node::decode(&raw) {
            Ok(node) => Some(node),
            Err(e) => {
                self.sink.report(
                    ProblemKind::UndecodableNode,
                    kind.location(path),
                    Some(expected_hash),
                    None,
                    format!("node does not decode: {e}"),
                );
                None
            }
        }
    }

    /// Walks the trie of `kind` from `root`, depth first in key order.
    fn walk(&mut self, kind: TrieKind, root: H256) {
        if root == EMPTY_TRIE_HASH {
            return;
        }
        let mut stack: Vec<(Vec<u8>, NodeHash, bool)> = vec![(Vec::new(), root.into(), true)];
        while let Some((path, expected, is_root)) = stack.pop() {
            if matches!(kind, TrieKind::Account) && !self.in_range(&path) {
                continue;
            }
            let Some(node) = self.load(&kind, &path, expected, is_root) else {
                self.skip_subtree(&kind, &path);
                continue;
            };
            match node {
                Node::Branch(branch) => {
                    if path.len() >= 64 {
                        self.malformed(&kind, &path, "branch node below the key length");
                        self.skip_subtree(&kind, &path);
                        continue;
                    }
                    for (i, child) in branch.choices.iter().enumerate().rev() {
                        let NodeRef::Hash(hash) = child else {
                            continue;
                        };
                        if hash.is_valid() {
                            let mut child_path = path.clone();
                            child_path.push(i as u8);
                            stack.push((child_path, *hash, false));
                        }
                    }
                }
                Node::Extension(ext) => {
                    let NodeRef::Hash(hash) = ext.child else {
                        continue;
                    };
                    let mut child_path = path.clone();
                    child_path.extend_from_slice(ext.prefix.as_ref());
                    if ext.prefix.is_empty() || !hash.is_valid() || child_path.len() >= 64 {
                        self.malformed(&kind, &path, "extension node with an impossible prefix");
                        self.skip_subtree(&kind, &path);
                        continue;
                    }
                    stack.push((child_path, hash, false));
                }
                Node::Leaf(leaf) => {
                    let mut key = path.clone();
                    key.extend_from_slice(leaf.partial.as_ref());
                    if !is_leaf_key(&kind, key.len()) || !leaf.partial.is_leaf() {
                        self.malformed(&kind, &path, "leaf whose key is not 64 nibbles");
                        self.skip_subtree(&kind, &path);
                        continue;
                    }
                    match &kind {
                        TrieKind::Account => {
                            if self.in_range(&key) {
                                self.visit_account(&key, &leaf.value);
                            }
                        }
                        TrieKind::Storage { prefix, .. } => {
                            bump(&self.counters.storage_slots);
                            if let Some(c) = self.storage_flat.as_mut() {
                                let mut full = prefix.clone();
                                full.extend_from_slice(&key);
                                c.match_leaf(&full, &leaf.value, self.sink);
                            }
                        }
                    }
                }
            }
        }
    }

    fn malformed(&self, kind: &TrieKind, path: &[u8], detail: &str) {
        self.sink.report(
            ProblemKind::MalformedNode,
            kind.location(path),
            None,
            None,
            detail,
        );
    }

    fn visit_account(&mut self, key: &[u8], value: &[u8]) {
        bump(&self.counters.accounts);
        let account = hash_from_nibbles(key);
        if let Some(c) = self.accounts_flat.as_mut() {
            c.match_leaf(key, value, self.sink);
        }
        let state = match AccountState::decode(value) {
            Ok(state) => state,
            Err(e) => {
                self.sink.report(
                    ProblemKind::UndecodableAccount,
                    Location::Account { account },
                    None,
                    None,
                    format!("account leaf does not decode: {e}"),
                );
                return;
            }
        };
        if state.code_hash != *EMPTY_KECCAK_HASH {
            self.check_code(account, state.code_hash);
        }
        if !self.opts.accounts_only {
            self.walk(
                TrieKind::Storage {
                    account,
                    prefix: storage_prefix(account),
                },
                state.storage_root,
            );
        }
    }

    fn check_code(&mut self, account: H256, code_hash: H256) {
        {
            let mut cache = self.code_cache.lock().unwrap_or_else(|p| p.into_inner());
            if cache.put(code_hash, ()).is_some() {
                return;
            }
        }
        match self.view.get(ACCOUNT_CODES, code_hash.as_bytes()) {
            Ok(None) => self.sink.report(
                ProblemKind::MissingCode,
                Location::Account { account },
                Some(code_hash),
                None,
                "account's code hash has no stored bytecode",
            ),
            Ok(Some(raw)) => match decode_bytes(&raw) {
                Ok((code, _)) => {
                    bump(&self.counters.codes_verified);
                    let actual = H256(keccak_hash(code));
                    if actual != code_hash {
                        self.sink.report(
                            ProblemKind::CorruptCode,
                            Location::Code { code_hash },
                            Some(code_hash),
                            Some(actual),
                            "stored bytecode does not hash to its key",
                        );
                    }
                }
                Err(e) => self.sink.report(
                    ProblemKind::CorruptCode,
                    Location::Code { code_hash },
                    Some(code_hash),
                    None,
                    format!("stored bytecode does not decode: {e}"),
                ),
            },
            Err(e) => self.sink.read_error(Location::Code { code_hash }, &e),
        }
    }
}

fn walk_tries(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    root: H256,
    flat_frontier: Option<&[u8]>,
    sink: &Sink,
    counters: &Counters,
) {
    let (range_start, range_end) = opts
        .account_range
        .map(|(s, e)| (nibbles_of(s), nibbles_of(e)))
        .unwrap_or(([0u8; 64], [15u8; 64]));
    let code_cache = Mutex::new(LruCache::new(
        NonZeroUsize::new(CODE_CACHE_ENTRIES).unwrap_or(NonZeroUsize::MIN),
    ));
    run_parallel("trie", TRIE_GROUPS, opts.workers, opts, counters, |group| {
        let mut start = [0u8; 64];
        let mut end = [15u8; 64];
        start[0] = (group >> 4) as u8;
        start[1] = (group & 0x0f) as u8;
        end[0] = start[0];
        end[1] = start[1];
        let start = start.max(range_start);
        let end = end.min(range_end);
        if start > end {
            return;
        }
        let cursor = |table| {
            flat_frontier
                .and_then(|frontier| FlatCursor::new(view, table, &start, end, frontier, sink))
        };
        let mut walker = TrieWalker {
            view,
            opts,
            sink,
            counters,
            start,
            end,
            accounts_flat: cursor(ACCOUNT_FLATKEYVALUE),
            storage_flat: if opts.accounts_only {
                None
            } else {
                cursor(STORAGE_FLATKEYVALUE)
            },
            code_cache: &code_cache,
            buf: Vec::with_capacity(160),
        };
        walker.walk(TrieKind::Account, root);
        if let Some(c) = walker.accounts_flat.as_mut() {
            c.drain(sink);
        }
        if let Some(c) = walker.storage_flat.as_mut() {
            c.drain(sink);
        }
    });
}

// ---------------------------------------------------------------------------
// Flat root rebuild
// ---------------------------------------------------------------------------

/// Computes the root of a trie from its leaves in ascending key order, holding only
/// the open branches along the current key (at most one per nibble of the key).
///
/// Keys are nibble paths of equal length ending in the leaf flag. The trie can sit
/// at any depth: [`StackTrie::finish`] returns the hash (embedded when short) of the
/// node that holds all the keys, so a caller that strips a shared first nibble gets
/// the child reference to place in a parent branch.
pub(crate) struct StackTrie {
    /// Open branches by depth, strictly increasing, each with its children so far.
    stack: Vec<(usize, [Option<NodeHash>; 16])>,
    prev: Option<(Vec<u8>, Vec<u8>)>,
    /// Shared prefix length of the two keys before `prev`, if `prev` is not the first.
    prev_lcp: Option<usize>,
}

impl StackTrie {
    pub(crate) fn new() -> Self {
        Self {
            stack: Vec::with_capacity(64),
            prev: None,
            prev_lcp: None,
        }
    }

    /// Adds a leaf. Keys must be strictly increasing; returns `false` otherwise.
    pub(crate) fn push(&mut self, key: Vec<u8>, value: Vec<u8>) -> bool {
        if let Some((prev_key, prev_value)) = self.prev.take() {
            if key <= prev_key || key.len() != prev_key.len() {
                self.prev = Some((prev_key, prev_value));
                return false;
            }
            let lcp = prev_key
                .iter()
                .zip(&key)
                .take_while(|(a, b)| a == b)
                .count();
            self.place(&prev_key, prev_value, self.prev_lcp, Some(lcp));
            self.prev_lcp = Some(lcp);
        }
        self.prev = Some((key, value));
        true
    }

    /// The reference to the node holding every key pushed, `None` when empty.
    pub(crate) fn finish(mut self) -> Option<NodeHash> {
        let (key, value) = self.prev.take()?;
        if self.prev_lcp.is_none() {
            return Some(leaf_hash(&key, 0, value));
        }
        self.place(&key, value, self.prev_lcp, None)
    }

    fn place(
        &mut self,
        key: &[u8],
        value: Vec<u8>,
        left: Option<usize>,
        right: Option<usize>,
    ) -> Option<NodeHash> {
        let depth = left.max(right).unwrap_or(0);
        if self.stack.last().map(|t| t.0) != Some(depth) {
            self.stack.push((depth, [None; 16]));
        }
        let leaf = leaf_hash(key, depth + 1, value);
        self.set_child(key, depth, leaf);
        loop {
            let &(top, _) = self.stack.last()?;
            if right.is_some_and(|r| top <= r) {
                return None;
            }
            let (branch_depth, children) = self.stack.pop()?;
            let branch = branch_hash(&children);
            let parent = match (self.stack.last().map(|t| t.0), right) {
                (Some(a), Some(r)) => Some(a.max(r)),
                (None, Some(r)) => Some(r),
                (Some(a), None) => Some(a),
                (None, None) => None,
            };
            let Some(parent) = parent else {
                return Some(extension_hash(key, 0, branch_depth, branch));
            };
            if self.stack.last().map(|t| t.0) != Some(parent) {
                self.stack.push((parent, [None; 16]));
            }
            let child = extension_hash(key, parent + 1, branch_depth, branch);
            self.set_child(key, parent, child);
        }
    }

    fn set_child(&mut self, key: &[u8], depth: usize, child: NodeHash) {
        if let (Some(top), Some(&nibble)) = (self.stack.last_mut(), key.get(depth))
            && let Some(slot) = top.1.get_mut(usize::from(nibble))
        {
            *slot = Some(child);
        }
    }
}

fn leaf_hash(key: &[u8], from: usize, value: Vec<u8>) -> NodeHash {
    let partial = Nibbles::from_hex(key.get(from..).unwrap_or_default().to_vec());
    Node::from(LeafNode::new(partial, value)).compute_hash(&NativeCrypto)
}

fn branch_hash(children: &[Option<NodeHash>; 16]) -> NodeHash {
    let mut choices = BranchNode::EMPTY_CHOICES;
    for (choice, child) in choices.iter_mut().zip(children) {
        if let Some(hash) = child {
            *choice = NodeRef::Hash(*hash);
        }
    }
    Node::from(BranchNode::new(choices)).compute_hash(&NativeCrypto)
}

/// `child` placed below `key[from..to]`: an extension when that span is non-empty.
fn extension_hash(key: &[u8], from: usize, to: usize, child: NodeHash) -> NodeHash {
    if to <= from {
        return child;
    }
    let prefix = Nibbles::from_hex(key.get(from..to).unwrap_or_default().to_vec());
    Node::from(ExtensionNode::new(prefix, NodeRef::Hash(child))).compute_hash(&NativeCrypto)
}

/// Rebuilds the subtree of accounts whose first nibble is `group` from the flat
/// tables, checking each account's storage root on the way when `with_storage`.
/// Keys are cut by `strip` nibbles (1 to get the child of the root branch).
fn rebuild_flat_group(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    group: u8,
    strip: usize,
    with_storage: bool,
    sink: &Sink,
    counters: &Counters,
) -> Option<NodeHash> {
    let mut end = [15u8; 64];
    end[0] = group;
    let frontier: &[u8] = &[0xff];
    let mut accounts = FlatCursor::new(view, ACCOUNT_FLATKEYVALUE, &[group], end, frontier, sink)?;
    let mut storage = if with_storage && !opts.accounts_only {
        FlatCursor::new(view, STORAGE_FLATKEYVALUE, &[group], end, frontier, sink)
    } else {
        None
    };
    let mut trie = StackTrie::new();
    while let Some((key, value)) = accounts.current.take() {
        accounts.advance(sink);
        let key = key.into_vec();
        let account = hash_from_nibbles(&key);
        if !is_leaf_key(&TrieKind::Account, key.len()) {
            sink.report(
                ProblemKind::FlatExtraEntry,
                Location::Account { account },
                None,
                None,
                format!("flat account key has {} nibbles", key.len()),
            );
            continue;
        }
        if with_storage {
            bump(&counters.flat_accounts);
        }
        if let Some(storage) = storage.as_mut() {
            let prefix = storage_prefix(account);
            storage.skip_below(&prefix, sink);
            let mut storage_trie = StackTrie::new();
            while let Some((slot_key, slot_value)) = &storage.current {
                if !slot_key.starts_with(&prefix) {
                    break;
                }
                bump(&counters.flat_storage_slots);
                let slot = slot_key.get(prefix.len()..).unwrap_or_default().to_vec();
                if !storage_trie.push(slot, slot_value.to_vec()) {
                    sink.report(
                        ProblemKind::FlatExtraEntry,
                        flat_location(slot_key),
                        None,
                        None,
                        "flat storage key has the wrong length",
                    );
                }
                storage.advance(sink);
            }
            let computed = storage_trie
                .finish()
                .map_or(EMPTY_TRIE_HASH, |h| h.finalize(&NativeCrypto));
            match AccountState::decode(&value) {
                Ok(state) if state.storage_root != computed => sink.report(
                    ProblemKind::FlatStorageRootMismatch,
                    Location::Account { account },
                    Some(state.storage_root),
                    Some(computed),
                    "storage root rebuilt from the flat storage entries differs from the account's",
                ),
                Ok(_) => {}
                Err(e) => sink.report(
                    ProblemKind::UndecodableAccount,
                    Location::Account { account },
                    None,
                    None,
                    format!("flat account entry does not decode: {e}"),
                ),
            }
        }
        trie.push(
            key.get(strip..).unwrap_or_default().to_vec(),
            value.into_vec(),
        );
    }
    if let Some(storage) = storage.as_mut() {
        storage.drain(sink);
    }
    trie.finish()
}

fn rebuild_flat_roots(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    expected_root: H256,
    sink: &Sink,
    counters: &Counters,
) {
    let children: Mutex<[Option<NodeHash>; 16]> = Mutex::new([None; 16]);
    run_parallel("flat", 16, opts.workers, opts, counters, |group| {
        let child = rebuild_flat_group(view, opts, group as u8, 1, true, sink, counters);
        let mut children = children.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(slot) = children.get_mut(group) {
            *slot = child;
        }
    });
    let children = children.into_inner().unwrap_or_else(|p| p.into_inner());
    let non_empty: Vec<usize> = (0..16).filter(|&i| children[i].is_some()).collect();
    let computed = match non_empty.as_slice() {
        [] => EMPTY_TRIE_HASH,
        // A single first nibble: the root is not a branch, rebuild it with full keys.
        [only] => rebuild_flat_group(view, opts, *only as u8, 0, false, sink, counters)
            .map_or(EMPTY_TRIE_HASH, |h| h.finalize(&NativeCrypto)),
        _ => branch_hash(&children).finalize(&NativeCrypto),
    };
    if computed != expected_root {
        sink.report(
            ProblemKind::FlatStateRootMismatch,
            Location::Database,
            Some(expected_root),
            Some(computed),
            "state root rebuilt from the flat account entries differs from the state root",
        );
    }
}

// ---------------------------------------------------------------------------
// Display
// ---------------------------------------------------------------------------

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::AccountTrie { path } => {
                write!(f, "account trie path {}", nibble_string(path))
            }
            Location::StorageTrie { account, path } => write!(
                f,
                "storage trie of account {account:#x} path {}",
                nibble_string(path)
            ),
            Location::Account { account } => write!(f, "account {account:#x}"),
            Location::StorageSlot { account, slot } => {
                write!(f, "account {account:#x} slot {slot:#x}")
            }
            Location::Code { code_hash } => write!(f, "code {code_hash:#x}"),
            Location::Block { number } => write!(f, "block {number}"),
            Location::Database => write!(f, "database"),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} at {}: {}", self.kind, self.location, self.detail)?;
        if let Some(expected) = self.expected {
            write!(f, " (expected {expected:#x}")?;
            match self.found {
                Some(found) => write!(f, ", found {found:#x})")?,
                None => write!(f, ")")?,
            }
        } else if let Some(found) = self.found {
            write!(f, " (found {found:#x})")?;
        }
        Ok(())
    }
}

impl fmt::Display for IntegrityReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h = &self.head;
        let opt = |n: Option<u64>| n.map_or_else(|| "-".to_string(), |n| n.to_string());
        writeln!(
            f,
            "head: latest {} durable {} safe {} finalized {} earliest {}",
            opt(h.latest),
            opt(h.durable_head),
            opt(h.safe),
            opt(h.finalized),
            opt(h.earliest)
        )?;
        writeln!(
            f,
            "state on disk: root {:#x}, block {}",
            h.disk_state_root,
            opt(h.state_block)
        )?;
        let s = &self.stats;
        writeln!(
            f,
            "checked: {} blocks, {} accounts, {} storage slots, {} account nodes, {} storage \
             nodes, {} bytecodes, {} flat accounts, {} flat slots",
            s.blocks_checked,
            s.accounts,
            s.storage_slots,
            s.account_trie_nodes,
            s.storage_trie_nodes,
            s.codes_verified,
            s.flat_accounts,
            s.flat_storage_slots
        )?;
        for (name, took) in &self.timings {
            writeln!(f, "time {name}: {:.2}s", took.as_secs_f64())?;
        }
        for note in &self.notes {
            writeln!(f, "note: {note}")?;
        }
        if self.is_consistent() {
            return writeln!(f, "result: consistent");
        }
        writeln!(
            f,
            "result: {} problem(s), showing {}",
            self.total_problems,
            self.problems.len()
        )?;
        for problem in &self.problems {
            writeln!(f, "  {problem}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_trie::Trie;
    use proptest::prelude::*;

    fn stack_root(entries: &std::collections::BTreeMap<[u8; 32], Vec<u8>>) -> H256 {
        let mut trie = StackTrie::new();
        for (k, v) in entries {
            assert!(trie.push(Nibbles::from_bytes(k).into_vec(), v.clone()));
        }
        trie.finish()
            .map_or(EMPTY_TRIE_HASH, |h| h.finalize(&NativeCrypto))
    }

    fn reference_root(entries: &std::collections::BTreeMap<[u8; 32], Vec<u8>>) -> H256 {
        let mut trie = Trie::empty_in_memory();
        for (k, v) in entries {
            trie.insert(k.to_vec(), v.clone()).unwrap();
        }
        trie.hash_no_commit(&NativeCrypto)
    }

    /// Drift guard: a table added to (or removed from) the storage crate must be
    /// classified here before CI passes.
    #[test]
    fn every_table_is_checked_or_excluded_with_a_reason() {
        use crate::api::tables::TABLES;
        use std::collections::BTreeSet;
        let defined: BTreeSet<&str> = TABLES.iter().copied().collect();
        let mut covered = BTreeSet::new();
        for (table, coverage) in TABLE_COVERAGE {
            assert!(
                covered.insert(*table),
                "{table} is listed twice in TABLE_COVERAGE"
            );
            let (TableCoverage::Checked(why) | TableCoverage::NotChecked(why)) = coverage;
            assert!(!why.is_empty(), "{table} needs a reason");
        }
        let unclassified: Vec<_> = defined.difference(&covered).collect();
        assert!(
            unclassified.is_empty(),
            "tables the integrity checker neither checks nor excludes: {unclassified:?}; \
             add them to TABLE_COVERAGE"
        );
        let stale: Vec<_> = covered.difference(&defined).collect();
        assert!(
            stale.is_empty(),
            "TABLE_COVERAGE lists tables that no longer exist: {stale:?}"
        );
    }

    #[test]
    fn stack_trie_matches_trie_on_edge_cases() {
        let mut entries = std::collections::BTreeMap::new();
        assert_eq!(stack_root(&entries), EMPTY_TRIE_HASH);
        entries.insert([0x11; 32], vec![0x01]);
        assert_eq!(stack_root(&entries), reference_root(&entries));
        // Long shared prefix: extension above the first branch.
        let mut k = [0x11; 32];
        k[31] = 0x12;
        entries.insert(k, vec![0x02]);
        assert_eq!(stack_root(&entries), reference_root(&entries));
        // Short values make embedded (inline) children.
        k[30] = 0x13;
        entries.insert(k, vec![0x03]);
        entries.insert([0xff; 32], vec![0x80 + 1, 0x42]);
        assert_eq!(stack_root(&entries), reference_root(&entries));
    }

    #[test]
    fn stack_trie_rejects_unsorted_keys() {
        let mut trie = StackTrie::new();
        assert!(trie.push(vec![2; 65], vec![1]));
        assert!(!trie.push(vec![1; 65], vec![1]));
    }

    proptest! {
        #[test]
        fn stack_trie_matches_trie(
            entries in proptest::collection::btree_map(
                any::<[u8; 32]>(),
                proptest::collection::vec(any::<u8>(), 1..40),
                0..200,
            ),
            shared in 0usize..32,
        ) {
            // Force long shared prefixes on some keys so extensions and deep branches occur.
            let entries: std::collections::BTreeMap<[u8; 32], Vec<u8>> = entries
                .into_iter()
                .map(|(mut k, v)| {
                    for b in k.iter_mut().take(shared) {
                        *b &= 0x01;
                    }
                    (k, v)
                })
                .collect();
            prop_assert_eq!(stack_root(&entries), reference_root(&entries));
        }
    }
}
