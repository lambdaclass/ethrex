//! Parallel 16-shard storage & account ingestion pipelines for Snap/1 sync.
//!
//! Solves two P0 bottlenecks directly:
//! - **P0 #3 (Parallel Partitioned Storage Writers)**: Replaces the serialized
//!   single capacity-1 storage writer with 16 account-hash-partitioned writers
//!   (top nibble `0x0..=0xF`), each backed by a bounded queue of depth 32,
//!   strictly preserving per-account FIFO ordering while writing 16 shards in
//!   parallel.
//! - **P0 #2 + P1 (Direct Flat Storage Ingestion & Unchanged-Root Reuse)**:
//!   On EthrexDB (`is_inline_merkle_v2()`), verifies ranges with `verify_range`
//!   (zero intermediate `TrieNode` allocation or `RangeBoundaries` staging),
//!   shares verified slot slices via `Arc<[(H256, U256)]>` across shared-root
//!   owners without cloning, writes directly to [`SnapFlatStaging`], and tracks
//!   `verified_storage_roots` so unchanged contracts are never re-downloaded
//!   across pivot updates.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ethrex_common::types::{AccountState, BlockHeader};
use ethrex_common::{BigEndianHash, H256, U256};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::Store;
use ethrex_storage::store::StorageUpdates;
use ethrex_trie::{TrieNode, verify_range};
use indexmap::IndexMap;
use rayon::iter::{IntoParallelIterator as _, IntoParallelRefIterator as _, ParallelIterator as _};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, info, trace, warn};

use crate::metrics::{CurrentStepValue, METRICS};
use crate::peer_handler::PeerHandler;
use crate::peer_table::{PeerTableServerProtocol as _, RequestPermit};
use crate::rlpx::connection::server::PeerConnection;
use crate::rlpx::message::Message as RLPxMessage;
use crate::rlpx::p2p::SUPPORTED_SNAP_CAPABILITIES;
use crate::rlpx::snap::{GetStorageRanges, StorageRanges};
use crate::snap::client::{
    VerifyFailure, WorkerOutcome, record_worker_feedback, send_hedged_snap_request,
};
use crate::snap::constants::{ACCOUNT_RANGE_CHUNK_COUNT, HASH_MAX, STORAGE_BATCH_SIZE};
use crate::snap::peer_scheduler::{
    MAX_ADAPTIVE_STORAGE_BATCH, PeerRequestTuning, SnapInFlightGuard, SnapSlotReservation,
};
use crate::snap::stall_probe::{StallProbe, Wait};
use crate::snap::telemetry::SNAP_TELEMETRY;
use crate::snap::telemetry::WIRE_BYTES;
use crate::snap::{SnapError, encodable_to_proof};
use crate::sync::flat_staging::{
    AccountShardReaderCache, SHARD_COUNT, SnapFlatStaging, StreamingV6BulkCoordinator,
    shard_for_account,
};
use crate::sync::verified_roots::VerifiedStorageRoots;
use crate::sync::{
    AccountStorageRoots, SyncError, block_is_stale, calculate_staleness_timestamp,
    snap_cycle_barrier,
};
use crate::utils::current_unix_time;

/// Bounded per-shard channel depth for non-byte-budgeted RocksDB/in-memory trie storage writers
/// (kept at 64 so trie-node buffering stays strictly bounded).
pub const WRITER_SHARD_QUEUE_DEPTH: usize = 64;

/// Bounded per-shard channel depth for byte-budgeted flat storage writers (16 shards × 192,
/// independently byte-capped to `MAX_STORAGE_WRITER_QUEUE_PAYLOAD_KIB = 256 MiB`).
const FLAT_WRITER_SHARD_QUEUE_DEPTH: usize = 192;

/// Bounded per-shard channel depth for flat account writers (16 shards × 4, independently
/// byte-capped to `MAX_ACCOUNT_WRITER_QUEUE_KIB = 64 MiB`, P1-2).
const ACCOUNT_WRITER_SHARD_QUEUE_DEPTH: usize = 4;

/// Aggregate RAM ceiling (in KiB) for queued account batches across all 16 account shard writer
/// channels (`64 MiB`).
const MAX_ACCOUNT_WRITER_QUEUE_KIB: usize = 64 * 1024;

/// Number of flat account entries buffered per shard before flushing a sorted segment (~9 MiB).
const ACCOUNT_SHARD_FLUSH_ENTRIES: usize = 65_536;

/// Number of flat storage slots buffered per shard before flushing a sorted segment (`18.0 MiB`
/// exact capacity via `reserve_exact` + chunked ingestion — never doubles; `16 * 18 = 288 MiB`).
/// Halves bulk segment flush count and tiered compaction pressure versus 98,304-slot runs while
/// keeping `ParallelFlatStorageWriters` unblocked at 2M+ slots/s.
const STORAGE_SHARD_FLUSH_SLOTS: usize = 196_608;

/// Maximum queued replacement-account tombstones per shard before triggering a flush
/// (`16 * (131,072 buf_accounts + 8,192 pending_replaces) * 33 B ≈ 70 MiB` logical HashSet table
/// capacity across all 16 shards, freed via `HashSet::new()` / `std::mem::take` on every flush).
const MAX_STORAGE_SHARD_PENDING_REPLACES: usize = 4_096;

/// Aggregate logical RAM ceiling (in KiB) for unique queued `Arc<[(H256, U256)]>` payloads across
/// all 16 shard writer channels (`256 MiB`). Charged once per shared-root `Arc` (preserving
/// deduplication) to eliminate writer-queue backpressure across 224 concurrent network workers
/// while keeping queued payload memory strictly bounded.
const MAX_STORAGE_WRITER_QUEUE_PAYLOAD_KIB: usize = 256 * 1024;

/// Aggregate logical RAM ceiling (in KiB) across all concurrent in-flight storage shard flush
/// vectors, optional `sort_by` stable-sort scratch (1× for unique zero-alloc `sort_unstable_by`,
/// 2× when duplicates require stable `sort_by`), 1 MiB write buffers, and replacement scratch
/// (`384 MiB`, allowing all 16 shards to flush 18 MiB unique runs simultaneously!).
const MAX_STORAGE_WRITER_INFLIGHT_FLUSH_KIB: usize = 384 * 1024;

/// Target actual eligible snap peer request slots reserved for concurrent `GetAccountRange`
/// traffic when speculative `EarlyFlatStoragePipeline` dispatches background storage batches
/// (keeps `>= 12` free when total eligible capacity `>= 24`, half of real eligible slots for
/// degraded pools of `2..=23` slots, and yields to starved primary callers on 1-slot pools).
const EARLY_STORAGE_ACCOUNT_RESERVED_SLOTS: usize = 12;

/// Number of trie nodes buffered per shard before issuing a RocksDB/Store write batch.
const TRIE_SHARD_FLUSH_NODES: usize = 20_000;

/// Emit a stall diagnostic warning if zero slots arrive for longer than this duration.
const STORAGE_STALL_WARN_SECS: u64 = 10;

/// Failure-handling mode for [`stream_storage_ranges_flat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageRangeDeferralMode {
    /// Strict fresh-pivot mode: invalid proofs penalize the peer and never defer accounts.
    StrictFreshRoots,
    /// Initial bulk download after pre-storage state heal: queued roots are verified fresh for the
    /// current pivot (so invalid proofs penalize the peer and mass-stale cohort sweeps are
    /// disabled, while individual repeatedly failing accounts bisect and defer cleanly), WITHOUT
    /// allocating a 29M-account `progressed_accounts` tracking set.
    FreshRootsInitialBulk,
    /// Post-state-heal fresh-pivot retry mode: like [`Self::FreshRootsInitialBulk`], plus
    /// per-account `progressed_accounts` tracking for bounded post-healing retry cohorts.
    FreshRootsBoundedDeferral,
    /// Refreshed-pivot stale-root mode: queued roots may belong to an older pivot, so proof
    /// failures are classified as `VerifyFailure::StaleRootMismatch` (no peer penalty) and both
    /// single-account and mass-stale cohort deferrals are active.
    StalePivotRoots,
}

impl StorageRangeDeferralMode {
    #[inline]
    fn allow_bounded_deferral(self) -> bool {
        !matches!(self, Self::StrictFreshRoots)
    }

    #[inline]
    fn roots_may_be_stale(self) -> bool {
        matches!(self, Self::StalePivotRoots)
    }
}

/// Identifies which accounts passed to [`stream_storage_ranges_flat`] are **proven** to have
/// zero prior staged storage slots on disk or in overlay before this round starts.
///
/// Only accounts inside this scope (and starting from empty intervals with zero pre-existing
/// healing state) may bypass a post-download `build_storage_hash_index` re-scan when a
/// multi-interval contract completes every contiguous verified range covering `[0x00..=0xff]`
/// against a single `storage_root` on one pivot.
#[derive(Debug, Clone, Copy)]
pub enum CleanEmptyScope<'a> {
    /// No accounts are guaranteed empty (e.g., resumed staging or retry rounds).
    None,
    /// Fresh empty staging where every account starts with zero staged storage (subject to
    /// `AccountStorageRoots` persisted-storage and verified-root provenance guards).
    All,
    /// Only the explicitly listed accounts were proven empty (via `!account_has_any_storage_cached`
    /// or `clear_escalated_storage_accounts` in this sync generation with zero subsequent writes).
    Only(&'a HashSet<H256>),
}

impl CleanEmptyScope<'_> {
    #[inline]
    pub fn is_clean_empty(&self, account: H256) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Only(empty) => empty.contains(&account),
        }
    }
}

/// Aggregate phase timing & throughput counters for storage download/ingestion.
#[derive(Debug, Default, Clone)]
pub struct StorageIngestStats {
    pub slots_downloaded: u64,
    pub accounts_completed: u64,
    pub accounts_reused: u64,
    pub accounts_deferred_stale_root: u64,
    /// Multi-interval contracts proven empty before this round that completed all `[0x00..=0xff]`
    /// intervals cleanly and were promoted straight to `verified_storage_roots` (skipping redundant
    /// full-contract `build_storage_hash_index` re-scans).
    pub clean_multi_interval_verified: u64,
    /// Accounts that were individually dispatched and explicitly deferred after repeated
    /// consecutive empty/timeout/proof-mismatch failures with zero verified progress (excludes
    /// untouched accounts swept by mass-stale or left behind when the pivot went stale).
    pub dispatched_failed_accounts: HashSet<H256>,
    /// Accounts that received at least one verified storage range or verified empty interval
    /// during this round (used to distinguish genuine progress from unservable roots).
    pub progressed_accounts: HashSet<H256>,
    /// Accounts that received a partial (non-complete-range) storage write during this round and
    /// therefore may hold incomplete staged slots on disk if the round stops before completion.
    pub touched_accounts: HashSet<H256>,
    pub wait_peer_ms: u64,
    pub verify_cpu_ms: u64,
    pub disk_write_ms: u64,
    pub elapsed_ms: u64,
    pub pivot_went_stale: bool,
    /// Set to `true` when `healed_accounts` reached `MAX_BULK_HEALED_CAP` while unscanned
    /// accounts remain on disk so the caller immediately drains a bounded healing pass before
    /// resuming the disk cursor (prevents recovery-set saturation stalls, P1-1).
    pub needs_healing_flush: bool,
    /// Set to `true` when overlapped `anchored_history` failed/closed while Bulk Storage was
    /// running concurrently so the caller aborts immediately without activating state.
    pub history_failed: bool,
    /// Set to `true` when overlapped `anchored_history` just finished while the current pivot
    /// already exceeded the proactive pre-storage refresh age and bulk work remains, so the
    /// caller can proactively refresh to a fresh `0s`-old pivot before streaming EthrexDB v6
    /// shards.
    pub history_ready_for_proactive_refresh: bool,
    /// Set to `true` when the pivot had that age, but the rest is projected to finish on it.
    pub kept_aged_pivot: bool,
    /// Remaining work when the round stopped early because storage was projected to
    /// outlive the current pivot but to fit on a refreshed one.
    pub projected_pivot_overrun: Option<Duration>,
}

/// Share of contract storage in the bytes received since `start`, see
/// [`WireBytes::storage_and_all`](crate::snap::telemetry::WireBytes::storage_and_all).
#[allow(clippy::as_conversions)]
fn storage_share(start: (u64, u64)) -> f64 {
    let (storage, all) = WIRE_BYTES.storage_and_all();
    let all = all.saturating_sub(start.1);
    if all == 0 {
        return 1.0;
    }
    (storage.saturating_sub(start.0) as f64 / all as f64).clamp(0.1, 1.0)
}

/// Outcome of polling an overlapped [`PendingHistoryBridge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingHistoryPoll {
    /// Overlapped `anchored_history` is still running.
    Pending,
    /// Overlapped `anchored_history` just finished on this poll and was installed.
    JustCompleted,
    /// Overlapped `anchored_history` was already installed before this poll.
    AlreadyReady,
    /// Overlapped `anchored_history` failed/closed before delivering headers.
    Failed,
}

/// Share of the storage after which no more bytecodes are downloaded beside it. On Mainnet about half of
/// them are left then, which is what the link can carry while the last shards are built.
const CODES_HELD_FROM: f64 = 0.5;

/// Non-blocking bridge allowing Bulk Storage to run concurrently with `anchored_history`
/// (`0..pivot` historical headers) while installing the complete [`AnchoredHistoryResult`]
/// (hashes + verified contiguity metadata, P1-2) once headers arrive — or aborting Bulk Storage if
/// header download fails.
pub struct PendingHistoryBridge<'a> {
    rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<crate::sync::snap_sync::AnchoredHistoryResult>,
    >,
    block_sync_state: &'a mut crate::sync::snap_sync::SnapBlockSyncState,
    break_on_ready_if_proactive: bool,
    break_on_projected_overrun: bool,
}

impl<'a> PendingHistoryBridge<'a> {
    pub fn new(
        rx: &'a mut Option<
            tokio::sync::oneshot::Receiver<crate::sync::snap_sync::AnchoredHistoryResult>,
        >,
        block_sync_state: &'a mut crate::sync::snap_sync::SnapBlockSyncState,
    ) -> Self {
        Self {
            rx,
            block_sync_state,
            break_on_ready_if_proactive: false,
            break_on_projected_overrun: false,
        }
    }

    /// When enabled, breaking out of a bulk storage round as soon as `anchored_history` completes
    /// lets the caller proactively refresh an aging pivot (`>= 420s`) before opening or filling
    /// an overlapped EthrexDB v6 bulk-load session.
    pub fn with_break_on_ready_if_proactive(mut self, enabled: bool) -> Self {
        self.break_on_ready_if_proactive = enabled;
        self
    }

    /// When enabled, a bulk storage round stops as soon as it is projected to outlive its pivot
    /// while the rest would fit on a refreshed one (see `projected_pivot_overrun`).
    pub fn with_break_on_projected_overrun(mut self, enabled: bool) -> Self {
        self.break_on_projected_overrun = enabled;
        self
    }

    pub fn break_on_ready_if_proactive(&self) -> bool {
        self.break_on_ready_if_proactive
    }

    /// Poll `anchored_history` non-blockingly, distinguishing the one-shot completion transition
    /// (`JustCompleted`) from already-installed (`AlreadyReady`) and failed (`Failed`) states.
    pub fn poll_status(&mut self) -> PendingHistoryPoll {
        let Some(rx) = self.rx.as_mut() else {
            return PendingHistoryPoll::AlreadyReady;
        };
        match rx.try_recv() {
            Ok(hist) => {
                self.block_sync_state.install_anchored_history(hist);
                *self.rx = None;
                PendingHistoryPoll::JustCompleted
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => PendingHistoryPoll::Pending,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                *self.rx = None;
                PendingHistoryPoll::Failed
            }
        }
    }

    /// Poll `anchored_history` non-blockingly. Returns `true` if headers are still pending or
    /// already arrived cleanly; returns `false` if the header task failed/closed.
    pub fn poll_nonblocking(&mut self) -> bool {
        !matches!(self.poll_status(), PendingHistoryPoll::Failed)
    }
}

// =============================================================================
// PARALLEL 16-SHARD FLAT ACCOUNT WRITERS (ETHREXDB PATH)
// =============================================================================

type AccountShardSender =
    mpsc::Sender<(Vec<(H256, AccountState)>, tokio::sync::OwnedSemaphorePermit)>;

/// 16 parallel account shard writers feeding [`SnapFlatStaging`] directly during
/// account-range download (zero RocksDB SSTs or temporary account DBs).
pub struct ParallelFlatAccountWriters {
    senders: [Option<AccountShardSender>; SHARD_COUNT],
    handles: Vec<JoinHandle<Result<(), SyncError>>>,
    cancelled: Arc<AtomicBool>,
    disk_write_us: Arc<AtomicU64>,
    queue_depth: Arc<AtomicUsize>,
    queue_budget: Arc<tokio::sync::Semaphore>,
}

impl Drop for ParallelFlatAccountWriters {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        for slot in &mut self.senders {
            let _ = slot.take();
        }
    }
}

impl ParallelFlatAccountWriters {
    pub async fn spawn(staging: Arc<SnapFlatStaging>) -> Self {
        let barrier = snap_cycle_barrier(staging.root_dir().parent().unwrap_or(staging.root_dir()));
        let shared_cycle_guard = Arc::new(barrier.read_owned().await);
        let cancelled = Arc::new(AtomicBool::new(false));
        let disk_write_us = Arc::new(AtomicU64::new(0));
        let queue_depth = Arc::new(AtomicUsize::new(0));
        let queue_budget = Arc::new(tokio::sync::Semaphore::new(MAX_ACCOUNT_WRITER_QUEUE_KIB));
        let mut senders: [Option<AccountShardSender>; SHARD_COUNT] = Default::default();
        let mut handles = Vec::with_capacity(SHARD_COUNT);

        for (shard, slot) in senders.iter_mut().enumerate() {
            let cycle_guard = Arc::clone(&shared_cycle_guard);
            let (tx, mut rx) = mpsc::channel::<(
                Vec<(H256, AccountState)>,
                tokio::sync::OwnedSemaphorePermit,
            )>(ACCOUNT_WRITER_SHARD_QUEUE_DEPTH);
            *slot = Some(tx);
            let staging = staging.clone();
            let cancelled = cancelled.clone();
            let disk_us = disk_write_us.clone();
            let qdepth = queue_depth.clone();
            handles.push(tokio::spawn(async move {
                let _cycle_guard = cycle_guard;
                let mut buf: Vec<(H256, AccountState)> =
                    Vec::with_capacity(ACCOUNT_SHARD_FLUSH_ENTRIES);
                let mut prev_flush: Option<JoinHandle<Result<(), SyncError>>> = None;
                while let Some((mut batch, _permit)) = rx.recv().await {
                    qdepth.fetch_sub(1, Ordering::Relaxed);
                    if cancelled.load(Ordering::Acquire) {
                        buf.clear();
                        break;
                    }
                    // P2-1: Chunk ingestion at `ACCOUNT_SHARD_FLUSH_ENTRIES` so `buf` never
                    // doubles past its exact 65,536-entry capacity (~9 MiB/shard).
                    let mut drain_iter = batch.drain(..);
                    loop {
                        let space = ACCOUNT_SHARD_FLUSH_ENTRIES.saturating_sub(buf.len());
                        if space > 0 {
                            buf.extend(drain_iter.by_ref().take(space));
                        }
                        if buf.len() < ACCOUNT_SHARD_FLUSH_ENTRIES {
                            break;
                        }
                        if let Some(handle) = prev_flush.take() {
                            handle.await??;
                        }
                        let mut next_buf = Vec::new();
                        next_buf.reserve_exact(ACCOUNT_SHARD_FLUSH_ENTRIES);
                        let to_flush = std::mem::replace(&mut buf, next_buf);
                        let st = staging.clone();
                        let dus = disk_us.clone();
                        prev_flush = Some(tokio::task::spawn_blocking(
                            move || -> Result<(), SyncError> {
                                let t0 = Instant::now();
                                st.write_account_batch(shard, to_flush)?;
                                let elapsed = t0.elapsed();
                                dus.fetch_add(
                                    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                                    Ordering::Relaxed,
                                );
                                SNAP_TELEMETRY.record_disk_write(elapsed);
                                Ok(())
                            },
                        ));
                    }
                    drop(drain_iter);
                    drop(_permit);
                }
                if let Some(handle) = prev_flush.take() {
                    handle.await??;
                }
                if !buf.is_empty() && !cancelled.load(Ordering::Acquire) {
                    let st = staging.clone();
                    let dus = disk_us.clone();
                    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
                        let t0 = Instant::now();
                        st.write_account_batch(shard, buf)?;
                        let elapsed = t0.elapsed();
                        dus.fetch_add(
                            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                            Ordering::Relaxed,
                        );
                        SNAP_TELEMETRY.record_disk_write(elapsed);
                        Ok(())
                    })
                    .await??;
                }
                Ok(())
            }));
        }

        Self {
            senders,
            handles,
            cancelled,
            disk_write_us,
            queue_depth,
            queue_budget,
        }
    }

    /// Partition `accounts` by top nibble and enqueue into each shard's bounded queue.
    pub async fn push_accounts(
        &self,
        accounts: impl IntoIterator<Item = (H256, AccountState)>,
    ) -> Result<(), SyncError> {
        let mut buckets: [Vec<(H256, AccountState)>; SHARD_COUNT] = Default::default();
        for (hash, state) in accounts {
            if let Some(bucket) = buckets.get_mut(shard_for_account(hash)) {
                bucket.push((hash, state));
            }
        }
        let entry_bytes = std::mem::size_of::<(H256, AccountState)>();
        for (shard, mut batch) in buckets.into_iter().enumerate() {
            if batch.is_empty() {
                continue;
            }
            if let Some(Some(tx)) = self.senders.get(shard) {
                // P2-1: Shrink before charging capacity so over-allocated bucket vectors cannot
                // exceed the 64 MiB queue ceiling.
                batch.shrink_to_fit();
                let permits = u32::try_from(
                    batch
                        .capacity()
                        .saturating_mul(entry_bytes)
                        .div_ceil(1024)
                        .clamp(1, MAX_ACCOUNT_WRITER_QUEUE_KIB),
                )
                .unwrap_or(1);
                let permit = Arc::clone(&self.queue_budget)
                    .acquire_many_owned(permits)
                    .await
                    .map_err(|_| SyncError::Send("flat account queue budget closed".into()))?;
                self.queue_depth.fetch_add(1, Ordering::Relaxed);
                tx.send((batch, permit))
                    .await
                    .map_err(|_| SyncError::Send("flat account shard writer stopped".into()))?;
            }
        }
        Ok(())
    }

    /// Close all shard channels and wait for all pending sorted segments to finish writing.
    /// Returns total disk write time in milliseconds.
    pub async fn finish(mut self) -> Result<u64, SyncError> {
        for slot in &mut self.senders {
            let _ = slot.take();
        }
        let mut results = Vec::with_capacity(self.handles.len());
        for handle in std::mem::take(&mut self.handles) {
            results.push(handle.await.unwrap_or_else(|err| Err(err.into())));
        }
        SyncError::worst(results)?;
        Ok(self.disk_write_us.load(Ordering::Relaxed) / 1_000)
    }
}

// =============================================================================
// PARALLEL 16-SHARD FLAT STORAGE WRITERS (ETHREXDB PATH)
// =============================================================================

struct FlatStorageWriteMsg {
    account: H256,
    slots: Arc<[(H256, U256)]>,
    /// Shared byte-budget permit charged once per unique `Arc<[(H256, U256)]>` payload in
    /// `push_shared_with_per_account_replace` and released when the last owner's shard worker
    /// finishes ingesting `slots` (bounds aggregate queued payload RAM across all 16 channels to
    /// `<= MAX_STORAGE_WRITER_QUEUE_PAYLOAD_KIB = 256 MiB`).
    _payload_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    /// When true, clear any previously staged slots for `account` before writing this complete
    /// storage range so stale slots from a prior pivot/crash can never survive (P1-2).
    replace_account: bool,
}

enum FlatStorageWriterCmd {
    Write(FlatStorageWriteMsg),
    FlushAndAck(tokio::sync::oneshot::Sender<Result<(), SyncError>>),
}

/// 16 parallel account-hash-partitioned storage writers for [`SnapFlatStaging`].
///
/// Every batch for a given `account_hash` routes to the exact same shard writer
/// (`shard_for_account(account_hash)`) in strict FIFO order, preserving per-account
/// write ordering while eliminating the single capacity-1 writer bottleneck.
pub struct ParallelFlatStorageWriters {
    senders: [Option<mpsc::Sender<FlatStorageWriterCmd>>; SHARD_COUNT],
    handles: Vec<JoinHandle<Result<(), SyncError>>>,
    queue_mem_sem: Arc<tokio::sync::Semaphore>,
    /// Shared cycle-barrier read guard held across all 16 shard writers AND any auxiliary
    /// blocking lookups/mutations spawned while writers are active (avoiding nested
    /// `snap_cycle_barrier.read_owned().await` calls that can deadlock behind a queued writer on
    /// Tokio's write-preferring `RwLock`).
    cycle_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    cancelled: Arc<AtomicBool>,
    queue_depth: Arc<AtomicUsize>,
    disk_write_us: Arc<AtomicU64>,
    slots_written: Arc<AtomicU64>,
}

impl Drop for ParallelFlatStorageWriters {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        for slot in &mut self.senders {
            let _ = slot.take();
        }
    }
}

impl ParallelFlatStorageWriters {
    #[cfg(test)]
    pub async fn spawn(staging: Arc<SnapFlatStaging>) -> Self {
        Self::spawn_with_cycle_guard(staging, None).await
    }

    pub async fn spawn_with_cycle_guard(
        staging: Arc<SnapFlatStaging>,
        existing_cycle_guard: Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>>,
    ) -> Self {
        let shared_cycle_guard = match existing_cycle_guard {
            Some(guard) => guard,
            None => {
                let barrier =
                    snap_cycle_barrier(staging.root_dir().parent().unwrap_or(staging.root_dir()));
                Arc::new(barrier.read_owned().await)
            }
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let queue_depth = Arc::new(AtomicUsize::new(0));
        let disk_write_us = Arc::new(AtomicU64::new(0));
        let slots_written = Arc::new(AtomicU64::new(0));
        let mut senders: [Option<mpsc::Sender<FlatStorageWriterCmd>>; SHARD_COUNT] =
            Default::default();
        let mut handles = Vec::with_capacity(SHARD_COUNT);
        // Bound concurrent replacement scans across all 16 shard writers to at most 4
        // (<= 4 * 272 = 1,088 open segment FDs from replacement scans alone; total process FD
        // headroom is coordinated with other staging consumers via `SnapFlatStaging::reserve_fds`).
        let replace_scan_sem = Arc::new(tokio::sync::Semaphore::new(4));
        // Shared byte-budget semaphores (1 KiB permits):
        // - `queue_mem_sem`: <= 256 MiB unique queued `Arc<[(H256, U256)]>` payloads across 16 channels
        // - `flush_mem_sem`: <= 384 MiB concurrent in-flight flush vectors + write buffers + replaces
        let queue_mem_sem = Arc::new(tokio::sync::Semaphore::new(
            MAX_STORAGE_WRITER_QUEUE_PAYLOAD_KIB,
        ));
        let flush_mem_sem = Arc::new(tokio::sync::Semaphore::new(
            MAX_STORAGE_WRITER_INFLIGHT_FLUSH_KIB,
        ));

        for (shard, slot) in senders.iter_mut().enumerate() {
            let cycle_guard = Arc::clone(&shared_cycle_guard);
            let (tx, mut rx) = mpsc::channel::<FlatStorageWriterCmd>(FLAT_WRITER_SHARD_QUEUE_DEPTH);
            *slot = Some(tx);
            let staging = staging.clone();
            let cancelled = cancelled.clone();
            let qdepth = queue_depth.clone();
            let dus = disk_write_us.clone();
            let sw = slots_written.clone();
            let replace_sem = replace_scan_sem.clone();
            let mem_sem = flush_mem_sem.clone();

            handles.push(tokio::spawn(async move {
                let mut buf: Vec<(H256, H256, U256)> = Vec::new();
                let mut buf_accounts: HashSet<H256> = HashSet::new();
                let mut buf_needs_stable_sort = false;
                let mut pending_replaces: HashSet<H256> = HashSet::new();
                let mut prev_flush: Option<JoinHandle<Result<u64, SyncError>>> = None;
                let mut marked_insert_start = false;
                while let Some(cmd) = rx.recv().await {
                    let msg = match cmd {
                        FlatStorageWriterCmd::Write(msg) => {
                            qdepth.fetch_sub(1, Ordering::Relaxed);
                            if cancelled.load(Ordering::Acquire) {
                                buf.clear();
                                buf_accounts.clear();
                                buf_needs_stable_sort = false;
                                pending_replaces.clear();
                                break;
                            }
                            msg
                        }
                        FlatStorageWriterCmd::FlushAndAck(ack) => {
                            if cancelled.load(Ordering::Acquire) {
                                buf.clear();
                                buf_accounts.clear();
                                buf_needs_stable_sort = false;
                                pending_replaces.clear();
                                let _ = ack.send(Err(SyncError::TargetSuperseded));
                                break;
                            }
                            if let Some(handle) = prev_flush.take() {
                                match handle.await {
                                    Ok(Ok(flushed_count)) => {
                                        sw.fetch_add(flushed_count, Ordering::Relaxed);
                                        SNAP_TELEMETRY.record_persisted_slots(flushed_count);
                                        METRICS.storage_leaves_inserted.inc_by(flushed_count);
                                    }
                                    Ok(Err(err)) => {
                                        let ack_err = match &err {
                                            SyncError::FlatStatePoisoned => {
                                                SyncError::FlatStatePoisoned
                                            }
                                            SyncError::TargetSuperseded => {
                                                SyncError::TargetSuperseded
                                            }
                                            _ => SyncError::FileSystem(format!(
                                                "flat storage shard {shard} flush failed: {err}"
                                            )),
                                        };
                                        let _ = ack.send(Err(ack_err));
                                        return Err(err);
                                    }
                                    Err(join_err) => {
                                        let _ = ack.send(Err(SyncError::FileSystem(format!(
                                            "flat storage shard {shard} flush join failed: {join_err}"
                                        ))));
                                        return Err(SyncError::JoinHandle(join_err));
                                    }
                                }
                            }
                            if !buf.is_empty() || !pending_replaces.is_empty() {
                                let to_flush = std::mem::take(&mut buf);
                                let needs_stable_sort = std::mem::take(&mut buf_needs_stable_sort);
                                buf_accounts.clear();
                                buf_accounts.shrink_to_fit();
                                let replaces: Vec<H256> =
                                    std::mem::take(&mut pending_replaces).into_iter().collect();
                                let flushed_count =
                                    u64::try_from(to_flush.len()).unwrap_or(u64::MAX);
                                let sort_mult = if needs_stable_sort { 2 } else { 1 };
                                let flush_kib = u32::try_from(
                                    to_flush
                                        .capacity()
                                        .saturating_mul(std::mem::size_of::<(H256, H256, U256)>())
                                        .saturating_mul(sort_mult)
                                        .saturating_add(replaces.len().saturating_mul(64))
                                        .saturating_add(1024 * 1024)
                                        .div_ceil(1024)
                                        .clamp(1, MAX_STORAGE_WRITER_INFLIGHT_FLUSH_KIB),
                                )
                                .unwrap_or(u32::MAX);
                                let mem_permit = match mem_sem
                                    .clone()
                                    .acquire_many_owned(flush_kib)
                                    .await
                                {
                                    Ok(p) => p,
                                    Err(_) => {
                                        let _ = ack.send(Err(SyncError::FlatStatePoisoned));
                                        return Err(SyncError::FlatStatePoisoned);
                                    }
                                };
                                let st = staging.clone();
                                let dus_inner = dus.clone();
                                let guard_inner = Arc::clone(&cycle_guard);
                                let replace_permit = if !replaces.is_empty() {
                                    match replace_sem.clone().acquire_owned().await {
                                        Ok(p) => Some(p),
                                        Err(_) => {
                                            let _ = ack.send(Err(SyncError::FlatStatePoisoned));
                                            return Err(SyncError::FlatStatePoisoned);
                                        }
                                    }
                                } else {
                                    None
                                };
                                let flush_res = tokio::task::spawn_blocking(
                                    move || -> Result<(), SyncError> {
                                        let _cycle_guard = guard_inner;
                                        let _mem_permit = mem_permit;
                                        let t0 = Instant::now();
                                        if !replaces.is_empty() {
                                            st.clear_accounts_storage_for_replacement_batch(
                                                shard, &replaces,
                                            )?;
                                            drop(replace_permit);
                                        }
                                        if !to_flush.is_empty() {
                                            st.write_storage_batch_sorted_mode(
                                                shard,
                                                to_flush,
                                                needs_stable_sort,
                                            )?;
                                        }
                                        let elapsed = t0.elapsed();
                                        dus_inner.fetch_add(
                                            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                                            Ordering::Relaxed,
                                        );
                                        SNAP_TELEMETRY.record_disk_write(elapsed);
                                        Ok(())
                                    },
                                )
                                .await;
                                match flush_res {
                                    Ok(Ok(())) => {
                                        if flushed_count > 0 {
                                            sw.fetch_add(flushed_count, Ordering::Relaxed);
                                            SNAP_TELEMETRY.record_persisted_slots(flushed_count);
                                            METRICS.storage_leaves_inserted.inc_by(flushed_count);
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        let ack_err = match &err {
                                            SyncError::FlatStatePoisoned => {
                                                SyncError::FlatStatePoisoned
                                            }
                                            SyncError::TargetSuperseded => {
                                                SyncError::TargetSuperseded
                                            }
                                            _ => SyncError::FileSystem(format!(
                                                "flat storage shard {shard} sync flush failed: {err}"
                                            )),
                                        };
                                        let _ = ack.send(Err(ack_err));
                                        return Err(err);
                                    }
                                    Err(join_err) => {
                                        let _ = ack.send(Err(SyncError::FileSystem(format!(
                                            "flat storage shard {shard} sync flush join failed: {join_err}"
                                        ))));
                                        return Err(SyncError::JoinHandle(join_err));
                                    }
                                }
                            }
                            let _ = ack.send(Ok(()));
                            continue;
                        }
                    };
                    if !marked_insert_start {
                        marked_insert_start = true;
                        METRICS
                            .storage_tries_insert_start_time
                            .lock()
                            .await
                            .get_or_insert_with(SystemTime::now);
                    }
                    if msg.replace_account {
                        // P2-2: Only scan `buf` when `msg.account` actually has buffered slots
                        // in memory (O(1) skip for distinct single-slot replacements), and batch
                        // on-disk tombstone replacement once per shard flush.
                        if buf_accounts.remove(&msg.account) {
                            buf.retain(|(a, _, _)| *a != msg.account);
                        }
                        pending_replaces.insert(msg.account);
                    }
                    // Chunk incoming slots so `buf` NEVER exceeds `STORAGE_SHARD_FLUSH_SLOTS`
                    // (`18.0 MiB` exact capacity, zero Vec doubling beyond 18 MiB).
                    let mut offset = 0usize;
                    let mut force_replace_flush =
                        pending_replaces.len() >= MAX_STORAGE_SHARD_PENDING_REPLACES;
                    while offset < msg.slots.len() || force_replace_flush {
                        if offset < msg.slots.len() {
                            if buf.is_empty() {
                                buf.reserve_exact(STORAGE_SHARD_FLUSH_SLOTS);
                            }
                            let space = STORAGE_SHARD_FLUSH_SLOTS.saturating_sub(buf.len());
                            let take = msg.slots.len().saturating_sub(offset).min(space);
                            if !buf_accounts.insert(msg.account) {
                                buf_needs_stable_sort = true;
                            }
                            let end = offset.saturating_add(take);
                            if let Some(slice) = msg.slots.get(offset..end) {
                                let mut prev_slot: Option<H256> = None;
                                for &(slot_hash, val) in slice {
                                    if prev_slot.is_some_and(|p| slot_hash <= p) {
                                        buf_needs_stable_sort = true;
                                    }
                                    prev_slot = Some(slot_hash);
                                    buf.push((msg.account, slot_hash, val));
                                }
                            }
                            offset = end;
                        }
                        if buf.len() >= STORAGE_SHARD_FLUSH_SLOTS || force_replace_flush {
                            force_replace_flush = false;
                            // Pipeline: wait for at most 1 prior in-flight flush (preserving strict
                            // per-shard FIFO ordering) while draining `rx` into `buf` concurrently.
                            if let Some(handle) = prev_flush.take() {
                                let flushed_count = handle.await??;
                                sw.fetch_add(flushed_count, Ordering::Relaxed);
                                SNAP_TELEMETRY.record_persisted_slots(flushed_count);
                                METRICS.storage_leaves_inserted.inc_by(flushed_count);
                            }
                            let to_flush = std::mem::take(&mut buf);
                            let needs_stable_sort = std::mem::take(&mut buf_needs_stable_sort);
                            // Free HashSet backing tables on flush so idle/post-burst shards do
                            // not retain peak allocation across all 16 shards.
                            buf_accounts.clear();
                            buf_accounts.shrink_to_fit();
                            let replaces: Vec<H256> =
                                std::mem::take(&mut pending_replaces).into_iter().collect();
                            let flushed_count = u64::try_from(to_flush.len()).unwrap_or(u64::MAX);
                            // Charge 1x capacity for zero-alloc `sort_unstable_by` (unique keys)
                            // or 2x when duplicates require stable `sort_by` scratch + 1 MiB
                            // BufWriter + replacement scratch.
                            let sort_mult = if needs_stable_sort { 2 } else { 1 };
                            let flush_kib = u32::try_from(
                                to_flush
                                    .capacity()
                                    .saturating_mul(std::mem::size_of::<(H256, H256, U256)>())
                                    .saturating_mul(sort_mult)
                                    .saturating_add(replaces.len().saturating_mul(64))
                                    .saturating_add(1024 * 1024)
                                    .div_ceil(1024)
                                    .clamp(1, MAX_STORAGE_WRITER_INFLIGHT_FLUSH_KIB),
                            )
                            .unwrap_or(u32::MAX);
                            let mem_permit = mem_sem
                                .clone()
                                .acquire_many_owned(flush_kib)
                                .await
                                .map_err(|_| SyncError::FlatStatePoisoned)?;
                            let st = staging.clone();
                            let dus_inner = dus.clone();
                            let guard_inner = Arc::clone(&cycle_guard);
                            let replace_permit = if !replaces.is_empty() {
                                Some(
                                    replace_sem
                                        .clone()
                                        .acquire_owned()
                                        .await
                                        .map_err(|_| SyncError::FlatStatePoisoned)?,
                                )
                            } else {
                                None
                            };
                            prev_flush = Some(tokio::task::spawn_blocking(
                                move || -> Result<u64, SyncError> {
                                    let _cycle_guard = guard_inner;
                                    let _mem_permit = mem_permit;
                                    let t0 = Instant::now();
                                    if !replaces.is_empty() {
                                        st.clear_accounts_storage_for_replacement_batch(
                                            shard, &replaces,
                                        )?;
                                        drop(replace_permit);
                                    }
                                    if !to_flush.is_empty() {
                                        st.write_storage_batch_sorted_mode(
                                            shard,
                                            to_flush,
                                            needs_stable_sort,
                                        )?;
                                    }
                                    let elapsed = t0.elapsed();
                                    dus_inner.fetch_add(
                                        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                                        Ordering::Relaxed,
                                    );
                                    SNAP_TELEMETRY.record_disk_write(elapsed);
                                    Ok(flushed_count)
                                },
                            ));
                        }
                    }
                }
                if let Some(handle) = prev_flush.take() {
                    let flushed_count = handle.await??;
                    sw.fetch_add(flushed_count, Ordering::Relaxed);
                    SNAP_TELEMETRY.record_persisted_slots(flushed_count);
                    METRICS.storage_leaves_inserted.inc_by(flushed_count);
                }
                drop(buf_accounts);
                if (!buf.is_empty() || !pending_replaces.is_empty())
                    && !cancelled.load(Ordering::Acquire)
                {
                    let flushed_count = u64::try_from(buf.len()).unwrap_or(u64::MAX);
                    let needs_stable_sort = buf_needs_stable_sort;
                    let replaces: Vec<H256> =
                        std::mem::take(&mut pending_replaces).into_iter().collect();
                    let sort_mult = if needs_stable_sort { 2 } else { 1 };
                    let flush_kib = u32::try_from(
                        buf.capacity()
                            .saturating_mul(std::mem::size_of::<(H256, H256, U256)>())
                            .saturating_mul(sort_mult)
                            .saturating_add(replaces.len().saturating_mul(64))
                            .saturating_add(1024 * 1024)
                            .div_ceil(1024)
                            .clamp(1, MAX_STORAGE_WRITER_INFLIGHT_FLUSH_KIB),
                    )
                    .unwrap_or(u32::MAX);
                    let mem_permit = mem_sem
                        .clone()
                        .acquire_many_owned(flush_kib)
                        .await
                        .map_err(|_| SyncError::FlatStatePoisoned)?;
                    let st = staging.clone();
                    let dus_inner = dus.clone();
                    let guard_inner = Arc::clone(&cycle_guard);
                    let replace_permit = if !replaces.is_empty() {
                        Some(
                            replace_sem
                                .clone()
                                .acquire_owned()
                                .await
                                .map_err(|_| SyncError::FlatStatePoisoned)?,
                        )
                    } else {
                        None
                    };
                    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
                        let _cycle_guard = guard_inner;
                        let _mem_permit = mem_permit;
                        let t0 = Instant::now();
                        if !replaces.is_empty() {
                            st.clear_accounts_storage_for_replacement_batch(shard, &replaces)?;
                            drop(replace_permit);
                        }
                        if !buf.is_empty() {
                            st.write_storage_batch_sorted_mode(shard, buf, needs_stable_sort)?;
                        }
                        let elapsed = t0.elapsed();
                        dus_inner.fetch_add(
                            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                            Ordering::Relaxed,
                        );
                        SNAP_TELEMETRY.record_disk_write(elapsed);
                        Ok(())
                    })
                    .await??;
                    if flushed_count > 0 {
                        sw.fetch_add(flushed_count, Ordering::Relaxed);
                        SNAP_TELEMETRY.record_persisted_slots(flushed_count);
                        METRICS.storage_leaves_inserted.inc_by(flushed_count);
                    }
                }
                *METRICS.storage_tries_insert_end_time.lock().await = Some(SystemTime::now());
                Ok(())
            }));
        }

        Self {
            senders,
            handles,
            queue_mem_sem,
            cycle_guard: shared_cycle_guard,
            cancelled,
            queue_depth,
            disk_write_us,
            slots_written,
        }
    }

