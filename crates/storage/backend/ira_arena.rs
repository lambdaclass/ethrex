#![forbid(unsafe_code)]

//! Ira Shared Physical Read Arena for EthrexDB Format v2/v6.
//!
//! Provides a bounded, snapshot-pinned, cooperatively cancellable block-local read arena
//! backed directly by `EthrexStateView::prepare_reads` and
//! `ReadSnapshot::multi_get_mixed_direct_with_stats`.
//!
//! Consensus invariants:
//! - Strictly bound to one pinned parent `ReadSnapshot` (`parent_state_root` + snapshot generation).
//! - All values come exclusively from `EthrexDB` snapshot reads (resolving active MVCC overlays,
//!   owner `storage_generation` / `SELFDESTRUCT` wipe isolation, `.lidx` birth-generation validation,
//!   and authenticated absence `Some(None)`).
//! - Unplanned keys, over-budget keys, and cancelled waves fall back conservatively to the pinned
//!   `ReadSnapshot`; cancellation NEVER fabricates `None` (authenticated absence).
//! - Publication and cancellation are serialized through a shared lifecycle mutex so no prepared
//!   view, dynamic entry, or bytecode can be installed after `cancel_and_release()`.
//! - Aggregate logical keys, approximate retained bytes, and bytecode entries obey hard atomic
//!   arena-wide ceilings across primary, dynamic, and code tables.
//! - RAII pin guards guarantee `active_prepared == 0` on cancel/drop and `active_snapshots == 0` on drop.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use bytes::Bytes;
use ethrex_common::U256 as CommonU256;
use ethrex_common::types::AccountState as CommonAccountState;
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrexdb::{
    AccountHash, AccountState as DbAccountState, CodeSlab, EthrexStateView, H256 as DbH256,
    ReadSnapshot, SlotHash, keccak256,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::error::StoreError;

/// Default maximum distinct keys (accounts + slots) retained across the entire arena (primary + dynamic).
pub const DEFAULT_IRA_MAX_KEYS: usize = 16_384;
/// Default maximum approximate retained heap byte budget per block read arena (8 MiB).
/// Accounts for logical entry payloads plus map-bucket overhead; per-backend-call batch sizes are
/// bounded separately by `batch_chunk`.
pub const DEFAULT_IRA_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Default maximum bytecodes retained in one block's read arena.
pub const DEFAULT_IRA_MAX_CODES: usize = 512;
/// Cooperative cancellation chunk size (combined accounts + slots) for `multi_get_mixed_direct_with_stats`.
/// Kept at 256 keys to match `io_uring` `read_pages_streaming` depth while publishing chunks
/// progressively so colliding readers wake early without head-of-line delay.
pub const DEFAULT_IRA_BATCH_CHUNK: usize = 256;
/// Default bounded wait for a reader colliding with an in-flight Ira fetch wave.
/// Short enough to cap worst-case wait latency (~250 µs approximate bound under
/// `Condvar::wait_timeout` semantics) while coalescing finishing 256-key `io_uring` chunks.
pub const DEFAULT_IRA_INFLIGHT_WAIT_TIMEOUT: Duration = Duration::from_micros(250);

const DYNAMIC_SHARDS: usize = 32;
const APPROX_ACCOUNT_ENTRY_BYTES: usize = 160;
const APPROX_SLOT_ENTRY_BYTES: usize = 112;
const APPROX_CODE_ENTRY_OVERHEAD: usize = 64;

/// Parses the `ETHREX_IRA_ARENA` kill-switch value.
/// Returns `false` for `"0"`, `"false"`, `"FALSE"`, `"off"`, `"OFF"` (trimmed); `true` otherwise.
#[inline]
pub fn parse_ira_arena_enabled_value(val: Option<&str>) -> bool {
    val.is_none_or(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
}

/// Process-wide typed default for the Ira Shared Read Arena (`0 = unset`, `1 = false`, `2 = true`).
/// Populated from `ethrex.toml` `[storage.ethrexdb].ira_arena` at startup; explicit
/// `ETHREX_IRA_ARENA` environment variables always take precedence.
static IRA_ARENA_CONFIG_DEFAULT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Sets the process-wide default for the Ira Shared Read Arena from typed configuration
/// (`ethrex.toml`). An explicit `ETHREX_IRA_ARENA` environment variable still takes precedence.
pub fn set_ira_arena_default(enabled: bool) {
    IRA_ARENA_CONFIG_DEFAULT.store(if enabled { 2 } else { 1 }, Ordering::Relaxed);
}

/// Resolves whether the Ira Shared Read Arena is enabled given an optional env override and
/// optional typed config default (env > config > true).
#[inline]
pub fn resolve_ira_arena_enabled(env_val: Option<&str>, config_default: Option<bool>) -> bool {
    if env_val.is_some() {
        return parse_ira_arena_enabled_value(env_val);
    }
    config_default.unwrap_or(true)
}

/// Returns whether the Ira Shared Read Arena is enabled at runtime (`ETHREX_IRA_ARENA`, then
/// `ethrex.toml` `[storage.ethrexdb].ira_arena`, default `true`).
/// Set `ETHREX_IRA_ARENA=0` (or `false` / `off`) to disable the Ira arena completely.
#[inline]
pub fn ira_arena_enabled() -> bool {
    static ENV_OVERRIDE: OnceLock<Option<bool>> = OnceLock::new();
    if let Some(env_enabled) = *ENV_OVERRIDE.get_or_init(|| {
        std::env::var("ETHREX_IRA_ARENA")
            .ok()
            .map(|v| parse_ira_arena_enabled_value(Some(v.as_str())))
    }) {
        return env_enabled;
    }
    match IRA_ARENA_CONFIG_DEFAULT.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => true,
    }
}

/// Returns whether per-block Ira Read Arena telemetry logging is enabled (`ETHREX_IRA_TELEMETRY=1`).
#[inline]
pub fn ira_telemetry_enabled() -> bool {
    static TELEM: OnceLock<bool> = OnceLock::new();
    *TELEM.get_or_init(|| {
        std::env::var("ETHREX_IRA_TELEMETRY")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
    })
}

/// Hard resource ceilings for a single block's [`IraReadArena`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IraArenaConfig {
    /// Hard aggregate cap on retained account + slot entries across primary + dynamic tables.
    pub max_keys: usize,
    /// Hard aggregate cap on approximate retained bytes across primary + dynamic + code tables.
    pub max_bytes: usize,
    /// Hard cap on retained bytecode entries.
    pub max_codes: usize,
    /// Max combined (accounts + slots) keys per `multi_get_mixed_direct_with_stats` call.
    pub batch_chunk: usize,
    /// Bounded timeout for single-flight coalescing on an in-flight fetch wave.
    /// Set to `Duration::ZERO` to disable single-flight waiting.
    pub inflight_wait_timeout: Duration,
}

impl Default for IraArenaConfig {
    fn default() -> Self {
        Self {
            max_keys: DEFAULT_IRA_MAX_KEYS,
            max_bytes: DEFAULT_IRA_MAX_BYTES,
            max_codes: DEFAULT_IRA_MAX_CODES,
            batch_chunk: DEFAULT_IRA_BATCH_CHUNK,
            inflight_wait_timeout: DEFAULT_IRA_INFLIGHT_WAIT_TIMEOUT,
        }
    }
}

/// Backend-wide RAII pin accounting for active Ira prepared views and arena-pinned snapshots.
#[derive(Debug, Default)]
pub struct IraPinMetrics {
    active_prepared: AtomicUsize,
    active_snapshots: AtomicUsize,
    total_primary_waves: AtomicU64,
    total_mixed_waves: AtomicU64,
    total_primary_hits: AtomicU64,
    total_dynamic_hits: AtomicU64,
}

impl IraPinMetrics {
    #[inline]
    pub fn active_prepared(&self) -> usize {
        self.active_prepared.load(Ordering::Acquire)
    }

    #[inline]
    pub fn active_snapshots(&self) -> usize {
        self.active_snapshots.load(Ordering::Acquire)
    }

    #[inline]
    pub fn counts(&self) -> (usize, usize) {
        (self.active_prepared(), self.active_snapshots())
    }

    #[inline]
    pub fn activity_counts(&self) -> (u64, u64) {
        let (pw, mw, ph, dh) = self.detailed_activity_counts();
        (pw.saturating_add(mw), ph.saturating_add(dh))
    }

