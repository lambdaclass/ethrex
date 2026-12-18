//! Keys-only warm-start persistence and cancellable idle-slot refill for [`FlatStateCache`],
//! `ShardedCodeCache`, and bounded disk-compatible trie-node warming.
//!
//! ## Consensus & Safety Invariants
//! 1. **Keys only (zero persisted values):** the checkpoint file stores strictly account
//!    addresses and `(account_idx, storage_slot)` keys — never balances, nonces, storage
//!    values, code hashes, bytecode, or state roots. Every value loaded at startup comes from
//!    an authoritative root-bound [`Store::try_state_view_no_cache`] snapshot.
//! 2. **Cryptographically hash-verified storage lookup:** every storage slot is resolved by
//!    walking the pinned account's storage trie directly with full cryptographic keccak hash
//!    verification on the root and every child node (`verified_storage_slot_no_cache`, flat-KV
//!    leaf shortcuts disabled) before publishing into [`FlatStateCache`], preventing stale
//!    pre-wipe flat-KV rows or stale trie nodes from ever leaking into execution.
//! 3. **Zero foreground contention & zero HyperClock pollution:** all flat account reads,
//!    verified storage trie walks, speculative bytecode reads, and worker genesis lookups use
//!    serial point reads with `fill_cache = false` (`get_pinned_no_cache_with`), never entering
//!    RocksDB's foreground `multi_get` pool (`ReadLane::Foreground`) or spawning trie workers.
//!    Flat-state peeks, fills, and code admissions are strictly non-blocking, non-evicting, and
//!    never allocate/rehash under shard locks, rechecking cancellation before and under locks.
//!    Raw trie-node prefetch is disabled on constrained hosts (SIGMA) and strictly probe-bounded
//!    + exact-disk-root-gated on large hosts.
//! 4. **Non-blocking startup & wait-free foreground priority:** checkpoint loading runs on a
//!    dedicated `park`/`unpark` OS worker thread *after* Auth-RPC binds and starts serving, and
//!    only inside a safe slot-phase window. Authenticated Auth-RPC admission, state-heavy public
//!    RPC, payload building, reorgs, and sync immediately cancel and pause all warming via a
//!    shared foreground guard with per-slice latched cancellation tokens and wait-free `unpark`.
//! 5. **Single-publisher crash-durable checkpointing:** the same worker keeps one opened datadir
//!    descriptor for its entire lifetime (Unix) and owns periodic and post-`store.shutdown()`
//!    checkpoint publication using exclusive `O_CREAT | O_EXCL | O_NOFOLLOW` (`0o600`) temp
//!    files, chunked cancellable writes, `sync_all` before `renameat`, atomic shutdown
//!    commit-state handoff right before rename, and propagated `fsync(&dir_fd)`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwapOption;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::BlockHeader;
use ethrex_common::{Address, H256, U256};
#[cfg(feature = "ethrexdb")]
use ethrex_storage::SaveHotPagesOutcome;
use ethrex_storage::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_FLATKEYVALUE, HEADERS, STORAGE_FLATKEYVALUE,
};
use ethrex_storage::{
    SpeculativeCodeWarm, SstFilterProbe, StateView, Store, TryStateViewOutcome,
    VerifiedAccountBatchItem, VerifiedBatchOutcome, VerifiedNodeCache, VerifiedSlotBatchItem,
    VerifiedStorageOwner,
};
use tracing::{debug, info, warn};

use crate::Blockchain;
use crate::flat_state_cache::{
    FlatStateCache, FlatStateView, SampledHotKeys, TryViewOutcome, WarmFillOutcome,
};

/// Default checkpoint filename inside the node datadir.
pub const WARM_START_KEYS_FILENAME: &str = "warm_start_keys.bin";

const FILE_MAGIC: &[u8; 8] = b"ERXWSKEY";
const FILE_VERSION: u32 = 1;
/// Header layout: magic (8) + version (4) + chain_id (8) + genesis_hash (32)
/// + accounts_len (4) + hot_accounts_len (4) + slots_len (4) + hot_slots_len (4).
const HEADER_LEN: usize = 8 + 4 + 8 + 32 + 4 + 4 + 4 + 4;
const TRAILER_LEN: usize = 4; // IEEE CRC32
const ACCOUNT_RECORD_LEN: usize = 20;
const SLOT_RECORD_LEN: usize = 4 + 32;

/// Hard cap on persisted checkpoint size (16 MiB) to bound memory and decode latency.
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Hard cap on persisted accounts.
pub const MAX_PERSIST_ACCOUNTS: usize = 32_768;
/// Hard cap on persisted storage slots.
pub const MAX_PERSIST_SLOTS: usize = 65_536;

/// Constrained host (SIGMA: <= 36 GiB RAM or <= 6 logical CPUs) refill caps.
pub const SIGMA_MAX_REFILL_ACCOUNTS: usize = 32_768;
pub const SIGMA_MAX_REFILL_SLOTS: usize = 65_536;
pub const SIGMA_MAX_CODE_BYTES: u64 = 128 * 1024 * 1024;
pub const SIGMA_MAX_CODE_DISK_ATTEMPTS: usize = 8_192;
/// Legacy raw-trie shard-queue probe cap (replaced by headroom-gated batched verified walks).
pub const SIGMA_MAX_TRIE_PROBES: usize = 0;

/// Fast host (UTILITY: > 36 GiB RAM and > 6 logical CPUs) refill caps.
pub const FAST_MAX_REFILL_ACCOUNTS: usize = 32_768;
pub const FAST_MAX_REFILL_SLOTS: usize = 65_536;
pub const FAST_MAX_CODE_BYTES: u64 = 256 * 1024 * 1024;
pub const FAST_MAX_CODE_DISK_ATTEMPTS: usize = 16_384;
/// Legacy raw-trie shard-queue probe cap (kept for compatibility; batched verified walks now warm
/// full-depth trie nodes directly under strict HyperClock headroom gates).
pub const FAST_MAX_TRIE_PROBES: usize = 2_048;

/// Prioritized hot column families whose L1..L6 SST filter and index blocks are pre-warmed on
/// cold restart. `ACCOUNT_CODES`, `ACCOUNT_TRIE_NODES`, and `STORAGE_TRIE_NODES` are intentionally
/// omitted because they enable `optimize_filters_for_hits` (dropping bottommost-level filters
/// where synthetic negative probes would read L6 data blocks unnecessarily; trie nodes are warmed
/// via authenticated verified walks below instead).
pub const SST_PROBE_TABLES: [&str; 4] = [
    HEADERS,
    ACCOUNT_CODE_METADATA,
    ACCOUNT_FLATKEYVALUE,
    STORAGE_FLATKEYVALUE,
];

/// Bounded L1..L6 SST filter/index warmup limits and HyperClock headroom ceilings.
pub const SIGMA_MAX_SST_PROBES: usize = 4_096;
pub const FAST_MAX_SST_PROBES: usize = 4_096;
pub const SIGMA_SST_BATCH_KEYS: usize = 8;
pub const FAST_SST_BATCH_KEYS: usize = 16;
pub const SIGMA_SST_CACHE_CEILING_PCT: u64 = 50;
pub const FAST_SST_CACHE_CEILING_PCT: u64 = 65;
pub const SIGMA_MAX_SST_CACHE_GROWTH_BYTES: u64 = 4_500 * 1024 * 1024;
pub const FAST_MAX_SST_CACHE_GROWTH_BYTES: u64 = 6_500 * 1024 * 1024;

/// Dynamic `fill_cache` headroom ceilings for batched verified trie walks.
pub const SIGMA_TRIE_FILL_CEILING_PCT: u64 = 60;
pub const FAST_TRIE_FILL_CEILING_PCT: u64 = 75;
pub const SIGMA_MAX_TRIE_FILL_GROWTH_BYTES: u64 = 1_536 * 1024 * 1024;
pub const FAST_MAX_TRIE_FILL_GROWTH_BYTES: u64 = 2_560 * 1024 * 1024;

/// Byte- and entry-bounded verified interior-node memoization caps.
pub const SIGMA_VERIFIED_NODE_CACHE_ENTRIES: usize = 4_096;
pub const SIGMA_VERIFIED_NODE_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub const FAST_VERIFIED_NODE_CACHE_ENTRIES: usize = 8_192;
pub const FAST_VERIFIED_NODE_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Bounded post-restart EthrexDB `S3FifoPageCache` hot-page rehydration budgets:
/// - `SIGMA` (<= 36 GiB or <= 6 CPUs): warm up to `2 GiB`, leaving `>= 2 GiB` of the `4 GiB` page
///   cache free for live incoming blocks.
/// - `UTILITY` (> 36 GiB and > 6 CPUs): warm up to `8 GiB`, leaving `>= 8 GiB` of the `16–24 GiB`
///   page cache free for live incoming blocks.
pub const SIGMA_MAX_HOT_PAGE_WARM_BYTES: usize = 2 * 1024 * 1024 * 1024;
pub const FAST_MAX_HOT_PAGE_WARM_BYTES: usize = 8 * 1024 * 1024 * 1024;

const CONSTRAINED_MEM_BYTES: u64 = 36 * 1024 * 1024 * 1024;
const CONSTRAINED_THREADS: usize = 6;

/// Accounts verified per batched level-by-level MPT walk before draining slots, codes, and SSTs.
const ACCOUNT_BATCH_SIZE: usize = 32;
/// Maximum hot accounts scanned before interleaving an overflow hot-slot round-robin turn.
const MICROBATCH_ACCOUNTS_BEFORE_OVERFLOW: usize = 16;
/// Maximum storage slots verified per batched level-by-level MPT walk.
const SLOT_BATCH_SIZE: usize = 64;
/// Maximum owners grouped into one batched storage-slot turn.
const MAX_OWNERS_PER_SLOT_BATCH: usize = 8;
/// Maximum storage slots warmed for one owner before yielding round-robin to other owners
/// so a slot-heavy contract never starves neighbors in a short window.
const MAX_SLOTS_PER_OWNER_TURN: usize = 8;
/// Maximum unique code hashes warmed per interleaved micro-batch.
const CODES_PER_MICROBATCH: usize = 16;
/// Small SST filter probe batches interleaved per flat-state micro-batch so both SST filter
/// warming and hot flat-state refill make immediate progress from the first idle window.
const SST_BATCHES_PER_INTERLEAVE: usize = 2;

/// Ethereum L1 slot cadence (12 seconds) for slot-phase cutoff calculation.
const SLOT_DURATION_MS: u64 = 12_000;
const SIGMA_SLOT_GUARD_MS: u64 = 2_000;
const FAST_SLOT_GUARD_MS: u64 = 1_000;
const MIN_SAFE_WINDOW_MS: u64 = 200;
const SIGMA_MAX_SLOT_WALL_MS: u64 = 6_000;
const FAST_MAX_SLOT_WALL_MS: u64 = 8_000;
const SIGMA_MAX_SLOT_OPS: usize = 65_536;
const FAST_MAX_SLOT_OPS: usize = 131_072;
/// Maximum duration a single pinned RocksDB snapshot / `PinnedTrieRoot` is held before releasing
/// and re-checking foreground / slot state.
const MAX_SNAPSHOT_QUANTUM: Duration = Duration::from_millis(500);

/// Startup refill expires after this monotonic duration so stale keys are always disposed.
pub const STARTUP_REFILL_TTL: Duration = Duration::from_secs(300);

/// Periodic checkpoint cadence and relative block threshold.
const INITIAL_CHECKPOINT_DELAY: Duration = Duration::from_secs(120);
const INITIAL_CHECKPOINT_MIN_BLOCKS: u64 = 32;
const PERIODIC_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(300);
const CHECKPOINT_BACKOFF_BASE: Duration = Duration::from_secs(60);
const CHECKPOINT_BACKOFF_MAX: Duration = Duration::from_secs(600);
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(300);

/// Periodic EthrexDB hot-page hint checkpoint cadence (`SIGKILL` resilience).
#[cfg(feature = "ethrexdb")]
const HOT_PAGES_INITIAL_DELAY: Duration = Duration::from_secs(900);
#[cfg(feature = "ethrexdb")]
const HOT_PAGES_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(900);
#[cfg(feature = "ethrexdb")]
const HOT_PAGES_CANCEL_RETRY_DELAY: Duration = Duration::from_secs(60);
#[cfg(feature = "ethrexdb")]
const HOT_PAGES_ERROR_BACKOFF_BASE: Duration = Duration::from_secs(120);
#[cfg(feature = "ethrexdb")]
const HOT_PAGES_ERROR_BACKOFF_MAX: Duration = Duration::from_secs(900);

/// Per-key retry limit before skipping a poison key, consecutive error threshold for backoff,
/// and total session error ceiling.
const MAX_RETRIES_PER_KEY: u8 = 2;
const CONSECUTIVE_ERRORS_BACKOFF: usize = 4;
const MAX_TOTAL_SESSION_ERRORS: usize = 64;
const ERROR_BACKOFF_BASE: Duration = Duration::from_millis(250);
const ERROR_BACKOFF_MAX: Duration = Duration::from_secs(4);

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Decoded keys-only checkpoint payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmStartKeys {
    pub chain_id: u64,
    pub genesis_hash: H256,
    pub accounts: Vec<Address>,
    pub hot_account_count: usize,
    pub slots: Vec<(u32, H256)>,
    pub hot_slot_count: usize,
}

impl WarmStartKeys {
    pub fn from_sample(chain_id: u64, genesis_hash: H256, sample: SampledHotKeys) -> Self {
        Self {
            chain_id,
            genesis_hash,
            hot_account_count: sample.hot_account_count.min(sample.accounts.len()),
            accounts: sample.accounts,
            hot_slot_count: sample.hot_slot_count.min(sample.slots.len()),
            slots: sample.slots,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty() && self.slots.is_empty()
    }
}

/// Errors returned while decoding or validating a warm-start keys file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarmStartError {
    TooSmall,
    TooLarge,
    BadMagic,
    UnsupportedVersion(u32),
    ChecksumMismatch,
    ChainMismatch {
        expected_chain_id: u64,
        actual_chain_id: u64,
        expected_genesis: H256,
        actual_genesis: H256,
    },
    ExceedsLimits,
    InvalidFormat(&'static str),
    DuplicateKey(&'static str),
}

impl std::fmt::Display for WarmStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooSmall => write!(f, "warm-start checkpoint truncated"),
            Self::TooLarge => write!(f, "warm-start checkpoint exceeds size cap"),
            Self::BadMagic => write!(f, "warm-start checkpoint has invalid magic header"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported warm-start version {v}"),
            Self::ChecksumMismatch => write!(f, "warm-start checkpoint CRC32 mismatch"),
            Self::ChainMismatch {
                expected_chain_id,
                actual_chain_id,
                expected_genesis,
                actual_genesis,
            } => write!(
                f,
                "warm-start chain mismatch: expected ({expected_chain_id}, {expected_genesis:#x}), got ({actual_chain_id}, {actual_genesis:#x})"
            ),
            Self::ExceedsLimits => write!(f, "warm-start checkpoint exceeds entry caps"),
            Self::InvalidFormat(msg) => write!(f, "invalid warm-start format: {msg}"),
            Self::DuplicateKey(kind) => write!(f, "duplicate {kind} in warm-start checkpoint"),
        }
    }
}

/// Host-adaptive bounds controlling refill volume, per-slot work, and cache admissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmStartLimits {
    pub is_constrained: bool,
    pub max_accounts: usize,
    pub max_slots: usize,
    pub max_code_bytes: u64,
    pub max_code_disk_attempts: usize,
    pub max_trie_probes: usize,
    pub max_sst_probes: usize,
    pub sst_batch_keys: usize,
    pub sst_cache_ceiling_pct: u64,
    pub max_sst_cache_growth_bytes: u64,
    pub trie_fill_ceiling_pct: u64,
    pub max_trie_fill_growth_bytes: u64,
    pub verified_node_cache_entries: usize,
    pub verified_node_cache_bytes: usize,
    pub max_slot_wall_ms: u64,
    pub max_slot_ops: usize,
    pub slot_guard_ms: u64,
}

impl WarmStartLimits {
    /// Computes safe limits from host memory, CPU parallelism, and flat-state cache capacity.
    pub fn for_host(
        memory_limit_bytes: Option<u64>,
        parallelism: usize,
        cache_account_cap: usize,
        cache_slot_cap: usize,
    ) -> Self {
        let is_constrained = parallelism <= CONSTRAINED_THREADS
            || memory_limit_bytes.is_some_and(|m| m <= CONSTRAINED_MEM_BYTES);

        let (base_accts, base_slots, max_code_bytes, max_code_disk_attempts, max_trie_probes) =
            if is_constrained {
                (
                    SIGMA_MAX_REFILL_ACCOUNTS,
                    SIGMA_MAX_REFILL_SLOTS,
                    SIGMA_MAX_CODE_BYTES,
                    SIGMA_MAX_CODE_DISK_ATTEMPTS,
                    SIGMA_MAX_TRIE_PROBES,
                )
            } else {
                (
                    FAST_MAX_REFILL_ACCOUNTS,
                    FAST_MAX_REFILL_SLOTS,
                    FAST_MAX_CODE_BYTES,
                    FAST_MAX_CODE_DISK_ATTEMPTS,
                    FAST_MAX_TRIE_PROBES,
                )
            };

        let half_acct_cap = (cache_account_cap / 2).max(if cache_account_cap > 0 { 1 } else { 0 });
        let half_slot_cap = (cache_slot_cap / 2).max(if cache_slot_cap > 0 { 1 } else { 0 });

        Self {
            is_constrained,
            max_accounts: base_accts.min(half_acct_cap),
            max_slots: base_slots.min(half_slot_cap),
            max_code_bytes,
            max_code_disk_attempts,
            max_trie_probes,
            max_sst_probes: if is_constrained {
                SIGMA_MAX_SST_PROBES
            } else {
                FAST_MAX_SST_PROBES
            },
            sst_batch_keys: if is_constrained {
                SIGMA_SST_BATCH_KEYS
            } else {
                FAST_SST_BATCH_KEYS
            },
            sst_cache_ceiling_pct: if is_constrained {
                SIGMA_SST_CACHE_CEILING_PCT
            } else {
                FAST_SST_CACHE_CEILING_PCT
            },
            max_sst_cache_growth_bytes: if is_constrained {
                SIGMA_MAX_SST_CACHE_GROWTH_BYTES
            } else {
                FAST_MAX_SST_CACHE_GROWTH_BYTES
            },
            trie_fill_ceiling_pct: if is_constrained {
                SIGMA_TRIE_FILL_CEILING_PCT
            } else {
                FAST_TRIE_FILL_CEILING_PCT
            },
            max_trie_fill_growth_bytes: if is_constrained {
                SIGMA_MAX_TRIE_FILL_GROWTH_BYTES
            } else {
                FAST_MAX_TRIE_FILL_GROWTH_BYTES
            },
            verified_node_cache_entries: if is_constrained {
                SIGMA_VERIFIED_NODE_CACHE_ENTRIES
            } else {
                FAST_VERIFIED_NODE_CACHE_ENTRIES
            },
            verified_node_cache_bytes: if is_constrained {
                SIGMA_VERIFIED_NODE_CACHE_BYTES
            } else {
                FAST_VERIFIED_NODE_CACHE_BYTES
            },
            max_slot_wall_ms: if is_constrained {
                SIGMA_MAX_SLOT_WALL_MS
            } else {
                FAST_MAX_SLOT_WALL_MS
            },
            max_slot_ops: if is_constrained {
                SIGMA_MAX_SLOT_OPS
            } else {
                FAST_MAX_SLOT_OPS
            },
            slot_guard_ms: if is_constrained {
                SIGMA_SLOT_GUARD_MS
            } else {
                FAST_SLOT_GUARD_MS
            },
        }
    }

    /// Detects limits for the current host and `flat_state` cache.
    pub fn detect(flat_state: &FlatStateCache) -> Self {
        let mem = ethrex_storage::detected_memory_limit_bytes().map(|m| m as u64);
        let cpus = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
        let (acct_cap, slot_cap) = flat_state.capacity_entries();
        Self::for_host(mem, cpus, acct_cap, slot_cap)
    }

    /// Maximum EthrexDB `S3FifoPageCache` bytes to rehydrate from persisted hot-page hints.
    pub const fn max_hot_page_warm_bytes(&self) -> usize {
        if self.is_constrained {
            SIGMA_MAX_HOT_PAGE_WARM_BYTES
        } else {
            FAST_MAX_HOT_PAGE_WARM_BYTES
        }
    }
}

/// Computes the safe remaining refill duration within the current 12-second Ethereum slot
/// phase relative to `head_timestamp`.
///
/// Returns `None` if `now_unix_ms` is already inside the pre-slot guard window or behind
/// Returns the unclamped safe duration remaining before `limits.slot_guard_ms` (up to 10s on
/// SIGMA, 11s on UTILITY) relative to `head_timestamp`, or `None` if inside the pre-slot guard.
fn compute_slot_phase_remaining_before_guard(
    now_unix_ms: u64,
    head_timestamp: u64,
    limits: WarmStartLimits,
) -> Option<Duration> {
    let head_ms = head_timestamp.saturating_mul(1_000);
    if now_unix_ms < head_ms {
        return None;
    }
    let elapsed_ms = now_unix_ms - head_ms;
    let phase_ms = elapsed_ms % SLOT_DURATION_MS;
    let until_next_slot_ms = SLOT_DURATION_MS - phase_ms;
    let safe_ms = until_next_slot_ms.checked_sub(limits.slot_guard_ms)?;
    if safe_ms < MIN_SAFE_WINDOW_MS {
        return None;
    }
    Some(Duration::from_millis(safe_ms))
}

/// Computes the remaining safe refill window (clamped to `limits.max_slot_wall_ms`) relative to
/// `head_timestamp` (so warming never runs across an imminent head or slot boundary).
pub fn compute_slot_phase_window(
    now_unix_ms: u64,
    head_timestamp: u64,
    limits: WarmStartLimits,
) -> Option<Duration> {
    let safe = compute_slot_phase_remaining_before_guard(now_unix_ms, head_timestamp, limits)?;
    Some(safe.min(Duration::from_millis(limits.max_slot_wall_ms)))
}

/// Returns the 12-second slot index phased to `head_timestamp` so per-slot budget rollovers
/// align exactly with [`compute_slot_phase_window`]'s slot boundaries regardless of Unix offset.
fn phased_slot_index(now_unix_ms: u64, head_timestamp: u64) -> u64 {
    let head_ms = head_timestamp.saturating_mul(1_000);
    let phase_offset = head_ms % SLOT_DURATION_MS;
    now_unix_ms.saturating_sub(phase_offset) / SLOT_DURATION_MS
}

/// Returns how long to wait until the next safe slot-phase window begins when
/// [`compute_slot_phase_window`] returned `None` or the per-slot cap was exhausted.
fn wait_until_safe_slot(now_unix_ms: u64, head_timestamp: u64) -> Duration {
    let head_ms = head_timestamp.saturating_mul(1_000);
    if now_unix_ms < head_ms {
        let skew_ms = head_ms - now_unix_ms;
        return Duration::from_millis(skew_ms.clamp(100, SLOT_DURATION_MS));
    }
    let elapsed_ms = now_unix_ms - head_ms;
    let phase_ms = elapsed_ms % SLOT_DURATION_MS;
    let until_next_slot_ms = SLOT_DURATION_MS - phase_ms;
    let wait_ms = until_next_slot_ms.saturating_add(50);
    Duration::from_millis(wait_ms.clamp(100, SLOT_DURATION_MS))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Age after which a valid existing checkpoint on disk may be replaced by a complete fresh
/// sample even if the active working set shrank below 50% (genuine workload turnover).
const CHECKPOINT_STALE_REFRESH_AGE_SECS: u64 = 3_600;

/// Atomic handoff state between shutdown timeout cancellation and atomic `renameat` commit.
///
/// Guarantees that once the caller times out and cancels (`try_cancel()` -> `true`), the
/// worker will NEVER enter `renameat`; conversely, if the worker already entered `renameat`
/// (`try_begin_commit()` -> `true`), the caller knows commit is in flight and waits briefly.
#[derive(Debug, Default)]
pub struct ShutdownCommitState(AtomicU8);

impl ShutdownCommitState {
    const IDLE: u8 = 0;
    const COMMITTING: u8 = 1;
    const CANCELLED: u8 = 2;

    pub fn new() -> Self {
        Self(AtomicU8::new(Self::IDLE))
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::CANCELLED
    }

    /// Transitions `IDLE -> COMMITTING` right before `renameat`. Returns `false` if the
    /// shutdown caller already timed out and cancelled publication.
    #[inline]
    pub fn try_begin_commit(&self) -> bool {
        self.0
            .compare_exchange(
                Self::IDLE,
                Self::COMMITTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Transitions `IDLE -> CANCELLED` on shutdown timeout. Returns `true` iff cancellation
    /// won the race before `renameat`, or `false` if commit is already in flight.
    #[inline]
    pub fn try_cancel(&self) -> bool {
        self.0
            .compare_exchange(
                Self::IDLE,
                Self::CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

/// Bitwise IEEE 802.3 CRC32 (zero external dependencies, deterministic across platforms),
/// checking `should_abort` / `deadline` every 64 KiB so large checkpoint encode/decode never
/// outruns foreground arrival or a slice deadline.
fn crc32_ieee_cancellable(
    bytes: &[u8],
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
) -> Option<u32> {
    let mut crc = 0xFFFF_FFFFu32;
    for chunk in bytes.chunks(READ_CHUNK_BYTES) {
        if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
            return None;
        }
        for &b in chunk {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }
    Some(!crc)
}

#[cfg(test)]
fn crc32_ieee(bytes: &[u8]) -> u32 {
    crc32_ieee_cancellable(bytes, None, &|| false).unwrap_or(0)
}

/// Serializes `keys` into the versioned, CRC32-protected binary checkpoint format.
pub fn encode_keys(keys: &WarmStartKeys) -> Result<Vec<u8>, WarmStartError> {
    match encode_keys_cancellable(keys, None, &|| false)? {
        Some(buf) => Ok(buf),
        None => Err(WarmStartError::InvalidFormat("encode aborted")),
    }
}

/// Cancellable variant of [`encode_keys`] that checks `should_abort` / `deadline` periodically
/// throughout deduplication, serialization, and CRC32 computation.
fn encode_keys_cancellable(
    keys: &WarmStartKeys,
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
) -> Result<Option<Vec<u8>>, WarmStartError> {
    const CHECK_EVERY: usize = 1_024;
    let aborted = || should_abort() || deadline.is_some_and(|d| Instant::now() >= d);
    if aborted() {
        return Ok(None);
    }
    if keys.accounts.len() > MAX_PERSIST_ACCOUNTS || keys.slots.len() > MAX_PERSIST_SLOTS {
        return Err(WarmStartError::ExceedsLimits);
    }
    if keys.hot_account_count > keys.accounts.len() || keys.hot_slot_count > keys.slots.len() {
        return Err(WarmStartError::InvalidFormat(
            "hot prefix exceeds record count",
        ));
    }

    let total_len = HEADER_LEN
        .checked_add(keys.accounts.len().saturating_mul(ACCOUNT_RECORD_LEN))
        .and_then(|n| n.checked_add(keys.slots.len().saturating_mul(SLOT_RECORD_LEN)))
        .and_then(|n| n.checked_add(TRAILER_LEN))
        .ok_or(WarmStartError::TooLarge)?;
    if total_len > MAX_FILE_BYTES {
        return Err(WarmStartError::TooLarge);
    }

    let mut seen_accts: HashSet<Address> = HashSet::with_capacity(keys.accounts.len());
    for (i, &addr) in keys.accounts.iter().enumerate() {
        if i % CHECK_EVERY == 0 && aborted() {
            return Ok(None);
        }
        if !seen_accts.insert(addr) {
            return Err(WarmStartError::DuplicateKey("account"));
        }
    }
    let mut seen_slots: HashSet<(u32, H256)> = HashSet::with_capacity(keys.slots.len());
    let acct_count =
        u32::try_from(keys.accounts.len()).map_err(|_| WarmStartError::ExceedsLimits)?;
    for (i, &(acct_idx, slot)) in keys.slots.iter().enumerate() {
        if i % CHECK_EVERY == 0 && aborted() {
            return Ok(None);
        }
        if acct_idx >= acct_count {
            return Err(WarmStartError::InvalidFormat(
                "slot account_idx out of bounds",
            ));
        }
        if !seen_slots.insert((acct_idx, slot)) {
            return Err(WarmStartError::DuplicateKey("slot"));
        }
    }
    if aborted() {
        return Ok(None);
    }

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(FILE_MAGIC);
    out.extend_from_slice(&FILE_VERSION.to_le_bytes());
    out.extend_from_slice(&keys.chain_id.to_le_bytes());
    out.extend_from_slice(keys.genesis_hash.as_bytes());
    out.extend_from_slice(&acct_count.to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(keys.hot_account_count)
            .map_err(|_| WarmStartError::ExceedsLimits)?
            .to_le_bytes(),
    );
    out.extend_from_slice(
        &u32::try_from(keys.slots.len())
            .map_err(|_| WarmStartError::ExceedsLimits)?
            .to_le_bytes(),
    );
    out.extend_from_slice(
        &u32::try_from(keys.hot_slot_count)
            .map_err(|_| WarmStartError::ExceedsLimits)?
            .to_le_bytes(),
    );
    for (i, addr) in keys.accounts.iter().enumerate() {
        if i % CHECK_EVERY == 0 && aborted() {
            return Ok(None);
        }
        out.extend_from_slice(addr.as_bytes());
    }
    for (i, (acct_idx, slot)) in keys.slots.iter().enumerate() {
        if i % CHECK_EVERY == 0 && aborted() {
            return Ok(None);
        }
        out.extend_from_slice(&acct_idx.to_le_bytes());
        out.extend_from_slice(slot.as_bytes());
    }
    let Some(crc) = crc32_ieee_cancellable(&out, deadline, should_abort) else {
        return Ok(None);
    };
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(Some(out))
}

/// Decodes and validates a binary warm-start keys checkpoint, rejecting corrupted files,
/// wrong chain/genesis, out-of-bounds indices, and duplicate accounts or `(account, slot)` pairs.
pub fn decode_keys(
    bytes: &[u8],
    expected_chain_id: u64,
    expected_genesis_hash: H256,
) -> Result<WarmStartKeys, WarmStartError> {
    match decode_keys_cancellable(
        bytes,
        expected_chain_id,
        expected_genesis_hash,
        None,
        &|| false,
    )? {
        Some(keys) => Ok(keys),
        None => Err(WarmStartError::InvalidFormat("decode aborted")),
    }
}

/// Cancellable variant of [`decode_keys`] that checks `should_abort` / `deadline` throughout
/// CRC32 verification and account/slot decoding.
fn decode_keys_cancellable(
    bytes: &[u8],
    expected_chain_id: u64,
    expected_genesis_hash: H256,
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
) -> Result<Option<WarmStartKeys>, WarmStartError> {
    const CHECK_EVERY: usize = 1_024;
    let aborted = || should_abort() || deadline.is_some_and(|d| Instant::now() >= d);
    if aborted() {
        return Ok(None);
    }
    if bytes.len() > MAX_FILE_BYTES {
        return Err(WarmStartError::TooLarge);
    }
    if bytes.len() < HEADER_LEN + TRAILER_LEN {
        return Err(WarmStartError::TooSmall);
    }
    if &bytes[..8] != FILE_MAGIC {
        return Err(WarmStartError::BadMagic);
    }
    let payload_end = bytes.len() - TRAILER_LEN;
    let stored_crc = u32::from_le_bytes(
        bytes[payload_end..bytes.len()]
            .try_into()
            .map_err(|_| WarmStartError::TooSmall)?,
    );
    let Some(actual_crc) = crc32_ieee_cancellable(&bytes[..payload_end], deadline, should_abort)
    else {
        return Ok(None);
    };
    if actual_crc != stored_crc {
        return Err(WarmStartError::ChecksumMismatch);
    }

    let read_u32 = |off: usize| -> Result<u32, WarmStartError> {
        let slice: [u8; 4] = bytes[off..off + 4]
            .try_into()
            .map_err(|_| WarmStartError::TooSmall)?;
        Ok(u32::from_le_bytes(slice))
    };
    let read_u64 = |off: usize| -> Result<u64, WarmStartError> {
        let slice: [u8; 8] = bytes[off..off + 8]
            .try_into()
            .map_err(|_| WarmStartError::TooSmall)?;
        Ok(u64::from_le_bytes(slice))
    };

    let version = read_u32(8)?;
    if version != FILE_VERSION {
        return Err(WarmStartError::UnsupportedVersion(version));
    }
    let chain_id = read_u64(12)?;
    let genesis_hash = H256::from_slice(&bytes[20..52]);
    if chain_id != expected_chain_id || genesis_hash != expected_genesis_hash {
        return Err(WarmStartError::ChainMismatch {
            expected_chain_id,
            actual_chain_id: chain_id,
            expected_genesis: expected_genesis_hash,
            actual_genesis: genesis_hash,
        });
    }

    let accounts_len = read_u32(52)? as usize;
    let hot_account_count = read_u32(56)? as usize;
    let slots_len = read_u32(60)? as usize;
    let hot_slot_count = read_u32(64)? as usize;
    if accounts_len > MAX_PERSIST_ACCOUNTS || slots_len > MAX_PERSIST_SLOTS {
        return Err(WarmStartError::ExceedsLimits);
    }
    if hot_account_count > accounts_len || hot_slot_count > slots_len {
        return Err(WarmStartError::InvalidFormat(
            "hot prefix exceeds record count",
        ));
    }
    let expected_payload_len = HEADER_LEN
        .checked_add(accounts_len.saturating_mul(ACCOUNT_RECORD_LEN))
        .and_then(|n| n.checked_add(slots_len.saturating_mul(SLOT_RECORD_LEN)))
        .ok_or(WarmStartError::TooLarge)?;
    if expected_payload_len != payload_end {
        return Err(WarmStartError::InvalidFormat(
            "payload length does not match header counts",
        ));
    }

    let mut offset = HEADER_LEN;
    let mut accounts = Vec::with_capacity(accounts_len);
    let mut seen_accounts: HashSet<Address> = HashSet::with_capacity(accounts_len);
    for i in 0..accounts_len {
        if i % CHECK_EVERY == 0 && aborted() {
            return Ok(None);
        }
        let addr = Address::from_slice(&bytes[offset..offset + ACCOUNT_RECORD_LEN]);
        if !seen_accounts.insert(addr) {
            return Err(WarmStartError::DuplicateKey("account"));
        }
        accounts.push(addr);
        offset += ACCOUNT_RECORD_LEN;
    }

    let mut slots = Vec::with_capacity(slots_len);
    let mut seen_slots: HashSet<(u32, H256)> = HashSet::with_capacity(slots_len);
    for i in 0..slots_len {
        if i % CHECK_EVERY == 0 && aborted() {
            return Ok(None);
        }
        let acct_idx = read_u32(offset)?;
        offset += 4;
        if (acct_idx as usize) >= accounts_len {
            return Err(WarmStartError::InvalidFormat(
                "slot account_idx out of bounds",
            ));
        }
        let slot = H256::from_slice(&bytes[offset..offset + 32]);
        offset += 32;
        if !seen_slots.insert((acct_idx, slot)) {
            return Err(WarmStartError::DuplicateKey("slot"));
        }
        slots.push((acct_idx, slot));
    }

    Ok(Some(WarmStartKeys {
        chain_id,
        genesis_hash,
        accounts,
        hot_account_count,
        slots,
        hot_slot_count,
    }))
}

fn validate_checkpoint_filename(filename: &str) -> Result<(), String> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
    {
        return Err(format!(
            "invalid warm-start checkpoint filename: {filename:?}"
        ));
    }
    Ok(())
}

/// Summary counts read from an existing fully validated (CRC32 + schema) checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExistingCheckpointCounts {
    total_keys: usize,
    hot_keys: usize,
}

/// Outcome of cancellable checkpoint loading.
#[derive(Debug)]
enum LoadCheckpointOutcome {
    Loaded {
        keys: WarmStartKeys,
        mtime_secs: Option<u64>,
    },
    NotFound,
    Aborted,
}

const READ_CHUNK_BYTES: usize = 64 * 1024;

#[cfg(unix)]
fn open_datadir_fd(datadir: &Path) -> Result<Option<rustix::fd::OwnedFd>, String> {
    use rustix::fs::{Mode, OFlags};
    match rustix::fs::open(
        datadir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(err) => Err(format!(
            "failed to open warm-start datadir {}: {err}",
            datadir.display()
        )),
    }
}

fn read_file_bounded_cancellable(
    mut file: File,
    file_len: u64,
    path_display: &Path,
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
) -> Result<Option<Vec<u8>>, String> {
    if file_len > MAX_FILE_BYTES as u64 {
        return Err(format!(
            "warm-start checkpoint {} exceeds {} bytes",
            path_display.display(),
            MAX_FILE_BYTES
        ));
    }
    let cap = usize::try_from(file_len).unwrap_or(0).min(MAX_FILE_BYTES);
    let mut buf = Vec::with_capacity(cap);
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    loop {
        if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(None);
        }
        let n = file
            .read(&mut chunk)
            .map_err(|e| format!("failed to read {}: {e}", path_display.display()))?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > MAX_FILE_BYTES {
            return Err(format!(
                "warm-start checkpoint {} exceeded {} bytes while reading",
                path_display.display(),
                MAX_FILE_BYTES
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(None);
    }
    Ok(Some(buf))
}

#[cfg(unix)]
fn load_checkpoint_from_dir_fd(
    dir_fd: &rustix::fd::OwnedFd,
    datadir_display: &Path,
    filename: &str,
    expected_chain_id: u64,
    expected_genesis_hash: H256,
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
) -> Result<LoadCheckpointOutcome, String> {
    use rustix::fs::{FileType, Mode, OFlags};
    if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(LoadCheckpointOutcome::Aborted);
    }
    let path_display = datadir_display.join(filename);
    let dir_stat = rustix::fs::fstat(dir_fd)
        .map_err(|e| format!("failed to fstat warm-start datadir: {e}"))?;
    if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(LoadCheckpointOutcome::Aborted);
    }
    let file_fd = match rustix::fs::openat(
        dir_fd,
        filename,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(LoadCheckpointOutcome::NotFound),
        Err(err) => {
            return Err(format!("failed to open {}: {err}", path_display.display()));
        }
    };
    if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(LoadCheckpointOutcome::Aborted);
    }
    let file_stat = rustix::fs::fstat(&file_fd)
        .map_err(|e| format!("failed to fstat {}: {e}", path_display.display()))?;
    if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(LoadCheckpointOutcome::Aborted);
    }
    if FileType::from_raw_mode(file_stat.st_mode) != FileType::RegularFile {
        return Err(format!(
            "refusing non-regular warm-start file {}",
            path_display.display()
        ));
    }
    if file_stat.st_dev != dir_stat.st_dev {
        return Err(format!(
            "refusing warm-start file on different device {}",
            path_display.display()
        ));
    }
    let Ok(file_len) = u64::try_from(file_stat.st_size) else {
        return Err(format!(
            "invalid size for warm-start checkpoint {}",
            path_display.display()
        ));
    };
    let mtime_secs = u64::try_from(file_stat.st_mtime).ok();
    let Some(buf) = read_file_bounded_cancellable(
        File::from(file_fd),
        file_len,
        &path_display,
        deadline,
        should_abort,
    )?
    else {
        return Ok(LoadCheckpointOutcome::Aborted);
    };
    match decode_keys_cancellable(
        &buf,
        expected_chain_id,
        expected_genesis_hash,
        deadline,
        should_abort,
    )
    .map_err(|e| {
        format!(
            "invalid warm-start checkpoint {}: {e}",
            path_display.display()
        )
    })? {
        Some(keys) => Ok(LoadCheckpointOutcome::Loaded { keys, mtime_secs }),
        None => Ok(LoadCheckpointOutcome::Aborted),
    }
}

/// Cancellable, bounded-chunk checkpoint loader anchored to a single directory descriptor on Unix.
fn load_checkpoint_from_datadir_cancellable(
    datadir: &Path,
    filename: &str,
    expected_chain_id: u64,
    expected_genesis_hash: H256,
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
) -> Result<LoadCheckpointOutcome, String> {
    validate_checkpoint_filename(filename)?;
    if should_abort() || deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(LoadCheckpointOutcome::Aborted);
    }

    #[cfg(unix)]
    {
        let Some(dir_fd) = open_datadir_fd(datadir)? else {
            return Ok(LoadCheckpointOutcome::NotFound);
        };
        load_checkpoint_from_dir_fd(
            &dir_fd,
            datadir,
            filename,
            expected_chain_id,
            expected_genesis_hash,
            deadline,
            should_abort,
        )
    }

    #[cfg(not(unix))]
    {
        let _ = (datadir, filename, expected_chain_id, expected_genesis_hash);
        Err("warm-start anchored directory I/O requires a Unix platform".to_string())
    }
}

/// Safely reads and validates a checkpoint file inside `datadir` without following symlinks
/// or blocking on FIFOs/special files, anchored to a single directory descriptor on Unix.
pub fn load_checkpoint_from_datadir(
    datadir: &Path,
    filename: &str,
    expected_chain_id: u64,
    expected_genesis_hash: H256,
) -> Result<Option<WarmStartKeys>, String> {
    match load_checkpoint_from_datadir_cancellable(
        datadir,
        filename,
        expected_chain_id,
        expected_genesis_hash,
        None,
        &|| false,
    )? {
        LoadCheckpointOutcome::Loaded { keys, .. } => Ok(Some(keys)),
        LoadCheckpointOutcome::NotFound | LoadCheckpointOutcome::Aborted => Ok(None),
    }
}

#[cfg(unix)]
struct AnchoredTempFileGuard<'a> {
    dir_fd: &'a rustix::fd::OwnedFd,
    name: Option<String>,
}