    /// Clone the existing shared cycle-barrier read guard so auxiliary `spawn_blocking` tasks
    /// running while writers are live NEVER re-acquire `snap_cycle_barrier.read_owned().await`.
    pub(crate) fn cycle_guard(&self) -> Arc<tokio::sync::OwnedRwLockReadGuard<()>> {
        Arc::clone(&self.cycle_guard)
    }

    /// Push a verified slice of slots for one or more shared-root owner accounts.
    /// Shared owners share the same `Arc<[(H256, U256)]>` allocation with zero cloning.
    #[allow(dead_code)]
    pub async fn push_shared(
        &self,
        accounts: &[H256],
        slots: Arc<[(H256, U256)]>,
    ) -> Result<(), SnapError> {
        self.push_shared_with_replace(accounts, slots, false).await
    }

    /// Same as [`Self::push_shared`], optionally replacing any previously staged slots for each
    /// owner account before writing (used for complete ranges on resumed/refreshed syncs, P1-2).
    pub async fn push_shared_with_replace(
        &self,
        accounts: &[H256],
        slots: Arc<[(H256, U256)]>,
        replace_account: bool,
    ) -> Result<(), SnapError> {
        self.push_shared_with_per_account_replace(accounts, slots, |_| replace_account)
            .await
    }

    /// Same as [`Self::push_shared_with_replace`], evaluating per-account replacement provenance
    /// so brand-new cold-sync contracts skip pointless on-disk replacement scans while any
    /// preexisting/persisted/resumed contract still tombstones prior slots before writing.
    pub async fn push_shared_with_per_account_replace(
        &self,
        accounts: &[H256],
        slots: Arc<[(H256, U256)]>,
        mut replace_for: impl FnMut(H256) -> bool,
    ) -> Result<(), SnapError> {
        if accounts.is_empty() {
            return Err(SnapError::NoAccountHashes);
        }
        let mut to_send: Vec<(H256, bool)> = Vec::with_capacity(accounts.len());
        for &account in accounts {
            let replace_account = replace_for(account);
            if !slots.is_empty() || replace_account {
                to_send.push((account, replace_account));
            }
        }
        let Some((&(last, last_replace), others)) = to_send.split_last() else {
            return Ok(());
        };
        // Charge the shared `Arc<[(H256, U256)]>` allocation ONCE across all shared owners,
        // bounding aggregate queued payload RAM across all 16 channels to `<= 256 MiB`.
        let payload_kib = u32::try_from(
            slots
                .len()
                .saturating_mul(std::mem::size_of::<(H256, U256)>())
                .div_ceil(1024)
                .clamp(1, MAX_STORAGE_WRITER_QUEUE_PAYLOAD_KIB),
        )
        .unwrap_or(u32::MAX);
        let payload_permit = Arc::new(
            self.queue_mem_sem
                .clone()
                .acquire_many_owned(payload_kib)
                .await
                .map_err(|_| SnapError::InternalError("flat storage writer closed".into()))?,
        );
        for &(account, replace_account) in others {
            self.send_one(
                account,
                Arc::clone(&slots),
                Arc::clone(&payload_permit),
                replace_account,
            )
            .await?;
        }
        self.send_one(last, slots, payload_permit, last_replace)
            .await
    }

    async fn send_one(
        &self,
        account: H256,
        slots: Arc<[(H256, U256)]>,
        payload_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
        replace_account: bool,
    ) -> Result<(), SnapError> {
        let shard = shard_for_account(account);
        let Some(Some(tx)) = self.senders.get(shard) else {
            return Err(SnapError::InternalError(
                "flat storage shard writer closed".into(),
            ));
        };
        self.queue_depth.fetch_add(1, Ordering::Relaxed);
        let _wait = Wait::WriterQueue.start();
        tx.send(FlatStorageWriterCmd::Write(FlatStorageWriteMsg {
            account,
            slots,
            _payload_permit: payload_permit,
            replace_account,
        }))
        .await
        .map_err(|_| SnapError::InternalError("flat storage shard writer stopped".into()))
    }

    /// Ask the writer of a single `shard` (`0..16`) to flush all writes queued so far to
    /// [`SnapFlatStaging`]. The returned receiver resolves once they are published on disk, so the
    /// caller can keep dispatching downloads instead of waiting (used before handing quiescent
    /// byte-shards to [`StreamingV6BulkCoordinator`] for overlapped EthrexDB v6 building).
    ///
    /// Returns `None` if the writer is too far behind to take the request now.
    fn try_begin_flush_shard(&self, shard: usize) -> Result<Option<ShardFlushAck>, SyncError> {
        let Some(Some(tx)) = self.senders.get(shard) else {
            return Err(SyncError::Snap(SnapError::InternalError(
                "flat storage shard writer closed".into(),
            )));
        };
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        match tx.try_send(FlatStorageWriterCmd::FlushAndAck(ack_tx)) {
            Ok(()) => Ok(Some(ack_rx)),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(None),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SyncError::Snap(
                SnapError::InternalError("flat storage shard writer stopped".into()),
            )),
        }
    }

    pub fn queue_depth(&self) -> usize {
        self.queue_depth.load(Ordering::Relaxed)
    }

    /// Close all 16 shard channels and await full completion. Returns `(disk_write_ms, slots_written)`.
    pub async fn finish(mut self) -> Result<(u64, u64), SyncError> {
        for slot in &mut self.senders {
            let _ = slot.take();
        }
        self.join_all().await?;
        Ok((
            self.disk_write_us.load(Ordering::Relaxed) / 1_000,
            self.slots_written.load(Ordering::Relaxed),
        ))
    }

    /// Cancel all 16 shard writers immediately (skipping buffered tail flushes) and await every
    /// spawned writer task so all `Arc<SnapFlatStaging>` clones are deterministically released.
    /// Returns the worst failure of a writer.
    pub async fn cancel_and_drain(mut self) -> Result<(), SyncError> {
        self.cancelled.store(true, Ordering::Release);
        for slot in &mut self.senders {
            let _ = slot.take();
        }
        self.join_all().await
    }

    async fn join_all(&mut self) -> Result<(), SyncError> {
        let mut results = Vec::with_capacity(self.handles.len());
        for handle in std::mem::take(&mut self.handles) {
            results.push(handle.await.unwrap_or_else(|err| Err(err.into())));
        }
        SyncError::worst(results)
    }
}

// =============================================================================
// PARALLEL 16-SHARD TRIE STORAGE WRITERS (ROCKSDB / INMEMORY PATH)
// =============================================================================

struct TrieShardBatch {
    updates: StorageUpdates,
    nodes: usize,
    slots: usize,
}

/// 16 parallel account-hash-partitioned storage trie writers for `Store`
/// (replaces the single capacity-1 writer in `snap/client.rs` while strictly
/// preserving per-account write ordering so deferred boundary parents always
/// follow invalidations for the same account).
pub struct ParallelTrieStorageWriters {
    senders: [Option<mpsc::Sender<TrieShardBatch>>; SHARD_COUNT],
    pending: [TrieShardBatch; SHARD_COUNT],
    handles: Vec<JoinHandle<Result<(), SnapError>>>,
    cancelled: Arc<AtomicBool>,
    queue_depth: Arc<AtomicUsize>,
    disk_write_us: Arc<AtomicU64>,
}

impl Drop for ParallelTrieStorageWriters {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        for slot in &mut self.senders {
            let _ = slot.take();
        }
    }
}

impl ParallelTrieStorageWriters {
    #[cfg(test)]
    pub async fn spawn(store: Store) -> Self {
        Self::spawn_with_barrier(store, None).await
    }