    #[inline]
    pub fn detailed_activity_counts(&self) -> (u64, u64, u64, u64) {
        (
            self.total_primary_waves.load(Ordering::Relaxed),
            self.total_mixed_waves.load(Ordering::Relaxed),
            self.total_primary_hits.load(Ordering::Relaxed),
            self.total_dynamic_hits.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn acquire_snapshot(self: &Arc<Self>) -> SnapshotPinGuard {
        self.active_snapshots.fetch_add(1, Ordering::AcqRel);
        SnapshotPinGuard {
            metrics: Arc::clone(self),
        }
    }

    fn acquire_prepared(self: &Arc<Self>) -> PreparedPinGuard {
        self.active_prepared.fetch_add(1, Ordering::AcqRel);
        PreparedPinGuard {
            metrics: Arc::clone(self),
        }
    }
}

pub(crate) struct SnapshotPinGuard {
    metrics: Arc<IraPinMetrics>,
}

impl Drop for SnapshotPinGuard {
    fn drop(&mut self) {
        self.metrics.active_snapshots.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PreparedPinGuard {
    metrics: Arc<IraPinMetrics>,
}

impl Drop for PreparedPinGuard {
    fn drop(&mut self) {
        self.metrics.active_prepared.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lock-free runtime statistics for an [`IraReadArena`].
#[derive(Debug, Default)]
pub struct IraArenaStats {
    pub waves_prepared: AtomicU64,
    pub accounts_prepared: AtomicU64,
    pub slots_prepared: AtomicU64,
    pub codes_prepared: AtomicU64,
    pub keys_deduped: AtomicU64,
    pub budget_capped_keys: AtomicU64,
    pub cancelled_waves: AtomicU64,
    pub primary_hits: AtomicU64,
    pub dynamic_hits: AtomicU64,
    pub singleflight_hits: AtomicU64,
    pub singleflight_timeouts: AtomicU64,
    pub misses: AtomicU64,
    pub prep_us: AtomicU64,
}

/// Snapshot of [`IraArenaStats`] values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IraArenaStatsSnapshot {
    pub waves_prepared: u64,
    pub accounts_prepared: u64,
    pub slots_prepared: u64,
    pub codes_prepared: u64,
    pub keys_deduped: u64,
    pub budget_capped_keys: u64,
    pub cancelled_waves: u64,
    pub primary_hits: u64,
    pub dynamic_hits: u64,
    pub singleflight_hits: u64,
    pub singleflight_timeouts: u64,
    pub misses: u64,
    pub prep_us: u64,
}

impl IraArenaStats {
    pub fn snapshot(&self) -> IraArenaStatsSnapshot {
        IraArenaStatsSnapshot {
            waves_prepared: self.waves_prepared.load(Ordering::Relaxed),
            accounts_prepared: self.accounts_prepared.load(Ordering::Relaxed),
            slots_prepared: self.slots_prepared.load(Ordering::Relaxed),
            codes_prepared: self.codes_prepared.load(Ordering::Relaxed),
            keys_deduped: self.keys_deduped.load(Ordering::Relaxed),
            budget_capped_keys: self.budget_capped_keys.load(Ordering::Relaxed),
            cancelled_waves: self.cancelled_waves.load(Ordering::Relaxed),
            primary_hits: self.primary_hits.load(Ordering::Relaxed),
            dynamic_hits: self.dynamic_hits.load(Ordering::Relaxed),
            singleflight_hits: self.singleflight_hits.load(Ordering::Relaxed),
            singleflight_timeouts: self.singleflight_timeouts.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            prep_us: self.prep_us.load(Ordering::Relaxed),
        }
    }
}

struct PreparedPrimary {
    view: EthrexStateView,
    acct_keys: FxHashSet<[u8; 32]>,
    slot_keys: FxHashSet<([u8; 32], [u8; 32])>,
    budget_keys: usize,
    budget_bytes: usize,
    _pin_guard: PreparedPinGuard,
}

#[derive(Default)]
struct DynamicShard {
    accounts: FxHashMap<[u8; 32], Option<CommonAccountState>>,
    slots: FxHashMap<([u8; 32], [u8; 32]), Option<CommonU256>>,
}

/// Completion signal for one active `prepare_primary` or `prepare_mixed_batch` I/O wave.
///
/// Lock ordering: `state` is a leaf lock — NEVER held while acquiring `lifecycle`,
/// `dynamic_shards`, `inflight_shards`, or `codes`.
struct InFlightWave {
    done: AtomicBool,
    state: Mutex<bool>,
    cv: Condvar,
    #[cfg(test)]
    waiters_entered: AtomicUsize,
}

impl InFlightWave {
    fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
            state: Mutex::new(false),
            cv: Condvar::new(),
            #[cfg(test)]
            waiters_entered: AtomicUsize::new(0),
        }
    }

    fn finish(&self) {
        self.done.store(true, Ordering::Release);
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *g = true;
        self.cv.notify_all();
    }

    /// Waits up to approximately `timeout` (`Condvar::wait_timeout` semantics) for this wave to
    /// publish/finish or for `arena_cancelled` to trip.
    /// Returns `true` iff the wave finished before timing out and the arena was not cancelled.
    fn wait_bounded(&self, timeout: Duration, arena_cancelled: &AtomicBool) -> bool {
        if self.done.load(Ordering::Acquire) {
            return !arena_cancelled.load(Ordering::Acquire);
        }
        if timeout.is_zero() || arena_cancelled.load(Ordering::Acquire) {
            return false;
        }
        let deadline = Instant::now() + timeout;
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(test)]
        self.waiters_entered.fetch_add(1, Ordering::Release);
        while !*g && !arena_cancelled.load(Ordering::Acquire) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if rem.is_zero() {
                return false;
            }
            let (next_g, wait_res) = self
                .cv
                .wait_timeout(g, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            g = next_g;
            if wait_res.timed_out() {
                return *g && !arena_cancelled.load(Ordering::Acquire);
            }
        }
        *g && !arena_cancelled.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct InFlightShard {
    accounts: FxHashMap<[u8; 32], Arc<InFlightWave>>,
    slots: FxHashMap<([u8; 32], [u8; 32]), Arc<InFlightWave>>,
}

/// RAII cleanup guard for an active in-flight wave registration.
///
/// Guarantees that on normal return (AFTER publication), error, cancellation, or panic unwind:
/// 1. Every key registered by this wave is removed from `inflight_shards` (matched by `Arc::ptr_eq`),
/// 2. `inflight_entries` is decremented by the exact number of removed keys, and
/// 3. `wave.finish()` wakes every waiting reader.
///
/// Never acquires `lifecycle`, preventing any lock-order cycle with `cancel_and_release()`.
struct InFlightGuard<'a> {
    arena: &'a IraReadArena,
    wave: Arc<InFlightWave>,
    acct_shards: [Vec<[u8; 32]>; DYNAMIC_SHARDS],
    slot_shards: [Vec<([u8; 32], [u8; 32])>; DYNAMIC_SHARDS],
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut removed = 0usize;
        for idx in 0..DYNAMIC_SHARDS {
            let accts = &self.acct_shards[idx];
            let slots = &self.slot_shards[idx];
            if accts.is_empty() && slots.is_empty() {
                continue;
            }
            if let Ok(mut g) = self.arena.inflight_shards[idx].write() {
                for k in accts {
                    if g.accounts
                        .get(k)
                        .is_some_and(|existing| Arc::ptr_eq(existing, &self.wave))
                    {
                        g.accounts.remove(k);
                        removed += 1;
                    }
                }
                for k in slots {
                    if g.slots
                        .get(k)
                        .is_some_and(|existing| Arc::ptr_eq(existing, &self.wave))
                    {
                        g.slots.remove(k);
                        removed += 1;
                    }
                }
            }
        }
        if removed > 0 {
            self.arena
                .inflight_entries
                .fetch_sub(removed, Ordering::AcqRel);
        }
        self.wave.finish();
    }
}

/// Bounded, snapshot-pinned, cancellable block-local read arena shared across EVM execution,
/// speculative warming/discovery, and BAL pre-resolution.
pub struct IraReadArena {
    parent_state_root: [u8; 32],
    base_snap: ReadSnapshot,
    code_slab: Option<Arc<CodeSlab>>,
    config: IraArenaConfig,
    pins: Arc<IraPinMetrics>,
    _snap_guard: SnapshotPinGuard,
    /// Fast lock-free cancellation check; transitions from `false` -> `true` under `lifecycle`.
    cancelled: AtomicBool,
    /// Serializes terminal cancellation against final publication of primary, dynamic, code,
    /// and in-flight entries. Lock ordering invariant: `lifecycle` is ALWAYS acquired before any
    /// shard/code/inflight lock.
    lifecycle: Mutex<bool>,
    primary: ArcSwapOption<PreparedPrimary>,
    dynamic_shards: Vec<RwLock<DynamicShard>>,
    dynamic_entries: AtomicUsize,
    inflight_shards: Vec<RwLock<InFlightShard>>,
    inflight_entries: AtomicUsize,
    codes: RwLock<FxHashMap<[u8; 32], Option<Bytes>>>,
    code_entries: AtomicUsize,
    /// Aggregate retained key count (primary + dynamic) bounded by `config.max_keys`.
    retained_keys: AtomicUsize,
    /// Aggregate approximate retained bytes (primary + dynamic + codes) bounded by `config.max_bytes`.
    retained_bytes: AtomicUsize,
    stats: IraArenaStats,
}

#[inline]
fn convert_db_account(st: DbAccountState) -> CommonAccountState {
    CommonAccountState {
        nonce: st.nonce,
        balance: CommonU256::from_big_endian(&st.balance.0),
        storage_root: ethrex_common::H256(st.storage_root.0),
        code_hash: ethrex_common::H256(st.code_hash.0),
    }
}

#[inline]
fn map_db_err(e: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(format!("ethrexdb ira_arena: {e}"))
}

#[inline]
fn acct_shard_idx(key: &[u8; 32]) -> usize {
    (key[0] as usize) & (DYNAMIC_SHARDS - 1)
}

#[inline]
fn slot_shard_idx(acct: &[u8; 32], slot: &[u8; 32]) -> usize {
    ((acct[0] ^ slot[0]) as usize) & (DYNAMIC_SHARDS - 1)
}

impl IraReadArena {
    /// Creates an empty, snapshot-pinned read arena bound to `base_snap`.
    /// No hash tables are populated and no I/O occurs until a prepare method is called.
    pub fn new(
        base_snap: ReadSnapshot,
        code_slab: Option<Arc<CodeSlab>>,
        config: IraArenaConfig,
        pins: Arc<IraPinMetrics>,
    ) -> Self {
        let parent_state_root = base_snap.state_root().0;
        let snap_guard = pins.acquire_snapshot();
        let mut dynamic_shards = Vec::with_capacity(DYNAMIC_SHARDS);
        let mut inflight_shards = Vec::with_capacity(DYNAMIC_SHARDS);
        for _ in 0..DYNAMIC_SHARDS {
            dynamic_shards.push(RwLock::new(DynamicShard::default()));
            inflight_shards.push(RwLock::new(InFlightShard::default()));
        }
        Self {
            parent_state_root,
            base_snap,
            code_slab,
            config,
            pins,
            _snap_guard: snap_guard,
            cancelled: AtomicBool::new(false),
            lifecycle: Mutex::new(false),
            primary: ArcSwapOption::empty(),
            dynamic_shards,
            dynamic_entries: AtomicUsize::new(0),
            inflight_shards,
            inflight_entries: AtomicUsize::new(0),
            codes: RwLock::new(FxHashMap::default()),
            code_entries: AtomicUsize::new(0),
            retained_keys: AtomicUsize::new(0),
            retained_bytes: AtomicUsize::new(0),
            stats: IraArenaStats::default(),
        }
    }

    /// Constructs and immediately prepares an [`IraReadArena`] from an EIP-7928
    /// [`BlockAccessList`], resolving declared accounts and storage slots in one coalesced
    /// `EthrexStateView::prepare_reads` wave.
    pub fn from_bal(
        base_snap: ReadSnapshot,
        code_slab: Option<Arc<CodeSlab>>,
        bal: &BlockAccessList,
        config: IraArenaConfig,
        cancel: &AtomicBool,
        pins: Arc<IraPinMetrics>,
    ) -> Result<(Arc<Self>, bool), StoreError> {
        let arena = Arc::new(Self::new(base_snap, code_slab, config, pins));
        let fully_covered = arena.prepare_from_bal(bal, cancel)?;
        Ok((arena, fully_covered))
    }

    /// Populates the primary prepared wave directly from an EIP-7928 [`BlockAccessList`].
    /// Returns `Ok(true)` ONLY if all BAL accounts and slots fit within the arena budget and
    /// were prepared without cancellation; returns `Ok(false)` when cancelled, empty, or capped
    /// so callers preserve fallback prefetch for any uncovered keys.
    pub fn prepare_from_bal(
        &self,
        bal: &BlockAccessList,
        cancel: &AtomicBool,
    ) -> Result<bool, StoreError> {
        if self.is_cancelled(Some(cancel)) {
            self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        }
        let entries = bal.accounts();
        let mut hashed_accounts = Vec::with_capacity(entries.len().min(self.config.max_keys));
        let mut hashed_slots = Vec::new();
        let mut total_planned = 0usize;
        let mut capped = false;

        'outer: for acct in entries {
            if self.is_cancelled(Some(cancel)) {
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }
            if total_planned >= self.config.max_keys {
                self.stats
                    .budget_capped_keys
                    .fetch_add(1, Ordering::Relaxed);
                capped = true;
                break;
            }
            let ah = keccak256(acct.address.as_bytes()).0;
            hashed_accounts.push(ah);
            total_planned += 1;

            for &read_slot in &acct.storage_reads {
                if total_planned >= self.config.max_keys {
                    self.stats
                        .budget_capped_keys
                        .fetch_add(1, Ordering::Relaxed);
                    capped = true;
                    break 'outer;
                }
                let slot_buf = read_slot.to_big_endian();
                let sh = keccak256(&slot_buf).0;
                hashed_slots.push((ah, sh));
                total_planned += 1;
            }
            for sc in &acct.storage_changes {
                if total_planned >= self.config.max_keys {
                    self.stats
                        .budget_capped_keys
                        .fetch_add(1, Ordering::Relaxed);
                    capped = true;
                    break 'outer;
                }
                let slot_buf = sc.slot.to_big_endian();
                let sh = keccak256(&slot_buf).0;
                hashed_slots.push((ah, sh));
                total_planned += 1;
            }
        }

        let before_capped = self.stats.budget_capped_keys.load(Ordering::Relaxed);
        let prepared = self.prepare_primary(&hashed_accounts, &hashed_slots, &[], cancel)?;
        let after_capped = self.stats.budget_capped_keys.load(Ordering::Relaxed);
        Ok(prepared && !capped && after_capped == before_capped)
    }

    #[inline]
    pub fn parent_state_root(&self) -> [u8; 32] {
        self.parent_state_root
    }

    #[inline]
    pub fn base_snapshot(&self) -> &ReadSnapshot {
        &self.base_snap
    }

    #[inline]
    pub fn stats(&self) -> &IraArenaStats {
        &self.stats
    }

    #[inline]
    pub fn is_cancelled_flag(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    #[inline]
    pub fn retained_counts(&self) -> (usize, usize, usize) {
        (
            self.retained_keys.load(Ordering::Acquire),
            self.retained_bytes.load(Ordering::Acquire),
            self.code_entries.load(Ordering::Acquire),
        )
    }

    #[inline]
    fn is_cancelled(&self, external: Option<&AtomicBool>) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || external.is_some_and(|c| c.load(Ordering::Acquire))
    }

    fn try_reserve_budget(&self, keys: usize, bytes: usize) -> bool {
        if keys > 0 {
            let mut cur_k = self.retained_keys.load(Ordering::Acquire);
            loop {
                let Some(next_k) = cur_k.checked_add(keys) else {
                    return false;
                };
                if next_k > self.config.max_keys {
                    return false;
                }
                match self.retained_keys.compare_exchange_weak(
                    cur_k,
                    next_k,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur_k = actual,
                }
            }
        }
        if bytes > 0 {
            let mut cur_b = self.retained_bytes.load(Ordering::Acquire);
            loop {
                let Some(next_b) = cur_b.checked_add(bytes) else {
                    if keys > 0 {
                        self.retained_keys.fetch_sub(keys, Ordering::AcqRel);
                    }
                    return false;
                };
                if next_b > self.config.max_bytes {
                    if keys > 0 {
                        self.retained_keys.fetch_sub(keys, Ordering::AcqRel);
                    }
                    return false;
                }
                match self.retained_bytes.compare_exchange_weak(
                    cur_b,
                    next_b,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur_b = actual,
                }
            }
        }
        true
    }

    #[inline]
    fn release_budget(&self, keys: usize, bytes: usize) {
        if keys > 0 {
            self.retained_keys.fetch_sub(keys, Ordering::AcqRel);
        }
        if bytes > 0 {
            self.retained_bytes.fetch_sub(bytes, Ordering::AcqRel);
        }
    }

    fn try_reserve_code_slot(&self, bytes: usize) -> bool {
        if self.config.max_codes == 0 {
            return false;
        }
        let mut cur_c = self.code_entries.load(Ordering::Acquire);
        loop {
            let Some(next_c) = cur_c.checked_add(1) else {
                return false;
            };
            if next_c > self.config.max_codes {
                return false;
            }
            match self.code_entries.compare_exchange_weak(
                cur_c,
                next_c,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur_c = actual,
            }
        }
        if !self.try_reserve_budget(0, bytes) {
            self.code_entries.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    /// Cooperatively cancels any in-flight preparation and immediately drops all prepared state
    /// and prepared pins (`active_prepared` returns to 0 once any concurrent readers finish).
    /// Serialized with publication so no late publisher can install state after return.
    pub fn cancel_and_release(&self) {
        self.cancelled.store(true, Ordering::Release);
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = true;
        if let Some(old_primary) = self.primary.swap(None) {
            self.release_budget(old_primary.budget_keys, old_primary.budget_bytes);
        }
        if self.dynamic_entries.swap(0, Ordering::AcqRel) > 0 {
            let mut released_keys = 0usize;
            let mut released_bytes = 0usize;
            for shard in &self.dynamic_shards {
                if let Ok(mut g) = shard.write() {
                    let a = g.accounts.len();
                    let s = g.slots.len();
                    released_keys = released_keys.saturating_add(a).saturating_add(s);
                    released_bytes = released_bytes
                        .saturating_add(a.saturating_mul(APPROX_ACCOUNT_ENTRY_BYTES))
                        .saturating_add(s.saturating_mul(APPROX_SLOT_ENTRY_BYTES));
                    g.accounts.clear();
                    g.slots.clear();
                }
            }
            self.release_budget(released_keys, released_bytes);
        }
        let prev_codes = self.code_entries.swap(0, Ordering::AcqRel);
        if prev_codes > 0
            && let Ok(mut g) = self.codes.write()
        {
            let mut released_bytes = 0usize;
            for v in g.values() {
                released_bytes = released_bytes
                    .saturating_add(v.as_ref().map_or(0, |b| b.len()))
                    .saturating_add(APPROX_CODE_ENTRY_OVERHEAD);
            }
            g.clear();
            self.release_budget(0, released_bytes);
        }
        // Clear all active in-flight registrations under `lifecycle` and wake every waiter
        // after releasing `lifecycle`.
        let mut waves_to_wake: Vec<Arc<InFlightWave>> = Vec::new();
        if self.inflight_entries.load(Ordering::Acquire) > 0 {
            let mut removed = 0usize;
            for shard in &self.inflight_shards {
                if let Ok(mut g) = shard.write() {
                    removed = removed
                        .saturating_add(g.accounts.len())
                        .saturating_add(g.slots.len());
                    for (_, w) in g.accounts.drain() {
                        if !waves_to_wake
                            .iter()
                            .any(|existing| Arc::ptr_eq(existing, &w))
                        {
                            waves_to_wake.push(w);
                        }
                    }
                    for (_, w) in g.slots.drain() {
                        if !waves_to_wake
                            .iter()
                            .any(|existing| Arc::ptr_eq(existing, &w))
                        {
                            waves_to_wake.push(w);
                        }
                    }
                }
            }
            if removed > 0 {
                self.inflight_entries.fetch_sub(removed, Ordering::AcqRel);
            }
        }
        drop(guard);
        for w in waves_to_wake {
            w.finish();
        }
    }

    /// Prepares the primary immutable `EthrexStateView::prepare_reads` wave (one ascending
    /// `io_uring` `read_pages_streaming` wave at depth 256) plus optional batched bytecode preload.
    ///
    /// Returns `Ok(true)` if a non-empty primary prepared wave (or code wave) was installed,
    /// `Ok(false)` if cancelled, empty, or rejected by budget.
    pub fn prepare_primary(
        &self,
        hashed_accounts: &[[u8; 32]],
        hashed_slots: &[([u8; 32], [u8; 32])],
        code_hashes: &[[u8; 32]],
        cancel: &AtomicBool,
    ) -> Result<bool, StoreError> {
        if self.is_cancelled(Some(cancel)) {
            self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        }
        let t0 = Instant::now();

        // Compute remaining headroom conservatively (accounting for any existing retained entries;
        // an existing primary will be released atomically if replaced).
        let existing_primary = self.primary.load();
        let existing_p_keys = existing_primary.as_ref().map_or(0, |p| p.budget_keys);
        let existing_p_bytes = existing_primary.as_ref().map_or(0, |p| p.budget_bytes);
        drop(existing_primary);

        let cur_other_keys = self
            .retained_keys
            .load(Ordering::Acquire)
            .saturating_sub(existing_p_keys);
        let cur_other_bytes = self
            .retained_bytes
            .load(Ordering::Acquire)
            .saturating_sub(existing_p_bytes);
        let avail_keys = self.config.max_keys.saturating_sub(cur_other_keys);
        let avail_bytes = self.config.max_bytes.saturating_sub(cur_other_bytes);

        let mut acct_keys: FxHashSet<[u8; 32]> = FxHashSet::with_capacity_and_hasher(
            hashed_accounts.len().min(avail_keys),
            Default::default(),
        );
        let mut accts_vec: Vec<AccountHash> =
            Vec::with_capacity(hashed_accounts.len().min(avail_keys));
        let mut planned_bytes = 0usize;

        for &ah in hashed_accounts {
            if self.is_cancelled(Some(cancel)) {
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }
            if accts_vec.len() >= avail_keys
                || planned_bytes.saturating_add(APPROX_ACCOUNT_ENTRY_BYTES) > avail_bytes
            {
                self.stats
                    .budget_capped_keys
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if acct_keys.insert(ah) {
                accts_vec.push(AccountHash(DbH256(ah)));
                planned_bytes = planned_bytes.saturating_add(APPROX_ACCOUNT_ENTRY_BYTES);
            } else {
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
            }
        }

        let remaining_keys = avail_keys.saturating_sub(accts_vec.len());
        let mut slot_keys: FxHashSet<([u8; 32], [u8; 32])> = FxHashSet::with_capacity_and_hasher(
            hashed_slots.len().min(remaining_keys),
            Default::default(),
        );
        let mut slots_vec: Vec<(AccountHash, SlotHash)> =
            Vec::with_capacity(hashed_slots.len().min(remaining_keys));

        for &(ah, sh) in hashed_slots {
            if self.is_cancelled(Some(cancel)) {
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }
            if slots_vec.len() >= remaining_keys
                || planned_bytes.saturating_add(APPROX_SLOT_ENTRY_BYTES) > avail_bytes
            {
                self.stats
                    .budget_capped_keys
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if slot_keys.insert((ah, sh)) {
                slots_vec.push((AccountHash(DbH256(ah)), SlotHash(DbH256(sh))));
                planned_bytes = planned_bytes.saturating_add(APPROX_SLOT_ENTRY_BYTES);
            } else {
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut installed_any = false;
        if !accts_vec.is_empty() || !slots_vec.is_empty() {
            if self.is_cancelled(Some(cancel)) {
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }
            let inflight_guard = self.register_inflight(&accts_vec, &slots_vec);
            if self.is_cancelled(Some(cancel)) {
                drop(inflight_guard);
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }
            let view = EthrexStateView::new(self.base_snap.clone());
            let Some(prepared) = view
                .prepare_reads(&accts_vec, &slots_vec, avail_keys, cancel)
                .map_err(map_db_err)?
            else {
                drop(inflight_guard);
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            };

            let planned_keys = accts_vec.len().saturating_add(slots_vec.len());

            // Serialize terminal cancellation and primary installation under `lifecycle`.
            let lifecycle_guard = self
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *lifecycle_guard || self.is_cancelled(Some(cancel)) {
                drop(lifecycle_guard);
                drop(prepared);
                drop(inflight_guard);
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }

            // Reserve any incremental budget needed BEFORE swapping out an existing primary so a
            // failed replacement never discards an already-valid prepared wave.
            let existing = self.primary.load();
            let (old_keys, old_bytes) = existing
                .as_ref()
                .map_or((0, 0), |old| (old.budget_keys, old.budget_bytes));
            drop(existing);

            let extra_keys = planned_keys.saturating_sub(old_keys);
            let extra_bytes = planned_bytes.saturating_sub(old_bytes);
            if !self.try_reserve_budget(extra_keys, extra_bytes) {
                drop(lifecycle_guard);
                drop(prepared);
                drop(inflight_guard);
                self.stats
                    .budget_capped_keys
                    .fetch_add(planned_keys as u64, Ordering::Relaxed);
                return Ok(false);
            }

            let pin_guard = self.pins.acquire_prepared();
            let primary = Arc::new(PreparedPrimary {
                view: prepared,
                acct_keys,
                slot_keys,
                budget_keys: planned_keys,
                budget_bytes: planned_bytes,
                _pin_guard: pin_guard,
            });
            let replaced = self.primary.swap(Some(primary));
            let refund_keys = old_keys.saturating_sub(planned_keys);
            let refund_bytes = old_bytes.saturating_sub(planned_bytes);
            self.release_budget(refund_keys, refund_bytes);
            drop(lifecycle_guard);
            // Release in-flight guard ONLY AFTER `primary` is visible so waking readers hit it.
            drop(inflight_guard);
            drop(replaced);

            self.stats.waves_prepared.fetch_add(1, Ordering::Relaxed);
            self.pins
                .total_primary_waves
                .fetch_add(1, Ordering::Relaxed);
            self.stats
                .accounts_prepared
                .fetch_add(accts_vec.len() as u64, Ordering::Relaxed);
            self.stats
                .slots_prepared
                .fetch_add(slots_vec.len() as u64, Ordering::Relaxed);
            installed_any = true;
        }

        if !code_hashes.is_empty() && !self.is_cancelled(Some(cancel)) {
            let added = self.prepare_codes(code_hashes, cancel)?;
            if added > 0 {
                installed_any = true;
            }
        }

        self.stats
            .prep_us
            .fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        Ok(installed_any)
    }

    /// Preloads a batch of bytecodes into the arena via `CodeSlab::get_batch` under hard
    /// `max_codes` and `max_bytes` limits. Returns the number of newly inserted code entries.
    pub fn prepare_codes(
        &self,
        code_hashes: &[[u8; 32]],
        cancel: &AtomicBool,
    ) -> Result<usize, StoreError> {
        let Some(ref slab) = self.code_slab else {
            return Ok(0);
        };
        if code_hashes.is_empty()
            || self.config.max_codes == 0
            || self.retained_bytes.load(Ordering::Acquire) >= self.config.max_bytes
            || self.is_cancelled(Some(cancel))
        {
            return Ok(0);
        }
        let existing_count = self.code_entries.load(Ordering::Acquire);
        if existing_count >= self.config.max_codes {
            return Ok(0);
        }
        let budget = self.config.max_codes.saturating_sub(existing_count);

        let mut to_fetch: Vec<DbH256> = Vec::with_capacity(code_hashes.len().min(budget));
        let mut seen: FxHashSet<[u8; 32]> = FxHashSet::default();
        {
            let guard = self.codes.read().map_err(|_| StoreError::LockError)?;
            for &h in code_hashes {
                if to_fetch.len() >= budget {
                    self.stats
                        .budget_capped_keys
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
                if guard.contains_key(&h) || !seen.insert(h) {
                    self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                to_fetch.push(DbH256(h));
            }
        }
        if to_fetch.is_empty() || self.is_cancelled(Some(cancel)) {
            return Ok(0);
        }

        let results = slab.get_batch(&to_fetch);
        if results.len() != to_fetch.len() {
            return Err(StoreError::Custom(format!(
                "ethrexdb ira_arena: code batch cardinality mismatch ({} != {})",
                results.len(),
                to_fetch.len()
            )));
        }

        let mut decoded: Vec<([u8; 32], Option<Bytes>)> = Vec::with_capacity(results.len());
        for (h, res) in to_fetch.into_iter().zip(results) {
            if self.is_cancelled(Some(cancel)) {
                return Ok(0);
            }
            decoded.push((h.0, res.map_err(map_db_err)?));
        }

        let lifecycle_guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *lifecycle_guard || self.is_cancelled(Some(cancel)) {
            return Ok(0);
        }

        let mut guard = self.codes.write().map_err(|_| StoreError::LockError)?;
        let mut added = 0usize;
        for (h, code_opt) in decoded {
            if guard.contains_key(&h) {
                continue;
            }
            let sz = code_opt
                .as_ref()
                .map_or(0, |b| b.len())
                .saturating_add(APPROX_CODE_ENTRY_OVERHEAD);
            if !self.try_reserve_code_slot(sz) {
                self.stats
                    .budget_capped_keys
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
            guard.insert(h, code_opt);
            added += 1;
        }
        drop(guard);
        drop(lifecycle_guard);

        if added > 0 {
            self.stats
                .codes_prepared
                .fetch_add(added as u64, Ordering::Relaxed);
        }
        Ok(added)
    }

    /// Resolves a mixed batch of accounts and storage slots:
    /// 1. Deduplicates against `primary` (prepared wave), `dynamic_shards`, and within the batch.
    /// 2. Issues chunked `ReadSnapshot::multi_get_mixed_direct_with_stats` (combined chunk size
    ///    `<= config.batch_chunk`) with cooperative cancellation between chunks.
    /// 3. Publishes newly fetched entries into bounded `dynamic_shards` under `lifecycle`.
    ///
    /// Returns `Ok(None)` if cancelled mid-wave (NEVER fabricates `None` for any key!).
    #[allow(clippy::type_complexity)]
    pub fn prepare_mixed_batch(
        &self,
        hashed_accounts: &[[u8; 32]],
        hashed_slots: &[([u8; 32], [u8; 32])],
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<(Vec<Option<CommonAccountState>>, Vec<Option<CommonU256>>)>, StoreError>
    {
        if self.is_cancelled(cancel) {
            self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let t0 = Instant::now();
        let primary_guard = self.primary.load();
        let has_dynamic = self.dynamic_entries.load(Ordering::Acquire) > 0;

        let mut acct_out: Vec<Option<CommonAccountState>> = vec![None; hashed_accounts.len()];
        let mut slot_out: Vec<Option<CommonU256>> = vec![None; hashed_slots.len()];

        let mut miss_acct_map: FxHashMap<[u8; 32], usize> = FxHashMap::default();
        let mut miss_accts: Vec<AccountHash> = Vec::new();
        let mut acct_miss_pos: Vec<(usize, usize)> = Vec::new();

        for (i, &ah) in hashed_accounts.iter().enumerate() {
            if let Some(ref p) = *primary_guard
                && p.acct_keys.contains(&ah)
            {
                let v = p
                    .view
                    .get_account_direct(AccountHash(DbH256(ah)))
                    .map_err(map_db_err)?;
                acct_out[i] = v.map(convert_db_account);
                self.stats.primary_hits.fetch_add(1, Ordering::Relaxed);
                self.pins.total_primary_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if has_dynamic && let Some(cached) = self.lookup_dynamic_account(&ah) {
                acct_out[i] = cached;
                self.stats.dynamic_hits.fetch_add(1, Ordering::Relaxed);
                self.pins.total_dynamic_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if let Some(&midx) = miss_acct_map.get(&ah) {
                acct_miss_pos.push((i, midx));
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
            } else {
                let midx = miss_accts.len();
                miss_acct_map.insert(ah, midx);
                miss_accts.push(AccountHash(DbH256(ah)));
                acct_miss_pos.push((i, midx));
            }
        }

        let mut miss_slot_map: FxHashMap<([u8; 32], [u8; 32]), usize> = FxHashMap::default();
        let mut miss_slots: Vec<(AccountHash, SlotHash)> = Vec::new();
        let mut slot_miss_pos: Vec<(usize, usize)> = Vec::new();

        for (i, &(ah, sh)) in hashed_slots.iter().enumerate() {
            if let Some(ref p) = *primary_guard
                && p.slot_keys.contains(&(ah, sh))
            {
                let v = p
                    .view
                    .get_storage_direct(AccountHash(DbH256(ah)), SlotHash(DbH256(sh)))
                    .map_err(map_db_err)?;
                slot_out[i] = v.map(|be| CommonU256::from_big_endian(&be));
                self.stats.primary_hits.fetch_add(1, Ordering::Relaxed);
                self.pins.total_primary_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if has_dynamic && let Some(cached) = self.lookup_dynamic_slot(&ah, &sh) {
                slot_out[i] = cached;
                self.stats.dynamic_hits.fetch_add(1, Ordering::Relaxed);
                self.pins.total_dynamic_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if let Some(&midx) = miss_slot_map.get(&(ah, sh)) {
                slot_miss_pos.push((i, midx));
                self.stats.keys_deduped.fetch_add(1, Ordering::Relaxed);
            } else {
                let midx = miss_slots.len();
                miss_slot_map.insert((ah, sh), midx);
                miss_slots.push((AccountHash(DbH256(ah)), SlotHash(DbH256(sh))));
                slot_miss_pos.push((i, midx));
            }
        }

        if miss_accts.is_empty() && miss_slots.is_empty() {
            return Ok(Some((acct_out, slot_out)));
        }

        // Combined chunk ceiling: total keys (accounts + slots) per backend call <= batch_chunk.
        let chunk = self.config.batch_chunk.max(1);
        let mut fetched_accts: Vec<Option<CommonAccountState>> =
            Vec::with_capacity(miss_accts.len());
        let mut fetched_slots: Vec<Option<CommonU256>> = Vec::with_capacity(miss_slots.len());

        let mut a_off = 0usize;
        let mut s_off = 0usize;
        while a_off < miss_accts.len() || s_off < miss_slots.len() {
            if self.is_cancelled(cancel) {
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            let a_rem = miss_accts.len() - a_off;
            let s_rem = miss_slots.len() - s_off;
            let a_take = if s_rem == 0 {
                a_rem.min(chunk)
            } else if a_rem == 0 {
                0
            } else {
                // Split combined chunk proportionally, at least 1 account if accounts remain.
                let half = (chunk / 2).max(1);
                let mut t = a_rem.min(half);
                if s_rem < chunk - t {
                    t = a_rem.min(chunk - s_rem);
                }
                t
            };
            let s_take = s_rem.min(chunk.saturating_sub(a_take));
            let ac = &miss_accts[a_off..a_off + a_take];
            let sc = &miss_slots[s_off..s_off + s_take];
            a_off += a_take;
            s_off += s_take;

            let inflight_guard = self.register_inflight(ac, sc);
            if self.is_cancelled(cancel) {
                drop(inflight_guard);
                self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            let (a_res, s_res, _stats) = self.base_snap.multi_get_mixed_direct_with_stats(ac, sc);
            if a_res.len() != ac.len() || s_res.len() != sc.len() {
                drop(inflight_guard);
                return Err(StoreError::Custom(format!(
                    "ethrexdb ira_arena: mixed batch cardinality mismatch (accts {}!={}, slots {}!={})",
                    a_res.len(),
                    ac.len(),
                    s_res.len(),
                    sc.len()
                )));
            }
            let chunk_a_start = fetched_accts.len();
            let chunk_s_start = fetched_slots.len();
            for r in a_res {
                fetched_accts.push(r.map_err(map_db_err)?.map(convert_db_account));
            }
            for r in s_res {
                fetched_slots.push(
                    r.map_err(map_db_err)?
                        .map(|be| CommonU256::from_big_endian(&be)),
                );
            }
            if !self.is_cancelled(cancel) {
                // Publish each completed chunk progressively BEFORE dropping `inflight_guard` so
                // colliding readers wake immediately into a `dynamic_shards` hit.
                self.publish_dynamic(
                    ac,
                    &fetched_accts[chunk_a_start..],
                    sc,
                    &fetched_slots[chunk_s_start..],
                );
            }
            drop(inflight_guard);
        }

        if self.is_cancelled(cancel) {
            self.stats.cancelled_waves.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        for (out_idx, midx) in acct_miss_pos {
            acct_out[out_idx] = fetched_accts[midx];
        }
        for (out_idx, midx) in slot_miss_pos {
            slot_out[out_idx] = fetched_slots[midx];
        }

        self.stats.waves_prepared.fetch_add(1, Ordering::Relaxed);
        self.pins.total_mixed_waves.fetch_add(1, Ordering::Relaxed);
        self.stats
            .accounts_prepared
            .fetch_add(miss_accts.len() as u64, Ordering::Relaxed);
        self.stats
            .slots_prepared
            .fetch_add(miss_slots.len() as u64, Ordering::Relaxed);
        self.stats
            .prep_us
            .fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        Ok(Some((acct_out, slot_out)))
    }

    #[inline]
    fn lookup_dynamic_account(&self, ah: &[u8; 32]) -> Option<Option<CommonAccountState>> {
        let shard = &self.dynamic_shards[acct_shard_idx(ah)];
        shard.read().ok().and_then(|g| g.accounts.get(ah).copied())
    }

    #[inline]
    fn lookup_dynamic_slot(&self, ah: &[u8; 32], sh: &[u8; 32]) -> Option<Option<CommonU256>> {
        let shard = &self.dynamic_shards[slot_shard_idx(ah, sh)];
        shard
            .read()
            .ok()
            .and_then(|g| g.slots.get(&(*ah, *sh)).copied())
    }

    #[inline]
    fn lookup_inflight_account(&self, ah: &[u8; 32]) -> Option<Arc<InFlightWave>> {
        let shard = &self.inflight_shards[acct_shard_idx(ah)];
        shard.read().ok().and_then(|g| g.accounts.get(ah).cloned())
    }

    #[inline]
    fn lookup_inflight_slot(&self, ah: &[u8; 32], sh: &[u8; 32]) -> Option<Arc<InFlightWave>> {
        let shard = &self.inflight_shards[slot_shard_idx(ah, sh)];
        shard
            .read()
            .ok()
            .and_then(|g| g.slots.get(&(*ah, *sh)).cloned())
    }

    /// Registers a wave's keys into `inflight_shards` serialized with `cancel_and_release()`.
    /// Returns `None` if single-flight waiting is disabled (`inflight_wait_timeout == 0`),
    /// the arena is already cancelled, or no vacant keys were registered.
    fn register_inflight(
        &self,
        accts: &[AccountHash],
        slots: &[(AccountHash, SlotHash)],
    ) -> Option<InFlightGuard<'_>> {
        if self.config.inflight_wait_timeout.is_zero()
            || (accts.is_empty() && slots.is_empty())
            || self.cancelled.load(Ordering::Acquire)
        {
            return None;
        }
        let lifecycle_guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *lifecycle_guard || self.cancelled.load(Ordering::Acquire) {
            return None;
        }

        let wave = Arc::new(InFlightWave::new());
        let mut acct_shards: [Vec<[u8; 32]>; DYNAMIC_SHARDS] = std::array::from_fn(|_| Vec::new());
        let mut slot_shards: [Vec<([u8; 32], [u8; 32])>; DYNAMIC_SHARDS] =
            std::array::from_fn(|_| Vec::new());

        for ah in accts {
            let k = ah.0.0;
            acct_shards[acct_shard_idx(&k)].push(k);
        }
        for &(ah, sh) in slots {
            let k = (ah.0.0, sh.0.0);
            slot_shards[slot_shard_idx(&k.0, &k.1)].push(k);
        }

        let mut inserted = 0usize;
        for idx in 0..DYNAMIC_SHARDS {
            if acct_shards[idx].is_empty() && slot_shards[idx].is_empty() {
                continue;
            }
            if let Ok(mut g) = self.inflight_shards[idx].write() {
                acct_shards[idx].retain(|&k| {
                    if let std::collections::hash_map::Entry::Vacant(e) = g.accounts.entry(k) {
                        e.insert(Arc::clone(&wave));
                        inserted += 1;
                        true
                    } else {
                        false
                    }
                });
                slot_shards[idx].retain(|&k| {
                    if let std::collections::hash_map::Entry::Vacant(e) = g.slots.entry(k) {
                        e.insert(Arc::clone(&wave));
                        inserted += 1;
                        true
                    } else {
                        false
                    }
                });
            } else {
                acct_shards[idx].clear();
                slot_shards[idx].clear();
            }
        }
        if inserted > 0 {
            self.inflight_entries.fetch_add(inserted, Ordering::Release);
        }
        drop(lifecycle_guard);

        if inserted == 0 {
            wave.finish();
            return None;
        }
        Some(InFlightGuard {
            arena: self,
            wave,
            acct_shards,
            slot_shards,
        })
    }

    fn publish_dynamic(
        &self,
        accts: &[AccountHash],
        acct_vals: &[Option<CommonAccountState>],
        slots: &[(AccountHash, SlotHash)],
        slot_vals: &[Option<CommonU256>],
    ) {
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let lifecycle_guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *lifecycle_guard || self.cancelled.load(Ordering::Acquire) {
            return;
        }

        let mut added_entries = 0usize;

        if !accts.is_empty() {
            let mut by_shard: [Vec<([u8; 32], Option<CommonAccountState>)>; DYNAMIC_SHARDS] =
                std::array::from_fn(|_| Vec::new());
            for (ah, &val) in accts.iter().zip(acct_vals.iter()) {
                by_shard[acct_shard_idx(&ah.0.0)].push((ah.0.0, val));
            }
            for (idx, entries) in by_shard.into_iter().enumerate() {
                if entries.is_empty() {
                    continue;
                }
                if let Ok(mut g) = self.dynamic_shards[idx].write() {
                    for (k, v) in entries {
                        if g.accounts.contains_key(&k) {
                            continue;
                        }
                        if !self.try_reserve_budget(1, APPROX_ACCOUNT_ENTRY_BYTES) {
                            self.stats
                                .budget_capped_keys
                                .fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        g.accounts.insert(k, v);
                        added_entries += 1;
                    }
                }
            }
        }

        if !slots.is_empty() {
            type SlotEntry = (([u8; 32], [u8; 32]), Option<CommonU256>);
            let mut by_shard: [Vec<SlotEntry>; DYNAMIC_SHARDS] =
                std::array::from_fn(|_| Vec::new());
            for (&(ah, sh), &val) in slots.iter().zip(slot_vals.iter()) {
                by_shard[slot_shard_idx(&ah.0.0, &sh.0.0)].push(((ah.0.0, sh.0.0), val));
            }
            for (idx, entries) in by_shard.into_iter().enumerate() {
                if entries.is_empty() {
                    continue;
                }
                if let Ok(mut g) = self.dynamic_shards[idx].write() {
                    for (k, v) in entries {
                        if g.slots.contains_key(&k) {
                            continue;
                        }
                        if !self.try_reserve_budget(1, APPROX_SLOT_ENTRY_BYTES) {
                            self.stats
                                .budget_capped_keys
                                .fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        g.slots.insert(k, v);
                        added_entries += 1;
                    }
                }
            }
        }

        if added_entries > 0 {
            self.dynamic_entries
                .fetch_add(added_entries, Ordering::Release);
        }
        drop(lifecycle_guard);
    }

    /// Point account lookup served from `dynamic` -> `primary` (`EthrexStateView::prepare_reads`)
    /// -> bounded single-flight coalesce on an in-flight wave -> pinned `base_snap`.
    #[inline]
    pub fn get_account(
        &self,
        hashed_addr: &[u8; 32],
    ) -> Result<Option<CommonAccountState>, StoreError> {
        if self.dynamic_entries.load(Ordering::Acquire) > 0
            && let Some(cached) = self.lookup_dynamic_account(hashed_addr)
        {
            self.stats.dynamic_hits.fetch_add(1, Ordering::Relaxed);
            self.pins.total_dynamic_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(cached);
        }
        let primary = self.primary.load();
        if let Some(ref p) = *primary
            && p.acct_keys.contains(hashed_addr)
        {
            self.stats.primary_hits.fetch_add(1, Ordering::Relaxed);
            self.pins.total_primary_hits.fetch_add(1, Ordering::Relaxed);
            return p
                .view
                .get_account_direct(AccountHash(DbH256(*hashed_addr)))
                .map(|opt| opt.map(convert_db_account))
                .map_err(map_db_err);
        }
        // Release any loaded primary guard BEFORE potentially blocking on an in-flight wave so
        // `cancel_and_release()` can drop `active_prepared` immediately.
        drop(primary);

        if self.inflight_entries.load(Ordering::Acquire) > 0
            && !self.cancelled.load(Ordering::Acquire)
            && let Some(wave) = self.lookup_inflight_account(hashed_addr)
        {
            if wave.wait_bounded(self.config.inflight_wait_timeout, &self.cancelled) {
                if self.dynamic_entries.load(Ordering::Acquire) > 0
                    && let Some(cached) = self.lookup_dynamic_account(hashed_addr)
                {
                    self.stats.dynamic_hits.fetch_add(1, Ordering::Relaxed);
                    self.stats.singleflight_hits.fetch_add(1, Ordering::Relaxed);
                    self.pins.total_dynamic_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(cached);
                }
                let primary_after = self.primary.load();
                if let Some(ref p) = *primary_after
                    && p.acct_keys.contains(hashed_addr)
                {
                    self.stats.primary_hits.fetch_add(1, Ordering::Relaxed);
                    self.stats.singleflight_hits.fetch_add(1, Ordering::Relaxed);
                    self.pins.total_primary_hits.fetch_add(1, Ordering::Relaxed);
                    return p
                        .view
                        .get_account_direct(AccountHash(DbH256(*hashed_addr)))
                        .map(|opt| opt.map(convert_db_account))
                        .map_err(map_db_err);
                }
            } else if !self.cancelled.load(Ordering::Acquire) {
                self.stats
                    .singleflight_timeouts
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        self.base_snap
            .get_account_direct(AccountHash(DbH256(*hashed_addr)))
            .map(|opt| opt.map(convert_db_account))
            .map_err(map_db_err)
    }

    /// Point storage lookup served from `dynamic` -> `primary` (`EthrexStateView::prepare_reads`)
    /// -> bounded single-flight coalesce on an in-flight wave -> pinned `base_snap`.
    #[inline]
    pub fn get_storage(
        &self,
        hashed_addr: &[u8; 32],
        hashed_slot: &[u8; 32],
    ) -> Result<Option<CommonU256>, StoreError> {
        if self.dynamic_entries.load(Ordering::Acquire) > 0
            && let Some(cached) = self.lookup_dynamic_slot(hashed_addr, hashed_slot)
        {
            self.stats.dynamic_hits.fetch_add(1, Ordering::Relaxed);
            self.pins.total_dynamic_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(cached);
        }
        let primary = self.primary.load();
        if let Some(ref p) = *primary
            && p.slot_keys.contains(&(*hashed_addr, *hashed_slot))
        {
            self.stats.primary_hits.fetch_add(1, Ordering::Relaxed);
            self.pins.total_primary_hits.fetch_add(1, Ordering::Relaxed);
            return p
                .view
                .get_storage_direct(
                    AccountHash(DbH256(*hashed_addr)),
                    SlotHash(DbH256(*hashed_slot)),
                )
                .map(|opt| opt.map(|be| CommonU256::from_big_endian(&be)))
                .map_err(map_db_err);
        }
        drop(primary);

        if self.inflight_entries.load(Ordering::Acquire) > 0
            && !self.cancelled.load(Ordering::Acquire)
            && let Some(wave) = self.lookup_inflight_slot(hashed_addr, hashed_slot)
        {
            if wave.wait_bounded(self.config.inflight_wait_timeout, &self.cancelled) {
                if self.dynamic_entries.load(Ordering::Acquire) > 0
                    && let Some(cached) = self.lookup_dynamic_slot(hashed_addr, hashed_slot)
                {
                    self.stats.dynamic_hits.fetch_add(1, Ordering::Relaxed);
                    self.stats.singleflight_hits.fetch_add(1, Ordering::Relaxed);
                    self.pins.total_dynamic_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(cached);
                }
                let primary_after = self.primary.load();
                if let Some(ref p) = *primary_after
                    && p.slot_keys.contains(&(*hashed_addr, *hashed_slot))
                {
                    self.stats.primary_hits.fetch_add(1, Ordering::Relaxed);
                    self.stats.singleflight_hits.fetch_add(1, Ordering::Relaxed);
                    self.pins.total_primary_hits.fetch_add(1, Ordering::Relaxed);
                    return p
                        .view
                        .get_storage_direct(
                            AccountHash(DbH256(*hashed_addr)),
                            SlotHash(DbH256(*hashed_slot)),
                        )
                        .map(|opt| opt.map(|be| CommonU256::from_big_endian(&be)))
                        .map_err(map_db_err);
                }
            } else if !self.cancelled.load(Ordering::Acquire) {
                self.stats
                    .singleflight_timeouts
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        self.base_snap
            .get_storage_direct(
                AccountHash(DbH256(*hashed_addr)),
                SlotHash(DbH256(*hashed_slot)),
            )
            .map(|opt| opt.map(|be| CommonU256::from_big_endian(&be)))
            .map_err(map_db_err)
    }

    /// Point bytecode lookup served from arena code table -> attached `CodeSlab`.
    #[inline]
    pub fn get_code(&self, code_hash: &[u8; 32]) -> Option<Result<Option<Bytes>, StoreError>> {
        if self.code_entries.load(Ordering::Acquire) > 0
            && let Ok(guard) = self.codes.read()
            && let Some(val) = guard.get(code_hash)
        {
            return Some(Ok(val.clone()));
        }
        self.code_slab
            .as_ref()
            .map(|slab| slab.get(DbH256(*code_hash)).map_err(map_db_err))
    }

    /// Batched bytecode lookup served from arena code table -> attached `CodeSlab::get_batch`.
    /// Never fabricates absence on lock error.
    pub fn get_codes_batch(
        &self,
        code_hashes: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<Bytes>, StoreError>>> {
        let slab = self.code_slab.as_ref()?;
        if code_hashes.is_empty() {
            return Some(Vec::new());
        }
        if self.code_entries.load(Ordering::Acquire) == 0 {
            let hs: Vec<DbH256> = code_hashes.iter().map(|h| DbH256(*h)).collect();
            return Some(
                slab.get_batch(&hs)
                    .into_iter()
                    .map(|res| res.map_err(map_db_err))
                    .collect(),
            );
        }
        let guard = match self.codes.read() {
            Ok(g) => g,
            Err(_) => {
                return Some(
                    (0..code_hashes.len())
                        .map(|_| Err(StoreError::LockError))
                        .collect(),
                );
            }
        };
        let mut out: Vec<Result<Option<Bytes>, StoreError>> =
            (0..code_hashes.len()).map(|_| Ok(None)).collect();
        let mut miss_pos = Vec::new();
        let mut miss_hs = Vec::new();
        for (i, &h) in code_hashes.iter().enumerate() {
            if let Some(val) = guard.get(&h) {
                out[i] = Ok(val.clone());
            } else {
                miss_pos.push(i);
                miss_hs.push(DbH256(h));
            }
        }
        drop(guard);
        if !miss_hs.is_empty() {
            let fetched = slab.get_batch(&miss_hs);
            if fetched.len() != miss_pos.len() {
                return Some(
                    (0..code_hashes.len())
                        .map(|_| {
                            Err(StoreError::Custom(
                                "ethrexdb ira_arena: code batch cardinality mismatch".into(),
                            ))
                        })
                        .collect(),
                );
            }
            for (pos, res) in miss_pos.into_iter().zip(fetched) {
                out[pos] = res.map_err(map_db_err);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::block_access_list::{AccountChanges, SlotChange, StorageChange};
    use ethrex_common::{Address, U256 as CommonU256};
    use ethrexdb::{
        At, BlockId, Config, Database, EMPTY_TRIE_HASH, FlatBlockUpdate, PosixFileStore,
        U256 as DbU256, hash_address, hash_slot,
    };
    use std::sync::Barrier;
    use tempfile::tempdir;

    fn open_test_v2_db() -> (tempfile::TempDir, Arc<Database>) {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("ira_test.dat");
        let cfg = Config {
            cache_bytes: 8 * 1024 * 1024,
            checkpoint_lag: Some(8),
            async_checkpoint: false,
            ..Default::default()
        };
        let store = Arc::new(PosixFileStore::create_new(&path).expect("create store"));
        let genesis = BlockId {
            number: 0,
            hash: DbH256([0u8; 32]),
            state_root: EMPTY_TRIE_HASH,
        };
        let db = Database::create_v2(store, cfg, genesis).expect("create_v2");
        (dir, Arc::new(db))
    }

    fn mk_acct(nonce: u64, balance: u64) -> DbAccountState {
        let mut bal = [0u8; 32];
        bal[24..].copy_from_slice(&balance.to_be_bytes());
        DbAccountState {
            nonce,
            balance: DbU256(bal),
            storage_root: EMPTY_TRIE_HASH,
            code_hash: DbH256(ethrex_common::constants::EMPTY_KECCAK_HASH.0),
        }
    }

    fn mk_u256(v: u64) -> DbU256 {
        let mut be = [0u8; 32];
        be[24..].copy_from_slice(&v.to_be_bytes());
        DbU256(be)
    }

    #[allow(clippy::type_complexity)]
    fn commit_block(
        db: &Database,
        parent: BlockId,
        number: u64,
        hash_byte: u8,
        accounts: Vec<(AccountHash, Option<DbAccountState>)>,
        storage: Vec<(AccountHash, Vec<(SlotHash, Option<DbU256>)>)>,
        wiped_storages: Vec<AccountHash>,
    ) -> BlockId {
        let bh = DbH256([hash_byte; 32]);
        db.begin_v2_block_session(parent, number, bh)
            .expect("begin session")
            .finish(FlatBlockUpdate {
                parent,
                block_number: number,
                block_hash: bh,
                accounts,
                storage,
                wiped_storages,
            })
            .expect("finish block")
            .visible
            .block
    }

    #[test]
    fn ira_arena_on_off_equivalence_and_zero_pin_leaks() {
        let (_dir, db) = open_test_v2_db();
        let a1 = Address::from_low_u64_be(0x1111);
        let a2 = Address::from_low_u64_be(0x2222);
        let a_absent = Address::from_low_u64_be(0x3333);
        let ah1 = hash_address(a1.as_fixed_bytes());
        let ah2 = hash_address(a2.as_fixed_bytes());
        let ah_absent = hash_address(a_absent.as_fixed_bytes());
        let sh1 = hash_slot(&[0x01; 32]);
        let sh2 = hash_slot(&[0x02; 32]);
        let sh_absent = hash_slot(&[0x03; 32]);

        let p0 = db.head_block();
        let b1 = commit_block(
            &db,
            p0,
            1,
            1,
            vec![(ah1, Some(mk_acct(7, 1_000))), (ah2, Some(mk_acct(3, 500)))],
            vec![(
                ah1,
                vec![(sh1, Some(mk_u256(42))), (sh2, Some(mk_u256(99)))],
            )],
            vec![],
        );
        assert_eq!(b1.number, 1);

        let pins = Arc::new(IraPinMetrics::default());
        {
            let snap_direct = db.begin_read(At::Head).expect("snap direct");
            let snap_arena = db.begin_read(At::Head).expect("snap arena");
            let arena = IraReadArena::new(
                snap_arena,
                None,
                IraArenaConfig::default(),
                Arc::clone(&pins),
            );
            assert_eq!(pins.counts(), (0, 1));

            let cancel = AtomicBool::new(false);
            let installed = arena
                .prepare_primary(
                    &[ah1.0.0, ah_absent.0.0],
                    &[(ah1.0.0, sh1.0.0), (ah1.0.0, sh_absent.0.0)],
                    &[],
                    &cancel,
                )
                .expect("prepare_primary");
            assert!(installed);
            assert_eq!(pins.counts(), (1, 1));

            let batch = arena
                .prepare_mixed_batch(
                    &[ah1.0.0, ah2.0.0, ah2.0.0, ah_absent.0.0],
                    &[
                        (ah1.0.0, sh1.0.0),
                        (ah1.0.0, sh2.0.0),
                        (ah1.0.0, sh_absent.0.0),
                    ],
                    Some(&cancel),
                )
                .expect("prepare_mixed_batch")
                .expect("not cancelled");
            assert_eq!(batch.0[0].unwrap().nonce, 7);
            assert_eq!(batch.0[1].unwrap().nonce, 3);
            assert_eq!(batch.0[2].unwrap().nonce, 3);
            assert!(batch.0[3].is_none());
            assert_eq!(batch.1[0], Some(CommonU256::from(42u64)));
            assert_eq!(batch.1[1], Some(CommonU256::from(99u64)));
            assert!(batch.1[2].is_none());

            for ah in [ah1, ah2, ah_absent] {
                let got = arena.get_account(&ah.0.0).expect("arena acct");
                let want = snap_direct
                    .get_account_direct(ah)
                    .expect("direct acct")
                    .map(convert_db_account);
                assert_eq!(got, want);
            }
            for (ah, sh) in [(ah1, sh1), (ah1, sh2), (ah1, sh_absent), (ah2, sh1)] {
                let got = arena.get_storage(&ah.0.0, &sh.0.0).expect("arena slot");
                let want = snap_direct
                    .get_storage_direct(ah, sh)
                    .expect("direct slot")
                    .map(|be| CommonU256::from_big_endian(&be));
                assert_eq!(got, want);
            }

            let st = arena.stats().snapshot();
            assert!(st.primary_hits > 0);
            assert!(st.dynamic_hits > 0);
            assert!(st.keys_deduped > 0);

            arena.cancel_and_release();
            assert_eq!(pins.counts(), (0, 1));
            assert_eq!(arena.retained_counts(), (0, 0, 0));
        }
        assert_eq!(pins.counts(), (0, 0));
    }

    #[test]
    fn ira_arena_cancellation_never_fabricates_absence_and_releases_pins() {
        let (_dir, db) = open_test_v2_db();
        let a1 = Address::from_low_u64_be(0x4444);
        let ah1 = hash_address(a1.as_fixed_bytes());
        let sh1 = hash_slot(&[0x11; 32]);

        let p0 = db.head_block();
        commit_block(
            &db,
            p0,
            1,
            2,
            vec![(ah1, Some(mk_acct(9, 777)))],
            vec![(ah1, vec![(sh1, Some(mk_u256(12345)))])],
            vec![],
        );

        let pins = Arc::new(IraPinMetrics::default());
        {
            let snap = db.begin_read(At::Head).expect("snap");
            let arena = IraReadArena::new(snap, None, IraArenaConfig::default(), Arc::clone(&pins));
            let cancel = AtomicBool::new(true);

            assert!(
                !arena
                    .prepare_primary(&[ah1.0.0], &[(ah1.0.0, sh1.0.0)], &[], &cancel)
                    .unwrap()
            );
            assert_eq!(pins.counts(), (0, 1));
            assert!(
                arena
                    .prepare_mixed_batch(&[ah1.0.0], &[(ah1.0.0, sh1.0.0)], Some(&cancel))
                    .unwrap()
                    .is_none(),
                "cancelled mixed batch must return Ok(None), never fabricated absence"
            );
            assert_eq!(arena.get_account(&ah1.0.0).unwrap().unwrap().nonce, 9);
            assert_eq!(
                arena.get_storage(&ah1.0.0, &sh1.0.0).unwrap(),
                Some(CommonU256::from(12345u64))
            );

            // Prepare while uncancelled, then cancel_and_release drops prepared pin immediately.
            cancel.store(false, Ordering::Release);
            assert!(
                arena
                    .prepare_primary(&[ah1.0.0], &[(ah1.0.0, sh1.0.0)], &[], &cancel)
                    .unwrap()
            );
            assert_eq!(pins.counts(), (1, 1));
            arena.cancel_and_release();
            assert_eq!(pins.counts(), (0, 1));
            assert_eq!(arena.retained_counts(), (0, 0, 0));

            // Subsequent prepare calls on a terminally cancelled arena are rejected cleanly.
            assert!(
                !arena
                    .prepare_primary(&[ah1.0.0], &[(ah1.0.0, sh1.0.0)], &[], &cancel)
                    .unwrap()
            );
            assert_eq!(pins.counts(), (0, 1));
        }
        assert_eq!(pins.counts(), (0, 0));
    }

    #[test]
    fn ira_arena_concurrent_cancel_and_publish_barrier_stress() {
        let (_dir, db) = open_test_v2_db();
        let mut accts = Vec::new();
        let mut slots = Vec::new();
        let mut acct_writes = Vec::new();
        let mut slot_writes = Vec::new();
        for i in 1u64..=32 {
            let ah = hash_address(Address::from_low_u64_be(i).as_fixed_bytes());
            let sh = hash_slot(&mk_u256(i).0);
            acct_writes.push((ah, Some(mk_acct(i, i * 10))));
            slot_writes.push((ah, vec![(sh, Some(mk_u256(i * 100)))]));
            accts.push(ah.0.0);
            slots.push((ah.0.0, sh.0.0));
        }
        let p0 = db.head_block();
        let b1 = commit_block(&db, p0, 1, 0x44, acct_writes, slot_writes, vec![]);
        let pins = Arc::new(IraPinMetrics::default());

        for _iter in 0..32 {
            let snap = db.begin_read(At::BlockHash(b1.hash)).expect("snap");
            let arena = Arc::new(IraReadArena::new(
                snap,
                None,
                IraArenaConfig::default(),
                Arc::clone(&pins),
            ));
            let barrier = Arc::new(Barrier::new(3));
            let cancel = Arc::new(AtomicBool::new(false));

            let a1 = Arc::clone(&arena);
            let b_p = Arc::clone(&barrier);
            let c1 = Arc::clone(&cancel);
            let ac1 = accts.clone();
            let sl1 = slots.clone();
            let t_primary = std::thread::spawn(move || {
                b_p.wait();
                let _ = a1.prepare_primary(&ac1, &sl1, &[], &c1);
            });

            let a2 = Arc::clone(&arena);
            let b_m = Arc::clone(&barrier);
            let c2 = Arc::clone(&cancel);
            let ac2 = accts.clone();
            let sl2 = slots.clone();
            let t_mixed = std::thread::spawn(move || {
                b_m.wait();
                let _ = a2.prepare_mixed_batch(&ac2, &sl2, Some(&c2));
            });

            barrier.wait();
            cancel.store(true, Ordering::Release);
            arena.cancel_and_release();

            t_primary.join().expect("primary join");
            t_mixed.join().expect("mixed join");

            // After cancel_and_release + all racing publishers joined, ZERO prepared pins and
            // ZERO retained entries may survive.
            assert_eq!(pins.active_prepared(), 0);
            assert_eq!(arena.retained_counts(), (0, 0, 0));
            drop(arena);
            assert_eq!(pins.counts(), (0, 0));
        }
    }

    #[test]
    fn ira_arena_selfdestruct_wipe_recreate_and_reorg_isolation() {
        let (_dir, db) = open_test_v2_db();
        let contract = Address::from_low_u64_be(0x5555);
        let missing_owner = Address::from_low_u64_be(0xBEEF);
        let ah = hash_address(contract.as_fixed_bytes());
        let ah_missing = hash_address(missing_owner.as_fixed_bytes());
        let sh_old = hash_slot(&[0xAA; 32]);
        let sh_new = hash_slot(&[0xBB; 32]);

        let p0 = db.head_block();
        let b1 = commit_block(
            &db,
            p0,
            1,
            0x10,
            vec![(ah, Some(mk_acct(1, 100)))],
            vec![(ah, vec![(sh_old, Some(mk_u256(777)))])],
            vec![],
        );

        let pins = Arc::new(IraPinMetrics::default());
        let cancel = AtomicBool::new(false);
        let arena_b1 = IraReadArena::new(
            db.begin_read(At::BlockHash(b1.hash)).unwrap(),
            None,
            IraArenaConfig::default(),
            Arc::clone(&pins),
        );
        arena_b1
            .prepare_primary(&[ah.0.0], &[(ah.0.0, sh_old.0.0)], &[], &cancel)
            .unwrap();

        // Block 2: SELFDESTRUCT wipe + recreate with ONLY sh_new = 888
        let _b2 = commit_block(
            &db,
            b1,
            2,
            0x20,
            vec![(ah, Some(mk_acct(1, 200)))],
            vec![(ah, vec![(sh_new, Some(mk_u256(888)))])],
            vec![ah],
        );

        // Primary path on Block 2 must NOT leak sh_old.
        let arena_b2 = IraReadArena::new(
            db.begin_read(At::Head).unwrap(),
            None,
            IraArenaConfig::default(),
            Arc::clone(&pins),
        );
        arena_b2
            .prepare_primary(
                &[ah.0.0],
                &[(ah.0.0, sh_old.0.0), (ah.0.0, sh_new.0.0)],
                &[],
                &cancel,
            )
            .unwrap();
        assert_eq!(arena_b2.get_storage(&ah.0.0, &sh_old.0.0).unwrap(), None);
        assert_eq!(
            arena_b2.get_storage(&ah.0.0, &sh_new.0.0).unwrap(),
            Some(CommonU256::from(888u64))
        );

        // Dynamic mixed publication path on Block 2 also isolates wiped & missing owners cleanly.
        {
            let arena_b2_dyn = IraReadArena::new(
                db.begin_read(At::Head).unwrap(),
                None,
                IraArenaConfig::default(),
                Arc::clone(&pins),
            );
            let res = arena_b2_dyn
                .prepare_mixed_batch(
                    &[ah.0.0, ah_missing.0.0],
                    &[
                        (ah.0.0, sh_old.0.0),
                        (ah.0.0, sh_new.0.0),
                        (ah_missing.0.0, sh_old.0.0),
                    ],
                    Some(&cancel),
                )
                .unwrap()
                .unwrap();
            assert_eq!(res.0[0].unwrap().balance, CommonU256::from(200u64));
            assert!(res.0[1].is_none());
            assert_eq!(
                res.1[0], None,
                "pre-wipe slot must NOT leak via dynamic mixed batch"
            );
            assert_eq!(res.1[1], Some(CommonU256::from(888u64)));
            assert_eq!(res.1[2], None, "missing owner slot must be None");
            assert_eq!(
                arena_b2_dyn.get_storage(&ah.0.0, &sh_old.0.0).unwrap(),
                None
            );
            assert_eq!(
                arena_b2_dyn.get_storage(&ah.0.0, &sh_new.0.0).unwrap(),
                Some(CommonU256::from(888u64))
            );
        }

        // Snapshot pinned on Block 1 still sees pre-wipe sh_old = 777.
        assert_eq!(
            arena_b1.get_storage(&ah.0.0, &sh_old.0.0).unwrap(),
            Some(CommonU256::from(777u64))
        );

        // Reorg rollback to b1.
        arena_b2.cancel_and_release();
        drop(arena_b2);
        db.rollback_to_block(b1).expect("rollback to b1");

        let arena_reorg = IraReadArena::new(
            db.begin_read(At::Head).unwrap(),
            None,
            IraArenaConfig::default(),
            Arc::clone(&pins),
        );
        arena_reorg
            .prepare_primary(
                &[ah.0.0],
                &[(ah.0.0, sh_old.0.0), (ah.0.0, sh_new.0.0)],
                &[],
                &cancel,
            )
            .unwrap();
        assert_eq!(
            arena_reorg.get_storage(&ah.0.0, &sh_old.0.0).unwrap(),
            Some(CommonU256::from(777u64))
        );
        assert_eq!(arena_reorg.get_storage(&ah.0.0, &sh_new.0.0).unwrap(), None);

        drop(arena_b1);
        drop(arena_reorg);
        assert_eq!(pins.counts(), (0, 0));
    }

    #[test]
    fn ira_arena_from_bal_and_aggregate_budget_cap() {
        let (_dir, db) = open_test_v2_db();
        let mut acct_writes = Vec::new();
        let mut slot_writes = Vec::new();
        let mut bal_accounts = Vec::new();
        for i in 1u64..=10 {
            let addr = Address::from_low_u64_be(i);
            let ah = hash_address(addr.as_fixed_bytes());
            let slot_u256 = CommonU256::from(i);
            let sh = hash_slot(&slot_u256.to_big_endian());
            acct_writes.push((ah, Some(mk_acct(i, i * 100))));
            slot_writes.push((ah, vec![(sh, Some(mk_u256(i * 10)))]));
            let mut sc = SlotChange::new(slot_u256);
            sc.slot_changes
                .push(StorageChange::new(1, CommonU256::from(i * 10 + 1)));
            let mut ac = AccountChanges::new(addr);
            ac.storage_reads.push(slot_u256);
            ac.storage_changes.push(sc);
            bal_accounts.push(ac);
        }
        let p0 = db.head_block();
        commit_block(&db, p0, 1, 0x55, acct_writes, slot_writes, vec![]);
        let bal = BlockAccessList::from_accounts(bal_accounts);

        let pins = Arc::new(IraPinMetrics::default());
        let cancel = AtomicBool::new(false);
        let tiny_cfg = IraArenaConfig {
            max_keys: 4,
            max_bytes: 4 * APPROX_ACCOUNT_ENTRY_BYTES,
            max_codes: 0,
            batch_chunk: 2,
            ..IraArenaConfig::default()
        };
        {
            let (arena, fully_covered) = IraReadArena::from_bal(
                db.begin_read(At::Head).unwrap(),
                None,
                &bal,
                tiny_cfg,
                &cancel,
                Arc::clone(&pins),
            )
            .expect("from_bal");
            // Budget capped -> fully_covered MUST be false so BAL caller falls back.
            assert!(!fully_covered);
            assert!(arena.stats().snapshot().budget_capped_keys > 0);
            assert!(arena.retained_counts().0 <= tiny_cfg.max_keys);
            assert!(arena.retained_counts().1 <= tiny_cfg.max_bytes);

            // Subsequent dynamic mixed batch MUST NOT exceed aggregate max_keys = 4!
            let extra_accts: Vec<[u8; 32]> = (5u64..=10)
                .map(|i| {
                    hash_address(Address::from_low_u64_be(i).as_fixed_bytes())
                        .0
                        .0
                })
                .collect();
            let extra_slots: Vec<([u8; 32], [u8; 32])> = (5u64..=10)
                .map(|i| {
                    (
                        hash_address(Address::from_low_u64_be(i).as_fixed_bytes())
                            .0
                            .0,
                        hash_slot(&CommonU256::from(i).to_big_endian()).0.0,
                    )
                })
                .collect();
            let mixed = arena
                .prepare_mixed_batch(&extra_accts, &extra_slots, Some(&cancel))
                .expect("mixed")
                .expect("not cancelled");
            assert_eq!(mixed.0[0].map(|a| a.nonce), Some(5));
            assert_eq!(mixed.1[0], Some(CommonU256::from(50u64)));
            let (rk, rb, rc) = arena.retained_counts();
            assert!(
                rk <= tiny_cfg.max_keys,
                "retained_keys {rk} > {}",
                tiny_cfg.max_keys
            );
            assert!(
                rb <= tiny_cfg.max_bytes,
                "retained_bytes {rb} > {}",
                tiny_cfg.max_bytes
            );
            assert_eq!(rc, 0);

            let ah10 = hash_address(Address::from_low_u64_be(10).as_fixed_bytes());
            assert_eq!(arena.get_account(&ah10.0.0).unwrap().unwrap().nonce, 10);
        }
        assert_eq!(pins.counts(), (0, 0));
    }

    #[test]
    fn ira_arena_kill_switch_env_parser() {
        assert!(parse_ira_arena_enabled_value(None));
        assert!(parse_ira_arena_enabled_value(Some("1")));
        assert!(parse_ira_arena_enabled_value(Some("true")));
        assert!(parse_ira_arena_enabled_value(Some("on")));
        assert!(!parse_ira_arena_enabled_value(Some("0")));
        assert!(!parse_ira_arena_enabled_value(Some(" 0 ")));
        assert!(!parse_ira_arena_enabled_value(Some("false")));
        assert!(!parse_ira_arena_enabled_value(Some("FALSE")));
        assert!(!parse_ira_arena_enabled_value(Some("off")));
        assert!(!parse_ira_arena_enabled_value(Some("OFF")));
    }

    #[test]
    fn ira_arena_singleflight_coalesces_publishes_and_never_deadlocks() {
        let (_dir, db) = open_test_v2_db();
        let ah = hash_address(Address::from_low_u64_be(42).as_fixed_bytes());
        let sh = hash_slot(&CommonU256::from(7u64).to_big_endian());
        let p0 = db.head_block();
        commit_block(
            &db,
            p0,
            1,
            0x77,
            vec![(ah, Some(mk_acct(9, 900)))],
            vec![(ah, vec![(sh, Some(mk_u256(12345)))])],
            vec![],
        );

        let pins = Arc::new(IraPinMetrics::default());

        // 1. Coalescing hit: reader collides with an in-flight registration, waits until publisher
        //    publishes + drops guard, and observes a single-flight dynamic hit with exact values.
        {
            let cfg = IraArenaConfig {
                inflight_wait_timeout: Duration::from_millis(200),
                ..IraArenaConfig::default()
            };
            let arena = Arc::new(IraReadArena::new(
                db.begin_read(At::Head).unwrap(),
                None,
                cfg,
                Arc::clone(&pins),
            ));
            let guard = arena
                .register_inflight(&[ah], &[(ah, sh)])
                .expect("inflight guard");
            let wave = Arc::clone(&guard.wave);
            assert_eq!(arena.inflight_entries.load(Ordering::Acquire), 2);

            let arena_r = Arc::clone(&arena);
            let reader = std::thread::spawn(move || {
                let acct = arena_r.get_account(&ah.0.0).expect("get_account").unwrap();
                let slot = arena_r
                    .get_storage(&ah.0.0, &sh.0.0)
                    .expect("get_storage")
                    .unwrap();
                (acct, slot)
            });

            // Deterministically wait until the reader actually enters `wait_bounded`.
            let spin_deadline = Instant::now() + Duration::from_secs(2);
            while wave.waiters_entered.load(Ordering::Acquire) == 0 {
                assert!(
                    Instant::now() < spin_deadline,
                    "reader did not enter wait_bounded"
                );
                std::thread::yield_now();
            }
            // Publish results BEFORE dropping guard (exact production ordering).
            arena.publish_dynamic(
                &[ah],
                &[Some(convert_db_account(mk_acct(9, 900)))],
                &[(ah, sh)],
                &[Some(CommonU256::from(12345u64))],
            );
            drop(guard);
            assert_eq!(arena.inflight_entries.load(Ordering::Acquire), 0);

            let (acct, slot) = reader.join().expect("reader join");
            assert_eq!(acct.nonce, 9);
            assert_eq!(acct.balance, CommonU256::from(900u64));
            assert_eq!(slot, CommonU256::from(12345u64));
            let st = arena.stats().snapshot();
            assert!(
                st.singleflight_hits >= 1,
                "expected >=1 singleflight hit, got {st:?}"
            );
            assert_eq!(st.singleflight_timeouts, 0);
        }

        // 2. Bounded timeout fallback: if a wave never completes in time, reader MUST NOT deadlock
        //    and MUST fall back conservatively to `base_snap` (never fabricating `None`).
        {
            let cfg = IraArenaConfig {
                inflight_wait_timeout: Duration::from_millis(5),
                ..IraArenaConfig::default()
            };
            let arena = Arc::new(IraReadArena::new(
                db.begin_read(At::Head).unwrap(),
                None,
                cfg,
                Arc::clone(&pins),
            ));
            let guard = arena
                .register_inflight(&[ah], &[(ah, sh)])
                .expect("inflight guard");
            let acct = arena
                .get_account(&ah.0.0)
                .expect("fallback get_account")
                .expect("must not fabricate None on timeout");
            assert_eq!(acct.nonce, 9);
            let slot = arena
                .get_storage(&ah.0.0, &sh.0.0)
                .expect("fallback get_storage")
                .expect("must not fabricate None on timeout");
            assert_eq!(slot, CommonU256::from(12345u64));
            let st = arena.stats().snapshot();
            assert_eq!(st.singleflight_timeouts, 2);
            drop(guard);
            assert_eq!(arena.inflight_entries.load(Ordering::Acquire), 0);
        }

        // 3. Cancellation wakes blocked readers immediately and leaves zero leaked entries/pins.
        {
            let cfg = IraArenaConfig {
                inflight_wait_timeout: Duration::from_secs(5),
                ..IraArenaConfig::default()
            };
            let arena = Arc::new(IraReadArena::new(
                db.begin_read(At::Head).unwrap(),
                None,
                cfg,
                Arc::clone(&pins),
            ));
            let guard = arena
                .register_inflight(&[ah], &[(ah, sh)])
                .expect("inflight guard");
            let wave = Arc::clone(&guard.wave);
            let arena_r = Arc::clone(&arena);
            let reader = std::thread::spawn(move || {
                let t0 = Instant::now();
                let val = arena_r
                    .get_storage(&ah.0.0, &sh.0.0)
                    .expect("get_storage after cancel")
                    .expect("must fall back to base_snap on cancel");
                (val, t0.elapsed())
            });
            let spin_deadline = Instant::now() + Duration::from_secs(2);
            while wave.waiters_entered.load(Ordering::Acquire) == 0 {
                assert!(
                    Instant::now() < spin_deadline,
                    "reader did not enter wait_bounded before cancel"
                );
                std::thread::yield_now();
            }
            arena.cancel_and_release();
            assert_eq!(arena.inflight_entries.load(Ordering::Acquire), 0);
            let (val, elapsed) = reader.join().expect("reader join");
            assert_eq!(val, CommonU256::from(12345u64));
            assert!(
                elapsed < Duration::from_secs(1),
                "cancel_and_release must wake waiter immediately (took {elapsed:?})"
            );
            // Dropping guard after cancel_and_release must not underflow `inflight_entries`.
            drop(guard);
            assert_eq!(arena.inflight_entries.load(Ordering::Acquire), 0);
            // New registrations after cancel are rejected.
            assert!(arena.register_inflight(&[ah], &[]).is_none());
        }

        // 4. Panic unwind safety: a panicking feeder thread drops `InFlightGuard` and wakes waiters.
        {
            let cfg = IraArenaConfig {
                inflight_wait_timeout: Duration::from_secs(5),
                ..IraArenaConfig::default()
            };
            let arena = Arc::new(IraReadArena::new(
                db.begin_read(At::Head).unwrap(),
                None,
                cfg,
                Arc::clone(&pins),
            ));
            let arena_f = Arc::clone(&arena);
            let ready = Arc::new(Barrier::new(2));
            let ready_f = Arc::clone(&ready);
            let feeder = std::thread::spawn(move || {
                let guard = arena_f
                    .register_inflight(&[ah], &[])
                    .expect("inflight guard");
                let wave = Arc::clone(&guard.wave);
                ready_f.wait();
                let spin_deadline = Instant::now() + Duration::from_secs(2);
                while wave.waiters_entered.load(Ordering::Acquire) == 0 {
                    assert!(
                        Instant::now() < spin_deadline,
                        "reader did not enter wait_bounded before panic"
                    );
                    std::thread::yield_now();
                }
                panic!("simulated feeder panic");
            });
            ready.wait();
            let t0 = Instant::now();
            let acct = arena
                .get_account(&ah.0.0)
                .expect("get_account after feeder panic")
                .expect("must fall back to base_snap after feeder panic");
            assert_eq!(acct.nonce, 9);
            assert!(
                t0.elapsed() < Duration::from_secs(1),
                "feeder panic unwind must wake waiter immediately"
            );
            let err = feeder.join().expect_err("feeder must panic");
            let msg = err
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| err.downcast_ref::<String>().map(String::as_str));
            assert_eq!(msg, Some("simulated feeder panic"));
            assert_eq!(arena.inflight_entries.load(Ordering::Acquire), 0);
        }

        assert_eq!(pins.counts(), (0, 0));
    }
}