#[cfg(unix)]
impl<'a> AnchoredTempFileGuard<'a> {
    fn new(dir_fd: &'a rustix::fd::OwnedFd, name: String) -> Self {
        Self {
            dir_fd,
            name: Some(name),
        }
    }

    fn disarm(&mut self) {
        self.name = None;
    }
}

#[cfg(unix)]
impl Drop for AnchoredTempFileGuard<'_> {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            let _ = rustix::fs::unlinkat(self.dir_fd, &name, rustix::fs::AtFlags::empty());
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn write_checkpoint_to_dir_fd(
    dir_fd: &rustix::fd::OwnedFd,
    datadir_display: &Path,
    filename: &str,
    keys: &WarmStartKeys,
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
    commit_state: Option<&ShutdownCommitState>,
) -> Result<usize, String> {
    use rustix::fs::{Mode, OFlags};
    let aborted = || {
        should_abort()
            || commit_state.is_some_and(ShutdownCommitState::is_cancelled)
            || deadline.is_some_and(|d| Instant::now() >= d)
    };
    if aborted() {
        return Err("warm-start checkpoint aborted before write".to_string());
    }
    let Some(encoded) = encode_keys_cancellable(keys, deadline, &aborted)
        .map_err(|e| format!("failed to encode warm-start keys: {e}"))?
    else {
        return Err("warm-start checkpoint aborted during encode".to_string());
    };
    if aborted() {
        return Err("warm-start checkpoint aborted before create".to_string());
    }
    let pid = std::process::id();

    let mut created: Option<(File, String)> = None;
    for attempt in 0..8u32 {
        if aborted() {
            return Err("warm-start checkpoint aborted before create".to_string());
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = now_unix_ms() ^ (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let tmp_name = format!(".{filename}.{pid}.{nonce:016x}.{seq}.tmp");
        match rustix::fs::openat(
            dir_fd,
            &tmp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => {
                created = Some((File::from(fd), tmp_name));
                break;
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(err) => {
                return Err(format!(
                    "failed to create temp checkpoint {}/{}: {err}",
                    datadir_display.display(),
                    tmp_name
                ));
            }
        }
    }
    let (mut file, tmp_name) =
        created.ok_or_else(|| "exhausted temp filename attempts for warm-start".to_string())?;
    let mut guard = AnchoredTempFileGuard::new(dir_fd, tmp_name.clone());

    const WRITE_CHUNK_BYTES: usize = 16 * 1024;
    for chunk in encoded.chunks(WRITE_CHUNK_BYTES) {
        if aborted() {
            return Err("warm-start checkpoint aborted during write".to_string());
        }
        file.write_all(chunk)
            .map_err(|e| format!("failed to write temp checkpoint: {e}"))?;
    }
    if aborted() {
        return Err("warm-start checkpoint aborted before sync".to_string());
    }
    // Only invoke blocking `sync_all()` + directory `fsync()` on clean shutdown
    // (`commit_state.is_some()`, after Auth-RPC has stopped). Periodic idle-slot Phase C
    // checkpoints are advisory keys-only hints protected by atomic `renameat` + CRC32 checksum,
    // so avoiding blocking `fsync()` guarantees Phase C can never stall an arriving SIGMA
    // `engine_newPayload` behind NVMe writeback.
    if commit_state.is_some() {
        file.sync_all()
            .map_err(|e| format!("failed to fsync temp checkpoint: {e}"))?;
    }
    drop(file);

    // Recheck deadline, cancellation, and atomic shutdown commit-state handoff right before
    // atomic replacement so a timed-out shutdown caller can never race with `renameat`.
    if aborted() {
        return Err("warm-start checkpoint aborted before rename".to_string());
    }
    if let Some(state) = commit_state
        && !state.try_begin_commit()
    {
        return Err("warm-start checkpoint aborted before rename".to_string());
    }

    rustix::fs::renameat(dir_fd, &tmp_name, dir_fd, filename).map_err(|e| {
        format!(
            "failed to atomically replace {}/{}: {e}",
            datadir_display.display(),
            filename
        )
    })?;
    guard.disarm();

    if commit_state.is_some() {
        rustix::fs::fsync(dir_fd).map_err(|e| {
            format!(
                "failed to fsync warm-start datadir {}: {e}",
                datadir_display.display()
            )
        })?;
    }
    Ok(encoded.len())
}

/// Writes `keys` atomically and crash-durably to `datadir/filename` using one anchored directory
/// handle (on Unix), exclusive `O_CREAT | O_EXCL | O_NOFOLLOW` (`0o600`) temp file, chunked
/// cancellable writes, `sync_all`, pre-rename cancellation/deadline recheck, `renameat`, and
/// propagated directory `fsync`.
pub fn write_checkpoint_to_datadir_with_cancel(
    datadir: &Path,
    filename: &str,
    keys: &WarmStartKeys,
    deadline: Option<Instant>,
    should_abort: &dyn Fn() -> bool,
) -> Result<usize, String> {
    validate_checkpoint_filename(filename)?;
    #[cfg(unix)]
    {
        let Some(dir_fd) = open_datadir_fd(datadir)? else {
            return Err(format!(
                "warm-start datadir {} does not exist",
                datadir.display()
            ));
        };
        write_checkpoint_to_dir_fd(
            &dir_fd,
            datadir,
            filename,
            keys,
            deadline,
            should_abort,
            None,
        )
    }

    #[cfg(not(unix))]
    {
        let _ = (datadir, filename, keys, deadline, should_abort);
        Err("warm-start anchored directory publication requires a Unix platform".to_string())
    }
}

/// Convenience wrapper for [`write_checkpoint_to_datadir_with_cancel`] with no deadline or
/// cancellation predicate.
pub fn write_checkpoint_to_datadir(
    datadir: &Path,
    filename: &str,
    keys: &WarmStartKeys,
) -> Result<usize, String> {
    write_checkpoint_to_datadir_with_cancel(datadir, filename, keys, None, &|| false)
}

/// Statistics produced by a single refill window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WarmWindowStats {
    pub accounts_read: usize,
    pub accounts_filled: usize,
    pub accounts_already_present: usize,
    pub accounts_contended: usize,
    pub accounts_shard_full: usize,
    pub slots_read: usize,
    pub slots_filled: usize,
    pub slots_already_present: usize,
    pub slots_contended: usize,
    pub slots_shard_full: usize,
    pub codes_resident: usize,
    pub codes_admitted: usize,
    pub codes_bytes_admitted: u64,
    pub trie_probes_sent: usize,
    pub trie_hits: usize,
    pub sst_probes_sent: usize,
    pub sst_probes_hits: usize,
    pub verified_disk_nodes: usize,
    pub verified_memo_hits: usize,
    pub verified_layer_hits: usize,
    pub ops_charged: usize,
    pub errors: usize,
}

impl WarmWindowStats {
    pub fn total_ops(&self) -> usize {
        self.ops_charged
    }

    pub fn merge(&mut self, other: Self) {
        self.accounts_read += other.accounts_read;
        self.accounts_filled += other.accounts_filled;
        self.accounts_already_present += other.accounts_already_present;
        self.accounts_contended += other.accounts_contended;
        self.accounts_shard_full += other.accounts_shard_full;
        self.slots_read += other.slots_read;
        self.slots_filled += other.slots_filled;
        self.slots_already_present += other.slots_already_present;
        self.slots_contended += other.slots_contended;
        self.slots_shard_full += other.slots_shard_full;
        self.codes_resident += other.codes_resident;
        self.codes_admitted += other.codes_admitted;
        self.codes_bytes_admitted = self
            .codes_bytes_admitted
            .saturating_add(other.codes_bytes_admitted);
        self.trie_probes_sent += other.trie_probes_sent;
        self.trie_hits += other.trie_hits;
        self.sst_probes_sent += other.sst_probes_sent;
        self.sst_probes_hits += other.sst_probes_hits;
        self.verified_disk_nodes += other.verified_disk_nodes;
        self.verified_memo_hits += other.verified_memo_hits;
        self.verified_layer_hits += other.verified_layer_hits;
        self.ops_charged += other.ops_charged;
        self.errors += other.errors;
    }
}

/// Outcome of stepping [`SstWarmState::step_batches`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SstStepOutcome {
    Progressed {
        probes_sent: usize,
        probes_hits: usize,
    },
    Done {
        probes_sent: usize,
        probes_hits: usize,
    },
    Cancelled {
        probes_sent: usize,
        probes_hits: usize,
    },
    Deferred {
        probes_sent: usize,
        probes_hits: usize,
    },
    Backoff {
        probes_sent: usize,
        probes_hits: usize,
        delay: Duration,
    },
}

/// Independent one-shot state for bounded L1..L6 SST filter/index pre-warming into RocksDB's
/// shared `HyperClockCache`.
///
/// Runs independently of `warm_start_keys.bin` and `FlatStateCache` availability/resets, uses
/// short-lived non-snapshot reads on `ReadLane::Speculative`, and enforces BOTH a live
/// lock-free cache-usage ceiling (`Cache::get_usage()`) and an incremental byte-growth cap.
pub struct SstWarmState {
    limits: WarmStartLimits,
    enumerated: bool,
    done: bool,
    probes: Vec<SstFilterProbe>,
    cursor: usize,
    bytes_added: u64,
    total_probes_sent: usize,
    total_probes_hits: usize,
    errors: usize,
    consecutive_errors: usize,
    current_batch_retries: u8,
    backoff_shift: u32,
    backoff_until: Option<Instant>,
}

impl SstWarmState {
    pub fn new(limits: WarmStartLimits) -> Self {
        Self {
            limits,
            enumerated: false,
            done: limits.max_sst_probes == 0 || limits.sst_batch_keys == 0,
            probes: Vec::new(),
            cursor: 0,
            bytes_added: 0,
            total_probes_sent: 0,
            total_probes_hits: 0,
            errors: 0,
            consecutive_errors: 0,
            current_batch_retries: 0,
            backoff_shift: 0,
            backoff_until: None,
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn totals(&self) -> (usize, usize, u64) {
        (
            self.total_probes_sent,
            self.total_probes_hits,
            self.bytes_added,
        )
    }

    fn has_cache_headroom(&self, store: &Store) -> Option<u64> {
        if self.bytes_added >= self.limits.max_sst_cache_growth_bytes {
            return None;
        }
        let (usage, capacity) = store.block_cache_usage_and_capacity()?;
        if capacity == 0 {
            return None;
        }
        let ceiling = capacity.saturating_mul(self.limits.sst_cache_ceiling_pct) / 100;
        (usage < ceiling).then_some(usage)
    }

    /// Executes up to `max_batches` small per-CF SST filter/index probe batches (strictly capped
    /// at `max_probes` total probes), stopping immediately on foreground cancellation, cache
    /// headroom ceiling, or pool saturation.
    pub fn step_batches(
        &mut self,
        store: &Store,
        should_stop: &(dyn Fn() -> bool + Sync),
        max_batches: usize,
        max_probes: usize,
    ) -> SstStepOutcome {
        if self.done {
            return SstStepOutcome::Done {
                probes_sent: 0,
                probes_hits: 0,
            };
        }
        if should_stop() {
            return SstStepOutcome::Cancelled {
                probes_sent: 0,
                probes_hits: 0,
            };
        }
        if max_batches == 0 || max_probes == 0 {
            return SstStepOutcome::Progressed {
                probes_sent: 0,
                probes_hits: 0,
            };
        }
        if self
            .backoff_until
            .is_some_and(|until| Instant::now() < until)
        {
            return SstStepOutcome::Progressed {
                probes_sent: 0,
                probes_hits: 0,
            };
        }
        self.backoff_until = None;
        if !store.has_read_cache() {
            self.done = true;
            return SstStepOutcome::Done {
                probes_sent: 0,
                probes_hits: 0,
            };
        }
        if self.has_cache_headroom(store).is_none() {
            self.done = true;
            self.probes.clear();
            self.probes.shrink_to_fit();
            return SstStepOutcome::Done {
                probes_sent: 0,
                probes_hits: 0,
            };
        }

        if !self.enumerated {
            let t0 = Instant::now();
            match store.hot_sst_filter_probe_keys(
                &SST_PROBE_TABLES,
                self.limits.max_sst_probes,
                should_stop,
            ) {
                Ok(probes) => {
                    if should_stop() {
                        return SstStepOutcome::Cancelled {
                            probes_sent: 0,
                            probes_hits: 0,
                        };
                    }
                    self.enumerated = true;
                    debug!(
                        candidates = probes.len(),
                        elapsed_ms = t0.elapsed().as_millis(),
                        "Enumerated hot L1..L6 SST filter/index warmup probes"
                    );
                    if probes.is_empty() {
                        self.done = true;
                        return SstStepOutcome::Done {
                            probes_sent: 0,
                            probes_hits: 0,
                        };
                    }
                    self.probes = probes;
                }
                Err(err) => {
                    debug!("SST filter probe enumeration failed: {err}");
                    self.errors += 1;
                    self.consecutive_errors += 1;
                    if self.errors >= MAX_TOTAL_SESSION_ERRORS {
                        self.done = true;
                        return SstStepOutcome::Done {
                            probes_sent: 0,
                            probes_hits: 0,
                        };
                    }
                    let delay = ERROR_BACKOFF_BASE
                        .saturating_mul(1u32 << self.backoff_shift.min(4))
                        .min(ERROR_BACKOFF_MAX);
                    self.backoff_shift = self.backoff_shift.saturating_add(1).min(4);
                    return SstStepOutcome::Backoff {
                        probes_sent: 0,
                        probes_hits: 0,
                        delay,
                    };
                }
            }
        }

        let mut sent = 0usize;
        let mut hits = 0usize;
        for _ in 0..max_batches {
            if should_stop() {
                return SstStepOutcome::Cancelled {
                    probes_sent: sent,
                    probes_hits: hits,
                };
            }
            let remaining_probes = max_probes.saturating_sub(sent);
            if remaining_probes == 0 {
                break;
            }
            if self.cursor >= self.probes.len() {
                self.done = true;
                self.probes.clear();
                self.probes.shrink_to_fit();
                return SstStepOutcome::Done {
                    probes_sent: sent,
                    probes_hits: hits,
                };
            }
            let Some(usage_before) = self.has_cache_headroom(store) else {
                self.done = true;
                self.probes.clear();
                self.probes.shrink_to_fit();
                return SstStepOutcome::Done {
                    probes_sent: sent,
                    probes_hits: hits,
                };
            };

            let table = self.probes[self.cursor].table;
            let mut end = self.cursor + 1;
            let max_end = (self.cursor + self.limits.sst_batch_keys.min(remaining_probes))
                .min(self.probes.len());
            // Group only consecutive same-CF probes that are ALREADY strictly sorted by key so
            // RocksDB receives sorted keys without reordering, making partial-cancellation
            // `cursor += attempted` exact 1-to-1.
            while end < max_end
                && self.probes[end].table == table
                && self.probes[end - 1].key < self.probes[end].key
            {
                end += 1;
            }
            let key_refs: Vec<&[u8]> = self.probes[self.cursor..end]
                .iter()
                .map(|p| p.key.as_slice())
                .collect();
            let batch_len = end - self.cursor;
            match store.warm_sst_probe_batch_until(table, &key_refs, should_stop) {
                Ok((batch_hits, attempted, completed)) => {
                    let net_delta = store
                        .block_cache_usage_and_capacity()
                        .map_or(0, |(usage_after, _)| {
                            usage_after.saturating_sub(usage_before)
                        });
                    // Conservative lower-bound charge per attempted probe so replacement-neutral
                    // fills still count against the incremental growth ceiling.
                    let floor_bytes = (attempted as u64).saturating_mul(4096);
                    self.bytes_added = self.bytes_added.saturating_add(net_delta.max(floor_bytes));
                    if completed {
                        self.cursor = end;
                        self.consecutive_errors = 0;
                        self.current_batch_retries = 0;
                        self.backoff_shift = 0;
                        sent += batch_len;
                        hits += batch_hits;
                        self.total_probes_sent += batch_len;
                        self.total_probes_hits += batch_hits;
                    } else if should_stop() {
                        let advance = attempted.min(batch_len);
                        self.cursor += advance;
                        self.current_batch_retries = 0;
                        sent += advance;
                        hits += batch_hits;
                        self.total_probes_sent += advance;
                        self.total_probes_hits += batch_hits;
                        return SstStepOutcome::Cancelled {
                            probes_sent: sent,
                            probes_hits: hits,
                        };
                    } else if attempted == 0 {
                        // Speculative pool deferred while busy with foreground work.
                        return SstStepOutcome::Deferred {
                            probes_sent: sent,
                            probes_hits: hits,
                        };
                    } else {
                        // Incomplete batch without cancellation: debit attempted probes against
                        // the slot op budget, apply per-batch retry cap so one poison SST cannot
                        // stall warmup indefinitely, and back off SST probing independently of
                        // flat-state refill.
                        let attempted_clamped = attempted.min(batch_len);
                        sent += attempted_clamped;
                        hits += batch_hits;
                        self.total_probes_sent += attempted_clamped;
                        self.total_probes_hits += batch_hits;
                        self.errors += 1;
                        self.consecutive_errors += 1;
                        self.current_batch_retries = self.current_batch_retries.saturating_add(1);
                        if self.current_batch_retries > MAX_RETRIES_PER_KEY {
                            self.cursor = end;
                            self.current_batch_retries = 0;
                        }
                        if self.errors >= MAX_TOTAL_SESSION_ERRORS {
                            self.done = true;
                            self.probes.clear();
                            self.probes.shrink_to_fit();
                            return SstStepOutcome::Done {
                                probes_sent: sent,
                                probes_hits: hits,
                            };
                        }
                        if self.consecutive_errors >= CONSECUTIVE_ERRORS_BACKOFF {
                            let delay = ERROR_BACKOFF_BASE
                                .saturating_mul(1u32 << self.backoff_shift.min(4))
                                .min(ERROR_BACKOFF_MAX);
                            self.backoff_shift = self.backoff_shift.saturating_add(1).min(4);
                            self.backoff_until = Some(Instant::now() + delay);
                            return SstStepOutcome::Backoff {
                                probes_sent: sent,
                                probes_hits: hits,
                                delay,
                            };
                        }
                        break;
                    }
                }
                Err(err) => {
                    debug!("SST filter probe batch({table}) failed: {err}");
                    self.errors += 1;
                    self.consecutive_errors += 1;
                    self.current_batch_retries = self.current_batch_retries.saturating_add(1);
                    if self.current_batch_retries > MAX_RETRIES_PER_KEY {
                        self.cursor = end;
                        self.current_batch_retries = 0;
                    }
                    if self.errors >= MAX_TOTAL_SESSION_ERRORS {
                        self.done = true;
                        self.probes.clear();
                        self.probes.shrink_to_fit();
                        return SstStepOutcome::Done {
                            probes_sent: sent,
                            probes_hits: hits,
                        };
                    }
                    if self.consecutive_errors >= CONSECUTIVE_ERRORS_BACKOFF {
                        let delay = ERROR_BACKOFF_BASE
                            .saturating_mul(1u32 << self.backoff_shift.min(4))
                            .min(ERROR_BACKOFF_MAX);
                        self.backoff_shift = self.backoff_shift.saturating_add(1).min(4);
                        self.backoff_until = Some(Instant::now() + delay);
                        return SstStepOutcome::Backoff {
                            probes_sent: sent,
                            probes_hits: hits,
                            delay,
                        };
                    }
                }
            }
        }

        if self.cursor >= self.probes.len() {
            self.done = true;
            self.probes.clear();
            self.probes.shrink_to_fit();
            SstStepOutcome::Done {
                probes_sent: sent,
                probes_hits: hits,
            }
        } else {
            SstStepOutcome::Progressed {
                probes_sent: sent,
                probes_hits: hits,
            }
        }
    }
}

/// Structured outcome returned by [`WarmStartSession::run_window`] so callers never busy-loop
/// on unavailable or contended state and can distinguish completion from expiry, cancellation,
/// contention, and errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmWindowOutcome {
    /// Window made forward progress and more work remains.
    Progressed(WarmWindowStats),
    /// Window encountered cache/control contention without making forward progress; caller
    /// should park briefly instead of immediately re-entering.
    Contended(WarmWindowStats),
    /// All scheduled keys in the session have been processed.
    Completed(WarmWindowStats),
    /// Session expired (TTL or total work budget reached); caller should dispose the session.
    Expired(WarmWindowStats),
    /// Session hit its total error limit; caller should dispose the session.
    Failed(WarmWindowStats),
    /// Cache tip mismatch, disabled cache, or missing state root; wait for head/gen/tip change.
    /// Carries any setup ops already accrued before unavailability was observed.
    Unavailable(WarmWindowStats),
    /// Interrupted by cancellation, foreground activity, or window deadline.
    Cancelled(WarmWindowStats),
    /// Repeated backend errors; wait for the suggested backoff before retrying.
    Backoff {
        stats: WarmWindowStats,
        delay: Duration,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefillPhase {
    /// Interleaved hot accounts (`0..hot_accounts_len`) + their hot slots + codes + trie.
    Hot,
    /// Interleaved warm accounts (`hot_accounts_len..accounts.len()`) + remaining warm slots.
    WarmAccounts,
    /// Remaining warm slots owned by hot accounts (`0..hot_accounts_len`).
    WarmSlotsOfHotAccounts,
    /// Drain any remaining queued code hashes & trie probes.
    DrainTail,
    Done,
}

/// Compressed per-account slot list built once at session initialization.
struct SlotCsr {
    offsets: Vec<usize>,
    slots: Vec<H256>,
}

impl SlotCsr {
    fn try_build(
        num_accounts: usize,
        pairs: &[(u32, H256)],
        should_stop: &dyn Fn() -> bool,
    ) -> Option<Self> {
        let mut counts = vec![0usize; num_accounts];
        for (i, &(acct_idx, _)) in pairs.iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            if let Some(c) = counts.get_mut(acct_idx as usize) {
                *c += 1;
            }
        }
        let mut offsets = Vec::with_capacity(num_accounts + 1);
        let mut sum = 0usize;
        for (i, c) in counts.iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            offsets.push(sum);
            sum += *c;
        }
        offsets.push(sum);

        let mut cursor = offsets[..num_accounts].to_vec();
        let mut slots = vec![H256::zero(); sum];
        for (i, &(acct_idx, slot)) in pairs.iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            let idx = acct_idx as usize;
            if idx < num_accounts {
                let pos = cursor[idx];
                slots[pos] = slot;
                cursor[idx] = pos + 1;
            }
        }
        Some(Self { offsets, slots })
    }

    #[inline]
    fn slots_for(&self, acct_idx: usize) -> &[H256] {
        let start = self.offsets[acct_idx];
        let end = self.offsets[acct_idx + 1];
        &self.slots[start..end]
    }
}

/// Result of processing one bounded batch of accounts or storage slots.
enum BatchStepOutcome {
    /// Batch processed cleanly (more work may remain).
    Continue,
    /// Stopped early due to op/time budget, pool deferral, or shard contention.
    Stopped { contended: bool },
    /// Terminal, cancelled, unavailable, or backoff window outcome.
    Early(WarmWindowOutcome),
}

/// Stateful, resumable, host-bounded warm-start refill session.
///
/// Selects a unified bounded working set `(accounts, slots)` at creation so slot owners can
/// never exceed `limits.max_accounts`, interleaves hot-slot owners with standalone hot accounts
/// and caps per-owner slot turns round-robin, verifies accounts and storage slots in level-by-level
/// cryptographic batches with bounded interior-node memoization and headroom-gated `fill_cache`,
/// tracks both full `FlatStateCache::generation()` and slot-only `slot_generation()` resets, and
/// isolates per-key/per-phase retries.
pub struct WarmStartSession {
    limits: WarmStartLimits,
    expires_at: Instant,
    accounts: Vec<Address>,
    hot_accounts_len: usize,
    hot_slots: SlotCsr,
    warm_slots: SlotCsr,
    phase: RefillPhase,
    acct_cursor: usize,
    /// Standalone hot accounts processed since the last overflow hot-slot interleave turn.
    accounts_in_microbatch: usize,
    /// Owners queued for round-robin batched slot warming in the current phase: `(owner_idx, sub_cursor)`.
    pending_slot_owners: VecDeque<(usize, usize)>,
    last_flat_generation: Option<u64>,
    last_slot_generation: Option<u64>,
    owner_cache_root: Option<H256>,
    /// Cryptographically authenticated [`VerifiedStorageOwner`] tokens resolved at
    /// `owner_cache_root`. `None` entry means the account is absent at this root.
    owner_roots: HashMap<u32, Option<VerifiedStorageOwner>>,
    /// Byte- and entry-bounded memoization cache of verified interior MPT nodes.
    verified_nodes: VerifiedNodeCache,
    /// Approximate HyperClockCache bytes added by headroom-gated trie fills during this session.
    trie_cache_bytes_added: u64,
    pending_codes: VecDeque<(H256, u8)>,
    seen_codes: HashSet<H256>,
    code_bytes_admitted: u64,
    code_disk_attempts: usize,
    /// Error accounting & per-key retry isolation.
    total_errors: usize,
    leaf_consecutive_errors: usize,
    code_consecutive_errors: usize,
    acct_retries: HashMap<u32, u8>,
    slot_retries: HashMap<(u32, bool, usize), u8>,
    backoff_shift: u32,
    /// Cumulative logical ops across the entire session (bounds re-runs after generation resets).
    total_ops_executed: usize,
    max_session_ops: usize,
}

impl WarmStartSession {
    /// Builds a bounded session from decoded `keys`, enforcing a unified account budget across
    /// both standalone accounts and slot owners and interleaving hot-slot owners with standalone
    /// hot accounts so even a short first window warms both hot accounts and hot storage slots.
    pub fn new(keys: WarmStartKeys, limits: WarmStartLimits, created_at: Instant) -> Self {
        match Self::try_new(keys, limits, created_at, &|| false) {
            Some(s) => s,
            None => unreachable!("try_new with &|| false never cancels"),
        }
    }

    /// Cancellable variant of [`Self::new`] that polls `should_stop` every 256 items across
    /// account/slot selection and CSR construction so foreground arrival aborts startup session
    /// setup immediately.
    pub fn try_new(
        keys: WarmStartKeys,
        limits: WarmStartLimits,
        created_at: Instant,
        should_stop: &dyn Fn() -> bool,
    ) -> Option<Self> {
        if should_stop() {
            return None;
        }
        let max_accts = limits.max_accounts;
        let max_slots = limits.max_slots;

        let mut selected_accounts: Vec<Address> = Vec::with_capacity(max_accts.min(4096));
        let mut old_to_new: HashMap<u32, u32> = HashMap::with_capacity(max_accts.min(4096));

        let admit_old_idx = |old_idx: u32,
                             limit: usize,
                             selected: &mut Vec<Address>,
                             map: &mut HashMap<u32, u32>|
         -> Option<u32> {
            if let Some(&new_idx) = map.get(&old_idx) {
                return Some(new_idx);
            }
            if selected.len() >= limit {
                return None;
            }
            let addr = *keys.accounts.get(old_idx as usize)?;
            let new_idx = u32::try_from(selected.len()).ok()?;
            selected.push(addr);
            map.insert(old_idx, new_idx);
            Some(new_idx)
        };

        // Partition hot candidates into distinct hot-slot owners and standalone hot accounts,
        // reserving up to half of `max_accts` for hot-slot owners and interleaving the two
        // streams 1-for-1 so the earliest micro-batches always warm both accounts and hot slots.
        let hot_slots_slice = &keys.slots[..keys.hot_slot_count.min(keys.slots.len())];
        let mut hot_slot_owners: Vec<u32> = Vec::new();
        let mut hot_slot_owner_set: HashSet<u32> = HashSet::new();
        for (i, &(old_idx, _)) in hot_slots_slice.iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            if hot_slot_owner_set.insert(old_idx) {
                hot_slot_owners.push(old_idx);
                if hot_slot_owners.len() >= max_accts {
                    break;
                }
            }
        }
        let hot_accts_in = keys.hot_account_count.min(keys.accounts.len());
        let mut standalone_hot: Vec<u32> = Vec::new();
        for old_idx in 0..hot_accts_in {
            if old_idx.is_multiple_of(256) && should_stop() {
                return None;
            }
            let Ok(idx_u32) = u32::try_from(old_idx) else {
                break;
            };
            if !hot_slot_owner_set.contains(&idx_u32) {
                standalone_hot.push(idx_u32);
            }
        }

        let hot_owner_reserve = hot_slot_owners.len().min(max_accts / 2);
        let standalone_hot_cap = max_accts.saturating_sub(hot_owner_reserve);
        let mut owner_iter = hot_slot_owners.into_iter().peekable();
        let mut standalone_iter = standalone_hot.into_iter().peekable();
        let mut standalone_admitted = 0usize;
        let mut overflow_hot_accts: Vec<u32> = Vec::new();
        let mut interleave_iters = 0usize;

        while selected_accounts.len() < max_accts
            && (owner_iter.peek().is_some() || standalone_iter.peek().is_some())
        {
            if interleave_iters.is_multiple_of(256) && should_stop() {
                return None;
            }
            interleave_iters += 1;
            if let Some(owner_idx) = owner_iter.next() {
                let _ = admit_old_idx(
                    owner_idx,
                    max_accts,
                    &mut selected_accounts,
                    &mut old_to_new,
                );
            }
            if selected_accounts.len() >= max_accts {
                break;
            }
            if let Some(sa_idx) = standalone_iter.next() {
                if standalone_admitted < standalone_hot_cap {
                    if admit_old_idx(sa_idx, max_accts, &mut selected_accounts, &mut old_to_new)
                        .is_some()
                    {
                        standalone_admitted += 1;
                    }
                } else {
                    overflow_hot_accts.push(sa_idx);
                }
            }
        }
        for (i, old_idx) in overflow_hot_accts.into_iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            if admit_old_idx(old_idx, max_accts, &mut selected_accounts, &mut old_to_new).is_none()
            {
                break;
            }
        }
        let hot_accounts_len = selected_accounts.len();

        let rem_cap = max_accts.saturating_sub(selected_accounts.len());
        let warm_owner_reserve = rem_cap / 2;
        let warm_standalone_limit = max_accts.saturating_sub(warm_owner_reserve);
        let mut overflow_warm_accts: Vec<u32> = Vec::new();
        for old_idx in hot_accts_in..keys.accounts.len() {
            if (old_idx - hot_accts_in).is_multiple_of(256) && should_stop() {
                return None;
            }
            let Ok(idx_u32) = u32::try_from(old_idx) else {
                break;
            };
            if admit_old_idx(
                idx_u32,
                warm_standalone_limit,
                &mut selected_accounts,
                &mut old_to_new,
            )
            .is_none()
            {
                overflow_warm_accts.push(idx_u32);
            }
        }

        // Admit warm-slot owners within unified `max_accts`, then map all slots whose owner
        // was admitted.
        let warm_slots_slice = &keys.slots[hot_slots_slice.len()..];
        for (i, &(old_idx, _)) in warm_slots_slice.iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            if selected_accounts.len() >= max_accts {
                break;
            }
            let _ = admit_old_idx(old_idx, max_accts, &mut selected_accounts, &mut old_to_new);
        }
        for (i, old_idx) in overflow_warm_accts.into_iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            if admit_old_idx(old_idx, max_accts, &mut selected_accounts, &mut old_to_new).is_none()
            {
                break;
            }
        }

        let mut selected_hot_slots: Vec<(u32, H256)> = Vec::new();
        let mut selected_warm_slots: Vec<(u32, H256)> = Vec::new();
        let mut total_slots = 0usize;
        for (i, &(old_idx, slot)) in hot_slots_slice.iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            if total_slots >= max_slots {
                break;
            }
            if let Some(&new_idx) = old_to_new.get(&old_idx) {
                selected_hot_slots.push((new_idx, slot));
                total_slots += 1;
            }
        }
        for (i, &(old_idx, slot)) in warm_slots_slice.iter().enumerate() {
            if i.is_multiple_of(256) && should_stop() {
                return None;
            }
            if total_slots >= max_slots {
                break;
            }
            if let Some(&new_idx) = old_to_new.get(&old_idx) {
                selected_warm_slots.push((new_idx, slot));
                total_slots += 1;
            }
        }

        let num_accounts = selected_accounts.len();
        let hot_slots = SlotCsr::try_build(num_accounts, &selected_hot_slots, should_stop)?;
        let warm_slots = SlotCsr::try_build(num_accounts, &selected_warm_slots, should_stop)?;
        if should_stop() {
            return None;
        }
        let phase = if num_accounts == 0 {
            RefillPhase::Done
        } else if hot_accounts_len > 0 {
            RefillPhase::Hot
        } else {
            RefillPhase::WarmAccounts
        };
        let max_session_ops = num_accounts
            .saturating_add(total_slots)
            .saturating_mul(2)
            .saturating_add(limits.max_code_disk_attempts)
            .saturating_add(limits.max_sst_probes)
            .max(1);

        Some(Self {
            limits,
            expires_at: created_at + STARTUP_REFILL_TTL,
            accounts: selected_accounts,
            hot_accounts_len,
            hot_slots,
            warm_slots,
            phase,
            acct_cursor: 0,
            accounts_in_microbatch: 0,
            pending_slot_owners: VecDeque::new(),
            last_flat_generation: None,
            last_slot_generation: None,
            owner_cache_root: None,
            owner_roots: HashMap::new(),
            verified_nodes: VerifiedNodeCache::new(
                limits.verified_node_cache_entries,
                limits.verified_node_cache_bytes,
            ),
            trie_cache_bytes_added: 0,
            pending_codes: VecDeque::new(),
            seen_codes: HashSet::new(),
            code_bytes_admitted: 0,
            code_disk_attempts: 0,
            total_errors: 0,
            leaf_consecutive_errors: 0,
            code_consecutive_errors: 0,
            acct_retries: HashMap::new(),
            slot_retries: HashMap::new(),
            backoff_shift: 0,
            total_ops_executed: 0,
            max_session_ops,
        })
    }

    pub fn is_done(&self) -> bool {
        self.phase == RefillPhase::Done
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at || self.total_ops_executed >= self.max_session_ops
    }

    pub fn selected_counts(&self) -> (usize, usize, usize) {
        (
            self.accounts.len(),
            self.hot_slots.slots.len(),
            self.warm_slots.slots.len(),
        )
    }

    pub fn expires_at(&self) -> Instant {
        self.expires_at
    }

    #[inline]
    fn charge_ops(&mut self, stats: &mut WarmWindowStats, window_ops: &mut usize, n: usize) {
        stats.ops_charged = stats.ops_charged.saturating_add(n);
        *window_ops = window_ops.saturating_add(n);
        self.total_ops_executed = self.total_ops_executed.saturating_add(n);
    }

    /// Returns `Some(current_usage)` iff `HyperClockCache` has headroom below the trie-fill
    /// ceiling AND this session's incremental trie-fill byte budget has not been reached.
    /// Fails closed (`None` -> `fill_cache = false`) when capacity is unknown or zero.
    fn has_trie_fill_headroom(
        store: &Store,
        bytes_added: u64,
        max_growth_bytes: u64,
        ceiling_pct: u64,
    ) -> Option<u64> {
        if bytes_added >= max_growth_bytes {
            return None;
        }
        let (usage, capacity) = store.block_cache_usage_and_capacity()?;
        if capacity == 0 {
            return None;
        }
        let ceiling = capacity.saturating_mul(ceiling_pct) / 100;
        (usage < ceiling).then_some(usage)
    }

    fn trie_cache_fill_headroom(&self, store: &Store) -> Option<u64> {
        Self::has_trie_fill_headroom(
            store,
            self.trie_cache_bytes_added,
            self.limits.max_trie_fill_growth_bytes,
            self.limits.trie_fill_ceiling_pct,
        )
    }

    fn charge_trie_fill_bytes(
        &mut self,
        store: &Store,
        usage_before: Option<u64>,
        filled_disk_nodes: usize,
    ) {
        if filled_disk_nodes == 0 {
            return;
        }
        let net_delta = match (usage_before, store.block_cache_usage_and_capacity()) {
            (Some(ub), Some((ua, _))) => ua.saturating_sub(ub),
            _ => 0,
        };
        // Conservative lower-bound charge per filled disk node so replacement-neutral fills
        // still consume the incremental growth budget and cannot churn the block cache.
        let floor_bytes = (filled_disk_nodes as u64).saturating_mul(4096);
        self.trie_cache_bytes_added = self
            .trie_cache_bytes_added
            .saturating_add(net_delta.max(floor_bytes));
    }

    /// Runs a single bounded, immediately cancellable refill window against `head_header`.
    #[allow(clippy::too_many_arguments)]
    pub fn run_window(
        &mut self,
        store: &Store,
        flat_state: &Arc<FlatStateCache>,
        head_header: &BlockHeader,
        cancel: &Arc<AtomicBool>,
        is_foreground_busy: &(dyn Fn() -> bool + Sync),
        deadline: Instant,
        max_window_ops: usize,
    ) -> WarmWindowOutcome {
        self.run_window_with_sst(
            store,
            flat_state,
            head_header,
            cancel,
            is_foreground_busy,
            deadline,
            max_window_ops,
            None,
        )
    }

    /// Like [`Self::run_window`], additionally interleaving small bounded L1..L6 SST filter/index
    /// probe batches from `sst_warm` alongside hot account, slot, and code refill.
    #[allow(clippy::too_many_arguments)]
    pub fn run_window_with_sst(
        &mut self,
        store: &Store,
        flat_state: &Arc<FlatStateCache>,
        head_header: &BlockHeader,
        cancel: &Arc<AtomicBool>,
        is_foreground_busy: &(dyn Fn() -> bool + Sync),
        deadline: Instant,
        max_window_ops: usize,
        mut sst_warm: Option<&mut SstWarmState>,
    ) -> WarmWindowOutcome {
        let now = Instant::now();
        if self.phase == RefillPhase::Done {
            return WarmWindowOutcome::Completed(WarmWindowStats::default());
        }
        if self.is_expired(now) {
            self.phase = RefillPhase::Done;
            return WarmWindowOutcome::Expired(WarmWindowStats::default());
        }
        if cancel.load(Ordering::Acquire) || is_foreground_busy() || now >= deadline {
            return WarmWindowOutcome::Cancelled(WarmWindowStats::default());
        }

        let fork = store.get_chain_config().fork(head_header.timestamp);
        let head_hash = head_header.hash();
        let (flat_view, flat_gen, slot_gen) = match flat_state.try_view_at(head_hash, fork) {
            TryViewOutcome::Attached {
                view,
                generation,
                slot_generation,
            } => (view, generation, slot_generation),
            TryViewOutcome::ContendedOrQueued => {
                return WarmWindowOutcome::Contended(WarmWindowStats::default());
            }
            TryViewOutcome::TipMismatch | TryViewOutcome::Disabled => {
                return WarmWindowOutcome::Unavailable(WarmWindowStats::default());
            }
        };
        if cancel.load(Ordering::Acquire) || is_foreground_busy() || Instant::now() >= deadline {
            return WarmWindowOutcome::Cancelled(WarmWindowStats::default());
        }

        // If `FlatStateCache` was fully cleared by a reorg/fork change OR had its slots
        // reset (`reset_slots_locked`) since our last window, restart eligible flat-key cursors
        // from the hot prefix within our original session ops/time budget while preserving
        // content-addressed code deduplication and verified interior-node memoization.
        if self.last_flat_generation != Some(flat_gen) {
            if self.last_flat_generation.is_some() {
                self.reset_flat_cursors_for_new_generation();
            }
            self.last_flat_generation = Some(flat_gen);
            self.last_slot_generation = Some(slot_gen);
        } else if self.last_slot_generation != Some(slot_gen) {
            if self.last_slot_generation.is_some() {
                self.reset_slot_cursors_for_slot_reset();
            }
            self.last_slot_generation = Some(slot_gen);
        }

        let effective_deadline = deadline.min(self.expires_at);
        let should_stop_io = || -> bool {
            cancel.load(Ordering::Acquire)
                || is_foreground_busy()
                || Instant::now() >= effective_deadline
        };

        let rem_session_ops = self.max_session_ops.saturating_sub(self.total_ops_executed);
        let op_budget = max_window_ops.min(rem_session_ops);
        if op_budget == 0 {
            if rem_session_ops == 0 {
                self.phase = RefillPhase::Done;
                return WarmWindowOutcome::Completed(WarmWindowStats::default());
            }
            return WarmWindowOutcome::Progressed(WarmWindowStats::default());
        }
        let mut stats = WarmWindowStats::default();
        let mut window_ops = 0usize;

        let state_root = head_header.state_root;
        // Charge setup snapshot binding against window/session budgets before issuing backend I/O.
        self.charge_ops(&mut stats, &mut window_ops, 1);
        let state_view = match store.try_state_view_speculative(state_root, &should_stop_io) {
            Ok(TryStateViewOutcome::Ready(view)) => view,
            Ok(TryStateViewOutcome::Pending | TryStateViewOutcome::Contended) => {
                return WarmWindowOutcome::Contended(stats);
            }
            Ok(TryStateViewOutcome::Cancelled) => {
                return WarmWindowOutcome::Cancelled(stats);
            }
            Ok(TryStateViewOutcome::Unavailable) => {
                return WarmWindowOutcome::Unavailable(stats);
            }
            Err(err) => {
                debug!("Warm-start try_state_view_speculative({state_root:#x}) failed: {err}");
                return self.record_window_error(stats);
            }
        };

        if self.owner_cache_root != Some(state_root) {
            self.owner_cache_root = Some(state_root);
            self.owner_roots.clear();
        }

        let mut progress_made = false;
        let mut saw_contention = false;
        let mut sst_deferred_this_window = false;

        let should_stop = |ops: usize| -> bool {
            ops >= op_budget || should_stop_io() || !flat_state.is_current(&flat_view)
        };

        while self.phase != RefillPhase::Done {
            if should_stop(window_ops) {
                break;
            }

            match self.phase {
                RefillPhase::Hot => {
                    // Drain newly-discovered (`cur == 0`), mid-turn (`cur % turn != 0`), or
                    // overdue overflow (`accounts_in_microbatch >= 16`) hot-slot owners BEFORE
                    // scanning more standalone hot accounts so hot slots are never starved.
                    let run_slots_first = !self.pending_slot_owners.is_empty()
                        && (self.acct_cursor >= self.hot_accounts_len
                            || self.accounts_in_microbatch >= MICROBATCH_ACCOUNTS_BEFORE_OVERFLOW
                            || self.pending_slot_owners.front().is_some_and(|&(_, cur)| {
                                cur == 0 || !cur.is_multiple_of(MAX_SLOTS_PER_OWNER_TURN)
                            }));
                    if run_slots_first {
                        let is_overflow_turn =
                            self.accounts_in_microbatch >= MICROBATCH_ACCOUNTS_BEFORE_OVERFLOW;
                        match self.step_slots_batch(
                            store,
                            &state_view,
                            &flat_view,
                            true,
                            op_budget,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &should_stop_io,
                        ) {
                            BatchStepOutcome::Continue => {
                                if is_overflow_turn {
                                    self.accounts_in_microbatch = 0;
                                }
                            }
                            BatchStepOutcome::Stopped { contended } => {
                                if contended {
                                    saw_contention = true;
                                }
                                break;
                            }
                            BatchStepOutcome::Early(early) => return early,
                        }
                    }

                    if self.acct_cursor < self.hot_accounts_len && !should_stop(window_ops) {
                        match self.step_accounts_batch(
                            store,
                            &state_view,
                            &flat_view,
                            true,
                            self.hot_accounts_len,
                            op_budget,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &should_stop_io,
                        ) {
                            BatchStepOutcome::Continue => {}
                            BatchStepOutcome::Stopped { contended } => {
                                if contended {
                                    saw_contention = true;
                                }
                                break;
                            }
                            BatchStepOutcome::Early(early) => return early,
                        }
                    }

                    let run_slots_after = !self.pending_slot_owners.is_empty()
                        && (self.acct_cursor >= self.hot_accounts_len
                            || self.accounts_in_microbatch >= MICROBATCH_ACCOUNTS_BEFORE_OVERFLOW
                            || self.pending_slot_owners.iter().any(|&(_, cur)| {
                                cur == 0 || !cur.is_multiple_of(MAX_SLOTS_PER_OWNER_TURN)
                            }));
                    if run_slots_after && !should_stop(window_ops) {
                        let is_overflow_turn =
                            self.accounts_in_microbatch >= MICROBATCH_ACCOUNTS_BEFORE_OVERFLOW;
                        match self.step_slots_batch(
                            store,
                            &state_view,
                            &flat_view,
                            true,
                            op_budget,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &should_stop_io,
                        ) {
                            BatchStepOutcome::Continue => {
                                if is_overflow_turn {
                                    self.accounts_in_microbatch = 0;
                                }
                            }
                            BatchStepOutcome::Stopped { contended } => {
                                if contended {
                                    saw_contention = true;
                                }
                                break;
                            }
                            BatchStepOutcome::Early(early) => return early,
                        }
                    }

                    if !self.pending_codes.is_empty() && !should_stop(window_ops) {
                        if let Some(early) = self.drain_codes(
                            store,
                            &should_stop_io,
                            CODES_PER_MICROBATCH,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &mut saw_contention,
                            &should_stop,
                        ) {
                            return early;
                        }
                        if saw_contention {
                            break;
                        }
                    }

                    if self.acct_cursor >= self.hot_accounts_len
                        && self.pending_slot_owners.is_empty()
                    {
                        self.accounts_in_microbatch = 0;
                        if self.hot_accounts_len < self.accounts.len() {
                            self.acct_cursor = self.hot_accounts_len;
                            self.phase = RefillPhase::WarmAccounts;
                        } else {
                            self.acct_cursor = 0;
                            self.phase = RefillPhase::WarmSlotsOfHotAccounts;
                        }
                    }
                }
                RefillPhase::WarmAccounts => {
                    if self.acct_cursor < self.accounts.len() {
                        match self.step_accounts_batch(
                            store,
                            &state_view,
                            &flat_view,
                            false,
                            self.accounts.len(),
                            op_budget,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &should_stop_io,
                        ) {
                            BatchStepOutcome::Continue => {}
                            BatchStepOutcome::Stopped { contended } => {
                                if contended {
                                    saw_contention = true;
                                }
                                break;
                            }
                            BatchStepOutcome::Early(early) => return early,
                        }
                    }

                    if !self.pending_slot_owners.is_empty() && !should_stop(window_ops) {
                        match self.step_slots_batch(
                            store,
                            &state_view,
                            &flat_view,
                            false,
                            op_budget,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &should_stop_io,
                        ) {
                            BatchStepOutcome::Continue => {}
                            BatchStepOutcome::Stopped { contended } => {
                                if contended {
                                    saw_contention = true;
                                }
                                break;
                            }
                            BatchStepOutcome::Early(early) => return early,
                        }
                    }

                    if !self.pending_codes.is_empty() && !should_stop(window_ops) {
                        if let Some(early) = self.drain_codes(
                            store,
                            &should_stop_io,
                            CODES_PER_MICROBATCH,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &mut saw_contention,
                            &should_stop,
                        ) {
                            return early;
                        }
                        if saw_contention {
                            break;
                        }
                    }

                    if self.acct_cursor >= self.accounts.len()
                        && self.pending_slot_owners.is_empty()
                    {
                        self.acct_cursor = 0;
                        self.phase = RefillPhase::WarmSlotsOfHotAccounts;
                    }
                }
                RefillPhase::WarmSlotsOfHotAccounts => {
                    while self.acct_cursor < self.hot_accounts_len
                        && self.pending_slot_owners.len() < MAX_OWNERS_PER_SLOT_BATCH * 2
                    {
                        let owner_idx = self.acct_cursor;
                        self.acct_cursor += 1;
                        if !self.warm_slots.slots_for(owner_idx).is_empty() {
                            self.pending_slot_owners.push_back((owner_idx, 0));
                        }
                    }
                    if !self.pending_slot_owners.is_empty() {
                        match self.step_slots_batch(
                            store,
                            &state_view,
                            &flat_view,
                            false,
                            op_budget,
                            &mut stats,
                            &mut window_ops,
                            &mut progress_made,
                            &should_stop_io,
                        ) {
                            BatchStepOutcome::Continue => {}
                            BatchStepOutcome::Stopped { contended } => {
                                if contended {
                                    saw_contention = true;
                                }
                                break;
                            }
                            BatchStepOutcome::Early(early) => return early,
                        }
                    }
                    if self.acct_cursor >= self.hot_accounts_len
                        && self.pending_slot_owners.is_empty()
                    {
                        self.acct_cursor = 0;
                        self.phase = RefillPhase::DrainTail;
                    }
                }
                RefillPhase::DrainTail => {
                    let has_codes = !self.pending_codes.is_empty()
                        && self.code_bytes_admitted < self.limits.max_code_bytes
                        && self.code_disk_attempts < self.limits.max_code_disk_attempts;
                    if !has_codes {
                        self.phase = RefillPhase::Done;
                        break;
                    }
                    let codes_before = self.pending_codes.len();
                    if let Some(early) = self.drain_codes(
                        store,
                        &should_stop_io,
                        CODES_PER_MICROBATCH * 4,
                        &mut stats,
                        &mut window_ops,
                        &mut progress_made,
                        &mut saw_contention,
                        &should_stop,
                    ) {
                        return early;
                    }
                    if saw_contention || self.pending_codes.len() == codes_before {
                        saw_contention = true;
                        break;
                    }
                }
                RefillPhase::Done => break,
            }

            // Interleave a small bounded L1..L6 SST filter probe step AFTER each flat-state
            // micro-batch so short windows always prioritize hot accounts/slots first, and SST
            // pool deferral pauses only SST probing for this window without halting in-memory or
            // flat-state refill progress.
            if !sst_deferred_this_window
                && let Some(sst) = sst_warm.as_deref_mut()
                && !sst.is_done()
                && !should_stop(window_ops)
            {
                let rem_sst_probes = op_budget.saturating_sub(window_ops);
                match sst.step_batches(
                    store,
                    &should_stop_io,
                    SST_BATCHES_PER_INTERLEAVE,
                    rem_sst_probes,
                ) {
                    SstStepOutcome::Progressed {
                        probes_sent,
                        probes_hits,
                    }
                    | SstStepOutcome::Done {
                        probes_sent,
                        probes_hits,
                    } => {
                        if probes_sent > 0 {
                            stats.sst_probes_sent += probes_sent;
                            stats.sst_probes_hits += probes_hits;
                            self.charge_ops(&mut stats, &mut window_ops, probes_sent);
                            progress_made = true;
                        }
                    }
                    SstStepOutcome::Cancelled {
                        probes_sent,
                        probes_hits,
                    } => {
                        if probes_sent > 0 {
                            stats.sst_probes_sent += probes_sent;
                            stats.sst_probes_hits += probes_hits;
                            self.charge_ops(&mut stats, &mut window_ops, probes_sent);
                        }
                        return WarmWindowOutcome::Cancelled(stats);
                    }
                    SstStepOutcome::Deferred {
                        probes_sent,
                        probes_hits,
                    } => {
                        if probes_sent > 0 {
                            stats.sst_probes_sent += probes_sent;
                            stats.sst_probes_hits += probes_hits;
                            self.charge_ops(&mut stats, &mut window_ops, probes_sent);
                            progress_made = true;
                        }
                        sst_deferred_this_window = true;
                    }
                    SstStepOutcome::Backoff {
                        probes_sent,
                        probes_hits,
                        ..
                    } => {
                        // `SstWarmState` tracks its own `backoff_until` so SST errors pause only
                        // SST probing and never stall healthy flat-state account/slot refill.
                        if probes_sent > 0 {
                            stats.sst_probes_sent += probes_sent;
                            stats.sst_probes_hits += probes_hits;
                            self.charge_ops(&mut stats, &mut window_ops, probes_sent);
                            progress_made = true;
                        }
                    }
                }
            }
        }

        if self.phase == RefillPhase::Done {
            WarmWindowOutcome::Completed(stats)
        } else if self.is_expired(Instant::now()) {
            self.phase = RefillPhase::Done;
            WarmWindowOutcome::Expired(stats)
        } else if should_stop_io() {
            WarmWindowOutcome::Cancelled(stats)
        } else if !flat_state.is_current(&flat_view) {
            WarmWindowOutcome::Unavailable(stats)
        } else if saw_contention || !progress_made {
            WarmWindowOutcome::Contended(stats)
        } else {
            WarmWindowOutcome::Progressed(stats)
        }
    }

    fn reset_flat_cursors_for_new_generation(&mut self) {
        self.acct_cursor = 0;
        self.accounts_in_microbatch = 0;
        self.pending_slot_owners.clear();
        self.acct_retries.clear();
        self.slot_retries.clear();
        self.owner_cache_root = None;
        self.owner_roots.clear();
        self.phase = if self.accounts.is_empty() {
            RefillPhase::Done
        } else if self.hot_accounts_len > 0 {
            RefillPhase::Hot
        } else {
            RefillPhase::WarmAccounts
        };
    }

    fn reset_slot_cursors_for_slot_reset(&mut self) {
        // Accounts remain resident and fast-path via `try_peek_account`; restarting from the
        // hot prefix re-warms every discarded hot and warm slot while preserving `seen_codes`.
        self.acct_cursor = 0;
        self.accounts_in_microbatch = 0;
        self.pending_slot_owners.clear();
        self.acct_retries.clear();
        self.slot_retries.clear();
        self.phase = if self.accounts.is_empty() {
            RefillPhase::Done
        } else if self.hot_accounts_len > 0 {
            RefillPhase::Hot
        } else {
            RefillPhase::WarmAccounts
        };
    }

    fn record_window_error(&mut self, mut stats: WarmWindowStats) -> WarmWindowOutcome {
        stats.errors += 1;
        self.total_errors += 1;
        self.leaf_consecutive_errors += 1;
        if self.total_errors >= MAX_TOTAL_SESSION_ERRORS {
            self.phase = RefillPhase::Done;
            return WarmWindowOutcome::Failed(stats);
        }
        let delay = ERROR_BACKOFF_BASE
            .saturating_mul(1u32 << self.backoff_shift.min(4))
            .min(ERROR_BACKOFF_MAX);
        self.backoff_shift = self.backoff_shift.saturating_add(1).min(4);
        WarmWindowOutcome::Backoff { stats, delay }
    }

    fn record_acct_success(&mut self, acct_idx: u32) {
        self.leaf_consecutive_errors = 0;
        self.acct_retries.remove(&acct_idx);
        self.backoff_shift = 0;
    }

    fn record_slot_success(&mut self, acct_idx: u32, is_hot: bool, slot_idx: usize) {
        self.leaf_consecutive_errors = 0;
        self.slot_retries.remove(&(acct_idx, is_hot, slot_idx));
        self.backoff_shift = 0;
    }

    fn record_code_success(&mut self) {
        self.code_consecutive_errors = 0;
        self.backoff_shift = 0;
    }

    fn record_batch_backend_errors(
        &mut self,
        backend_errors: usize,
        stats: &mut WarmWindowStats,
    ) -> Option<WarmWindowOutcome> {
        if backend_errors == 0 {
            return None;
        }
        stats.errors = stats.errors.saturating_add(backend_errors);
        self.total_errors = self.total_errors.saturating_add(backend_errors);
        self.leaf_consecutive_errors = self.leaf_consecutive_errors.saturating_add(backend_errors);
        if self.total_errors >= MAX_TOTAL_SESSION_ERRORS {
            self.phase = RefillPhase::Done;
            return Some(WarmWindowOutcome::Failed(*stats));
        }
        if self.leaf_consecutive_errors >= CONSECUTIVE_ERRORS_BACKOFF {
            let delay = ERROR_BACKOFF_BASE
                .saturating_mul(1u32 << self.backoff_shift.min(4))
                .min(ERROR_BACKOFF_MAX);
            self.backoff_shift = self.backoff_shift.saturating_add(1).min(4);
            return Some(WarmWindowOutcome::Backoff {
                stats: *stats,
                delay,
            });
        }
        None
    }

    /// Processes a bounded micro-batch of accounts starting at `self.acct_cursor`, verifying
    /// misses via [`StateView::verified_accounts_batch`] and committing results strictly in
    /// order so partial cancellation/contention always preserves exact cursor progress.
    #[allow(clippy::too_many_arguments)]
    fn step_accounts_batch(
        &mut self,
        store: &Store,
        state_view: &StateView,
        flat_view: &FlatStateView,
        is_hot: bool,
        end_cursor: usize,
        op_budget: usize,
        stats: &mut WarmWindowStats,
        window_ops: &mut usize,
        progress_made: &mut bool,
        should_stop_io: &(dyn Fn() -> bool + Sync),
    ) -> BatchStepOutcome {
        let rem_ops = op_budget.saturating_sub(*window_ops);
        let batch_cap = if is_hot {
            if !self.pending_slot_owners.is_empty() {
                MICROBATCH_ACCOUNTS_BEFORE_OVERFLOW
                    .saturating_sub(self.accounts_in_microbatch)
                    .max(1)
            } else {
                MICROBATCH_ACCOUNTS_BEFORE_OVERFLOW
            }
        } else {
            ACCOUNT_BATCH_SIZE
        };
        let take = end_cursor
            .saturating_sub(self.acct_cursor)
            .min(batch_cap)
            .min(rem_ops);
        if take == 0 {
            return BatchStepOutcome::Stopped { contended: false };
        }

        enum AcctCandidate {
            AlreadyPresent {
                acct_idx: usize,
                acct_idx_u32: u32,
                code_hash: H256,
            },
            NeedsVerify {
                acct_idx: usize,
                acct_idx_u32: u32,
                addr: Address,
                verify_pos: usize,
            },
        }

        let mut candidates = Vec::with_capacity(take);
        let mut verify_addrs = Vec::with_capacity(take);
        let mut peek_contended = false;
        let mut reserved_ops = 0usize;

        for offset in 0..take {
            if !candidates.is_empty() && reserved_ops >= rem_ops {
                break;
            }
            if should_stop_io() {
                return BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(*stats));
            }
            let acct_idx = self.acct_cursor + offset;
            let Ok(acct_idx_u32) = u32::try_from(acct_idx) else {
                self.phase = RefillPhase::Done;
                return BatchStepOutcome::Continue;
            };
            let addr = self.accounts[acct_idx];
            let owner_slots = if is_hot {
                self.hot_slots.slots_for(acct_idx).len()
            } else {
                self.warm_slots.slots_for(acct_idx).len()
            };
            match flat_view.try_peek_account(addr) {
                None => {
                    stats.accounts_contended += 1;
                    peek_contended = true;
                    break;
                }
                Some(Some(existing)) => {
                    candidates.push(AcctCandidate::AlreadyPresent {
                        acct_idx,
                        acct_idx_u32,
                        code_hash: existing.state.code_hash,
                    });
                    reserved_ops = reserved_ops
                        .saturating_add(1)
                        .saturating_add(owner_slots.min(MAX_SLOTS_PER_OWNER_TURN));
                }
                Some(None) => {
                    let verify_pos = verify_addrs.len();
                    verify_addrs.push(addr);
                    candidates.push(AcctCandidate::NeedsVerify {
                        acct_idx,
                        acct_idx_u32,
                        addr,
                        verify_pos,
                    });
                    reserved_ops = reserved_ops
                        .saturating_add(1)
                        .saturating_add(owner_slots.min(MAX_SLOTS_PER_OWNER_TURN));
                }
            }
        }

        if candidates.is_empty() {
            return BatchStepOutcome::Stopped {
                contended: peek_contended,
            };
        }

        let mut verified_items: Vec<VerifiedAccountBatchItem> = Vec::new();
        let mut batch_backend_errors = 0usize;
        if !verify_addrs.is_empty() {
            let usage_before = self.trie_cache_fill_headroom(store);
            let max_growth = self.limits.max_trie_fill_growth_bytes;
            let ceiling_pct = self.limits.trie_fill_ceiling_pct;
            let prior_added = self.trie_cache_bytes_added;
            let allow_fill = |filled_so_far: usize| {
                let est_added =
                    prior_added.saturating_add((filled_so_far as u64).saturating_mul(4096));
                Self::has_trie_fill_headroom(store, est_added, max_growth, ceiling_pct).is_some()
            };
            match state_view.verified_accounts_batch(
                &verify_addrs,
                &mut self.verified_nodes,
                &allow_fill,
                should_stop_io,
            ) {
                VerifiedBatchOutcome::Completed {
                    items,
                    disk_nodes_read,
                    filled_disk_nodes,
                    memo_hits,
                    layer_hits,
                    backend_errors,
                } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    stats.accounts_read += verify_addrs.len();
                    stats.verified_disk_nodes += disk_nodes_read;
                    stats.verified_memo_hits += memo_hits;
                    stats.verified_layer_hits += layer_hits;
                    verified_items = items;
                    batch_backend_errors = backend_errors;
                }
                VerifiedBatchOutcome::Cancelled { filled_disk_nodes } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    return BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(*stats));
                }
                VerifiedBatchOutcome::Deferred { filled_disk_nodes } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    return BatchStepOutcome::Stopped { contended: true };
                }
            }
        }

        let mut stopped_on_error = false;
        let mut new_slot_owners: Vec<usize> = Vec::new();
        for cand in candidates {
            if *window_ops >= op_budget {
                break;
            }
            if should_stop_io() {
                for owner_idx in new_slot_owners.into_iter().rev() {
                    self.pending_slot_owners.push_front((owner_idx, 0));
                }
                return BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(*stats));
            }
            match cand {
                AcctCandidate::AlreadyPresent {
                    acct_idx,
                    acct_idx_u32,
                    code_hash,
                } => {
                    self.charge_ops(stats, window_ops, 1);
                    stats.accounts_already_present += 1;
                    *progress_made = true;
                    self.record_acct_success(acct_idx_u32);
                    if code_hash != *EMPTY_KECCAK_HASH && self.seen_codes.insert(code_hash) {
                        self.pending_codes.push_back((code_hash, 0));
                    }
                    let has_slots = if is_hot {
                        !self.hot_slots.slots_for(acct_idx).is_empty()
                    } else {
                        !self.warm_slots.slots_for(acct_idx).is_empty()
                    };
                    if has_slots {
                        new_slot_owners.push(acct_idx);
                    } else if is_hot {
                        self.accounts_in_microbatch = self.accounts_in_microbatch.saturating_add(1);
                    }
                    self.acct_cursor = acct_idx + 1;
                }
                AcctCandidate::NeedsVerify {
                    acct_idx,
                    acct_idx_u32,
                    addr,
                    verify_pos,
                } => {
                    let Some(item) = verified_items.get(verify_pos) else {
                        stopped_on_error = true;
                        break;
                    };
                    match item {
                        VerifiedAccountBatchItem::Present { state, owner } => {
                            self.charge_ops(stats, window_ops, 1);
                            match flat_view.try_fill_account(addr, *state, should_stop_io) {
                                WarmFillOutcome::Inserted => stats.accounts_filled += 1,
                                WarmFillOutcome::AlreadyPresent => {
                                    stats.accounts_already_present += 1;
                                }
                                WarmFillOutcome::ShardFull => stats.accounts_shard_full += 1,
                                WarmFillOutcome::Contended => {
                                    stats.accounts_contended += 1;
                                    for owner_idx in new_slot_owners.into_iter().rev() {
                                        self.pending_slot_owners.push_front((owner_idx, 0));
                                    }
                                    return BatchStepOutcome::Stopped { contended: true };
                                }
                                WarmFillOutcome::Cancelled => {
                                    for owner_idx in new_slot_owners.into_iter().rev() {
                                        self.pending_slot_owners.push_front((owner_idx, 0));
                                    }
                                    return BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(
                                        *stats,
                                    ));
                                }
                                WarmFillOutcome::Stale => {
                                    for owner_idx in new_slot_owners.into_iter().rev() {
                                        self.pending_slot_owners.push_front((owner_idx, 0));
                                    }
                                    return BatchStepOutcome::Early(
                                        WarmWindowOutcome::Unavailable(*stats),
                                    );
                                }
                            }
                            self.record_acct_success(acct_idx_u32);
                            *progress_made = true;
                            let code_hash = state.code_hash;
                            if code_hash != *EMPTY_KECCAK_HASH && self.seen_codes.insert(code_hash)
                            {
                                self.pending_codes.push_back((code_hash, 0));
                            }
                            let owner = *owner;
                            self.owner_roots.insert(acct_idx_u32, Some(owner));
                            if !owner.has_empty_storage() {
                                let has_slots = if is_hot {
                                    !self.hot_slots.slots_for(acct_idx).is_empty()
                                } else {
                                    !self.warm_slots.slots_for(acct_idx).is_empty()
                                };
                                if has_slots {
                                    new_slot_owners.push(acct_idx);
                                } else if is_hot {
                                    self.accounts_in_microbatch =
                                        self.accounts_in_microbatch.saturating_add(1);
                                }
                            } else if is_hot {
                                self.accounts_in_microbatch =
                                    self.accounts_in_microbatch.saturating_add(1);
                            }
                            self.acct_cursor = acct_idx + 1;
                        }
                        VerifiedAccountBatchItem::Absent => {
                            self.charge_ops(stats, window_ops, 1);
                            self.record_acct_success(acct_idx_u32);
                            *progress_made = true;
                            self.owner_roots.insert(acct_idx_u32, None);
                            if is_hot {
                                self.accounts_in_microbatch =
                                    self.accounts_in_microbatch.saturating_add(1);
                            }
                            self.acct_cursor = acct_idx + 1;
                        }
                        VerifiedAccountBatchItem::Error(err) => {
                            debug!("Warm-start verified_accounts_batch({addr:#x}) failed: {err}");
                            self.charge_ops(stats, window_ops, 1);
                            let retries = {
                                let entry = self.acct_retries.entry(acct_idx_u32).or_insert(0);
                                *entry = entry.saturating_add(1);
                                *entry
                            };
                            if retries > MAX_RETRIES_PER_KEY {
                                self.acct_retries.remove(&acct_idx_u32);
                                self.owner_roots.insert(acct_idx_u32, None);
                                self.acct_cursor = acct_idx + 1;
                                *progress_made = true;
                            } else {
                                stopped_on_error = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        // Place newly discovered `cur == 0` owners at the front of `pending_slot_owners` (in
        // discovery order) ahead of overflow `cur >= MAX_SLOTS_PER_OWNER_TURN` owners so tiny
        // windows never starve a new owner's first slot turn behind older overflow owners.
        for owner_idx in new_slot_owners.into_iter().rev() {
            self.pending_slot_owners.push_front((owner_idx, 0));
        }

        if let Some(early) = self.record_batch_backend_errors(batch_backend_errors, stats) {
            return BatchStepOutcome::Early(early);
        }
        if peek_contended {
            return BatchStepOutcome::Stopped { contended: true };
        }
        if stopped_on_error {
            return BatchStepOutcome::Stopped { contended: false };
        }
        BatchStepOutcome::Continue
    }

    /// Processes a bounded round-robin batch of storage slots across up to
    /// `MAX_OWNERS_PER_SLOT_BATCH` queued owners, always authenticating every owner's
    /// [`VerifiedStorageOwner`] token against `state_view`'s pinned `state_root` before
    /// verifying or admitting any slot.
    #[allow(clippy::too_many_arguments)]
    fn step_slots_batch(
        &mut self,
        store: &Store,
        state_view: &StateView,
        flat_view: &FlatStateView,
        is_hot: bool,
        op_budget: usize,
        stats: &mut WarmWindowStats,
        window_ops: &mut usize,
        progress_made: &mut bool,
        should_stop_io: &(dyn Fn() -> bool + Sync),
    ) -> BatchStepOutcome {
        if self.pending_slot_owners.is_empty() {
            return BatchStepOutcome::Continue;
        }
        let rem_ops = op_budget.saturating_sub(*window_ops);
        if rem_ops == 0 {
            return BatchStepOutcome::Stopped { contended: false };
        }

        // Pop up to `MAX_OWNERS_PER_SLOT_BATCH` owners for this round-robin turn.
        let mut popped: Vec<(usize, usize)> = Vec::with_capacity(MAX_OWNERS_PER_SLOT_BATCH);
        while popped.len() < MAX_OWNERS_PER_SLOT_BATCH {
            let Some(item) = self.pending_slot_owners.pop_front() else {
                break;
            };
            popped.push(item);
        }

        let restore_all_front = |queue: &mut VecDeque<(usize, usize)>, items: &[(usize, usize)]| {
            for &entry in items.iter().rev() {
                queue.push_front(entry);
            }
        };

        // Step 1: Cryptographically authenticate any popped owner whose `VerifiedStorageOwner`
        // is not yet cached at `self.owner_cache_root` (NEVER trusting an unverified resident
        // `FlatStateCache` storage_root!).
        let mut unverified_owners: Vec<(usize, u32, Address)> = Vec::new();
        let mut seen_unverified: HashSet<u32> = HashSet::new();
        for &(owner_idx, _) in &popped {
            let Ok(owner_u32) = u32::try_from(owner_idx) else {
                continue;
            };
            if !self.owner_roots.contains_key(&owner_u32) && seen_unverified.insert(owner_u32) {
                unverified_owners.push((owner_idx, owner_u32, self.accounts[owner_idx]));
            }
        }

        if !unverified_owners.is_empty() {
            if unverified_owners.len() > op_budget.saturating_sub(*window_ops) {
                let allowed = op_budget.saturating_sub(*window_ops);
                if allowed == 0 {
                    restore_all_front(&mut self.pending_slot_owners, &popped);
                    return BatchStepOutcome::Stopped { contended: false };
                }
                unverified_owners.truncate(allowed);
            }
            let verify_addrs: Vec<Address> =
                unverified_owners.iter().map(|(_, _, addr)| *addr).collect();
            let usage_before = self.trie_cache_fill_headroom(store);
            let max_growth = self.limits.max_trie_fill_growth_bytes;
            let ceiling_pct = self.limits.trie_fill_ceiling_pct;
            let prior_added = self.trie_cache_bytes_added;
            let allow_fill = |filled_so_far: usize| {
                let est_added =
                    prior_added.saturating_add((filled_so_far as u64).saturating_mul(4096));
                Self::has_trie_fill_headroom(store, est_added, max_growth, ceiling_pct).is_some()
            };
            match state_view.verified_accounts_batch(
                &verify_addrs,
                &mut self.verified_nodes,
                &allow_fill,
                should_stop_io,
            ) {
                VerifiedBatchOutcome::Completed {
                    items,
                    disk_nodes_read,
                    filled_disk_nodes,
                    memo_hits,
                    layer_hits,
                    backend_errors,
                } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    stats.accounts_read += verify_addrs.len();
                    stats.verified_disk_nodes += disk_nodes_read;
                    stats.verified_memo_hits += memo_hits;
                    stats.verified_layer_hits += layer_hits;

                    for ((_, owner_u32, addr), item) in unverified_owners.into_iter().zip(items) {
                        self.charge_ops(stats, window_ops, 1);
                        match item {
                            VerifiedAccountBatchItem::Present { state, owner } => {
                                match flat_view.try_fill_account(addr, state, should_stop_io) {
                                    WarmFillOutcome::Inserted => stats.accounts_filled += 1,
                                    WarmFillOutcome::AlreadyPresent => {
                                        stats.accounts_already_present += 1;
                                    }
                                    WarmFillOutcome::ShardFull => stats.accounts_shard_full += 1,
                                    WarmFillOutcome::Contended => {
                                        stats.accounts_contended += 1;
                                        restore_all_front(&mut self.pending_slot_owners, &popped);
                                        return BatchStepOutcome::Stopped { contended: true };
                                    }
                                    WarmFillOutcome::Cancelled => {
                                        restore_all_front(&mut self.pending_slot_owners, &popped);
                                        return BatchStepOutcome::Early(
                                            WarmWindowOutcome::Cancelled(*stats),
                                        );
                                    }
                                    WarmFillOutcome::Stale => {
                                        restore_all_front(&mut self.pending_slot_owners, &popped);
                                        return BatchStepOutcome::Early(
                                            WarmWindowOutcome::Unavailable(*stats),
                                        );
                                    }
                                }
                                self.record_acct_success(owner_u32);
                                *progress_made = true;
                                self.owner_roots.insert(owner_u32, Some(owner));
                            }
                            VerifiedAccountBatchItem::Absent => {
                                self.record_acct_success(owner_u32);
                                *progress_made = true;
                                self.owner_roots.insert(owner_u32, None);
                            }
                            VerifiedAccountBatchItem::Error(err) => {
                                debug!("Warm-start owner verify({addr:#x}) failed: {err}");
                                let retries = {
                                    let entry = self.acct_retries.entry(owner_u32).or_insert(0);
                                    *entry = entry.saturating_add(1);
                                    *entry
                                };
                                if retries > MAX_RETRIES_PER_KEY {
                                    self.acct_retries.remove(&owner_u32);
                                    self.owner_roots.insert(owner_u32, None);
                                    *progress_made = true;
                                }
                            }
                        }
                    }
                    if let Some(early) = self.record_batch_backend_errors(backend_errors, stats) {
                        restore_all_front(&mut self.pending_slot_owners, &popped);
                        return BatchStepOutcome::Early(early);
                    }
                }
                VerifiedBatchOutcome::Cancelled { filled_disk_nodes } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    restore_all_front(&mut self.pending_slot_owners, &popped);
                    return BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(*stats));
                }
                VerifiedBatchOutcome::Deferred { filled_disk_nodes } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    restore_all_front(&mut self.pending_slot_owners, &popped);
                    return BatchStepOutcome::Stopped { contended: true };
                }
            }
        }

        // Step 2: Gather up to `SLOT_BATCH_SIZE` candidate slots across the popped owners.
        enum SlotPlanEntry {
            AlreadyPresent {
                slot_pos: usize,
            },
            NeedsVerify {
                slot_pos: usize,
                slot: H256,
                verify_pos: usize,
            },
        }

        struct OwnerPlan {
            owner_idx: usize,
            owner_u32: u32,
            addr: Address,
            sub_cursor: usize,
            slots_len: usize,
            entries: Vec<SlotPlanEntry>,
            skip_done: bool,
            deferred_unverified: bool,
        }

        let rem_slot_budget = op_budget.saturating_sub(*window_ops).min(SLOT_BATCH_SIZE);
        let mut total_planned = 0usize;
        let mut plans: Vec<OwnerPlan> = Vec::with_capacity(popped.len());
        let mut slot_queries: Vec<(VerifiedStorageOwner, H256)> =
            Vec::with_capacity(rem_slot_budget);
        let mut peek_contended = false;

        let mut popped_iter = popped.into_iter();
        while let Some((owner_idx, sub_cursor)) = popped_iter.next() {
            let Ok(owner_u32) = u32::try_from(owner_idx) else {
                continue;
            };
            let addr = self.accounts[owner_idx];
            let slots_slice = if is_hot {
                self.hot_slots.slots_for(owner_idx)
            } else {
                self.warm_slots.slots_for(owner_idx)
            };
            let slots_len = slots_slice.len();
            if sub_cursor >= slots_len {
                continue;
            }
            let Some(&owner_opt) = self.owner_roots.get(&owner_u32) else {
                plans.push(OwnerPlan {
                    owner_idx,
                    owner_u32,
                    addr,
                    sub_cursor,
                    slots_len,
                    entries: Vec::new(),
                    skip_done: false,
                    deferred_unverified: true,
                });
                continue;
            };
            let Some(owner) = owner_opt else {
                plans.push(OwnerPlan {
                    owner_idx,
                    owner_u32,
                    addr,
                    sub_cursor,
                    slots_len,
                    entries: Vec::new(),
                    skip_done: true,
                    deferred_unverified: false,
                });
                continue;
            };
            if owner.has_empty_storage() {
                plans.push(OwnerPlan {
                    owner_idx,
                    owner_u32,
                    addr,
                    sub_cursor,
                    slots_len,
                    entries: Vec::new(),
                    skip_done: true,
                    deferred_unverified: false,
                });
                continue;
            }

            let mut entries = Vec::new();
            let mut pos = sub_cursor;
            while pos < slots_len
                && entries.len() < MAX_SLOTS_PER_OWNER_TURN
                && total_planned < rem_slot_budget
            {
                if should_stop_io() {
                    // Restore unvisited popped tail, current owner, and earlier plans in exact order.
                    for rem in popped_iter.rev() {
                        self.pending_slot_owners.push_front(rem);
                    }
                    self.pending_slot_owners.push_front((owner_idx, sub_cursor));
                    for prev in plans.into_iter().rev() {
                        if !prev.skip_done {
                            self.pending_slot_owners
                                .push_front((prev.owner_idx, prev.sub_cursor));
                        }
                    }
                    return BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(*stats));
                }
                let slot = slots_slice[pos];
                match flat_view.try_peek_storage(addr, slot) {
                    None => {
                        stats.slots_contended += 1;
                        peek_contended = true;
                        break;
                    }
                    Some(Some(_)) => {
                        entries.push(SlotPlanEntry::AlreadyPresent { slot_pos: pos });
                        total_planned += 1;
                        pos += 1;
                    }
                    Some(None) => {
                        let verify_pos = slot_queries.len();
                        slot_queries.push((owner, slot));
                        entries.push(SlotPlanEntry::NeedsVerify {
                            slot_pos: pos,
                            slot,
                            verify_pos,
                        });
                        total_planned += 1;
                        pos += 1;
                    }
                }
            }
            plans.push(OwnerPlan {
                owner_idx,
                owner_u32,
                addr,
                sub_cursor,
                slots_len,
                entries,
                skip_done: false,
                deferred_unverified: false,
            });
            if peek_contended {
                // Preserve any unvisited owners from `popped` at the front of the queue so they
                // are never dropped when slot peeking encounters shard contention.
                for rem in popped_iter.rev() {
                    self.pending_slot_owners.push_front(rem);
                }
                break;
            }
        }

        // Step 3: Batch-verify all collected missing slots in one level-by-level MPT walk.
        let mut verified_slots: Vec<VerifiedSlotBatchItem> = Vec::new();
        let mut batch_backend_errors = 0usize;
        if !slot_queries.is_empty() {
            let usage_before = self.trie_cache_fill_headroom(store);
            let max_growth = self.limits.max_trie_fill_growth_bytes;
            let ceiling_pct = self.limits.trie_fill_ceiling_pct;
            let prior_added = self.trie_cache_bytes_added;
            let allow_fill = |filled_so_far: usize| {
                let est_added =
                    prior_added.saturating_add((filled_so_far as u64).saturating_mul(4096));
                Self::has_trie_fill_headroom(store, est_added, max_growth, ceiling_pct).is_some()
            };
            match state_view.verified_storage_slots_batch(
                &slot_queries,
                &mut self.verified_nodes,
                &allow_fill,
                should_stop_io,
            ) {
                VerifiedBatchOutcome::Completed {
                    items,
                    disk_nodes_read,
                    filled_disk_nodes,
                    memo_hits,
                    layer_hits,
                    backend_errors,
                } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    stats.slots_read += slot_queries.len();
                    stats.verified_disk_nodes += disk_nodes_read;
                    stats.verified_memo_hits += memo_hits;
                    stats.verified_layer_hits += layer_hits;
                    verified_slots = items;
                    batch_backend_errors = backend_errors;
                }
                VerifiedBatchOutcome::Cancelled { filled_disk_nodes } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    for p in plans.into_iter().rev() {
                        if !p.skip_done {
                            self.pending_slot_owners
                                .push_front((p.owner_idx, p.sub_cursor));
                        }
                    }
                    return BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(*stats));
                }
                VerifiedBatchOutcome::Deferred { filled_disk_nodes } => {
                    self.charge_trie_fill_bytes(store, usage_before, filled_disk_nodes);
                    for p in plans.into_iter().rev() {
                        if !p.skip_done {
                            self.pending_slot_owners
                                .push_front((p.owner_idx, p.sub_cursor));
                        }
                    }
                    return BatchStepOutcome::Stopped { contended: true };
                }
            }
        }

        // Step 4: Commit verified slots in order, preserving exact per-owner `sub_cursor` on
        // partial cancellation, contention, or stale view.
        let mut early_outcome: Option<BatchStepOutcome> = None;
        let mut requeue_front: Vec<(usize, usize)> = Vec::new();
        let mut requeue_back: Vec<(usize, usize)> = Vec::new();

        for mut plan in plans {
            if plan.skip_done {
                continue;
            }
            if plan.deferred_unverified || early_outcome.is_some() {
                requeue_front.push((plan.owner_idx, plan.sub_cursor));
                continue;
            }
            let mut owner_blocked = false;
            let untouched = plan.entries.is_empty();
            for entry in plan.entries {
                if *window_ops >= op_budget {
                    owner_blocked = true;
                    break;
                }
                if should_stop_io() {
                    early_outcome = Some(BatchStepOutcome::Early(WarmWindowOutcome::Cancelled(
                        *stats,
                    )));
                    owner_blocked = true;
                    break;
                }
                match entry {
                    SlotPlanEntry::AlreadyPresent { slot_pos } => {
                        self.charge_ops(stats, window_ops, 1);
                        stats.slots_already_present += 1;
                        plan.sub_cursor = slot_pos + 1;
                        *progress_made = true;
                        self.record_slot_success(plan.owner_u32, is_hot, slot_pos);
                    }
                    SlotPlanEntry::NeedsVerify {
                        slot_pos,
                        slot,
                        verify_pos,
                    } => {
                        let Some(item) = verified_slots.get(verify_pos) else {
                            owner_blocked = true;
                            break;
                        };
                        match item {
                            VerifiedSlotBatchItem::Present(val) => {
                                self.charge_ops(stats, window_ops, 1);
                                match flat_view.try_fill_storage(
                                    plan.addr,
                                    slot,
                                    *val,
                                    should_stop_io,
                                ) {
                                    WarmFillOutcome::Inserted => stats.slots_filled += 1,
                                    WarmFillOutcome::AlreadyPresent => {
                                        stats.slots_already_present += 1;
                                    }
                                    WarmFillOutcome::ShardFull => stats.slots_shard_full += 1,
                                    WarmFillOutcome::Contended => {
                                        stats.slots_contended += 1;
                                        early_outcome =
                                            Some(BatchStepOutcome::Stopped { contended: true });
                                        owner_blocked = true;
                                        break;
                                    }
                                    WarmFillOutcome::Cancelled => {
                                        early_outcome = Some(BatchStepOutcome::Early(
                                            WarmWindowOutcome::Cancelled(*stats),
                                        ));
                                        owner_blocked = true;
                                        break;
                                    }
                                    WarmFillOutcome::Stale => {
                                        early_outcome = Some(BatchStepOutcome::Early(
                                            WarmWindowOutcome::Unavailable(*stats),
                                        ));
                                        owner_blocked = true;
                                        break;
                                    }
                                }
                                self.record_slot_success(plan.owner_u32, is_hot, slot_pos);
                                *progress_made = true;
                                plan.sub_cursor = slot_pos + 1;
                            }
                            VerifiedSlotBatchItem::Absent => {
                                self.charge_ops(stats, window_ops, 1);
                                match flat_view.try_fill_storage(
                                    plan.addr,
                                    slot,
                                    U256::zero(),
                                    should_stop_io,
                                ) {
                                    WarmFillOutcome::Inserted => stats.slots_filled += 1,
                                    WarmFillOutcome::AlreadyPresent => {
                                        stats.slots_already_present += 1;
                                    }
                                    WarmFillOutcome::ShardFull => stats.slots_shard_full += 1,
                                    WarmFillOutcome::Contended => {
                                        stats.slots_contended += 1;
                                        early_outcome =
                                            Some(BatchStepOutcome::Stopped { contended: true });
                                        owner_blocked = true;
                                        break;
                                    }
                                    WarmFillOutcome::Cancelled => {
                                        early_outcome = Some(BatchStepOutcome::Early(
                                            WarmWindowOutcome::Cancelled(*stats),
                                        ));
                                        owner_blocked = true;
                                        break;
                                    }
                                    WarmFillOutcome::Stale => {
                                        early_outcome = Some(BatchStepOutcome::Early(
                                            WarmWindowOutcome::Unavailable(*stats),
                                        ));
                                        owner_blocked = true;
                                        break;
                                    }
                                }
                                self.record_slot_success(plan.owner_u32, is_hot, slot_pos);
                                *progress_made = true;
                                plan.sub_cursor = slot_pos + 1;
                            }
                            VerifiedSlotBatchItem::Error(err) => {
                                debug!(
                                    "Warm-start verified slot({:#x}, {slot:#x}) failed: {err}",
                                    plan.addr
                                );
                                self.charge_ops(stats, window_ops, 1);
                                let slot_retry_key = (plan.owner_u32, is_hot, slot_pos);
                                let retries = {
                                    let entry =
                                        self.slot_retries.entry(slot_retry_key).or_insert(0);
                                    *entry = entry.saturating_add(1);
                                    *entry
                                };
                                if retries > MAX_RETRIES_PER_KEY {
                                    self.slot_retries.remove(&slot_retry_key);
                                    plan.sub_cursor = slot_pos + 1;
                                    *progress_made = true;
                                } else {
                                    owner_blocked = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }

            if plan.sub_cursor < plan.slots_len {
                if owner_blocked || untouched {
                    requeue_front.push((plan.owner_idx, plan.sub_cursor));
                } else {
                    requeue_back.push((plan.owner_idx, plan.sub_cursor));
                }
            }
        }

        for entry in requeue_front.into_iter().rev() {
            self.pending_slot_owners.push_front(entry);
        }
        for entry in requeue_back {
            self.pending_slot_owners.push_back(entry);
        }

        if let Some(early) = early_outcome {
            return early;
        }
        if let Some(early) = self.record_batch_backend_errors(batch_backend_errors, stats) {
            return BatchStepOutcome::Early(early);
        }
        if peek_contended {
            return BatchStepOutcome::Stopped { contended: true };
        }
        BatchStepOutcome::Continue
    }

    /// Drains a bounded sub-budget of queued bytecodes (`fill_cache = false`, hash-verified,
    /// zero eviction of resident contracts).
    #[allow(clippy::too_many_arguments)]
    fn drain_codes(
        &mut self,
        store: &Store,
        should_stop_io: &dyn Fn() -> bool,
        max_codes: usize,
        stats: &mut WarmWindowStats,
        window_ops: &mut usize,
        progress_made: &mut bool,
        saw_contention: &mut bool,
        should_stop: &dyn Fn(usize) -> bool,
    ) -> Option<WarmWindowOutcome> {
        let mut codes_processed = 0usize;
        while codes_processed < max_codes
            && self.code_bytes_admitted < self.limits.max_code_bytes
            && self.code_disk_attempts < self.limits.max_code_disk_attempts
        {
            if should_stop(*window_ops) {
                return None;
            }
            let Some(&(code_hash, retries)) = self.pending_codes.front() else {
                break;
            };
            let remaining_budget = self
                .limits
                .max_code_bytes
                .saturating_sub(self.code_bytes_admitted);
            match store.warm_account_code_speculative(code_hash, remaining_budget, should_stop_io) {
                Ok(out) => {
                    if out.disk_read {
                        self.code_disk_attempts = self.code_disk_attempts.saturating_add(1);
                    }
                    match out.status {
                        SpeculativeCodeWarm::ResidentHit => {
                            self.record_code_success();
                            self.pending_codes.pop_front();
                            stats.codes_resident += 1;
                            self.charge_ops(stats, window_ops, 1);
                            *progress_made = true;
                            codes_processed += 1;
                        }
                        SpeculativeCodeWarm::Admitted { charge_bytes } => {
                            self.record_code_success();
                            self.pending_codes.pop_front();
                            self.code_bytes_admitted =
                                self.code_bytes_admitted.saturating_add(charge_bytes);
                            stats.codes_admitted += 1;
                            stats.codes_bytes_admitted =
                                stats.codes_bytes_admitted.saturating_add(charge_bytes);
                            self.charge_ops(stats, window_ops, 1);
                            *progress_made = true;
                            codes_processed += 1;
                        }
                        SpeculativeCodeWarm::SkippedBudget { .. }
                        | SpeculativeCodeWarm::SkippedShardFull
                        | SpeculativeCodeWarm::Missing => {
                            self.record_code_success();
                            self.pending_codes.pop_front();
                            self.charge_ops(stats, window_ops, 1);
                            *progress_made = true;
                            codes_processed += 1;
                        }
                        SpeculativeCodeWarm::SkippedContended => {
                            if out.disk_read {
                                self.charge_ops(stats, window_ops, 1);
                            }
                            *saw_contention = true;
                            return None;
                        }
                        SpeculativeCodeWarm::Cancelled => {
                            if out.disk_read {
                                self.charge_ops(stats, window_ops, 1);
                            }
                            return Some(WarmWindowOutcome::Cancelled(*stats));
                        }
                    }
                }
                Err((err, disk_read)) => {
                    debug!("Warm-start speculative code({code_hash:#x}) failed: {err}");
                    if disk_read {
                        self.code_disk_attempts = self.code_disk_attempts.saturating_add(1);
                    }
                    self.charge_ops(stats, window_ops, 1);
                    stats.errors += 1;
                    self.total_errors += 1;
                    self.code_consecutive_errors += 1;
                    if self.total_errors >= MAX_TOTAL_SESSION_ERRORS {
                        self.phase = RefillPhase::Done;
                        return Some(WarmWindowOutcome::Failed(*stats));
                    }
                    let next_retries = retries.saturating_add(1);
                    if next_retries > MAX_RETRIES_PER_KEY {
                        self.pending_codes.pop_front();
                        *progress_made = true;
                    } else if let Some(front) = self.pending_codes.front_mut() {
                        front.1 = next_retries;
                    }
                    if self.code_consecutive_errors >= CONSECUTIVE_ERRORS_BACKOFF {
                        let delay = ERROR_BACKOFF_BASE
                            .saturating_mul(1u32 << self.backoff_shift.min(4))
                            .min(ERROR_BACKOFF_MAX);
                        self.backoff_shift = self.backoff_shift.saturating_add(1).min(4);
                        return Some(WarmWindowOutcome::Backoff {
                            stats: *stats,
                            delay,
                        });
                    }
                    return None;
                }
            }
        }
        None
    }
}

/// RAII foreground activity guard. While any guard is live, warm-start is cancelled immediately
/// and cannot start new refill slices or periodic checkpoint scans. Drop is strictly wait-free
/// (`fetch_sub` + `Thread::unpark`, zero mutex acquisition on the foreground hot path).
pub struct ForegroundGuard {
    active_count: Arc<AtomicUsize>,
    wake: Option<std::thread::Thread>,
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        let prev = self.active_count.fetch_sub(1, Ordering::SeqCst);
        if prev == 1
            && let Some(wake) = &self.wake
        {
            wake.unpark();
        }
    }
}

/// Shared foreground activity and shutdown coordinator owned by [`Blockchain`].
///
/// Issues a fresh per-slice cancellation token (`Arc<AtomicBool>`) for every armed warm-start
/// slice so a cancelled slice's token stays permanently `true` even after a later slice arms.
/// Uses lock-free [`ArcSwapOption`] so BOTH [`Self::enter`] and [`ForegroundGuard::drop`] are
/// 100% wait-free with zero mutex acquisition on the foreground hot path.
#[derive(Debug)]
pub struct ForegroundCoordinator {
    active_count: Arc<AtomicUsize>,
    active_slice_cancel: ArcSwapOption<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
}

impl Default for ForegroundCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ForegroundCoordinator {
    pub fn new() -> Self {
        Self {
            active_count: Arc::new(AtomicUsize::new(0)),
            active_slice_cancel: ArcSwapOption::empty(),
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn cancel_active_slice(&self) {
        // Fast check on the single authoritative slot: when no warm slice is armed
        // (`None`), `load_full()` returns immediately without invoking `ArcSwapOption::swap`
        // (`arc_swap::Debt::pay_all` cross-thread hazard scan) on every RPC request.
        if self.active_slice_cancel.load_full().is_none() {
            return;
        }
        if let Some(flag) = self.active_slice_cancel.swap(None) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Marks foreground activity active (`SeqCst`) and permanently flips the currently armed
    /// warm-start slice's cancel token to `true` (100% lock-free / wait-free).
    pub fn enter(&self, wake: Option<std::thread::Thread>) -> ForegroundGuard {
        self.active_count.fetch_add(1, Ordering::SeqCst);
        self.cancel_active_slice();
        ForegroundGuard {
            active_count: Arc::clone(&self.active_count),
            wake,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active_count.load(Ordering::SeqCst) > 0 || self.shutting_down.load(Ordering::SeqCst)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.cancel_active_slice();
    }

    /// Installs and returns a fresh per-slice cancellation token if neither foreground activity,
    /// shutdown, nor `extra_busy` is active.
    pub fn try_arm_warm_slice(&self, extra_busy: bool) -> Option<Arc<AtomicBool>> {
        self.try_arm_warm_slice_with(|| extra_busy)
    }

    /// Closure variant of [`Self::try_arm_warm_slice`] that re-checks `extra_busy()` AFTER
    /// publishing the slice cancel token, closing TOCTOU races with `enter_reorg()` and
    /// `set_state_sync_needs_trie_nodes()`.
    pub fn try_arm_warm_slice_with(
        &self,
        extra_busy: impl Fn() -> bool,
    ) -> Option<Arc<AtomicBool>> {
        if extra_busy() || self.is_active() {
            return None;
        }
        let token = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self.active_slice_cancel.swap(Some(Arc::clone(&token))) {
            prev.store(true, Ordering::SeqCst);
        }
        if self.is_active() || extra_busy() {
            token.store(true, Ordering::SeqCst);
            self.disarm_slice(&token);
            return None;
        }
        Some(token)
    }

    /// Removes `token` from the active slot if it is still the installed slice token.
    pub fn disarm_slice(&self, token: &Arc<AtomicBool>) {
        let cur = self.active_slice_cancel.load();
        if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, token)) {
            let _ = self
                .active_slice_cancel
                .compare_and_swap(&cur, None::<Arc<AtomicBool>>);
        }
    }
}

/// Lightweight message inbox between [`WarmStartHandle`] and the dedicated OS worker thread.
#[derive(Default)]
pub struct WorkerInbox {
    rpc_ready: bool,
    head_seq: u64,
    canonical_head_version: u64,
    latest_head: Option<BlockHeader>,
    canonical_head_number: Option<u64>,
    shutdown_checkpoint: Option<(
        tokio::sync::oneshot::Sender<bool>,
        Instant,
        Arc<ShutdownCommitState>,
    )>,
    stop: bool,
    exit_now: bool,
}

/// Thread-safe handle to the single dedicated keys-only warm-start OS worker thread.
///
/// Installed once via `OnceLock` on [`Blockchain`]. Holds no mutable session state (so a
/// worker panic can never poison a shared mutex) and runs completely independently of Rayon
/// and mempool prewarming.
pub struct WarmStartHandle {
    inbox: Arc<Mutex<WorkerInbox>>,
    worker_thread: std::thread::Thread,
    fg_coord: Arc<ForegroundCoordinator>,
    active_db_reads: Arc<AtomicUsize>,
    db_reads_idle: Arc<tokio::sync::Notify>,
    terminal: Arc<AtomicBool>,
}

/// RAII tracker held strictly while the warm-start worker holds a [`Store`] handle so graceful
/// shutdown can drain any in-flight warm-start DB read before calling `store.shutdown()`.
#[cfg(unix)]
struct DbReadGuard {
    active: Arc<AtomicUsize>,
    idle: Arc<tokio::sync::Notify>,
}

#[cfg(unix)]
impl DbReadGuard {
    fn enter(active: &Arc<AtomicUsize>, idle: &Arc<tokio::sync::Notify>) -> Self {
        active.fetch_add(1, Ordering::SeqCst);
        Self {
            active: Arc::clone(active),
            idle: Arc::clone(idle),
        }
    }
}

#[cfg(unix)]
impl Drop for DbReadGuard {
    fn drop(&mut self) {
        if self.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.idle.notify_waiters();
        }
    }
}

impl Drop for WarmStartHandle {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inbox.lock() {
            guard.stop = true;
            guard.exit_now = true;
        }
        self.fg_coord.cancel_active_slice();
        self.worker_thread.unpark();
    }
}

impl std::fmt::Debug for WarmStartHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WarmStartHandle")
            .field("terminal", &self.terminal.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl WarmStartHandle {
    /// Spawns the dedicated `park`/`unpark` `"warm-start"` OS thread. Performs ZERO file I/O
    /// on the calling thread; checkpoint loading happens on the worker only after
    /// [`Self::notify_rpc_ready`] is called and inside a safe slot-phase window.
    pub fn spawn(
        blockchain: &Arc<Blockchain>,
        datadir: PathBuf,
        recovered_head_version: u64,
        recovered_head: BlockHeader,
    ) -> Result<Self, String> {
        #[cfg(not(unix))]
        {
            let _ = (blockchain, datadir, recovered_head_version, recovered_head);
            return Err("warm-start anchored directory I/O requires a Unix platform".to_string());
        }

        #[cfg(unix)]
        {
            let inbox = Arc::new(Mutex::new(WorkerInbox {
                rpc_ready: false,
                head_seq: 1,
                canonical_head_version: recovered_head_version,
                latest_head: Some(recovered_head.clone()),
                canonical_head_number: None,
                shutdown_checkpoint: None,
                stop: false,
                exit_now: false,
            }));
            let terminal = Arc::new(AtomicBool::new(false));
            let active_db_reads = Arc::new(AtomicUsize::new(0));
            let db_reads_idle = Arc::new(tokio::sync::Notify::new());
            let worker_inbox = Arc::clone(&inbox);
            let worker_terminal = Arc::clone(&terminal);
            let worker_db_reads = Arc::clone(&active_db_reads);
            let worker_db_idle = Arc::clone(&db_reads_idle);
            let blockchain_weak = Arc::downgrade(blockchain);
            let fg_coord = blockchain.foreground_coordinator();
            let worker_fg_coord = Arc::clone(&fg_coord);
            let configured_at = Instant::now();

            let join_handle = std::thread::Builder::new()
                .name("warm-start".to_string())
                .spawn(move || {
                    run_warm_start_worker(
                        blockchain_weak,
                        worker_fg_coord,
                        datadir,
                        recovered_head.number,
                        configured_at,
                        worker_inbox,
                        worker_db_reads,
                        worker_db_idle,
                        worker_terminal,
                    );
                })
                .map_err(|e| format!("failed to spawn warm-start worker thread: {e}"))?;
            let worker_thread = join_handle.thread().clone();

            Ok(Self {
                inbox,
                worker_thread,
                fg_coord,
                active_db_reads,
                db_reads_idle,
                terminal,
            })
        }
    }

    pub(crate) fn worker_thread(&self) -> std::thread::Thread {
        self.worker_thread.clone()
    }

    /// Waits up to `timeout` for any in-flight warm-start DB read to release its [`Store`] handle.
    /// Returns `true` iff no warm-start DB read remains active (or the worker has already exited).
    pub async fn wait_for_db_reads_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.db_reads_idle.notified();
            if self.active_db_reads.load(Ordering::SeqCst) == 0
                || self.terminal.load(Ordering::Acquire)
            {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.active_db_reads.load(Ordering::SeqCst) == 0
                    || self.terminal.load(Ordering::Acquire);
            }
        }
    }

    /// Signals that Auth-RPC is bound and actively serving, allowing the worker to load the
    /// checkpoint file and begin cancellable idle-slot warming.
    pub fn notify_rpc_ready(&self) {
        let mut wake = false;
        if let Ok(mut guard) = self.inbox.lock()
            && !guard.rpc_ready
        {
            guard.rpc_ready = true;
            wake = true;
        }
        if wake {
            self.worker_thread.unpark();
        }
    }

    /// Notifies the worker of a monotonically versioned canonical head snapshot, discarding
    /// stale/out-of-order updates and waking idle-slot refill resumption and periodic
    /// checkpoint scheduling.
    pub fn notify_canonical_head(&self, version: u64, head: BlockHeader) {
        let mut wake = false;
        if let Ok(mut guard) = self.inbox.lock()
            && version >= guard.canonical_head_version
        {
            let advanced =
                version > guard.canonical_head_version || guard.canonical_head_number.is_none();
            guard.canonical_head_version = version;
            if advanced {
                guard.head_seq = guard.head_seq.wrapping_add(1);
            }
            guard.canonical_head_number = Some(head.number);
            guard.latest_head = Some(head);
            wake = true;
        }
        if wake {
            self.worker_thread.unpark();
        }
    }

    /// Wakes the worker after shutdown is initiated so any parked wait or active slice observes
    /// shutdown immediately.
    pub fn notify_shutdown(&self) {
        if let Ok(mut guard) = self.inbox.lock() {
            guard.stop = true;
        }
        self.fg_coord.cancel_active_slice();
        self.worker_thread.unpark();
    }

    /// Requests one final crash-durable checkpoint from the single-publisher worker thread
    /// (called *after* `store.shutdown().await`), honoring `deadline` and `commit_state` through
    /// sampling and right up to atomic `renameat`.
    pub fn request_shutdown_checkpoint(
        &self,
        deadline: Instant,
        commit_state: Arc<ShutdownCommitState>,
    ) -> Option<tokio::sync::oneshot::Receiver<bool>> {
        if self.terminal.load(Ordering::Acquire) {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let Ok(mut guard) = self.inbox.lock() else {
                return None;
            };
            guard.shutdown_checkpoint = Some((tx, deadline, commit_state));
            guard.stop = true;
        }
        self.worker_thread.unpark();
        Some(rx)
    }
}

/// Merges a new future backoff deadline while discarding any already-expired previous deadline so
/// guard-window or same-slot deferrals can never retain an expired `Instant` and busy-spin.
#[cfg_attr(not(unix), allow(dead_code))]
fn merge_future_backoff(backoff_until: &mut Option<Instant>, now: Instant, next_backoff: Instant) {
    *backoff_until = Some(match backoff_until.filter(|&existing| existing > now) {
        Some(existing) => existing.min(next_backoff),
        None => next_backoff,
    });
}

/// Returns `true` when `current_slot` has not yet hosted a Phase C periodic checkpoint
/// (flat-state OR hot-page hints) in either execution order.
#[cfg_attr(not(unix), allow(dead_code))]
fn periodic_checkpoint_slot_allowed(last_checkpoint_slot: Option<u64>, current_slot: u64) -> bool {
    last_checkpoint_slot != Some(current_slot)
}

/// Computes the cooperative wall-time deadline for a single startup hot-page rehydration slice.
///
/// Unlike `WarmStartSession` / `SstWarmState` (which hold RocksDB snapshots / `PinnedTrieRoot` and
/// therefore cap each quantum to `MAX_SNAPSHOT_QUANTUM = 500 ms`), `warm_hot_pages_cancellable`
/// holds NO RocksDB snapshot and yields cooperatively before every 128-page (`512 KiB`) batch on
/// foreground `engine_newPayload` or shutdown. Allowing it to run across `safe_window.min(rem_wall)`
/// (bounded by `startup_expires_at`) avoids re-opening, re-reading, re-CRCing a 33.5 MiB UTILITY
/// `.hotpages` file and rescanning up to 2M cached hints up to 16× per single 12-second slot.
#[cfg_attr(not(unix), allow(dead_code))]
fn compute_hot_pages_slice_deadline(
    now: Instant,
    safe_window: Duration,
    rem_wall: Duration,
    startup_expires_at: Instant,
) -> Instant {
    (now + safe_window.min(rem_wall)).min(startup_expires_at)
}

/// Completion classification for one bounded startup hot-page rehydration slice.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotPagesSliceCompletion {
    /// Every entry in the hints stream was processed to EOF (including exact per-slot batch
    /// boundaries), no matching hints file exists, or the backend cache already held `>= 50%`
    /// resident hot pages.
    StreamComplete,
    /// The worker admitted the full host-tier warm budget (`2 GiB` SIGMA / `8 GiB` UTILITY,
    /// matching `100%` of the `max_save_pages` cap).
    BudgetReached,
    /// Additional uncached hints remain for subsequent idle slots.
    InProgress,
}

