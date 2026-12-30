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
//! belongs to instead of assuming it is the head. The in-memory layers themselves
//! are out of scope: only what is on disk is read, so call it on a closed database.
//!
//! The checker judges the database by what the node does with it on start, not by
//! the raw pointers. Startup clamps the head to the flushed-blocks marker and walks
//! it down to a header that is on disk (`anchor_to_durable_head`), adopts the state
//! of an interrupted full-sync batch from the journal when its headers chain back to
//! that head (`adopt_committed_head_above`), and otherwise re-executes from the
//! highest canonical block whose state root is on disk (`regenerate_head_state`).
//! Canonical entries, headers and indexes above that durable head are discarded or
//! re-sent by the consensus client, so gaps there are reported as notes, not
//! problems. Several canonical blocks can share a state root (empty blocks); the
//! state is then the same whichever of them it was committed at, so taking the
//! highest, as startup does, is exact. EthrexDB stores which block its state belongs to, and
//! startup goes on from exactly that one, so there the checker does too.
//!
//! Some leftovers are by design and are counted, not reported: deleting an account,
//! or clearing its storage, leaves its storage trie nodes and flat storage rows on
//! disk, and the reads skip them because the account is absent or its storage root
//! is empty; removing a key leaves the nodes under the branch it collapses, which no
//! path reaches any more. Flat storage rows under a live storage trie that the trie does not hold
//! are reported ([`ProblemKind::StaleFlatStorage`]): reads serve them.
//!
//! Everything streams: the trie walk holds one path of nodes per worker, the flat
//! pass holds one root-to-leaf stack per trie, and only the first
//! [`IntegrityOptions::max_problems`] problems are kept. Open the database
//! read-only ([`check_history_read_only`]); a running node's later writes are not
//! seen, so check a stopped node or a checkpoint copy of its datadir.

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
    types::{
        AccountState, BlockBody, BlockHeader, Code, normalize_legacy_withdrawals,
        validate_historical_block_body,
    },
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::decode::RLPDecode;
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
    layering::{account_leaf_key, prefixed_storage_leaf_key},
    reorg_marker::DeepReorgMarker,
    store::{
        FLUSHED_UPTO_KEY, Store, chain_data_key, decode_block_number, decode_code_slice,
        root_of_row, state_history_key_number,
    },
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
            Checked("trie: every code hash resolves; every row hashes to its key, bitmap matches"),
        ),
        (
            ACCOUNT_CODE_METADATA,
            NotChecked("derived cache of bytecode lengths, rebuilt from account_codes"),
        ),
        (
            BODIES,
            Checked("head: bodies of the blocks re-executed on start exist and decode"),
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
            Checked("trie: every node from the state root; counts nodes no path reaches"),
        ),
        (
            STORAGE_TRIE_NODES,
            Checked("trie: every node from each storage root; counts nodes no path reaches"),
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
            Checked("flat-key-value frontier, flushed-blocks marker and deep-reorg marker"),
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
            Checked("head: every entry decodes and matches its key; the tip is adoptable"),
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
    /// Also read what takes long and is not needed to start: every record and index block of the
    /// chain history, and the anchors of the state tree.
    pub deep: bool,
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
    /// Ends the scan of the chain with an error once it is set.
    pub stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Default for IntegrityOptions {
    fn default() -> Self {
        Self {
            trie: true,
            flat: true,
            chain: true,
            deep: false,
            chain_from: None,
            accounts_only: false,
            account_range: None,
            max_problems: 100,
            workers: std::thread::available_parallelism()
                .map(NonZeroUsize::get)
                .unwrap_or(4)
                .min(16),
            progress_interval: Some(Duration::from_secs(10)),
            stop: None,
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
    /// A flat storage entry under an account with a live storage trie that the trie does
    /// not hold. Reads serve it. Deleting an account, or clearing its storage, leaves its
    /// flat storage rows behind, and recreating the account with storage brings them back.
    StaleFlatStorage,
    /// A key in a trie or flat table that is not a valid key of that table.
    MalformedKey,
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
    /// A body of a block that must be re-executed does not decode, or is not the one its header
    /// commits to.
    CorruptBody,
    /// A state-history journal entry does not decode, or names a block that disagrees
    /// with its key.
    CorruptJournal,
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
    /// Flat storage rows of deleted accounts or cleared storage (left by design).
    pub leftover_flat_storage: u64,
    /// Storage trie nodes of deleted accounts or cleared storage (left by design).
    pub leftover_storage_nodes: u64,
    /// Trie nodes inside a live trie that no path from its root reaches: removing a
    /// key does not delete the nodes under the branch it collapses.
    pub unreachable_trie_nodes: u64,
    pub journal_entries: u64,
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
        let mut report = check_backend(self.backend_for_integrity().as_ref(), opts)?;
        if opts.deep {
            scrub_history(self.db_path(), &mut report)?;
        }
        Ok(report)
    }
}

#[cfg(feature = "ethrexdb")]
/// Check a snapshot of a pure-Rust datadir without opening a writer.
pub fn check_history_read_only(
    path: &std::path::Path,
    opts: &IntegrityOptions,
) -> Result<IntegrityReport, StoreError> {
    let backend = crate::backend::ethrexdb_hybrid::EthrexDbHybridBackend::open_read_only(
        path,
        &Default::default(),
    )?;
    let mut report = check_backend(&backend, opts)?;
    if opts.deep {
        scrub_history(path, &mut report)?;
    }
    Ok(report)
}

/// Reads every index block and filter, and every record they name, of the chain history at
/// `path`, if there is one there.
fn scrub_history(path: &std::path::Path, report: &mut IntegrityReport) -> Result<(), StoreError> {
    let started = Instant::now();
    if let Some(health) = crate::backend::pure_rust_history::scrub_pure_rust_history(path)? {
        report.notes.push(format!(
            "chain history: checked the CRC32C of {} index files and of every record they name in {} segments",
            health.sst_count, health.segment_count
        ));
        report.timings.push(("history scrub", started.elapsed()));
    }
    Ok(())
}

fn check_backend(
    backend: &dyn crate::api::StorageBackend,
    opts: &IntegrityOptions,
) -> Result<IntegrityReport, StoreError> {
    let view = backend.begin_snapshot_read()?;
    let mut audited = None;
    let head = if view.is_inline_merkle_v2() {
        let head = backend
            .inline_merkle_v2_durable_head_block()
            .ok_or_else(|| StoreError::Custom("missing durable EthrexDB head".into()))?;
        let durable = head.2;
        // The deep audit recomputes the root itself, and compares it with the durable one.
        if (opts.trie || opts.flat)
            && !opts.deep
            && backend.verify_inline_merkle_v2()? != Some(durable)
        {
            return Err(StoreError::Custom(
                "EthrexDB verification disagrees with durable head".into(),
            ));
        }
        if opts.trie || opts.flat {
            backend.audit_state_pages(opts.deep)?;
            if opts.deep {
                let started = Instant::now();
                audited = backend
                    .audit_state(crate::api::Placement::Reported)?
                    .map(|state| (state, started.elapsed()));
                if let Some((state, _)) = &audited
                    && state.state_root != durable
                {
                    return Err(StoreError::Custom(format!(
                        "the accounts and slots give the state root {:#x} and not {durable:#x}",
                        state.state_root
                    )));
                }
            }
            backend.scrub_code_slab_on_disk()?;
            backend.verify_live_account_code()?;
        }
        Some(head)
    } else {
        None
    };
    let mut report = check_snapshot(view.as_ref(), opts, head)?;
    if let Some((state, took)) = audited {
        report.notes.push(format!(
            "state of block {}: recomputed the root from {} accounts and {} slots, and compared {} stored subtree hashes",
            state.block_number, state.accounts, state.slots, state.anchors
        ));
        report.timings.push(("state audit", took));
    }
    Ok(report)
}

/// Checks the chain and reads every history record while blocks go on. Each record has a checksum.
pub(crate) fn check_live(
    backend: &dyn crate::api::StorageBackend,
    opts: &IntegrityOptions,
) -> Result<IntegrityReport, StoreError> {
    // The state on disk is behind the executed one. Its block is in the history before it is on disk,
    // so a view that is taken afterwards has it.
    let durable = backend.inline_merkle_v2_durable_head_block();
    let view = backend.begin_snapshot_read()?;
    let report = check_snapshot(view.as_ref(), opts, durable)?;
    drop(view);
    backend.scrub_history_records()?;
    Ok(report)
}

/// Runs the checks against one read view. See [`Store::check_integrity`].
pub fn check_view(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
) -> Result<IntegrityReport, StoreError> {
    if view.is_inline_merkle_v2() && (opts.trie || opts.flat) {
        return Err(StoreError::Custom(
            "use Store::check_integrity for inline Merkle state".into(),
        ));
    }
    check_snapshot(view, opts, view.pinned_inline_head())
}

fn check_snapshot(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    native_head: Option<NativeHead>,
) -> Result<IntegrityReport, StoreError> {
    let sink = Sink::new(opts.max_problems);
    let mut report = IntegrityReport::default();
    let counters = Counters::default();

    let started = Instant::now();
    let head = check_head(view, opts, native_head, &sink, &counters, &mut report.notes)?;
    if opts.chain {
        check_chain(view, opts, &head, &sink, &counters, &mut report.notes)?;
    }
    report.timings.push(("chain", started.elapsed()));

    if native_head.is_some() {
        if opts.trie || opts.flat {
            report.notes.push("Verified durable EthrexDB inline Merkle state. Legacy trie, flat-table and code scans do not run on this format.".into());
        }
    } else {
        let frontier = view.get(MISC_VALUES, b"last_written")?.unwrap_or_default();
        let flat_complete = Store::flatkeyvalue_generation_complete(Some(&frontier));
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
            )?;
            report.timings.push(("trie", started.elapsed()));
            if opts.account_range.is_none() {
                let started = Instant::now();
                scan_codes(view, opts, &sink, &counters)?;
                report.timings.push(("codes", started.elapsed()));
            }
        }
        if opts.account_range.is_none() {
            check_keys_beyond(view, opts, &sink);
        }

        if opts.flat && flat_complete {
            if opts.account_range.is_some() {
                report
                    .notes
                    .push("an account range is set; flat root rebuild skipped".into());
            } else {
                let started = Instant::now();
                rebuild_flat_roots(view, opts, head.expected_state_root, &sink, &counters)?;
                report.timings.push(("flat", started.elapsed()));
            }
        }
    }
    report.head = head;
    report.stats = counters.snapshot();
    let s = &report.stats;
    if s.leftover_flat_storage > 0 || s.leftover_storage_nodes > 0 {
        report.notes.push(format!(
            "{} flat storage rows and {} storage trie nodes belong to deleted accounts or \
             cleared storage; the store leaves them by design and reads skip them",
            s.leftover_flat_storage, s.leftover_storage_nodes
        ));
    }
    if s.unreachable_trie_nodes > 0 {
        report.notes.push(format!(
            "{} stored trie nodes are not reachable from their root: the store does not \
             delete the nodes under a branch that collapses, and reads never reach them",
            s.unreachable_trie_nodes
        ));
    }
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
    leftover_flat_storage: AtomicU64,
    leftover_storage_nodes: AtomicU64,
    unreachable_trie_nodes: AtomicU64,
    journal_entries: AtomicU64,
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
            leftover_flat_storage: get(&self.leftover_flat_storage),
            leftover_storage_nodes: get(&self.leftover_storage_nodes),
            unreachable_trie_nodes: get(&self.unreachable_trie_nodes),
            journal_entries: get(&self.journal_entries),
        }
    }
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Runs `jobs` work items on `workers` threads, logging progress while they run.
/// A worker that panics fails the whole check: the items it did not finish were
/// never verified.
fn run_parallel<F>(
    label: &str,
    jobs: usize,
    workers: usize,
    opts: &IntegrityOptions,
    counters: &Counters,
    job: F,
) -> Result<(), StoreError>
where
    F: Fn(usize) + Sync,
{
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let finished = AtomicBool::new(false);
    let started = Instant::now();
    let (next, done, finished, job) = (&next, &done, &finished, &job);
    let panicked = std::thread::scope(|scope| {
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
        let mut panicked = 0usize;
        for handle in handles {
            if handle.join().is_err() {
                panicked += 1;
            }
        }
        finished.store(true, Ordering::Relaxed);
        panicked
    });
    if panicked > 0 {
        return Err(StoreError::Custom(format!(
            "integrity check {label}: {panicked} worker thread(s) panicked; the check is incomplete"
        )));
    }
    Ok(())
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

/// Key of a block number in `canonical_block_hashes`, as the store writes it. Pinned
/// against the store by the `block_keys_match_the_store` test.
fn canonical_key(number: u64) -> [u8; 8] {
    number.to_le_bytes()
}

/// Key of a block hash in `headers`, `bodies` and `block_numbers`, as the store writes
/// it. Pinned against the store by the `block_keys_match_the_store` test.
fn block_hash_key(hash: H256) -> Vec<u8> {
    ethrex_rlp::encode::RLPEncode::encode_to_vec(&hash)
}

fn hex_string(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("0x{digits}")
}

fn canonical_hash(view: &dyn StorageReadView, number: u64) -> Result<Option<H256>, StoreError> {
    view.get(CANONICAL_BLOCK_HASHES, &canonical_key(number))?
        .map(|bytes| H256::decode(&bytes).map_err(StoreError::from))
        .transpose()
}

/// Reads the header stored under `hash`, checking it hashes back to `hash`.
fn stored_header(
    view: &dyn StorageReadView,
    hash: H256,
) -> Result<Option<Result<BlockHeader, String>>, StoreError> {
    let Some(raw) = view.get(HEADERS, &block_hash_key(hash))? else {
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

enum CanonicalHeader {
    /// No canonical hash is stored for this height, or its header row is absent.
    Missing,
    /// A stored header row exists under the canonical hash, but fails hash check or RLP decode.
    Corrupt { hash: H256, detail: String },
    /// A valid canonical header matching its stored canonical hash.
    Valid(Box<BlockHeader>),
}

fn canonical_header(
    view: &dyn StorageReadView,
    number: u64,
) -> Result<CanonicalHeader, StoreError> {
    let Some(hash) = canonical_hash(view, number)? else {
        return Ok(CanonicalHeader::Missing);
    };
    Ok(match stored_header(view, hash)? {
        None => CanonicalHeader::Missing,
        Some(Err(detail)) => CanonicalHeader::Corrupt { hash, detail },
        Some(Ok(header)) => CanonicalHeader::Valid(Box::new(header)),
    })
}

/// Number, hash and state root of the block that EthrexDB says its state belongs to.
type NativeHead = (u64, H256, H256);

/// Checks that the block of the EthrexDB state is stored and is, or can become, canonical, as
/// `Store::reconcile_v2_head_on_startup` does. If it is canonical and below `durable`, also checks
/// the blocks after it, which the node executes again. Returns the number of the block.
///
/// The state root alone does not tell the block, as an empty one after it has the same.
fn check_native_head(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    (number, hash, root): NativeHead,
    durable: u64,
    sink: &Sink,
    notes: &mut Vec<String>,
) -> Result<Option<u64>, StoreError> {
    /// The most blocks of a fork that the node makes canonical.
    const MAX_FORK: usize = 4_096;
    let unavailable = |why: String| {
        sink.report(
            ProblemKind::HeadStateUnavailable,
            Location::Block { number },
            Some(hash),
            None,
            format!("the state on disk is that of block {number} ({hash:#x}), {why}"),
        );
        Ok(None)
    };
    // A database without any block yet has no hash for genesis.
    let hash = if number == 0 && hash.is_zero() {
        match canonical_hash(view, 0)? {
            Some(genesis) => genesis,
            None => return unavailable("and there is no genesis block".into()),
        }
    } else {
        hash
    };
    let (mut at, mut at_hash) = (number, hash);
    // The last one is the block that the fork leaves from.
    for _ in 0..=MAX_FORK {
        let header = match stored_header(view, at_hash)? {
            Some(Ok(header)) if header.number == at => header,
            Some(Ok(header)) => {
                return unavailable(format!(
                    "but the header {at_hash:#x} is of block {} and not {at}",
                    header.number
                ));
            }
            Some(Err(why)) => {
                return unavailable(format!("but of header {at} ({at_hash:#x}) the {why}"));
            }
            None => return unavailable(format!("but header {at} ({at_hash:#x}) is missing")),
        };
        if at == number && header.state_root != root {
            return unavailable(format!(
                "but its header has the state root {:#x} and not {root:#x}",
                header.state_root
            ));
        }
        // Rows above the head can be left over, and the node ignores them.
        if at <= durable && canonical_hash(view, at)? == Some(at_hash) {
            if at < number {
                notes.push(format!(
                    "the state on disk is that of block {number}, whose chain leaves the canonical \
                     one after block {at}; the node goes back to that block on start"
                ));
            } else if number < durable {
                notes.push(format!(
                    "the state on disk belongs to block {number}; the node re-executes blocks {}..={durable} on start",
                    number + 1
                ));
                check_replay_range(view, opts, number, durable, sink)?;
            }
            return Ok(Some(number));
        }
        if at == 0 {
            return unavailable("which is on a chain with another genesis block".into());
        }
        (at, at_hash) = (at - 1, header.parent_hash);
    }
    unavailable(format!(
        "whose chain does not meet the canonical one within {MAX_FORK} blocks"
    ))
}

/// Checks the head pointers and finds the block the state on disk belongs to.
fn check_head(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    native_head: Option<NativeHead>,
    sink: &Sink,
    counters: &Counters,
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
    let is_inline_merkle_v2 = view.is_inline_merkle_v2();
    let disk_state_root = if let Some((_, _, root)) = native_head {
        root
    } else {
        let disk_row = view.get(ACCOUNT_TRIE_NODES, &[])?;
        match root_of_row(disk_row.as_deref()) {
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
    // height whose canonical header is on disk (see `anchor_to_durable_head`); a
    // database without the marker predates deferred persistence and is not walked.
    // A stored header that fails hash verification or RLP decoding is corruption, not an
    // absent buffered header, so stop immediately instead of rewinding past it.
    let mut durable = flushed.map_or(latest, |f| f.min(latest));
    let floor = earliest.unwrap_or(0);
    let chain_from = opts.chain_from.or(earliest).unwrap_or(0);
    let head_header = loop {
        match canonical_header(view, durable)? {
            CanonicalHeader::Valid(header) => break *header,
            CanonicalHeader::Missing if flushed.is_some() && durable > floor => {
                durable -= 1;
            }
            CanonicalHeader::Missing => {
                sink.report(
                    ProblemKind::HeadPointer,
                    Location::Block { number: durable },
                    None,
                    None,
                    format!("head block {durable} has no canonical header"),
                );
                return Ok(summary);
            }
            CanonicalHeader::Corrupt { hash, detail } => {
                summary.durable_head = Some(durable);
                if !(opts.chain && chain_from <= durable) {
                    sink.report(
                        ProblemKind::CorruptHeader,
                        Location::Block { number: durable },
                        Some(hash),
                        None,
                        detail,
                    );
                }
                return Ok(summary);
            }
        }
    };
    summary.durable_head = Some(durable);
    if durable < latest {
        notes.push(format!(
            "latest block {latest} is above the durable head {durable} (blocks buffered but \
             not flushed); the node restarts from {durable} and the consensus client \
             re-sends the rest"
        ));
    }

    let mut reported_corrupt_pointers: [Option<(u64, H256)>; 2] = [None, None];
    let chain_will_scan = |n: u64| opts.chain && (chain_from..=durable).contains(&n);

    // Forkchoice records safe and finalized with the head, before the buffered blocks
    // flush, so after a crash they can sit above the durable head; that is not damage.
    for (idx, (name, pointer)) in [("safe", safe), ("finalized", finalized)]
        .into_iter()
        .enumerate()
    {
        let Some(n) = pointer else { continue };
        if n > latest {
            sink.report(
                ProblemKind::HeadPointer,
                Location::Block { number: n },
                None,
                None,
                format!("{name} block {n} is above the latest block {latest}"),
            );
        } else if n > durable {
            notes.push(format!(
                "{name} block {n} is above the durable head {durable}; it is restored when \
                 the consensus client re-sends the blocks"
            ));
        } else {
            match canonical_header(view, n)? {
                CanonicalHeader::Valid(_) => {}
                CanonicalHeader::Missing => {
                    sink.report(
                        ProblemKind::HeadPointer,
                        Location::Block { number: n },
                        None,
                        None,
                        format!("{name} block {n} has no canonical header"),
                    );
                }
                CanonicalHeader::Corrupt { hash, detail } => {
                    if !chain_will_scan(n) && !reported_corrupt_pointers.contains(&Some((n, hash)))
                    {
                        reported_corrupt_pointers[idx] = Some((n, hash));
                        sink.report(
                            ProblemKind::CorruptHeader,
                            Location::Block { number: n },
                            Some(hash),
                            None,
                            detail,
                        );
                    }
                }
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

    // A full-sync batch interrupted before its forkchoice update leaves the state of a
    // journaled block above the head on disk; the node adopts it on start when its
    // headers chain back to the head. Otherwise it falls back to the walk below.
    // EthrexDB v6 (`is_inline_merkle_v2`) never writes `STATE_HISTORY` journal rows.
    let journal = if is_inline_merkle_v2 {
        JournalVerdict::default()
    } else {
        check_journal(
            view,
            opts,
            chain_from,
            durable,
            &head_header,
            disk_state_root,
            sink,
            counters,
            &reported_corrupt_pointers,
        )?
    };

    // A deep reorg made canonical before its reconciliation commit leaves the old
    // chain's state on disk; the node unwinds it to the pivot with the journal on start
    // and re-executes from there (see `crate::reorg_marker`).
    // EthrexDB v6 (`is_inline_merkle_v2`) never writes legacy deep-reorg markers or
    // `STATE_HISTORY` journals; an unexpected marker on v2 fails closed without touching
    // `STATE_HISTORY`.
    if let Some(marker) = DeepReorgMarker::read(view)? {
        let pivot = marker.pivot_number;
        if is_inline_merkle_v2 {
            sink.report(
                ProblemKind::HeadStateUnavailable,
                Location::Block { number: pivot },
                Some(head_header.state_root),
                Some(disk_state_root),
                format!(
                    "unexpected legacy deep-reorg marker present on inline-Merkle v2 database (pivot {pivot})"
                ),
            );
            summary.expected_state_root = head_header.state_root;
            if !opts.chain {
                notes.push("canonical chain scan skipped".into());
            }
            return Ok(summary);
        }
        let verdict = crate::reorg_marker::verify(view, &marker)?.and_then(|_| {
            if pivot > durable {
                Err(format!("pivot {pivot} is above the durable head {durable}"))
            } else {
                Ok(())
            }
        });
        match verdict {
            Ok(()) => {
                notes.push(format!(
                    "interrupted deep reorg: the state on disk belongs to old-chain block {};                      the node unwinds it to pivot {pivot} with the journal and re-executes                      blocks {}..={durable} on start",
                    marker.old_tip_number,
                    pivot + 1
                ));
                notes.extend(journal.notes);
                summary.state_block = Some(pivot);
                summary.expected_state_root = disk_state_root;
                if pivot < durable {
                    check_replay_range(view, opts, pivot, durable, sink)?;
                }
            }
            Err(why) => {
                sink.report(
                    ProblemKind::HeadStateUnavailable,
                    Location::Database,
                    Some(head_header.state_root),
                    Some(disk_state_root),
                    format!(
                        "an interrupted deep reorg to pivot {pivot} cannot be recovered: {why}"
                    ),
                );
                summary.expected_state_root = head_header.state_root;
            }
        }
        if !opts.chain {
            notes.push("canonical chain scan skipped".into());
        }
        return Ok(summary);
    }
    if let Some(adopted) = journal.adopted {
        notes.push(format!(
            "the state on disk belongs to journaled block {adopted}, above head {durable} \
             (interrupted full-sync batch); its headers chain back to the head, so the node \
             adopts it on start"
        ));
        summary.state_block = Some(adopted);
        summary.expected_state_root = disk_state_root;
        return Ok(summary);
    }
    notes.extend(journal.notes);

    if let Some(native) = native_head {
        summary.state_block = check_native_head(view, opts, native, durable, sink, notes)?;
        if summary.state_block.is_none() {
            summary.expected_state_root = head_header.state_root;
        }
        if !opts.chain {
            notes.push("canonical chain scan skipped".into());
        }
        return Ok(summary);
    }

    // Otherwise the state belongs to the head or to an ancestor the node re-executes from.
    // Several blocks can share a state root (empty blocks): the state is then the same,
    // so the highest one, which startup also picks, is the right replay start.
    let mut number = durable;
    let mut header = head_header.clone();
    let mut corrupt_walk_header: Option<(u64, String)> = None;
    let found = loop {
        if header.state_root == disk_state_root {
            break Some(number);
        }
        if number <= floor {
            break None;
        }
        number -= 1;
        match canonical_header(view, number)? {
            CanonicalHeader::Valid(h) => header = *h,
            CanonicalHeader::Missing => break None,
            CanonicalHeader::Corrupt { hash, detail } => {
                let already_reported_in_journal = journal_entry_matches_hash(view, number, hash)?;
                if !chain_will_scan(number)
                    && !reported_corrupt_pointers.contains(&Some((number, hash)))
                    && !already_reported_in_journal
                {
                    sink.report(
                        ProblemKind::CorruptHeader,
                        Location::Block { number },
                        Some(hash),
                        None,
                        detail.clone(),
                    );
                }
                corrupt_walk_header = Some((number, detail));
                break None;
            }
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
                check_replay_range(view, opts, n, durable, sink)?;
            }
        }
        None => {
            let mut why = journal
                .rejected
                .map(|why| format!("; the journal above the head was not adoptable: {why}"))
                .unwrap_or_default();
            if let Some((corrupt_n, corrupt_detail)) = corrupt_walk_header {
                why.push_str(&format!(
                    "; walk stopped at corrupt canonical header {corrupt_n}: {corrupt_detail}"
                ));
            }
            sink.report(
                ProblemKind::HeadStateUnavailable,
                Location::Database,
                Some(head_header.state_root),
                Some(disk_state_root),
                format!(
                    "the state on disk matches no canonical block between {floor} and head \
                     {durable}; the node cannot rebuild the head state{why}"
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

/// Checks the blocks the node re-executes on start, `from + 1..=to`: each has a body
/// that its header commits to, and a header that extends the block below.
fn check_replay_range(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    from: u64,
    to: u64,
    sink: &Sink,
) -> Result<(), StoreError> {
    let mut parent = canonical_hash(view, from)?;
    for m in from + 1..=to {
        let location = Location::Block { number: m };
        // The walk that found `from` read every canonical header up to `to`.
        let Some(hash) = canonical_hash(view, m)? else {
            parent = None;
            continue;
        };
        let header = stored_header(view, hash)?;
        match view.get(BODIES, &block_hash_key(hash))? {
            None => sink.report(
                ProblemKind::MissingBody,
                location.clone(),
                Some(hash),
                None,
                "block must be re-executed to rebuild the head state but has no body",
            ),
            Some(raw) => {
                let problem = match (BlockBody::decode(&raw), &header) {
                    (Err(e), _) => Some(format!("does not decode: {e}")),
                    (Ok(mut body), Some(Ok(header))) => {
                        // As the node does before it executes the block again.
                        normalize_legacy_withdrawals(header, &mut body);
                        validate_historical_block_body(header, &body, &NativeCrypto)
                            .err()
                            .map(|e| format!("is not the one its header commits to: {e}"))
                    }
                    // Reported with the header.
                    (Ok(_), _) => None,
                };
                if let Some(problem) = problem {
                    sink.report(
                        ProblemKind::CorruptBody,
                        location.clone(),
                        Some(hash),
                        None,
                        format!("block must be re-executed but its body {problem}"),
                    );
                }
            }
        }
        // With the chain scan on, it reports broken links once for the whole range.
        if !opts.chain
            && let (Some(parent), Some(Ok(header))) = (parent, header)
            && header.parent_hash != parent
        {
            sink.report(
                ProblemKind::BrokenParentLink,
                location,
                Some(parent),
                Some(header.parent_hash),
                "block must be re-executed but does not extend the block below",
            );
        }
        parent = Some(hash);
    }
    Ok(())
}

/// What the state-history journal says about the head.
#[derive(Default)]
struct JournalVerdict {
    /// The journaled block above the head whose state is on disk and whose headers
    /// chain back to the head: the node adopts it on start.
    adopted: Option<u64>,
    /// Why a journaled block above the head was not adoptable.
    rejected: Option<String>,
    notes: Vec<String>,
}

/// Returns whether `STATE_HISTORY` holds a decodable entry for `number` naming `hash`.
fn journal_entry_matches_hash(
    view: &dyn StorageReadView,
    number: u64,
    hash: H256,
) -> Result<bool, StoreError> {
    let Some(bytes) = view.get(STATE_HISTORY, &number.to_be_bytes())? else {
        return Ok(false);
    };
    Ok(matches!(
        JournalEntry::decode(&bytes),
        Ok(entry) if entry.block_hash == hash
    ))
}

/// Returns whether `check_chain` will scan `number` and see `hash` as its canonical hash.
/// Malformed canonical-hash RLP is treated as uncovered (not a fatal abort) so header
/// corruption is still reported here and `scan_chain` independently reports the decode error.
fn canonical_hash_covered_by_chain(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    chain_from: u64,
    durable: u64,
    number: u64,
    hash: H256,
) -> Result<bool, StoreError> {
    if !opts.chain || !(chain_from..=durable).contains(&number) {
        return Ok(false);
    }
    match canonical_hash(view, number) {
        Ok(Some(canon)) => Ok(canon == hash),
        Ok(None) | Err(StoreError::RLPDecode(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Decodes every journal entry (block hash and reverse diffs) and checks its block
/// agrees with its key, then replays `adopt_committed_head_above` on the newest one.
#[allow(clippy::too_many_arguments)]
fn check_journal(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    chain_from: u64,
    durable: u64,
    head_header: &BlockHeader,
    disk_state_root: H256,
    sink: &Sink,
    counters: &Counters,
    reported_corrupt_pointers: &[Option<(u64, H256)>; 2],
) -> Result<JournalVerdict, StoreError> {
    let mut verdict = JournalVerdict::default();
    let mut newest: Option<(u64, H256)> = None;
    let mut headerless = 0u64;
    for item in view.prefix_iterator(STATE_HISTORY, &[])? {
        let (key, value) = item?;
        bump(&counters.journal_entries);
        let Ok(number) = state_history_key_number(&key) else {
            sink.report(
                ProblemKind::CorruptJournal,
                Location::Database,
                None,
                None,
                format!(
                    "state-history key {} is not a block number",
                    hex_string(&key)
                ),
            );
            continue;
        };
        let location = Location::Block { number };
        let entry = match JournalEntry::decode(&value) {
            Ok(entry) => entry,
            Err(e) => {
                sink.report(
                    ProblemKind::CorruptJournal,
                    location,
                    None,
                    None,
                    format!("state-history entry does not decode: {e:?}"),
                );
                continue;
            }
        };
        match stored_header(view, entry.block_hash)? {
            Some(Ok(header)) if header.number != number => sink.report(
                ProblemKind::CorruptJournal,
                location,
                Some(entry.block_hash),
                None,
                format!(
                    "state-history entry names a block whose header says block {}",
                    header.number
                ),
            ),
            Some(Err(detail)) => {
                let canonical_covered = canonical_hash_covered_by_chain(
                    view,
                    opts,
                    chain_from,
                    durable,
                    number,
                    entry.block_hash,
                )?;
                if !canonical_covered
                    && !reported_corrupt_pointers.contains(&Some((number, entry.block_hash)))
                {
                    sink.report(
                        ProblemKind::CorruptHeader,
                        location,
                        Some(entry.block_hash),
                        None,
                        detail,
                    );
                }
            }
            Some(Ok(_)) => {}
            None => headerless += 1,
        }
        newest = Some((number, entry.block_hash));
    }
    if headerless > 0 {
        verdict.notes.push(format!(
            "{headerless} state-history entries name blocks with no stored header; a reorg \
             cannot use them"
        ));
    }
    let Some((committed, committed_hash)) = newest else {
        return Ok(verdict);
    };
    if committed <= durable {
        return Ok(verdict);
    }
    // The steps of `adopt_committed_head_above`, which runs on start when the newest
    // entry is above the head.
    let notes = std::mem::take(&mut verdict.notes);
    let reject = |why: String| JournalVerdict {
        rejected: Some(why),
        notes: notes.clone(),
        ..Default::default()
    };
    let committed_header = match stored_header(view, committed_hash)? {
        Some(Ok(header)) => header,
        Some(Err(detail)) => {
            return Ok(reject(format!(
                "block {committed} has a corrupt header: {detail}"
            )));
        }
        None => return Ok(reject(format!("block {committed} has no stored header"))),
    };
    if committed_header.state_root != disk_state_root {
        return Ok(reject(format!(
            "the state on disk is not that of journaled block {committed}"
        )));
    }
    let head_hash = head_header.hash();
    let mut header = committed_header;
    let mut hash = committed_hash;
    for number in ((durable + 1)..=committed).rev() {
        if header.number != number {
            return Ok(reject(format!(
                "header {hash:#x} says block {} where {number} was expected",
                header.number
            )));
        }
        if number == durable + 1 {
            if header.parent_hash != head_hash {
                return Ok(reject(format!(
                    "block {number} does not extend head {durable}"
                )));
            }
            break;
        }
        let parent_hash = header.parent_hash;
        let parent_number = number - 1;
        let parent = match stored_header(view, parent_hash)? {
            Some(Ok(parent)) => parent,
            Some(Err(detail)) => {
                if !journal_entry_matches_hash(view, parent_number, parent_hash)? {
                    sink.report(
                        ProblemKind::CorruptHeader,
                        Location::Block {
                            number: parent_number,
                        },
                        Some(parent_hash),
                        None,
                        detail.clone(),
                    );
                }
                return Ok(reject(format!(
                    "header {parent_hash:#x} of block {parent_number} is corrupt: {detail}"
                )));
            }
            None => {
                return Ok(reject(format!(
                    "header {parent_hash:#x} of block {parent_number} is not stored"
                )));
            }
        };
        header = parent;
        hash = parent_hash;
    }
    Ok(JournalVerdict {
        adopted: Some(committed),
        rejected: None,
        notes,
    })
}

/// Scans the canonical chain from `chain_from` (or the earliest block) up to the
/// durable head. Above it the node rewinds on start, so what is found there is
/// summarised in a note instead of being reported.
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
    let top = head.durable_head.unwrap_or(latest).min(latest);
    notes.push(format!(
        "canonical chain scanned over blocks {from}..={top}"
    ));
    let parent = scan_chain(view, opts, from, top, None, sink, counters)?;
    if top < latest {
        let above = Sink::new(3);
        scan_chain(view, opts, top + 1, latest, parent, &above, counters)?;
        let (shown, total) = above.finish();
        if total > 0 {
            let shown: Vec<String> = shown.iter().map(ToString::to_string).collect();
            notes.push(format!(
                "{total} gap(s) in the canonical chain above durable head {top}, which the \
                 node discards on start (first: {})",
                shown.join("; ")
            ));
        }
    }
    Ok(())
}

/// Scans canonical blocks `from..=to`, returning the hash of the last one.
fn scan_chain(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    from: u64,
    to: u64,
    mut parent: Option<H256>,
    sink: &Sink,
    counters: &Counters,
) -> Result<Option<H256>, StoreError> {
    let started = Instant::now();
    let mut last_log = Instant::now();
    for number in from..=to {
        if let Some(stop) = &opts.stop
            && stop.load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(StoreError::Custom("the check was stopped".into()));
        }
        bump(&counters.blocks_checked);
        if let Some(interval) = opts.progress_interval
            && last_log.elapsed() >= interval
        {
            last_log = Instant::now();
            info!(
                "chain: block {number}/{to}, {:.0}s",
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
        match view
            .get(BLOCK_NUMBERS, &block_hash_key(hash))?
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
    Ok(parent)
}

// ---------------------------------------------------------------------------
// Flat key-value cursors
// ---------------------------------------------------------------------------

/// A table entry: nibble-path key and value.
type FlatEntry = (Box<[u8]>, Box<[u8]>);

/// A forward cursor over one trie-node or flat key-value table, restricted to keys
/// whose account part (first 64 nibbles) is at or below `end`, that compares itself
/// with the nodes and leaves the trie walk visits in the same (key) order.
///
/// Entries the walk never reaches are reported as extra, except the rows the store
/// leaves behind by design: the storage of an account that was deleted or whose
/// storage was cleared. Those are only counted. An account's storage counts as live
/// while the walk is inside it ([`Self::live`]).
struct FlatCursor<'v> {
    iter: Box<dyn Iterator<Item = PrefixResult> + 'v>,
    current: Option<FlatEntry>,
    table: &'static str,
    /// Raw `last_written` marker: flat keys at or below it are generated (`[0xff]` =
    /// all). Trie-node cursors use `[0xff]`.
    frontier: &'v [u8],
    end: [u8; 64],
    /// Storage prefix of the account whose non-empty storage trie is being walked.
    live: Option<Vec<u8>>,
    /// Storage rows outside any live storage trie, left by design.
    leftovers: u64,
    /// Trie nodes inside a live trie that the walk never reached.
    unreachable: u64,
    /// Whether to report keys that are not valid keys of the table.
    report_malformed: bool,
    /// The nibbles every key of the range starts with.
    group: Vec<u8>,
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
            live: None,
            leftovers: 0,
            unreachable: 0,
            report_malformed: true,
            group: start
                .iter()
                .zip(end.iter())
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| *a)
                .collect(),
        };
        cursor.advance(sink);
        Some(cursor)
    }

    fn is_node_table(&self) -> bool {
        self.table == ACCOUNT_TRIE_NODES || self.table == STORAGE_TRIE_NODES
    }

    fn is_storage(&self) -> bool {
        self.table == STORAGE_FLATKEYVALUE || self.table == STORAGE_TRIE_NODES
    }

    fn advance(&mut self, sink: &Sink) {
        self.current = None;
        while let Some(item) = self.iter.next() {
            match item {
                Ok((key, value)) => {
                    if value.is_empty() {
                        continue; // tombstone
                    }
                    if !valid_key(self.table, &key) {
                        // Report it once: in the range whose prefix it carries, which
                        // a key sorting after every valid one has none of.
                        if self.report_malformed && key.starts_with(&self.group) {
                            report_malformed_key(self.table, &key, sink);
                        }
                        if key.get(..64).unwrap_or(&key) > self.end.as_slice() {
                            return;
                        }
                        continue;
                    }
                    if key.get(..64).unwrap_or(&key) > self.end.as_slice() {
                        return;
                    }
                    if self.is_node_table() && classify_trie_key(key.len()).0 {
                        continue; // a leaf value in a node table: never read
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

    fn report_extra(&mut self, key: &[u8], sink: &Sink) {
        if !self.covered(key) {
            return;
        }
        let live = self.live.as_ref().is_some_and(|p| key.starts_with(p));
        if self.is_storage() && !live {
            self.leftovers += 1;
            return;
        }
        let (kind, detail) = match self.table {
            STORAGE_FLATKEYVALUE => (
                ProblemKind::StaleFlatStorage,
                "flat storage entry has no leaf in the account's storage trie; reads serve it",
            ),
            ACCOUNT_FLATKEYVALUE => (
                ProblemKind::FlatExtraEntry,
                "flat account entry has no account trie leaf",
            ),
            // Removing a key never deletes the nodes under a branch it collapses: dead
            // rows inside a live trie are normal, and reads never reach them.
            _ => {
                self.unreachable += 1;
                return;
            }
        };
        sink.report(kind, flat_location(key), None, None, detail);
    }

    /// Reports and drops entries below `key`.
    fn skip_below(&mut self, key: &[u8], sink: &Sink) {
        while let Some(k) = self.current_key() {
            if k.as_ref() >= key {
                return;
            }
            self.report_extra(&k, sink);
            self.advance(sink);
        }
    }

    fn current_key(&self) -> Option<Box<[u8]>> {
        self.current.as_ref().map(|(k, _)| k.clone())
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

    /// Steps over the node the walk just read at `key`.
    fn pass(&mut self, key: &[u8], sink: &Sink) {
        self.skip_below(key, sink);
        if self
            .current
            .as_ref()
            .is_some_and(|(k, _)| k.as_ref() == key)
        {
            self.advance(sink);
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

    /// Reports the entries left under `prefix` once the walk is past it.
    fn close_prefix(&mut self, prefix: &[u8], sink: &Sink) {
        while let Some(k) = self.current_key() {
            if !k.starts_with(prefix) {
                return;
            }
            self.report_extra(&k, sink);
            self.advance(sink);
        }
    }

    /// Reports every remaining entry.
    fn drain(&mut self, sink: &Sink) {
        while let Some(k) = self.current_key() {
            self.report_extra(&k, sink);
            self.advance(sink);
        }
    }
}

/// Whether `key` is a valid key of `table`, judged by the store's own key builders.
fn valid_key(table: &'static str, key: &[u8]) -> bool {
    let nibbles = |k: &[u8]| k.iter().all(|&n| n < 16);
    let account = || hash_from_nibbles(key.get(..64).unwrap_or_default());
    match table {
        ACCOUNT_FLATKEYVALUE => key.len() == 65 && account_leaf_key(&account()) == key,
        STORAGE_FLATKEYVALUE => {
            key.len() == 131
                && prefixed_storage_leaf_key(
                    &account(),
                    &hash_from_nibbles(key.get(66..130).unwrap_or_default()).0,
                ) == key
        }
        // Node tables also hold leaf values at full leaf keys (genesis and snap sync
        // write a trie's whole change set there); reads never look them up.
        ACCOUNT_TRIE_NODES => {
            (key.len() <= 64 && nibbles(key))
                || (key.len() == 65 && account_leaf_key(&account()) == key)
        }
        STORAGE_TRIE_NODES => {
            let prefix = storage_prefix(account());
            let path = key.get(prefix.len()..).unwrap_or_default();
            key.starts_with(&prefix)
                && ((path.len() <= 64 && nibbles(path))
                    || (path.len() == 65
                        && prefixed_storage_leaf_key(
                            &account(),
                            &hash_from_nibbles(path.get(..64).unwrap_or_default()).0,
                        ) == key))
        }
        _ => true,
    }
}

fn report_malformed_key(table: &'static str, key: &[u8], sink: &Sink) {
    sink.report(
        ProblemKind::MalformedKey,
        Location::Database,
        None,
        None,
        format!(
            "{table} holds a key that is not a valid key of the table: {}",
            hex_string(key)
        ),
    );
}

/// Reports every key of the trie and flat tables that sorts after all valid keys
/// (first nibble above 15): no range walk reaches them.
fn check_keys_beyond(view: &dyn StorageReadView, opts: &IntegrityOptions, sink: &Sink) {
    let mut tables = Vec::new();
    if opts.trie {
        tables.extend([ACCOUNT_TRIE_NODES, STORAGE_TRIE_NODES]);
    }
    if opts.flat {
        tables.extend([ACCOUNT_FLATKEYVALUE, STORAGE_FLATKEYVALUE]);
    }
    for table in tables {
        let iter = match view.prefix_iterator(table, &[16]) {
            Ok(iter) => iter,
            Err(e) => {
                sink.read_error(Location::Database, &e);
                continue;
            }
        };
        for item in iter.take(opts.max_problems.max(1)) {
            match item {
                Ok((key, value)) if !value.is_empty() => report_malformed_key(table, &key, sink),
                Ok(_) => {}
                Err(e) => sink.read_error(Location::Database, &e),
            }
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
    /// Cursors over the stored trie nodes, to find the ones the walk never reaches.
    account_nodes: Option<FlatCursor<'v>>,
    storage_nodes: Option<FlatCursor<'v>>,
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

    /// Drops the entries under a subtree that could not be walked, without reporting
    /// them: the reason is already reported.
    fn skip_subtree(&mut self, kind: &TrieKind, path: &[u8]) {
        let sink = self.sink;
        match kind {
            TrieKind::Account => {
                for c in [
                    &mut self.accounts_flat,
                    &mut self.storage_flat,
                    &mut self.account_nodes,
                    &mut self.storage_nodes,
                ]
                .into_iter()
                .flatten()
                {
                    c.skip_prefix(path, sink);
                }
            }
            TrieKind::Storage { prefix, .. } => {
                let mut full = prefix.clone();
                full.extend_from_slice(path);
                for c in [&mut self.storage_flat, &mut self.storage_nodes]
                    .into_iter()
                    .flatten()
                {
                    c.skip_prefix(&full, sink);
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
        let nodes = match kind {
            TrieKind::Account => self.account_nodes.as_mut(),
            TrieKind::Storage { .. } => self.storage_nodes.as_mut(),
        };
        if let Some(c) = nodes {
            c.pass(&self.buf, self.sink);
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
            // Rows under this account belong to its storage trie only while it has one;
            // otherwise they are what deleting the account or clearing its storage left.
            let prefix = storage_prefix(account);
            let live = state.storage_root != EMPTY_TRIE_HASH;
            for c in [&mut self.storage_flat, &mut self.storage_nodes]
                .into_iter()
                .flatten()
            {
                c.live = live.then(|| prefix.clone());
            }
            self.walk(
                TrieKind::Storage {
                    account,
                    prefix: prefix.clone(),
                },
                state.storage_root,
            );
            let sink = self.sink;
            for c in [&mut self.storage_flat, &mut self.storage_nodes]
                .into_iter()
                .flatten()
            {
                c.close_prefix(&prefix, sink);
                c.live = None;
            }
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
            // Without an account range, `scan_codes` verifies every stored bytecode.
            Ok(Some(raw)) => {
                if self.opts.account_range.is_some() {
                    verify_code_row(code_hash.as_bytes(), &raw, self.sink, self.counters);
                }
            }
            Err(e) => self.sink.read_error(Location::Code { code_hash }, &e),
        }
    }
}

/// Checks one `account_codes` row: the key is a hash, the value decodes as the store
/// decodes it, the bytecode hashes to the key, and the stored JUMPDEST bitmap is the
/// one the bytecode yields.
fn verify_code_row(key: &[u8], raw: &[u8], sink: &Sink, counters: &Counters) {
    bump(&counters.codes_verified);
    let Ok(bytes) = <[u8; 32]>::try_from(key) else {
        sink.report(
            ProblemKind::MalformedKey,
            Location::Database,
            None,
            None,
            format!(
                "account_codes key {} is not a 32-byte hash",
                hex_string(key)
            ),
        );
        return;
    };
    let code_hash = H256(bytes);
    let location = Location::Code { code_hash };
    let code = match decode_code_slice(&code_hash, raw) {
        Ok(code) => code,
        Err(e) => {
            sink.report(
                ProblemKind::CorruptCode,
                location,
                Some(code_hash),
                None,
                format!("stored bytecode does not decode: {e}"),
            );
            return;
        }
    };
    let actual = H256(keccak_hash(code.code()));
    if actual != code_hash {
        sink.report(
            ProblemKind::CorruptCode,
            location,
            Some(code_hash),
            Some(actual),
            "stored bytecode does not hash to its key",
        );
        return;
    }
    // A bitmap reads a missing byte as "no jump destination", so trailing zero bytes
    // do not change it.
    let trim = |b: &[u8]| -> usize { b.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1) };
    let stored = code.jumpdests();
    let computed = Code::compute_jumpdests(code.code());
    if stored.get(..trim(stored)) != computed.get(..trim(&computed)) {
        sink.report(
            ProblemKind::CorruptCode,
            location,
            Some(code_hash),
            None,
            "stored JUMPDEST bitmap differs from the one the bytecode yields",
        );
    }
}

/// Verifies every stored bytecode, referenced or not, in 16 key ranges.
fn scan_codes(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    sink: &Sink,
    counters: &Counters,
) -> Result<(), StoreError> {
    run_parallel("codes", 16, opts.workers, opts, counters, |group| {
        let first = (group as u8) << 4;
        let iter = match view.prefix_iterator(ACCOUNT_CODES, &[first]) {
            Ok(iter) => iter,
            Err(e) => return sink.read_error(Location::Database, &e),
        };
        for item in iter {
            match item {
                Ok((key, value)) => {
                    if key.first().is_none_or(|b| b >> 4 != first >> 4) {
                        break;
                    }
                    verify_code_row(&key, &value, sink, counters);
                }
                Err(e) => return sink.read_error(Location::Database, &e),
            }
        }
    })
}

/// Walks the account trie and every storage trie in 256 key ranges, matching the
/// stored nodes and flat entries against what the walk reaches.
fn walk_tries(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    root: H256,
    flat_frontier: Option<&[u8]>,
    sink: &Sink,
    counters: &Counters,
) -> Result<(), StoreError> {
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
        let flat = |table| {
            flat_frontier
                .and_then(|frontier| FlatCursor::new(view, table, &start, end, frontier, sink))
        };
        let nodes = |table| FlatCursor::new(view, table, &start, end, &[0xff], sink);
        let mut walker = TrieWalker {
            view,
            opts,
            sink,
            counters,
            start,
            end,
            accounts_flat: flat(ACCOUNT_FLATKEYVALUE),
            storage_flat: (!opts.accounts_only)
                .then(|| flat(STORAGE_FLATKEYVALUE))
                .flatten(),
            account_nodes: nodes(ACCOUNT_TRIE_NODES),
            storage_nodes: (!opts.accounts_only)
                .then(|| nodes(STORAGE_TRIE_NODES))
                .flatten(),
            code_cache: &code_cache,
            buf: Vec::with_capacity(160),
        };
        walker.walk(TrieKind::Account, root);
        for c in [
            &mut walker.accounts_flat,
            &mut walker.storage_flat,
            &mut walker.account_nodes,
            &mut walker.storage_nodes,
        ]
        .into_iter()
        .flatten()
        {
            c.drain(sink);
        }
        if let Some(c) = &walker.storage_flat {
            counters
                .leftover_flat_storage
                .fetch_add(c.leftovers, Ordering::Relaxed);
        }
        if let Some(c) = &walker.storage_nodes {
            counters
                .leftover_storage_nodes
                .fetch_add(c.leftovers, Ordering::Relaxed);
        }
        for c in [&walker.account_nodes, &walker.storage_nodes]
            .into_iter()
            .flatten()
        {
            counters
                .unreachable_trie_nodes
                .fetch_add(c.unreachable, Ordering::Relaxed);
        }
    })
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
    // The trie walk, or the first pass when it is off, already reports malformed keys.
    let first_report = !opts.trie && with_storage;
    for c in [Some(&mut accounts), storage.as_mut()]
        .into_iter()
        .flatten()
    {
        c.report_malformed = first_report;
    }
    let mut trie = StackTrie::new();
    while let Some((key, value)) = accounts.current.take() {
        accounts.advance(sink);
        let key = key.into_vec();
        let account = hash_from_nibbles(&key);
        if with_storage {
            bump(&counters.flat_accounts);
        }
        if let Some(storage) = storage.as_mut() {
            let prefix = storage_prefix(account);
            storage.skip_below(&prefix, sink);
            let state = match AccountState::decode(&value) {
                Ok(state) => Some(state),
                Err(e) => {
                    sink.report(
                        ProblemKind::UndecodableAccount,
                        Location::Account { account },
                        None,
                        None,
                        format!("flat account entry does not decode: {e}"),
                    );
                    None
                }
            };
            match state {
                // No storage trie: rows under the account are leftovers the reads skip.
                Some(state) if state.storage_root == EMPTY_TRIE_HASH => {
                    while let Some(k) = storage.current_key() {
                        if !k.starts_with(&prefix) {
                            break;
                        }
                        storage.leftovers += 1;
                        storage.advance(sink);
                    }
                }
                Some(state) => {
                    let mut storage_trie = StackTrie::new();
                    let mut slots = 0u64;
                    while let Some((slot_key, slot_value)) = &storage.current {
                        if !slot_key.starts_with(&prefix) {
                            break;
                        }
                        slots += 1;
                        let slot = slot_key.get(prefix.len()..).unwrap_or_default().to_vec();
                        if !storage_trie.push(slot, slot_value.to_vec()) {
                            sink.report(
                                ProblemKind::MalformedKey,
                                flat_location(slot_key),
                                None,
                                None,
                                "flat storage key out of order",
                            );
                        }
                        storage.advance(sink);
                    }
                    counters
                        .flat_storage_slots
                        .fetch_add(slots, Ordering::Relaxed);
                    let computed = storage_trie
                        .finish()
                        .map_or(EMPTY_TRIE_HASH, |h| h.finalize(&NativeCrypto));
                    if state.storage_root != computed {
                        sink.report(
                            ProblemKind::FlatStorageRootMismatch,
                            Location::Account { account },
                            Some(state.storage_root),
                            Some(computed),
                            "storage root rebuilt from the flat storage entries differs from \
                             the account's (a missing, altered or stale slot)",
                        );
                    }
                }
                None => storage.skip_prefix(&prefix, sink),
            }
        }
        trie.push(
            key.get(strip..).unwrap_or_default().to_vec(),
            value.into_vec(),
        );
    }
    if let Some(storage) = storage.as_mut() {
        storage.drain(sink);
        if first_report {
            counters
                .leftover_flat_storage
                .fetch_add(storage.leftovers, Ordering::Relaxed);
        }
    }
    trie.finish()
}

fn rebuild_flat_roots(
    view: &dyn StorageReadView,
    opts: &IntegrityOptions,
    expected_root: H256,
    sink: &Sink,
    counters: &Counters,
) -> Result<(), StoreError> {
    let children: Mutex<[Option<NodeHash>; 16]> = Mutex::new([None; 16]);
    run_parallel("flat", 16, opts.workers, opts, counters, |group| {
        let child = rebuild_flat_group(view, opts, group as u8, 1, true, sink, counters);
        let mut children = children.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(slot) = children.get_mut(group) {
            *slot = child;
        }
    })?;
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
    Ok(())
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

    /// A panicking worker leaves its ranges unchecked, so the check must fail rather
    /// than report a clean database.
    #[test]
    fn a_worker_panic_fails_the_check() {
        let opts = IntegrityOptions {
            progress_interval: None,
            ..Default::default()
        };
        let done = AtomicUsize::new(0);
        let result = run_parallel("test", 8, 3, &opts, &Counters::default(), |i| {
            assert_ne!(i, 5, "planted worker panic");
            done.fetch_add(1, Ordering::Relaxed);
        });
        assert!(result.is_err());
        assert_eq!(done.load(Ordering::Relaxed), 7);
        assert!(run_parallel("test", 8, 3, &opts, &Counters::default(), |_| {}).is_ok());
    }

    /// Pins the block keys the checker reads by against the ones the store writes.
    #[tokio::test]
    async fn block_keys_match_the_store() {
        use crate::{EngineType, api::tables::BODIES};
        use ethrex_common::types::{Block, BlockBody, Genesis};
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store
            .add_initial_state(Genesis {
                gas_limit: 30_000_000,
                ..Default::default()
            })
            .await
            .unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let header = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            gas_limit: genesis.gas_limit,
            timestamp: genesis.timestamp + 12,
            state_root: genesis.state_root,
            ..Default::default()
        };
        let hash = header.hash();
        store
            .add_block(Block::new(header, BlockBody::default()))
            .await
            .unwrap();
        store
            .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
            .await
            .unwrap();
        let view = store.backend_for_integrity().begin_snapshot_read().unwrap();
        assert_eq!(canonical_hash(view.as_ref(), 1).unwrap(), Some(hash));
        let key = block_hash_key(hash);
        assert!(view.get(HEADERS, &key).unwrap().is_some());
        assert!(view.get(BODIES, &key).unwrap().is_some());
        assert_eq!(
            view.get(BLOCK_NUMBERS, &key)
                .unwrap()
                .map(|b| decode_block_number(b).unwrap()),
            Some(1)
        );
    }

    /// Regression test for VOPR-Finding-1: corrupting the latest canonical header bytes
    /// while `FLUSHED_UPTO_KEY` is set must report `ProblemKind::CorruptHeader` and keep
    /// `durable_head` at the corrupted height instead of silently rewinding by 1.
    /// The block of an EthrexDB state is known, whatever other blocks have the same state root.
    #[tokio::test]
    async fn the_block_of_the_ethrexdb_state_is_checked_by_its_hash() {
        use crate::{EngineType, Store};
        use ethrex_common::{
            constants::DEFAULT_OMMERS_HASH,
            types::{Block, Genesis, compute_transactions_root},
        };
        use ethrex_rlp::encode::RLPEncode as _;

        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(Genesis::default()).await.unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let child = |parent: &BlockHeader, extra: &'static [u8]| BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            timestamp: parent.timestamp + 12,
            state_root: parent.state_root,
            transactions_root: compute_transactions_root(&[], &NativeCrypto),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            extra_data: extra.into(),
            ..Default::default()
        };
        let mut chain = vec![genesis.clone()];
        for number in 0..3 {
            chain.push(child(&chain[number], b""));
        }
        let fork = child(&chain[1], b"fork");
        let longer = child(&fork, b"fork");
        for header in chain[1..].iter().chain([&fork, &longer]) {
            let block = Block::new(header.clone(), BlockBody::default());
            store.add_block(block).await.unwrap();
        }
        let canonical = chain[1..].iter().map(|h| (h.number, h.hash())).collect();
        store
            .forkchoice_update(canonical, 3, chain[3].hash(), None, None)
            .await
            .unwrap();
        store.wait_for_persistence_idle().await.unwrap();

        let root = genesis.state_root;
        let check = |number: u64, hash: H256, root: H256, chain: bool| {
            let opts = IntegrityOptions {
                chain,
                trie: false,
                flat: false,
                ..Default::default()
            };
            let view = store.backend_for_integrity().begin_snapshot_read().unwrap();
            check_snapshot(view.as_ref(), &opts, Some((number, hash, root))).unwrap()
        };
        for scan in [false, true] {
            // Also on a fork, from where the node goes on after it has changed the canonical chain.
            for header in chain.iter().chain([&fork, &longer]) {
                let report = check(header.number, header.hash(), root, scan);
                assert!(report.is_consistent(), "{report}");
                assert_eq!(report.head.state_block, Some(header.number));
            }
            assert!(check(0, H256::zero(), root, scan).is_consistent());
            for (number, hash, root) in [
                (2, chain[1].hash(), root),
                (2, chain[2].hash(), H256::repeat_byte(1)),
                (2, H256::repeat_byte(1), root),
            ] {
                let report = check(number, hash, root, scan);
                assert_eq!(report.problems.len(), 1, "{report}");
                assert_eq!(report.problems[0].kind, ProblemKind::HeadStateUnavailable);
            }
        }

        // What a crash left above the head says nothing. The parent of this one is missing.
        let mut orphan = child(&chain[3], b"orphan");
        (orphan.number, orphan.parent_hash) = (5, H256::repeat_byte(1));
        store.add_block_headers(vec![orphan.clone()]).await.unwrap();
        let (row, hash) = (5u64.to_le_bytes().to_vec(), orphan.hash().encode_to_vec());
        store.write(CANONICAL_BLOCK_HASHES, row, hash).unwrap();
        let report = check(5, orphan.hash(), root, false);
        assert_eq!(report.problems.len(), 1, "{report}");
        assert_eq!(report.problems[0].kind, ProblemKind::HeadStateUnavailable);

        // A fork off block 1, as long as the node accepts, and one longer.
        let mut long = vec![child(&chain[1], b"long")];
        while long.len() < 4_097 {
            long.push(child(&long[long.len() - 1], b"long"));
        }
        store.add_block_headers(long.clone()).await.unwrap();
        for (index, accepted) in [(4_095, true), (4_096, false)] {
            let header = &long[index];
            let report = check(header.number, header.hash(), root, false);
            assert_eq!(report.is_consistent(), accepted, "{report}");
        }

        // The node executes block 2 again if the state is that of a block before it.
        store
            .delete(BODIES, block_hash_key(chain[2].hash()).to_vec())
            .unwrap();
        for header in &chain {
            let report = check(header.number, header.hash(), root, false);
            assert_eq!(report.is_consistent(), header.number >= 2, "{report}");
        }

        // A header on the way from the fork to the canonical chain.
        let mut damaged = fork.clone();
        damaged.gas_used = 1;
        store
            .write(
                HEADERS,
                block_hash_key(fork.hash()).to_vec(),
                damaged.encode_to_vec(),
            )
            .unwrap();
        for header in [&fork, &longer] {
            let report = check(3.min(header.number), header.hash(), root, false);
            assert_eq!(report.problems.len(), 1, "{report}");
            assert_eq!(report.problems[0].kind, ProblemKind::HeadStateUnavailable);
        }
    }

    #[tokio::test]
    async fn corrupt_latest_canonical_header_does_not_silently_rewind_durable_head() {
        use crate::EngineType;
        use ethrex_common::types::{Block, BlockBody, Genesis};

        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store
            .add_initial_state(Genesis {
                gas_limit: 30_000_000,
                ..Default::default()
            })
            .await
            .unwrap();
        let mut parent = store.get_block_header(0).unwrap().unwrap();
        let mut hashes = vec![parent.hash()];
        let mut canonical = Vec::new();
        for number in 1..=3u64 {
            let header = BlockHeader {
                parent_hash: parent.hash(),
                number,
                gas_limit: parent.gas_limit,
                timestamp: parent.timestamp + 12,
                state_root: parent.state_root,
                ..Default::default()
            };
            let hash = header.hash();
            store
                .add_block(Block::new(header.clone(), BlockBody::default()))
                .await
                .unwrap();
            hashes.push(hash);
            canonical.push((number, hash));
            parent = header;
        }
        store
            .forkchoice_update(canonical, 3, hashes[3], Some(2), Some(1))
            .await
            .unwrap();
        store.wait_for_persistence_idle().await.unwrap();

        // Ensure `FLUSHED_UPTO_KEY` is explicitly persisted at the tip (matching post-boot DBs).
        let backend = store.backend_for_integrity();
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(MISC_VALUES, FLUSHED_UPTO_KEY, &3u64.to_le_bytes())
                .unwrap();
            tx.commit().unwrap();
        }

        let base_opts = IntegrityOptions {
            trie: false,
            flat: false,
            chain: true,
            progress_interval: None,
            workers: 1,
            ..IntegrityOptions::default()
        };
        let clean =
            check_view(backend.begin_snapshot_read().unwrap().as_ref(), &base_opts).unwrap();
        assert!(clean.is_consistent(), "{clean:?}");
        assert_eq!(clean.head.durable_head, Some(3));

        // Flip a byte in the latest canonical header (block 3).
        let tip_key = block_hash_key(hashes[3]);
        let mut raw_tip = backend
            .begin_read()
            .unwrap()
            .get(HEADERS, &tip_key)
            .unwrap()
            .unwrap();
        let last_idx = raw_tip.len() - 1;
        raw_tip[last_idx] ^= 0x01;
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(HEADERS, &tip_key, &raw_tip).unwrap();
            tx.commit().unwrap();
        }

        for chain in [true, false] {
            let opts = IntegrityOptions {
                chain,
                ..base_opts.clone()
            };
            let report =
                check_view(backend.begin_snapshot_read().unwrap().as_ref(), &opts).unwrap();
            assert!(
                !report.is_consistent(),
                "corrupted tip header must not pass check_view (chain={chain}): {report:?}"
            );
            assert_eq!(
                report.head.durable_head,
                Some(3),
                "durable_head must NOT rewind past corrupt tip (chain={chain}): {report:?}"
            );
            assert_eq!(
                report.total_problems, 1,
                "corrupt tip header should be reported exactly once (chain={chain}): {report:?}"
            );
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.kind == ProblemKind::CorruptHeader
                        && p.location == Location::Block { number: 3 }
                        && p.expected == Some(hashes[3])),
                "expected CorruptHeader at block 3 (chain={chain}): {report:?}"
            );
        }

        // Also test the walk: delete block 3's header (legitimate missing unflushed tip)
        // while corrupting block 2's header — the walk must stop at block 2 and report it
        // instead of rewinding to block 1.
        let h2_key = block_hash_key(hashes[2]);
        let mut raw_h2 = backend
            .begin_read()
            .unwrap()
            .get(HEADERS, &h2_key)
            .unwrap()
            .unwrap();
        let h2_last = raw_h2.len() - 1;
        raw_h2[h2_last] ^= 0x01;
        {
            let mut tx = backend.begin_write().unwrap();
            tx.delete(HEADERS, &tip_key).unwrap();
            tx.put(HEADERS, &h2_key, &raw_h2).unwrap();
            tx.commit().unwrap();
        }

        for chain in [true, false] {
            let opts = IntegrityOptions {
                chain,
                ..base_opts.clone()
            };
            let report =
                check_view(backend.begin_snapshot_read().unwrap().as_ref(), &opts).unwrap();
            assert!(
                !report.is_consistent(),
                "corrupted header reached during durable walk must fail (chain={chain}): {report:?}"
            );
            assert_eq!(
                report.head.durable_head,
                Some(2),
                "durable_head must stop at corrupt block 2, not rewind to 1 (chain={chain}): {report:?}"
            );
            assert_eq!(
                report.total_problems, 1,
                "corrupt block 2 should be reported exactly once (chain={chain}): {report:?}"
            );
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.kind == ProblemKind::CorruptHeader
                        && p.location == Location::Block { number: 2 }
                        && p.expected == Some(hashes[2])),
                "expected CorruptHeader at block 2 (chain={chain}): {report:?}"
            );
        }
    }

    /// Regression test: a corrupt intermediate parent traversed during
    /// journal adoption (with no separate journal entry of its own) must still be reported
    /// as `ProblemKind::CorruptHeader` even when the durable head shares the disk state root.
    #[tokio::test]
    async fn corrupt_journal_parent_header_is_reported_even_when_head_shares_state_root() {
        use crate::EngineType;
        use ethrex_common::types::{Block, BlockBody, Genesis};

        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store
            .add_initial_state(Genesis {
                gas_limit: 30_000_000,
                ..Default::default()
            })
            .await
            .unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let mut parent = genesis.clone();
        let mut canonical = Vec::new();
        for number in 1..=3u64 {
            let header = BlockHeader {
                parent_hash: parent.hash(),
                number,
                gas_limit: parent.gas_limit,
                timestamp: parent.timestamp + 12,
                state_root: genesis.state_root,
                ..Default::default()
            };
            let hash = header.hash();
            store
                .add_block(Block::new(header.clone(), BlockBody::default()))
                .await
                .unwrap();
            canonical.push((number, hash));
            parent = header;
        }
        let h3_hash = parent.hash();
        store
            .forkchoice_update(canonical, 3, h3_hash, None, None)
            .await
            .unwrap();
        store.wait_for_persistence_idle().await.unwrap();

        // Store headers 4 and 5 above durable head 3, journaling only block 5 (same state_root).
        let h4 = BlockHeader {
            parent_hash: h3_hash,
            number: 4,
            gas_limit: parent.gas_limit,
            timestamp: parent.timestamp + 12,
            state_root: genesis.state_root,
            ..Default::default()
        };
        let h4_hash = h4.hash();
        let h5 = BlockHeader {
            parent_hash: h4_hash,
            number: 5,
            gas_limit: h4.gas_limit,
            timestamp: h4.timestamp + 12,
            state_root: genesis.state_root,
            ..Default::default()
        };
        let h5_hash = h5.hash();
        store.add_block_header(h4_hash, h4).await.unwrap();
        store.add_block_header(h5_hash, h5).await.unwrap();

        let backend = store.backend_for_integrity();
        let h4_key = block_hash_key(h4_hash);
        let mut raw_h4 = backend
            .begin_read()
            .unwrap()
            .get(HEADERS, &h4_key)
            .unwrap()
            .unwrap();
        let last = raw_h4.len() - 1;
        raw_h4[last] ^= 0x01;
        let entry_5 = JournalEntry {
            block_hash: h5_hash,
            parent_state_root: genesis.state_root,
            account_trie_diff: vec![],
            storage_trie_diff: vec![],
            account_flat_diff: vec![],
            storage_flat_diff: vec![],
        }
        .encode();
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(HEADERS, &h4_key, &raw_h4).unwrap();
            tx.put(STATE_HISTORY, &5u64.to_be_bytes(), &entry_5)
                .unwrap();
            tx.commit().unwrap();
        }

        let opts = IntegrityOptions {
            trie: false,
            flat: false,
            chain: true,
            progress_interval: None,
            workers: 1,
            ..IntegrityOptions::default()
        };
        let report = check_view(backend.begin_snapshot_read().unwrap().as_ref(), &opts).unwrap();
        assert!(!report.is_consistent(), "{report:?}");
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.kind == ProblemKind::CorruptHeader
                    && p.location == Location::Block { number: 4 }
                    && p.expected == Some(h4_hash)),
            "expected CorruptHeader for intermediate journal parent 4: {report:?}"
        );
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