    pub async fn spawn_with_barrier(
        store: Store,
        barrier: Option<Arc<tokio::sync::RwLock<()>>>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let queue_depth = Arc::new(AtomicUsize::new(0));
        let disk_write_us = Arc::new(AtomicU64::new(0));
        let mut senders: [Option<mpsc::Sender<TrieShardBatch>>; SHARD_COUNT] = Default::default();
        let mut handles = Vec::with_capacity(SHARD_COUNT);

        for slot in &mut senders {
            let cycle_guard = match &barrier {
                Some(b) => Some(b.clone().read_owned().await),
                None => None,
            };
            let (tx, mut rx) = mpsc::channel::<TrieShardBatch>(WRITER_SHARD_QUEUE_DEPTH);
            *slot = Some(tx);
            let store = store.clone();
            let cancelled = cancelled.clone();
            let qdepth = queue_depth.clone();
            let dus = disk_write_us.clone();
            handles.push(tokio::spawn(async move {
                let _cycle_guard = cycle_guard;
                while let Some(mut batch) = rx.recv().await {
                    qdepth.fetch_sub(1, Ordering::Relaxed);
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    METRICS
                        .storage_tries_insert_start_time
                        .lock()
                        .await
                        .get_or_insert_with(SystemTime::now);
                    // Stable sort by account preserves intra-account FIFO order so
                    // deferred parents always follow invalidations from earlier fragments.
                    batch.updates.sort_by_key(|(account, _)| *account);
                    let t0 = Instant::now();
                    store.write_storage_trie_nodes_batch(batch.updates).await?;
                    let elapsed = t0.elapsed();
                    dus.fetch_add(
                        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    SNAP_TELEMETRY.record_disk_write(elapsed);
                    let slots_u64 = u64::try_from(batch.slots).unwrap_or(u64::MAX);
                    SNAP_TELEMETRY.record_persisted_slots(slots_u64);
                    METRICS.storage_leaves_inserted.inc_by(slots_u64);
                }
                *METRICS.storage_tries_insert_end_time.lock().await = Some(SystemTime::now());
                Ok(())
            }));
        }

        let pending = std::array::from_fn(|_| TrieShardBatch {
            updates: Vec::new(),
            nodes: 0,
            slots: 0,
        });

        Self {
            senders,
            pending,
            handles,
            cancelled,
            queue_depth,
            disk_write_us,
        }
    }

    pub async fn push(
        &mut self,
        accounts: &[H256],
        nodes: Vec<TrieNode>,
        slots: usize,
    ) -> Result<(), SnapError> {
        let Some((&last, others)) = accounts.split_last() else {
            return Err(SnapError::NoAccountHashes);
        };
        for &account in others {
            self.add(account, nodes.clone(), slots).await?;
        }
        self.add(last, nodes, slots).await
    }

    async fn add(
        &mut self,
        account: H256,
        nodes: Vec<TrieNode>,
        slots: usize,
    ) -> Result<(), SnapError> {
        let shard = shard_for_account(account);
        let Some(batch) = self.pending.get_mut(shard) else {
            return Err(SnapError::InternalError("invalid storage shard".into()));
        };
        batch.nodes = batch.nodes.saturating_add(nodes.len());
        batch.slots = batch.slots.saturating_add(slots);
        batch.updates.push((account, nodes));
        if batch.nodes >= TRIE_SHARD_FLUSH_NODES {
            self.flush_shard(shard).await?;
        }
        Ok(())
    }

    async fn flush_shard(&mut self, shard: usize) -> Result<(), SnapError> {
        let Some(batch) = self.pending.get_mut(shard) else {
            return Err(SnapError::InternalError("invalid storage shard".into()));
        };
        if batch.updates.is_empty() {
            return Ok(());
        }
        let to_send = TrieShardBatch {
            updates: std::mem::take(&mut batch.updates),
            nodes: std::mem::take(&mut batch.nodes),
            slots: std::mem::take(&mut batch.slots),
        };
        let Some(Some(tx)) = self.senders.get(shard) else {
            return Err(SnapError::InternalError(
                "trie storage shard writer closed".into(),
            ));
        };
        self.queue_depth.fetch_add(1, Ordering::Relaxed);
        tx.send(to_send)
            .await
            .map_err(|_| SnapError::InternalError("trie storage shard writer stopped".into()))
    }

    pub fn queue_depth(&self) -> usize {
        self.queue_depth.load(Ordering::Relaxed)
    }

    pub async fn finish(mut self) -> Result<u64, SnapError> {
        let mut first_err: Option<SnapError> = None;
        for shard in 0..SHARD_COUNT {
            if let Err(err) = self.flush_shard(shard).await
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        for slot in &mut self.senders {
            let _ = slot.take();
        }
        for handle in std::mem::take(&mut self.handles) {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(join_err) => {
                    if first_err.is_none() {
                        first_err = Some(SnapError::TaskPanic(join_err.to_string()));
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(self.disk_write_us.load(Ordering::Relaxed) / 1_000)
    }
}

// =============================================================================
// DIRECT FLAT STORAGE DOWNLOADER (ETHREXDB PATH)
// =============================================================================

struct VerifiedFlatStorage {
    slots: Arc<[(H256, U256)]>,
    range_end: Option<H256>,
}

impl VerifiedFlatStorage {
    fn len(&self) -> usize {
        self.slots.len()
    }
}

#[derive(Debug, Clone)]
struct FlatStorageTask {
    /// Active slab slot IDs covered by this task (`len == 1` for single-account / interval tasks,
    /// up to `MAX_ADAPTIVE_STORAGE_BATCH` for bulk multi-account tasks).
    slot_ids: Vec<usize>,
    start_hash: H256,
    end_hash: Option<H256>,
    /// Multi-account batch peer failure counter stored directly on the task (eliminates stale
    /// recycled-slab-ID failure leakage across refill windows).
    peer_failures: u8,
}

enum FlatStorageOutcome {
    Verified(Vec<VerifiedFlatStorage>),
    /// Proof-backed empty suffix interval (`slots.is_empty()`, absence proof verified, P1-5).
    EmptyIntervalVerified,
    /// Online peer returned an empty `StorageRanges` (no slots & no proof) — typical when
    /// requested contracts disappeared or became empty at the new pivot.
    EmptyResponse,
    ProofMismatch,
    PeerFailure,
}

struct FlatStorageTaskResult {
    slot_ids: Vec<usize>,
    remaining_offset: usize,
    outcome: FlatStorageOutcome,
    worker_outcome: WorkerOutcome,
    peer_id: H256,
    remaining_hash_range: (H256, Option<H256>),
    task_start_hash: H256,
    task_peer_failures: u8,
    rep_gen: usize,
    wait_peer_ms: u64,
    verify_cpu_ms: u64,
}

enum FlatStorageOwners {
    One(H256),
    Shared(Vec<H256>),
}

impl FlatStorageOwners {
    fn push(&mut self, account: H256) {
        match self {
            Self::One(first) => *self = Self::Shared(vec![*first, account]),
            Self::Shared(accounts) => accounts.push(account),
        }
    }

    fn accounts(&self) -> &[H256] {
        match self {
            Self::One(account) => std::slice::from_ref(account),
            Self::Shared(accounts) => accounts,
        }
    }
}

struct FlatStorageGroup {
    root: H256,
    owners: FlatStorageOwners,
}

/// Active-window bounds for the continuous sliding-window bulk flat-storage feeder.
/// Keeps network workers continuously saturated across all 29M+ Mainnet contracts with zero
/// wave-drain barriers while bounding active slab + pending BTreeMap RAM to `<= ~140 MiB`.
pub(crate) const SLIDING_WINDOW_MAX_ACCOUNTS: usize = 500_000;
pub(crate) const SLIDING_WINDOW_REFILL_BATCH: usize = 250_000;
const SLIDING_WINDOW_LOW_WATER_TASKS: usize = 512;

/// Hard caps on initial-bulk deferred/healed set growth so sustained global peer failure across
/// windows can never accumulate millions of accounts in memory (strict `<= 8 GiB` RSS safety).
/// `MAX_BULK_HEALED_CAP = 1_000_000` reserves full headroom for `SLIDING_WINDOW_MAX_ACCOUNTS`
/// active multi-interval owners plus up to `500_000` accumulated healing candidates (~64 MiB).
pub(crate) const MAX_POST_HEAL_DEFERRED_ACCOUNTS: usize = 250_000;
pub(crate) const MAX_BULK_HEALED_CAP: usize = 1_000_000;

/// Minimum raw contract scan chunk per blocking disk read so filtering long runs of already-
/// verified contracts never degenerates into repeated single-account shard seeks.
const MIN_CURSOR_RAW_SCAN_CHUNK: usize = 16_384;

/// Decoupled in-flight network worker cap + codec-enforced peak decoding & response budget:
/// `rlpx/snap/codec.rs` pre-counts every `StorageRanges` and calls `reserve_exact` once. Outgoing
/// `GetStorageRanges.response_bytes` scales adaptively up to `1 MiB`
/// (`MAX_STORAGE_RANGE_REQUEST_BYTES`, well within Geth/Reth's 2 MiB server `softResponseLimit`),
/// bounding per-message size-class decode peak to `6.75 MiB` (budgeted at `7.50 MiB` =
/// `120 × 64 KiB` per primary or hedge request).
///
/// With on-demand hedge permit acquisition (hedges acquire `120` permits ONLY when a straggler
/// actually hedges instead of pre-reserving `2×` on every worker), `26,880 × 64 KiB = 1,680 MiB`
/// supports **200 concurrent primary bulk storage workers** (`1,500 MiB`, up to `200 MiB` wire
/// payload in flight — +79% over 224 × 512 KiB with half the Merkle proof overhead!) plus up to
/// **24 simultaneous straggler hedges** (`180 MiB`, zero unused remainder), staying strictly
/// within the `<= 5.2 GiB` snap-sync `VmHWM` ceiling even under codec worst-case responses.
const MAX_INFLIGHT_STORAGE_WORKERS: usize = 200;
pub(crate) const STORAGE_RESPONSE_BUDGET_PERMITS: usize = 26_880; // 224 * 120 * 64 KiB = 1,680 MiB
const STORAGE_WORKER_PRIMARY_PERMITS: u32 = 120; // 7.50 MiB codec worst-case decode budget
const EARLY_STORAGE_WORKER_WORST_CASE_PERMITS: u32 = 120; // 7.50 MiB unhedged codec worst-case decode budget

/// Bounded cross-window cache of cryptographically verified small shared proxy storage tries.
/// Pre-allocates a fixed `16_384`-entry table (~1.53 MiB buckets + control bytes) and caps
/// `Arc<[(H256, U256)]>` payload + Arc header allocations at `14 MiB`, guaranteeing total
/// allocated memory stays strictly under `16 MiB`.
const SHARED_ROOT_CACHE_MAX_ENTRIES: usize = 16_384;
const SHARED_ROOT_CACHE_MAX_SLOTS: usize = 16;
const SHARED_ROOT_CACHE_MAX_PAYLOAD_BYTES: usize = 14 * 1024 * 1024;
const SHARED_ROOT_CACHE_ARC_OVERHEAD_BYTES: usize = 32;

struct SharedRootCache {
    entries: FxHashMap<H256, Arc<[(H256, U256)]>>,
    payload_bytes: usize,
}

impl Default for SharedRootCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedRootCache {
    fn new() -> Self {
        Self {
            entries: FxHashMap::with_capacity_and_hasher(
                SHARED_ROOT_CACHE_MAX_ENTRIES,
                Default::default(),
            ),
            payload_bytes: 0,
        }
    }

    #[inline]
    fn get(&self, root: &H256) -> Option<Arc<[(H256, U256)]>> {
        self.entries.get(root).cloned()
    }

    fn insert_if_eligible(&mut self, root: H256, slots: &Arc<[(H256, U256)]>) {
        if slots.is_empty()
            || slots.len() > SHARED_ROOT_CACHE_MAX_SLOTS
            || self.entries.len() >= SHARED_ROOT_CACHE_MAX_ENTRIES
            || self.entries.contains_key(&root)
        {
            return;
        }
        // Account for Arc strong/weak/len header (32B) + 64B per (H256, U256) slot.
        let entry_bytes =
            SHARED_ROOT_CACHE_ARC_OVERHEAD_BYTES.saturating_add(slots.len().saturating_mul(64));
        if self.payload_bytes.saturating_add(entry_bytes) > SHARED_ROOT_CACHE_MAX_PAYLOAD_BYTES {
            return;
        }
        self.entries.insert(root, Arc::clone(slots));
        self.payload_bytes = self.payload_bytes.saturating_add(entry_bytes);
    }
}

/// Number of flat account shards streamed concurrently per wave (4 waves: `0..4`, `4..8`,
/// `8..12`, `12..16`) so 4 `ParallelFlatStorageWriters` shard tasks sort, compact, and flush in
/// parallel (`72 MiB` active buffers per wave). Byte-shards are released for overlapped EthrexDB
/// v6 builds as the cursor passes them, independently of wave boundaries.
const CURSOR_SHARD_WAVE_WIDTH: usize = 4;

/// Resolves when one storage shard writer has published every write queued before the request.
type ShardFlushAck = tokio::sync::oneshot::Receiver<Result<(), SyncError>>;

/// Quiescent byte-shards of one top-nibble shard waiting for their last writes to reach disk.
struct PendingV6Submission {
    top_shard: usize,
    byte_shards: Vec<u8>,
    flushed: ShardFlushAck,
}

/// How often the bulk loop projects whether it will finish before its pivot expires.
const OVERRUN_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// How often the bulk loop looks for newly quiescent byte-shards.
const V6_QUIESCENT_CHECK_INTERVAL: Duration =
    Duration::from_millis(if cfg!(test) { 300 } else { 3_000 });

/// 256-bit set over the first byte of an account hash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ByteShardSet([u64; 4]);

impl ByteShardSet {
    #[inline]
    fn insert(&mut self, byte_shard: u8) {
        if let Some(word) = self.0.get_mut(usize::from(byte_shard >> 6)) {
            *word |= 1u64 << (byte_shard & 63);
        }
    }

    #[inline]
    fn contains(&self, byte_shard: u8) -> bool {
        self.0
            .get(usize::from(byte_shard >> 6))
            .is_some_and(|word| word & (1u64 << (byte_shard & 63)) != 0)
    }
}

/// Drops the `byte_shards` of `top_shard` that may still be written. Unless they can be built
/// `beside_writers`, preparing one compacts the whole top-nibble shard, so then a single busy
/// sibling holds back all of them.
fn keep_idle_byte_shards(
    byte_shards: &mut Vec<u8>,
    top_shard: usize,
    busy: &ByteShardSet,
    beside_writers: bool,
) {
    let shard_is_busy = || {
        (0..=u8::MAX)
            .filter(|b| usize::from(b >> 4) == top_shard)
            .any(|b| busy.contains(b))
    };
    if !beside_writers && shard_is_busy() {
        byte_shards.clear();
    } else {
        byte_shards.retain(|&b| !busy.contains(b));
    }
}

/// The byte-shards builders can take while the `healed` accounts are being written, which happens
/// just as it does for downloaded ones.
fn idle_beside_healing(healed: &HashSet<H256>, beside_writers: bool) -> Vec<u8> {
    let mut busy = ByteShardSet::default();
    for account in healed {
        busy.insert(account.0[0]);
    }
    (0..SHARD_COUNT)
        .flat_map(|top_shard| {
            let mut byte_shards: Vec<u8> = (0..=u8::MAX)
                .filter(|b| usize::from(b >> 4) == top_shard)
                .collect();
            keep_idle_byte_shards(&mut byte_shards, top_shard, &busy, beside_writers);
            byte_shards
        })
        .collect()
}

/// Zero-RAM wave-interleaved streaming cursor over the 16 sorted account shards of
/// [`SnapFlatStaging`]. Eliminates both the 29M-entry `accounts_with_storage_root` `BTreeMap`
/// (~3.13 GiB RSS) AND the single-shard writer bottleneck by streaming 8 shards concurrently per
/// wave while preserving exact per-shard key-order boundaries for mid-storage pivot refreshes.
#[derive(Debug, Clone)]
pub struct StagingPendingStorageCursor {
    /// Per-shard next unscanned key (`None` once that shard is completely streamed).
    shard_next_keys: [Option<H256>; SHARD_COUNT],
    /// Round-robin shard offset within the active wave so small refill budgets rotate fairly.
    round_robin_idx: usize,
    /// Alternation bit persisted across refill ticks and pivot rounds so `heal_headroom == 1`
    /// strictly alternates between in-memory retries and unscanned disk accounts (P1-4).
    prefer_disk_on_tie: bool,
}

impl Default for StagingPendingStorageCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl StagingPendingStorageCursor {
    pub fn new() -> Self {
        Self {
            shard_next_keys: [Some(H256::zero()); SHARD_COUNT],
            round_robin_idx: 0,
            prefer_disk_on_tie: false,
        }
    }

    /// Current exact per-shard logical scan positions for durable progress & mid-heal bounds.
    #[inline]
    pub fn position(&self) -> [Option<H256>; SHARD_COUNT] {
        self.shard_next_keys
    }

    /// Returns `true` once all 16 flat account shards have been completely streamed.
    #[inline]
    pub fn is_exhausted(&self) -> bool {
        self.shard_next_keys.iter().all(Option::is_none)
    }

    /// Returns `true` if `acct` lies strictly before its shard's current scan position (i.e. it
    /// was already streamed out of flat account staging).
    #[inline]
    pub fn has_passed(&self, acct: H256) -> bool {
        let s = shard_for_account(acct);
        match self.shard_next_keys.get(s).copied().flatten() {
            None => true,
            Some(lo) => acct < lo,
        }
    }

    /// Share of the account key space streamed so far, in `0.0..=1.0`. Account hashes are uniform,
    /// so this tracks the share of contracts, though not the size of individual ones.
    fn progress(&self) -> f64 {
        const POSITIONS_PER_SHARD: u32 = 1 << 12;
        let passed: u32 = self
            .shard_next_keys
            .iter()
            .map(|next| match next {
                Some(key) => {
                    u32::from(u16::from_be_bytes([key.0[0], key.0[1]])) % POSITIONS_PER_SHARD
                }
                None => POSITIONS_PER_SHARD,
            })
            .sum();
        f64::from(passed) / f64::from(POSITIONS_PER_SHARD.saturating_mul(16))
    }

    /// Returns `true` once every account under `byte_shard` was streamed. Accounts of a shard are
    /// streamed in ascending order, so byte-shards complete one after another long before their
    /// whole top-nibble shard is exhausted.
    #[inline]
    fn has_passed_byte_shard(&self, byte_shard: u8) -> bool {
        match self.shard_next_keys.get(usize::from(byte_shard >> 4)) {
            Some(Some(next)) => byte_shard < next.0[0],
            Some(None) => true,
            None => false,
        }
    }

    /// Stream up to `target_accounts` pending `(account_hash, storage_root)` contract entries
    /// interleaved across up to `CURSOR_SHARD_WAVE_WIDTH` (`8`) active flat account shards per
    /// wave, skipping EOAs, already-verified roots, active slab accounts, pending in-memory
    /// accounts, and delta-healing candidates.
    ///
    /// Automatically spills each completed shard of `roots.verified_storage_roots` as each shard
    /// exhausts, reuses `cycle_guard` when supplied (avoiding nested `snap_cycle_barrier` read
    /// acquisition behind a queued barrier writer, P2-5), and commits cursor advancement ONLY on
    /// `Ok` return (P2-5). Streaming 8 wave shards per refill spreads active work across up to 8
    /// `ParallelFlatStorageWriters` shard tasks per wave without extra pre-grouping copies (P2-6).
    async fn next_pending_batch(
        &mut self,
        staging: &Arc<SnapFlatStaging>,
        cycle_guard: Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>>,
        roots: &mut AccountStorageRoots,
        active_accounts: &FxHashSet<H256>,
        staleness_timestamp: u64,
        target_accounts: usize,
    ) -> Result<(Vec<(H256, H256)>, u64), SyncError> {
        const ASYNC_YIELD_CADENCE: usize = 4_096;
        let mut out: Vec<(H256, H256)> = Vec::with_capacity(target_accounts.min(65_536));
        let mut reused = 0u64;
        // Track logical cursor locally and commit to `self` only upon Ok return so an I/O error on
        // a later shard never loses earlier collected accounts while advancing `self` (P2-5).
        let mut local_keys = self.shard_next_keys;
        let mut local_rr = self.round_robin_idx;

        'outer: while out.len() < target_accounts {
            if current_unix_time() > staleness_timestamp {
                break;
            }
            // Pick the first 8-shard wave that still has at least one unexhausted shard.
            let Some(wave_start) = (0..SHARD_COUNT)
                .step_by(CURSOR_SHARD_WAVE_WIDTH)
                .find(|&ws| {
                    let we = ws.saturating_add(CURSOR_SHARD_WAVE_WIDTH).min(SHARD_COUNT);
                    local_keys
                        .get(ws..we)
                        .is_some_and(|slice| slice.iter().any(Option::is_some))
                })
            else {
                break;
            };
            let wave_end = wave_start
                .saturating_add(CURSOR_SHARD_WAVE_WIDTH)
                .min(SHARD_COUNT);
            let wave_len = wave_end.saturating_sub(wave_start);
            let active_in_wave = local_keys
                .get(wave_start..wave_end)
                .map_or(0, |slice| slice.iter().filter(|k| k.is_some()).count());
            if active_in_wave == 0 {
                break;
            }
            let wave_remaining = target_accounts.saturating_sub(out.len());
            let per_shard_goal = wave_remaining.div_ceil(active_in_wave).max(1);
            let start_offset = local_rr.checked_rem(wave_len).unwrap_or(0);

            for step in 0..wave_len {
                if out.len() >= target_accounts || current_unix_time() > staleness_timestamp {
                    break 'outer;
                }
                let shard = wave_start.saturating_add(
                    start_offset
                        .saturating_add(step)
                        .checked_rem(wave_len)
                        .unwrap_or(0),
                );
                let Some(lo) = local_keys.get(shard).copied().flatten() else {
                    continue;
                };
                local_rr = shard.saturating_add(1);
                let shard_budget = per_shard_goal.min(target_accounts.saturating_sub(out.len()));
                if shard_budget == 0 {
                    break 'outer;
                }
                // P2-2: Scale raw shard read window proportionally to `shard_budget` when
                // near-saturated so tiny `disk_budget` ticks do not rescan 16,384 contracts.
                let raw_want = if shard_budget >= MIN_CURSOR_RAW_SCAN_CHUNK {
                    shard_budget
                } else {
                    shard_budget
                        .saturating_mul(2)
                        .clamp(64, MIN_CURSOR_RAW_SCAN_CHUNK)
                };
                let scan_shard = move |st: &SnapFlatStaging| -> Result<_, SyncError> {
                    let mut contracts = Vec::with_capacity(raw_want.min(65_536));
                    let mut iter = st.iter_account_shard_from(shard, lo)?;
                    let mut scanned = 0usize;
                    let mut last_key: Option<H256> = None;
                    let mut stopped_early = false;
                    let mut hit_stale = false;
                    for entry in &mut iter {
                        let (acct_hash, acct) = entry?;
                        last_key = Some(acct_hash);
                        scanned = scanned.saturating_add(1);
                        if acct.storage_root != *ethrex_common::constants::EMPTY_TRIE_HASH {
                            contracts.push((acct_hash, acct.storage_root));
                            if contracts.len() >= raw_want {
                                stopped_early = true;
                                break;
                            }
                        }
                        if scanned.is_multiple_of(16_384)
                            && current_unix_time() > staleness_timestamp
                        {
                            stopped_early = true;
                            hit_stale = true;
                            break;
                        }
                    }
                    let new_key = if stopped_early {
                        last_key
                            .and_then(next_h256_key)
                            .filter(|&nk| shard_for_account(nk) == shard)
                    } else {
                        None
                    };
                    Ok((contracts, new_key, hit_stale))
                };
                let (raw_contracts, chunk_end_key, hit_stale) =
                    if let Some(guard) = cycle_guard.as_ref().map(Arc::clone) {
                        let st = Arc::clone(staging);
                        tokio::task::spawn_blocking(move || {
                            let _guard = guard;
                            scan_shard(&st)
                        })
                        .await??
                    } else {
                        staging.spawn_blocking_guarded(scan_shard).await?
                    };

                // Sequential merge-lookup against `verified_storage_roots` for this sorted slice.
                let verified_matches = roots
                    .verified_storage_roots
                    .try_lookup_sorted_shard_batch(shard, &raw_contracts)
                    .map_err(|e| {
                        SyncError::FileSystem(format!("lookup verified roots shard {shard}: {e}"))
                    })?;

                let mut consumed_all = true;
                let mut shard_added = 0usize;
                for (idx, ((acct, storage_root), verified_opt)) in
                    raw_contracts.into_iter().zip(verified_matches).enumerate()
                {
                    if shard_added >= shard_budget || out.len() >= target_accounts {
                        if let Some(slot) = local_keys.get_mut(shard) {
                            *slot = Some(acct);
                        }
                        consumed_all = false;
                        break;
                    }
                    if idx > 0 && idx.is_multiple_of(ASYNC_YIELD_CADENCE) {
                        tokio::task::yield_now().await;
                    }
                    if let Some(verified_root) = verified_opt {
                        if verified_root == storage_root {
                            reused = reused.saturating_add(1);
                            continue;
                        }
                        // Stale verified root on disk (e.g. account range updated across pivot
                        // after early storage): remove stale entry and permanently mark persisted
                        // so clean-empty promotion can never leave old slots behind.
                        roots
                            .verified_storage_roots
                            .try_remove(&acct)
                            .map_err(|e| {
                                SyncError::FileSystem(format!("remove stale verified root: {e}"))
                            })?;
                        roots.mark_persisted_storage(acct);
                    }
                    if active_accounts.contains(&acct)
                        || roots.accounts_with_storage_root.contains_key(&acct)
                        || roots.healed_accounts.contains(&acct)
                        || roots.is_post_heal_deferred(&acct)
                    {
                        continue;
                    }
                    out.push((acct, storage_root));
                    shard_added = shard_added.saturating_add(1);
                }

                if consumed_all {
                    if let Some(slot) = local_keys.get_mut(shard) {
                        *slot = chunk_end_key;
                    }
                    if chunk_end_key.is_none() {
                        roots
                            .verified_storage_roots
                            .spill_shard(shard)
                            .map_err(|e| {
                                SyncError::FileSystem(format!(
                                    "spill completed verified roots shard {shard}: {e}"
                                ))
                            })?;
                    }
                }

                if hit_stale {
                    break 'outer;
                }
            }
        }

        self.shard_next_keys = local_keys;
        self.round_robin_idx = local_rr;
        Ok((out, reused))
    }
}

#[inline]
fn next_h256_key(h: H256) -> Option<H256> {
    if h == H256::repeat_byte(0xff) {
        return None;
    }
    let next = U256::from_big_endian(&h.0).saturating_add(U256::one());
    Some(H256::from_uint(&next))
}

struct ActiveGroup {
    group: FlatStorageGroup,
    intervals: Vec<(H256, H256)>,
    started_from_zero: bool,
    completed: bool,
    deferred_stale: bool,
    rep_offset: usize,
    active_tasks: usize,
    peer_failure_count: u8,
    proof_mismatch_count: u8,
}

#[derive(Default)]
struct ActiveGroupSlab {
    slots: Vec<Option<ActiveGroup>>,
    free_slots: Vec<usize>,
    active_accounts: FxHashSet<H256>,
    preexisting_healed: FxHashSet<H256>,
}

impl ActiveGroupSlab {
    fn insert(&mut self, entry: ActiveGroup, preexisting_healed_accounts: &[H256]) -> usize {
        for &acct in entry.group.owners.accounts() {
            self.active_accounts.insert(acct);
        }
        for &acct in preexisting_healed_accounts {
            self.preexisting_healed.insert(acct);
        }
        if let Some(id) = self.free_slots.pop()
            && let Some(slot) = self.slots.get_mut(id)
        {
            *slot = Some(entry);
            return id;
        }
        let id = self.slots.len();
        self.slots.push(Some(entry));
        id
    }

    #[inline]
    fn get(&self, id: usize) -> Option<&ActiveGroup> {
        self.slots.get(id).and_then(Option::as_ref)
    }

    #[inline]
    fn get_mut(&mut self, id: usize) -> Option<&mut ActiveGroup> {
        self.slots.get_mut(id).and_then(Option::as_mut)
    }

    #[inline]
    fn is_deferred(&self, id: usize) -> bool {
        self.get(id).is_none_or(|g| g.deferred_stale)
    }

    #[inline]
    fn active_account_count(&self) -> usize {
        self.active_accounts.len()
    }

    fn take_and_free(&mut self, id: usize) -> Option<ActiveGroup> {
        let entry = self.slots.get_mut(id).and_then(Option::take)?;
        for &acct in entry.group.owners.accounts() {
            self.active_accounts.remove(&acct);
        }
        self.free_slots.push(id);
        Some(entry)
    }

    /// Finalize a completed slot (recording `verified_storage_roots` and updating stats) and
    /// reclaim its slab slot immediately so active memory stays strictly bounded.
    fn finalize_and_free(
        &mut self,
        id: usize,
        roots: &mut AccountStorageRoots,
        clean_empty_scope: CleanEmptyScope<'_>,
        stats: &mut StorageIngestStats,
    ) {
        let Some(entry) = self.take_and_free(id) else {
            return;
        };
        if entry.completed && !entry.deferred_stale {
            for &account in entry.group.owners.accounts() {
                roots.incomplete_bulk_accounts.remove(&account);
                let was_preexisting = self.preexisting_healed.remove(&account);
                if entry.started_from_zero
                    && clean_empty_scope.is_clean_empty(account)
                    && !was_preexisting
                    && !roots.is_persisted_storage(&account)
                    && roots.healed_accounts.contains(&account)
                    && !roots
                        .verified_storage_roots
                        .contains_key_hot(&account)
                        .unwrap_or_else(|| roots.verified_storage_roots.contains_key(&account))
                {
                    roots.healed_accounts.remove(&account);
                    stats.clean_multi_interval_verified =
                        stats.clean_multi_interval_verified.saturating_add(1);
                }
                if !roots.healed_accounts.contains(&account) {
                    roots.record_verified_storage_root(account, entry.group.root);
                    // P2-2: Retire partial-write touched provenance once durable verification
                    // supersedes it (future pivot invalidation sets `FLAG_PERSISTED_STORAGE`).
                    stats.touched_accounts.remove(&account);
                } else {
                    // P1-5: All intervals of this contract are now complete on disk (not
                    // clean-empty eligible, so awaiting local-root verification / delta heal).
                    // Mark delta-heal eligible + persisted so subsequent pivot rotations never
                    // re-download the entire contract from zero!
                    roots.mark_delta_heal_eligible(account);
                    roots.mark_persisted_storage(account);
                    roots.clear_cross_pivot_retry(&account);
                }
                stats.accounts_completed = stats.accounts_completed.saturating_add(1);
            }
        } else {
            for &account in entry.group.owners.accounts() {
                self.preexisting_healed.remove(&account);
            }
        }
    }
}

type StorageInterval = (H256, H256);
type GroupedMemoryAccounts = (
    Vec<FlatStorageGroup>,
    Vec<Vec<StorageInterval>>,
    u64,
    Option<FxHashSet<H256>>,
);

/// Offload a shard-batched `VerifiedStorageRoots` lookup for `accounts` onto `spawn_blocking`,
/// reusing an existing `cycle_guard` so callers owning `ParallelFlatStorageWriters` NEVER
/// re-acquire `snap_cycle_barrier.read_owned().await`.
///
/// Unconditionally returns `verified_roots` alongside the inner `Result` so callers always
/// restore ownership of the map (and its spill files) BEFORE propagating any lookup error.
async fn batch_lookup_verified_roots_blocking(
    cycle_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    verified_roots: VerifiedStorageRoots,
    accounts: Vec<H256>,
) -> Result<
    (
        VerifiedStorageRoots,
        Result<FxHashMap<H256, H256>, SyncError>,
    ),
    SyncError,
> {
    if accounts.is_empty() || verified_roots.is_empty() {
        return Ok((verified_roots, Ok(FxHashMap::default())));
    }
    tokio::task::spawn_blocking(move || {
        let _cycle_guard = cycle_guard;
        let mut per_shard: [Vec<H256>; SHARD_COUNT] = Default::default();
        for acct in accounts {
            let shard = shard_for_account(acct);
            if let Some(bucket) = per_shard.get_mut(shard) {
                bucket.push(acct);
            }
        }
        let mut found_map: FxHashMap<H256, H256> = FxHashMap::default();
        for (shard, keys) in per_shard.iter_mut().enumerate() {
            if keys.is_empty() {
                continue;
            }
            keys.sort_unstable();
            keys.dedup();
            match verified_roots.try_lookup_sorted_shard_keys(shard, keys) {
                Ok(matches) => {
                    for (&acct, val) in keys.iter().zip(matches) {
                        if let Some(root) = val {
                            found_map.insert(acct, root);
                        }
                    }
                }
                Err(err) => {
                    return (
                        verified_roots,
                        Err(SyncError::FileSystem(format!(
                            "verified roots shard {shard} batch read: {err}"
                        ))),
                    );
                }
            }
        }
        (verified_roots, Ok(found_map))
    })
    .await
    .map_err(|e| SyncError::FileSystem(format!("verified roots batch lookup join: {e}")))
}

/// Offload a batch of `VerifiedStorageRoots::try_insert` mutations (which may trigger spill
/// reads or full shard rewrites) onto `spawn_blocking` using the existing `cycle_guard`,
/// unconditionally returning `verified_roots` alongside the inner `Result`.
async fn batch_insert_verified_roots_blocking(
    cycle_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    mut verified_roots: VerifiedStorageRoots,
    inserts: Vec<(H256, H256)>,
) -> Result<(VerifiedStorageRoots, Result<(), SyncError>), SyncError> {
    if inserts.is_empty() {
        return Ok((verified_roots, Ok(())));
    }
    tokio::task::spawn_blocking(move || {
        let _cycle_guard = cycle_guard;
        for (acct, root) in inserts {
            if let Err(err) = verified_roots.try_insert_no_prev(acct, root) {
                return (
                    verified_roots,
                    Err(SyncError::FileSystem(format!(
                        "early verified roots spill: {err}"
                    ))),
                );
            }
        }
        (verified_roots, Ok(()))
    })
    .await
    .map_err(|e| SyncError::FileSystem(format!("verified roots batch insert join: {e}")))
}

/// Pop up to `max_accounts` pending contracts from `roots.accounts_with_storage_root` (preserving
/// any existing partial intervals), deduplicating identical roots in-place via sorted `Vec`.
/// Offloads BOTH missing staged-account lookups AND spilled `VerifiedStorageRoots` shard-batch
/// checks onto `spawn_blocking` reusing the active writer `cycle_guard` so Tokio async executor
/// threads never perform synchronous disk I/O or nested barrier acquisitions.
/// Returns `(ordered_groups, group_intervals, reused_count, prior_verified_set)`.
async fn pop_and_group_memory_accounts(
    roots: &mut AccountStorageRoots,
    staging: &Arc<SnapFlatStaging>,
    cycle_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    active_accounts: &FxHashSet<H256>,
    max_accounts: usize,
) -> Result<GroupedMemoryAccounts, SnapError> {
    let cap = roots.accounts_with_storage_root.len().min(max_accounts);
    let mut candidates: Vec<(H256, Option<H256>, Vec<StorageInterval>)> = Vec::with_capacity(cap);
    let mut has_missing_roots = false;

    for (&account, (known_root, intervals)) in &roots.accounts_with_storage_root {
        if active_accounts.contains(&account) {
            continue;
        }
        if known_root.is_none() {
            has_missing_roots = true;
        }
        candidates.push((account, *known_root, intervals.clone()));
        if candidates.len() >= max_accounts {
            break;
        }
    }

    let need_blocking_io = has_missing_roots || !roots.verified_storage_roots.is_empty();

    let (to_remove, mut pairs, reused, prior_verified) = if !need_blocking_io {
        let mut to_remove = Vec::with_capacity(candidates.len());
        let mut pairs = Vec::with_capacity(candidates.len());
        for (account, known_root, intervals) in candidates {
            let root = known_root.ok_or_else(|| {
                SnapError::InternalError(
                    "missing staged account while grouping storage ranges".into(),
                )
            })?;
            to_remove.push(account);
            if root != *ethrex_common::constants::EMPTY_TRIE_HASH {
                pairs.push((root, account, intervals));
            }
        }
        (to_remove, pairs, 0u64, Some(FxHashSet::default()))
    } else {
        // Move `verified_storage_roots` into the guarded blocking task and restore it on all
        // normal and lookup-error returns (a blocking-task panic or cancellation aborts the round).
        let verified_roots = std::mem::take(&mut roots.verified_storage_roots);
        let st = Arc::clone(staging);
        let (verified_roots, work_res) = tokio::task::spawn_blocking(move || {
            let _cycle_guard = cycle_guard;
            // Transient (`Streaming`, waitable) account reader cache: this self-contained
            // read-only task drops `acct_cache` BEFORE opening verified-root spill files and
            // never acquires any `io_lock`, so concurrent writers wait cleanly instead of
            // aborting under tight `RLIMIT_NOFILE`.
            let mut acct_cache = AccountShardReaderCache::new_transient();
            let mut resolved: Vec<(H256, H256, Vec<StorageInterval>)> =
                Vec::with_capacity(candidates.len());
            for (account, known_root, intervals) in candidates {
                let root = match known_root {
                    Some(r) => r,
                    None => match st.get_account_cached(&mut acct_cache, account) {
                        Ok(Some(acct_state)) => acct_state.storage_root,
                        Ok(None) => {
                            return (
                                verified_roots,
                                Err(SyncError::FileSystem(
                                    "missing staged account while grouping storage ranges".into(),
                                )),
                            );
                        }
                        Err(err) => return (verified_roots, Err(err)),
                    },
                };
                resolved.push((account, root, intervals));
            }
            drop(acct_cache);

            // Batch spilled verified-root checks per shard in sorted account order (zero
            // Tokio worker blocking, delegating sparse vs dense spilled-shard scan strategy to
            // `VerifiedStorageRoots::try_lookup_sorted_shard_batch`). Also records every
            // account with ANY prior verified root so `admit_groups` never repeats disk reads.
            let mut per_shard_queries: [Vec<(H256, H256)>; SHARD_COUNT] = Default::default();
            for (account, root, _intervals) in &resolved {
                if *root != *ethrex_common::constants::EMPTY_TRIE_HASH {
                    let shard = shard_for_account(*account);
                    if let Some(bucket) = per_shard_queries.get_mut(shard) {
                        bucket.push((*account, *root));
                    }
                }
            }
            let mut already_verified: FxHashSet<H256> = FxHashSet::default();
            let mut prior_verified: FxHashSet<H256> = FxHashSet::default();
            for (shard, queries) in per_shard_queries.iter_mut().enumerate() {
                if queries.is_empty() {
                    continue;
                }
                queries.sort_unstable_by_key(|(acct, _)| *acct);
                match verified_roots.try_lookup_sorted_shard_batch(shard, queries) {
                    Ok(matches) => {
                        for ((acct, expected_root), found) in queries.iter().zip(matches) {
                            if let Some(found_root) = found {
                                prior_verified.insert(*acct);
                                if found_root == *expected_root {
                                    already_verified.insert(*acct);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        return (
                            verified_roots,
                            Err(SyncError::FileSystem(format!(
                                "verified roots shard {shard} batch read: {err}"
                            ))),
                        );
                    }
                }
            }

            let mut to_remove = Vec::with_capacity(resolved.len());
            let mut pairs = Vec::with_capacity(resolved.len());
            let mut reused = 0u64;
            for (account, root, intervals) in resolved {
                to_remove.push(account);
                if root == *ethrex_common::constants::EMPTY_TRIE_HASH {
                    continue;
                }
                if intervals.is_empty() && already_verified.contains(&account) {
                    reused = reused.saturating_add(1);
                    continue;
                }
                pairs.push((root, account, intervals));
            }
            (
                verified_roots,
                Ok((to_remove, pairs, reused, Some(prior_verified))),
            )
        })
        .await
        .map_err(|e| SnapError::InternalError(e.to_string()))?;
        roots.verified_storage_roots = verified_roots;
        work_res.map_err(|e| SnapError::InternalError(e.to_string()))?
    };

    for acct in to_remove {
        roots.accounts_with_storage_root.remove(&acct);
    }
    roots.reused_storage_accounts = roots.reused_storage_accounts.saturating_add(reused);

    pairs.sort_unstable_by_key(|(root, _, ivs)| (*root, !ivs.is_empty()));
    let mut ordered_groups = Vec::new();
    let mut ordered_ivs = Vec::new();
    let mut shared_groups = Vec::new();
    let mut it = pairs.into_iter().peekable();
    while let Some((root, first_acct, group_iv)) = it.next() {
        // P2-7: Never merge owners that carry existing partial intervals into a shared group,
        // preserving exact per-owner interval provenance!
        if !group_iv.is_empty() {
            ordered_groups.push(FlatStorageGroup {
                root,
                owners: FlatStorageOwners::One(first_acct),
            });
            ordered_ivs.push(group_iv);
            continue;
        }
        let mut owners = FlatStorageOwners::One(first_acct);
        while it
            .peek()
            .is_some_and(|(r, _, ivs)| *r == root && ivs.is_empty())
        {
            if let Some((_, next_acct, _)) = it.next() {
                owners.push(next_acct);
            }
        }
        let group = FlatStorageGroup { root, owners };
        match group.owners {
            FlatStorageOwners::One(_) => {
                ordered_groups.push(group);
                ordered_ivs.push(Vec::new());
            }
            FlatStorageOwners::Shared(_) => {
                shared_groups.push((group, Vec::new()));
            }
        }
    }
    drop(it);
    shared_groups.sort_by_key(|(group, _)| std::cmp::Reverse(group.owners.accounts().len()));
    let shared_count = shared_groups.len();
    ordered_groups.reserve_exact(shared_count);
    ordered_ivs.reserve_exact(shared_count);
    for (g, iv) in shared_groups {
        ordered_groups.push(g);
        ordered_ivs.push(iv);
    }
    ordered_groups.rotate_right(shared_count);
    ordered_ivs.rotate_right(shared_count);
    Ok((ordered_groups, ordered_ivs, reused, prior_verified))
}

/// Group raw `(account_hash, storage_root)` pairs streamed from disk staging in-place by
/// `storage_root` (putting shared proxy roots first for immediate deduplication).
fn group_raw_storage_pairs(mut pairs: Vec<(H256, H256)>) -> Vec<FlatStorageGroup> {
    pairs.sort_unstable_by_key(|&(acct, root)| (root, acct));
    let mut ordered = Vec::new();
    let mut shared = Vec::new();
    let mut it = pairs.into_iter().peekable();
    while let Some((first_acct, root)) = it.next() {
        let mut owners = FlatStorageOwners::One(first_acct);
        while let Some(&(next_acct, _)) = it.peek().filter(|&&(_, r)| r == root) {
            it.next();
            owners.push(next_acct);
        }
        let group = FlatStorageGroup { root, owners };
        match group.owners {
            FlatStorageOwners::One(_) => ordered.push(group),
            FlatStorageOwners::Shared(_) => shared.push(group),
        }
    }
    drop(it);
    shared.sort_by_key(|group| std::cmp::Reverse(group.owners.accounts().len()));
    let shared_count = shared.len();
    ordered.reserve_exact(shared_count);
    ordered.extend(shared);
    ordered.rotate_right(shared_count);
    ordered
}

/// Download verified storage ranges directly into [`SnapFlatStaging`] using 16 parallel
/// shard writers, a continuous sliding-window feeder (zero wave-drain barriers), bounded
/// cross-window shared-root deduplication, decoupled 384-worker network concurrency, unchanged-root
/// reuse, prompt staleness exit, and stall watchdog diagnostics.
pub async fn stream_storage_ranges_flat(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    pivot_header: &BlockHeader,
    staging: &Arc<SnapFlatStaging>,
    deferral_mode: StorageRangeDeferralMode,
    replace_existing_slots: bool,
    clean_empty_scope: CleanEmptyScope<'_>,
) -> Result<StorageIngestStats, SyncError> {
    stream_storage_ranges_flat_with_cursor(
        peers,
        account_storage_roots,
        None,
        pivot_header,
        staging,
        deferral_mode,
        replace_existing_slots,
        clean_empty_scope,
    )
    .await
}

/// Sliding-window bulk flat-storage downloader with optional disk-backed
/// [`StagingPendingStorageCursor`]. When `disk_cursor` is `Some`, contract accounts are streamed
/// directly from on-disk flat account shards in bounded 250k batches instead of holding a 29M-entry
/// in-memory `BTreeMap` (~3.13 GiB).
#[allow(clippy::too_many_arguments)]
pub async fn stream_storage_ranges_flat_with_cursor(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    disk_cursor: Option<&mut StagingPendingStorageCursor>,
    pivot_header: &BlockHeader,
    staging: &Arc<SnapFlatStaging>,
    deferral_mode: StorageRangeDeferralMode,
    replace_existing_slots: bool,
    clean_empty_scope: CleanEmptyScope<'_>,
) -> Result<StorageIngestStats, SyncError> {
    stream_storage_ranges_flat_with_cursor_and_history(
        peers,
        account_storage_roots,
        disk_cursor,
        pivot_header,
        staging,
        deferral_mode,
        replace_existing_slots,
        clean_empty_scope,
        None,
        None,
    )
    .await
}

/// Same as [`stream_storage_ranges_flat_with_cursor`], optionally polling an overlapped
/// [`PendingHistoryBridge`] non-blockingly so `0..pivot` historical header downloads overlap
/// completely with Bulk Storage while immediately waking the background bytecode downloader once
/// headers arrive (or aborting Bulk Storage immediately if header download fails), and optionally
/// notifying a [`StreamingV6BulkCoordinator`] as each byte-shard becomes quiescent.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    clippy::too_many_arguments
)]
pub async fn stream_storage_ranges_flat_with_cursor_and_history(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    mut disk_cursor: Option<&mut StagingPendingStorageCursor>,
    pivot_header: &BlockHeader,
    staging: &Arc<SnapFlatStaging>,
    deferral_mode: StorageRangeDeferralMode,
    replace_existing_slots: bool,
    clean_empty_scope: CleanEmptyScope<'_>,
    mut pending_history: Option<PendingHistoryBridge<'_>>,
    mut v6_stream: Option<&mut StreamingV6BulkCoordinator>,
) -> Result<StorageIngestStats, SyncError> {
    let allow_bounded_deferral = deferral_mode.allow_bounded_deferral();
    let roots_may_be_stale = deferral_mode.roots_may_be_stale();
    let track_progressed = matches!(
        deferral_mode,
        StorageRangeDeferralMode::FreshRootsBoundedDeferral
    );
    let track_dispatched_failures = !matches!(
        deferral_mode,
        StorageRangeDeferralMode::FreshRootsInitialBulk
    );
    let empty_defer_threshold: u8 = if roots_may_be_stale { 2 } else { 16 };
    let peer_fail_defer_threshold: u8 = if roots_may_be_stale { 4 } else { 16 };
    let proof_mismatch_defer_threshold: u8 = if roots_may_be_stale { 2 } else { 6 };
    let staleness_timestamp = calculate_staleness_timestamp(pivot_header.timestamp);
    let round_start = Instant::now();
    METRICS
        .current_step
        .set(CurrentStepValue::RequestingStorageRanges);

    let mut stats = StorageIngestStats::default();
    let mut slab = ActiveGroupSlab::default();
    let mut shared_root_cache = SharedRootCache::default();
    let mut tasks_queue_not_started = VecDeque::<FlatStorageTask>::new();
    account_storage_roots
        .verified_storage_roots
        .attach_staging(staging);
    let writers = ParallelFlatStorageWriters::spawn_with_cycle_guard(
        staging.clone(),
        v6_stream
            .as_deref()
            .and_then(StreamingV6BulkCoordinator::cycle_guard),
    )
    .await;

    let _stall_probe = StallProbe::start();
    let mut worker_set: JoinSet<(FlatStorageTaskResult, Option<Arc<OwnedSemaphorePermit>>)> =
        JoinSet::new();
    let mut inflight_tasks: FxHashMap<tokio::task::Id, FlatStorageTask> = FxHashMap::default();
    // P1-3: Share the long-lived pipeline storage response semaphore across initial bulk, pivot
    // rotations, and post-heal recovery rounds so late decoded frames still draining from peer
    // mailboxes count against the next round's budget!
    let response_budget = Arc::clone(&account_storage_roots.storage_response_budget.0);
    let mut outstanding = 0usize;
    let mut consecutive_stale_responses: u32 = 0;
    let mut mass_stale_triggered = false;
    const MAX_CONSECUTIVE_STALE_RESPONSES: u32 = 64;
    let mut peers_busy = false;
    let mut budget_busy = false;
    let mark_deferred_post_heal = matches!(
        deferral_mode,
        StorageRangeDeferralMode::FreshRootsInitialBulk
    );

    let mut progress_window = Instant::now();
    let mut last_v6_quiescent_check = Instant::now();
    let mut pending_v6_submissions: Vec<PendingV6Submission> = Vec::new();
    let progress_at_start = disk_cursor.as_deref().map_or(1.0, |c| c.progress());
    let wire_at_start = WIRE_BYTES.storage_and_all();
    let mut last_overrun_check = Instant::now();
    let mut telemetry_window_start = SNAP_TELEMETRY.snapshot();
    let mut serving_peers: HashSet<H256> = HashSet::new();
    let mut failed_batches = 0u64;
    let mut last_slot_progress = Instant::now();
    let mut last_stall_warn = Instant::now();
    let mut loop_err: Option<SyncError> = None;

    // Admit grouped accounts into `slab` and `tasks_queue_not_started`, serving cross-window
    // cached shared proxy roots immediately without wire traffic. On any writer failure partway
    // through admission, restores all unadmitted groups back into `roots.accounts_with_storage_root`
    // so ownership guarantees hold even on error exits (P2-11).
    #[allow(clippy::too_many_arguments)]
    async fn admit_groups(
        groups: Vec<FlatStorageGroup>,
        mut group_ivs: Vec<Vec<(H256, H256)>>,
        slab: &mut ActiveGroupSlab,
        shared_root_cache: &SharedRootCache,
        tasks_queue: &mut VecDeque<FlatStorageTask>,
        writers: &ParallelFlatStorageWriters,
        roots: &mut AccountStorageRoots,
        known_prior_verified: Option<&FxHashSet<H256>>,
        replace_existing_slots: bool,
        clean_empty_scope: CleanEmptyScope<'_>,
        stats: &mut StorageIngestStats,
    ) -> Result<(), SyncError> {
        let mut bulk_batch: Vec<usize> = Vec::with_capacity(MAX_ADAPTIVE_STORAGE_BATCH);
        let check_preexisting = !matches!(clean_empty_scope, CleanEmptyScope::None);
        // When checking preexisting verified roots on a spilled map without a precomputed set
        // (e.g. disk-feeder batches), offload ONE shard-batched lookup off the Tokio executor,
        // reusing `writers.cycle_guard()` and restoring `verified_storage_roots` before `?`.
        let fetched_prior_verified: Option<FxHashSet<H256>> = if check_preexisting
            && known_prior_verified.is_none()
            && roots.verified_storage_roots.has_spilled_shards()
        {
            let mut to_check: Vec<H256> = Vec::new();
            for group in &groups {
                for &acct in group.owners.accounts() {
                    if !roots.healed_accounts.contains(&acct)
                        && !roots.is_persisted_storage(&acct)
                        && roots
                            .verified_storage_roots
                            .contains_key_hot(&acct)
                            .is_none()
                    {
                        to_check.push(acct);
                    }
                }
            }
            if to_check.is_empty() {
                None
            } else {
                let verified_roots = std::mem::take(&mut roots.verified_storage_roots);
                let (verified_roots, lookup_res) = batch_lookup_verified_roots_blocking(
                    writers.cycle_guard(),
                    verified_roots,
                    to_check,
                )
                .await?;
                roots.verified_storage_roots = verified_roots;
                Some(lookup_res?.into_keys().collect())
            }
        } else {
            None
        };
        let mut groups_iter = groups.into_iter().enumerate();

        while let Some((i, group)) = groups_iter.next() {
            let ivs = if i < group_ivs.len() {
                std::mem::take(&mut group_ivs[i])
            } else {
                Vec::new()
            };

            // Cross-window shared-root deduplication hit for complete small proxies!
            if ivs.is_empty()
                && let Some(cached_slots) = shared_root_cache.get(&group.root)
            {
                let owners = group.owners.accounts();
                let slot_len = cached_slots.len();
                if let Err(err) = writers
                    .push_shared_with_per_account_replace(owners, cached_slots, |acct| {
                        replace_existing_slots
                            && (!clean_empty_scope.is_clean_empty(acct)
                                || roots.healed_accounts.contains(&acct)
                                || roots.is_persisted_storage(&acct)
                                || roots.incomplete_bulk_accounts.contains(&acct)
                                || known_prior_verified.is_some_and(|set| set.contains(&acct))
                                || roots.verified_storage_roots.contains_key_hot(&acct)
                                    == Some(true)
                                || fetched_prior_verified
                                    .as_ref()
                                    .is_some_and(|set| set.contains(&acct)))
                    })
                    .await
                {
                    // Flush any already-allocated slab IDs in `bulk_batch` and restore this +
                    // remaining unadmitted groups back into `roots.accounts_with_storage_root`.
                    if !bulk_batch.is_empty() {
                        tasks_queue.push_back(FlatStorageTask {
                            slot_ids: bulk_batch,
                            start_hash: H256::zero(),
                            end_hash: None,
                            peer_failures: 0,
                        });
                    }
                    for &acct in owners {
                        roots
                            .accounts_with_storage_root
                            .insert(acct, (Some(group.root), Vec::new()));
                    }
                    for (rem_i, rem_group) in groups_iter {
                        let mut rem_ivs = if rem_i < group_ivs.len() {
                            Some(std::mem::take(&mut group_ivs[rem_i]))
                        } else {
                            None
                        };
                        for &acct in rem_group.owners.accounts() {
                            let iv = rem_ivs.take().unwrap_or_default();
                            roots
                                .accounts_with_storage_root
                                .insert(acct, (Some(rem_group.root), iv));
                        }
                    }
                    return Err(SyncError::Snap(err));
                }
                SNAP_TELEMETRY.record_shared_root_cache_hit(owners.len(), slot_len);
                for &account in owners {
                    roots.incomplete_bulk_accounts.remove(&account);
                    if !roots.healed_accounts.contains(&account) {
                        roots.record_verified_storage_root(account, group.root);
                    }
                    stats.accounts_completed = stats.accounts_completed.saturating_add(1);
                }
                continue;
            }

            let preexisting: Vec<H256> = if check_preexisting {
                group
                    .owners
                    .accounts()
                    .iter()
                    .copied()
                    .filter(|acct| {
                        roots.healed_accounts.contains(acct)
                            || roots.is_persisted_storage(acct)
                            || roots.incomplete_bulk_accounts.contains(acct)
                            || known_prior_verified.is_some_and(|set| set.contains(acct))
                            || roots.verified_storage_roots.contains_key_hot(acct) == Some(true)
                            || fetched_prior_verified
                                .as_ref()
                                .is_some_and(|set| set.contains(acct))
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let started_from_zero = ivs.is_empty();
            let active_tasks = if ivs.is_empty() { 1 } else { ivs.len() };
            let intervals_to_queue = if ivs.is_empty() {
                None
            } else {
                Some(ivs.clone())
            };
            let slot_id = slab.insert(
                ActiveGroup {
                    group,
                    intervals: ivs,
                    started_from_zero,
                    completed: false,
                    deferred_stale: false,
                    rep_offset: 0,
                    active_tasks,
                    peer_failure_count: 0,
                    proof_mismatch_count: 0,
                },
                &preexisting,
            );

            if let Some(intervals) = intervals_to_queue {
                if !bulk_batch.is_empty() {
                    tasks_queue.push_back(FlatStorageTask {
                        slot_ids: std::mem::replace(
                            &mut bulk_batch,
                            Vec::with_capacity(MAX_ADAPTIVE_STORAGE_BATCH),
                        ),
                        start_hash: H256::zero(),
                        end_hash: None,
                        peer_failures: 0,
                    });
                }
                for (start_hash, end_hash) in intervals {
                    tasks_queue.push_front(FlatStorageTask {
                        slot_ids: vec![slot_id],
                        start_hash,
                        end_hash: Some(end_hash),
                        peer_failures: 0,
                    });
                }
            } else {
                bulk_batch.push(slot_id);
                if bulk_batch.len() >= MAX_ADAPTIVE_STORAGE_BATCH {
                    tasks_queue.push_back(FlatStorageTask {
                        slot_ids: std::mem::replace(
                            &mut bulk_batch,
                            Vec::with_capacity(MAX_ADAPTIVE_STORAGE_BATCH),
                        ),
                        start_hash: H256::zero(),
                        end_hash: None,
                        peer_failures: 0,
                    });
                }
            }
        }

        if !bulk_batch.is_empty() {
            tasks_queue.push_back(FlatStorageTask {
                slot_ids: bulk_batch,
                start_hash: H256::zero(),
                end_hash: None,
                peer_failures: 0,
            });
        }
        Ok(())
    }

    /// Centralized per-owner deferral helper enforcing `MAX_BULK_HEALED_CAP` and
    /// `MAX_POST_HEAL_DEFERRED_ACCOUNTS` per individual account across ALL deferral paths (P1-2).
    /// Any owner that would overshoot `MAX_BULK_HEALED_CAP` under sustained global peer outage is
    /// returned to `accounts_with_storage_root` (bounded by `SLIDING_WINDOW_MAX_ACCOUNTS`).
    fn defer_owners_to_healing(
        roots: &mut AccountStorageRoots,
        owners: &[H256],
        fallback_root: H256,
        mark_post_heal: bool,
        track_dispatched: bool,
        stats: &mut StorageIngestStats,
    ) -> u64 {
        let mut deferred = 0u64;
        for &acct in owners {
            if roots.healed_accounts.contains(&acct)
                || roots.healed_accounts.len() < MAX_BULK_HEALED_CAP
            {
                roots.healed_accounts.insert(acct);
                roots.incomplete_bulk_accounts.insert(acct);
                roots.accounts_with_storage_root.remove(&acct);
                if mark_post_heal
                    && roots.post_heal_deferred_count < MAX_POST_HEAL_DEFERRED_ACCOUNTS
                {
                    roots.mark_post_heal_deferred(acct);
                }
                if track_dispatched {
                    stats.dispatched_failed_accounts.insert(acct);
                }
                deferred = deferred.saturating_add(1);
            } else {
                roots
                    .accounts_with_storage_root
                    .insert(acct, (Some(fallback_root), Vec::new()));
            }
        }
        deferred
    }

    let loop_res: Result<(), SyncError> = async {
        loop {
            if let Some(bridge) = pending_history.as_mut() {
                match bridge.poll_status() {
                    PendingHistoryPoll::Pending | PendingHistoryPoll::AlreadyReady => {}
                    PendingHistoryPoll::JustCompleted => {
                        if bridge.break_on_ready_if_proactive()
                            && crate::sync::snap_sync::pivot_needs_proactive_storage_refresh(
                                pivot_header,
                                current_unix_time(),
                            )
                            && (disk_cursor.as_deref().is_some_and(|c| !c.is_exhausted())
                                || !account_storage_roots.accounts_with_storage_root.is_empty()
                                || slab.active_account_count() > 0)
                        {
                            let now = current_unix_time();
                            let progress = disk_cursor.as_deref().map_or(1.0, |c| c.progress());
                            if crate::sync::snap_sync::rest_fits_on_pivot(
                                pivot_header.timestamp,
                                now,
                                round_start.elapsed(),
                                progress_at_start,
                                progress,
                                storage_share(wire_at_start),
                            ) {
                                info!(
                                    pivot = pivot_header.number,
                                    pivot_age_s = now.saturating_sub(pivot_header.timestamp),
                                    progress,
                                    "Historical headers are complete; keeping the pivot, as bulk storage is projected to finish on it"
                                );
                                stats.kept_aged_pivot = true;
                                continue;
                            }
                            info!(
                                pivot = pivot_header.number,
                                pivot_age_s =
                                    current_unix_time().saturating_sub(pivot_header.timestamp),
                                "Overlapped historical headers completed while pivot exceeds proactive refresh age; breaking bulk storage round to refresh pivot before streaming EthrexDB v6 shards"
                            );
                            stats.history_ready_for_proactive_refresh = true;
                            break;
                        }
                    }
                    PendingHistoryPoll::Failed => {
                        stats.history_failed = true;
                        break;
                    }
                }
            }
            if last_overrun_check.elapsed() >= OVERRUN_CHECK_INTERVAL
                && let Some(bridge) = pending_history.as_ref()
                && bridge.break_on_projected_overrun
                && bridge.rx.is_none()
                && let Some(cursor) = disk_cursor.as_deref()
            {
                last_overrun_check = Instant::now();
                let progress = cursor.progress();
                let now = current_unix_time();
                if let Some(remaining) = crate::sync::snap_sync::projected_pivot_overrun(
                    pivot_header.timestamp,
                    now,
                    round_start.elapsed(),
                    progress_at_start,
                    progress,
                    storage_share(wire_at_start),
                ) {
                    info!(
                        pivot = pivot_header.number,
                        pivot_age_s = now.saturating_sub(pivot_header.timestamp),
                        progress,
                        round_elapsed_s = round_start.elapsed().as_secs(),
                        "Bulk storage is projected to outlive its pivot; refreshing the pivot now"
                    );
                    stats.projected_pivot_overrun = Some(remaining);
                    break;
                }
            }
            if let (Some(bridge), Some(cursor)) = (&pending_history, disk_cursor.as_deref()) {
                bridge
                    .block_sync_state
                    .speculative_codes
                    .hold(cursor.progress() >= CODES_HELD_FROM);
            }
            // Continuous sliding-window refill: keep `tasks_queue_not_started` well above
            // `SLIDING_WINDOW_LOW_WATER_TASKS` while strictly enforcing:
            // 1. Active slab `<= SLIDING_WINDOW_MAX_ACCOUNTS` (500k),
            // 2. Combined active slab + pending BTreeMap `<= SLIDING_WINDOW_MAX_ACCOUNTS` before
            //    admitting fresh disk work (P1-1: prevents reconstructing a multi-GiB pending map),
            // 3. Recovery-set backpressure `healed_accounts.len() < MAX_BULK_HEALED_CAP` before
            //    admitting fresh disk work (P1-2).
            let feeder_has_more = !account_storage_roots.accounts_with_storage_root.is_empty()
                || disk_cursor.as_ref().is_some_and(|c| !c.is_exhausted());

            if feeder_has_more
                && tasks_queue_not_started.len() < SLIDING_WINDOW_LOW_WATER_TASKS
                && slab.active_account_count()
                    <= SLIDING_WINDOW_MAX_ACCOUNTS.saturating_sub(SLIDING_WINDOW_REFILL_BATCH)
                && !block_is_stale(pivot_header)
                && !mass_stale_triggered
            {
                let has_mem = !account_storage_roots.accounts_with_storage_root.is_empty();
                let in_mem_before_refill = slab
                    .active_account_count()
                    .saturating_add(account_storage_roots.accounts_with_storage_root.len());
                let combined_disk_headroom =
                    SLIDING_WINDOW_MAX_ACCOUNTS.saturating_sub(in_mem_before_refill);
                // P1-3: Reserve active slab accounts against `MAX_BULK_HEALED_CAP` for BOTH
                // memory retries and disk admission so active multi-interval splits cannot
                // overshoot the 1M healing ceiling.
                let heal_headroom = MAX_BULK_HEALED_CAP.saturating_sub(
                    account_storage_roots
                        .healed_accounts
                        .len()
                        .saturating_add(slab.active_account_count()),
                );
                let can_admit_disk = disk_cursor.as_ref().is_some_and(|c| !c.is_exhausted())
                    && combined_disk_headroom > 0
                    && heal_headroom > 0;
                // P1-6 + P1-4 fairness guarantee: when BOTH memory retries and unscanned disk
                // accounts have headroom, guarantee `disk_cursor` ALWAYS gets at least half the
                // available `heal_headroom` (strictly alternating when `heal_headroom == 1`) so
                // repeatedly mutating memory retries can never starve `disk_cursor`!
                let mem_cap = if has_mem && can_admit_disk {
                    if heal_headroom == 1 {
                        let prefer_disk = disk_cursor
                            .as_deref_mut()
                            .is_some_and(|cursor| {
                                let prev = cursor.prefer_disk_on_tie;
                                cursor.prefer_disk_on_tie = !prev;
                                prev
                            });
                        usize::from(!prefer_disk)
                    } else {
                        (SLIDING_WINDOW_REFILL_BATCH / 2).min(heal_headroom / 2)
                    }
                } else {
                    SLIDING_WINDOW_REFILL_BATCH.min(heal_headroom)
                };
                let mut admitted_from_mem = 0usize;
                if has_mem && mem_cap > 0 {
                    let (groups, ivs, reused, prior_verified) = pop_and_group_memory_accounts(
                        account_storage_roots,
                        staging,
                        writers.cycle_guard(),
                        &slab.active_accounts,
                        mem_cap,
                    )
                    .await?;
                    stats.accounts_reused = stats.accounts_reused.saturating_add(reused);
                    if !groups.is_empty() {
                        admitted_from_mem = groups
                            .iter()
                            .map(|g| g.owners.accounts().len())
                            .sum();
                        admit_groups(
                            groups,
                            ivs,
                            &mut slab,
                            &shared_root_cache,
                            &mut tasks_queue_not_started,
                            &writers,
                            account_storage_roots,
                            prior_verified.as_ref(),
                            replace_existing_slots,
                            clean_empty_scope,
                            &mut stats,
                        )
                        .await?;
                    }
                }
                let in_mem_after_mem = slab
                    .active_account_count()
                    .saturating_add(account_storage_roots.accounts_with_storage_root.len());
                let post_mem_disk_headroom =
                    SLIDING_WINDOW_MAX_ACCOUNTS.saturating_sub(in_mem_after_mem);
                let post_mem_heal_headroom = MAX_BULK_HEALED_CAP.saturating_sub(
                    account_storage_roots
                        .healed_accounts
                        .len()
                        .saturating_add(slab.active_account_count()),
                );
                let disk_budget = SLIDING_WINDOW_REFILL_BATCH
                    .saturating_sub(admitted_from_mem)
                    .min(post_mem_disk_headroom)
                    .min(post_mem_heal_headroom);
                if disk_budget > 0
                    && !block_is_stale(pivot_header)
                    && let Some(cursor) = disk_cursor.as_deref_mut()
                    && !cursor.is_exhausted()
                {
                    let wait = Wait::CursorRefill.start();
                    let (raw_pairs, reused) = cursor
                        .next_pending_batch(
                            staging,
                            Some(writers.cycle_guard()),
                            account_storage_roots,
                            &slab.active_accounts,
                            staleness_timestamp,
                            disk_budget,
                        )
                        .await?;
                    drop(wait);
                    account_storage_roots.reused_storage_accounts = account_storage_roots
                        .reused_storage_accounts
                        .saturating_add(reused);
                    stats.accounts_reused = stats.accounts_reused.saturating_add(reused);
                    if !raw_pairs.is_empty() {
                        let groups = group_raw_storage_pairs(raw_pairs);
                        // `next_pending_batch` already checked every returned contract against
                        // `verified_storage_roots` (skipping matches and removing mismatches while
                        // setting `FLAG_PERSISTED_STORAGE`), so no contract in `groups` exists in
                        // `verified_storage_roots` — skip redundant spilled-shard disk lookups.
                        let empty_prior_verified = FxHashSet::default();
                        admit_groups(
                            groups,
                            Vec::new(),
                            &mut slab,
                            &shared_root_cache,
                            &mut tasks_queue_not_started,
                            &writers,
                            account_storage_roots,
                            Some(&empty_prior_verified),
                            replace_existing_slots,
                            clean_empty_scope,
                            &mut stats,
                        )
                        .await?;
                    }
                }
            }

            let more_pending = !account_storage_roots.accounts_with_storage_root.is_empty()
                || disk_cursor.as_ref().is_some_and(|c| !c.is_exhausted());
            // Hand byte-shards whose last writes reached disk to the background v6 builders.
            let mut idx = 0usize;
            while let Some(pending) = pending_v6_submissions.get_mut(idx) {
                match pending.flushed.try_recv() {
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                        idx = idx.saturating_add(1);
                        continue;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        return Err(SyncError::Snap(SnapError::InternalError(
                            "flat storage shard writer dropped before flush ack".into(),
                        )));
                    }
                    Ok(res) => res?,
                }
                let done = pending_v6_submissions.swap_remove(idx);
                let submitted_bytes = done.byte_shards.len();
                if let Some(stream) = v6_stream.as_deref_mut()
                    && stream.submit_quiescent_byte_shards(done.top_shard, done.byte_shards)
                {
                    debug!(
                        top_shard = done.top_shard,
                        submitted_bytes,
                        v6_prebuilt_shards = stream.pre_built_count(),
                        "Submitted quiescent byte-shards for overlapped EthrexDB v6 build+verify"
                    );
                }
            }
            if last_v6_quiescent_check.elapsed() >= V6_QUIESCENT_CHECK_INTERVAL
                && let Some(stream) = v6_stream.as_deref()
                && stream.is_background_active()
                && stream.pivot_state_root() == pivot_header.state_root
                && !roots_may_be_stale
                && !block_is_stale(pivot_header)
                && !mass_stale_triggered
                && !account_storage_roots.has_healed_overflow()
                && let Some(cursor) = disk_cursor.as_deref()
            {
                last_v6_quiescent_check = Instant::now();
                let beside_writers = stream.builds_beside_writers();
                let mut candidates: [Vec<u8>; SHARD_COUNT] = Default::default();
                for b in 0..=u8::MAX {
                    let top = usize::from(b >> 4);
                    let last_needed = if beside_writers { b } else { b | 0x0f };
                    if cursor.has_passed_byte_shard(last_needed)
                        && !stream.is_byte_shard_submitted(b)
                        && !pending_v6_submissions.iter().any(|p| p.top_shard == top)
                        && let Some(bytes) = candidates.get_mut(top)
                    {
                        bytes.push(b);
                    }
                }
                if candidates.iter().any(|bytes| !bytes.is_empty()) {
                    // Accounts that may still be written: in flight, awaiting a retry, or healing.
                    let mut busy = ByteShardSet::default();
                    for acct in slab
                        .active_accounts
                        .iter()
                        .chain(account_storage_roots.accounts_with_storage_root.keys())
                        .chain(account_storage_roots.healed_accounts.iter())
                    {
                        busy.insert(acct.0[0]);
                    }
                    for (top_shard, mut byte_shards) in candidates.into_iter().enumerate() {
                        keep_idle_byte_shards(&mut byte_shards, top_shard, &busy, beside_writers);
                        if !byte_shards.is_empty()
                            && let Some(flushed) = writers.try_begin_flush_shard(top_shard)?
                        {
                            pending_v6_submissions.push(PendingV6Submission {
                                top_shard,
                                byte_shards,
                                flushed,
                            });
                        }
                    }
                }
            }
            if tasks_queue_not_started.is_empty() && outstanding == 0 {
                if !more_pending {
                    break;
                }
                // P1-1 + P1-2: If no work is queued or in flight AND admission is blocked by
                // recovery-set saturation (whether or not pending memory retries remain!), exit
                // cleanly with `needs_healing_flush = true` so the caller drains a bounded
                // healing pass while preserving `accounts_with_storage_root`!
                let heal_saturated = account_storage_roots
                    .healed_accounts
                    .len()
                    .saturating_add(slab.active_account_count())
                    >= MAX_BULK_HEALED_CAP;
                if heal_saturated {
                    stats.needs_healing_flush = true;
                    break;
                }
            }

            if progress_window.elapsed() >= Duration::from_secs(10) {
                let elapsed = progress_window.elapsed();
                let snap_peers = peers
                    .peer_table
                    .peer_count_by_capabilities(SUPPORTED_SNAP_CAPABILITIES.to_vec())
                    .await
                    .unwrap_or(0);
                let telemetry_now = SNAP_TELEMETRY.snapshot();
                let report = telemetry_now.report_since(&telemetry_window_start, elapsed);
                let sched = peers.snap_scheduler.summary(Instant::now());
                let pivot_age_s = current_unix_time().saturating_sub(pivot_header.timestamp);
                info!(
                    pivot = pivot_header.number,
                    pivot_age_s,
                    snap_peers,
                    serving_peers = serving_peers.len(),
                    proven_peers = sched.proven_peers,
                    cooled_down_peers = sched.cooled_down_peers,
                    banned_peers = sched.banned_peers,
                    top_peer_bps = sched.top_peer_bps,
                    median_rtt_ms = sched.median_rtt_ms,
                    failed_batches,
                    network_bytes_per_sec = report.network_bytes_per_sec,
                    unique_verified_slots_per_sec = report.unique_verified_slots_per_sec,
                    persisted_slots_per_sec = report.persisted_slots_per_sec,
                    shared_root_dedup_slots = report.shared_root_dedup_slots,
                    wait_peer_ms = report.wait_peer_ms,
                    verify_cpu_ms = report.verify_cpu_ms,
                    disk_write_ms = report.disk_write_ms,
                    rebuild_ms = report.rebuild_ms,
                    healing_ms = report.healing_ms,
                    hedges_triggered = report.hedges_triggered,
                    hedges_won = report.hedges_won,
                    slots_total = stats.slots_downloaded,
                    active_workers = outstanding,
                    queued_tasks = tasks_queue_not_started.len(),
                    active_window_accounts = slab.active_account_count(),
                    shared_cache_roots = shared_root_cache.entries.len(),
                    writer_queue_depth = writers.queue_depth(),
                    reused_accounts = stats.accounts_reused,
                    v6_prebuilt_shards = v6_stream
                        .as_deref()
                        .map_or(0, StreamingV6BulkCoordinator::pre_built_count),
                    "Snap flat storage download progress"
                );
                serving_peers.clear();
                telemetry_window_start = telemetry_now;
                progress_window = Instant::now();
                failed_batches = 0;

                if last_slot_progress.elapsed() >= Duration::from_secs(STORAGE_STALL_WARN_SECS)
                    && last_stall_warn.elapsed() >= Duration::from_secs(STORAGE_STALL_WARN_SECS)
                {
                    warn!(
                        stall_secs = last_slot_progress.elapsed().as_secs(),
                        pivot = pivot_header.number,
                        pivot_age_s,
                        snap_peers,
                        active_workers = outstanding,
                        queued_tasks = tasks_queue_not_started.len(),
                        writer_queue_depth = writers.queue_depth(),
                        ?deferral_mode,
                        "Snap flat storage download stall detected (>10s without new slots)"
                    );
                    last_stall_warn = Instant::now();
                }
            }

            // Never block longer than 1s waiting for a response so staleness is detected promptly.
            let wait_for_resp = tasks_queue_not_started.is_empty()
                || outstanding >= MAX_INFLIGHT_STORAGE_WORKERS
                || budget_busy;
            let waiting_on_peers = wait_for_resp || peers_busy;
            let wait_start = waiting_on_peers.then(Instant::now);
            let joined = if budget_busy && outstanding > 0 {
                let res =
                    tokio::time::timeout(Duration::from_millis(50), worker_set.join_next_with_id())
                        .await
                        .ok()
                        .flatten();
                if res.is_none() {
                    budget_busy = false;
                }
                res
            } else if budget_busy {
                tokio::time::sleep(Duration::from_millis(10)).await;
                budget_busy = false;
                None
            } else if wait_for_resp && outstanding > 0 {
                tokio::time::timeout(Duration::from_secs(1), worker_set.join_next_with_id())
                    .await
                    .ok()
                    .flatten()
            } else if peers_busy && outstanding > 0 {
                tokio::time::timeout(Duration::from_millis(10), worker_set.join_next_with_id())
                    .await
                    .ok()
                    .flatten()
            } else if peers_busy {
                // P2-7: Avoid tight CPU busy-spinning when no snap peers are eligible and 0
                // workers are in flight.
                tokio::time::sleep(Duration::from_millis(10)).await;
                None
            } else {
                worker_set.try_join_next_with_id()
            };
            if let Some(started) = wait_start {
                SNAP_TELEMETRY.record_wait_peer(started.elapsed());
            }

            let received = match joined {
                Some(Ok((task_id, (result, budget_permit)))) => {
                    inflight_tasks.remove(&task_id);
                    budget_busy = false;
                    Some((result, budget_permit))
                }
                Some(Err(join_err)) => {
                    outstanding = outstanding.saturating_sub(1);
                    budget_busy = false;
                    if let Some(mut aborted_task) = inflight_tasks.remove(&join_err.id()) {
                        aborted_task.peer_failures = aborted_task.peer_failures.saturating_add(1);
                        warn!(
                            %join_err,
                            slots = aborted_task.slot_ids.len(),
                            attempts = aborted_task.peer_failures,
                            "Flat storage worker terminated abnormally"
                        );
                        // P2-8: Bounded abnormal-termination retry/bisection/deferral accounting
                        // so a repeatable worker failure can never loop forever.
                        if aborted_task.slot_ids.len() > 1
                            && aborted_task.end_hash.is_none()
                            && aborted_task.peer_failures >= 2
                        {
                            let mut left = aborted_task.slot_ids;
                            let mid = left.len() / 2;
                            let right = left.split_off(mid);
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                slot_ids: left,
                                start_hash: H256::zero(),
                                end_hash: None,
                                peer_failures: 0,
                            });
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                slot_ids: right,
                                start_hash: H256::zero(),
                                end_hash: None,
                                peer_failures: 0,
                            });
                        } else if aborted_task.slot_ids.len() == 1
                            && aborted_task.peer_failures >= 3
                            && let Some(&slot_id) = aborted_task.slot_ids.first()
                            && let Some(slot) = slab.get_mut(slot_id)
                        {
                            slot.deferred_stale = true;
                            slot.active_tasks = slot.active_tasks.saturating_sub(1);
                            let owners: Vec<H256> = slot.group.owners.accounts().to_vec();
                            let fallback_root = slot.group.root;
                            let _ = defer_owners_to_healing(
                                account_storage_roots,
                                &owners,
                                fallback_root,
                                mark_deferred_post_heal,
                                track_dispatched_failures,
                                &mut stats,
                            );
                            if slot.active_tasks == 0 {
                                slab.finalize_and_free(
                                    slot_id,
                                    account_storage_roots,
                                    clean_empty_scope,
                                    &mut stats,
                                );
                            }
                        } else {
                            tasks_queue_not_started.push_back(aborted_task);
                        }
                    }
                    None
                }
                None => None,
            };

            if let Some((result, _budget_permit)) = received {
                let FlatStorageTaskResult {
                    mut slot_ids,
                    remaining_offset,
                    outcome,
                    worker_outcome,
                    peer_id,
                    remaining_hash_range: (hash_start, hash_end),
                    task_start_hash,
                    task_peer_failures,
                    rep_gen,
                    wait_peer_ms,
                    verify_cpu_ms,
                } = result;
                outstanding = outstanding.saturating_sub(1);
                stats.wait_peer_ms = stats.wait_peer_ms.saturating_add(wait_peer_ms);
                stats.verify_cpu_ms = stats.verify_cpu_ms.saturating_add(verify_cpu_ms);

                // Late reply for a single-slot or interval group already deferred to healing.
                if slot_ids.len() == 1 && slab.is_deferred(slot_ids[0]) {
                    let id = slot_ids[0];
                    if let Some(slot) = slab.get_mut(id) {
                        slot.active_tasks = slot.active_tasks.saturating_sub(1);
                        if slot.active_tasks == 0 {
                            slab.finalize_and_free(
                                id,
                                account_storage_roots,
                                clean_empty_scope,
                                &mut stats,
                            );
                        }
                    }
                    continue;
                }

                match outcome {
                    FlatStorageOutcome::PeerFailure => {
                        record_worker_feedback(peers, peer_id, worker_outcome)?;
                        failed_batches += 1;
                        let rem = slot_ids.split_off(remaining_offset);
                        let mut next_peer_failures = task_peer_failures;
                        if allow_bounded_deferral && rem.len() > 1 && hash_end.is_none() {
                            next_peer_failures = task_peer_failures.saturating_add(1);
                            if next_peer_failures >= 2 {
                                let mut left = rem;
                                let mid = left.len() / 2;
                                let right = left.split_off(mid);
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    slot_ids: left,
                                    start_hash: H256::zero(),
                                    end_hash: None,
                                    peer_failures: 0,
                                });
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    slot_ids: right,
                                    start_hash: H256::zero(),
                                    end_hash: None,
                                    peer_failures: 0,
                                });
                                continue;
                            }
                        } else if allow_bounded_deferral
                            && rem.len() == 1
                            && let Some(slot) = slab.get_mut(rem[0])
                            && rep_gen == slot.rep_offset
                        {
                            slot.peer_failure_count = slot.peer_failure_count.saturating_add(1);
                            if slot.peer_failure_count >= peer_fail_defer_threshold {
                                slot.deferred_stale = true;
                                slot.active_tasks = slot.active_tasks.saturating_sub(1);
                                let owners: Vec<H256> = slot.group.owners.accounts().to_vec();
                                let fallback_root = slot.group.root;
                                let deferred = defer_owners_to_healing(
                                    account_storage_roots,
                                    &owners,
                                    fallback_root,
                                    mark_deferred_post_heal,
                                    track_dispatched_failures,
                                    &mut stats,
                                );
                                stats.accounts_deferred_stale_root =
                                    stats.accounts_deferred_stale_root.saturating_add(deferred);
                                if slot.active_tasks == 0 {
                                    slab.finalize_and_free(
                                        rem[0],
                                        account_storage_roots,
                                        clean_empty_scope,
                                        &mut stats,
                                    );
                                }
                                continue;
                            }
                        }
                        if !rem.is_empty() {
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                slot_ids: rem,
                                start_hash: hash_start,
                                end_hash: hash_end,
                                peer_failures: next_peer_failures,
                            });
                        }
                    }
                    FlatStorageOutcome::EmptyResponse => {
                        record_worker_feedback(peers, peer_id, worker_outcome)?;
                        failed_batches += 1;
                        let rem = slot_ids.split_off(remaining_offset);
                        if allow_bounded_deferral {
                            if roots_may_be_stale {
                                let matches_rep = rem.len() > 1
                                    || rem
                                        .first()
                                        .and_then(|&id| slab.get(id))
                                        .is_some_and(|s| rep_gen == s.rep_offset);
                                if matches_rep {
                                    consecutive_stale_responses =
                                        consecutive_stale_responses.saturating_add(1);
                                }
                                if consecutive_stale_responses >= MAX_CONSECUTIVE_STALE_RESPONSES {
                                    mass_stale_triggered = true;
                                    warn!(
                                        consecutive_stale_responses,
                                        active_window_accounts = slab.active_account_count(),
                                        "Mass stale/disappeared storage cohort detected on refreshed pivot; stopping round for pivot refresh"
                                    );
                                    break;
                                }
                            }
                            if rem.len() > 1 && hash_end.is_none() {
                                let mut left = rem;
                                let mid = left.len() / 2;
                                let right = left.split_off(mid);
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    slot_ids: left,
                                    start_hash: H256::zero(),
                                    end_hash: None,
                                    peer_failures: 0,
                                });
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    slot_ids: right,
                                    start_hash: H256::zero(),
                                    end_hash: None,
                                    peer_failures: 0,
                                });
                                continue;
                            }
                            if rem.len() == 1
                                && let Some(slot) = slab.get_mut(rem[0])
                                && rep_gen == slot.rep_offset
                            {
                                let max_reps = slot.group.owners.accounts().len().min(3);
                                if slot.rep_offset + 1 < max_reps {
                                    slot.rep_offset += 1;
                                    slot.peer_failure_count = 0;
                                } else {
                                    slot.peer_failure_count =
                                        slot.peer_failure_count.saturating_add(1);
                                    if slot.peer_failure_count >= empty_defer_threshold {
                                        slot.deferred_stale = true;
                                        slot.active_tasks = slot.active_tasks.saturating_sub(1);
                                        let owners: Vec<H256> =
                                            slot.group.owners.accounts().to_vec();
                                        let fallback_root = slot.group.root;
                                        let deferred = defer_owners_to_healing(
                                            account_storage_roots,
                                            &owners,
                                            fallback_root,
                                            mark_deferred_post_heal,
                                            track_dispatched_failures,
                                            &mut stats,
                                        );
                                        stats.accounts_deferred_stale_root = stats
                                            .accounts_deferred_stale_root
                                            .saturating_add(deferred);
                                        if slot.active_tasks == 0 {
                                            slab.finalize_and_free(
                                                rem[0],
                                                account_storage_roots,
                                                clean_empty_scope,
                                                &mut stats,
                                            );
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                        if !rem.is_empty() {
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                slot_ids: rem,
                                start_hash: hash_start,
                                end_hash: hash_end,
                                peer_failures: 0,
                            });
                        }
                    }
                    FlatStorageOutcome::EmptyIntervalVerified => {
                        consecutive_stale_responses = 0;
                        record_worker_feedback(peers, peer_id, worker_outcome)?;
                        serving_peers.insert(peer_id);
                        if let Some(&id) = slot_ids.first()
                            && let Some(slot) = slab.get_mut(id)
                        {
                            slot.peer_failure_count = 0;
                            slot.proof_mismatch_count = 0;
                            if track_progressed {
                                for &acct in slot.group.owners.accounts() {
                                    stats.progressed_accounts.insert(acct);
                                }
                            }
                            if let Some(end_h) = hash_end {
                                if let Some(pos) = slot
                                    .intervals
                                    .iter()
                                    .position(|iv| *iv == (task_start_hash, end_h))
                                {
                                    slot.intervals.swap_remove(pos);
                                }
                                if slot.intervals.is_empty() {
                                    slot.completed = true;
                                    account_storage_roots
                                        .healed_accounts
                                        .extend(slot.group.owners.accounts().iter().copied());
                                }
                            }
                            slot.active_tasks = slot.active_tasks.saturating_sub(1);
                            if slot.active_tasks == 0 {
                                slab.finalize_and_free(
                                    id,
                                    account_storage_roots,
                                    clean_empty_scope,
                                    &mut stats,
                                );
                            }
                        }
                    }
                    FlatStorageOutcome::ProofMismatch => {
                        record_worker_feedback(peers, peer_id, worker_outcome)?;
                        failed_batches += 1;
                        let rem = slot_ids.split_off(remaining_offset);
                        if roots_may_be_stale {
                            let matches_rep = rem.len() > 1
                                || rem
                                    .first()
                                    .and_then(|&id| slab.get(id))
                                    .is_some_and(|s| rep_gen == s.rep_offset);
                            if matches_rep {
                                consecutive_stale_responses =
                                    consecutive_stale_responses.saturating_add(1);
                            }
                            if consecutive_stale_responses >= MAX_CONSECUTIVE_STALE_RESPONSES {
                                mass_stale_triggered = true;
                                warn!(
                                    consecutive_stale_responses,
                                    active_window_accounts = slab.active_account_count(),
                                    "Mass proof-mismatch cohort detected on refreshed pivot; transferring active window to healing"
                                );
                                break;
                            }
                        }
                        if allow_bounded_deferral && rem.len() == 1 {
                            if let Some(slot) = slab.get_mut(rem[0])
                                && rep_gen == slot.rep_offset
                            {
                                let max_reps = slot.group.owners.accounts().len().min(3);
                                if slot.rep_offset + 1 < max_reps {
                                    slot.rep_offset += 1;
                                    slot.proof_mismatch_count = 0;
                                    tasks_queue_not_started.push_back(FlatStorageTask {
                                        slot_ids: rem,
                                        start_hash: hash_start,
                                        end_hash: hash_end,
                                        peer_failures: 0,
                                    });
                                    continue;
                                }
                                slot.proof_mismatch_count =
                                    slot.proof_mismatch_count.saturating_add(1);
                                if slot.proof_mismatch_count >= proof_mismatch_defer_threshold {
                                    slot.deferred_stale = true;
                                    slot.active_tasks = slot.active_tasks.saturating_sub(1);
                                    let owners: Vec<H256> =
                                        slot.group.owners.accounts().to_vec();
                                    let fallback_root = slot.group.root;
                                    let deferred = defer_owners_to_healing(
                                        account_storage_roots,
                                        &owners,
                                        fallback_root,
                                        mark_deferred_post_heal,
                                        track_dispatched_failures,
                                        &mut stats,
                                    );
                                    stats.accounts_deferred_stale_root =
                                        stats.accounts_deferred_stale_root.saturating_add(deferred);
                                    if slot.active_tasks == 0 {
                                        slab.finalize_and_free(
                                            rem[0],
                                            account_storage_roots,
                                            clean_empty_scope,
                                            &mut stats,
                                        );
                                    }
                                    continue;
                                }
                            }
                        } else if allow_bounded_deferral && rem.len() > 1 && hash_end.is_none() {
                            let mut left = rem;
                            let mid = left.len() / 2;
                            let right = left.split_off(mid);
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                slot_ids: left,
                                start_hash: H256::zero(),
                                end_hash: None,
                                peer_failures: 0,
                            });
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                slot_ids: right,
                                start_hash: H256::zero(),
                                end_hash: None,
                                peer_failures: 0,
                            });
                            continue;
                        }
                        if !rem.is_empty() {
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                slot_ids: rem,
                                start_hash: hash_start,
                                end_hash: hash_end,
                                peer_failures: 0,
                            });
                        }
                    }
                    FlatStorageOutcome::Verified(account_storages) => {
                        record_worker_feedback(peers, peer_id, worker_outcome)?;
                        let verified_count = account_storages.len().min(slot_ids.len());
                        for &id in &slot_ids[..verified_count] {
                            if let Some(slot) = slab.get_mut(id) {
                                slot.peer_failure_count = 0;
                                slot.proof_mismatch_count = 0;
                                if track_progressed {
                                    for &acct in slot.group.owners.accounts() {
                                        stats.progressed_accounts.insert(acct);
                                    }
                                }
                            }
                        }

                        let last_prefix_slots = account_storages
                            .last()
                            .map(|v| v.len())
                            .unwrap_or(1)
                            .max(1);
                        if !account_storages.is_empty() {
                            serving_peers.insert(peer_id);
                            let mut unique_slots = 0usize;
                            for (i, s) in account_storages.iter().enumerate() {
                                if let Some(slot) = slot_ids.get(i).and_then(|&id| slab.get(id)) {
                                    let owners = slot.group.owners.accounts().len();
                                    let u = s.len();
                                    unique_slots += u;
                                    SNAP_TELEMETRY.record_storage_batch_verified(u, owners, 0);
                                }
                            }
                            if unique_slots > 0 {
                                consecutive_stale_responses = 0;
                                last_slot_progress = Instant::now();
                                stats.slots_downloaded += unique_slots as u64;
                                METRICS
                                    .storage_leaves_downloaded
                                    .inc_by(unique_slots as u64);
                            }

                            for (i, storage) in account_storages.into_iter().enumerate() {
                                let Some(&id) = slot_ids.get(i) else {
                                    break;
                                };
                                let Some(slot) = slab.get(id) else {
                                    continue;
                                };
                                let accounts = slot.group.owners.accounts();
                                let is_complete_range = task_start_hash.is_zero()
                                    && hash_end.is_none()
                                    && i < remaining_offset;
                                if is_complete_range && accounts.len() >= 2 {
                                    shared_root_cache
                                        .insert_if_eligible(slot.group.root, &storage.slots);
                                }
                                if !is_complete_range
                                    && deferral_mode
                                        != StorageRangeDeferralMode::FreshRootsBoundedDeferral
                                {
                                    stats.touched_accounts.extend(accounts.iter().copied());
                                }
                                if let Err(err) = writers
                                    .push_shared_with_per_account_replace(
                                        accounts,
                                        storage.slots,
                                        |acct| {
                                            replace_existing_slots
                                                && is_complete_range
                                                && (!clean_empty_scope.is_clean_empty(acct)
                                                    || slab.preexisting_healed.contains(&acct)
                                                    || account_storage_roots
                                                        .is_persisted_storage(&acct)
                                                    || account_storage_roots
                                                        .healed_accounts
                                                        .contains(&acct)
                                                    || account_storage_roots
                                                        .incomplete_bulk_accounts
                                                        .contains(&acct)
                                                    || stats.touched_accounts.contains(&acct))
                                        },
                                    )
                                    .await
                                {
                                    loop_err = Some(SyncError::Snap(err));
                                    break;
                                }
                            }
                            if loop_err.is_some() {
                                break;
                            }
                        } else {
                            failed_batches += 1;
                        }

                        // Partition completed vs remaining slots and update `active_tasks` cleanly.
                        let split_at = remaining_offset.min(slot_ids.len());
                        let mut remaining_ids = slot_ids.split_off(split_at);
                        let done_ids = slot_ids;

                        if hash_end.is_none() {
                            for id in done_ids {
                                if let Some(slot) = slab.get_mut(id) {
                                    slot.completed = true;
                                    slot.active_tasks = slot.active_tasks.saturating_sub(1);
                                    if slot.active_tasks == 0 {
                                        slab.finalize_and_free(
                                            id,
                                            account_storage_roots,
                                            clean_empty_scope,
                                            &mut stats,
                                        );
                                    }
                                }
                            }
                            if !remaining_ids.is_empty() {
                                if hash_start.is_zero() {
                                    tasks_queue_not_started.push_back(FlatStorageTask {
                                        slot_ids: remaining_ids,
                                        start_hash: H256::zero(),
                                        end_hash: None,
                                        peer_failures: 0,
                                    });
                                } else {
                                    // Split big storage account into parallel sub-intervals and
                                    // push them to the FRONT so mega-contracts never form tails!
                                    let tail_ids = remaining_ids.split_off(1);
                                    if !tail_ids.is_empty() {
                                        tasks_queue_not_started.push_back(FlatStorageTask {
                                            slot_ids: tail_ids,
                                            start_hash: H256::zero(),
                                            end_hash: None,
                                            peer_failures: 0,
                                        });
                                    }
                                    let mega_id = remaining_ids[0];
                                    let start_hash_u256 = U256::from_big_endian(&hash_start.0);
                                    let missing_storage_range = U256::MAX - start_hash_u256;
                                    let storage_density = start_hash_u256 / last_prefix_slots;
                                    let target_width = storage_density
                                        .saturating_mul(U256::from(10_000))
                                        .max(U256::one());
                                    let chunk_count =
                                        usize::try_from(missing_storage_range / target_width)
                                            .unwrap_or(ACCOUNT_RANGE_CHUNK_COUNT)
                                            .clamp(1, ACCOUNT_RANGE_CHUNK_COUNT);
                                    let chunk_size = missing_storage_range / chunk_count;

                                    if let Some(slot) = slab.get_mut(mega_id) {
                                        account_storage_roots
                                            .healed_accounts
                                            .extend(slot.group.owners.accounts().iter().copied());
                                        if slot.intervals.is_empty() {
                                            for i in 0..chunk_count {
                                                let start = start_hash_u256 + chunk_size * i;
                                                let end = if i + 1 == chunk_count {
                                                    U256::MAX
                                                } else {
                                                    start + chunk_size - 1
                                                };
                                                slot.intervals.push((
                                                    H256::from_uint(&start),
                                                    H256::from_uint(&end),
                                                ));
                                            }
                                        }
                                        let added_tasks = slot.intervals.len();
                                        slot.active_tasks = slot
                                            .active_tasks
                                            .saturating_sub(1)
                                            .saturating_add(added_tasks);
                                        let to_push = slot.intervals.clone();
                                        for (sh, eh) in to_push {
                                            tasks_queue_not_started.push_front(FlatStorageTask {
                                                slot_ids: vec![mega_id],
                                                start_hash: sh,
                                                end_hash: Some(eh),
                                                peer_failures: 0,
                                            });
                                        }
                                    }
                                }
                            }
                        } else if let Some(end_h) = hash_end {
                            let id = remaining_ids
                                .first()
                                .or_else(|| done_ids.first())
                                .copied();
                            if let Some(id) = id {
                                if !remaining_ids.is_empty()
                                    && !hash_start.is_zero()
                                    && hash_start <= end_h
                                {
                                    if let Some(slot) = slab.get_mut(id) {
                                        if let Some((old_start, _)) = slot
                                            .intervals
                                            .iter_mut()
                                            .find(|iv| **iv == (task_start_hash, end_h))
                                        {
                                            *old_start = hash_start;
                                        } else {
                                            loop_err = Some(SyncError::Snap(
                                                SnapError::InternalError(
                                                    "missing partial storage interval".into(),
                                                ),
                                            ));
                                            break;
                                        }
                                        account_storage_roots
                                            .healed_accounts
                                            .extend(slot.group.owners.accounts().iter().copied());
                                    }
                                    tasks_queue_not_started.push_front(FlatStorageTask {
                                        slot_ids: remaining_ids,
                                        start_hash: hash_start,
                                        end_hash: Some(end_h),
                                        peer_failures: 0,
                                    });
                                } else if let Some(slot) = slab.get_mut(id) {
                                    let Some(pos) = slot
                                        .intervals
                                        .iter()
                                        .position(|iv| *iv == (task_start_hash, end_h))
                                    else {
                                        loop_err = Some(SyncError::Snap(
                                            SnapError::InternalError(
                                                "Storage range overran an interval no account tracks"
                                                    .into(),
                                            ),
                                        ));
                                        break;
                                    };
                                    slot.intervals.swap_remove(pos);
                                    if slot.intervals.is_empty() {
                                        slot.completed = true;
                                        account_storage_roots
                                            .healed_accounts
                                            .extend(slot.group.owners.accounts().iter().copied());
                                    }
                                    slot.active_tasks = slot.active_tasks.saturating_sub(1);
                                    if slot.active_tasks == 0 {
                                        slab.finalize_and_free(
                                            id,
                                            account_storage_roots,
                                            clean_empty_scope,
                                            &mut stats,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if block_is_stale(pivot_header) {
                debug!(
                    pivot = pivot_header.number,
                    slots_downloaded = stats.slots_downloaded,
                    remaining_tasks = tasks_queue_not_started.len(),
                    active_window_accounts = slab.active_account_count(),
                    "Pivot became stale during flat storage download; stopping round for immediate refresh"
                );
                stats.pivot_went_stale = true;
                break;
            }

            if tasks_queue_not_started.is_empty()
                || outstanding >= MAX_INFLIGHT_STORAGE_WORKERS
                || budget_busy
            {
                continue;
            }

            let wait = Wait::PeerSelection.start();
            let selected = peers
                .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
                .await
                .inspect_err(|err| warn!(%err, "Error requesting a peer for flat storage ranges"))
                .unwrap_or(None);
            drop(wait);
            let Some((peer_id, connection, permit, tuning, sched_guard)) = selected
            else {
                if !peers_busy {
                    trace!("Missing free peers in stream_storage_ranges_flat");
                }
                peers_busy = true;
                continue;
            };
            peers_busy = false;

            // P1-1: Enforce the codec-bounded 1,235 MiB decoded primary + on-demand hedge response
            // budget BEFORE spawning (`4.75 MiB = 76` permits per primary worker; hedges acquire
            // an additional `76` permits on demand only when firing; `verify_range` scratch is
            // independently capped by `SNAP_VERIFY_CONCURRENCY = 24` and `SNAP_VERIFY_MEM_BUDGET = 256 MiB`).
            let Ok(budget_permit) = Arc::clone(&response_budget)
                .try_acquire_many_owned(STORAGE_WORKER_PRIMARY_PERMITS)
            else {
                budget_busy = true;
                continue;
            };

            let Some(mut task) = tasks_queue_not_started.pop_front() else {
                continue;
            };
            // P2-6: Lazy O(1) cancellation of queued tasks for already-deferred groups.
            if task.slot_ids.len() == 1 && slab.is_deferred(task.slot_ids[0]) {
                let id = task.slot_ids[0];
                if let Some(slot) = slab.get_mut(id) {
                    slot.active_tasks = slot.active_tasks.saturating_sub(1);
                    if slot.active_tasks == 0 {
                        slab.finalize_and_free(
                            id,
                            account_storage_roots,
                            clean_empty_scope,
                            &mut stats,
                        );
                    }
                }
                continue;
            }

            // Slice bulk storage tasks to this peer's adaptive batch size so fast peers
            // pull larger batches while slow peers stay compact.
            if task.end_hash.is_none() && task.slot_ids.len() > tuning.storage_batch_size {
                let remainder_ids = task.slot_ids.split_off(tuning.storage_batch_size);
                tasks_queue_not_started.push_front(FlatStorageTask {
                    slot_ids: remainder_ids,
                    start_hash: H256::zero(),
                    end_hash: None,
                    peer_failures: 0,
                });
            }

            let rep_gen = if task.slot_ids.len() == 1 {
                slab.get(task.slot_ids[0]).map_or(0, |s| s.rep_offset)
            } else {
                0
            };
            let mut chunk_account_hashes = Vec::with_capacity(task.slot_ids.len());
            let mut chunk_storage_roots = Vec::with_capacity(task.slot_ids.len());
            for &id in &task.slot_ids {
                if let Some(slot) = slab.get(id) {
                    let owners = slot.group.owners.accounts();
                    let rep = slot.rep_offset % owners.len();
                    chunk_account_hashes.push(owners[rep]);
                    chunk_storage_roots.push(slot.group.root);
                }
            }
            if chunk_account_hashes.is_empty() {
                continue;
            }

            let tuning = tuning.hedged_near_the_end(tasks_queue_not_started.len());
            outstanding += 1;
            let worker_peers = peers.clone();
            let task_backup = task.clone();
            let budget_hold = Arc::new(budget_permit);
            let hedge_budget = (
                Arc::clone(&response_budget),
                STORAGE_WORKER_PRIMARY_PERMITS,
            );
            let abort_handle = worker_set.spawn(request_flat_storage_worker(
                worker_peers,
                task,
                rep_gen,
                roots_may_be_stale,
                peer_id,
                connection,
                permit,
                sched_guard,
                tuning,
                pivot_header.state_root,
                chunk_account_hashes,
                chunk_storage_roots,
                budget_hold,
                hedge_budget,
            ));
            inflight_tasks.insert(abort_handle.id(), task_backup);
        }
        Ok(())
    }
    .await;

    if let Some(bridge) = &pending_history {
        bridge.block_sync_state.speculative_codes.hold(false);
    }

    // P2-9: Immediately abort & join any still-in-flight workers before draining writers so no
    // stale worker retains network sockets or decoded response memory into the next round.
    worker_set.abort_all();
    while worker_set.join_next().await.is_some() {}
    inflight_tasks.clear();

    // P1-6: Always drain all 16 parallel shard writers BEFORE returning on EVERY path!
    // Let the last acknowledged byte-shards start building while slower writers drain.
    // Writer errors also surface through finish(), which must run on every exit path.
    let interrupted = stats.pivot_went_stale
        || mass_stale_triggered
        || stats.history_ready_for_proactive_refresh
        || stats.projected_pivot_overrun.is_some()
        || stats.history_failed
        || loop_res.is_err()
        || loop_err.is_some();
    let drain_submissions = async {
        if !interrupted && let Some(stream) = v6_stream.as_deref_mut() {
            for pending in pending_v6_submissions {
                if let Ok(Ok(())) = pending.flushed.await {
                    stream.submit_quiescent_byte_shards(pending.top_shard, pending.byte_shards);
                }
            }
        }
    };
    let (finish_res, ()) = tokio::join!(writers.finish(), drain_submissions);
    // After the last round nothing is written but healed contracts, so let the workers build the
    // other byte-shards while the caller heals and reconciles bytecodes. Otherwise pause
    // background v6 shard workers and release the shared cycle-barrier read guard before
    // returning to `save_flat_staging_progress` / `flat_healing` (preserving all pre-built shards
    // inside `v6_stream` while guaranteeing zero nested `snap_cycle_barrier` read acquisitions and
    // propagating any authoritative staging compaction/durability error fail-closed, P1-3).
    let cancel_v6_inflight = interrupted || finish_res.is_err();
    let bulk_is_done = !cancel_v6_inflight
        && disk_cursor.as_ref().is_some_and(|c| c.is_exhausted())
        && slab.active_accounts.is_empty()
        && account_storage_roots.accounts_with_storage_root.is_empty()
        && !account_storage_roots.has_healed_overflow();
    let v6_pause_res = if let Some(stream) = v6_stream {
        let builds_on = bulk_is_done && {
            let idle = idle_beside_healing(
                &account_storage_roots.healed_accounts,
                stream.builds_beside_writers(),
            );
            stream.build_rest_in_background(&idle)
        };
        if builds_on {
            Ok(())
        } else {
            stream
                .pause_or_abort_bg_workers_async(cancel_v6_inflight)
                .await
        }
    } else {
        Ok(())
    };

    // Reconcile any remaining active slab entries (`<= SLIDING_WINDOW_MAX_ACCOUNTS = 500k` max)
    // before propagating errors or returning on staleness/mass-stale exit.
    let is_initial_bulk = disk_cursor.is_some();
    let slot_len = slab.slots.len();
    for id in 0..slot_len {
        let Some(entry) = slab.take_and_free(id) else {
            continue;
        };
        if entry.completed && !entry.deferred_stale {
            for &account in entry.group.owners.accounts() {
                account_storage_roots
                    .incomplete_bulk_accounts
                    .remove(&account);
                let was_preexisting = slab.preexisting_healed.remove(&account);
                let had_prior_verified = account_storage_roots.is_persisted_storage(&account)
                    || account_storage_roots
                        .verified_storage_roots
                        .contains_key(&account);
                if entry.started_from_zero
                    && clean_empty_scope.is_clean_empty(account)
                    && !was_preexisting
                    && !had_prior_verified
                    && account_storage_roots.healed_accounts.remove(&account)
                {
                    stats.clean_multi_interval_verified =
                        stats.clean_multi_interval_verified.saturating_add(1);
                }
                if !account_storage_roots.healed_accounts.contains(&account) {
                    account_storage_roots.record_verified_storage_root(account, entry.group.root);
                    stats.touched_accounts.remove(&account);
                } else {
                    // P1-5: Complete-on-disk multi-interval contract awaiting local verification /
                    // delta healing; preserve delta-heal eligibility across subsequent pivots!
                    account_storage_roots.mark_delta_heal_eligible(account);
                    account_storage_roots.mark_persisted_storage(account);
                    account_storage_roots.clear_cross_pivot_retry(&account);
                }
                stats.accounts_completed = stats.accounts_completed.saturating_add(1);
            }
        } else if entry.deferred_stale {
            for &account in entry.group.owners.accounts() {
                slab.preexisting_healed.remove(&account);
            }
        } else if mass_stale_triggered {
            for &account in entry.group.owners.accounts() {
                slab.preexisting_healed.remove(&account);
            }
            let deferred = defer_owners_to_healing(
                account_storage_roots,
                entry.group.owners.accounts(),
                entry.group.root,
                mark_deferred_post_heal,
                false,
                &mut stats,
            );
            stats.accounts_deferred_stale_root =
                stats.accounts_deferred_stale_root.saturating_add(deferred);
        } else {
            // Normal pivot-stale (or error) exit: return uncompleted active-window contracts to
            // `accounts_with_storage_root` (preserving partial intervals on the first owner).
            // P1-3 + P1-4: Maintain per-account cross-pivot interruption accounting ONLY during
            // initial bulk (`disk_cursor.is_some()`, BOTH before and after cursor exhaustion),
            // leaving post-heal `FreshRootsBoundedDeferral` (`disk_cursor.is_none()`) untouched so
            // its `interrupted_in_progress` / 8-attempt exhaustion mechanism works intact!
            let mut intervals_opt = Some(entry.intervals);
            for &account in entry.group.owners.accounts() {
                slab.preexisting_healed.remove(&account);
                let ivs = intervals_opt.take().unwrap_or_default();
                let retries = if is_initial_bulk
                    && loop_res.is_ok()
                    && loop_err.is_none()
                    && !stats.history_ready_for_proactive_refresh
                    && stats.projected_pivot_overrun.is_none()
                {
                    account_storage_roots.increment_cross_pivot_retry(account)
                } else {
                    0
                };
                if retries >= 3 {
                    if account_storage_roots.post_heal_deferred_count
                        < MAX_POST_HEAL_DEFERRED_ACCOUNTS
                        && (account_storage_roots.healed_accounts.contains(&account)
                            || account_storage_roots.healed_accounts.len() < MAX_BULK_HEALED_CAP)
                    {
                        account_storage_roots.insert_healed_account(account);
                        account_storage_roots
                            .incomplete_bulk_accounts
                            .insert(account);
                        account_storage_roots
                            .accounts_with_storage_root
                            .remove(&account);
                        account_storage_roots.mark_post_heal_deferred(account);
                    } else {
                        // P1-4: Recovery or post-heal-deferred capacity is saturated so the
                        // 3-retry contract cannot transfer yet; request an immediate bounded
                        // mid-bulk healing drain to free capacity instead of looping forever!
                        stats.needs_healing_flush = true;
                        account_storage_roots
                            .accounts_with_storage_root
                            .insert(account, (Some(entry.group.root), ivs));
                    }
                } else {
                    account_storage_roots
                        .accounts_with_storage_root
                        .insert(account, (Some(entry.group.root), ivs));
                }
            }
        }
    }

    // P1-6: Promote any remaining unverified partial-write touched accounts into
    // `FLAG_PERSISTED_STORAGE` (retired automatically once verified!) so callers never need to
    // accumulate a cumulative 30M-entry `storage_touched_accounts` HashSet across rounds.
    for &acct in &stats.touched_accounts {
        account_storage_roots.mark_persisted_storage(acct);
    }

    if mass_stale_triggered {
        stats.pivot_went_stale = true;
    }

    account_storage_roots
        .check_healthy()
        .map_err(|e| SyncError::FileSystem(format!("storage roots spill I/O error: {e}")))?;

    // P1-3: Preserve authoritative non-recoverable V6 staging errors even if `finish_res` also
    // returned a recoverable error.
    let v6_recoverable_err = match v6_pause_res {
        Ok(()) => None,
        Err(err) if !err.is_recoverable() => return Err(err),
        Err(err) => Some(err),
    };
    let (disk_write_ms, _written_slots) = finish_res?;
    if let Some(err) = v6_recoverable_err {
        return Err(err);
    }
    loop_res?;
    if let Some(err) = loop_err {
        return Err(err);
    }
    stats.disk_write_ms = disk_write_ms;
    stats.elapsed_ms = round_start.elapsed().as_millis() as u64;
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
async fn request_flat_storage_worker(
    peers: PeerHandler,
    task: FlatStorageTask,
    rep_gen: usize,
    roots_may_be_stale: bool,
    peer_id: H256,
    connection: PeerConnection,
    permit: RequestPermit,
    sched_guard: SnapInFlightGuard,
    tuning: PeerRequestTuning,
    state_root: H256,
    chunk_account_hashes: Vec<H256>,
    chunk_storage_roots: Vec<H256>,
    budget_permit: Arc<OwnedSemaphorePermit>,
    hedge_budget: (Arc<tokio::sync::Semaphore>, u32),
) -> (FlatStorageTaskResult, Option<Arc<OwnedSemaphorePermit>>) {
    let slot_count = task.slot_ids.len();
    let start_hash = task.start_hash;
    let limit_hash = task.end_hash.unwrap_or(HASH_MAX);
    let proof_err = || {
        if roots_may_be_stale {
            VerifyFailure::StaleRootMismatch
        } else {
            VerifyFailure::InvalidProof
        }
    };

    let mut tuning = tuning;
    tuning.response_bytes = tuning
        .response_bytes
        .min(crate::snap::client::MAX_STORAGE_RANGE_REQUEST_BYTES);

    let verify_cpu_us = AtomicU64::new(0);
    let hedged = send_hedged_snap_request(
        &peers,
        &SUPPORTED_SNAP_CAPABILITIES,
        peer_id,
        connection,
        permit,
        sched_guard,
        tuning,
        Some(budget_permit),
        Some(hedge_budget),
        |request_id, response_bytes| {
            RLPxMessage::GetStorageRanges(GetStorageRanges {
                id: request_id,
                root_hash: state_root,
                account_hashes: chunk_account_hashes.clone(),
                starting_hash: start_hash,
                limit_hash,
                response_bytes: response_bytes
                    .min(crate::snap::client::MAX_STORAGE_RANGE_REQUEST_BYTES),
            })
        },
        |msg| {
            let RLPxMessage::StorageRanges(StorageRanges {
                id: _,
                slots,
                proof,
            }) = msg
            else {
                return Err(VerifyFailure::TimeoutOrEmpty);
            };
            let is_empty_response =
                slots.is_empty() || (slots.len() == 1 && slots.first().is_some_and(Vec::is_empty));
            if is_empty_response
                && task.end_hash.is_some()
                && chunk_storage_roots.len() == 1
                && !proof.is_empty()
                && let Some(&first_root) = chunk_storage_roots.first()
            {
                let verify_t0 = Instant::now();
                let wire_bytes = u64::try_from(slots.length().saturating_add(proof.length()))
                    .unwrap_or(u64::MAX);
                let proof_vecs = encodable_to_proof(&proof);
                let ok = matches!(
                    verify_range(first_root, &start_hash, &[], &[], &proof_vecs),
                    Ok(false)
                );
                let elapsed = verify_t0.elapsed();
                verify_cpu_us.fetch_add(
                    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
                SNAP_TELEMETRY.record_verify_cpu(elapsed);
                return if ok {
                    Ok((
                        (
                            FlatStorageOutcome::EmptyIntervalVerified,
                            slot_count,
                            (H256::zero(), task.end_hash),
                        ),
                        wire_bytes,
                    ))
                } else {
                    Err(proof_err())
                };
            }
            if is_empty_response && proof.is_empty() {
                return Err(if roots_may_be_stale {
                    VerifyFailure::StaleEmptyResponse
                } else {
                    VerifyFailure::EmptyResponse
                });
            }
            if slots.is_empty() || slots.len() > chunk_storage_roots.len() {
                return Err(VerifyFailure::TimeoutOrEmpty);
            }

            let verify_t0 = Instant::now();
            let wire_bytes =
                u64::try_from(slots.length().saturating_add(proof.length())).unwrap_or(u64::MAX);
            let proof_vecs = encodable_to_proof(&proof);
            let mut verified = Vec::with_capacity(slots.len());
            let mut should_continue = false;
            let last_slot_index = slots.len().saturating_sub(1);

            for (i, next_account_slots) in slots.into_iter().enumerate() {
                if next_account_slots.is_empty() {
                    let elapsed = verify_t0.elapsed();
                    verify_cpu_us.fetch_add(
                        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    SNAP_TELEMETRY.record_verify_cpu(elapsed);
                    return Err(VerifyFailure::TimeoutOrEmpty);
                }
                let Some(&storage_root) = chunk_storage_roots.get(i) else {
                    let elapsed = verify_t0.elapsed();
                    verify_cpu_us.fetch_add(
                        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    SNAP_TELEMETRY.record_verify_cpu(elapsed);
                    return Err(VerifyFailure::TimeoutOrEmpty);
                };

                let n = next_account_slots.len();
                let mut hashed_keys = Vec::with_capacity(n);
                let mut encoded_values = Vec::with_capacity(n);
                for slot in &next_account_slots {
                    hashed_keys.push(slot.hash);
                    let mut rlp = Vec::with_capacity(33);
                    slot.data.encode(&mut rlp);
                    encoded_values.push(rlp);
                }

                let edge = if i == last_slot_index {
                    proof_vecs.as_slice()
                } else {
                    &[]
                };

                let Ok(more) = verify_range(
                    storage_root,
                    &start_hash,
                    &hashed_keys,
                    &encoded_values,
                    edge,
                ) else {
                    let elapsed = verify_t0.elapsed();
                    verify_cpu_us.fetch_add(
                        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    SNAP_TELEMETRY.record_verify_cpu(elapsed);
                    return Err(proof_err());
                };

                should_continue = more;
                let range_end = if edge.is_empty() && task.end_hash.is_none() {
                    None
                } else {
                    hashed_keys.last().copied()
                };

                let flat_slots: Arc<[(H256, U256)]> = if task.end_hash.is_some() {
                    next_account_slots
                        .into_iter()
                        .filter(|slot| slot.hash >= start_hash && slot.hash <= limit_hash)
                        .map(|slot| (slot.hash, slot.data))
                        .collect::<Vec<_>>()
                        .into()
                } else {
                    next_account_slots
                        .into_iter()
                        .map(|slot| (slot.hash, slot.data))
                        .collect::<Vec<_>>()
                        .into()
                };

                verified.push(VerifiedFlatStorage {
                    slots: flat_slots,
                    range_end,
                });
            }
            let elapsed = verify_t0.elapsed();
            verify_cpu_us.fetch_add(
                u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
            SNAP_TELEMETRY.record_verify_cpu(elapsed);

            let (remaining_offset, remaining_start_hash) = if should_continue {
                let Some(last_hash) = verified.last().and_then(|s| s.range_end) else {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                };
                let next_hash_u256 = U256::from_big_endian(&last_hash.0).saturating_add(1.into());
                let next_hash = H256::from_uint(&next_hash_u256);
                (verified.len().saturating_sub(1), next_hash)
            } else {
                (verified.len(), H256::zero())
            };

            Ok((
                (
                    FlatStorageOutcome::Verified(verified),
                    remaining_offset,
                    (remaining_start_hash, task.end_hash),
                ),
                wire_bytes,
            ))
        },
    )
    .await;

    let final_peer_id = hedged.peer_id;
    let wait_peer_ms = u64::try_from(hedged.rtt.as_millis()).unwrap_or(u64::MAX);
    let verify_cpu_ms = verify_cpu_us.load(Ordering::Relaxed) / 1_000;
    let (outcome, worker_outcome, remaining_offset, remaining_hash_range) = match hedged.result {
        Ok((outcome, remaining_offset, remaining_hash_range)) => (
            outcome,
            WorkerOutcome::Verified {
                verified_bytes: hedged.verified_bytes,
                rtt: hedged.rtt,
            },
            remaining_offset,
            remaining_hash_range,
        ),
        Err(VerifyFailure::StaleRootMismatch) => (
            FlatStorageOutcome::ProofMismatch,
            WorkerOutcome::StaleRootMismatch,
            0,
            (start_hash, task.end_hash),
        ),
        Err(VerifyFailure::InvalidProof) => (
            FlatStorageOutcome::ProofMismatch,
            WorkerOutcome::InvalidProof,
            0,
            (start_hash, task.end_hash),
        ),
        Err(VerifyFailure::StaleEmptyResponse) => (
            FlatStorageOutcome::EmptyResponse,
            WorkerOutcome::StaleRootMismatch,
            0,
            (start_hash, task.end_hash),
        ),
        Err(VerifyFailure::EmptyResponse) => (
            FlatStorageOutcome::EmptyResponse,
            WorkerOutcome::TimeoutOrEmpty { rtt: hedged.rtt },
            0,
            (start_hash, task.end_hash),
        ),
        Err(VerifyFailure::TimeoutOrEmpty) => (
            FlatStorageOutcome::PeerFailure,
            WorkerOutcome::TimeoutOrEmpty { rtt: hedged.rtt },
            0,
            (start_hash, task.end_hash),
        ),
    };

    (
        FlatStorageTaskResult {
            slot_ids: task.slot_ids,
            remaining_offset,
            outcome,
            worker_outcome,
            peer_id: final_peer_id,
            remaining_hash_range,
            task_start_hash: start_hash,
            task_peer_failures: task.peer_failures,
            rep_gen,
            wait_peer_ms,
            verify_cpu_ms,
        },
        hedged.winning_budget,
    )
}

// =============================================================================
// PIPELINED EARLY ACCOUNT -> STORAGE STREAMER (OVERLAPS WITH ACCOUNT DOWNLOAD)
// =============================================================================

/// Compute a non-starving concurrent batch cap for early Account -> Storage overlap based on the
/// live snap peer count so cold startup's initial account + header ramp always keeps priority,
/// smoothly scaling up to `96` concurrent early batches as spare snap peers arrive (`>= 104` peers).
#[inline]
pub(crate) fn early_storage_inflight_cap(snap_peers: usize) -> usize {
    // Cap early unhedged workers at 96 (`96 × 4.75 MiB = 456 MiB` against the shared 893 MiB
    // response budget): allows 1 worker for `1..=3` peers (single-peer/loopback compatibility,
    // yielding to starved primary callers via `SnapSlotReservation`), `snap_peers / 2` for
    // `4..=15` peers, and `snap_peers - 8` (capped at 96) for `>= 16` peers, backed by
    // scheduler-level `SnapSlotReservation::ReserveAtLeast(12)` over real eligible slots.
    const MAX_EARLY_INFLIGHT: usize = 96;
    if snap_peers == 0 {
        0
    } else if snap_peers < 4 {
        1
    } else if snap_peers < 16 {
        snap_peers / 2
    } else {
        snap_peers.saturating_sub(8).min(MAX_EARLY_INFLIGHT)
    }
}

/// Receives verified `(account_hash, storage_root)` pairs while account ranges are
/// still downloading (including cold syncs with concurrent historical headers!) and
/// immediately fetches small/medium contract storages in parallel on spare peer permits,
/// with live pivot-refresh tracking, shared-root deduplication, and exact touched tracking.
type EarlyEnqueueBatch = (u64, Vec<(H256, H256)>);

pub struct EarlyFlatStoragePipeline {
    tx: Option<mpsc::Sender<EarlyEnqueueBatch>>,
    pivot_tx: watch::Sender<(u64, BlockHeader)>,
    pivot_epoch: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<EarlyStorageResult, SyncError>>>,
}

impl Drop for EarlyFlatStoragePipeline {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.tx.take();
    }
}

#[derive(Debug, Default)]
pub struct EarlyStorageResult {
    /// Accounts whose full storage was downloaded and cryptographically verified during account
    /// download (bounded-RAM 16-shard disk-spillable map).
    pub verified_roots: VerifiedStorageRoots,
    /// Bounded set of multi-interval accounts that received partial writes during early overlap
    /// and did not finish all `[0x00..=0xff]` intervals before pivot rotation or handoff.
    /// Callers MUST clear these accounts from staging before entering Bulk Storage so
    /// `CleanEmptyScope::All` remains strictly sound.
    pub incomplete_accounts: HashSet<H256>,
    pub stats: StorageIngestStats,
}

impl EarlyStorageResult {
    /// Returns `true` if early Account->Storage overlap persisted verified slots for `acct`.
    #[cfg(all(test, feature = "ethrexdb"))]
    #[inline]
    pub fn was_touched(&self, acct: &H256) -> bool {
        self.verified_roots.contains_key(acct)
    }
}

impl EarlyFlatStoragePipeline {
    pub async fn spawn(
        peers: PeerHandler,
        pivot_header: BlockHeader,
        staging: Arc<SnapFlatStaging>,
        response_budget: Arc<tokio::sync::Semaphore>,
    ) -> Self {
        Self::spawn_with_backlog(
            peers,
            pivot_header,
            staging,
            response_budget,
            VecDeque::new(),
            None,
        )
        .await
    }

    /// Like [`Self::spawn`], but starts with a `backlog` of contracts that is worked through in
    /// order. During a state heal the roots may be stale, so skip mismatches without
    /// failing the rest of the batch or penalizing the peer.
    async fn spawn_with_backlog(
        peers: PeerHandler,
        pivot_header: BlockHeader,
        staging: Arc<SnapFlatStaging>,
        response_budget: Arc<tokio::sync::Semaphore>,
        mut backlog: VecDeque<(H256, H256)>,
        heal_guard: Option<super::SnapCycleGuard>,
    ) -> Self {
        let spill_dir = staging.verified_roots_spill_dir();
        let staging_worker = staging.clone();
        let roots_may_be_stale = heal_guard.is_some();
        let writers = ParallelFlatStorageWriters::spawn_with_cycle_guard(staging, heal_guard).await;
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_worker = cancelled.clone();
        let pivot_epoch = Arc::new(AtomicU64::new(0));
        let (pivot_tx, mut pivot_rx) = watch::channel((0u64, pivot_header.clone()));
        let (tx, mut rx) = mpsc::channel::<(u64, Vec<(H256, H256)>)>(256);
        let handle = tokio::spawn(async move {
            let mut verified_roots = VerifiedStorageRoots::with_spill_dir(spill_dir);
            verified_roots.attach_staging(&staging_worker);
            let mut result = EarlyStorageResult {
                verified_roots,
                incomplete_accounts: HashSet::new(),
                stats: StorageIngestStats::default(),
            };
            // Bounded VecDeque (8 MiB raw `(H256, H256)` pair payload; ~24–32 MiB logical footprint
            // together with auxiliary `queued_accounts` and `latest_desired` tracking maps) holds
            // incoming contracts while grouping duplicate storage roots without back-pressuring
            // account downloads.
            const MAX_EARLY_PENDING: usize = 131_072;
            const BACKLOG_REFILL_ACCOUNTS: usize = 16_384;
            const MAX_EARLY_MULTI_INTERVAL_CONTRACTS: usize = 16;
            const MAX_EARLY_MULTI_OWNERS_PER_CONTRACT: usize = 64;
            const MAX_EARLY_MULTI_CHUNKS: usize = 128;
            /// Cumulative lifetime cardinality cap on `result.incomplete_accounts` (4,096 keys =
            /// 128 KiB raw key payload plus `HashSet` table overhead) across pivot rotations and
            /// aborts so neither `incomplete_accounts` nor the handoff clear list can grow unboundedly.
            const MAX_EARLY_INCOMPLETE_ACCOUNTS: usize = 4_096;
            const MAX_EARLY_INTERVAL_RETRIES: u8 = 3;
            const HANDOFF_DRAIN_DEADLINE: Duration = Duration::from_secs(2);
            let mut pending: VecDeque<(H256, H256)> = VecDeque::new();
            let mut queued_accounts: HashSet<H256> = HashSet::new();
            // Tracks active in-flight worker count per account AND per JoinSet task ID so
            // `latest_desired` is strictly bounded to `O(MAX_EARLY_PENDING + in-flight)` even
            // if a single worker panics/aborts while other workers stay active.
            let mut inflight_account_counts: HashMap<H256, usize> = HashMap::new();
            let mut inflight_by_task: HashMap<tokio::task::Id, Vec<H256>> = HashMap::new();
            let mut inflight_interval_contracts: HashMap<tokio::task::Id, u64> = HashMap::new();
            // Bounded multi-interval tracker for large contracts downloaded completely in parallel
            // during cold Account+Header sync (strictly `<= MAX_EARLY_MULTI_INTERVAL_CONTRACTS`).
            let mut next_multi_id: u64 = 1;
            let mut multi_contracts: HashMap<u64, EarlyMultiContract> = HashMap::new();
            let mut multi_owners: HashSet<H256> = HashSet::new();
            let mut interval_queue: VecDeque<EarlyIntervalTask> = VecDeque::new();
            // Tracks latest desired `(epoch, storage_root)` for currently queued or in-flight
            // accounts (even on cache hits!) so `A -> B -> A` with a delayed `B` response can
            // never overwrite `A` (P2-2).
            let mut latest_desired: HashMap<H256, (u64, H256)> = HashMap::new();
            let mut current_pivot = pivot_header;
            let mut current_epoch: u64 = 0;
            let mut worker_set: tokio::task::JoinSet<EarlyWorkerMsg> = tokio::task::JoinSet::new();
            // Charge unhedged early storage requests (`4.75 MiB` = 76 permits) against the SAME
            // shared per-datadir `893 MiB` storage response semaphore used by bulk & recovery
            // rounds (while keeping the separate up-to-96 worker cap and scheduler-level
            // `EARLY_STORAGE_ACCOUNT_RESERVED_SLOTS` account slot reservation), guaranteeing early
            // late-draining mailbox frames count against bulk's budget across handoff!
            let early_response_budget = response_budget;
            let mut cached_snap_peers = peers
                .peer_table
                .peer_count_by_capabilities(SUPPORTED_SNAP_CAPABILITIES.to_vec())
                .await
                .unwrap_or(0);
            let mut last_peer_poll = Instant::now();
            let mut oldest_pending_since: Option<Instant> = None;

            let mut channel_closed = false;
            let mut closed_at: Option<Instant> = None;

            let release_inflight_accounts =
                |dispatched_accts: Vec<H256>,
                 inflight_account_counts: &mut HashMap<H256, usize>,
                 queued_accounts: &HashSet<H256>,
                 latest_desired: &mut HashMap<H256, (u64, H256)>| {
                    for acct in dispatched_accts {
                        let remove_acct = match inflight_account_counts.get_mut(&acct) {
                            Some(cnt) if *cnt > 1 => {
                                *cnt = cnt.saturating_sub(1);
                                false
                            }
                            Some(_) => true,
                            None => false,
                        };
                        if remove_acct {
                            inflight_account_counts.remove(&acct);
                            if !queued_accounts.contains(&acct) {
                                latest_desired.remove(&acct);
                            }
                        }
                    }
                };

            // P1-2: Unconditionally read `borrow_and_update()` (NEVER guard with `has_changed()`,
            // because `pivot_rx.changed()` already marks the value as seen!).
            let apply_pivot_update =
                |pivot_rx: &mut watch::Receiver<(u64, BlockHeader)>,
                 current_epoch: &mut u64,
                 current_pivot: &mut BlockHeader,
                 pending: &mut VecDeque<(H256, H256)>,
                 queued_accounts: &mut HashSet<H256>,
                 interval_queue: &mut VecDeque<EarlyIntervalTask>,
                 multi_contracts: &mut HashMap<u64, EarlyMultiContract>,
                 multi_owners: &mut HashSet<H256>,
                 inflight_account_counts: &mut HashMap<H256, usize>,
                 latest_desired: &mut HashMap<H256, (u64, H256)>,
                 oldest_pending_since: &mut Option<Instant>| {
                    let (new_epoch, new_pivot) = pivot_rx.borrow_and_update().clone();
                    if new_epoch > *current_epoch {
                        *current_epoch = new_epoch;
                        *current_pivot = new_pivot;
                        // Drop queued accounts & queued intervals from the old pivot so we never
                        // request old storage roots against the new pivot's state_root. Any active
                        // multi-interval contract is marked aborted (all its owners are already in
                        // `result.incomplete_accounts`); drop any with zero in-flight workers now.
                        pending.clear();
                        queued_accounts.clear();
                        interval_queue.clear();
                        let mut finished_aborted = Vec::new();
                        for (&cid, contract) in multi_contracts.iter_mut() {
                            contract.aborted = true;
                            if contract.active_tasks == 0 {
                                finished_aborted.push(cid);
                            }
                        }
                        for cid in finished_aborted {
                            if let Some(c) = multi_contracts.remove(&cid) {
                                for &acct in &c.owners {
                                    multi_owners.remove(&acct);
                                }
                                release_inflight_accounts(
                                    c.owners,
                                    inflight_account_counts,
                                    queued_accounts,
                                    latest_desired,
                                );
                            }
                        }
                        latest_desired.retain(|acct, _| inflight_account_counts.contains_key(acct));
                        *oldest_pending_since = None;
                    }
                };

            #[allow(clippy::too_many_arguments)]
            async fn handle_enqueue_batch(
                cycle_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
                batch_epoch: u64,
                batch: Vec<(H256, H256)>,
                current_epoch: u64,
                result: &mut EarlyStorageResult,
                inflight_account_counts: &HashMap<H256, usize>,
                latest_desired: &mut HashMap<H256, (u64, H256)>,
                pending: &mut VecDeque<(H256, H256)>,
                queued_accounts: &mut HashSet<H256>,
            ) -> Result<(), SyncError> {
                if batch_epoch != current_epoch {
                    return Ok(());
                }
                let spilled_matches: Option<FxHashMap<H256, H256>> =
                    if result.verified_roots.has_spilled_shards() {
                        let to_check: Vec<H256> = batch
                            .iter()
                            .filter_map(|&(acct, _)| {
                                result
                                    .verified_roots
                                    .contains_key_hot(&acct)
                                    .is_none()
                                    .then_some(acct)
                            })
                            .collect();
                        if to_check.is_empty() {
                            None
                        } else {
                            let vr = std::mem::take(&mut result.verified_roots);
                            let (vr, lookup_res) =
                                batch_lookup_verified_roots_blocking(cycle_guard, vr, to_check)
                                    .await?;
                            result.verified_roots = vr;
                            Some(lookup_res?)
                        }
                    } else {
                        None
                    };
                let mut avail = MAX_EARLY_PENDING.saturating_sub(pending.len());
                for (acct, root) in batch {
                    let is_active = queued_accounts.contains(&acct)
                        || inflight_account_counts.contains_key(&acct);
                    if is_active {
                        // Keep latest desired `(epoch, root)` fresh for any queued/in-flight
                        // account (even on cache hits or full queue) so delayed stale
                        // responses are rejected (P2-2) without unbounded memory growth.
                        let should_update = latest_desired
                            .get(&acct)
                            .is_none_or(|&(prev_ep, _)| batch_epoch >= prev_ep);
                        if should_update {
                            latest_desired.insert(acct, (batch_epoch, root));
                        }
                    }
                    let already_matches = match result.verified_roots.contains_key_hot(&acct) {
                        Some(false) => false,
                        Some(true) => result.verified_roots.get(&acct) == Some(root),
                        None => {
                            spilled_matches.as_ref().and_then(|m| m.get(&acct).copied())
                                == Some(root)
                        }
                    };
                    if already_matches {
                        continue;
                    }
                    if avail == 0 {
                        continue;
                    }
                    if queued_accounts.insert(acct) {
                        latest_desired.insert(acct, (batch_epoch, root));
                        pending.push_back((acct, root));
                        avail = avail.saturating_sub(1);
                    }
                }
                Ok(())
            }

            // Shared handler for completed `EarlyWorkerMsg` tasks (both non-blocking drain and
            // `select!` wakeup) so batch results, truncated tail requeues, and multi-interval
            // contract progression stay in one place.
            #[allow(clippy::too_many_arguments)]
            async fn process_early_worker_join(
                joined: Result<(tokio::task::Id, EarlyWorkerMsg), tokio::task::JoinError>,
                peers: &PeerHandler,
                writers: &ParallelFlatStorageWriters,
                result: &mut EarlyStorageResult,
                current_epoch: u64,
                channel_closed: bool,
                pending: &mut VecDeque<(H256, H256)>,
                queued_accounts: &mut HashSet<H256>,
                inflight_account_counts: &mut HashMap<H256, usize>,
                inflight_by_task: &mut HashMap<tokio::task::Id, Vec<H256>>,
                inflight_interval_contracts: &mut HashMap<tokio::task::Id, u64>,
                next_multi_id: &mut u64,
                multi_contracts: &mut HashMap<u64, EarlyMultiContract>,
                multi_owners: &mut HashSet<H256>,
                interval_queue: &mut VecDeque<EarlyIntervalTask>,
                latest_desired: &mut HashMap<H256, (u64, H256)>,
            ) -> Result<(), SyncError> {
                let release_accts =
                    |accts: Vec<H256>,
                     counts: &mut HashMap<H256, usize>,
                     queued: &HashSet<H256>,
                     desired: &mut HashMap<H256, (u64, H256)>| {
                        for acct in accts {
                            let remove_acct = match counts.get_mut(&acct) {
                                Some(cnt) if *cnt > 1 => {
                                    *cnt = cnt.saturating_sub(1);
                                    false
                                }
                                Some(_) => true,
                                None => false,
                            };
                            if remove_acct {
                                counts.remove(&acct);
                                if !queued.contains(&acct) {
                                    desired.remove(&acct);
                                }
                            }
                        }
                    };

                match joined {
                    Ok((
                        task_id,
                        EarlyWorkerMsg::Batch {
                            peer_id,
                            resp_epoch,
                            dispatched_accts,
                            outcome,
                            worker_outcome,
                            wait_ms,
                            verify_ms,
                            budget_hold,
                        },
                    )) => {
                        let tracked = inflight_by_task
                            .remove(&task_id)
                            .unwrap_or(dispatched_accts);
                        let apply_res = apply_early_worker_result(
                            peers,
                            writers,
                            result,
                            latest_desired,
                            peer_id,
                            resp_epoch,
                            current_epoch,
                            channel_closed,
                            outcome,
                            worker_outcome,
                            wait_ms,
                            verify_ms,
                            pending,
                            queued_accounts,
                            inflight_account_counts,
                            next_multi_id,
                            multi_contracts,
                            multi_owners,
                            interval_queue,
                            MAX_EARLY_PENDING,
                            MAX_EARLY_MULTI_INTERVAL_CONTRACTS,
                            MAX_EARLY_MULTI_OWNERS_PER_CONTRACT,
                            MAX_EARLY_MULTI_CHUNKS,
                            MAX_EARLY_INCOMPLETE_ACCOUNTS,
                        )
                        .await;
                        drop(budget_hold);
                        release_accts(
                            tracked,
                            inflight_account_counts,
                            queued_accounts,
                            latest_desired,
                        );
                        apply_res?;
                    }
                    Ok((
                        task_id,
                        EarlyWorkerMsg::Interval {
                            contract_id,
                            peer_id,
                            resp_epoch,
                            start_hash,
                            end_hash,
                            retries,
                            outcome,
                            worker_outcome,
                            wait_ms,
                            verify_ms,
                            budget_hold,
                        },
                    )) => {
                        inflight_interval_contracts.remove(&task_id);
                        let apply_res = apply_early_interval_result(
                            peers,
                            writers,
                            result,
                            contract_id,
                            peer_id,
                            resp_epoch,
                            current_epoch,
                            channel_closed,
                            start_hash,
                            end_hash,
                            retries,
                            outcome,
                            worker_outcome,
                            wait_ms,
                            verify_ms,
                            multi_contracts,
                            multi_owners,
                            interval_queue,
                            inflight_account_counts,
                            queued_accounts,
                            latest_desired,
                            MAX_EARLY_INTERVAL_RETRIES,
                        )
                        .await;
                        drop(budget_hold);
                        apply_res?;
                    }
                    Err(join_err) => {
                        let task_id = join_err.id();
                        if let Some(tracked) = inflight_by_task.remove(&task_id) {
                            release_accts(
                                tracked,
                                inflight_account_counts,
                                queued_accounts,
                                latest_desired,
                            );
                        }
                        if let Some(cid) = inflight_interval_contracts.remove(&task_id)
                            && let Some(c) = multi_contracts.get_mut(&cid)
                        {
                            c.active_tasks = c.active_tasks.saturating_sub(1);
                            c.aborted = true;
                            if c.active_tasks == 0
                                && let Some(removed) = multi_contracts.remove(&cid)
                            {
                                for &acct in &removed.owners {
                                    multi_owners.remove(&acct);
                                }
                                release_accts(
                                    removed.owners,
                                    inflight_account_counts,
                                    queued_accounts,
                                    latest_desired,
                                );
                            }
                        }
                        warn!(error = %join_err, "Early flat storage worker panicked/aborted; ignoring optional batch");
                    }
                }
                Ok(())
            }

            // P1-6: Always drain shard writers and JoinSet workers before returning.
            let loop_res: Result<(), SyncError> = async {
                loop {
                    if cancelled_worker.load(Ordering::Acquire) {
                        break;
                    }
                    // Synchronize pivot epoch BEFORE draining incoming batches (P1-2).
                    apply_pivot_update(
                        &mut pivot_rx,
                        &mut current_epoch,
                        &mut current_pivot,
                        &mut pending,
                        &mut queued_accounts,
                        &mut interval_queue,
                        &mut multi_contracts,
                        &mut multi_owners,
                        &mut inflight_account_counts,
                        &mut latest_desired,
                        &mut oldest_pending_since,
                    );

                    // Drain incoming account batches without blocking, explicitly catching
                    // `TryRecvError::Disconnected` BEFORE dispatching new work (P2-4).
                    if !channel_closed {
                        loop {
                            if cancelled_worker.load(Ordering::Acquire) {
                                break;
                            }
                            match rx.try_recv() {
                                Ok((batch_epoch, batch)) => {
                                    // Re-check watch channel if a newer-epoch batch beat the watch wakeup.
                                    if batch_epoch > current_epoch {
                                        apply_pivot_update(
                                            &mut pivot_rx,
                                            &mut current_epoch,
                                            &mut current_pivot,
                                            &mut pending,
                                            &mut queued_accounts,
                                            &mut interval_queue,
                                            &mut multi_contracts,
                                            &mut multi_owners,
                                            &mut inflight_account_counts,
                                            &mut latest_desired,
                                            &mut oldest_pending_since,
                                        );
                                    }
                                    handle_enqueue_batch(
                                        writers.cycle_guard(),
                                        batch_epoch,
                                        batch,
                                        current_epoch,
                                        &mut result,
                                        &inflight_account_counts,
                                        &mut latest_desired,
                                        &mut pending,
                                        &mut queued_accounts,
                                    )
                                    .await?;
                                }
                                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                                    channel_closed = true;
                                    closed_at = Some(Instant::now());
                                    break;
                                }
                            }
                        }
                    }
                    if cancelled_worker.load(Ordering::Acquire) {
                        break;
                    }

                    // Drain finished worker tasks from `JoinSet` without blocking (P2-3).
                    while let Some(joined) = worker_set.try_join_next_with_id() {
                        if cancelled_worker.load(Ordering::Acquire) {
                            break;
                        }
                        process_early_worker_join(
                            joined,
                            &peers,
                            &writers,
                            &mut result,
                            current_epoch,
                            channel_closed,
                            &mut pending,
                            &mut queued_accounts,
                            &mut inflight_account_counts,
                            &mut inflight_by_task,
                            &mut inflight_interval_contracts,
                            &mut next_multi_id,
                            &mut multi_contracts,
                            &mut multi_owners,
                            &mut interval_queue,
                            &mut latest_desired,
                        )
                        .await?;
                    }

                    // Once account download closes the channel, stop dispatching NEW early batches
                    // and bound the drain of in-flight speculative batches to `HANDOFF_DRAIN_DEADLINE` (P2-4).
                    if channel_closed {
                        if worker_set.is_empty() {
                            break;
                        }
                        if closed_at
                            .is_some_and(|t| t.elapsed() >= HANDOFF_DRAIN_DEADLINE)
                        {
                            worker_set.abort_all();
                            while worker_set.join_next().await.is_some() {}
                            break;
                        }
                    } else if !block_is_stale(&current_pivot) {
                        if last_peer_poll.elapsed() >= Duration::from_millis(500) {
                            cached_snap_peers = peers
                                .peer_table
                                .peer_count_by_capabilities(SUPPORTED_SNAP_CAPABILITIES.to_vec())
                                .await
                                .unwrap_or(cached_snap_peers);
                            last_peer_poll = Instant::now();
                        }
                        let inflight_cap = early_storage_inflight_cap(cached_snap_peers);
                        if !backlog.is_empty() && pending.len() < BACKLOG_REFILL_ACCOUNTS {
                            let take = backlog.len().min(BACKLOG_REFILL_ACCOUNTS);
                            handle_enqueue_batch(
                                writers.cycle_guard(),
                                current_epoch,
                                backlog.drain(..take).collect(),
                                current_epoch,
                                &mut result,
                                &inflight_account_counts,
                                &mut latest_desired,
                                &mut pending,
                                &mut queued_accounts,
                            )
                            .await?;
                        }
                        if worker_set.len() < inflight_cap {
                            // Prune any stale/aborted tasks from the front of `interval_queue`
                            // before checking dispatch readiness.
                            while let Some(front) = interval_queue.front() {
                                let valid = multi_contracts.get(&front.contract_id).is_some_and(
                                    |c| !c.aborted && c.epoch == current_epoch && front.epoch == c.epoch,
                                );
                                if valid {
                                    break;
                                }
                                interval_queue.pop_front();
                            }

                            if let Some(task) = interval_queue.pop_front() {
                                if let Ok(early_budget_permit) =
                                    Arc::clone(&early_response_budget)
                                        .try_acquire_many_owned(
                                            EARLY_STORAGE_WORKER_WORST_CASE_PERMITS,
                                        )
                                    && let Ok(Some((
                                        peer_id,
                                        connection,
                                        permit,
                                        tuning,
                                        sched_guard,
                                    ))) = peers
                                        .select_snap_peer_with_reservation(
                                            &SUPPORTED_SNAP_CAPABILITIES,
                                            SnapSlotReservation::ReserveAtLeast(
                                                EARLY_STORAGE_ACCOUNT_RESERVED_SLOTS,
                                            ),
                                        )
                                        .await
                                {
                                    if let Some(c) = multi_contracts.get_mut(&task.contract_id) {
                                        c.active_tasks = c.active_tasks.saturating_add(1);
                                        let state_root = current_pivot.state_root;
                                        let early_budget_hold = Arc::new(early_budget_permit);
                                        let cid = task.contract_id;
                                        let abort_handle = worker_set.spawn(async move {
                                            run_early_storage_interval(
                                                peer_id,
                                                connection,
                                                permit,
                                                sched_guard,
                                                tuning,
                                                state_root,
                                                task,
                                                roots_may_be_stale,
                                                early_budget_hold,
                                            )
                                            .await
                                        });
                                        inflight_interval_contracts
                                            .insert(abort_handle.id(), cid);
                                        continue;
                                    }
                                } else {
                                    interval_queue.push_front(task);
                                }
                            } else {
                                if pending.is_empty() {
                                    oldest_pending_since = None;
                                } else if oldest_pending_since.is_none() {
                                    oldest_pending_since = Some(Instant::now());
                                }
                                let ready_to_dispatch = pending.len() >= STORAGE_BATCH_SIZE
                                    || oldest_pending_since.is_some_and(|t| {
                                        t.elapsed() >= Duration::from_millis(50)
                                    });
                                if ready_to_dispatch
                                    && let Ok(early_budget_permit) =
                                        Arc::clone(&early_response_budget)
                                            .try_acquire_many_owned(
                                                EARLY_STORAGE_WORKER_WORST_CASE_PERMITS,
                                            )
                                    && let Ok(Some((
                                        peer_id,
                                        connection,
                                        permit,
                                        tuning,
                                        sched_guard,
                                    ))) = peers
                                        .select_snap_peer_with_reservation(
                                            &SUPPORTED_SNAP_CAPABILITIES,
                                            SnapSlotReservation::ReserveAtLeast(
                                                EARLY_STORAGE_ACCOUNT_RESERVED_SLOTS,
                                            ),
                                        )
                                        .await
                                {
                                    let batch = take_deduped_early_batch(
                                        &mut pending,
                                        &mut queued_accounts,
                                        tuning.storage_batch_size,
                                    );
                                    if pending.is_empty() {
                                        oldest_pending_since = None;
                                    }
                                    if !batch.is_empty() {
                                        let mut task_accts = Vec::new();
                                        for (_, owners) in &batch {
                                            for &acct in owners {
                                                let entry = inflight_account_counts
                                                    .entry(acct)
                                                    .or_insert(0);
                                                *entry = entry.saturating_add(1);
                                                task_accts.push(acct);
                                            }
                                        }
                                        let state_root = current_pivot.state_root;
                                        let dispatch_epoch = current_epoch;
                                        let early_budget_hold = Arc::new(early_budget_permit);
                                        let abort_handle = worker_set.spawn(async move {
                                            run_early_storage_batch(
                                                peer_id,
                                                connection,
                                                permit,
                                                sched_guard,
                                                tuning,
                                                state_root,
                                                dispatch_epoch,
                                                roots_may_be_stale,
                                                batch,
                                                early_budget_hold,
                                            )
                                            .await
                                        });
                                        inflight_by_task.insert(abort_handle.id(), task_accts);
                                        continue;
                                    }
                                }
                            }
                        }
                    }

                    // Biased select ensures pending pivot updates and account enqueues are
                    // applied BEFORE processing completed worker responses.
                    tokio::select! {
                        biased;
                        Ok(()) = pivot_rx.changed(), if !channel_closed => {
                            apply_pivot_update(
                                &mut pivot_rx,
                                &mut current_epoch,
                                &mut current_pivot,
                                &mut pending,
                                &mut queued_accounts,
                                &mut interval_queue,
                                &mut multi_contracts,
                                &mut multi_owners,
                                &mut inflight_account_counts,
                                &mut latest_desired,
                                &mut oldest_pending_since,
                            );
                        }
                        maybe_batch = rx.recv(), if !channel_closed => {
                            match maybe_batch {
                                Some((batch_epoch, batch)) => {
                                    if batch_epoch > current_epoch {
                                        apply_pivot_update(
                                            &mut pivot_rx,
                                            &mut current_epoch,
                                            &mut current_pivot,
                                            &mut pending,
                                            &mut queued_accounts,
                                            &mut interval_queue,
                                            &mut multi_contracts,
                                            &mut multi_owners,
                                            &mut inflight_account_counts,
                                            &mut latest_desired,
                                            &mut oldest_pending_since,
                                        );
                                    }
                                    handle_enqueue_batch(
                                        writers.cycle_guard(),
                                        batch_epoch,
                                        batch,
                                        current_epoch,
                                        &mut result,
                                        &inflight_account_counts,
                                        &mut latest_desired,
                                        &mut pending,
                                        &mut queued_accounts,
                                    )
                                    .await?;
                                }
                                None => {
                                    channel_closed = true;
                                    closed_at = Some(Instant::now());
                                }
                            }
                        }
                        maybe_joined = worker_set.join_next_with_id(), if !worker_set.is_empty() => {
                            if let Some(joined) = maybe_joined {
                                process_early_worker_join(
                                    joined,
                                    &peers,
                                    &writers,
                                    &mut result,
                                    current_epoch,
                                    channel_closed,
                                    &mut pending,
                                    &mut queued_accounts,
                                    &mut inflight_account_counts,
                                    &mut inflight_by_task,
                                    &mut inflight_interval_contracts,
                                    &mut next_multi_id,
                                    &mut multi_contracts,
                                    &mut multi_owners,
                                    &mut interval_queue,
                                    &mut latest_desired,
                                )
                                .await?;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                    }
                }
                Ok(())
            }
            .await;

            // P2-3: Always abort & join any remaining network workers so peer permits are
            // released deterministically before returning.
            worker_set.abort_all();
            while worker_set.join_next().await.is_some() {}

            if cancelled_worker.load(Ordering::Acquire) {
                let drained = writers.cancel_and_drain().await;
                // Peers may well fail once cancelled, but this machine must not.
                let loop_res =
                    loop_res.or_else(
                        |err| match err.is_local_failure() || !err.is_recoverable() {
                            true => Err(err),
                            false => Ok(()),
                        },
                    );
                SyncError::worst([loop_res, drained])?;
                return Ok(result);
            }
            // A writer that failed also makes the loop fail, with less to say about the reason.
            let disk_ms = match (loop_res, writers.finish().await) {
                (Ok(()), Ok((disk_ms, _))) => disk_ms,
                (Err(err), Err(write_err)) => return Err(SyncError::more_severe(err, write_err)),
                (Err(err), _) | (_, Err(err)) => return Err(err),
            };
            result.stats.disk_write_ms = disk_ms;
            Ok(result)
        });

        Self {
            tx: Some(tx),
            pivot_tx,
            pivot_epoch,
            cancelled,
            handle: Some(handle),
        }
    }

    /// Current active pivot epoch (captured by account downloaders at request dispatch so late
    /// responses from an older pivot are never mislabeled with a newer epoch — P2-1).
    #[inline]
    pub fn current_epoch(&self) -> u64 {
        self.pivot_epoch.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub fn try_enqueue(&self, batch: Vec<(H256, H256)>) {
        self.try_enqueue_for_epoch(self.current_epoch(), batch);
    }

    /// Non-blocking enqueue tagged with the originating `epoch` captured when the account range
    /// request was dispatched (P2-1).
    pub fn try_enqueue_for_epoch(&self, epoch: u64, batch: Vec<(H256, H256)>) {
        if !batch.is_empty()
            && let Some(tx) = &self.tx
        {
            // Non-blocking: never back-pressure account range download!
            let _ = tx.try_send((epoch, batch));
        }
    }

    /// Advance the active pivot header mid-account-download so early storage seamlessly drops
    /// stale-pivot queued work and continues streaming contracts verified under the new pivot.
    pub fn update_pivot(&self, new_pivot: BlockHeader) {
        let next_epoch = self
            .pivot_epoch
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let _ = self.pivot_tx.send((next_epoch, new_pivot));
    }

    pub async fn finish(mut self) -> Result<EarlyStorageResult, SyncError> {
        let _ = self.tx.take();
        match self.handle.take() {
            Some(handle) => handle.await?,
            None => Ok(EarlyStorageResult::default()),
        }
    }

    /// Immediately cancel background early-storage work and wait for the task to drop its
    /// `Arc<SnapFlatStaging>` handle (e.g., before destroying staging on account/history failure).
    pub async fn cancel_and_finish(mut self) -> Result<EarlyStorageResult, SyncError> {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.tx.take();
        match self.handle.take() {
            Some(handle) => handle.await?,
            None => Ok(EarlyStorageResult::default()),
        }
    }
}

/// Cap on contracts queued for one overlap (64 bytes each, 256 MiB in total). Mainnet peers serve
/// about 25,000 per second.
const STATE_HEAL_OVERLAP_MAX_CONTRACTS: usize = 4_000_000;
/// Contracts of a batch that one answer is compared with when roots may be stale.
const STALE_BATCH_LOOKAHEAD: usize = 3;
/// Contracts read per account shard between two checks of that cap.
const STATE_HEAL_OVERLAP_SCAN_CHUNK: usize = 65_536;

/// Downloads contract storage while the account state is healed to a new pivot, when bulk storage
/// has to stand still.
///
/// Only contracts ahead of the bulk cursor without any staged slots are requested, with the roots
/// known before the heal. A contract the heal changes either fails verification or is discarded in
/// [`Self::finish`], and is then downloaded by bulk storage as usual.
pub(crate) struct StateHealStorageOverlap {
    pipeline: EarlyFlatStoragePipeline,
    guard: super::SnapCycleGuard,
    queued: usize,
}

impl StateHealStorageOverlap {
    /// Returns `None` if there is nothing that can safely be downloaded ahead.
    pub(crate) async fn start(
        peers: &PeerHandler,
        pivot_header: &BlockHeader,
        staging: &Arc<SnapFlatStaging>,
        cursor: &StagingPendingStorageCursor,
        roots: &mut AccountStorageRoots,
    ) -> Result<Option<Self>, SyncError> {
        let backlog = collect_untouched_contracts(
            staging,
            cursor,
            roots,
            STATE_HEAL_OVERLAP_MAX_CONTRACTS,
            STATE_HEAL_OVERLAP_SCAN_CHUNK,
        )
        .await?;
        if backlog.is_empty() {
            return Ok(None);
        }
        let queued = backlog.len();
        let guard =
            super::snap_cycle_read(staging.root_dir().parent().unwrap_or(staging.root_dir())).await;
        let pipeline = EarlyFlatStoragePipeline::spawn_with_backlog(
            peers.clone(),
            pivot_header.clone(),
            staging.clone(),
            Arc::clone(&roots.storage_response_budget.0),
            backlog,
            Some(guard.clone()),
        )
        .await;
        Ok(Some(Self {
            pipeline,
            queued,
            guard,
        }))
    }

    // Tokio queues new readers behind waiting writers. Reuse the writers' read guard
    // throughout the foreground heal, including its staging and code-spill jobs.
    pub(crate) async fn during_heal<F: std::future::Future>(&self, work: F) -> F::Output {
        super::HEAL_CYCLE_GUARD
            .scope(self.guard.clone(), work)
            .await
    }

    pub(crate) fn cycle_guard(&self) -> super::SnapCycleGuard {
        self.guard.clone()
    }

    /// How long the queued contracts keep the link busy at least, by what Mainnet peers serve.
    pub(crate) fn expected_secs(&self) -> u64 {
        const CONTRACTS_PER_SEC: usize = 25_000;
        u64::try_from(self.queued / CONTRACTS_PER_SEC).unwrap_or(0)
    }

    /// Stop downloading and record every contract whose storage still matches its staged account.
    /// Slots of all other contracts written meanwhile are cleared again.
    pub(crate) async fn finish(
        self,
        staging: &Arc<SnapFlatStaging>,
        roots: &mut AccountStorageRoots,
    ) -> Result<StorageIngestStats, SyncError> {
        let t0 = Instant::now();
        drop(self.guard);
        let result = self.pipeline.finish().await?;
        let drain_ms = t0.elapsed().as_millis();
        let stats = result.stats.clone();
        let discarded = merge_overlapped_storage(staging, roots, result).await?;
        info!(
            queued = self.queued,
            accounts = stats.accounts_completed,
            slots = stats.slots_downloaded,
            discarded,
            drain_ms,
            merge_ms = t0.elapsed().as_millis().saturating_sub(drain_ms),
            "Downloaded contract storage during healing"
        );
        Ok(stats)
    }

    /// Abandon the overlap because of `error` and wait until nothing writes to staging any more.
    /// Returns the error to report, which is another one if writing to staging failed as well.
    pub(crate) async fn cancel(self, error: SyncError) -> SyncError {
        match self.pipeline.cancel_and_finish().await {
            Ok(_) => error,
            Err(storage_error) => {
                warn!(%error, %storage_error, "Storage downloaded during healing failed as well");
                SyncError::more_severe(error, storage_error)
            }
        }
    }
}

/// Collect up to `limit` contracts ahead of `cursor`, in cursor order, that have no staged slots.
async fn collect_untouched_contracts(
    staging: &Arc<SnapFlatStaging>,
    cursor: &StagingPendingStorageCursor,
    roots: &mut AccountStorageRoots,
    limit: usize,
    scan_chunk: usize,
) -> Result<VecDeque<(H256, H256)>, SyncError> {
    // Move ownership into the blocking job so spilled lookups never block Tokio. Return
    // the map even on I/O failure to preserve ownership of its spill files.
    let next_keys = cursor.position();
    let owned = std::mem::take(roots);
    let (returned, batch) = staging
        .spawn_blocking_guarded(move |staging| {
            let batch = scan_untouched_contracts(staging, next_keys, &owned, limit, scan_chunk);
            Ok((owned, batch))
        })
        .await?;
    *roots = returned;
    batch
}

fn scan_untouched_contracts(
    staging: &SnapFlatStaging,
    mut next_keys: [Option<H256>; SHARD_COUNT],
    roots: &AccountStorageRoots,
    limit: usize,
    scan_chunk: usize,
) -> Result<VecDeque<(H256, H256)>, SyncError> {
    let mut out = VecDeque::new();
    // Provenance of spilled accounts is not in memory, so none could be told apart from untouched.
    if roots.has_healed_overflow() || roots.persisted_storage_overflowed {
        return Ok(out);
    }
    for wave_start in (0..SHARD_COUNT).step_by(CURSOR_SHARD_WAVE_WIDTH) {
        loop {
            let scans: Vec<(usize, H256)> = next_keys
                .iter()
                .enumerate()
                .skip(wave_start)
                .take(CURSOR_SHARD_WAVE_WIDTH)
                .filter_map(|(shard, key)| key.map(|key| (shard, key)))
                .collect();
            if scans.is_empty() {
                break;
            }
            let scanned = scans
                .into_par_iter()
                .map(|(shard, from)| {
                    staging
                        .contracts_in_shard_from(shard, from, scan_chunk)
                        .map(|contracts| (shard, contracts))
                })
                .collect::<Result<Vec<_>, SyncError>>()?;
            for (shard, contracts) in scanned {
                if let Some(slot) = next_keys.get_mut(shard) {
                    *slot = (contracts.len() >= scan_chunk)
                        .then(|| contracts.last().and_then(|(acct, _)| next_h256_key(*acct)))
                        .flatten()
                        .filter(|&key| shard_for_account(key) == shard);
                }
                let verified = roots
                    .verified_storage_roots
                    .try_lookup_sorted_shard_batch(shard, &contracts)
                    .map_err(|e| {
                        SyncError::FileSystem(format!("lookup verified roots shard {shard}: {e}"))
                    })?;
                out.extend(
                    contracts
                        .into_iter()
                        .zip(verified)
                        .filter(|((acct, _), verified_root)| {
                            verified_root.is_none()
                                && !roots.accounts_with_storage_root.contains_key(acct)
                                && !roots.healed_accounts.contains(acct)
                                && !roots.incomplete_bulk_accounts.contains(acct)
                                && !roots.account_flags.contains_key(acct)
                        })
                        .map(|(contract, _)| contract),
                );
            }
            if out.len() >= limit {
                out.truncate(limit);
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// Merge `result` into `roots`, clearing staged slots of incomplete contracts and of those whose
/// staged account has another storage root by now. Returns how many contracts were cleared.
async fn merge_overlapped_storage(
    staging: &Arc<SnapFlatStaging>,
    roots: &mut AccountStorageRoots,
    result: EarlyStorageResult,
) -> Result<usize, SyncError> {
    let EarlyStorageResult {
        mut verified_roots,
        incomplete_accounts,
        ..
    } = result;
    let to_error =
        |e: std::io::Error| SyncError::FileSystem(format!("merge overlapped roots: {e}"));
    let (verified_roots, to_clear) = staging
        .spawn_blocking_guarded(move |st| {
            let mut by_shard: Vec<Vec<(H256, H256)>> = vec![Vec::new(); SHARD_COUNT];
            // try_for_each_entry opens one spill at a time and expects its caller to reserve it.
            let spill_fd = verified_roots
                .has_spilled_shards()
                .then(|| st.reserve_external_fds(1))
                .transpose()?;
            verified_roots
                .try_for_each_entry(|acct, root| {
                    if let Some(bucket) = by_shard.get_mut(shard_for_account(acct)) {
                        bucket.push((acct, root));
                    }
                    Ok(())
                })
                .map_err(to_error)?;
            drop(spill_fd);
            let mut outdated = Vec::new();
            let shards: Vec<_> = by_shard.into_iter().enumerate().collect();
            for wave in shards.chunks(CURSOR_SHARD_WAVE_WIDTH) {
                outdated.extend(
                    wave.par_iter()
                        .map(|(shard, expected)| st.accounts_with_other_root(*shard, expected))
                        .collect::<Result<Vec<_>, SyncError>>()?
                        .into_iter()
                        .flatten(),
                );
            }
            for acct in &outdated {
                verified_roots.try_remove(acct).map_err(to_error)?;
            }
            let mut to_clear: HashSet<H256> = incomplete_accounts;
            to_clear.extend(outdated);
            Ok((verified_roots, to_clear))
        })
        .await?;
    let cleared = to_clear.len();
    crate::sync::flat_healing::clear_escalated_storage_accounts(
        staging,
        to_clear.into_iter().collect(),
        &mut Default::default(),
    )
    .await?;
    let mut target = std::mem::take(&mut roots.verified_storage_roots);
    let (target, merged) = staging
        .spawn_blocking_guarded(move |_| {
            let merged = target.extend_from(verified_roots);
            Ok((target, merged))
        })
        .await?;
    roots.verified_storage_roots = target;
    merged.map_err(to_error)?;
    Ok(cleared)
}

/// Pop up to `max_unique_roots` unique `storage_root` groups from `pending`, collapsing identical
/// proxy/clone `storage_root`s into a single wire request whose verified slots fan out to all owners.
fn take_deduped_early_batch(
    pending: &mut VecDeque<(H256, H256)>,
    queued_accounts: &mut HashSet<H256>,
    max_unique_roots: usize,
) -> Vec<(H256, Vec<H256>)> {
    if max_unique_roots == 0 || pending.is_empty() {
        return Vec::new();
    }
    let mut grouped: IndexMap<H256, Vec<H256>> = IndexMap::with_capacity(max_unique_roots);
    // Cap total scanned queue entries per dispatch so a burst of clones cannot monopolize the loop.
    let max_scan = max_unique_roots.saturating_mul(8).max(max_unique_roots);
    let mut scanned = 0usize;
    while scanned < max_scan {
        let Some(&(acct, root)) = pending.front() else {
            break;
        };
        if !grouped.contains_key(&root) && grouped.len() >= max_unique_roots {
            break;
        }
        pending.pop_front();
        queued_accounts.remove(&acct);
        grouped.entry(root).or_default().push(acct);
        scanned = scanned.saturating_add(1);
    }
    grouped.into_iter().collect()
}

struct EarlyMultiContract {
    epoch: u64,
    root: H256,
    owners: Vec<H256>,
    intervals: Vec<(H256, H256)>,
    active_tasks: usize,
    aborted: bool,
}

struct EarlyIntervalTask {
    contract_id: u64,
    epoch: u64,
    root: H256,
    rep_account: H256,
    start_hash: H256,
    end_hash: H256,
    retries: u8,
}

type EarlyStorageVerifiedBatch = Vec<(Vec<H256>, H256, Arc<[(H256, U256)]>)>;

struct EarlyPartialContract {
    owners: Vec<H256>,
    root: H256,
    prefix_slots: Arc<[(H256, U256)]>,
    last_hash: H256,
}

struct EarlyBatchPayload {
    completed: EarlyStorageVerifiedBatch,
    partial: Option<EarlyPartialContract>,
    unserved_tail: Vec<(H256, Vec<H256>)>,
}

type EarlyStorageBatchOutcome = Result<EarlyBatchPayload, ()>;

enum EarlyIntervalOutcome {
    EmptyVerified,
    Complete(Arc<[(H256, U256)]>),
    Partial(Arc<[(H256, U256)]>, H256),
    Failed,
}

enum EarlyWorkerMsg {
    Batch {
        peer_id: H256,
        resp_epoch: u64,
        dispatched_accts: Vec<H256>,
        outcome: EarlyStorageBatchOutcome,
        worker_outcome: WorkerOutcome,
        wait_ms: u64,
        verify_ms: u64,
        budget_hold: Arc<OwnedSemaphorePermit>,
    },
    Interval {
        contract_id: u64,
        peer_id: H256,
        resp_epoch: u64,
        start_hash: H256,
        end_hash: H256,
        retries: u8,
        outcome: EarlyIntervalOutcome,
        worker_outcome: WorkerOutcome,
        wait_ms: u64,
        verify_ms: u64,
        budget_hold: Arc<OwnedSemaphorePermit>,
    },
}

#[allow(clippy::too_many_arguments)]
async fn apply_early_worker_result(
    peers: &PeerHandler,
    writers: &ParallelFlatStorageWriters,
    result: &mut EarlyStorageResult,
    latest_desired: &mut HashMap<H256, (u64, H256)>,
    peer_id: H256,
    resp_epoch: u64,
    current_epoch: u64,
    channel_closed: bool,
    outcome: EarlyStorageBatchOutcome,
    worker_outcome: WorkerOutcome,
    wms: u64,
    vms: u64,
    pending: &mut VecDeque<(H256, H256)>,
    queued_accounts: &mut HashSet<H256>,
    inflight_account_counts: &mut HashMap<H256, usize>,
    next_multi_id: &mut u64,
    multi_contracts: &mut HashMap<u64, EarlyMultiContract>,
    multi_owners: &mut HashSet<H256>,
    interval_queue: &mut VecDeque<EarlyIntervalTask>,
    max_early_pending: usize,
    max_multi_contracts: usize,
    max_multi_owners: usize,
    max_multi_chunks: usize,
    max_incomplete_accounts: usize,
) -> Result<(), SyncError> {
    result.stats.wait_peer_ms = result.stats.wait_peer_ms.saturating_add(wms);
    result.stats.verify_cpu_ms = result.stats.verify_cpu_ms.saturating_add(vms);
    // Avoid penalizing honest peers for proof mismatches on responses from a superseded pivot epoch.
    if resp_epoch == current_epoch || !matches!(worker_outcome, WorkerOutcome::InvalidProof) {
        let _ = record_worker_feedback(peers, peer_id, worker_outcome);
    }
    if let Ok(payload) = outcome {
        // Offload any spilled-shard owner checks (covering BOTH completed accounts and any
        // partial large-contract candidate!) in one blocking batch reusing `writers.cycle_guard()`
        // so Tokio workers never perform per-account spill opens or nested barrier acquisitions.
        let spilled_existing: Option<FxHashMap<H256, H256>> =
            if result.verified_roots.has_spilled_shards() {
                let mut to_check: Vec<H256> = Vec::new();
                for (owners, root, _) in &payload.completed {
                    for &acct in owners {
                        if let Some(&(desired_ep, desired_root)) = latest_desired.get(&acct)
                            && (resp_epoch < desired_ep
                                || (resp_epoch == desired_ep && *root != desired_root))
                        {
                            continue;
                        }
                        if result.verified_roots.contains_key_hot(&acct).is_none() {
                            to_check.push(acct);
                        }
                    }
                }
                if let Some(partial) = &payload.partial {
                    for &acct in &partial.owners {
                        if let Some(&(desired_ep, desired_root)) = latest_desired.get(&acct)
                            && (resp_epoch < desired_ep
                                || (resp_epoch == desired_ep && partial.root != desired_root))
                        {
                            continue;
                        }
                        if result.verified_roots.contains_key_hot(&acct).is_none() {
                            to_check.push(acct);
                        }
                    }
                }
                if to_check.is_empty() {
                    None
                } else {
                    let vr = std::mem::take(&mut result.verified_roots);
                    let (vr, lookup_res) =
                        batch_lookup_verified_roots_blocking(writers.cycle_guard(), vr, to_check)
                            .await?;
                    result.verified_roots = vr;
                    Some(lookup_res?)
                }
            } else {
                None
            };
        let mut pending_inserts: Vec<(H256, H256)> = Vec::new();
        for (owners, root, slots) in payload.completed {
            let mut fresh_owners: Vec<H256> = Vec::new();
            let mut replace_owners: Vec<H256> = Vec::new();
            for acct in owners {
                // P2-2: Reject any response superseded by a newer desired `(epoch, root)`, or
                // currently owned by an active multi-interval download.
                if multi_owners.contains(&acct) {
                    continue;
                }
                if let Some(&(desired_ep, desired_root)) = latest_desired.get(&acct)
                    && (resp_epoch < desired_ep
                        || (resp_epoch == desired_ep && root != desired_root))
                {
                    continue;
                }
                let existing = match result.verified_roots.contains_key_hot(&acct) {
                    Some(false) => None,
                    Some(true) => result.verified_roots.try_get(&acct).map_err(|e| {
                        SyncError::FileSystem(format!("early verified roots read: {e}"))
                    })?,
                    None => spilled_existing
                        .as_ref()
                        .and_then(|m| m.get(&acct).copied()),
                };
                match existing {
                    Some(existing) if existing == root => continue,
                    Some(_) => replace_owners.push(acct),
                    None if result.incomplete_accounts.contains(&acct) => {
                        replace_owners.push(acct);
                    }
                    None => fresh_owners.push(acct),
                }
            }
            let total_owners = fresh_owners.len().saturating_add(replace_owners.len());
            if total_owners == 0 {
                continue;
            }
            let n = slots.len();
            SNAP_TELEMETRY.record_storage_batch_verified(n, total_owners, 0);
            if !fresh_owners.is_empty() {
                writers
                    .push_shared_with_replace(&fresh_owners, Arc::clone(&slots), false)
                    .await?;
                for acct in fresh_owners {
                    result.incomplete_accounts.remove(&acct);
                    pending_inserts.push((acct, root));
                }
            }
            if !replace_owners.is_empty() {
                writers
                    .push_shared_with_replace(&replace_owners, slots, true)
                    .await?;
                for acct in replace_owners {
                    result.incomplete_accounts.remove(&acct);
                    pending_inserts.push((acct, root));
                }
            }
            let n_u64 = u64::try_from(n).unwrap_or(u64::MAX);
            let owners_u64 = u64::try_from(total_owners).unwrap_or(u64::MAX);
            result.stats.slots_downloaded = result.stats.slots_downloaded.saturating_add(n_u64);
            result.stats.accounts_completed =
                result.stats.accounts_completed.saturating_add(owners_u64);
            METRICS.storage_leaves_downloaded.inc_by(n_u64);
        }
        // Determine clean-empty eligible owners for any partial large contract BEFORE inserting
        // `pending_inserts` into `result.verified_roots` so an insert-triggered shard spill
        // cannot invalidate `spilled_existing`.
        let mut completed_accounts_seen: HashSet<H256> = HashSet::new();
        for (acct, _) in &pending_inserts {
            completed_accounts_seen.insert(*acct);
        }
        let remaining_incomplete_cap =
            max_incomplete_accounts.saturating_sub(result.incomplete_accounts.len());
        let owner_admit_limit = max_multi_owners.min(remaining_incomplete_cap);
        let partial_admit = if let Some(partial) = payload.partial
            && resp_epoch == current_epoch
            && !channel_closed
            && owner_admit_limit > 0
            && multi_contracts.len() < max_multi_contracts
            && partial.last_hash < HASH_MAX
            && !partial.prefix_slots.is_empty()
        {
            let EarlyPartialContract {
                owners,
                root,
                prefix_slots,
                last_hash,
            } = partial;
            let mut eligible_owners = Vec::new();
            for acct in owners {
                if eligible_owners.len() >= owner_admit_limit {
                    break;
                }
                if completed_accounts_seen.contains(&acct)
                    || multi_owners.contains(&acct)
                    || result.incomplete_accounts.contains(&acct)
                {
                    continue;
                }
                if let Some(&(desired_ep, desired_root)) = latest_desired.get(&acct)
                    && (resp_epoch < desired_ep
                        || (resp_epoch == desired_ep && root != desired_root))
                {
                    continue;
                }
                let existing = match result.verified_roots.contains_key_hot(&acct) {
                    Some(false) => None,
                    Some(true) => result.verified_roots.try_get(&acct).map_err(|e| {
                        SyncError::FileSystem(format!("early multi verified roots read: {e}"))
                    })?,
                    None => spilled_existing
                        .as_ref()
                        .and_then(|m| m.get(&acct).copied()),
                };
                if existing.is_none() {
                    eligible_owners.push(acct);
                }
            }
            (!eligible_owners.is_empty()).then_some((
                eligible_owners,
                root,
                prefix_slots,
                last_hash,
            ))
        } else {
            None
        };

        if !pending_inserts.is_empty() {
            if result
                .verified_roots
                .could_spill_on_ops(pending_inserts.len())
            {
                let vr = std::mem::take(&mut result.verified_roots);
                let (vr, ins_res) = batch_insert_verified_roots_blocking(
                    writers.cycle_guard(),
                    vr,
                    pending_inserts,
                )
                .await?;
                result.verified_roots = vr;
                ins_res?;
            } else {
                for (acct, root) in pending_inserts {
                    result
                        .verified_roots
                        .try_insert_no_prev(acct, root)
                        .map_err(|e| {
                            SyncError::FileSystem(format!("early verified roots spill: {e}"))
                        })?;
                }
            }
        }

        // Admit a partial large contract (`Ok(true)`) into the bounded multi-interval pipeline
        // ONLY for strictly clean-empty owners on the current pivot epoch so we download
        // hundreds of millions of mega-contract slots in parallel during Account+Header sync!
        if let Some((eligible_owners, root, prefix_slots, last_hash)) = partial_admit
            && let Some(&rep_account) = eligible_owners.first()
        {
            // Fail-closed: record every owner in `incomplete_accounts` BEFORE pushing any
            // partial prefix slots to `writers` so cancellation/pivot-change/handoff always
            // leaves an exact superset of partial writes to clear before Bulk Storage.
            for &acct in &eligible_owners {
                result.incomplete_accounts.insert(acct);
                multi_owners.insert(acct);
                let cnt = inflight_account_counts.entry(acct).or_insert(0);
                *cnt = cnt.saturating_add(1);
                latest_desired.insert(acct, (resp_epoch, root));
            }
            let prefix_len = prefix_slots.len();
            SNAP_TELEMETRY.record_storage_batch_verified(prefix_len, eligible_owners.len(), 0);
            writers
                .push_shared_with_replace(&eligible_owners, prefix_slots, false)
                .await?;
            let n_u64 = u64::try_from(prefix_len).unwrap_or(u64::MAX);
            result.stats.slots_downloaded = result.stats.slots_downloaded.saturating_add(n_u64);
            METRICS.storage_leaves_downloaded.inc_by(n_u64);

            let start_hash_u256 = U256::from_big_endian(&last_hash.0).saturating_add(1.into());
            let missing_storage_range = U256::MAX.saturating_sub(start_hash_u256);
            let storage_density = start_hash_u256
                .checked_div(U256::from(prefix_len.max(1)))
                .unwrap_or(U256::one());
            let target_width = storage_density
                .saturating_mul(U256::from(10_000))
                .max(U256::one());
            let chunk_count = missing_storage_range
                .checked_div(target_width)
                .and_then(|q| usize::try_from(q).ok())
                .unwrap_or(max_multi_chunks)
                .clamp(1, max_multi_chunks);
            let chunk_size = missing_storage_range
                .checked_div(U256::from(chunk_count))
                .unwrap_or(U256::zero());

            let cid = *next_multi_id;
            *next_multi_id = next_multi_id.saturating_add(1);
            let mut intervals = Vec::with_capacity(chunk_count);
            for i in 0..chunk_count {
                let start =
                    start_hash_u256.saturating_add(chunk_size.saturating_mul(U256::from(i)));
                let end = if i.saturating_add(1) == chunk_count {
                    U256::MAX
                } else {
                    start.saturating_add(chunk_size).saturating_sub(U256::one())
                };
                let sh = H256::from_uint(&start);
                let eh = H256::from_uint(&end);
                intervals.push((sh, eh));
                interval_queue.push_back(EarlyIntervalTask {
                    contract_id: cid,
                    epoch: resp_epoch,
                    root,
                    rep_account,
                    start_hash: sh,
                    end_hash: eh,
                    retries: 0,
                });
            }
            multi_contracts.insert(
                cid,
                EarlyMultiContract {
                    epoch: resp_epoch,
                    root,
                    owners: eligible_owners,
                    intervals,
                    active_tasks: 0,
                    aborted: false,
                },
            );
        }

        // Re-queue any accounts from the unserved tail of a byte-capped batch so encountering
        // a large contract at index 5 never drops contracts 6..799 on the floor!
        if resp_epoch == current_epoch && !channel_closed && !payload.unserved_tail.is_empty() {
            let mut avail = max_early_pending.saturating_sub(pending.len());
            for (root, owners) in payload.unserved_tail {
                if avail == 0 {
                    break;
                }
                for acct in owners {
                    if avail == 0 {
                        break;
                    }
                    if multi_owners.contains(&acct) {
                        continue;
                    }
                    if let Some(&(desired_ep, desired_root)) = latest_desired.get(&acct)
                        && (resp_epoch < desired_ep
                            || (resp_epoch == desired_ep && root != desired_root))
                    {
                        continue;
                    }
                    if queued_accounts.insert(acct) {
                        latest_desired.insert(acct, (resp_epoch, root));
                        pending.push_back((acct, root));
                        avail = avail.saturating_sub(1);
                    }
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_early_interval_result(
    peers: &PeerHandler,
    writers: &ParallelFlatStorageWriters,
    result: &mut EarlyStorageResult,
    contract_id: u64,
    peer_id: H256,
    resp_epoch: u64,
    current_epoch: u64,
    channel_closed: bool,
    start_hash: H256,
    end_hash: H256,
    retries: u8,
    outcome: EarlyIntervalOutcome,
    worker_outcome: WorkerOutcome,
    wms: u64,
    vms: u64,
    multi_contracts: &mut HashMap<u64, EarlyMultiContract>,
    multi_owners: &mut HashSet<H256>,
    interval_queue: &mut VecDeque<EarlyIntervalTask>,
    inflight_account_counts: &mut HashMap<H256, usize>,
    queued_accounts: &HashSet<H256>,
    latest_desired: &mut HashMap<H256, (u64, H256)>,
    max_retries: u8,
) -> Result<(), SyncError> {
    result.stats.wait_peer_ms = result.stats.wait_peer_ms.saturating_add(wms);
    result.stats.verify_cpu_ms = result.stats.verify_cpu_ms.saturating_add(vms);
    if resp_epoch == current_epoch || !matches!(worker_outcome, WorkerOutcome::InvalidProof) {
        let _ = record_worker_feedback(peers, peer_id, worker_outcome);
    }

    let Some(contract) = multi_contracts.get_mut(&contract_id) else {
        return Ok(());
    };
    contract.active_tasks = contract.active_tasks.saturating_sub(1);

    if contract.aborted || contract.epoch != current_epoch || resp_epoch != contract.epoch {
        contract.aborted = true;
    } else {
        // Prune any owner superseded by a newer desired `(epoch, root)` (leaving it in
        // `result.incomplete_accounts` so it gets cleared before Bulk Storage).
        let c_epoch = contract.epoch;
        let c_root = contract.root;
        let mut superseded = Vec::new();
        contract.owners.retain(|acct| {
            let still_valid = latest_desired
                .get(acct)
                .is_none_or(|&(ep, r)| c_epoch >= ep && (c_epoch > ep || r == c_root));
            if !still_valid {
                superseded.push(*acct);
            }
            still_valid
        });
        for acct in superseded {
            multi_owners.remove(&acct);
            if let Some(cnt) = inflight_account_counts.get_mut(&acct) {
                if *cnt > 1 {
                    *cnt = cnt.saturating_sub(1);
                } else {
                    inflight_account_counts.remove(&acct);
                    if !queued_accounts.contains(&acct) {
                        latest_desired.remove(&acct);
                    }
                }
            }
        }
        if contract.owners.is_empty() {
            contract.aborted = true;
        }
    }

    if !contract.aborted {
        match outcome {
            EarlyIntervalOutcome::EmptyVerified => {
                if let Some(pos) = contract
                    .intervals
                    .iter()
                    .position(|iv| *iv == (start_hash, end_hash))
                {
                    contract.intervals.swap_remove(pos);
                }
            }
            EarlyIntervalOutcome::Complete(slots) => {
                if !slots.is_empty() {
                    let n = slots.len();
                    SNAP_TELEMETRY.record_storage_batch_verified(n, contract.owners.len(), 0);
                    writers
                        .push_shared_with_replace(&contract.owners, slots, false)
                        .await?;
                    let n_u64 = u64::try_from(n).unwrap_or(u64::MAX);
                    result.stats.slots_downloaded =
                        result.stats.slots_downloaded.saturating_add(n_u64);
                    METRICS.storage_leaves_downloaded.inc_by(n_u64);
                }
                if let Some(pos) = contract
                    .intervals
                    .iter()
                    .position(|iv| *iv == (start_hash, end_hash))
                {
                    contract.intervals.swap_remove(pos);
                }
            }
            EarlyIntervalOutcome::Partial(slots, next_start) => {
                if !slots.is_empty() {
                    let n = slots.len();
                    SNAP_TELEMETRY.record_storage_batch_verified(n, contract.owners.len(), 0);
                    writers
                        .push_shared_with_replace(&contract.owners, slots, false)
                        .await?;
                    let n_u64 = u64::try_from(n).unwrap_or(u64::MAX);
                    result.stats.slots_downloaded =
                        result.stats.slots_downloaded.saturating_add(n_u64);
                    METRICS.storage_leaves_downloaded.inc_by(n_u64);
                }
                if !channel_closed
                    && next_start <= end_hash
                    && let Some((old_start, _)) = contract
                        .intervals
                        .iter_mut()
                        .find(|iv| **iv == (start_hash, end_hash))
                {
                    *old_start = next_start;
                    if let Some(&rep_account) = contract.owners.first() {
                        interval_queue.push_front(EarlyIntervalTask {
                            contract_id,
                            epoch: contract.epoch,
                            root: contract.root,
                            rep_account,
                            start_hash: next_start,
                            end_hash,
                            retries: 0,
                        });
                    }
                } else {
                    contract.aborted = true;
                }
            }
            EarlyIntervalOutcome::Failed => {
                let next_retries = retries.saturating_add(1);
                if !channel_closed
                    && next_retries < max_retries
                    && let Some(&rep_account) = contract.owners.first()
                {
                    interval_queue.push_back(EarlyIntervalTask {
                        contract_id,
                        epoch: contract.epoch,
                        root: contract.root,
                        rep_account,
                        start_hash,
                        end_hash,
                        retries: next_retries,
                    });
                } else {
                    contract.aborted = true;
                }
            }
        }
    }

    let should_finalize_verified =
        !contract.aborted && contract.intervals.is_empty() && contract.active_tasks == 0;
    let should_drop_aborted = contract.aborted && contract.active_tasks == 0;

    if should_finalize_verified {
        if let Some(finished) = multi_contracts.remove(&contract_id) {
            let owners_u64 = u64::try_from(finished.owners.len()).unwrap_or(u64::MAX);
            let pending_inserts: Vec<(H256, H256)> = finished
                .owners
                .iter()
                .map(|&acct| (acct, finished.root))
                .collect();
            if result
                .verified_roots
                .could_spill_on_ops(pending_inserts.len())
            {
                let vr = std::mem::take(&mut result.verified_roots);
                let (vr, ins_res) = batch_insert_verified_roots_blocking(
                    writers.cycle_guard(),
                    vr,
                    pending_inserts,
                )
                .await?;
                result.verified_roots = vr;
                ins_res?;
            } else {
                for (acct, root) in pending_inserts {
                    result
                        .verified_roots
                        .try_insert_no_prev(acct, root)
                        .map_err(|e| {
                            SyncError::FileSystem(format!("early multi verified roots spill: {e}"))
                        })?;
                }
            }
            for acct in finished.owners {
                result.incomplete_accounts.remove(&acct);
                multi_owners.remove(&acct);
                if let Some(cnt) = inflight_account_counts.get_mut(&acct) {
                    if *cnt > 1 {
                        *cnt = cnt.saturating_sub(1);
                    } else {
                        inflight_account_counts.remove(&acct);
                        if !queued_accounts.contains(&acct) {
                            latest_desired.remove(&acct);
                        }
                    }
                }
            }
            result.stats.accounts_completed =
                result.stats.accounts_completed.saturating_add(owners_u64);
        }
    } else if should_drop_aborted && let Some(aborted) = multi_contracts.remove(&contract_id) {
        for acct in aborted.owners {
            multi_owners.remove(&acct);
            if let Some(cnt) = inflight_account_counts.get_mut(&acct) {
                if *cnt > 1 {
                    *cnt = cnt.saturating_sub(1);
                } else {
                    inflight_account_counts.remove(&acct);
                    if !queued_accounts.contains(&acct) {
                        latest_desired.remove(&acct);
                    }
                }
            }
        }
    }
    Ok(())
}

#[inline]
fn classify_early_verify_error(roots_may_be_stale: bool) -> VerifyFailure {
    if roots_may_be_stale {
        VerifyFailure::StaleRootMismatch
    } else {
        VerifyFailure::InvalidProof
    }
}

#[inline]
fn map_early_verify_result(
    verify_res: Result<(EarlyBatchPayload, u64), VerifyFailure>,
    rtt: Duration,
) -> (EarlyStorageBatchOutcome, WorkerOutcome) {
    match verify_res {
        Ok((out, wire_bytes)) => (
            Ok(out),
            WorkerOutcome::Verified {
                verified_bytes: wire_bytes,
                rtt,
            },
        ),
        Err(VerifyFailure::InvalidProof) => (Err(()), WorkerOutcome::InvalidProof),
        Err(VerifyFailure::StaleRootMismatch) => (Err(()), WorkerOutcome::StaleRootMismatch),
        Err(_) => (Err(()), WorkerOutcome::TimeoutOrEmpty { rtt }),
    }
}

#[inline]
fn map_early_interval_verify_result(
    verify_res: Result<(EarlyIntervalOutcome, u64), VerifyFailure>,
    rtt: Duration,
) -> (EarlyIntervalOutcome, WorkerOutcome) {
    match verify_res {
        Ok((out, wire_bytes)) => (
            out,
            WorkerOutcome::Verified {
                verified_bytes: wire_bytes,
                rtt,
            },
        ),
        Err(VerifyFailure::InvalidProof) => {
            (EarlyIntervalOutcome::Failed, WorkerOutcome::InvalidProof)
        }
        Err(VerifyFailure::StaleRootMismatch) => (
            EarlyIntervalOutcome::Failed,
            WorkerOutcome::StaleRootMismatch,
        ),
        Err(_) => (
            EarlyIntervalOutcome::Failed,
            WorkerOutcome::TimeoutOrEmpty { rtt },
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_early_storage_batch(
    peer_id: H256,
    mut connection: PeerConnection,
    permit: RequestPermit,
    sched_guard: SnapInFlightGuard,
    tuning: PeerRequestTuning,
    state_root: H256,
    pivot_epoch: u64,
    roots_may_be_stale: bool,
    batch: Vec<(H256, Vec<H256>)>,
    response_budget: Arc<OwnedSemaphorePermit>,
) -> EarlyWorkerMsg {
    let dispatched_accts: Vec<H256> = batch
        .iter()
        .flat_map(|(_, owners)| owners.iter().copied())
        .collect();
    let account_hashes: Vec<H256> = batch
        .iter()
        .filter_map(|(_, owners)| owners.first().copied())
        .collect();
    let request = RLPxMessage::GetStorageRanges(GetStorageRanges {
        id: rand::random(),
        root_hash: state_root,
        account_hashes,
        starting_hash: H256::zero(),
        limit_hash: HASH_MAX,
        response_bytes: tuning
            .response_bytes
            .min(crate::snap::client::MAX_STORAGE_RANGE_REQUEST_BYTES),
    });

    let peer_t0 = Instant::now();
    let response = connection
        .outgoing_request_with_budget(request, tuning.timeout, Some(Arc::clone(&response_budget)))
        .await;
    drop(permit);
    drop(sched_guard);
    let rtt = peer_t0.elapsed();
    let wait_ms = u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX);

    let verify_t0 = Instant::now();
    // P1-1 + P1-2: Route early-storage verification through the exact same process-wide
    // `SNAP_VERIFY_CONCURRENCY` + `SNAP_VERIFY_MEM_BUDGET` + decoded acceptance cap as account and
    // bulk-storage workers so overlapping early storage cannot spike verification RSS.
    let (outcome, worker_outcome) = match response {
        Ok(msg) => {
            let verify_res = crate::snap::client::run_bounded_verify(msg, &|msg| {
                let RLPxMessage::StorageRanges(StorageRanges { slots, proof, .. }) = msg else {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                };
                if slots.is_empty() || slots.len() > batch.len() {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                }
                let mut verified_bytes = 0usize;
                let proof_vecs = encodable_to_proof(&proof);
                let served_len = slots.len();
                let last_idx = served_len.saturating_sub(1);
                let mut completed = Vec::with_capacity(served_len);
                let mut partial = None;
                // A peer leaves out contracts whose storage is empty by now, which shifts all
                // later answers. With possibly stale roots, look a little ahead for the contract
                // an answer proves.
                let lookahead = if roots_may_be_stale {
                    STALE_BATCH_LOOKAHEAD
                } else {
                    1
                };
                let mut next = 0usize;
                for (i, acct_slots) in slots.into_iter().enumerate() {
                    if acct_slots.is_empty() {
                        if roots_may_be_stale {
                            next = next.saturating_add(1);
                            continue;
                        }
                        return Err(VerifyFailure::TimeoutOrEmpty);
                    }
                    let candidates = batch.iter().enumerate().skip(next).take(lookahead);
                    next = next.saturating_add(1);
                    let edge = if i == last_idx {
                        proof_vecs.as_slice()
                    } else {
                        &[]
                    };
                    let mut keys = Vec::with_capacity(acct_slots.len());
                    let mut vals = Vec::with_capacity(acct_slots.len());
                    for s in &acct_slots {
                        keys.push(s.hash);
                        let mut rlp = Vec::with_capacity(33);
                        s.data.encode(&mut rlp);
                        vals.push(rlp);
                    }
                    let mut matched = None;
                    for (idx, (root, owners)) in candidates {
                        if let Ok(more) = verify_range(*root, &H256::zero(), &keys, &vals, edge) {
                            next = idx.saturating_add(1);
                            matched = Some((root, owners, more));
                            break;
                        }
                    }
                    if matched.is_some_and(|(_, _, more)| !more || i == last_idx) {
                        verified_bytes = verified_bytes.saturating_add(acct_slots.length());
                        if i == last_idx {
                            verified_bytes = verified_bytes.saturating_add(proof.length());
                        }
                    }
                    match matched {
                        Some((root, owners, false)) => {
                            // Complete verified storage for this contract (and any shared-root clones)!
                            let flat: Arc<[(H256, U256)]> = acct_slots
                                .into_iter()
                                .map(|s| (s.hash, s.data))
                                .collect::<Vec<_>>()
                                .into();
                            completed.push((owners.clone(), *root, flat));
                        }
                        Some((root, owners, true)) if i == last_idx => {
                            // Verified prefix of a large contract: return it so the early pipeline
                            // can split `[last_hash+1..=HASH_MAX]` into parallel sub-intervals!
                            if let Some(&last_hash) = keys.last() {
                                let flat: Arc<[(H256, U256)]> = acct_slots
                                    .into_iter()
                                    .map(|s| (s.hash, s.data))
                                    .collect::<Vec<_>>()
                                    .into();
                                partial = Some(EarlyPartialContract {
                                    owners: owners.clone(),
                                    root: *root,
                                    prefix_slots: flat,
                                    last_hash,
                                });
                            }
                            break;
                        }
                        // Every contract is proven against its own root, so one that changed
                        // since says nothing about the others.
                        _ if roots_may_be_stale => {}
                        _ => {
                            return Err(classify_early_verify_error(roots_may_be_stale));
                        }
                    }
                }
                if completed.is_empty() && partial.is_none() {
                    return Err(classify_early_verify_error(roots_may_be_stale));
                }
                let unserved_tail = batch.get(next..).unwrap_or_default().to_vec();
                Ok((
                    EarlyBatchPayload {
                        completed,
                        partial,
                        unserved_tail,
                    },
                    u64::try_from(verified_bytes).unwrap_or(u64::MAX),
                ))
            })
            .await;
            map_early_verify_result(verify_res, rtt)
        }
        Err(_) => (Err(()), WorkerOutcome::TimeoutOrEmpty { rtt }),
    };
    let verify_elapsed = verify_t0.elapsed();
    SNAP_TELEMETRY.record_verify_cpu(verify_elapsed);
    let verify_ms = u64::try_from(verify_elapsed.as_millis()).unwrap_or(u64::MAX);
    EarlyWorkerMsg::Batch {
        peer_id,
        resp_epoch: pivot_epoch,
        dispatched_accts,
        outcome,
        worker_outcome,
        wait_ms,
        verify_ms,
        budget_hold: response_budget,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_early_storage_interval(
    peer_id: H256,
    mut connection: PeerConnection,
    permit: RequestPermit,
    sched_guard: SnapInFlightGuard,
    tuning: PeerRequestTuning,
    state_root: H256,
    task: EarlyIntervalTask,
    roots_may_be_stale: bool,
    response_budget: Arc<OwnedSemaphorePermit>,
) -> EarlyWorkerMsg {
    let request = RLPxMessage::GetStorageRanges(GetStorageRanges {
        id: rand::random(),
        root_hash: state_root,
        account_hashes: vec![task.rep_account],
        starting_hash: task.start_hash,
        limit_hash: task.end_hash,
        response_bytes: tuning
            .response_bytes
            .min(crate::snap::client::MAX_STORAGE_RANGE_REQUEST_BYTES),
    });

    let peer_t0 = Instant::now();
    let response = connection
        .outgoing_request_with_budget(request, tuning.timeout, Some(Arc::clone(&response_budget)))
        .await;
    drop(permit);
    drop(sched_guard);
    let rtt = peer_t0.elapsed();
    let wait_ms = u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX);

    let verify_t0 = Instant::now();
    let start_hash = task.start_hash;
    let end_hash = task.end_hash;
    let storage_root = task.root;
    let (outcome, worker_outcome) = match response {
        Ok(msg) => {
            let verify_res = crate::snap::client::run_bounded_verify(msg, &|msg| {
                let RLPxMessage::StorageRanges(StorageRanges { slots, proof, .. }) = msg else {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                };
                let is_empty = slots.is_empty()
                    || (slots.len() == 1 && slots.first().is_some_and(Vec::is_empty));
                if is_empty && !proof.is_empty() {
                    let wire_bytes = u64::try_from(slots.length().saturating_add(proof.length()))
                        .unwrap_or(u64::MAX);
                    let proof_vecs = encodable_to_proof(&proof);
                    return match verify_range(storage_root, &start_hash, &[], &[], &proof_vecs) {
                        Ok(false) => Ok((EarlyIntervalOutcome::EmptyVerified, wire_bytes)),
                        _ => Err(classify_early_verify_error(roots_may_be_stale)),
                    };
                }
                if slots.len() != 1 {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                }
                let wire_bytes = u64::try_from(slots.length().saturating_add(proof.length()))
                    .unwrap_or(u64::MAX);
                let proof_vecs = encodable_to_proof(&proof);
                let Some(acct_slots) = slots.into_iter().next() else {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                };
                if acct_slots.is_empty() {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                }
                let mut keys = Vec::with_capacity(acct_slots.len());
                let mut vals = Vec::with_capacity(acct_slots.len());
                for s in &acct_slots {
                    keys.push(s.hash);
                    let mut rlp = Vec::with_capacity(33);
                    s.data.encode(&mut rlp);
                    vals.push(rlp);
                }
                let more = match verify_range(storage_root, &start_hash, &keys, &vals, &proof_vecs)
                {
                    Ok(m) => m,
                    Err(_) => return Err(classify_early_verify_error(roots_may_be_stale)),
                };
                let last_hash = keys.last().copied();
                let flat: Arc<[(H256, U256)]> = acct_slots
                    .into_iter()
                    .filter(|s| s.hash >= start_hash && s.hash <= end_hash)
                    .map(|s| (s.hash, s.data))
                    .collect::<Vec<_>>()
                    .into();
                if more && let Some(last_h) = last_hash {
                    let next_u256 = U256::from_big_endian(&last_h.0).saturating_add(1.into());
                    let next_h = H256::from_uint(&next_u256);
                    if last_h < HASH_MAX && next_h <= end_hash {
                        return Ok((EarlyIntervalOutcome::Partial(flat, next_h), wire_bytes));
                    }
                }
                Ok((EarlyIntervalOutcome::Complete(flat), wire_bytes))
            })
            .await;
            map_early_interval_verify_result(verify_res, rtt)
        }
        Err(_) => (
            EarlyIntervalOutcome::Failed,
            WorkerOutcome::TimeoutOrEmpty { rtt },
        ),
    };
    let verify_elapsed = verify_t0.elapsed();
    SNAP_TELEMETRY.record_verify_cpu(verify_elapsed);
    let verify_ms = u64::try_from(verify_elapsed.as_millis()).unwrap_or(u64::MAX);
    EarlyWorkerMsg::Interval {
        contract_id: task.contract_id,
        peer_id,
        resp_epoch: task.epoch,
        start_hash,
        end_hash,
        retries: task.retries,
        outcome,
        worker_outcome,
        wait_ms,
        verify_ms,
        budget_hold: response_budget,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::utils::keccak;
    use ethrex_storage::EngineType;
    use ethrex_trie::{Trie, verify_complete_range};

    #[tokio::test]
    async fn parallel_flat_storage_writers_preserve_per_account_ordering_and_parity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging =
            Arc::new(SnapFlatStaging::open_fresh(dir.path().join("stage")).expect("open"));
        let writers = ParallelFlatStorageWriters::spawn(staging.clone()).await;

        // 32 accounts across all 16 shards; each account receives multiple sequential updates
        // where later updates overwrite earlier values for the same slot.
        let mut expected: HashMap<H256, HashMap<H256, U256>> = HashMap::new();
        for i in 0u64..32 {
            let acct = keccak(format!("acct-{i}").as_bytes());
            let s1 = keccak(1u64.to_be_bytes());
            let s2 = keccak(2u64.to_be_bytes());
            let batch1: Arc<[(H256, U256)]> =
                vec![(s1, U256::from(i + 1)), (s2, U256::from(i + 100))].into();
            let batch2: Arc<[(H256, U256)]> = vec![(s1, U256::from(i + 999))].into();
            writers.push_shared(&[acct], batch1).await.expect("push 1");
            writers.push_shared(&[acct], batch2).await.expect("push 2");
            let entry = expected.entry(acct).or_default();
            entry.insert(s1, U256::from(i + 999));
            entry.insert(s2, U256::from(i + 100));
        }

        let (_disk_ms, written) = writers.finish().await.expect("finish");
        assert!(written >= 32 * 2);

        for (acct, exp_slots) in expected {
            let got = staging
                .scan_slots_range(acct, H256::zero(), HASH_MAX)
                .expect("scan");
            let got_map: HashMap<H256, U256> = got.into_iter().collect();
            assert_eq!(got_map, exp_slots);
        }
    }

    #[tokio::test]
    async fn parallel_trie_storage_writers_match_single_writer_state_root() {
        let store_parallel = Store::new("", EngineType::InMemory).expect("store");
        let store_single = Store::new("", EngineType::InMemory).expect("store");
        let mut writers = ParallelTrieStorageWriters::spawn(store_parallel.clone()).await;

        let mut expected_roots = Vec::new();
        for i in 0u64..32 {
            let acct = keccak(format!("trie-acct-{i}").as_bytes());
            let mut trie = Trie::empty_in_memory();
            let mut keys = Vec::new();
            let mut vals = Vec::new();
            for j in 1u64..=8 {
                let k = keccak((i * 100 + j).to_be_bytes());
                let v = U256::from(i * 1000 + j).encode_to_vec();
                trie.insert(k.0.to_vec(), v.clone()).expect("insert");
                keys.push((k, v));
            }
            keys.sort_by_key(|(k, _)| *k);
            let (k_vec, v_vec): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
            let root = trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
            let nodes = verify_complete_range(root, &k_vec, &v_vec).expect("verify");
            vals.push((acct, nodes.clone()));
            store_single
                .write_storage_trie_nodes_batch(vals)
                .await
                .expect("single write");
            writers
                .push(&[acct], nodes, k_vec.len())
                .await
                .expect("parallel push");
            expected_roots.push((acct, root));
        }

        writers.finish().await.expect("finish");
        for (acct, root) in expected_roots {
            let p_trie = store_parallel
                .open_direct_storage_trie(acct, root)
                .expect("open parallel");
            let s_trie = store_single
                .open_direct_storage_trie(acct, root)
                .expect("open single");
            p_trie.validate().expect("validate parallel");
            s_trie.validate().expect("validate single");
        }
    }

    #[test]
    fn early_storage_dedup_groups_shared_roots_and_respects_cap() {
        assert_eq!(early_storage_inflight_cap(0), 0);
        assert_eq!(early_storage_inflight_cap(1), 1);
        assert_eq!(early_storage_inflight_cap(3), 1);
        assert_eq!(early_storage_inflight_cap(7), 3);
        assert_eq!(early_storage_inflight_cap(10), 5);
        assert_eq!(early_storage_inflight_cap(15), 7);
        assert_eq!(early_storage_inflight_cap(16), 8);
        assert_eq!(early_storage_inflight_cap(32), 24);
        assert_eq!(early_storage_inflight_cap(56), 48);
        assert_eq!(early_storage_inflight_cap(64), 56);
        assert_eq!(early_storage_inflight_cap(120), 96);

        let root_a = keccak(b"root-a");
        let root_b = keccak(b"root-b");
        let root_c = keccak(b"root-c");
        let a1 = keccak(b"acct-a1");
        let a2 = keccak(b"acct-a2");
        let b1 = keccak(b"acct-b1");
        let c1 = keccak(b"acct-c1");

        let mut pending =
            VecDeque::from(vec![(a1, root_a), (a2, root_a), (b1, root_b), (c1, root_c)]);
        let mut queued: HashSet<H256> = [a1, a2, b1, c1].into_iter().collect();

        // Request at most 2 unique storage roots -> must group a1 & a2 together + b1, leaving c1 queued.
        let batch = take_deduped_early_batch(&mut pending, &mut queued, 2);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0], (root_a, vec![a1, a2]));
        assert_eq!(batch[1], (root_b, vec![b1]));

        // Early storage verification failure classification must preserve InvalidProof quarantine
        // for fresh epoch-matched roots and neutral StaleRootMismatch feedback for stale roots.
        let rtt = Duration::from_millis(25);
        assert!(matches!(
            map_early_verify_result(Err(classify_early_verify_error(false)), rtt),
            (Err(()), WorkerOutcome::InvalidProof)
        ));
        assert!(matches!(
            map_early_verify_result(Err(classify_early_verify_error(true)), rtt),
            (Err(()), WorkerOutcome::StaleRootMismatch)
        ));
        assert!(matches!(
            map_early_verify_result(Err(VerifyFailure::TimeoutOrEmpty), rtt),
            (Err(()), WorkerOutcome::TimeoutOrEmpty { .. })
        ));
        assert!(matches!(
            map_early_interval_verify_result(Err(classify_early_verify_error(true)), rtt),
            (
                EarlyIntervalOutcome::Failed,
                WorkerOutcome::StaleRootMismatch
            )
        ));
        assert!(matches!(
            map_early_interval_verify_result(Err(classify_early_verify_error(false)), rtt),
            (EarlyIntervalOutcome::Failed, WorkerOutcome::InvalidProof)
        ));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0], (c1, root_c));
        assert!(queued.contains(&c1));
        assert!(!queued.contains(&a1));
        assert!(!queued.contains(&a2));
        assert!(!queued.contains(&b1));
    }

    #[test]
    fn staging_cursor_has_passed_and_shared_root_cache_enforce_exact_bounds() {
        let mut cursor = StagingPendingStorageCursor::new();
        assert!(!cursor.is_exhausted());

        let s0_lo = H256::from_slice(&[0x00; 32]);
        let s0_mid = {
            let mut b = [0x00u8; 32];
            b[0] = 0x05;
            H256::from_slice(&b)
        };
        let s0_hi = {
            let mut b = [0xffu8; 32];
            b[0] = 0x0f;
            H256::from_slice(&b)
        };
        let s1_lo = {
            let mut b = [0x00u8; 32];
            b[0] = 0x10;
            H256::from_slice(&b)
        };

        // At fresh start (all 16 shards at key 0x00..00), nothing has been passed yet.
        assert!(!cursor.has_passed(s0_lo));
        assert!(!cursor.has_passed(s0_mid));
        assert!(!cursor.has_passed(s1_lo));

        // Advance shard 0 right past `s0_mid` (independent of shard 1).
        cursor.shard_next_keys[0] = next_h256_key(s0_mid);
        assert!(cursor.has_passed(s0_lo));
        assert!(cursor.has_passed(s0_mid));
        assert!(!cursor.has_passed(s0_hi));
        assert!(!cursor.has_passed(s1_lo));

        // Advance shard 0 past its boundary (`s0_hi` -> exhausted `None`).
        cursor.shard_next_keys[0] = None;
        assert!(cursor.has_passed(s0_hi));
        assert!(!cursor.has_passed(s1_lo));
        assert!(!cursor.is_exhausted());

        // Advance shard 1 partway independently.
        cursor.shard_next_keys[1] = next_h256_key(s1_lo);
        assert!(cursor.has_passed(s1_lo));

        // Exhausted cursor (all 16 shards `None`) has passed every key.
        cursor.shard_next_keys = [None; SHARD_COUNT];
        assert!(cursor.is_exhausted());
        assert!(cursor.has_passed(H256::repeat_byte(0xff)));

        // SharedRootCache: rejects empty and >16-slot entries, caches small proxies, and enforces byte cap.
        let mut cache = SharedRootCache::default();
        let empty_slots: Arc<[(H256, U256)]> = Arc::from(Vec::new());
        cache.insert_if_eligible(keccak(b"empty"), &empty_slots);
        assert!(cache.get(&keccak(b"empty")).is_none());

        let big_slots: Arc<[(H256, U256)]> = Arc::from(
            (0..(SHARED_ROOT_CACHE_MAX_SLOTS + 1))
                .map(|i| (keccak(i.to_be_bytes()), U256::from(i + 1)))
                .collect::<Vec<_>>(),
        );
        cache.insert_if_eligible(keccak(b"too-big"), &big_slots);
        assert!(cache.get(&keccak(b"too-big")).is_none());

        let small_slots: Arc<[(H256, U256)]> = Arc::from(vec![
            (keccak(b"k1"), U256::from(42)),
            (keccak(b"k2"), U256::from(99)),
        ]);
        let proxy_root = keccak(b"proxy-root");
        cache.insert_if_eligible(proxy_root, &small_slots);
        assert_eq!(cache.get(&proxy_root).as_deref(), Some(&small_slots[..]));
        assert!(cache.payload_bytes <= SHARED_ROOT_CACHE_MAX_PAYLOAD_BYTES);

        // Saturation test: inserting 20,000 distinct 16-slot roots must enforce BOTH entry cap
        // and strict 14 MiB payload ceiling (keeping total table + payloads strictly < 16 MiB).
        let max_slots: Arc<[(H256, U256)]> = Arc::from(
            (0..SHARED_ROOT_CACHE_MAX_SLOTS)
                .map(|i| (keccak(i.to_be_bytes()), U256::from(i + 1)))
                .collect::<Vec<_>>(),
        );
        for i in 0u32..20_000 {
            cache.insert_if_eligible(keccak(i.to_be_bytes()), &max_slots);
        }
        assert!(cache.entries.len() <= SHARED_ROOT_CACHE_MAX_ENTRIES);
        assert!(cache.payload_bytes <= SHARED_ROOT_CACHE_MAX_PAYLOAD_BYTES);
    }

    #[test]
    fn estimate_snap_verify_permits_enforces_decoded_caps_and_scales_with_actual_size() {
        use crate::rlpx::snap::{AccountRange, StorageSlot};
        use crate::snap::client::{
            MAX_ACCEPTED_ACCOUNT_PROOF_BYTES, MAX_ACCEPTED_ACCOUNTS_PER_RESP,
            MAX_ACCEPTED_PROOF_ELEMENTS, MAX_ACCEPTED_STORAGE_LISTS_PER_RESP,
            MAX_ACCEPTED_STORAGE_PROOF_BYTES, MAX_ACCEPTED_STORAGE_PROOF_ELEMENTS,
            MAX_ACCEPTED_STORAGE_SLOTS_PER_RESP, estimate_snap_verify_permits,
        };
        use bytes::Bytes;

        // 1. Normal 8,191-slot response scales proportionally (8191*2048 + 64 -> 256 units = 16 MiB).
        let normal_slots = vec![
            (0..8_191u32)
                .map(|i| StorageSlot {
                    hash: H256::from_low_u64_be(u64::from(i)),
                    data: U256::from(i),
                })
                .collect(),
        ];
        let normal_msg = RLPxMessage::StorageRanges(StorageRanges {
            id: 1,
            slots: normal_slots,
            proof: Vec::new(),
        });
        let normal_permits = estimate_snap_verify_permits(&normal_msg).expect("normal fits");
        assert_eq!(normal_permits, 256);

        // 2. Maximum codec-accepted StorageRanges payload (`18,432` slots + `256 KiB` proof) fits
        //    cleanly inside the 128 MiB per-call verify ceiling (zero false peer rejections for
        //    honest 512 KiB + 10% Geth-slack responses!).
        let max_slots = vec![
            (0..MAX_ACCEPTED_STORAGE_SLOTS_PER_RESP)
                .map(|i| StorageSlot {
                    hash: H256::from_low_u64_be(u64::try_from(i).unwrap_or(0)),
                    data: U256::from(i),
                })
                .collect(),
        ];
        let max_valid_storage = RLPxMessage::StorageRanges(StorageRanges {
            id: 2,
            slots: max_slots,
            proof: vec![Bytes::from(vec![0u8; MAX_ACCEPTED_STORAGE_PROOF_BYTES])],
        });
        let max_valid_permits =
            estimate_snap_verify_permits(&max_valid_storage).expect("max valid storage fits");
        assert!(max_valid_permits > normal_permits && max_valid_permits <= 2_048);

        // 2b. Honest Geth worst-case response for a 1 MiB request with full 10% finish-account
        //     slack (`ceil(1,153,433 / 33) = 34,953` 1-byte slots) round-trips cleanly through
        //     the Snappy/RLP wire codec!
        let geth_max_slots: Vec<StorageSlot> = (1usize..=34_953)
            .map(|i| StorageSlot {
                hash: H256::from_low_u64_be(u64::try_from(i).unwrap_or(0)),
                data: U256::from(1u64),
            })
            .collect();
        let geth_resp = StorageRanges {
            id: 22,
            slots: vec![geth_max_slots],
            proof: Vec::new(),
        };
        let mut geth_wire = Vec::new();
        crate::rlpx::message::RLPxMessage::encode(&geth_resp, &mut geth_wire)
            .expect("encode geth response");
        let geth_decoded: StorageRanges = crate::rlpx::message::RLPxMessage::decode(&geth_wire)
            .expect("honest Geth 10%-slack response must decode cleanly");
        assert_eq!(geth_decoded.slots[0].len(), 34_953);
        assert!(estimate_snap_verify_permits(&RLPxMessage::StorageRanges(geth_decoded)).is_ok());

        // 3. Oversized slot count (> 18,432) is rejected cleanly as TimeoutOrEmpty (no false peer ban).
        let oversized_slots = vec![
            (0..=MAX_ACCEPTED_STORAGE_SLOTS_PER_RESP)
                .map(|i| StorageSlot {
                    hash: H256::from_low_u64_be(u64::try_from(i).unwrap_or(0)),
                    data: U256::from(1),
                })
                .collect(),
        ];
        let oversized_msg = RLPxMessage::StorageRanges(StorageRanges {
            id: 3,
            slots: oversized_slots,
            proof: Vec::new(),
        });
        assert!(matches!(
            estimate_snap_verify_permits(&oversized_msg),
            Err(VerifyFailure::TimeoutOrEmpty)
        ));

        // 4. Oversized outer storage lists (> 1,024) & storage proof elements (2,048 ok / 2,049
        //    rejected) & account proof elements (4,096 ok / 4,097 rejected) are enforced cleanly.
        let too_many_lists = RLPxMessage::StorageRanges(StorageRanges {
            id: 4,
            slots: vec![Vec::new(); MAX_ACCEPTED_STORAGE_LISTS_PER_RESP.saturating_add(1)],
            proof: Vec::new(),
        });
        assert!(matches!(
            estimate_snap_verify_permits(&too_many_lists),
            Err(VerifyFailure::TimeoutOrEmpty)
        ));
        let exact_storage_proof_elems = RLPxMessage::StorageRanges(StorageRanges {
            id: 50,
            slots: Vec::new(),
            proof: vec![Bytes::new(); MAX_ACCEPTED_STORAGE_PROOF_ELEMENTS],
        });
        assert!(estimate_snap_verify_permits(&exact_storage_proof_elems).is_ok());
        let too_many_storage_proof_elems = RLPxMessage::StorageRanges(StorageRanges {
            id: 5,
            slots: Vec::new(),
            proof: vec![Bytes::new(); MAX_ACCEPTED_STORAGE_PROOF_ELEMENTS.saturating_add(1)],
        });
        assert!(matches!(
            estimate_snap_verify_permits(&too_many_storage_proof_elems),
            Err(VerifyFailure::TimeoutOrEmpty)
        ));
        let exact_acct_proof_elems = RLPxMessage::AccountRange(AccountRange {
            id: 51,
            accounts: Vec::new(),
            proof: vec![Bytes::new(); MAX_ACCEPTED_PROOF_ELEMENTS],
        });
        assert!(estimate_snap_verify_permits(&exact_acct_proof_elems).is_ok());
        let too_many_acct_proof_elems = RLPxMessage::AccountRange(AccountRange {
            id: 52,
            accounts: Vec::new(),
            proof: vec![Bytes::new(); MAX_ACCEPTED_PROOF_ELEMENTS.saturating_add(1)],
        });
        assert!(matches!(
            estimate_snap_verify_permits(&too_many_acct_proof_elems),
            Err(VerifyFailure::TimeoutOrEmpty)
        ));

        // 5. Oversized storage proof (> 2 MiB) & oversized AccountRange proof (> 2 MiB) are rejected.
        let oversized_proof_msg = RLPxMessage::StorageRanges(StorageRanges {
            id: 6,
            slots: Vec::new(),
            proof: vec![Bytes::from(vec![
                0u8;
                MAX_ACCEPTED_STORAGE_PROOF_BYTES
                    .saturating_add(1)
            ])],
        });
        assert!(matches!(
            estimate_snap_verify_permits(&oversized_proof_msg),
            Err(VerifyFailure::TimeoutOrEmpty)
        ));
        let oversized_acct_proof = RLPxMessage::AccountRange(AccountRange {
            id: 7,
            accounts: Vec::new(),
            proof: vec![Bytes::from(vec![
                0u8;
                MAX_ACCEPTED_ACCOUNT_PROOF_BYTES
                    .saturating_add(1)
            ])],
        });
        assert!(matches!(
            estimate_snap_verify_permits(&oversized_acct_proof),
            Err(VerifyFailure::TimeoutOrEmpty)
        ));
        let empty_acct_ok = RLPxMessage::AccountRange(AccountRange {
            id: 8,
            accounts: Vec::new(),
            proof: Vec::new(),
        });
        assert_eq!(
            estimate_snap_verify_permits(&empty_acct_ok).expect("empty fits"),
            1
        );
        let _ = MAX_ACCEPTED_ACCOUNTS_PER_RESP;
    }

    #[test]
    fn healed_accounts_cursor_bound_skips_ahead_and_retires_cleared_flags() {
        let mut roots = AccountStorageRoots::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        roots.set_spill_dir(tmp.path().to_path_buf());

        // Shard 0 is exhausted (BEHIND); shards 1..16 start at 0x00..00 (AHEAD).
        let mut cursor_keys = [Some(H256::zero()); SHARD_COUNT];
        cursor_keys[0] = None;
        roots.initial_bulk_cursor = Some((cursor_keys, true));

        let mut b_behind = [0u8; 32];
        b_behind[0] = 0x05; // shard 0 (behind)
        let acct_behind = H256::from(b_behind);

        let mut b_ahead = [0u8; 32];
        b_ahead[0] = 0x25; // shard 2 (ahead)
        let acct_ahead = H256::from(b_ahead);

        let mut b_ahead_verified = [0u8; 32];
        b_ahead_verified[0] = 0x35; // shard 3 (ahead, but previously verified)
        let acct_ahead_verified = H256::from(b_ahead_verified);

        let root_a = keccak(b"root_a");
        let root_b = keccak(b"root_b");

        // Untouched ahead-of-cursor account is NOT inserted into `healed_accounts`.
        roots.mark_account_storage_changed(acct_ahead, root_a);
        assert!(!roots.healed_accounts.contains(&acct_ahead));

        // Behind-cursor account IS inserted into `healed_accounts`.
        roots.mark_account_storage_changed(acct_behind, root_a);
        assert!(roots.healed_accounts.contains(&acct_behind));

        // Previously verified ahead-of-cursor account IS inserted (and marked delta_heal_eligible).
        roots.record_verified_storage_root(acct_ahead_verified, root_a);
        roots.mark_account_storage_changed(acct_ahead_verified, root_b);
        assert!(roots.healed_accounts.contains(&acct_ahead_verified));
        assert!(roots.is_delta_heal_eligible(&acct_ahead_verified));
        assert!(roots.is_persisted_storage(&acct_ahead_verified));

        // P2-1: Confirmed deletion/emptying retires `FLAG_PERSISTED_STORAGE` so `account_flags`
        // does not retain dead deleted/emptied accounts.
        roots.remove_deleted_account_with_cleared(acct_ahead_verified, true);
        assert!(!roots.is_persisted_storage(&acct_ahead_verified));
        assert_eq!(roots.persisted_storage_count, 0);
        assert!(roots.account_flags.is_empty());

        // Confirmed empty ahead-of-cursor account skips `healed_accounts` and leaves flags clean.
        roots.record_verified_storage_root(acct_ahead, root_a);
        roots.mark_empty_storage_with_cleared(acct_ahead, true);
        assert!(!roots.is_persisted_storage(&acct_ahead));
        assert!(!roots.healed_accounts.contains(&acct_ahead));
        assert_eq!(roots.persisted_storage_count, 0);
        assert!(roots.account_flags.is_empty());
        roots.check_healthy().expect("healthy");
    }

    #[test]
    fn shared_storage_response_budget_persists_across_rounds_and_cycles() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sem_round1 = crate::sync::snap_storage_response_budget(tmp.path());
        let mut roots_round1 = AccountStorageRoots::default();
        roots_round1.set_storage_response_budget(Arc::clone(&sem_round1));

        // Simulate a late decoded response still sitting in a peer connection mailbox from round 1
        // holding one primary worker reservation (`STORAGE_WORKER_PRIMARY_PERMITS` = 4.75 MiB).
        let retained_mailbox_permit = Arc::clone(&roots_round1.storage_response_budget.0)
            .try_acquire_many_owned(STORAGE_WORKER_PRIMARY_PERMITS)
            .expect("acquire round 1 permit");
        let expected_remaining = STORAGE_RESPONSE_BUDGET_PERMITS
            - usize::try_from(STORAGE_WORKER_PRIMARY_PERMITS).unwrap_or(0);
        assert_eq!(
            roots_round1.storage_response_budget.0.available_permits(),
            expected_remaining
        );

        // Start a subsequent round / cycle retry on the same datadir while the round-1 mailbox
        // permit is STILL live: the new round MUST share the exact same semaphore and observe the
        // reduced budget (P1-3)!
        let sem_round2 = crate::sync::snap_storage_response_budget(tmp.path());
        let mut roots_round2 = AccountStorageRoots::default();
        roots_round2.set_storage_response_budget(sem_round2);
        assert_eq!(
            roots_round2.storage_response_budget.0.available_permits(),
            expected_remaining,
            "round 2 must share round 1's response budget while late mailbox frames remain live"
        );

        // Once the late mailbox frame is dropped, round 2 immediately recovers the permits.
        drop(retained_mailbox_permit);
        assert_eq!(
            roots_round2.storage_response_budget.0.available_permits(),
            STORAGE_RESPONSE_BUDGET_PERMITS
        );
    }

    #[tokio::test]
    async fn early_multi_interval_lifecycle_and_incomplete_cap_are_fail_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let staging =
            Arc::new(SnapFlatStaging::open_fresh(tmp.path().join("flat")).expect("open staging"));
        let writers = ParallelFlatStorageWriters::spawn(Arc::clone(&staging)).await;
        let store = ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory)
            .expect("in-memory store");
        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = crate::types::Node::new(
            std::net::Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        );
        let peer_table = crate::peer_table::PeerTableServer::spawn(
            node.node_id(),
            crate::peer_table::TARGET_PEERS,
            store.clone(),
        );
        let blockchain = Arc::new(ethrex_blockchain::Blockchain::default_with_store(
            store.clone(),
        ));
        let ctx = crate::network::P2PContext::new(
            node.clone(),
            crate::types::NetworkConfig::from_node(&node),
            tokio_util::task::TaskTracker::new(),
            signer,
            peer_table.clone(),
            store,
            blockchain,
            "ethrex/early-multi-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = crate::rlpx::initiator::RLPxInitiator::spawn(ctx);
        let peers = PeerHandler::new(peer_table, initiator);
        let peer_id = H256::from_low_u64_be(99);
        let acct_a = H256::from_low_u64_be(1);
        let acct_b = H256::from_low_u64_be(2);
        let acct_c = H256::from_low_u64_be(3);
        let root_a = H256::from_low_u64_be(0xaa);
        let root_b = H256::from_low_u64_be(0xbb);
        let root_c = H256::from_low_u64_be(0xcc);

        let mut result = EarlyStorageResult::default();
        let mut latest_desired: HashMap<H256, (u64, H256)> = HashMap::new();
        let mut pending: VecDeque<(H256, H256)> = VecDeque::new();
        let mut queued_accounts: HashSet<H256> = HashSet::new();
        let mut inflight_account_counts: HashMap<H256, usize> = HashMap::new();
        let mut next_multi_id = 1u64;
        let mut multi_contracts: HashMap<u64, EarlyMultiContract> = HashMap::new();
        let mut multi_owners: HashSet<H256> = HashSet::new();
        let mut interval_queue: VecDeque<EarlyIntervalTask> = VecDeque::new();

        // 1. Admit partial contract `acct_a` with max_incomplete_accounts = 1 and 2 chunks.
        let prefix: Arc<[(H256, U256)]> =
            Arc::from(vec![(H256::from_low_u64_be(1), U256::from(7))]);
        apply_early_worker_result(
            &peers,
            &writers,
            &mut result,
            &mut latest_desired,
            peer_id,
            0,
            0,
            false,
            Ok(EarlyBatchPayload {
                completed: Vec::new(),
                partial: Some(EarlyPartialContract {
                    owners: vec![acct_a],
                    root: root_a,
                    prefix_slots: Arc::clone(&prefix),
                    last_hash: H256::from_low_u64_be(1),
                }),
                unserved_tail: Vec::new(),
            }),
            WorkerOutcome::Verified {
                verified_bytes: 128,
                rtt: Duration::from_millis(5),
            },
            5,
            1,
            &mut pending,
            &mut queued_accounts,
            &mut inflight_account_counts,
            &mut next_multi_id,
            &mut multi_contracts,
            &mut multi_owners,
            &mut interval_queue,
            1024,
            4,
            4,
            2,
            1, // max_incomplete_accounts = 1
        )
        .await
        .expect("admit acct_a");
        assert!(result.incomplete_accounts.contains(&acct_a));
        assert_eq!(multi_contracts.len(), 1);
        assert_eq!(interval_queue.len(), 2);

        // 2. While `incomplete_accounts` is at cap (1), a second partial contract `acct_b` MUST
        //    NOT be admitted or write partial slots!
        apply_early_worker_result(
            &peers,
            &writers,
            &mut result,
            &mut latest_desired,
            peer_id,
            0,
            0,
            false,
            Ok(EarlyBatchPayload {
                completed: Vec::new(),
                partial: Some(EarlyPartialContract {
                    owners: vec![acct_b],
                    root: root_b,
                    prefix_slots: Arc::clone(&prefix),
                    last_hash: H256::from_low_u64_be(1),
                }),
                unserved_tail: Vec::new(),
            }),
            WorkerOutcome::Verified {
                verified_bytes: 128,
                rtt: Duration::from_millis(5),
            },
            5,
            1,
            &mut pending,
            &mut queued_accounts,
            &mut inflight_account_counts,
            &mut next_multi_id,
            &mut multi_contracts,
            &mut multi_owners,
            &mut interval_queue,
            1024,
            4,
            4,
            2,
            1,
        )
        .await
        .expect("cap refuses acct_b");
        assert!(!result.incomplete_accounts.contains(&acct_b));
        assert_eq!(result.incomplete_accounts.len(), 1);
        assert_eq!(multi_contracts.len(), 1);

        // 3. Complete both intervals of `acct_a`: it moves to `verified_roots` and clears its
        //    incomplete marker, freeing capacity for `acct_c`.
        let cid_a = *multi_contracts.keys().next().expect("cid_a");
        while let Some(task) = interval_queue.pop_front() {
            if let Some(c) = multi_contracts.get_mut(&task.contract_id) {
                c.active_tasks = c.active_tasks.saturating_add(1);
            }
            apply_early_interval_result(
                &peers,
                &writers,
                &mut result,
                task.contract_id,
                peer_id,
                0,
                0,
                false,
                task.start_hash,
                task.end_hash,
                0,
                EarlyIntervalOutcome::EmptyVerified,
                WorkerOutcome::Verified {
                    verified_bytes: 64,
                    rtt: Duration::from_millis(5),
                },
                5,
                1,
                &mut multi_contracts,
                &mut multi_owners,
                &mut interval_queue,
                &mut inflight_account_counts,
                &queued_accounts,
                &mut latest_desired,
                3,
            )
            .await
            .expect("complete interval");
        }
        assert!(!multi_contracts.contains_key(&cid_a));
        assert!(result.incomplete_accounts.is_empty());
        assert_eq!(
            result.verified_roots.try_get(&acct_a).unwrap(),
            Some(root_a)
        );

        // 4. Admit `acct_c` and abort it via retry exhaustion: its marker MUST stay in
        //    `incomplete_accounts` while active contract tracking is cleaned up.
        apply_early_worker_result(
            &peers,
            &writers,
            &mut result,
            &mut latest_desired,
            peer_id,
            0,
            0,
            false,
            Ok(EarlyBatchPayload {
                completed: Vec::new(),
                partial: Some(EarlyPartialContract {
                    owners: vec![acct_c],
                    root: root_c,
                    prefix_slots: prefix,
                    last_hash: H256::from_low_u64_be(1),
                }),
                unserved_tail: Vec::new(),
            }),
            WorkerOutcome::Verified {
                verified_bytes: 128,
                rtt: Duration::from_millis(5),
            },
            5,
            1,
            &mut pending,
            &mut queued_accounts,
            &mut inflight_account_counts,
            &mut next_multi_id,
            &mut multi_contracts,
            &mut multi_owners,
            &mut interval_queue,
            1024,
            4,
            4,
            1,
            1,
        )
        .await
        .expect("admit acct_c");
        let task_c = interval_queue.pop_front().expect("task_c");
        multi_contracts
            .get_mut(&task_c.contract_id)
            .unwrap()
            .active_tasks = 1;
        apply_early_interval_result(
            &peers,
            &writers,
            &mut result,
            task_c.contract_id,
            peer_id,
            0,
            0,
            false,
            task_c.start_hash,
            task_c.end_hash,
            2, // next_retries == 3 == max_retries -> abort
            EarlyIntervalOutcome::Failed,
            WorkerOutcome::TimeoutOrEmpty {
                rtt: Duration::from_millis(5),
            },
            5,
            0,
            &mut multi_contracts,
            &mut multi_owners,
            &mut interval_queue,
            &mut inflight_account_counts,
            &queued_accounts,
            &mut latest_desired,
            3,
        )
        .await
        .expect("abort acct_c");
        assert!(multi_contracts.is_empty());
        assert!(multi_owners.is_empty());
        assert!(result.incomplete_accounts.contains(&acct_c));
        assert_eq!(result.verified_roots.try_get(&acct_c).unwrap(), None);
        writers.finish().await.expect("finish writers");
    }

    fn contract_account(storage_root: H256) -> AccountState {
        AccountState {
            storage_root,
            ..Default::default()
        }
    }

    fn write_accounts(staging: &SnapFlatStaging, accounts: Vec<(H256, AccountState)>) {
        let shards = crate::sync::flat_staging::partition_accounts_by_shard(accounts);
        for (shard, entries) in shards.into_iter().enumerate() {
            staging
                .write_account_batch(shard, entries)
                .expect("write accounts");
        }
    }

    fn key(first: u8, last: u8) -> H256 {
        let mut hash = H256::zero();
        hash.0[0] = first;
        hash.0[31] = last;
        hash
    }

    #[tokio::test]
    async fn state_heal_overlap_queues_only_untouched_contracts_ahead_of_the_cursor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging =
            Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("staging"));
        let root = H256::repeat_byte(0x77);
        let mut accounts: Vec<_> = (1u8..=9)
            .map(|i| (key(0x00, i), contract_account(root)))
            .collect();
        accounts.push((key(0x01, 0), AccountState::default()));
        accounts.push((key(0x15, 0), contract_account(root)));
        accounts.push((key(0xff, 0), contract_account(root)));
        write_accounts(&staging, accounts);

        let mut cursor = StagingPendingStorageCursor::new();
        cursor.shard_next_keys[0] = Some(key(0x00, 3));
        let mut roots = AccountStorageRoots::default();
        roots.set_spill_dir(staging.verified_roots_spill_dir());
        roots.verified_storage_roots.set_test_spill_limits(1, 1);
        // Even a root that is outdated by now means there are slots on disk.
        roots
            .verified_storage_roots
            .insert_no_prev(key(0x00, 4), H256::repeat_byte(0x01));
        roots.healed_accounts.insert(key(0x00, 5));
        roots.incomplete_bulk_accounts.insert(key(0x00, 6));
        roots.mark_persisted_storage(key(0x00, 7));
        roots
            .accounts_with_storage_root
            .insert(key(0x00, 8), (Some(root), Vec::new()));

        let expected = [key(0x00, 3), key(0x00, 9), key(0x15, 0), key(0xff, 0)];
        for scan_chunk in [1, 2, 100] {
            let queued =
                collect_untouched_contracts(&staging, &cursor, &mut roots, 100, scan_chunk)
                    .await
                    .expect("collect");
            let mut keys: Vec<H256> = queued.iter().map(|&(acct, _)| acct).collect();
            keys.sort_unstable();
            assert_eq!(keys, expected, "scan chunk {scan_chunk}");
        }
        let limited = collect_untouched_contracts(&staging, &cursor, &mut roots, 2, 100)
            .await
            .expect("collect");
        assert_eq!(limited.len(), 2);

        roots.persisted_storage_overflowed = true;
        let unknown = collect_untouched_contracts(&staging, &cursor, &mut roots, 100, 100)
            .await
            .expect("collect");
        assert!(
            unknown.is_empty(),
            "spilled provenance must disable overlap"
        );
    }

    #[tokio::test]
    async fn state_heal_overlap_discards_contracts_whose_account_changed() {
        use ethrex_common::constants::EMPTY_TRIE_HASH;

        let dir = tempfile::tempdir().expect("tempdir");
        let staging =
            Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("staging"));
        let old_root = H256::repeat_byte(0x01);
        let new_root = H256::repeat_byte(0x02);
        let (kept, changed, emptied, deleted, partial) = (
            key(0x20, 1),
            key(0x20, 2),
            key(0x20, 3),
            key(0x20, 4),
            key(0x9a, 1),
        );
        write_accounts(
            &staging,
            vec![
                (kept, contract_account(old_root)),
                (changed, contract_account(new_root)),
                (emptied, AccountState::default()),
                (partial, contract_account(old_root)),
            ],
        );
        let mut result = EarlyStorageResult::default();
        result
            .verified_roots
            .set_spill_dir(staging.verified_roots_spill_dir());
        result.verified_roots.set_test_spill_limits(2, 2);
        for acct in [kept, changed, emptied, deleted, partial] {
            staging
                .write_storage_batch(
                    shard_for_account(acct),
                    vec![(acct, H256::repeat_byte(0x33), U256::one())],
                )
                .expect("write slot");
            if acct != partial {
                result.verified_roots.insert_no_prev(acct, old_root);
            }
        }
        result.incomplete_accounts.insert(partial);

        let mut roots = AccountStorageRoots::default();
        roots.set_spill_dir(staging.verified_roots_spill_dir());
        roots.verified_storage_roots.set_test_spill_limits(1, 1);
        let prior = key(0x20, 0);
        roots.verified_storage_roots.insert_no_prev(prior, old_root);
        assert!(result.verified_roots.has_spilled_shards());
        let cleared = merge_overlapped_storage(&staging, &mut roots, result)
            .await
            .expect("merge");
        assert_eq!(cleared, 4);
        assert_eq!(roots.verified_storage_roots.get(&prior), Some(old_root));
        assert_eq!(roots.verified_storage_roots.get(&kept), Some(old_root));
        for acct in [changed, emptied, deleted, partial] {
            assert_eq!(roots.verified_storage_roots.get(&acct), None);
            let (on_disk, _) = staging
                .build_storage_hash_index(acct, 2)
                .expect("storage root");
            assert_eq!(on_disk, *EMPTY_TRIE_HASH, "slots of {acct:?} must be gone");
        }
        let (on_disk, _) = staging
            .build_storage_hash_index(kept, 2)
            .expect("storage root");
        assert_ne!(on_disk, *EMPTY_TRIE_HASH);
    }

    #[test]
    fn cursor_progress_tracks_key_space() {
        let mut cursor = StagingPendingStorageCursor::new();
        assert_eq!(cursor.progress(), 0.0);
        let mut half = H256::zero();
        half.0[0] = 0x38;
        cursor.shard_next_keys[0] = None;
        cursor.shard_next_keys[3] = Some(half);
        assert!((cursor.progress() - 1.5 / 16.0).abs() < 1e-9);
        cursor.shard_next_keys = [None; SHARD_COUNT];
        assert_eq!(cursor.progress(), 1.0);
    }

    #[test]
    fn byte_shard_set_tracks_every_byte_independently() {
        let mut set = ByteShardSet::default();
        for b in [0u8, 63, 64, 127, 128, 200, 255] {
            assert!(!set.contains(b));
            set.insert(b);
            assert!(set.contains(b));
        }
        assert_eq!((0..=u8::MAX).filter(|&b| set.contains(b)).count(), 7);
    }

    #[tokio::test]
    async fn staging_cursor_interleaves_wave_shards_and_completes_all_16_shards() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap());
        let mut expected = HashSet::new();
        for shard in 0..SHARD_COUNT {
            let mut batch = Vec::new();
            for i in 1u8..=4 {
                let mut key_bytes = [0u8; 32];
                key_bytes[0] = (u8::try_from(shard).unwrap() << 4) | i;
                let acct = H256::from(key_bytes);
                let root = keccak(key_bytes);
                expected.insert((acct, root));
                batch.push((
                    acct,
                    AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: root,
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    },
                ));
            }
            staging.write_account_batch(shard, batch).unwrap();
        }
        let mut cursor = StagingPendingStorageCursor::new();
        let mut roots = AccountStorageRoots::default();
        roots.set_spill_dir(staging.verified_roots_spill_dir());
        let active = FxHashSet::default();

        // First batch of 16 must draw strictly from Wave 0 (shards 0..4), 4 contracts per shard!
        let (batch1, reused1) = cursor
            .next_pending_batch(&staging, None, &mut roots, &active, u64::MAX, 16)
            .await
            .unwrap();
        assert_eq!(reused1, 0);
        assert_eq!(batch1.len(), 16);
        let shards_in_batch1: HashSet<usize> =
            batch1.iter().map(|(a, _)| shard_for_account(*a)).collect();
        assert_eq!(
            shards_in_batch1,
            (0..CURSOR_SHARD_WAVE_WIDTH).collect::<HashSet<_>>()
        );

        // Shards of Wave 0 have no accounts past byte `0x?4`, but the cursor cannot know that until
        // it reads past them: bytes before its position are complete, its own byte is not.
        for shard in 0..CURSOR_SHARD_WAVE_WIDTH {
            let base = u8::try_from(shard).unwrap() << 4;
            let next = cursor.position()[shard];
            for b in base..=base + 15 {
                let expected = next.is_none_or(|n| b < n.0[0]);
                assert_eq!(cursor.has_passed_byte_shard(b), expected, "{b:#04x}");
            }
            assert!(cursor.has_passed_byte_shard(base + 3));
        }
        assert!(!cursor.has_passed_byte_shard(0xf0));

        // Drain the rest across both waves and confirm exact 64/64 coverage with zero duplicates.
        let mut seen: HashSet<(H256, H256)> = batch1.into_iter().collect();
        while !cursor.is_exhausted() {
            let (batch, _) = cursor
                .next_pending_batch(&staging, None, &mut roots, &active, u64::MAX, 24)
                .await
                .unwrap();
            for item in batch {
                assert!(seen.insert(item), "duplicate contract yielded by cursor");
            }
        }
        assert_eq!(seen, expected);
    }

    fn failed_writers() -> Vec<JoinHandle<Result<(), SyncError>>> {
        vec![
            tokio::spawn(async { panic!("a writer panics") }),
            tokio::spawn(async { Err(SyncError::FileSystem("full disk".into())) }),
        ]
    }

    /// Whether the download went on or was cancelled, the full disk must not hide behind an error
    /// that asks for another attempt.
    #[tokio::test]
    async fn the_worst_failure_of_the_writers_is_reported() {
        for cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("s")).unwrap());
            let mut writers = ParallelFlatStorageWriters::spawn(staging).await;
            writers.handles.extend(failed_writers());
            let result = if cancel {
                writers.cancel_and_drain().await
            } else {
                writers.finish().await.map(|_| ())
            };
            assert!(
                matches!(result, Err(SyncError::FileSystem(_))),
                "{result:?}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("s")).unwrap());
        let mut writers = ParallelFlatAccountWriters::spawn(staging).await;
        writers.handles.extend(failed_writers());
        let result = writers.finish().await;
        assert!(
            matches!(result, Err(SyncError::FileSystem(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_cancelled_storage_overlap_reports_that_writing_failed() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = crate::sync::snap_cycle_barrier(dir.path());
        let guard = Arc::new(barrier.read_owned().await);
        let overlap = |result: Result<EarlyStorageResult, SyncError>| StateHealStorageOverlap {
            pipeline: EarlyFlatStoragePipeline {
                tx: None,
                pivot_tx: watch::channel((0, BlockHeader::default())).0,
                pivot_epoch: Default::default(),
                cancelled: Default::default(),
                handle: Some(tokio::spawn(async { result })),
            },
            queued: 0,
            guard: guard.clone(),
        };
        let full_disk = SyncError::FileSystem("full disk".into());
        let reported = overlap(Err(full_disk))
            .cancel(SyncError::NoBlockHeaders)
            .await;
        assert!(matches!(reported, SyncError::FileSystem(_)), "{reported}");
        let stopped = overlap(Ok(EarlyStorageResult::default()));
        let reported = stopped.cancel(SyncError::NoBlockHeaders).await;
        assert!(matches!(reported, SyncError::NoBlockHeaders), "{reported}");
    }

    #[test]
    fn busy_byte_shard_holds_back_its_siblings_unless_builders_can_run_beside_writers() {
        let mut busy = ByteShardSet::default();
        busy.insert(0x0e);
        let keep = |top_shard: usize, beside_writers| {
            let base = u8::try_from(top_shard << 4).unwrap();
            let mut byte_shards = vec![base | 0x01, base | 0x0e];
            keep_idle_byte_shards(&mut byte_shards, top_shard, &busy, beside_writers);
            byte_shards
        };
        assert_eq!(keep(0, true), [0x01]);
        assert!(keep(0, false).is_empty(), "the 0x0e writer shares the lock");
        assert_eq!(keep(1, false), [0x11, 0x1e]);

        let healed = HashSet::from([H256::repeat_byte(0x0e)]);
        let beside_writers = idle_beside_healing(&healed, true);
        assert_eq!(beside_writers.len(), 255);
        assert!(!beside_writers.contains(&0x0e));
        let compacting: Vec<u8> = (0x10..=0xff).collect();
        assert_eq!(idle_beside_healing(&healed, false), compacting);
    }

    #[test]
    fn pending_history_bridge_installs_contiguity_metadata_and_signals_closed() {
        let store = ethrex_storage::Store::new(
            "pending_history_bridge_test",
            ethrex_storage::EngineType::InMemory,
        )
        .unwrap();
        // Ready path: populates block_hashes + contiguity metadata.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut opt_rx = Some(rx);
        let mut state = crate::sync::snap_sync::SnapBlockSyncState::new(store.clone());
        assert!(PendingHistoryBridge::new(&mut opt_rx, &mut state).poll_nonblocking());
        assert!(state.block_hashes.is_empty());

        let h0 = H256::from_low_u64_be(0);
        let h1 = H256::from_low_u64_be(1);
        tx.send(crate::sync::snap_sync::AnchoredHistoryResult {
            block_hashes: vec![h1],
            verified_base_parent: Some((0, h0)),
            verified_tip: Some((1, h1)),
            verified_canonical_anchor: Some((0, h0)),
            verified_contiguous: true,
        })
        .unwrap();
        assert!(PendingHistoryBridge::new(&mut opt_rx, &mut state).poll_nonblocking());
        assert_eq!(state.block_hashes, vec![h1]);
        assert_eq!(
            state.contiguity_metadata(),
            (Some((0, h0)), Some((1, h1)), Some((0, h0)), true)
        );
        assert!(PendingHistoryBridge::new(&mut opt_rx, &mut state).poll_nonblocking());
        assert!(opt_rx.is_none());

        // Failure path: closed sender returns `false`.
        let (tx2, rx2) =
            tokio::sync::oneshot::channel::<crate::sync::snap_sync::AnchoredHistoryResult>();
        drop(tx2);
        let mut opt_rx2 = Some(rx2);
        let mut state2 = crate::sync::snap_sync::SnapBlockSyncState::new(store);
        assert!(!PendingHistoryBridge::new(&mut opt_rx2, &mut state2).poll_nonblocking());
        assert!(opt_rx2.is_none());
        assert!(state2.block_hashes.is_empty());
    }

    #[test]
    fn pending_history_bridge_reports_one_shot_just_completed_and_proactive_flag() {
        let store = ethrex_storage::Store::new(
            "pending_history_bridge_status_test",
            ethrex_storage::EngineType::InMemory,
        )
        .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut opt_rx = Some(rx);
        let mut state = crate::sync::snap_sync::SnapBlockSyncState::new(store);

        let mut bridge = PendingHistoryBridge::new(&mut opt_rx, &mut state)
            .with_break_on_ready_if_proactive(true);
        assert!(bridge.break_on_ready_if_proactive());
        assert_eq!(bridge.poll_status(), PendingHistoryPoll::Pending);

        let h0 = H256::from_low_u64_be(0);
        let h1 = H256::from_low_u64_be(1);
        tx.send(crate::sync::snap_sync::AnchoredHistoryResult {
            block_hashes: vec![h1],
            verified_base_parent: Some((0, h0)),
            verified_tip: Some((1, h1)),
            verified_canonical_anchor: Some((0, h0)),
            verified_contiguous: true,
        })
        .unwrap();
        assert_eq!(bridge.poll_status(), PendingHistoryPoll::JustCompleted);
        // Subsequent polls report AlreadyReady so proactive break triggers at most once.
        assert_eq!(bridge.poll_status(), PendingHistoryPoll::AlreadyReady);
    }
}