#[cfg_attr(not(unix), allow(dead_code))]
fn classify_hot_pages_slice_outcome(
    stopped_early: bool,
    total_admitted_after: usize,
    max_warm_bytes: usize,
) -> HotPagesSliceCompletion {
    if !stopped_early {
        HotPagesSliceCompletion::StreamComplete
    } else if total_admitted_after.saturating_mul(4096) >= max_warm_bytes {
        HotPagesSliceCompletion::BudgetReached
    } else {
        HotPagesSliceCompletion::InProgress
    }
}

/// Worker-owned periodic EthrexDB hot-page hint checkpoint scheduler (single-publisher).
///
/// Waits until startup hot-page rehydration has completed cleanly (`hot_pages_rehydrated_cleanly ==
/// true` — never on TTL expiry, error, panic, or zero-progress abandonment), at least
/// `INITIAL_CHECKPOINT_MIN_BLOCKS` canonical blocks have arrived since startup, and
/// `HOT_PAGES_INITIAL_DELAY` (15 minutes) has elapsed so a cold or half-rehydrated cache never
/// overwrites a richer pre-restart `ethrexdb.dat.hotpages` file. Subsequent saves run every
/// `HOT_PAGES_CHECKPOINT_INTERVAL` (15 minutes) inside safe idle slot windows.
#[cfg(feature = "ethrexdb")]
#[cfg_attr(not(unix), allow(dead_code))]
struct HotPagesCheckpointScheduler {
    recovered_head_number: u64,
    started_at: Instant,
    supported: bool,
    last_success_at: Option<Instant>,
    last_attempt_at: Option<Instant>,
    last_outcome_cancelled: bool,
    consecutive_failures: u32,
    last_failure_log_at: Option<Instant>,
}

#[cfg(feature = "ethrexdb")]
#[cfg_attr(not(unix), allow(dead_code))]
impl HotPagesCheckpointScheduler {
    fn new(recovered_head_number: u64, started_at: Instant) -> Self {
        Self {
            recovered_head_number,
            started_at,
            supported: true,
            last_success_at: None,
            last_attempt_at: None,
            last_outcome_cancelled: false,
            consecutive_failures: 0,
            last_failure_log_at: None,
        }
    }

    fn mark_unsupported(&mut self) {
        self.supported = false;
    }

    fn next_due_at(
        &self,
        canonical_head_number: u64,
        hot_pages_rehydrated_cleanly: bool,
    ) -> Option<Instant> {
        if !self.supported || !hot_pages_rehydrated_cleanly {
            return None;
        }
        let blocks_since_start = canonical_head_number.saturating_sub(self.recovered_head_number);
        if self.last_success_at.is_none() && blocks_since_start < INITIAL_CHECKPOINT_MIN_BLOCKS {
            return None;
        }
        let base_due = match self.last_success_at {
            None => self.started_at + HOT_PAGES_INITIAL_DELAY,
            Some(last_ok) => last_ok + HOT_PAGES_CHECKPOINT_INTERVAL,
        };
        let attempt_due = self.last_attempt_at.map(|last_attempt| {
            if self.last_outcome_cancelled {
                last_attempt + HOT_PAGES_CANCEL_RETRY_DELAY
            } else if self.consecutive_failures > 0 {
                let backoff = HOT_PAGES_ERROR_BACKOFF_BASE
                    .saturating_mul(1u32 << self.consecutive_failures.saturating_sub(1).min(3))
                    .min(HOT_PAGES_ERROR_BACKOFF_MAX);
                last_attempt + backoff
            } else {
                last_attempt + HOT_PAGES_CHECKPOINT_INTERVAL
            }
        });
        Some(match attempt_due {
            Some(at) => base_due.max(at),
            None => base_due,
        })
    }

    fn is_due(
        &self,
        now: Instant,
        canonical_head_number: u64,
        hot_pages_rehydrated_cleanly: bool,
    ) -> bool {
        self.next_due_at(canonical_head_number, hot_pages_rehydrated_cleanly)
            .is_some_and(|due| now >= due)
    }

    fn record_saved(&mut self, now: Instant, saved_pages: usize) {
        self.last_attempt_at = Some(now);
        self.last_outcome_cancelled = false;
        self.consecutive_failures = 0;
        if saved_pages > 0 {
            self.last_success_at = Some(now);
        }
    }

    fn record_cancelled(&mut self, now: Instant) {
        self.last_attempt_at = Some(now);
        self.last_outcome_cancelled = true;
    }

    fn record_failure(&mut self, now: Instant, msg: &str) {
        self.last_attempt_at = Some(now);
        self.last_outcome_cancelled = false;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let should_log = self
            .last_failure_log_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= FAILURE_LOG_INTERVAL);
        if should_log {
            self.last_failure_log_at = Some(now);
            warn!(
                consecutive_failures = self.consecutive_failures,
                error = msg,
                "Periodic EthrexDB hot-page hint checkpoint failed (non-fatal; will retry with backoff)"
            );
        }
    }
}

/// Worker-owned periodic/shutdown checkpoint state (strictly single-publisher).
#[cfg_attr(not(unix), allow(dead_code))]
struct CheckpointPublisher {
    datadir: PathBuf,
    chain_id: u64,
    genesis_hash: H256,
    recovered_head_number: u64,
    started_at: Instant,
    last_success_at: Option<Instant>,
    last_attempt_at: Option<Instant>,
    consecutive_failures: u32,
    last_failure_log_at: Option<Instant>,
    shard_offset: usize,
    wipe_capacity_hint: usize,
    publish_gen: u64,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl CheckpointPublisher {
    fn new(
        datadir: PathBuf,
        chain_id: u64,
        genesis_hash: H256,
        recovered_head_number: u64,
        started_at: Instant,
    ) -> Self {
        Self {
            datadir,
            chain_id,
            genesis_hash,
            recovered_head_number,
            started_at,
            last_success_at: None,
            last_attempt_at: None,
            consecutive_failures: 0,
            last_failure_log_at: None,
            shard_offset: 0,
            wipe_capacity_hint: 1_024,
            publish_gen: 0,
        }
    }

    /// Computes the earliest `Instant` when the next periodic checkpoint is eligible to run
    /// for `canonical_head_number`, or `None` if fewer than `INITIAL_CHECKPOINT_MIN_BLOCKS`
    /// canonical blocks have arrived since startup.
    fn next_periodic_due_at(&self, canonical_head_number: u64) -> Option<Instant> {
        let blocks_since_start = canonical_head_number.saturating_sub(self.recovered_head_number);
        if self.last_success_at.is_none() && blocks_since_start < INITIAL_CHECKPOINT_MIN_BLOCKS {
            return None;
        }
        let base_due = match self.last_success_at {
            None => self.started_at + INITIAL_CHECKPOINT_DELAY,
            Some(last_ok) => last_ok + PERIODIC_CHECKPOINT_INTERVAL,
        };
        let attempt_due = self.last_attempt_at.map(|last_attempt| {
            if self.consecutive_failures > 0 {
                let backoff = CHECKPOINT_BACKOFF_BASE
                    .saturating_mul(1u32 << self.consecutive_failures.saturating_sub(1).min(4))
                    .min(CHECKPOINT_BACKOFF_MAX);
                last_attempt + backoff
            } else {
                last_attempt + PERIODIC_CHECKPOINT_INTERVAL
            }
        });
        Some(match attempt_due {
            Some(at) => base_due.max(at),
            None => base_due,
        })
    }

    fn is_periodic_due(&self, now: Instant, canonical_head_number: u64) -> bool {
        self.next_periodic_due_at(canonical_head_number)
            .is_some_and(|due| now >= due)
    }

    /// Stage 1 of publication: samples `flat_state` without holding any filesystem handle so
    /// the caller can immediately drop `Arc<FlatStateCache>` and `Arc<Blockchain>` before
    /// starting Stage 2 (`write_sampled`) filesystem I/O.
    fn sample_for_publish(
        &mut self,
        flat_state: &FlatStateCache,
        should_abort: &dyn Fn() -> bool,
        deadline: Option<Instant>,
    ) -> Option<crate::flat_state_cache::SampledHotKeysOutcome> {
        let now = Instant::now();
        self.last_attempt_at = Some(now);
        if should_abort() || deadline.is_some_and(|d| now >= d) {
            return None;
        }
        let shard_offset = self.shard_offset;
        self.shard_offset = self.shard_offset.wrapping_add(17);

        let abort_or_expired = || should_abort() || deadline.is_some_and(|d| Instant::now() >= d);
        let sample_outcome = flat_state.sample_hot_keys_bounded_with_wipe_hint(
            MAX_PERSIST_ACCOUNTS,
            MAX_PERSIST_SLOTS,
            shard_offset,
            self.wipe_capacity_hint,
            &abort_or_expired,
        );
        if sample_outcome.wipe_map_len > self.wipe_capacity_hint {
            self.wipe_capacity_hint = sample_outcome
                .wipe_map_len
                .saturating_add(sample_outcome.wipe_map_len / 2)
                .next_power_of_two()
                .clamp(1_024, 65_536);
        }
        if sample_outcome.aborted || abort_or_expired() {
            debug!("Warm-start checkpoint sampling aborted by foreground activity or deadline");
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            return None;
        }
        if sample_outcome.keys.accounts.is_empty() && sample_outcome.keys.slots.is_empty() {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            return None;
        }
        Some(sample_outcome)
    }

    /// Stage 2 of publication: validates any existing checkpoint (full CRC32 + schema) and
    /// atomically replaces it on the worker's single persistent anchored directory descriptor,
    /// holding ZERO `Arc<Blockchain>` or `Arc<FlatStateCache>` references during filesystem I/O.
    #[cfg(unix)]
    fn write_sampled(
        &mut self,
        dir_fd: &rustix::fd::OwnedFd,
        sample_outcome: crate::flat_state_cache::SampledHotKeysOutcome,
        should_abort: &dyn Fn() -> bool,
        deadline: Option<Instant>,
        commit_state: Option<&ShutdownCommitState>,
        is_shutdown: bool,
    ) -> bool {
        let now = Instant::now();
        if should_abort()
            || commit_state.is_some_and(ShutdownCommitState::is_cancelled)
            || deadline.is_some_and(|d| now >= d)
        {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            return false;
        }

        let new_accounts_len = sample_outcome.keys.accounts.len();
        let new_hot_accounts = sample_outcome.keys.hot_account_count;
        let new_slots_len = sample_outcome.keys.slots.len();
        let new_hot_slots = sample_outcome.keys.hot_slot_count;
        let new_counts = ExistingCheckpointCounts {
            total_keys: new_accounts_len.saturating_add(new_slots_len),
            hot_keys: new_hot_accounts.saturating_add(new_hot_slots),
        };

        let sample_complete = sample_outcome.is_complete(true, true);
        let sample_had_contention = sample_outcome.had_contention_or_truncation(true, true);
        let acct_shards_sampled = sample_outcome.account_shards_sampled;
        let acct_shards_truncated = sample_outcome.account_shards_truncated;
        let slot_shards_sampled = sample_outcome.slot_shards_sampled;
        let slot_shards_truncated = sample_outcome.slot_shards_truncated;
        let wipe_map_sampled = sample_outcome.wipe_map_sampled;
        let consecutive_failures = self.consecutive_failures;

        let check_replacement_gate = |prev: ExistingCheckpointCounts,
                                      existing_stale: bool|
         -> bool {
            if existing_stale {
                // Existing checkpoint is older than `CHECKPOINT_STALE_REFRESH_AGE_SECS`:
                // allow replacement on a complete sample OR after repeated minor contention
                // (>= 3 attempts with >= 75% shard coverage + wipe map) so aged keys are
                // never pinned permanently.
                let aged_partial_ok = consecutive_failures >= 3
                    && wipe_map_sampled
                    && acct_shards_sampled >= 12
                    && slot_shards_sampled >= 12;
                return sample_complete || aged_partial_ok;
            }
            if !sample_complete {
                debug!(
                    acct_shards = acct_shards_sampled,
                    acct_truncated = acct_shards_truncated,
                    slot_shards = slot_shards_sampled,
                    slot_truncated = slot_shards_truncated,
                    wipe_ok = wipe_map_sampled,
                    "Skipping warm-start checkpoint overwrite due to incomplete or truncated shard coverage"
                );
                return false;
            }
            let degraded_under_contention =
                sample_had_contention && new_counts.total_keys.saturating_mul(2) < prev.total_keys;
            let severely_shrunk = (prev.total_keys >= 64
                && new_counts.total_keys.saturating_mul(2) < prev.total_keys)
                || (prev.hot_keys >= 32 && new_counts.hot_keys.saturating_mul(2) < prev.hot_keys);
            if degraded_under_contention || severely_shrunk {
                debug!(
                    prev_total = prev.total_keys,
                    prev_hot = prev.hot_keys,
                    new_total = new_counts.total_keys,
                    new_hot = new_counts.hot_keys,
                    "Skipping warm-start checkpoint overwrite to avoid replacing a fuller checkpoint"
                );
                return false;
            }
            true
        };

        let t0 = Instant::now();
        let abort_or_cancelled =
            || should_abort() || commit_state.is_some_and(ShutdownCommitState::is_cancelled);

        let write_result: Result<Option<usize>, String> = (|| {
            let existing_valid = match load_checkpoint_from_dir_fd(
                dir_fd,
                &self.datadir,
                WARM_START_KEYS_FILENAME,
                self.chain_id,
                self.genesis_hash,
                deadline,
                &abort_or_cancelled,
            ) {
                Ok(LoadCheckpointOutcome::Loaded {
                    keys: existing_keys,
                    mtime_secs,
                }) => {
                    let now_secs = now_unix_ms() / 1_000;
                    let existing_stale = mtime_secs.is_some_and(|m| {
                        now_secs.saturating_sub(m) >= CHECKPOINT_STALE_REFRESH_AGE_SECS
                    });
                    Some((
                        ExistingCheckpointCounts {
                            total_keys: existing_keys
                                .accounts
                                .len()
                                .saturating_add(existing_keys.slots.len()),
                            hot_keys: existing_keys
                                .hot_account_count
                                .saturating_add(existing_keys.hot_slot_count),
                        },
                        existing_stale,
                    ))
                }
                Ok(LoadCheckpointOutcome::NotFound) => None,
                Ok(LoadCheckpointOutcome::Aborted) => return Ok(None),
                Err(err) => {
                    // Corrupt, truncated, wrong-chain, or non-regular file on disk: treat as
                    // invalid so a valid checkpoint replaces and repairs it.
                    debug!("Existing warm-start checkpoint is invalid ({err}); replacing it");
                    None
                }
            };
            if let Some((prev, existing_stale)) = existing_valid
                && !check_replacement_gate(prev, existing_stale)
            {
                return Ok(None);
            }
            let keys =
                WarmStartKeys::from_sample(self.chain_id, self.genesis_hash, sample_outcome.keys);
            write_checkpoint_to_dir_fd(
                dir_fd,
                &self.datadir,
                WARM_START_KEYS_FILENAME,
                &keys,
                deadline,
                &abort_or_cancelled,
                commit_state,
            )
            .map(Some)
        })();

        match write_result {
            Ok(Some(bytes)) => {
                self.publish_gen = self.publish_gen.wrapping_add(1);
                self.last_success_at = Some(now);
                self.consecutive_failures = 0;
                info!(
                    kind = if is_shutdown { "shutdown" } else { "periodic" },
                    publish_gen = self.publish_gen,
                    accounts = new_accounts_len,
                    hot_accounts = new_hot_accounts,
                    slots = new_slots_len,
                    hot_slots = new_hot_slots,
                    bytes,
                    elapsed_ms = t0.elapsed().as_millis(),
                    "Persisted keys-only warm-start checkpoint"
                );
                true
            }
            Ok(None) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                false
            }
            Err(err) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let should_log = is_shutdown
                    || self.last_failure_log_at.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= FAILURE_LOG_INTERVAL
                    });
                if should_log {
                    self.last_failure_log_at = Some(now);
                    warn!("Failed to persist warm-start checkpoint: {err}");
                }
                false
            }
        }
    }
}

#[cfg(unix)]
enum WorkerWake {
    Exit,
    Park(Option<Instant>),
    Shutdown {
        request: Option<(
            tokio::sync::oneshot::Sender<bool>,
            Instant,
            Arc<ShutdownCommitState>,
        )>,
    },
    Work {
        rpc_ready: bool,
        head_seq: u64,
        latest_head: Option<Box<BlockHeader>>,
        canonical_head_number: Option<u64>,
    },
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn run_warm_start_worker(
    blockchain_weak: Weak<Blockchain>,
    fg_coord: Arc<ForegroundCoordinator>,
    datadir: PathBuf,
    recovered_head_number: u64,
    configured_at: Instant,
    inbox: Arc<Mutex<WorkerInbox>>,
    active_db_reads: Arc<AtomicUsize>,
    db_reads_idle: Arc<tokio::sync::Notify>,
    terminal: Arc<AtomicBool>,
) {
    // Extract config + `Store` + Store's anchored `datadir_fd`, dropping `Arc<Blockchain>`
    // strictly BEFORE RocksDB or directory I/O, and tracking the short genesis lookup via
    // `DbReadGuard` so shutdown drains cleanly before `store.shutdown()`.
    let (chain_id, genesis_hash, host_limits, flat_state_enabled, dir_fd) = {
        let (chain_id, host_limits, flat_state_enabled, store, store_dir_fd) = {
            let Some(blockchain) = blockchain_weak.upgrade() else {
                terminal.store(true, Ordering::Release);
                return;
            };
            let chain_id = blockchain.storage.get_chain_config().chain_id;
            let host_limits = WarmStartLimits::detect(&blockchain.flat_state);
            let flat_state_enabled = blockchain.flat_state.is_enabled();
            let store_dir_fd = if blockchain.storage.db_path() == datadir.as_path() {
                blockchain.storage.datadir_fd()
            } else {
                None
            };
            let store = blockchain.storage.clone();
            (
                chain_id,
                host_limits,
                flat_state_enabled,
                store,
                store_dir_fd,
            )
        };
        // Reuse the EXACT directory descriptor captured by `Store` at DB open when operating on
        // the Store's own datadir; fall back to opening `datadir` once only for in-memory/test
        // stores that have no on-disk DB directory.
        let dir_fd: Arc<rustix::fd::OwnedFd> = match store_dir_fd {
            Some(fd) => fd,
            None => match open_datadir_fd(&datadir) {
                Ok(Some(fd)) => Arc::new(fd),
                Ok(None) => {
                    warn!(
                        "Warm-start datadir {} does not exist; disabling warm-start worker",
                        datadir.display()
                    );
                    terminal.store(true, Ordering::Release);
                    return;
                }
                Err(err) => {
                    warn!("{err}; disabling warm-start worker");
                    terminal.store(true, Ordering::Release);
                    return;
                }
            },
        };
        // Enter `DbReadGuard` BEFORE checking `is_shutting_down()` (`SeqCst`) so shutdown
        // cannot observe `active_db_reads == 0` while a startup lookup slips past the gate.
        let _db_guard = DbReadGuard::enter(&active_db_reads, &db_reads_idle);
        if fg_coord.is_shutting_down() {
            drop(store);
            drop(_db_guard);
            terminal.store(true, Ordering::Release);
            return;
        }
        // Use the no-cache lookup so even startup metadata reads never populate HyperClock.
        let genesis_hash = match store.get_canonical_block_hash_no_cache(0) {
            Ok(Some(hash)) => hash,
            _ => {
                drop(store);
                drop(_db_guard);
                terminal.store(true, Ordering::Release);
                return;
            }
        };
        drop(store);
        drop(_db_guard);
        (
            chain_id,
            genesis_hash,
            host_limits,
            flat_state_enabled,
            dir_fd,
        )
    };

    let startup_expires_at = configured_at + STARTUP_REFILL_TTL;
    let mut loaded_checkpoint = !flat_state_enabled;
    let mut session: Option<WarmStartSession> = None;
    let mut session_disposed = !flat_state_enabled;
    let mut sst_warm = SstWarmState::new(host_limits);
    let mut sst_logged_done = false;
    let mut hot_pages_done = false;
    #[cfg(feature = "ethrexdb")]
    let mut hot_pages_rehydrated_cleanly = false;
    let mut hot_pages_admitted_total: usize = 0;
    let mut hot_pages_zero_progress_retries: u8 = 0;
    let mut last_unavailable: Option<(u64, u64, u64)> = None;
    let mut last_phased_slot_idx: Option<u64> = None;
    let mut last_checkpoint_slot: Option<u64> = None;
    let mut slot_ops_used: usize = 0;
    let mut slot_wall_used: Duration = Duration::ZERO;
    let mut backoff_until: Option<Instant> = None;
    let mut publisher = CheckpointPublisher::new(
        datadir.clone(),
        chain_id,
        genesis_hash,
        recovered_head_number,
        configured_at,
    );
    #[cfg(feature = "ethrexdb")]
    let mut hot_pages_scheduler =
        HotPagesCheckpointScheduler::new(recovered_head_number, configured_at);

    loop {
        let now = Instant::now();
        // Dispose expired startup session and SST warmup state strictly OUTSIDE `inbox` mutex.
        if now >= startup_expires_at {
            if !session_disposed {
                drop(session.take());
                session_disposed = true;
            }
            if !sst_warm.is_done() {
                sst_warm = SstWarmState::new(WarmStartLimits {
                    max_sst_probes: 0,
                    ..host_limits
                });
            }
            hot_pages_done = true;
        }

        // Read `(flat_gen, tip_seq)` strictly OUTSIDE `inbox` mutex (never upgrading or dropping
        // `Arc<Blockchain>` while holding `inbox`, preventing teardown deadlocks).
        let current_flat_epoch = if last_unavailable.is_some() {
            let Some(bc) = blockchain_weak.upgrade() else {
                break;
            };
            Some((bc.flat_state.generation(), bc.flat_state.tip_seq()))
        } else {
            None
        };

        let wake = {
            let Ok(mut guard) = inbox.lock() else {
                break;
            };
            if guard.exit_now || blockchain_weak.strong_count() == 0 {
                WorkerWake::Exit
            } else if guard.shutdown_checkpoint.is_some() || guard.stop {
                WorkerWake::Shutdown {
                    request: guard.shutdown_checkpoint.take(),
                }
            } else {
                let fg_busy = fg_coord.is_active();
                let in_backoff = backoff_until.is_some_and(|until| now < until);
                let need_load = guard.rpc_ready
                    && !loaded_checkpoint
                    && !session_disposed
                    && !fg_busy
                    && !in_backoff;
                let unavailable_unchanged = match (last_unavailable, current_flat_epoch) {
                    (Some((u_seq, u_gen, u_tip_seq)), Some((cur_gen, cur_tip_seq))) => {
                        guard.head_seq == u_seq && cur_gen == u_gen && cur_tip_seq == u_tip_seq
                    }
                    _ => false,
                };
                let has_session_work = guard.rpc_ready
                    && session.is_some()
                    && !fg_busy
                    && !unavailable_unchanged
                    && !in_backoff;
                let has_sst_work =
                    guard.rpc_ready && !sst_warm.is_done() && !fg_busy && !in_backoff;
                let has_hot_pages_work =
                    guard.rpc_ready && !hot_pages_done && !fg_busy && !in_backoff;
                let periodic_due = flat_state_enabled
                    && guard.rpc_ready
                    && !fg_busy
                    && !in_backoff
                    && guard
                        .canonical_head_number
                        .is_some_and(|n| publisher.is_periodic_due(now, n));
                #[cfg(feature = "ethrexdb")]
                let hot_pages_periodic_due = guard.rpc_ready
                    && hot_pages_rehydrated_cleanly
                    && !fg_busy
                    && !in_backoff
                    && guard.canonical_head_number.is_some_and(|n| {
                        hot_pages_scheduler.is_due(now, n, hot_pages_rehydrated_cleanly)
                    });
                #[cfg(not(feature = "ethrexdb"))]
                let hot_pages_periodic_due = false;

                if need_load
                    || has_session_work
                    || has_sst_work
                    || has_hot_pages_work
                    || periodic_due
                    || hot_pages_periodic_due
                {
                    WorkerWake::Work {
                        rpc_ready: guard.rpc_ready,
                        head_seq: guard.head_seq,
                        latest_head: guard.latest_head.clone().map(Box::new),
                        canonical_head_number: guard.canonical_head_number,
                    }
                } else {
                    // Compute next wakeup deadline (earliest of startup TTL, backoff, or periodic
                    // checkpoint due time so checkpoints trigger on schedule without unrelated traffic).
                    let mut wait_until: Option<Instant> = None;
                    if !session_disposed || !sst_warm.is_done() || !hot_pages_done {
                        wait_until = Some(startup_expires_at);
                    }
                    if let Some(until) = backoff_until
                        && until > now
                    {
                        wait_until = Some(wait_until.map_or(until, |w| w.min(until)));
                    }
                    if flat_state_enabled
                        && guard.rpc_ready
                        && !fg_busy
                        && let Some(due_at) = guard
                            .canonical_head_number
                            .and_then(|n| publisher.next_periodic_due_at(n))
                        && due_at > now
                    {
                        wait_until = Some(wait_until.map_or(due_at, |w| w.min(due_at)));
                    }
                    #[cfg(feature = "ethrexdb")]
                    if guard.rpc_ready
                        && !fg_busy
                        && let Some(due_at) = guard.canonical_head_number.and_then(|n| {
                            hot_pages_scheduler.next_due_at(n, hot_pages_rehydrated_cleanly)
                        })
                        && due_at > now
                    {
                        wait_until = Some(wait_until.map_or(due_at, |w| w.min(due_at)));
                    }
                    WorkerWake::Park(wait_until)
                }
            }
        };

        let (rpc_ready, head_seq, latest_head, canonical_head_number) = match wake {
            WorkerWake::Exit => break,
            WorkerWake::Park(Some(until)) => {
                let dur = until.saturating_duration_since(Instant::now());
                if !dur.is_zero() {
                    std::thread::park_timeout(dur);
                }
                continue;
            }
            WorkerWake::Park(None) => {
                std::thread::park();
                continue;
            }
            WorkerWake::Shutdown { request } => {
                // Drop warm-start session immediately and NEVER hold a strong `Arc<Blockchain>`
                // while parked waiting for the post-`store.shutdown()` final checkpoint request
                // or while performing shutdown filesystem I/O.
                drop(session.take());
                let final_req = if let Some(req) = request {
                    Some(req)
                } else {
                    loop {
                        let poll = {
                            let Ok(mut guard) = inbox.lock() else {
                                break None;
                            };
                            if let Some(req) = guard.shutdown_checkpoint.take() {
                                Some(Some(req))
                            } else if guard.exit_now || blockchain_weak.strong_count() == 0 {
                                Some(None)
                            } else {
                                None
                            }
                        };
                        match poll {
                            Some(res) => break res,
                            None => std::thread::park(),
                        }
                    }
                };
                if let Some((tx, deadline, commit_state)) = final_req {
                    let should_abort = || commit_state.is_cancelled();
                    let sampled = if !should_abort() && Instant::now() < deadline {
                        let flat_state = blockchain_weak
                            .upgrade()
                            .map(|bc| Arc::clone(&bc.flat_state));
                        // `Arc<Blockchain>` is dropped immediately; now sample and drop `flat_state`.
                        flat_state.and_then(|fs| {
                            publisher.sample_for_publish(&fs, &should_abort, Some(deadline))
                        })
                    } else {
                        None
                    };
                    let ok = sampled.is_some_and(|sample| {
                        publisher.write_sampled(
                            &dir_fd,
                            sample,
                            &should_abort,
                            Some(deadline),
                            Some(&commit_state),
                            true,
                        )
                    });
                    let _ = tx.send(ok);
                }
                break;
            }
            WorkerWake::Work {
                rpc_ready,
                head_seq,
                latest_head,
                canonical_head_number,
            } => (rpc_ready, head_seq, latest_head, canonical_head_number),
        };

        if !rpc_ready {
            continue;
        }

        // Phase A: Lazy off-main-thread checkpoint loading after Auth-RPC is serving, inside a
        // safe slot-phase window, armed with a latched per-slice cancel token, and holding ZERO
        // `Arc<Blockchain>` references across filesystem I/O.
        if !loaded_checkpoint && !session_disposed {
            let now = Instant::now();
            if now >= startup_expires_at {
                loaded_checkpoint = true;
                session_disposed = true;
            } else if let Some(head_header) = latest_head.as_ref() {
                let now_ms = now_unix_ms();
                let Some(safe_window) =
                    compute_slot_phase_window(now_ms, head_header.timestamp, host_limits)
                else {
                    backoff_until = Some(now + wait_until_safe_slot(now_ms, head_header.timestamp));
                    continue;
                };
                let load_cancel = {
                    let Some(bc) = blockchain_weak.upgrade() else {
                        break;
                    };
                    bc.try_arm_warm_slice()
                };
                let Some(load_cancel) = load_cancel else {
                    backoff_until = Some(Instant::now() + Duration::from_millis(100));
                    continue;
                };
                let load_deadline =
                    (now + safe_window.min(Duration::from_millis(1_000))).min(startup_expires_at);
                let load_res = load_checkpoint_from_dir_fd(
                    &dir_fd,
                    &datadir,
                    WARM_START_KEYS_FILENAME,
                    chain_id,
                    genesis_hash,
                    Some(load_deadline),
                    &|| load_cancel.load(Ordering::Acquire) || fg_coord.is_active(),
                );
                match load_res {
                    Ok(LoadCheckpointOutcome::Aborted) => {
                        fg_coord.disarm_slice(&load_cancel);
                        // Foreground arrived or slot window ended mid-load: retry in the next
                        // idle window rather than discarding startup warm-start permanently.
                        backoff_until = Some(Instant::now() + Duration::from_millis(100));
                        continue;
                    }
                    Ok(LoadCheckpointOutcome::Loaded { keys, .. }) if !keys.is_empty() => {
                        let load_aborted = || {
                            load_cancel.load(Ordering::Acquire)
                                || fg_coord.is_active()
                                || Instant::now() >= load_deadline
                        };
                        if load_aborted() {
                            fg_coord.disarm_slice(&load_cancel);
                            backoff_until = Some(Instant::now() + Duration::from_millis(100));
                            continue;
                        }
                        if Instant::now() >= startup_expires_at {
                            fg_coord.disarm_slice(&load_cancel);
                            loaded_checkpoint = true;
                            debug!("Discarding loaded warm-start keys: startup window elapsed");
                            session_disposed = true;
                        } else if let Some(limits) = blockchain_weak
                            .upgrade()
                            .map(|bc| WarmStartLimits::detect(&bc.flat_state))
                        {
                            // Keep `load_cancel` armed across cancellable session construction,
                            // polling `load_aborted` every 256 items and rechecking before install
                            // so foreground arrival aborts cleanly and retries in the next idle slot.
                            let built = WarmStartSession::try_new(
                                keys,
                                limits,
                                configured_at,
                                &load_aborted,
                            );
                            let aborted_after_build = load_aborted();
                            fg_coord.disarm_slice(&load_cancel);
                            if aborted_after_build || built.is_none() {
                                backoff_until = Some(Instant::now() + Duration::from_millis(100));
                                continue;
                            }
                            if let Some(s) = built {
                                loaded_checkpoint = true;
                                let (accts, hot_slots, warm_slots) = s.selected_counts();
                                info!(
                                    accounts = accts,
                                    hot_slots,
                                    warm_slots,
                                    constrained = limits.is_constrained,
                                    max_trie_probes = limits.max_trie_probes,
                                    "Loaded keys-only warm-start checkpoint on background worker"
                                );
                                session = Some(s);
                            }
                        } else {
                            fg_coord.disarm_slice(&load_cancel);
                            break;
                        }
                    }
                    Ok(LoadCheckpointOutcome::Loaded { .. } | LoadCheckpointOutcome::NotFound) => {
                        fg_coord.disarm_slice(&load_cancel);
                        loaded_checkpoint = true;
                        session_disposed = true;
                    }
                    Err(err) => {
                        fg_coord.disarm_slice(&load_cancel);
                        loaded_checkpoint = true;
                        warn!("{err}; continuing with cold startup");
                        session_disposed = true;
                    }
                }
            } else {
                loaded_checkpoint = true;
                session_disposed = true;
            }
        }

        // Phase B: Idle-slot startup refill slice (per-slot budget keyed to head-phased slot).
        // Runs interleaved `WarmStartSession` + `SstWarmState` when a checkpoint is loaded, AND
        // standalone `SstWarmState` even when `warm_start_keys.bin` is missing/invalid or
        // `FlatStateCache` is disabled/unavailable.
        // `DbReadGuard` is entered BEFORE arming so shutdown cannot race with DB admission, and
        // each snapshot quantum is capped to `MAX_SNAPSHOT_QUANTUM` so RocksDB snapshots and
        // `PinnedTrieRoot` are released promptly.
        if (session.is_some() || !sst_warm.is_done() || !hot_pages_done)
            && let Some(head_header) = latest_head.as_ref()
        {
            let now = Instant::now();
            if let Some(active_session) = session.as_ref()
                && active_session.is_expired(now)
            {
                info!("Warm-start startup window expired; disposing remaining keys");
                session = None;
                session_disposed = true;
            }
            if session.is_some() || !sst_warm.is_done() || !hot_pages_done {
                let now_ms = now_unix_ms();
                let phased_slot = phased_slot_index(now_ms, head_header.timestamp);
                if last_phased_slot_idx != Some(phased_slot) {
                    last_phased_slot_idx = Some(phased_slot);
                    slot_ops_used = 0;
                    slot_wall_used = Duration::ZERO;
                }
                let limits = session.as_ref().map_or(host_limits, |s| s.limits);
                let slot_wall_cap = Duration::from_millis(limits.max_slot_wall_ms);
                if slot_ops_used >= limits.max_slot_ops || slot_wall_used >= slot_wall_cap {
                    // Cumulative per-slot work/time cap reached: park until next head-phased slot.
                    backoff_until = Some(now + wait_until_safe_slot(now_ms, head_header.timestamp));
                } else if let Some(safe_window) =
                    compute_slot_phase_window(now_ms, head_header.timestamp, limits)
                {
                    let rem_wall = slot_wall_cap.saturating_sub(slot_wall_used);
                    let slice_dur = safe_window.min(rem_wall).min(MAX_SNAPSHOT_QUANTUM);
                    if slice_dur < Duration::from_millis(MIN_SAFE_WINDOW_MS.min(50)) {
                        backoff_until =
                            Some(now + wait_until_safe_slot(now_ms, head_header.timestamp));
                    } else {
                        // Enter `DbReadGuard` BEFORE checking `is_shutting_down()` / arming so
                        // `drain_warm_start_db_reads` can NEVER observe 0 concurrently with a
                        // newly admitted DB read.
                        let _db_guard = DbReadGuard::enter(&active_db_reads, &db_reads_idle);
                        let armed = if fg_coord.is_shutting_down() {
                            None
                        } else {
                            let Some(blockchain) = blockchain_weak.upgrade() else {
                                drop(_db_guard);
                                break;
                            };
                            if blockchain.is_foreground_busy() {
                                None
                            } else {
                                blockchain.try_arm_warm_slice().map(|cancel| {
                                    (
                                        cancel,
                                        blockchain.storage.clone(),
                                        Arc::clone(&blockchain.flat_state),
                                    )
                                })
                            }
                        };
                        // `Arc<Blockchain>` is dropped before any storage/cache work.
                        let Some((cancel, store, flat_state)) = armed else {
                            drop(_db_guard);
                            backoff_until = Some(Instant::now() + Duration::from_millis(100));
                            continue;
                        };
                        // Anchor `slice_deadline` and `hot_pages_deadline` to the SAME `now`
                        // instant used for `compute_slot_phase_window` (never extending into the
                        // guard zone). `warm_hot_pages_cancellable` holds no RocksDB snapshot and
                        // yields on every 128-page batch, so it uses `safe_window.min(rem_wall)`
                        // rather than re-reading/re-CRCing a 33.5 MiB `.hotpages` file every 500 ms.
                        let slice_deadline = (now + slice_dur).min(startup_expires_at);
                        let hot_pages_deadline = compute_hot_pages_slice_deadline(
                            now,
                            safe_window,
                            rem_wall,
                            startup_expires_at,
                        );
                        if Instant::now() >= slice_deadline {
                            drop(store);
                            drop(_db_guard);
                            fg_coord.disarm_slice(&cancel);
                            backoff_until =
                                Some(now + wait_until_safe_slot(now_ms, head_header.timestamp));
                            continue;
                        }
                        let pre_flat_gen = flat_state.generation();
                        let pre_tip_seq = flat_state.tip_seq();
                        let rem_ops = limits.max_slot_ops.saturating_sub(slot_ops_used);
                        let slice_start = Instant::now();

                        let session_available = session.is_some()
                            && last_unavailable.is_none_or(|(u_seq, u_gen, u_tip_seq)| {
                                head_seq != u_seq
                                    || pre_flat_gen != u_gen
                                    || pre_tip_seq != u_tip_seq
                            });

                        // On EthrexDB, rehydrate S3FifoPageCache from persisted hot-page hints
                        // first so both live traffic and subsequent warm-start reads hit RAM in
                        // ~18 ns; on RocksDB/InMemory this returns `Ok(None)` immediately and
                        // falls straight through to `session` / `sst_warm` in the same slice.
                        const HOT_PAGE_WARM_BATCH: usize = 128;
                        let mut ran_hot_pages = false;
                        if !hot_pages_done && rem_ops >= HOT_PAGE_WARM_BATCH {
                            let max_warm_bytes = limits.max_hot_page_warm_bytes();
                            let rem_bytes = max_warm_bytes
                                .saturating_sub(hot_pages_admitted_total.saturating_mul(4096));
                            let req_bytes = rem_bytes.min(rem_ops.saturating_mul(4096));
                            if rem_bytes < 4096 {
                                hot_pages_done = true;
                            } else if req_bytes >= 4096 {
                                // `warm_cache_from_hints_with_yield` already caps actual disk
                                // admissions at `req_bytes / 4096 <= rem_ops`. Do NOT cap total
                                // yield callbacks by `rem_ops / 128`, because subsequent slots
                                // rescan the already-cached prefix in RAM (~15 ns/hint, zero disk
                                // I/O) before resuming disk admissions at the first uncached hint.
                                let hp_res =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        store.warm_hot_pages_cancellable(
                                            req_bytes,
                                            &cancel,
                                            &mut || {
                                                !cancel.load(Ordering::Acquire)
                                                    && !fg_coord.is_active()
                                                    && Instant::now() < hot_pages_deadline
                                            },
                                        )
                                    }));
                                match hp_res {
                                    Ok(Ok(None)) => {
                                        hot_pages_done = true;
                                        #[cfg(feature = "ethrexdb")]
                                        hot_pages_scheduler.mark_unsupported();
                                    }
                                    Ok(Ok(Some((admitted, already_cached, stopped_early)))) => {
                                        ran_hot_pages = true;
                                        hot_pages_admitted_total =
                                            hot_pages_admitted_total.saturating_add(admitted);
                                        let disk_ops = admitted.max(HOT_PAGE_WARM_BATCH);
                                        slot_ops_used = slot_ops_used.saturating_add(disk_ops);
                                        match classify_hot_pages_slice_outcome(
                                            stopped_early,
                                            hot_pages_admitted_total,
                                            max_warm_bytes,
                                        ) {
                                            HotPagesSliceCompletion::StreamComplete => {
                                                hot_pages_done = true;
                                                #[cfg(feature = "ethrexdb")]
                                                {
                                                    hot_pages_rehydrated_cleanly = true;
                                                }
                                                if hot_pages_admitted_total > 0
                                                    || already_cached > 0
                                                {
                                                    info!(
                                                        pages_admitted = hot_pages_admitted_total,
                                                        pages_already_cached = already_cached,
                                                        "Completed background EthrexDB hot-page cache rehydration"
                                                    );
                                                }
                                            }
                                            HotPagesSliceCompletion::BudgetReached => {
                                                // Reached the host-tier warm budget before stream
                                                // EOF (e.g. constrained CPU count on a large-RAM
                                                // cache): stop startup warming WITHOUT enabling
                                                // periodic overwrite so a richer existing hints
                                                // file is preserved.
                                                hot_pages_done = true;
                                                if hot_pages_admitted_total > 0
                                                    || already_cached > 0
                                                {
                                                    info!(
                                                        pages_admitted = hot_pages_admitted_total,
                                                        pages_already_cached = already_cached,
                                                        "Reached EthrexDB hot-page rehydration budget before end of hints stream"
                                                    );
                                                }
                                            }
                                            HotPagesSliceCompletion::InProgress => {
                                                if cancel.load(Ordering::Acquire)
                                                    || fg_coord.is_active()
                                                {
                                                    if admitted > 0 {
                                                        hot_pages_zero_progress_retries = 0;
                                                    }
                                                    backoff_until = Some(
                                                        Instant::now() + Duration::from_millis(250),
                                                    );
                                                } else if admitted > 0 {
                                                    // Admitted up to this slot's disk quota or slice
                                                    // deadline cleanly; resume in next slot if quota
                                                    // is full.
                                                    hot_pages_zero_progress_retries = 0;
                                                    backoff_until = None;
                                                } else {
                                                    hot_pages_zero_progress_retries =
                                                        hot_pages_zero_progress_retries
                                                            .saturating_add(1);
                                                    if hot_pages_zero_progress_retries >= 4 {
                                                        hot_pages_done = true;
                                                    } else {
                                                        backoff_until = Some(
                                                            Instant::now()
                                                                + Duration::from_millis(250),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        ran_hot_pages = true;
                                        hot_pages_done = true;
                                        warn!(
                                            error = %err,
                                            "EthrexDB hot-page cache rehydration failed; continuing cold"
                                        );
                                    }
                                    Err(_) => {
                                        ran_hot_pages = true;
                                        hot_pages_done = true;
                                        warn!(
                                            "EthrexDB hot-page cache rehydration panicked; disabling"
                                        );
                                    }
                                }
                            }
                        }

                        if ran_hot_pages {
                            drop(store);
                            drop(_db_guard);
                            fg_coord.disarm_slice(&cancel);
                            slot_wall_used = slot_wall_used.saturating_add(slice_start.elapsed());
                        } else if session_available && let Some(active_session) = session.as_mut() {
                            let run_res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    active_session.run_window_with_sst(
                                        &store,
                                        &flat_state,
                                        head_header,
                                        &cancel,
                                        &|| cancel.load(Ordering::Acquire) || fg_coord.is_active(),
                                        slice_deadline,
                                        rem_ops,
                                        (!sst_warm.is_done()).then_some(&mut sst_warm),
                                    )
                                }));
                            drop(store);
                            drop(_db_guard);
                            fg_coord.disarm_slice(&cancel);
                            slot_wall_used = slot_wall_used.saturating_add(slice_start.elapsed());
                            match run_res {
                                Ok(WarmWindowOutcome::Completed(stats)) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    info!(
                                        accounts_filled = stats.accounts_filled,
                                        slots_filled = stats.slots_filled,
                                        codes_admitted = stats.codes_admitted,
                                        sst_probes_sent = stats.sst_probes_sent,
                                        verified_disk_nodes = stats.verified_disk_nodes,
                                        verified_memo_hits = stats.verified_memo_hits,
                                        "Completed keys-only warm-start refill"
                                    );
                                    session = None;
                                    session_disposed = true;
                                }
                                Ok(WarmWindowOutcome::Expired(stats)) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    info!(
                                        accounts_filled = stats.accounts_filled,
                                        slots_filled = stats.slots_filled,
                                        "Warm-start session expired; disposed remaining keys"
                                    );
                                    session = None;
                                    session_disposed = true;
                                }
                                Ok(WarmWindowOutcome::Failed(stats)) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    warn!(
                                        errors = stats.errors,
                                        "Warm-start session hit error budget; disposing session"
                                    );
                                    session = None;
                                    session_disposed = true;
                                }
                                Ok(WarmWindowOutcome::Progressed(stats)) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    last_unavailable = None;
                                    backoff_until = None;
                                }
                                Ok(WarmWindowOutcome::Contended(stats)) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    last_unavailable = None;
                                    backoff_until =
                                        Some(Instant::now() + Duration::from_millis(100));
                                }
                                Ok(WarmWindowOutcome::Unavailable(stats)) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    last_unavailable = Some((head_seq, pre_flat_gen, pre_tip_seq));
                                }
                                Ok(WarmWindowOutcome::Cancelled(stats)) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    backoff_until =
                                        Some(Instant::now() + Duration::from_millis(250));
                                }
                                Ok(WarmWindowOutcome::Backoff { stats, delay }) => {
                                    slot_ops_used = slot_ops_used.saturating_add(stats.total_ops());
                                    backoff_until = Some(Instant::now() + delay);
                                }
                                Err(_) => {
                                    warn!(
                                        "Warm-start refill panicked; discarding session permanently"
                                    );
                                    session = None;
                                    session_disposed = true;
                                }
                            }
                        } else if !sst_warm.is_done() && rem_ops > 0 {
                            // Standalone SST filter/index warmup (runs even without checkpoint or
                            // when FlatStateCache is disabled/unavailable).
                            let max_batches = (rem_ops / limits.sst_batch_keys.max(1)).clamp(1, 16);
                            let sst_res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    sst_warm.step_batches(
                                        &store,
                                        &|| {
                                            cancel.load(Ordering::Acquire)
                                                || fg_coord.is_active()
                                                || Instant::now() >= slice_deadline
                                        },
                                        max_batches,
                                        rem_ops,
                                    )
                                }));
                            drop(store);
                            drop(_db_guard);
                            fg_coord.disarm_slice(&cancel);
                            slot_wall_used = slot_wall_used.saturating_add(slice_start.elapsed());
                            match sst_res {
                                Ok(SstStepOutcome::Progressed { probes_sent, .. }) => {
                                    slot_ops_used = slot_ops_used.saturating_add(probes_sent);
                                    backoff_until = None;
                                }
                                Ok(SstStepOutcome::Done { probes_sent, .. }) => {
                                    slot_ops_used = slot_ops_used.saturating_add(probes_sent);
                                    if !sst_logged_done {
                                        sst_logged_done = true;
                                        let (total_sent, total_hits, bytes_added) =
                                            sst_warm.totals();
                                        info!(
                                            sst_probes_sent = total_sent,
                                            sst_probes_hits = total_hits,
                                            sst_cache_bytes_added = bytes_added,
                                            "Completed background L1..L6 SST filter/index warmup"
                                        );
                                    }
                                }
                                Ok(SstStepOutcome::Cancelled { probes_sent, .. }) => {
                                    slot_ops_used = slot_ops_used.saturating_add(probes_sent);
                                    backoff_until =
                                        Some(Instant::now() + Duration::from_millis(250));
                                }
                                Ok(SstStepOutcome::Deferred { probes_sent, .. }) => {
                                    slot_ops_used = slot_ops_used.saturating_add(probes_sent);
                                    backoff_until =
                                        Some(Instant::now() + Duration::from_millis(100));
                                }
                                Ok(SstStepOutcome::Backoff {
                                    probes_sent, delay, ..
                                }) => {
                                    slot_ops_used = slot_ops_used.saturating_add(probes_sent);
                                    backoff_until = Some(Instant::now() + delay);
                                }
                                Err(_) => {
                                    warn!("SST filter warmup panicked; disabling SST warmup");
                                    sst_warm = SstWarmState::new(WarmStartLimits {
                                        max_sst_probes: 0,
                                        ..host_limits
                                    });
                                }
                            }
                        } else {
                            drop(store);
                            drop(_db_guard);
                            fg_coord.disarm_slice(&cancel);
                            if !hot_pages_done && rem_ops < HOT_PAGE_WARM_BATCH {
                                // Remaining slot op quota is below one hot-page warm batch and no
                                // other startup work ran: park until the next slot instead of
                                // spinning on the partial remainder.
                                slot_ops_used = limits.max_slot_ops;
                                let wait = wait_until_safe_slot(now_ms, head_header.timestamp);
                                merge_future_backoff(&mut backoff_until, now, now + wait);
                            }
                        }
                    }
                } else {
                    // Inside pre-slot guard window: park until the next safe slot begins.
                    backoff_until = Some(now + wait_until_safe_slot(now_ms, head_header.timestamp));
                }
            }
        }

        // Phase C: Periodic checkpointing (single-publisher, idle-only, gated on the UNCLAMPED
        // remaining safe time before `slot_guard_ms` >= 3000 ms so BOTH SIGMA and UTILITY run
        // periodic checkpoints with >= 2000 ms buffer before the pre-slot guard zone, armed with
        // a latched per-slice cancel token, and holding ZERO `Arc<Blockchain>` / `Arc<FlatStateCache>`
        // across filesystem I/O). At most one periodic checkpoint (flat-state OR hot-page hints)
        // executes per phased 12-second slot (`last_checkpoint_slot`).
        if flat_state_enabled
            && let Some(head_num) = canonical_head_number
            && !fg_coord.is_active()
            && backoff_until.is_none_or(|until| Instant::now() >= until)
            && publisher.is_periodic_due(Instant::now(), head_num)
            && let Some(head_header) = latest_head.as_ref()
        {
            let now = Instant::now();
            let now_ms = now_unix_ms();
            let current_slot = phased_slot_index(now_ms, head_header.timestamp);
            if !periodic_checkpoint_slot_allowed(last_checkpoint_slot, current_slot) {
                let wait = wait_until_safe_slot(now_ms, head_header.timestamp);
                merge_future_backoff(&mut backoff_until, now, now + wait);
            } else {
                let safe_remaining = compute_slot_phase_remaining_before_guard(
                    now_ms,
                    head_header.timestamp,
                    host_limits,
                )
                .filter(|&w| w >= Duration::from_millis(3_000));
                if let Some(safe_remaining) = safe_remaining {
                    let publish_budget = safe_remaining
                        .saturating_sub(Duration::from_millis(2_000))
                        .min(Duration::from_millis(1_000));
                    let publish_deadline = now + publish_budget;
                    let armed = {
                        let Some(blockchain) = blockchain_weak.upgrade() else {
                            break;
                        };
                        if blockchain.is_foreground_busy() {
                            None
                        } else {
                            blockchain
                                .try_arm_warm_slice()
                                .map(|cancel| (cancel, Arc::clone(&blockchain.flat_state)))
                        }
                    };
                    if let Some((pub_cancel, flat_state)) = armed {
                        last_checkpoint_slot = Some(current_slot);
                        let abort_check =
                            || pub_cancel.load(Ordering::Acquire) || fg_coord.is_active();
                        let sampled =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                publisher.sample_for_publish(
                                    &flat_state,
                                    &abort_check,
                                    Some(publish_deadline),
                                )
                            }))
                            .ok()
                            .flatten();
                        drop(flat_state);
                        if let Some(sample) = sampled {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                publisher.write_sampled(
                                    &dir_fd,
                                    sample,
                                    &abort_check,
                                    Some(publish_deadline),
                                    None,
                                    false,
                                );
                            }));
                        }
                        fg_coord.disarm_slice(&pub_cancel);
                    } else {
                        backoff_until = Some(Instant::now() + Duration::from_millis(100));
                    }
                } else {
                    // Inside pre-slot guard window: park until the next safe slot begins.
                    let wait = wait_until_safe_slot(now_ms, head_header.timestamp);
                    merge_future_backoff(&mut backoff_until, now, now + wait);
                }
            }
        }

        // Phase C (EthrexDB): Periodic `SIGKILL`-safe hot-page cache hint checkpointing.
        // Runs at most once every 15 minutes AFTER startup hot-page rehydration completes cleanly,
        // never in the same phased 12-second slot as a keys-only `FlatStateCache` checkpoint
        // (`last_checkpoint_slot`), and cooperatively yielding/cancelling whenever foreground block
        // import or shutdown starts. Intentionally does NOT hold `DbReadGuard`, so a slow
        // `sync_data`/`fsync` can NEVER delay `drain_warm_start_db_reads` or canonical database
        // durability on shutdown; `EthrexDbHybridBackend::flush_for_shutdown()` instead signals
        // lock-free shutdown BEFORE canonical durability and enforces `HotPagesPeriodicGate`
        // quiescence strictly AFTER canonical durability before authoritative shutdown publication.
        // Admission requires >= 3000 ms before the pre-slot guard window (leaving >= 2000 ms of
        // headroom beyond the 1000 ms cooperative budget for non-interruptible `sync_data`/`fsync`).
        #[cfg(feature = "ethrexdb")]
        if hot_pages_rehydrated_cleanly
            && let Some(head_num) = canonical_head_number
            && !fg_coord.is_active()
            && !fg_coord.is_shutting_down()
            && backoff_until.is_none_or(|until| Instant::now() >= until)
            && hot_pages_scheduler.is_due(Instant::now(), head_num, hot_pages_rehydrated_cleanly)
            && let Some(head_header) = latest_head.as_ref()
        {
            let now = Instant::now();
            let now_ms = now_unix_ms();
            let current_slot = phased_slot_index(now_ms, head_header.timestamp);
            if !periodic_checkpoint_slot_allowed(last_checkpoint_slot, current_slot) {
                let wait = wait_until_safe_slot(now_ms, head_header.timestamp);
                merge_future_backoff(&mut backoff_until, now, now + wait);
            } else {
                let safe_remaining = compute_slot_phase_remaining_before_guard(
                    now_ms,
                    head_header.timestamp,
                    host_limits,
                )
                .filter(|&w| w >= Duration::from_millis(3_000));
                if let Some(safe_remaining) = safe_remaining {
                    let save_budget = safe_remaining
                        .saturating_sub(Duration::from_millis(2_000))
                        .min(Duration::from_millis(1_000));
                    let save_deadline = now + save_budget;
                    let armed = if fg_coord.is_shutting_down() {
                        None
                    } else {
                        let Some(blockchain) = blockchain_weak.upgrade() else {
                            break;
                        };
                        if blockchain.is_foreground_busy() {
                            None
                        } else {
                            blockchain
                                .try_arm_warm_slice()
                                .map(|cancel| (cancel, blockchain.storage.clone()))
                        }
                    };
                    // `Arc<Blockchain>` is dropped before any cache scan or filesystem I/O.
                    if let Some((save_cancel, store)) = armed {
                        last_checkpoint_slot = Some(current_slot);
                        let save_res =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                store.save_hot_pages_cancellable(&save_cancel, &mut || {
                                    !save_cancel.load(Ordering::Acquire)
                                        && !fg_coord.is_active()
                                        && !fg_coord.is_shutting_down()
                                        && Instant::now() < save_deadline
                                })
                            }));
                        drop(store);
                        fg_coord.disarm_slice(&save_cancel);
                        let finished_at = Instant::now();
                        match save_res {
                            Ok(Ok(SaveHotPagesOutcome::Saved(saved))) => {
                                hot_pages_scheduler.record_saved(finished_at, saved);
                                if saved > 0 {
                                    debug!(
                                        saved_pages = saved,
                                        "Saved periodic EthrexDB hot-page cache hints"
                                    );
                                }
                            }
                            Ok(Ok(SaveHotPagesOutcome::Cancelled)) => {
                                hot_pages_scheduler.record_cancelled(finished_at);
                                backoff_until = Some(finished_at + Duration::from_millis(250));
                            }
                            Ok(Ok(SaveHotPagesOutcome::Unsupported)) => {
                                hot_pages_scheduler.mark_unsupported();
                            }
                            Ok(Err(err)) => {
                                hot_pages_scheduler.record_failure(finished_at, &err.to_string());
                            }
                            Err(_) => {
                                hot_pages_scheduler.record_failure(
                                    finished_at,
                                    "periodic hot-page hint save panicked",
                                );
                                hot_pages_scheduler.mark_unsupported();
                            }
                        }
                    } else {
                        backoff_until = Some(Instant::now() + Duration::from_millis(100));
                    }
                } else {
                    // Inside pre-slot guard window: park until the next safe slot begins.
                    let wait = wait_until_safe_slot(now_ms, head_header.timestamp);
                    merge_future_backoff(&mut backoff_until, now, now + wait);
                }
            }
        }
    }

    terminal.store(true, Ordering::Release);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use ethrex_common::constants::EMPTY_TRIE_HASH;
    use ethrex_common::types::{
        AccountInfo, AccountUpdate, Block, BlockBody, Code, Fork, Genesis, GenesisAccount,
    };
    use ethrex_common::utils::keccak;
    use ethrex_storage::{EngineType, FlatStateCacheBudget, Store, VerifiedSlotLookup};
    use ethrex_vm::backends::FlatStateLayer;
    use std::collections::BTreeMap;

    fn test_genesis(accounts: BTreeMap<Address, GenesisAccount>) -> Genesis {
        let mut genesis = Genesis::default();
        genesis.config.chain_id = 1;
        genesis.alloc = accounts;
        genesis
    }

    async fn test_store(genesis: Genesis) -> Store {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        store
    }

    fn genesis_account(
        balance: u64,
        nonce: u64,
        storage: BTreeMap<U256, U256>,
        code: bytes::Bytes,
    ) -> GenesisAccount {
        GenesisAccount {
            code,
            storage,
            balance: U256::from(balance),
            nonce,
        }
    }

    #[test]
    fn encode_decode_roundtrip_and_corruption_guards() {
        let genesis = H256::repeat_byte(0xAA);
        let a1 = Address::from_low_u64_be(1);
        let a2 = Address::from_low_u64_be(2);
        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: genesis,
            accounts: vec![a1, a2],
            hot_account_count: 1,
            slots: vec![
                (0, H256::from_low_u64_be(10)),
                (1, H256::from_low_u64_be(20)),
            ],
            hot_slot_count: 1,
        };
        let bytes = encode_keys(&keys).unwrap();
        let decoded = decode_keys(&bytes, 1, genesis).unwrap();
        assert_eq!(decoded, keys);

        // Wrong chain ID
        assert!(matches!(
            decode_keys(&bytes, 5, genesis),
            Err(WarmStartError::ChainMismatch { .. })
        ));
        // Wrong genesis hash
        assert!(matches!(
            decode_keys(&bytes, 1, H256::repeat_byte(0xBB)),
            Err(WarmStartError::ChainMismatch { .. })
        ));
        // Truncated
        assert!(matches!(
            decode_keys(&bytes[..bytes.len() - 1], 1, genesis),
            Err(WarmStartError::ChecksumMismatch | WarmStartError::TooSmall)
        ));
        // Bit flip -> CRC mismatch
        let mut flipped = bytes;
        flipped[HEADER_LEN + 3] ^= 0x01;
        assert_eq!(
            decode_keys(&flipped, 1, genesis),
            Err(WarmStartError::ChecksumMismatch)
        );
    }

    #[test]
    fn decode_rejects_duplicate_accounts_and_slots() {
        let genesis = H256::repeat_byte(0x11);
        let a1 = Address::from_low_u64_be(42);
        let dup_acct = WarmStartKeys {
            chain_id: 1,
            genesis_hash: genesis,
            accounts: vec![a1, a1],
            hot_account_count: 1,
            slots: vec![],
            hot_slot_count: 0,
        };
        assert_eq!(
            encode_keys(&dup_acct),
            Err(WarmStartError::DuplicateKey("account"))
        );

        // Craft raw checksummed bytes with duplicate accounts to verify decoder rejects them too.
        let mut raw = Vec::new();
        raw.extend_from_slice(FILE_MAGIC);
        raw.extend_from_slice(&FILE_VERSION.to_le_bytes());
        raw.extend_from_slice(&1u64.to_le_bytes());
        raw.extend_from_slice(genesis.as_bytes());
        raw.extend_from_slice(&2u32.to_le_bytes());
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(a1.as_bytes());
        raw.extend_from_slice(a1.as_bytes());
        raw.extend_from_slice(&crc32_ieee(&raw).to_le_bytes());
        assert_eq!(
            decode_keys(&raw, 1, genesis),
            Err(WarmStartError::DuplicateKey("account"))
        );

        // Craft raw checksummed bytes with duplicate (acct_idx, slot).
        let slot = H256::from_low_u64_be(99);
        let mut raw_slots = Vec::new();
        raw_slots.extend_from_slice(FILE_MAGIC);
        raw_slots.extend_from_slice(&FILE_VERSION.to_le_bytes());
        raw_slots.extend_from_slice(&1u64.to_le_bytes());
        raw_slots.extend_from_slice(genesis.as_bytes());
        raw_slots.extend_from_slice(&1u32.to_le_bytes());
        raw_slots.extend_from_slice(&1u32.to_le_bytes());
        raw_slots.extend_from_slice(&2u32.to_le_bytes());
        raw_slots.extend_from_slice(&2u32.to_le_bytes());
        raw_slots.extend_from_slice(a1.as_bytes());
        for _ in 0..2 {
            raw_slots.extend_from_slice(&0u32.to_le_bytes());
            raw_slots.extend_from_slice(slot.as_bytes());
        }
        raw_slots.extend_from_slice(&crc32_ieee(&raw_slots).to_le_bytes());
        assert_eq!(
            decode_keys(&raw_slots, 1, genesis),
            Err(WarmStartError::DuplicateKey("slot"))
        );
    }

    #[test]
    fn slot_phase_window_skips_sigma_guard_zone() {
        let sigma = WarmStartLimits::for_host(Some(32 * 1024 * 1024 * 1024), 6, 100_000, 200_000);
        assert!(sigma.is_constrained);
        assert_eq!(sigma.max_trie_probes, 0);

        let head_ts = 1_700_000_000u64;
        // 2s after head -> 10s until next slot -> safe 8s -> clamped to 2.5s
        let win = compute_slot_phase_window(head_ts * 1000 + 2_000, head_ts, sigma);
        assert_eq!(win, Some(Duration::from_millis(SIGMA_MAX_SLOT_WALL_MS)));
        // 9.5s after head -> 2.5s until next slot -> safe 0.5s
        let win = compute_slot_phase_window(head_ts * 1000 + 9_500, head_ts, sigma);
        assert_eq!(win, Some(Duration::from_millis(500)));
        // 10.5s after head -> 1.5s until next slot -> inside 2s SIGMA guard -> SKIP (None)!
        assert_eq!(
            compute_slot_phase_window(head_ts * 1000 + 10_500, head_ts, sigma),
            None
        );
        // 11.9s after head -> SKIP (None)!
        assert_eq!(
            compute_slot_phase_window(head_ts * 1000 + 11_900, head_ts, sigma),
            None
        );
    }

    #[test]
    fn unified_account_budget_caps_slot_owners() {
        let genesis = H256::repeat_byte(0x22);
        let accounts: Vec<Address> = (1..=100u64).map(Address::from_low_u64_be).collect();
        // Slots owned by accounts 50..100 (outside a naive 20-account prefix).
        let slots: Vec<(u32, H256)> = (50..100u32)
            .map(|idx| (idx, H256::from_low_u64_be(u64::from(idx))))
            .collect();
        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: genesis,
            accounts,
            hot_account_count: 50,
            slots,
            hot_slot_count: 25,
        };
        let limits = WarmStartLimits {
            max_accounts: 20,
            max_slots: 50,
            max_code_bytes: 1024 * 1024,
            max_code_disk_attempts: 64,
            max_trie_probes: 0,
            max_slot_wall_ms: 2_500,
            max_slot_ops: 1_000,
            slot_guard_ms: 2_000,
            ..WarmStartLimits::for_host(Some(32 * 1024 * 1024 * 1024), 6, 40, 100)
        };
        let session = WarmStartSession::new(keys, limits, Instant::now());
        let (sel_accts, sel_hot_slots, sel_warm_slots) = session.selected_counts();
        assert_eq!(sel_accts, 20);
        // Hot-slot owners got reserved space (at least 10) and total distinct accounts never exceeded 20.
        assert!(sel_hot_slots >= 10);
        assert!(sel_hot_slots + sel_warm_slots <= 20);
    }

    #[cfg(unix)]
    #[test]
    fn loader_rejects_symlink_and_fifo_without_blocking() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let genesis = H256::repeat_byte(0x33);
        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: genesis,
            accounts: vec![Address::from_low_u64_be(1)],
            hot_account_count: 1,
            slots: vec![],
            hot_slot_count: 0,
        };
        write_checkpoint_to_datadir(dir.path(), "real.bin", &keys).unwrap();
        symlink(dir.path().join("real.bin"), dir.path().join("link.bin")).unwrap();

        let err = load_checkpoint_from_datadir(dir.path(), "link.bin", 1, genesis).unwrap_err();
        assert!(err.contains("failed to open"), "unexpected err: {err}");

        // Create a FIFO using `mkfifo` command if available and verify non-blocking rejection.
        let fifo_path = dir.path().join("fifo.bin");
        if std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .is_ok_and(|s| s.success())
        {
            let t0 = Instant::now();
            let err = load_checkpoint_from_datadir(dir.path(), "fifo.bin", 1, genesis).unwrap_err();
            assert!(
                t0.elapsed() < Duration::from_secs(1),
                "FIFO load blocked unexpectedly"
            );
            assert!(
                err.contains("non-regular") || err.contains("failed to open"),
                "unexpected fifo err: {err}"
            );
        }
    }

    /// Regression test for P1 #1: account `addr` held `slot_old = 555`, was wiped, and recreated
    /// with only `slot_new = 999` (non-empty storage root), while `flat_key_values_complete()` is
    /// `true` and the stale `slot_old = 555` row still survives in `STORAGE_FLATKEYVALUE`.
    /// Warm-start MUST publish `0` for `slot_old` and `999` for `slot_new`, matching the trie.
    #[tokio::test]
    async fn wiped_and_recreated_account_with_stale_fkv_row_never_caches_pre_wipe_slot() {
        let addr = Address::from_low_u64_be(0xCAFE);
        let slot_old = H256::from_low_u64_be(1);
        let slot_new = H256::from_low_u64_be(2);

        let mut alloc = BTreeMap::new();
        let mut init_storage = BTreeMap::new();
        init_storage.insert(U256::from(1), U256::from(555));
        alloc.insert(
            addr,
            genesis_account(100, 1, init_storage, bytes::Bytes::new()),
        );
        let store = test_store(test_genesis(alloc)).await;
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let genesis_hash = genesis_header.hash();

        // Populate the real flat key-value tables at genesis so `STORAGE_FLATKEYVALUE` holds
        // `(addr, slot_old) = 555` and `flat_key_values_complete()` becomes `true`.
        store.generate_flatkeyvalue().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !store.flat_key_values_complete() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(store.flat_key_values_complete());

        // Wipe `addr` and recreate it with only `slot_new = 999` (non-empty storage root!).
        let mut new_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        new_storage.insert(slot_new, U256::from(999));
        let updates = vec![AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                balance: U256::from(200),
                nonce: 2,
                code_hash: *EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: new_storage,
            removed_storage: true,
        }];
        let batch = store
            .apply_account_updates_batch(genesis_hash, &updates)
            .unwrap()
            .unwrap();
        let h1 = BlockHeader {
            parent_hash: genesis_hash,
            number: 1,
            state_root: batch.state_trie_hash,
            timestamp: genesis_header.timestamp + 12,
            ..Default::default()
        };
        let b1 = Block::new(h1.clone(), BlockBody::default());
        let h1 = b1.header.clone();
        let b1_hash = b1.hash();
        store
            .store_block_updates(ethrex_storage::UpdateBatch {
                account_updates: batch.state_updates,
                storage_updates: batch.storage_updates,
                wiped_storages: batch.wiped_storages,
                receipts: vec![(b1_hash, vec![])],
                blocks: vec![b1],
                code_updates: batch.code_updates,
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .unwrap();
        store
            .forkchoice_update(vec![(1, b1_hash)], 1, b1_hash, None, None)
            .await
            .unwrap();

        // Check cold vs warmed parity BEFORE disk commit (uncommitted wipe in TrieLayerCache).
        let hashed_addr = keccak(addr);
        let state_view_uncommitted = store.state_view_no_cache(h1.state_root).unwrap().unwrap();
        let acct = state_view_uncommitted
            .account_state_no_cache(addr)
            .unwrap()
            .unwrap();
        assert_ne!(acct.storage_root, *EMPTY_TRIE_HASH);
        assert_eq!(
            state_view_uncommitted
                .storage_at_with_root(addr, hashed_addr, acct.storage_root, slot_old)
                .unwrap(),
            None,
            "cold pinned StateView must honor uncommitted wipe barrier"
        );
        assert_eq!(
            state_view_uncommitted
                .storage_at_with_root(addr, hashed_addr, acct.storage_root, slot_new)
                .unwrap(),
            Some(U256::from(999))
        );
        assert_eq!(
            store
                .get_storage_at_root_with_known_storage_root(
                    h1.state_root,
                    hashed_addr,
                    acct.storage_root,
                    slot_old
                )
                .unwrap(),
            None,
            "cold live Store read must honor uncommitted wipe barrier"
        );
        assert_eq!(
            store
                .get_storage_at_root_with_known_storage_root(
                    h1.state_root,
                    hashed_addr,
                    acct.storage_root,
                    slot_new
                )
                .unwrap(),
            Some(U256::from(999))
        );

        // Flush `h1` to disk via a follow-up block so `commit_to_disk` commits the wiped layer
        // and deletes pre-wipe flat-KV rows on disk.
        let h2 = BlockHeader {
            parent_hash: b1_hash,
            number: 2,
            state_root: h1.state_root,
            timestamp: h1.timestamp + 12,
            ..Default::default()
        };
        let b2 = Block::new(h2, BlockBody::default());
        let h2 = b2.header.clone();
        let b2_hash = b2.hash();
        store
            .store_block_updates(ethrex_storage::UpdateBatch {
                account_updates: vec![],
                storage_updates: vec![],
                wiped_storages: vec![],
                receipts: vec![(b2_hash, vec![])],
                blocks: vec![b2],
                code_updates: vec![],
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .unwrap();
        store
            .forkchoice_update(vec![(2, b2_hash)], 2, b2_hash, None, None)
            .await
            .unwrap();

        // Verify cold live Store, cold pinned StateView, cold batch read, verified trie, AND
        // warmed FlatStateView ALL agree after disk commit: `slot_old == None/0`, `slot_new == 999`.
        let state_view = store.state_view_no_cache(h2.state_root).unwrap().unwrap();
        assert_eq!(
            state_view
                .storage_at_with_root(addr, hashed_addr, acct.storage_root, slot_old)
                .unwrap(),
            None,
            "cold pinned StateView must not see pre-wipe flat-KV row after disk commit"
        );
        assert_eq!(
            state_view
                .storage_at_with_root(addr, hashed_addr, acct.storage_root, slot_new)
                .unwrap(),
            Some(U256::from(999))
        );
        assert_eq!(
            store
                .get_storage_at_root_with_known_storage_root(
                    h2.state_root,
                    hashed_addr,
                    acct.storage_root,
                    slot_old
                )
                .unwrap(),
            None,
            "cold live Store read must not see pre-wipe flat-KV row after disk commit"
        );
        let batch_vals = store
            .get_storage_values_batch_by_root(
                h2.state_root,
                &[
                    (hashed_addr, acct.storage_root, slot_old),
                    (hashed_addr, acct.storage_root, slot_new),
                ],
            )
            .unwrap();
        assert_eq!(batch_vals, vec![None, Some(U256::from(999))]);

        assert_eq!(
            state_view
                .verified_storage_slot_no_cache(keccak(addr), acct.storage_root, slot_old, &|| {
                    false
                })
                .unwrap(),
            VerifiedSlotLookup::Absent
        );
        assert_eq!(
            state_view
                .verified_storage_slot_no_cache(keccak(addr), acct.storage_root, slot_new, &|| {
                    false
                })
                .unwrap(),
            VerifiedSlotLookup::Present(U256::from(999))
        );

        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        let fork = store.get_chain_config().fork(h2.timestamp);
        assert!(flat_state.init_tip_if_empty(h2.hash(), fork));

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash,
            accounts: vec![addr],
            hot_account_count: 1,
            slots: vec![(0, slot_old), (0, slot_new)],
            hot_slot_count: 2,
        };
        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = session.run_window(
            &store,
            &flat_state,
            &h2,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            1_000,
        );
        assert!(matches!(outcome, WarmWindowOutcome::Completed(_)));

        let view = flat_state.view_at(h2.hash(), fork).unwrap();
        assert_eq!(
            view.storage(addr, slot_old),
            Some(U256::zero()),
            "pre-wipe stale FKV row must NEVER be cached as 555"
        );
        assert_eq!(
            view.storage(addr, slot_new),
            Some(U256::from(999)),
            "recreated slot must match authoritative storage trie"
        );
    }

    /// Regression test for P2 #2 & P2 #4:
    /// - Mid-chunk cancellation after the 1st key resumes at the 2nd key without skipping anything.
    /// - Cache generation change restarts eligible flat-key cursors while preserving code dedup.
    #[tokio::test]
    async fn mid_chunk_cancel_and_generation_reset_preserve_exact_progress() {
        let a1 = Address::from_low_u64_be(0x101);
        let a2 = Address::from_low_u64_be(0x102);
        let a3 = Address::from_low_u64_be(0x103);
        let s1 = H256::from_low_u64_be(1);
        let s2 = H256::from_low_u64_be(2);

        let mut alloc = BTreeMap::new();
        let mut st = BTreeMap::new();
        st.insert(U256::from(1), U256::from(11));
        st.insert(U256::from(2), U256::from(22));
        alloc.insert(
            a1,
            genesis_account(10, 1, st, bytes::Bytes::from_static(&[0x60, 0x00, 0x00])),
        );
        alloc.insert(
            a2,
            genesis_account(20, 2, BTreeMap::new(), bytes::Bytes::new()),
        );
        alloc.insert(
            a3,
            genesis_account(30, 3, BTreeMap::new(), bytes::Bytes::new()),
        );
        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let fork = store.get_chain_config().fork(h0.timestamp);

        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state.init_tip_if_empty(h0.hash(), fork));

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts: vec![a1, a2, a3],
            hot_account_count: 3,
            slots: vec![(0, s1), (0, s2)],
            hot_slot_count: 2,
        };
        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));

        // Window 1: allow 3 ops (1 setup + account a1 + slot s1), then stop mid-owner!
        let out1 = session.run_window(
            &store,
            &flat_state,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            3,
        );
        assert!(matches!(out1, WarmWindowOutcome::Progressed(_)));
        let view = flat_state.view_at(h0.hash(), fork).unwrap();
        assert!(view.account(a1).is_some());
        assert_eq!(view.storage(a1, s1), Some(U256::from(11)));
        assert_eq!(view.storage(a1, s2), None);
        assert!(view.account(a2).is_none());

        // Window 2: resume with full budget -> must finish s2, a2, a3 and code without skipping!
        let out2 = session.run_window(
            &store,
            &flat_state,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            1_000,
        );
        assert!(matches!(out2, WarmWindowOutcome::Completed(_)));
        let view = flat_state.view_at(h0.hash(), fork).unwrap();
        assert_eq!(view.storage(a1, s2), Some(U256::from(22)));
        assert!(view.account(a2).is_some());
        assert!(view.account(a3).is_some());

        // Verify speculative code warm admitted a1's code without eviction.
        let code_hash = Code::from_bytecode(
            bytes::Bytes::from_static(&[0x60, 0x00, 0x00]),
            &ethrex_crypto::NativeCrypto,
        )
        .hash;
        assert!(store.peek_account_code(code_hash).is_some());

        // Test generation reset on a fresh cache: finish 2 ops, then clear cache via fork change.
        let flat_state2 = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state2.init_tip_if_empty(h0.hash(), fork));
        let keys2 = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts: vec![a1, a2, a3],
            hot_account_count: 3,
            slots: vec![(0, s1)],
            hot_slot_count: 1,
        };
        let mut session2 = WarmStartSession::new(keys2, limits, Instant::now());
        let out_first = session2.run_window(
            &store,
            &flat_state2,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            3,
        );
        assert!(matches!(out_first, WarmWindowOutcome::Progressed(_)));
        // Simulate reorg/fork reset advancing flat_state2.generation().
        let _ = flat_state2.attach(h0.hash(), Fork::Cancun, true, || true);
        let _ = flat_state2.attach(h0.hash(), fork, true, || true);
        let view_after_clear = flat_state2.view_at(h0.hash(), fork).unwrap();
        assert!(view_after_clear.account(a1).is_none());

        // Resuming session2 must detect generation change and re-warm a1 + s1 + a2 + a3!
        let out_gen = session2.run_window(
            &store,
            &flat_state2,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            1_000,
        );
        assert!(matches!(out_gen, WarmWindowOutcome::Completed(_)));
        let view_rewarmed = flat_state2.view_at(h0.hash(), fork).unwrap();
        assert!(view_rewarmed.account(a1).is_some());
        assert_eq!(view_rewarmed.storage(a1, s1), Some(U256::from(11)));
        assert!(view_rewarmed.account(a2).is_some());
        assert!(view_rewarmed.account(a3).is_some());
    }

    #[test]
    fn foreground_coordinator_issues_per_slice_tokens_and_blocks_arming() {
        let coord = ForegroundCoordinator::new();
        let slice1 = coord.try_arm_warm_slice(false).expect("slice 1 armed");
        assert!(!slice1.load(Ordering::Acquire));

        let guard = coord.enter(None);
        assert!(coord.is_active());
        assert!(slice1.load(Ordering::Acquire));
        assert!(coord.try_arm_warm_slice(false).is_none());

        drop(guard);
        assert!(!coord.is_active());
        let slice2 = coord.try_arm_warm_slice(false).expect("slice 2 armed");
        assert!(!slice2.load(Ordering::Acquire));
        // Previous slice's cancel token MUST stay permanently cancelled!
        assert!(slice1.load(Ordering::Acquire));
        assert!(!Arc::ptr_eq(&slice1, &slice2));

        // Disarming leaves the slot empty; idle enter/exit cycles remain safe and a
        // subsequently armed slice is still cancelled on the next foreground enter.
        coord.disarm_slice(&slice2);
        assert!(coord.active_slice_cancel.load_full().is_none());
        let idle_guard = coord.enter(None);
        drop(idle_guard);
        let slice3 = coord.try_arm_warm_slice(false).expect("slice 3 armed");
        assert!(coord.active_slice_cancel.load_full().is_some());
        let guard3 = coord.enter(None);
        assert!(slice3.load(Ordering::Acquire));
        drop(guard3);
    }

    /// Regression test for Round-2 P2 #2: when all selected accounts are hot, transitioning
    /// from `Hot` to `WarmSlotsOfHotAccounts` MUST warm every warm-tier slot instead of
    /// skipping them with `acct_cursor == hot_accounts_len`.
    #[tokio::test]
    async fn warm_slots_of_hot_accounts_are_warmed_when_all_accounts_are_hot() {
        let a1 = Address::from_low_u64_be(0x201);
        let s_hot = H256::from_low_u64_be(1);
        let s_warm = H256::from_low_u64_be(2);

        let mut alloc = BTreeMap::new();
        let mut st = BTreeMap::new();
        st.insert(U256::from(1), U256::from(111));
        st.insert(U256::from(2), U256::from(222));
        alloc.insert(a1, genesis_account(10, 1, st, bytes::Bytes::new()));
        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let fork = store.get_chain_config().fork(h0.timestamp);

        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state.init_tip_if_empty(h0.hash(), fork));

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts: vec![a1],
            hot_account_count: 1,
            slots: vec![(0, s_hot), (0, s_warm)],
            hot_slot_count: 1,
        };
        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = session.run_window(
            &store,
            &flat_state,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            1_000,
        );
        assert!(matches!(outcome, WarmWindowOutcome::Completed(_)));
        let view = flat_state.view_at(h0.hash(), fork).unwrap();
        assert_eq!(view.storage(a1, s_hot), Some(U256::from(111)));
        assert_eq!(
            view.storage(a1, s_warm),
            Some(U256::from(222)),
            "warm-tier slot owned by a hot account must not be skipped"
        );
    }

    /// Regression test for Round-2 P2 #3: interleaving hot-slot owners with standalone hot
    /// accounts and capping slots per owner turn ensures a short first window warms slots from
    /// multiple owners instead of starving behind standalone accounts or one mega-contract.
    #[tokio::test]
    async fn short_window_warms_hot_slots_across_owners_without_starvation() {
        let mut alloc = BTreeMap::new();
        // 20 standalone hot accounts + 2 hot-slot owners (owner A has 20 slots, owner B has 4).
        let mut accounts = Vec::new();
        for i in 1..=20u64 {
            let a = Address::from_low_u64_be(0x300 + i);
            alloc.insert(
                a,
                genesis_account(1, 0, BTreeMap::new(), bytes::Bytes::new()),
            );
            accounts.push(a);
        }
        let owner_a = Address::from_low_u64_be(0x401);
        let mut st_a = BTreeMap::new();
        for s in 1..=20u64 {
            st_a.insert(U256::from(s), U256::from(s * 10));
        }
        alloc.insert(owner_a, genesis_account(1, 1, st_a, bytes::Bytes::new()));
        let owner_a_idx = accounts.len() as u32;
        accounts.push(owner_a);

        let owner_b = Address::from_low_u64_be(0x402);
        let mut st_b = BTreeMap::new();
        for s in 1..=4u64 {
            st_b.insert(U256::from(s), U256::from(s * 100));
        }
        alloc.insert(owner_b, genesis_account(1, 1, st_b, bytes::Bytes::new()));
        let owner_b_idx = accounts.len() as u32;
        accounts.push(owner_b);

        let mut slots = Vec::new();
        for s in 1..=20u64 {
            slots.push((owner_a_idx, H256::from_low_u64_be(s)));
        }
        for s in 1..=4u64 {
            slots.push((owner_b_idx, H256::from_low_u64_be(s)));
        }
        let hot_slot_count = slots.len();

        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let fork = store.get_chain_config().fork(h0.timestamp);
        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state.init_tip_if_empty(h0.hash(), fork));

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts,
            hot_account_count: 20,
            slots,
            hot_slot_count,
        };
        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));
        // Only 16 ops total: owner_a (1 + 8 slots) + standalone_0 (1) + owner_b (1 + 4 slots) = 15 ops!
        let out = session.run_window(
            &store,
            &flat_state,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            16,
        );
        assert!(matches!(out, WarmWindowOutcome::Progressed(_)));
        let view = flat_state.view_at(h0.hash(), fork).unwrap();
        assert_eq!(
            view.storage(owner_a, H256::from_low_u64_be(1)),
            Some(U256::from(10)),
            "owner_a hot slots must warm in the first window"
        );
        assert_eq!(
            view.storage(owner_b, H256::from_low_u64_be(1)),
            Some(U256::from(100)),
            "owner_b hot slots must NOT be starved by owner_a's 20 slots"
        );
    }

    /// Regression test for Round-2 P1 #6: dropping `Arc<Blockchain>` both normally AND after
    /// `begin_warm_start_shutdown()` (without requesting a shutdown checkpoint) MUST exit the
    /// worker thread cleanly with zero deadlock and zero retained `Blockchain`/`Store` references.
    #[tokio::test]
    async fn worker_teardown_never_deadlocks_or_retains_blockchain() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(test_genesis(BTreeMap::new())).await;
        let bc = Arc::new(Blockchain::default_with_store(store).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 1024 * 1024,
                account_bytes: 1024 * 1024,
            },
        ));
        bc.configure_warm_start(dir.path().to_path_buf());
        let handle_terminal = Arc::clone(&bc.warm_start.get().unwrap().terminal);
        let weak_bc = Arc::downgrade(&bc);

        // Initiate shutdown without calling `checkpoint_warm_start_keys_until`, then drop `bc`.
        bc.begin_warm_start_shutdown();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(bc);

        let deadline = Instant::now() + Duration::from_secs(3);
        while (!handle_terminal.load(Ordering::Acquire) || weak_bc.strong_count() > 0)
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            handle_terminal.load(Ordering::Acquire),
            "warm-start worker must exit cleanly without deadlocking"
        );
        assert_eq!(
            weak_bc.strong_count(),
            0,
            "warm-start worker must not retain Blockchain/Store after shutdown"
        );
    }

    /// Batched verified storage-slot refill authenticates owners against the pinned state root
    /// and memoizes interior trie nodes in `VerifiedNodeCache` across batches.
    #[tokio::test]
    async fn batched_verified_refill_populates_accounts_and_slots_and_memoizes_nodes() {
        let a1 = Address::from_low_u64_be(0x555);
        let a2 = Address::from_low_u64_be(0x556);
        let s1 = H256::from_low_u64_be(0x777);
        let s2 = H256::from_low_u64_be(0x778);
        let mut alloc = BTreeMap::new();
        alloc.insert(
            a1,
            genesis_account(
                100,
                1,
                BTreeMap::from([(U256::from(0x777), U256::from(1234))]),
                bytes::Bytes::new(),
            ),
        );
        alloc.insert(
            a2,
            genesis_account(
                200,
                2,
                BTreeMap::from([(U256::from(0x778), U256::from(5678))]),
                bytes::Bytes::new(),
            ),
        );
        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let fork = store.get_chain_config().fork(h0.timestamp);
        let cache = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(cache.init_tip_if_empty(h0.hash(), fork));

        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts: vec![a1, a2],
            hot_account_count: 2,
            slots: vec![(0, s1), (1, s2)],
            hot_slot_count: 2,
        };
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = session.run_window(
            &store,
            &cache,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            10_000,
        );
        match outcome {
            WarmWindowOutcome::Completed(stats) => {
                assert_eq!(stats.accounts_filled, 2);
                assert_eq!(stats.slots_filled, 2);
                assert!(stats.verified_disk_nodes > 0);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert!(session.is_done());
    }

    /// Regression test for Round-2 P2 #4: a slot-only cache reset (`reset_slots_locked`)
    /// advances `slot_generation` without advancing `generation`; resuming `WarmStartSession`
    /// MUST detect the slot reset and re-warm discarded slots.
    #[tokio::test]
    async fn slot_only_cache_reset_triggers_slot_rewarm() {
        let a1 = Address::from_low_u64_be(0x601);
        let a2 = Address::from_low_u64_be(0x602);
        let s1 = H256::from_low_u64_be(1);

        let mut alloc = BTreeMap::new();
        let mut st = BTreeMap::new();
        st.insert(U256::from(1), U256::from(777));
        alloc.insert(a1, genesis_account(10, 1, st, bytes::Bytes::new()));
        alloc.insert(
            a2,
            genesis_account(20, 2, BTreeMap::new(), bytes::Bytes::new()),
        );
        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let fork = store.get_chain_config().fork(h0.timestamp);
        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state.init_tip_if_empty(h0.hash(), fork));

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts: vec![a1, a2],
            hot_account_count: 2,
            slots: vec![(0, s1)],
            hot_slot_count: 1,
        };
        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));
        // Window 1 warms a1 + s1 (1 setup + 2 key ops = 3 ops), stopping before a2.
        let out1 = session.run_window(
            &store,
            &flat_state,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            3,
        );
        assert!(matches!(out1, WarmWindowOutcome::Progressed(_)));
        let view1 = flat_state.view_at(h0.hash(), fork).unwrap();
        assert_eq!(view1.storage(a1, s1), Some(U256::from(777)));
        drop(view1);

        // Slot-only reset discards s1 while keeping a1 and flat_state.generation() unchanged.
        let gen_before = flat_state.generation();
        flat_state.force_reset_slots_for_test();
        assert_eq!(flat_state.generation(), gen_before);
        let view_after_reset = flat_state.view_at(h0.hash(), fork).unwrap();
        assert!(view_after_reset.account(a1).is_some());
        assert_eq!(view_after_reset.storage(a1, s1), None);
        drop(view_after_reset);

        // Window 2 must detect slot_generation change and re-warm s1 AND finish a2!
        let out2 = session.run_window(
            &store,
            &flat_state,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            1_000,
        );
        assert!(matches!(out2, WarmWindowOutcome::Completed(_)));
        let view2 = flat_state.view_at(h0.hash(), fork).unwrap();
        assert_eq!(view2.storage(a1, s1), Some(U256::from(777)));
        assert!(view2.account(a2).is_some());
    }

    /// Regression test for Round-2 P2 #10 & #12 and Round-4 P2 #6: an expired deadline,
    /// mid-write abort flag, or cancelled [`ShutdownCommitState`] aborts cleanly before
    /// `renameat`, preserving any existing checkpoint and leaving zero temp files behind.
    #[cfg(unix)]
    #[test]
    fn write_checkpoint_aborts_before_rename_and_cleans_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let genesis = H256::repeat_byte(0x44);
        let keys_old = WarmStartKeys {
            chain_id: 1,
            genesis_hash: genesis,
            accounts: vec![Address::from_low_u64_be(1)],
            hot_account_count: 1,
            slots: vec![],
            hot_slot_count: 0,
        };
        let keys_new = WarmStartKeys {
            chain_id: 1,
            genesis_hash: genesis,
            accounts: vec![Address::from_low_u64_be(2)],
            hot_account_count: 1,
            slots: vec![],
            hot_slot_count: 0,
        };
        write_checkpoint_to_datadir(dir.path(), WARM_START_KEYS_FILENAME, &keys_old).unwrap();

        let err = write_checkpoint_to_datadir_with_cancel(
            dir.path(),
            WARM_START_KEYS_FILENAME,
            &keys_new,
            Some(Instant::now() - Duration::from_millis(1)),
            &|| false,
        )
        .unwrap_err();
        assert!(err.contains("aborted"), "unexpected err: {err}");

        // Verify mid-write cancellation aborts cleanly without replacing the existing file or
        // leaving behind any temporary file.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let err_mid = write_checkpoint_to_datadir_with_cancel(
            dir.path(),
            WARM_START_KEYS_FILENAME,
            &keys_new,
            None,
            &|| calls.fetch_add(1, Ordering::Relaxed) >= 4,
        )
        .unwrap_err();
        assert!(
            err_mid.contains("aborted"),
            "unexpected mid-write abort err: {err_mid}"
        );

        // Verify `ShutdownCommitState` mutual exclusion: once `try_cancel()` wins, `try_begin_commit()`
        // returns `false` and `write_checkpoint_to_dir_fd` aborts without touching the existing file.
        let dir_fd = open_datadir_fd(dir.path()).unwrap().unwrap();
        let state_cancelled = ShutdownCommitState::new();
        assert!(state_cancelled.try_cancel());
        assert!(!state_cancelled.try_begin_commit());
        let err_state = write_checkpoint_to_dir_fd(
            &dir_fd,
            dir.path(),
            WARM_START_KEYS_FILENAME,
            &keys_new,
            None,
            &|| false,
            Some(&state_cancelled),
        )
        .unwrap_err();
        assert!(err_state.contains("aborted"), "unexpected err: {err_state}");

        // Conversely, once `try_begin_commit()` wins, `try_cancel()` returns `false`.
        let state_committed = ShutdownCommitState::new();
        assert!(state_committed.try_begin_commit());
        assert!(!state_committed.try_cancel());

        let loaded = load_checkpoint_from_datadir(dir.path(), WARM_START_KEYS_FILENAME, 1, genesis)
            .unwrap()
            .unwrap();
        assert_eq!(loaded, keys_old);

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec![WARM_START_KEYS_FILENAME.to_string()]);
    }

    /// Regression test for Round-3 P2 #6 & #7: `CheckpointPublisher` validates any existing
    /// checkpoint with full CRC32+schema on the same directory fd, repairs corrupt files cleanly,
    /// and still refuses to replace a valid larger checkpoint with a severely shrunk sample.
    #[cfg(unix)]
    #[test]
    fn publisher_repairs_corrupt_checkpoint_and_protects_fuller_valid_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let dir_fd = open_datadir_fd(dir.path()).unwrap().unwrap();
        let genesis = H256::repeat_byte(0x55);
        // Write a corrupt checkpoint with a valid-looking header but bad CRC/truncated body.
        std::fs::write(
            dir.path().join(WARM_START_KEYS_FILENAME),
            b"ERXWSKEYcorrupted-payload-bytes",
        )
        .unwrap();

        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 4 * 1024 * 1024,
                account_bytes: 4 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state.init_tip_if_empty(genesis, Fork::Cancun));
        let view = flat_state.view_at(genesis, Fork::Cancun).unwrap();
        for i in 1..=10u64 {
            view.fill_account(
                Address::from_low_u64_be(i),
                ethrex_common::types::AccountState {
                    balance: U256::from(i),
                    nonce: 1,
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                },
            );
        }
        drop(view);

        let mut publisher =
            CheckpointPublisher::new(dir.path().to_path_buf(), 1, genesis, 0, Instant::now());
        let sample = publisher
            .sample_for_publish(&flat_state, &|| false, None)
            .expect("sample must succeed");
        assert!(
            publisher.write_sampled(&dir_fd, sample, &|| false, None, None, false),
            "corrupt existing checkpoint must be replaced and repaired"
        );
        let repaired =
            load_checkpoint_from_datadir(dir.path(), WARM_START_KEYS_FILENAME, 1, genesis)
                .unwrap()
                .unwrap();
        assert_eq!(repaired.accounts.len(), 10);

        // Now write a valid 100-account checkpoint on disk and verify a 10-account sample does
        // NOT overwrite it.
        let big_keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: genesis,
            accounts: (1..=100u64).map(Address::from_low_u64_be).collect(),
            hot_account_count: 50,
            slots: vec![],
            hot_slot_count: 0,
        };
        write_checkpoint_to_datadir(dir.path(), WARM_START_KEYS_FILENAME, &big_keys).unwrap();
        let small_sample = publisher
            .sample_for_publish(&flat_state, &|| false, None)
            .expect("small sample must succeed");
        assert!(
            !publisher.write_sampled(&dir_fd, small_sample, &|| false, None, None, false),
            "severely shrunk sample must not overwrite a valid larger checkpoint"
        );
        let preserved =
            load_checkpoint_from_datadir(dir.path(), WARM_START_KEYS_FILENAME, 1, genesis)
                .unwrap()
                .unwrap();
        assert_eq!(preserved.accounts.len(), 100);
    }

    /// Regression test for Round-3 P2 #2: hot-slot owners overflowing `MAX_SLOTS_PER_OWNER_TURN`
    /// are interleaved during `RefillPhase::Hot` rather than waiting behind all standalone hot
    /// accounts.
    #[tokio::test]
    async fn hot_overflow_slots_interleave_before_all_standalone_hot_accounts() {
        let mut alloc = BTreeMap::new();
        let owner = Address::from_low_u64_be(0x700);
        let mut st = BTreeMap::new();
        for s in 1..=20u64 {
            st.insert(U256::from(s), U256::from(s * 10));
        }
        alloc.insert(owner, genesis_account(1, 1, st, bytes::Bytes::new()));
        let mut accounts = vec![owner];
        for i in 1..=40u64 {
            let a = Address::from_low_u64_be(0x700 + i);
            alloc.insert(
                a,
                genesis_account(1, 0, BTreeMap::new(), bytes::Bytes::new()),
            );
            accounts.push(a);
        }
        let slots: Vec<(u32, H256)> = (1..=20u64).map(|s| (0, H256::from_low_u64_be(s))).collect();
        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let fork = store.get_chain_config().fork(h0.timestamp);
        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state.init_tip_if_empty(h0.hash(), fork));

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts: accounts.clone(),
            hot_account_count: accounts.len(),
            slots,
            hot_slot_count: 20,
        };
        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));
        // 1 (owner) + 8 (turn 1) + 16 (standalone) + 8 (turn 2) = 33 ops < 41 total accounts.
        let out = session.run_window(
            &store,
            &flat_state,
            &h0,
            &cancel,
            &|| false,
            Instant::now() + Duration::from_secs(5),
            35,
        );
        assert!(matches!(out, WarmWindowOutcome::Progressed(_)));
        let view = flat_state.view_at(h0.hash(), fork).unwrap();
        assert_eq!(
            view.storage(owner, H256::from_low_u64_be(9)),
            Some(U256::from(90)),
            "owner's 2nd turn of hot slots must interleave before trailing standalone accounts"
        );
        assert!(
            view.account(accounts[39]).is_none(),
            "trailing standalone accounts should still be pending"
        );
    }

    /// Regression test for Round-4 P2 #1: repeated short slices (`max_window_ops = 10` per
    /// slice) preserve `accounts_in_microbatch` across windows so overflow hot slots still
    /// interleave before trailing standalone accounts.
    #[tokio::test]
    async fn short_slices_persist_microbatch_progress_and_interleave_overflow_slots() {
        let mut alloc = BTreeMap::new();
        let owner = Address::from_low_u64_be(0x800);
        let mut st = BTreeMap::new();
        for s in 1..=20u64 {
            st.insert(U256::from(s), U256::from(s * 10));
        }
        alloc.insert(owner, genesis_account(1, 1, st, bytes::Bytes::new()));
        let mut accounts = vec![owner];
        for i in 1..=40u64 {
            let a = Address::from_low_u64_be(0x800 + i);
            alloc.insert(
                a,
                genesis_account(1, 0, BTreeMap::new(), bytes::Bytes::new()),
            );
            accounts.push(a);
        }
        let slots: Vec<(u32, H256)> = (1..=20u64).map(|s| (0, H256::from_low_u64_be(s))).collect();
        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let fork = store.get_chain_config().fork(h0.timestamp);
        let flat_state = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 16 * 1024 * 1024,
                account_bytes: 16 * 1024 * 1024,
            },
            false,
        ));
        assert!(flat_state.init_tip_if_empty(h0.hash(), fork));

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: h0.hash(),
            accounts: accounts.clone(),
            hot_account_count: accounts.len(),
            slots,
            hot_slot_count: 20,
        };
        let limits = WarmStartLimits::for_host(None, 8, 10_000, 10_000);
        let mut session = WarmStartSession::new(keys, limits, Instant::now());
        let cancel = Arc::new(AtomicBool::new(false));
        // Run 4 tiny slices of 9 ops each (36 ops total) — each slice individually < 16 accounts!
        for _ in 0..4 {
            let out = session.run_window(
                &store,
                &flat_state,
                &h0,
                &cancel,
                &|| false,
                Instant::now() + Duration::from_secs(5),
                9,
            );
            assert!(matches!(out, WarmWindowOutcome::Progressed(_)));
        }
        let view = flat_state.view_at(h0.hash(), fork).unwrap();
        assert_eq!(
            view.storage(owner, H256::from_low_u64_be(9)),
            Some(U256::from(90)),
            "persistent microbatch counter must interleave overflow hot slots across short slices"
        );
        assert!(
            view.account(accounts[39]).is_none(),
            "trailing standalone accounts should still be pending"
        );
    }

    /// Regression test for Round-3 P1 #2: when an earlier buffered layer writes `slot_old = 555`
    /// and a later layer in the SAME journal-free multi-layer disk flush wipes `addr` and writes
    /// `slot_new = 999`, `commit_to_disk` MUST NOT persist `slot_old = 555` to `STORAGE_FLATKEYVALUE`.
    #[tokio::test]
    async fn journal_free_multi_layer_flush_with_wipe_never_persists_pre_wipe_slot() {
        let addr = Address::from_low_u64_be(0xBEEF);
        let slot_old = H256::from_low_u64_be(1);
        let slot_new = H256::from_low_u64_be(2);

        let mut alloc = BTreeMap::new();
        alloc.insert(
            addr,
            genesis_account(100, 1, BTreeMap::new(), bytes::Bytes::new()),
        );
        let store = test_store(test_genesis(alloc)).await;
        let h0 = store.get_block_header(0).unwrap().unwrap();
        let h0_hash = h0.hash();

        store.generate_flatkeyvalue().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !store.flat_key_values_complete() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(store.flat_key_values_complete());
        assert!(store.storage_flat_reads_wipe_safe());

        // Block 1: write `slot_old = 555`, keep buffered in TrieLayerCache (`commit_depth: Some(5)`).
        let mut st1 = ethrex_common::seeded_hash::SeededHashMap::default();
        st1.insert(slot_old, U256::from(555));
        let u1 = vec![AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                balance: U256::from(100),
                nonce: 2,
                code_hash: *EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: st1,
            removed_storage: false,
        }];
        let batch1 = store
            .apply_account_updates_batch(h0_hash, &u1)
            .unwrap()
            .unwrap();
        let b1 = Block::new(
            BlockHeader {
                parent_hash: h0_hash,
                number: 1,
                state_root: batch1.state_trie_hash,
                timestamp: h0.timestamp + 12,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let h1 = b1.header.clone();
        let b1_hash = b1.hash();
        store
            .store_block_updates(ethrex_storage::UpdateBatch {
                account_updates: batch1.state_updates,
                storage_updates: batch1.storage_updates,
                wiped_storages: batch1.wiped_storages,
                receipts: vec![(b1_hash, vec![])],
                blocks: vec![b1],
                code_updates: batch1.code_updates,
                commit_depth: Some(5),
                wait_for_flush: true,
            })
            .unwrap();

        // Block 2: wipe `addr` and recreate with `slot_new = 999`, flushing BOTH Block 1 and
        // Block 2 together with `commit_depth: Some(0)` (journal-free multi-layer batch commit!).
        let mut st2 = ethrex_common::seeded_hash::SeededHashMap::default();
        st2.insert(slot_new, U256::from(999));
        let u2 = vec![AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                balance: U256::from(200),
                nonce: 3,
                code_hash: *EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: st2,
            removed_storage: true,
        }];
        let batch2 = store
            .apply_account_updates_batch(b1_hash, &u2)
            .unwrap()
            .unwrap();
        let b2 = Block::new(
            BlockHeader {
                parent_hash: b1_hash,
                number: 2,
                state_root: batch2.state_trie_hash,
                timestamp: h1.timestamp + 12,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let h2 = b2.header.clone();
        let b2_hash = b2.hash();
        store
            .store_block_updates(ethrex_storage::UpdateBatch {
                account_updates: batch2.state_updates,
                storage_updates: batch2.storage_updates,
                wiped_storages: batch2.wiped_storages,
                receipts: vec![(b2_hash, vec![])],
                blocks: vec![b2],
                code_updates: batch2.code_updates,
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .unwrap();
        store
            .forkchoice_update(vec![(1, b1_hash), (2, b2_hash)], 2, b2_hash, None, None)
            .await
            .unwrap();

        // Flush Block 2 to disk too via Block 3 so Block 1 & Block 2 are both committed on disk.
        let b3 = Block::new(
            BlockHeader {
                parent_hash: b2_hash,
                number: 3,
                state_root: h2.state_root,
                timestamp: h2.timestamp + 12,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let h3 = b3.header.clone();
        let b3_hash = b3.hash();
        store
            .store_block_updates(ethrex_storage::UpdateBatch {
                account_updates: vec![],
                storage_updates: vec![],
                wiped_storages: vec![],
                receipts: vec![(b3_hash, vec![])],
                blocks: vec![b3],
                code_updates: vec![],
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .unwrap();
        store
            .forkchoice_update(vec![(3, b3_hash)], 3, b3_hash, None, None)
            .await
            .unwrap();

        let hashed_addr = keccak(addr);
        let sv = store.state_view_no_cache(h3.state_root).unwrap().unwrap();
        let acct = sv.account_state_no_cache(addr).unwrap().unwrap();
        assert_eq!(
            sv.storage_at_with_root(addr, hashed_addr, acct.storage_root, slot_old)
                .unwrap(),
            None,
            "pre-wipe slot written in earlier layer of the same batch must be deleted"
        );
        assert_eq!(
            sv.storage_at_with_root(addr, hashed_addr, acct.storage_root, slot_new)
                .unwrap(),
            Some(U256::from(999))
        );
    }

    #[test]
    fn sigma_phase_c_remaining_window_allows_publish_and_try_new_cancels() {
        let sigma = WarmStartLimits::for_host(Some(32 * 1024 * 1024 * 1024), 6, 100_000, 100_000);
        assert!(sigma.max_slot_wall_ms <= SLOT_DURATION_MS - sigma.slot_guard_ms);
        let head_ts = 1_700_000_000u64;
        // 3s into a 12s slot: 9s left, 2s SIGMA guard => 7s remaining before guard (>= 3s).
        let rem = compute_slot_phase_remaining_before_guard(head_ts * 1000 + 3_000, head_ts, sigma);
        assert_eq!(rem, Some(Duration::from_millis(7_000)));
        // 10.5s into a 12s slot: inside the 2s SIGMA guard => None.
        assert_eq!(
            compute_slot_phase_remaining_before_guard(head_ts * 1000 + 10_500, head_ts, sigma),
            None
        );

        let keys = WarmStartKeys {
            chain_id: 1,
            genesis_hash: H256::zero(),
            accounts: (0..512).map(|i| Address::from_low_u64_be(i + 1)).collect(),
            hot_account_count: 256,
            slots: (0..512)
                .map(|i| (i as u32, H256::from_low_u64_be(i as u64 + 1)))
                .collect(),
            hot_slot_count: 256,
        };
        assert!(WarmStartSession::try_new(keys, sigma, Instant::now(), &|| true).is_none());
    }

    #[tokio::test]
    async fn sst_warm_state_and_reorg_sync_cancellation_contracts() {
        let mut alloc = BTreeMap::new();
        let addr1 = Address::from_low_u64_be(0x7001);
        let addr2 = Address::from_low_u64_be(0x7002);
        alloc.insert(
            addr1,
            genesis_account(
                100,
                1,
                BTreeMap::from([(U256::from(1), U256::from(42))]),
                bytes::Bytes::new(),
            ),
        );
        alloc.insert(
            addr2,
            genesis_account(
                200,
                2,
                BTreeMap::from([(U256::from(2), U256::from(84))]),
                bytes::Bytes::new(),
            ),
        );
        let store = test_store(test_genesis(alloc)).await;
        let bc = Arc::new(Blockchain::default_with_store(store.clone()));

        // `SstWarmState` finishes immediately on backends without a read cache (InMemory) and
        // honors immediate cancellation before probing.
        let limits = WarmStartLimits::for_host(Some(32 * 1024 * 1024 * 1024), 6, 100_000, 100_000);
        let mut sst = SstWarmState::new(limits);
        assert!(!sst.is_done());
        assert_eq!(
            sst.step_batches(&store, &|| true, 2, 16),
            SstStepOutcome::Cancelled {
                probes_sent: 0,
                probes_hits: 0,
            }
        );
        assert!(!sst.is_done());
        assert_eq!(
            sst.step_batches(&store, &|| false, 2, 16),
            SstStepOutcome::Done {
                probes_sent: 0,
                probes_hits: 0,
            }
        );
        assert!(sst.is_done());

        // `enter_reorg()` and `set_state_sync_needs_trie_nodes(true)` must immediately cancel an
        // armed warm-start slice AND prevent re-arming while active.
        let tok1 = bc.try_arm_warm_slice().expect("slice must arm when idle");
        assert!(!tok1.load(Ordering::Acquire));
        let reorg_guard = bc.enter_reorg().expect("enter_reorg");
        assert!(
            tok1.load(Ordering::Acquire),
            "enter_reorg must cancel active warm-start slice"
        );
        assert!(
            bc.try_arm_warm_slice().is_none(),
            "cannot arm warm-start slice while reorg is active"
        );
        drop(reorg_guard);

        let tok2 = bc.try_arm_warm_slice().expect("slice arms after reorg");
        bc.set_state_sync_needs_trie_nodes(true);
        assert!(
            tok2.load(Ordering::Acquire),
            "state sync flag must cancel active warm-start slice"
        );
        assert!(bc.try_arm_warm_slice().is_none());
        bc.set_state_sync_needs_trie_nodes(false);
        assert!(bc.try_arm_warm_slice().is_some());

        // `drain_warm_start_db_reads` must report true when idle.
        assert!(
            bc.drain_warm_start_db_reads(Duration::from_millis(50))
                .await
        );
    }

    #[test]
    fn merge_future_backoff_discards_expired_deadlines() {
        let now = Instant::now();
        let expired = now - Duration::from_secs(5);
        let next = now + Duration::from_secs(10);
        let earlier_future = now + Duration::from_secs(3);

        let mut backoff = Some(expired);
        merge_future_backoff(&mut backoff, now, next);
        assert_eq!(backoff, Some(next));

        let mut backoff2 = Some(earlier_future);
        merge_future_backoff(&mut backoff2, now, next);
        assert_eq!(backoff2, Some(earlier_future));
    }

    #[test]
    fn periodic_checkpoint_slot_exclusion_and_multi_slot_hot_pages_completion() {
        // Symmetric same-slot exclusion across iterations (flat->hot and hot->flat).
        let mut last_slot: Option<u64> = None;
        assert!(periodic_checkpoint_slot_allowed(last_slot, 42));
        last_slot = Some(42);
        assert!(!periodic_checkpoint_slot_allowed(last_slot, 42));
        assert!(periodic_checkpoint_slot_allowed(last_slot, 43));

        // Multi-slot rehydration across SIGMA (65,536/slot) and UTILITY (131,072/slot) completes
        // cleanly at exact boundaries AND multi-slot sizes without stalling on cached prefixes.
        for (slot_cap, max_warm_bytes, hint_counts) in [
            (
                SIGMA_MAX_SLOT_OPS,
                SIGMA_MAX_HOT_PAGE_WARM_BYTES,
                &[65_408usize, 65_536, 65_664, 262_144, 600_000][..],
            ),
            (
                FAST_MAX_SLOT_OPS,
                FAST_MAX_HOT_PAGE_WARM_BYTES,
                &[130_944usize, 131_072, 131_200, 524_288][..],
            ),
        ] {
            for &total_hints in hint_counts {
                let mut total_admitted = 0usize;
                let mut outcome = HotPagesSliceCompletion::InProgress;
                for _slot in 0..32 {
                    let rem_pages = (max_warm_bytes / 4096).saturating_sub(total_admitted);
                    let req_pages = rem_pages.min(slot_cap);
                    let remaining_uncached = total_hints.saturating_sub(total_admitted);
                    let admitted = remaining_uncached.min(req_pages);
                    // Matches `ethrexdb::Database::warm_cache_from_hints_with_yield`:
                    // `stopped_early == true` iff more uncached entries remain past `req_pages`.
                    let stopped_early = remaining_uncached > admitted;
                    total_admitted += admitted;
                    outcome = classify_hot_pages_slice_outcome(
                        stopped_early,
                        total_admitted,
                        max_warm_bytes,
                    );
                    if outcome != HotPagesSliceCompletion::InProgress {
                        break;
                    }
                }
                if total_hints * 4096 <= max_warm_bytes {
                    assert_eq!(
                        outcome,
                        HotPagesSliceCompletion::StreamComplete,
                        "hint_count={total_hints} slot_cap={slot_cap} must complete stream cleanly"
                    );
                    assert_eq!(total_admitted, total_hints);
                } else {
                    assert_eq!(
                        outcome,
                        HotPagesSliceCompletion::BudgetReached,
                        "hint_count={total_hints} slot_cap={slot_cap} must complete at warm budget"
                    );
                    assert_eq!(total_admitted * 4096, max_warm_bytes);
                }
            }
        }
    }

    #[cfg(feature = "ethrexdb")]
    #[test]
    fn hot_pages_scheduler_waits_for_rehydration_blocks_cadence_cancel_and_backoff() {
        let t0 = Instant::now();
        let mut sched = HotPagesCheckpointScheduler::new(1_000, t0);

        // Must never run while startup hot-page rehydration has not completed cleanly
        // (including TTL expiry, failure, panic, or zero-progress abandonment).
        assert_eq!(sched.next_due_at(1_500, false), None);
        assert!(!sched.is_due(t0 + Duration::from_secs(3_600), 1_500, false));

        // Must wait for INITIAL_CHECKPOINT_MIN_BLOCKS (32) after startup.
        assert_eq!(
            sched.next_due_at(1_000 + INITIAL_CHECKPOINT_MIN_BLOCKS - 1, true),
            None
        );

        // Eligible once rehydration completed cleanly AND >= 32 blocks AND >= 15 min elapsed.
        let head = 1_000 + INITIAL_CHECKPOINT_MIN_BLOCKS;
        assert_eq!(
            sched.next_due_at(head, true),
            Some(t0 + HOT_PAGES_INITIAL_DELAY)
        );
        assert!(!sched.is_due(
            t0 + HOT_PAGES_INITIAL_DELAY - Duration::from_secs(1),
            head,
            true
        ));
        assert!(sched.is_due(t0 + HOT_PAGES_INITIAL_DELAY, head, true));

        // Cooperative cancellation retries after HOT_PAGES_CANCEL_RETRY_DELAY (60s)
        // WITHOUT escalating error backoff.
        let t_cancel = t0 + HOT_PAGES_INITIAL_DELAY;
        sched.record_cancelled(t_cancel);
        assert_eq!(sched.consecutive_failures, 0);
        assert_eq!(
            sched.next_due_at(head, true),
            Some(t_cancel + HOT_PAGES_CANCEL_RETRY_DELAY)
        );
        assert!(!sched.is_due(
            t_cancel + HOT_PAGES_CANCEL_RETRY_DELAY - Duration::from_secs(1),
            head,
            true
        ));
        assert!(sched.is_due(t_cancel + HOT_PAGES_CANCEL_RETRY_DELAY, head, true));

        // Successful save resets failure counter and schedules next save +15 min later.
        let t_save = t_cancel + HOT_PAGES_CANCEL_RETRY_DELAY;
        sched.record_saved(t_save, 4_096);
        assert_eq!(
            sched.next_due_at(head, true),
            Some(t_save + HOT_PAGES_CHECKPOINT_INTERVAL)
        );

        // Failure triggers exponential backoff (120s -> 240s -> 480s -> capped at 900s).
        let t_err1 = t_save + HOT_PAGES_CHECKPOINT_INTERVAL;
        sched.record_failure(t_err1, "io err 1");
        assert_eq!(
            sched.next_due_at(head, true),
            Some(t_err1 + HOT_PAGES_ERROR_BACKOFF_BASE)
        );
        let t_err2 = t_err1 + HOT_PAGES_ERROR_BACKOFF_BASE;
        sched.record_failure(t_err2, "io err 2");
        assert_eq!(
            sched.next_due_at(head, true),
            Some(t_err2 + HOT_PAGES_ERROR_BACKOFF_BASE * 2)
        );

        // Cancellation after a prior failure retries in 60s rather than inheriting failure backoff.
        let t_cancel_after_err = t_err2 + HOT_PAGES_ERROR_BACKOFF_BASE * 2;
        sched.record_cancelled(t_cancel_after_err);
        assert_eq!(sched.consecutive_failures, 2);
        assert_eq!(
            sched.next_due_at(head, true),
            Some(t_cancel_after_err + HOT_PAGES_CANCEL_RETRY_DELAY)
        );

        // Zero-page save does not spin: advances by full interval without error escalation.
        let t_zero = t_cancel_after_err + HOT_PAGES_CANCEL_RETRY_DELAY;
        sched.record_saved(t_zero, 0);
        assert_eq!(sched.consecutive_failures, 0);
        assert_eq!(
            sched.next_due_at(head, true),
            Some(t_zero + HOT_PAGES_CHECKPOINT_INTERVAL)
        );

        // Unsupported backend permanently disables periodic hot-page checkpointing.
        sched.mark_unsupported();
        assert_eq!(sched.next_due_at(head + 1_000, true), None);
    }

    #[tokio::test]
    async fn in_memory_store_save_hot_pages_cancellable_reports_unsupported() {
        let store = test_store(test_genesis(BTreeMap::new())).await;
        let cancel = AtomicBool::new(false);
        assert_eq!(
            store
                .save_hot_pages_cancellable(&cancel, &mut || true)
                .expect("save_hot_pages_cancellable"),
            ethrex_storage::SaveHotPagesOutcome::Unsupported
        );
    }

    #[test]
    fn hot_pages_slice_deadline_avoids_snapshot_quantum_thrashing_and_preempts_on_foreground() {
        let now = Instant::now();
        let safe_window = Duration::from_millis(8_000);
        let rem_wall = Duration::from_millis(6_000);
        let ttl = now + Duration::from_secs(300);

        // Must NOT artificially truncate hot-page rehydration to `MAX_SNAPSHOT_QUANTUM` (500 ms),
        // while staying strictly bounded by `min(safe_window, rem_wall, startup_expires_at)`.
        let d1 = compute_hot_pages_slice_deadline(now, safe_window, rem_wall, ttl);
        assert_eq!(d1, now + rem_wall);
        assert!(d1.saturating_duration_since(now) > MAX_SNAPSHOT_QUANTUM);

        let d2 = compute_hot_pages_slice_deadline(now, Duration::from_millis(2_500), rem_wall, ttl);
        assert_eq!(d2, now + Duration::from_millis(2_500));

        let short_ttl = now + Duration::from_millis(1_200);
        let d3 = compute_hot_pages_slice_deadline(now, safe_window, rem_wall, short_ttl);
        assert_eq!(d3, short_ttl);

        // Foreground activity (`enter()`) immediately latches the armed slice cancel token even
        // when `hot_pages_deadline` is several seconds in the future.
        let coord = ForegroundCoordinator::new();
        let cancel = coord.try_arm_warm_slice(false).expect("slice armed");
        assert!(!cancel.load(Ordering::Acquire));
        let fg = coord.enter(None);
        assert!(cancel.load(Ordering::Acquire));
        assert!(coord.is_active());
        drop(fg);
        // Latched per-slice cancel token stays permanently `true` after foreground finishes.
        assert!(cancel.load(Ordering::Acquire));
    }
}
