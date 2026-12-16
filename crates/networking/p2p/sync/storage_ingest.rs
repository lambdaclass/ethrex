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
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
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
    MAX_ADAPTIVE_STORAGE_BATCH, PeerRequestTuning, SnapInFlightGuard,
};
use crate::snap::telemetry::SNAP_TELEMETRY;
use crate::snap::{SnapError, encodable_to_proof};
use crate::sync::flat_staging::{
    AccountShardReaderCache, SHARD_COUNT, SnapFlatStaging, shard_for_account,
};
use crate::sync::{AccountStorageRoots, SyncError, block_is_stale, snap_cycle_barrier};
use crate::utils::current_unix_time;

/// Bounded per-shard channel depth (16 shards × 64 = 1,024 queued batches max).
pub const WRITER_SHARD_QUEUE_DEPTH: usize = 64;

/// Number of flat account entries buffered per shard before flushing a sorted segment (~18 MiB).
const ACCOUNT_SHARD_FLUSH_ENTRIES: usize = 131_072;

/// Number of flat storage slots buffered per shard before flushing a sorted segment (`3.0 MiB`
/// exact capacity via `reserve_exact` + chunked ingestion — never doubles; `16 * 3 = 48 MiB`).
const STORAGE_SHARD_FLUSH_SLOTS: usize = 32_768;

/// Maximum queued replacement-account tombstones per shard before triggering a flush
/// (`16 * (65,536 + 8,192) * 33 B <= 38 MiB` worst-case HashSet tables across all 16 shards,
/// freed via `HashSet::new()` / `std::mem::take` on every flush).
const MAX_STORAGE_SHARD_PENDING_REPLACES: usize = 4_096;

/// Aggregate RAM ceiling (in KiB) for unique queued `Arc<[(H256, U256)]>` payloads across all 16
/// shard writer channels (`32 MiB`). Charged once per shared-root `Arc` (preserving deduplication).
const MAX_STORAGE_WRITER_QUEUE_PAYLOAD_KIB: usize = 32 * 1024;

/// Aggregate RAM ceiling (in KiB) across all concurrent in-flight storage shard flush vectors,
/// `sort_by` stable-sort scratch (`2x` vector capacity), 256 KiB write buffers, and replacement
/// scratch (`48 MiB`, including shutdown tail flushes).
/// Combined worst-case transient RAM across `ParallelFlatStorageWriters` + 4 concurrent replace
/// overlays (excluding persistent per-shard sparse indexes owned by `SnapFlatStaging`):
/// `32 MiB` queued `Arc`s + `48 MiB` active `buf`s + `~54 MiB` active HashSets (incl. transient
/// resize) + `48 MiB` in-flight flushes/sorts + `~19 MiB` replacement overlays/flush snapshots
/// = `~201 MiB < 256 MiB`.
const MAX_STORAGE_WRITER_INFLIGHT_FLUSH_KIB: usize = 48 * 1024;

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
    /// Fresh empty staging where every account starts with zero staged storage.
    All,
    /// Fresh staging where every account except those in the given set starts empty.
    AllExcept(&'a HashSet<H256>),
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
            Self::AllExcept(touched) => !touched.contains(&account),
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
}

// =============================================================================
// PARALLEL 16-SHARD FLAT ACCOUNT WRITERS (ETHREXDB PATH)
// =============================================================================

type AccountShardSender = mpsc::Sender<Vec<(H256, AccountState)>>;

/// 16 parallel account shard writers feeding [`SnapFlatStaging`] directly during
/// account-range download (zero RocksDB SSTs or temporary account DBs).
pub struct ParallelFlatAccountWriters {
    senders: [Option<AccountShardSender>; SHARD_COUNT],
    handles: Vec<JoinHandle<Result<(), SyncError>>>,
    cancelled: Arc<AtomicBool>,
    disk_write_us: Arc<AtomicU64>,
    queue_depth: Arc<AtomicUsize>,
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
        let cancelled = Arc::new(AtomicBool::new(false));
        let disk_write_us = Arc::new(AtomicU64::new(0));
        let queue_depth = Arc::new(AtomicUsize::new(0));
        let mut senders: [Option<AccountShardSender>; SHARD_COUNT] = Default::default();
        let mut handles = Vec::with_capacity(SHARD_COUNT);

        for (shard, slot) in senders.iter_mut().enumerate() {
            let cycle_guard = barrier.clone().read_owned().await;
            let (tx, mut rx) = mpsc::channel::<Vec<(H256, AccountState)>>(WRITER_SHARD_QUEUE_DEPTH);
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
                while let Some(batch) = rx.recv().await {
                    qdepth.fetch_sub(1, Ordering::Relaxed);
                    if cancelled.load(Ordering::Acquire) {
                        buf.clear();
                        break;
                    }
                    buf.extend(batch);
                    if buf.len() >= ACCOUNT_SHARD_FLUSH_ENTRIES {
                        if let Some(handle) = prev_flush.take() {
                            handle.await??;
                        }
                        let to_flush = std::mem::replace(
                            &mut buf,
                            Vec::with_capacity(ACCOUNT_SHARD_FLUSH_ENTRIES),
                        );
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
        for (shard, batch) in buckets.into_iter().enumerate() {
            if batch.is_empty() {
                continue;
            }
            if let Some(Some(tx)) = self.senders.get(shard) {
                self.queue_depth.fetch_add(1, Ordering::Relaxed);
                tx.send(batch)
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
        let mut first_err: Option<SyncError> = None;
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
                        first_err = Some(SyncError::JoinHandle(join_err));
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
// PARALLEL 16-SHARD FLAT STORAGE WRITERS (ETHREXDB PATH)
// =============================================================================

struct FlatStorageWriteMsg {
    account: H256,
    slots: Arc<[(H256, U256)]>,
    /// Shared byte-budget permit charged once per unique `Arc<[(H256, U256)]>` payload in
    /// `push_shared_with_replace` and released when the last owner's shard worker finishes
    /// ingesting `slots` (bounds aggregate queued payload RAM across all 16 channels to <= 64 MiB).
    _payload_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    /// When true, clear any previously staged slots for `account` before writing this complete
    /// storage range so stale slots from a prior pivot/crash can never survive (P1-2).
    replace_account: bool,
}

/// 16 parallel account-hash-partitioned storage writers for [`SnapFlatStaging`].
///
/// Every batch for a given `account_hash` routes to the exact same shard writer
/// (`shard_for_account(account_hash)`) in strict FIFO order, preserving per-account
/// write ordering while eliminating the single capacity-1 writer bottleneck.
pub struct ParallelFlatStorageWriters {
    senders: [Option<mpsc::Sender<FlatStorageWriteMsg>>; SHARD_COUNT],
    handles: Vec<JoinHandle<Result<(), SyncError>>>,
    queue_mem_sem: Arc<tokio::sync::Semaphore>,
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
    pub async fn spawn(staging: Arc<SnapFlatStaging>) -> Self {
        let barrier = snap_cycle_barrier(staging.root_dir().parent().unwrap_or(staging.root_dir()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let queue_depth = Arc::new(AtomicUsize::new(0));
        let disk_write_us = Arc::new(AtomicU64::new(0));
        let slots_written = Arc::new(AtomicU64::new(0));
        let mut senders: [Option<mpsc::Sender<FlatStorageWriteMsg>>; SHARD_COUNT] =
            Default::default();
        let mut handles = Vec::with_capacity(SHARD_COUNT);
        // Bound concurrent replacement scans across all 16 shard writers to at most 4
        // (<= 4 * 64 = 256 open segment FDs) so `ulimit -n 1024` can never hit EMFILE.
        let replace_scan_sem = Arc::new(tokio::sync::Semaphore::new(4));
        // Shared byte-budget semaphores (1 KiB permits):
        // - `queue_mem_sem`: <= 64 MiB unique queued `Arc<[(H256, U256)]>` payloads across 16 channels
        // - `flush_mem_sem`: <= 64 MiB concurrent in-flight flush vectors + write buffers + replaces
        let queue_mem_sem = Arc::new(tokio::sync::Semaphore::new(
            MAX_STORAGE_WRITER_QUEUE_PAYLOAD_KIB,
        ));
        let flush_mem_sem = Arc::new(tokio::sync::Semaphore::new(
            MAX_STORAGE_WRITER_INFLIGHT_FLUSH_KIB,
        ));

        for (shard, slot) in senders.iter_mut().enumerate() {
            let cycle_guard = barrier.clone().read_owned().await;
            let (tx, mut rx) = mpsc::channel::<FlatStorageWriteMsg>(WRITER_SHARD_QUEUE_DEPTH);
            *slot = Some(tx);
            let staging = staging.clone();
            let cancelled = cancelled.clone();
            let qdepth = queue_depth.clone();
            let dus = disk_write_us.clone();
            let sw = slots_written.clone();
            let replace_sem = replace_scan_sem.clone();
            let mem_sem = flush_mem_sem.clone();

            handles.push(tokio::spawn(async move {
                let _cycle_guard = cycle_guard;
                let mut buf: Vec<(H256, H256, U256)> = Vec::new();
                let mut buf_accounts: HashSet<H256> = HashSet::new();
                let mut pending_replaces: HashSet<H256> = HashSet::new();
                let mut prev_flush: Option<JoinHandle<Result<u64, SyncError>>> = None;
                let mut marked_insert_start = false;
                while let Some(msg) = rx.recv().await {
                    qdepth.fetch_sub(1, Ordering::Relaxed);
                    if cancelled.load(Ordering::Acquire) {
                        buf.clear();
                        buf_accounts.clear();
                        pending_replaces.clear();
                        break;
                    }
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
                    // (`3.0 MiB` exact capacity, zero Vec doubling beyond 3 MiB).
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
                            buf_accounts.insert(msg.account);
                            let end = offset.saturating_add(take);
                            if let Some(slice) = msg.slots.get(offset..end) {
                                for &(slot_hash, val) in slice {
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
                            // Free HashSet backing tables on flush so idle/post-burst shards do
                            // not retain peak allocation across all 16 shards.
                            buf_accounts.clear();
                            buf_accounts.shrink_to_fit();
                            let replaces: Vec<H256> =
                                std::mem::take(&mut pending_replaces).into_iter().collect();
                            let flushed_count = u64::try_from(to_flush.len()).unwrap_or(u64::MAX);
                            // Charge 2x slot vec capacity (vec + `sort_by` stable-sort scratch) +
                            // 256 KiB BufWriter + replacement scratch.
                            let flush_kib = u32::try_from(
                                to_flush
                                    .capacity()
                                    .saturating_mul(std::mem::size_of::<(H256, H256, U256)>())
                                    .saturating_mul(2)
                                    .saturating_add(replaces.len().saturating_mul(64))
                                    .saturating_add(256 * 1024)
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
                                    let _mem_permit = mem_permit;
                                    let t0 = Instant::now();
                                    if !replaces.is_empty() {
                                        st.clear_accounts_storage_for_replacement_batch(
                                            shard, &replaces,
                                        )?;
                                        drop(replace_permit);
                                    }
                                    if !to_flush.is_empty() {
                                        st.write_storage_batch(shard, to_flush)?;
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
                    let replaces: Vec<H256> =
                        std::mem::take(&mut pending_replaces).into_iter().collect();
                    let flush_kib = u32::try_from(
                        buf.capacity()
                            .saturating_mul(std::mem::size_of::<(H256, H256, U256)>())
                            .saturating_mul(2)
                            .saturating_add(replaces.len().saturating_mul(64))
                            .saturating_add(256 * 1024)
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
                        let _mem_permit = mem_permit;
                        let t0 = Instant::now();
                        if !replaces.is_empty() {
                            st.clear_accounts_storage_for_replacement_batch(shard, &replaces)?;
                            drop(replace_permit);
                        }
                        if !buf.is_empty() {
                            st.write_storage_batch(shard, buf)?;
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
            cancelled,
            queue_depth,
            disk_write_us,
            slots_written,
        }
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
        if slots.is_empty() && !replace_account {
            return Ok(());
        }
        let Some((&last, others)) = accounts.split_last() else {
            return Err(SnapError::NoAccountHashes);
        };
        // Charge the shared `Arc<[(H256, U256)]>` allocation ONCE across all shared owners,
        // bounding aggregate queued payload RAM across all 16 channels to `<= 64 MiB`.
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
        for &account in others {
            self.send_one(
                account,
                Arc::clone(&slots),
                Arc::clone(&payload_permit),
                replace_account,
            )
            .await?;
        }
        self.send_one(last, slots, payload_permit, replace_account)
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
        tx.send(FlatStorageWriteMsg {
            account,
            slots,
            _payload_permit: payload_permit,
            replace_account,
        })
        .await
        .map_err(|_| SnapError::InternalError("flat storage shard writer stopped".into()))
    }

    pub fn queue_depth(&self) -> usize {
        self.queue_depth.load(Ordering::Relaxed)
    }

    /// Close all 16 shard channels and await full completion. Returns `(disk_write_ms, slots_written)`.
    pub async fn finish(mut self) -> Result<(u64, u64), SyncError> {
        for slot in &mut self.senders {
            let _ = slot.take();
        }
        let mut first_err: Option<SyncError> = None;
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
                        first_err = Some(SyncError::JoinHandle(join_err));
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok((
            self.disk_write_us.load(Ordering::Relaxed) / 1_000,
            self.slots_written.load(Ordering::Relaxed),
        ))
    }

    /// Cancel all 16 shard writers immediately (skipping buffered tail flushes) and await every
    /// spawned writer task so all `Arc<SnapFlatStaging>` clones are deterministically released.
    pub async fn cancel_and_drain(mut self) {
        self.cancelled.store(true, Ordering::Release);
        for slot in &mut self.senders {
            let _ = slot.take();
        }
        for handle in std::mem::take(&mut self.handles) {
            let _ = handle.await;
        }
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

#[derive(Debug)]
struct FlatStorageTask {
    start_index: usize,
    end_index: usize,
    start_hash: H256,
    end_hash: Option<H256>,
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
    start_index: usize,
    outcome: FlatStorageOutcome,
    worker_outcome: WorkerOutcome,
    peer_id: H256,
    remaining_start: usize,
    remaining_end: usize,
    remaining_hash_range: (H256, Option<H256>),
    task_start_hash: H256,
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

fn interval_owner(roots: &AccountStorageRoots, accounts: &[H256]) -> Option<H256> {
    accounts.iter().copied().find(|account| {
        roots
            .accounts_with_storage_root
            .get(account)
            .is_some_and(|(_, ivs)| !ivs.is_empty())
    })
}

fn clear_completed_interval(
    roots: &mut AccountStorageRoots,
    accounts: &[H256],
    done: &mut bool,
    interval: (H256, H256),
) -> Result<bool, SnapError> {
    let Some(acc_hash) = interval_owner(roots, accounts) else {
        return Ok(false);
    };
    let (_, old_intervals) = roots
        .accounts_with_storage_root
        .get_mut(&acc_hash)
        .ok_or_else(|| {
            SnapError::InternalError("missing storage intervals for tracked account".into())
        })?;
    let pos = old_intervals
        .iter()
        .position(|iv| *iv == interval)
        .ok_or_else(|| SnapError::InternalError("missing tracked storage interval".into()))?;
    old_intervals.swap_remove(pos);
    if old_intervals.is_empty() {
        *done = true;
        roots.healed_accounts.extend(accounts.iter().copied());
    }
    Ok(true)
}

/// Maximum pending contract accounts grouped into a single bulk flat-storage wave.
/// Bounds per-wave grouping, skip-list, and owner-vec allocations (`1M` contracts across live
/// `pairs`, `ordered`, `shared`, and multi-owner Vecs, freeing `pairs` before
/// `ordered.extend(shared)`, vs `4.7+ GiB` for all 25M contracts at once in an `IndexMap`),
/// while each 1M-contract wave still generates 1,250+ wire batches to saturate 150 snap peers.
const MAX_ACCOUNTS_PER_FLAT_STORAGE_WAVE: usize = 1_000_000;

fn group_flat_storage_accounts(
    roots: &mut AccountStorageRoots,
    staging: &SnapFlatStaging,
    max_accounts: usize,
) -> Result<(Vec<FlatStorageGroup>, bool, u64), SnapError> {
    let mut has_intervals = false;
    let mut reused = 0u64;
    let mut to_skip: Vec<H256> = Vec::new();
    let cap = roots.accounts_with_storage_root.len().min(max_accounts);
    let mut pairs: Vec<(H256, H256)> = Vec::with_capacity(cap);
    let mut acct_cache = AccountShardReaderCache::new();

    for (&account, (known_root, intervals)) in &roots.accounts_with_storage_root {
        let root = match known_root {
            Some(root) => *root,
            None => staging
                .get_account_cached(&mut acct_cache, account)
                .map_err(|e| SnapError::InternalError(e.to_string()))?
                .map(|st| st.storage_root)
                .ok_or_else(|| {
                    SnapError::InternalError(
                        "missing staged account while grouping storage ranges".into(),
                    )
                })?,
        };
        if root == *ethrex_common::constants::EMPTY_TRIE_HASH {
            to_skip.push(account);
            if to_skip.len() >= max_accounts {
                break;
            }
            continue;
        }
        // P1: Skip any contract already verified for this exact storage_root!
        if intervals.is_empty() && roots.is_verified_for_root(account, root) {
            to_skip.push(account);
            reused = reused.saturating_add(1);
            if to_skip.len() >= max_accounts {
                break;
            }
            continue;
        }
        has_intervals |= !intervals.is_empty();
        pairs.push((root, account));
        if pairs.len() >= max_accounts {
            break;
        }
    }

    for acct in to_skip {
        roots.accounts_with_storage_root.remove(&acct);
    }
    roots.reused_storage_accounts = roots.reused_storage_accounts.saturating_add(reused);

    // Sort `(storage_root, account_hash)` in-place instead of building a 25M-entry `IndexMap`,
    // then scan linear runs of identical roots into `ordered` (`One`) and `shared` (`Shared`).
    pairs.sort_unstable_by_key(|&(root, _)| root);

    let mut ordered = Vec::new();
    let mut shared = Vec::new();
    let mut it = pairs.into_iter().peekable();
    while let Some((root, first_acct)) = it.next() {
        let mut owners = FlatStorageOwners::One(first_acct);
        while let Some(&(_, next_acct)) = it.peek().filter(|&&(r, _)| r == root) {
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
    Ok((ordered, has_intervals, reused))
}

/// Download verified storage ranges directly into [`SnapFlatStaging`] using 16 parallel
/// shard writers, bounded 1M-contract waves, zero
/// intermediate trie nodes, unchanged-`storage_root` preservation, prompt staleness exit,
/// and stall watchdog diagnostics.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)] // hot flat-storage snap/1 downloader mirroring download_storage_ranges
pub async fn stream_storage_ranges_flat(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    pivot_header: &BlockHeader,
    staging: &Arc<SnapFlatStaging>,
    deferral_mode: StorageRangeDeferralMode,
    replace_existing_slots: bool,
    clean_empty_scope: CleanEmptyScope<'_>,
) -> Result<StorageIngestStats, SyncError> {
    let total_start = Instant::now();
    let mut total = StorageIngestStats::default();
    loop {
        let before_pending = account_storage_roots.accounts_with_storage_root.len();
        if before_pending == 0 {
            break;
        }
        let (wave, mass_stale_triggered) = stream_storage_ranges_flat_wave(
            peers,
            account_storage_roots,
            pivot_header,
            staging,
            deferral_mode,
            replace_existing_slots,
            clean_empty_scope,
            MAX_ACCOUNTS_PER_FLAT_STORAGE_WAVE,
        )
        .await?;
        total.slots_downloaded = total.slots_downloaded.saturating_add(wave.slots_downloaded);
        total.accounts_completed = total
            .accounts_completed
            .saturating_add(wave.accounts_completed);
        total.accounts_reused = total.accounts_reused.saturating_add(wave.accounts_reused);
        total.accounts_deferred_stale_root = total
            .accounts_deferred_stale_root
            .saturating_add(wave.accounts_deferred_stale_root);
        total.clean_multi_interval_verified = total
            .clean_multi_interval_verified
            .saturating_add(wave.clean_multi_interval_verified);
        if deferral_mode != StorageRangeDeferralMode::FreshRootsInitialBulk {
            total
                .dispatched_failed_accounts
                .extend(wave.dispatched_failed_accounts);
        }
        total.progressed_accounts.extend(wave.progressed_accounts);
        if deferral_mode != StorageRangeDeferralMode::FreshRootsBoundedDeferral {
            total.touched_accounts.extend(wave.touched_accounts);
        }
        total.wait_peer_ms = total.wait_peer_ms.saturating_add(wave.wait_peer_ms);
        total.verify_cpu_ms = total.verify_cpu_ms.saturating_add(wave.verify_cpu_ms);
        total.disk_write_ms = total.disk_write_ms.saturating_add(wave.disk_write_ms);
        total.pivot_went_stale |= wave.pivot_went_stale;
        if mass_stale_triggered {
            // Wave 1's uncompleted accounts (<= MAX_ACCOUNTS_PER_FLAT_STORAGE_WAVE) were already
            // transferred to `healed_accounts` + `incomplete_bulk_accounts`. Leave untouched
            // subsequent waves in `accounts_with_storage_root` (avoiding copying 25M+ accounts
            // into two global HashSets) and signal `pivot_went_stale` so the caller refreshes the
            // pivot before resuming bounded waves.
            total.pivot_went_stale = true;
            break;
        }
        let after_pending = account_storage_roots.accounts_with_storage_root.len();
        if wave.pivot_went_stale || after_pending == 0 || after_pending >= before_pending {
            break;
        }
    }
    total.elapsed_ms = u64::try_from(total_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(total)
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    clippy::too_many_arguments
)]
async fn stream_storage_ranges_flat_wave(
    peers: &mut PeerHandler,
    account_storage_roots: &mut AccountStorageRoots,
    pivot_header: &BlockHeader,
    staging: &Arc<SnapFlatStaging>,
    deferral_mode: StorageRangeDeferralMode,
    replace_existing_slots: bool,
    clean_empty_scope: CleanEmptyScope<'_>,
    max_accounts: usize,
) -> Result<(StorageIngestStats, bool), SyncError> {
    let allow_bounded_deferral = deferral_mode.allow_bounded_deferral();
    let roots_may_be_stale = deferral_mode.roots_may_be_stale();
    // Only record `progressed_accounts` in `FreshRootsBoundedDeferral` (the post-healing bulk
    // retry path, typically hundreds/thousands of accounts) so initial 29M-account downloads
    // never allocate a ~1 GiB tracking HashSet.
    let track_progressed = matches!(
        deferral_mode,
        StorageRangeDeferralMode::FreshRootsBoundedDeferral
    );
    // `FreshRootsInitialBulk` (up to 29M accounts) never inspects `dispatched_failed_accounts`,
    // so skip tracking it to avoid unbounded HashSet growth across waves while preserving full
    // failure tracking for `FreshRootsBoundedDeferral` and `StalePivotRoots`.
    let track_dispatched_failures = !matches!(
        deferral_mode,
        StorageRangeDeferralMode::FreshRootsInitialBulk
    );
    // Under `FreshRootsBoundedDeferral`, storage roots were freshly verified by State Healing and
    // multi-interval mega-contracts issue 2,000+ parallel requests across 50+ peers. Require a
    // streak of consecutive failures with ZERO verified progress before deferring so transient
    // P2P noise never aborts a 50M-slot bulk download into slow `GetTrieNodes` healing.
    let empty_defer_threshold: u8 = if roots_may_be_stale { 2 } else { 16 };
    let peer_fail_defer_threshold: u8 = if roots_may_be_stale { 4 } else { 16 };
    let proof_mismatch_defer_threshold: u8 = if roots_may_be_stale { 2 } else { 6 };
    let round_start = Instant::now();
    METRICS
        .current_step
        .set(CurrentStepValue::RequestingStorageRanges);

    let (groups, has_intervals, reused) =
        group_flat_storage_accounts(account_storage_roots, staging, max_accounts)?;

    let mut stats = StorageIngestStats {
        accounts_reused: reused,
        ..Default::default()
    };

    if groups.is_empty() {
        stats.elapsed_ms = round_start.elapsed().as_millis() as u64;
        return Ok((stats, false));
    }

    // Snapshot which groups started with empty intervals and which accounts were already queued
    // in `healed_accounts` before this round started, so clean multi-interval promotion only fires
    // for accounts that downloaded their entire `[0x00..=0xff]` range cleanly in this round.
    let started_from_zero: Vec<bool> = groups
        .iter()
        .map(|group| {
            !has_intervals
                || interval_owner(account_storage_roots, group.owners.accounts()).is_none()
        })
        .collect();
    let preexisting_healed: HashSet<H256> = if matches!(clean_empty_scope, CleanEmptyScope::None)
        || account_storage_roots.healed_accounts.is_empty()
    {
        HashSet::new()
    } else {
        groups
            .iter()
            .flat_map(|g| g.owners.accounts().iter().copied())
            .filter(|acct| account_storage_roots.healed_accounts.contains(acct))
            .collect()
    };

    let writers = ParallelFlatStorageWriters::spawn(staging.clone()).await;
    let mut tasks_queue_not_started = VecDeque::<FlatStorageTask>::new();
    let mut bulk_chunk_start: Option<usize> = None;

    for (i, group) in groups.iter().enumerate() {
        if has_intervals
            && let Some(owner) = interval_owner(account_storage_roots, group.owners.accounts())
        {
            let intervals = &account_storage_roots.accounts_with_storage_root[&owner].1;
            if let Some(start) = bulk_chunk_start.take() {
                tasks_queue_not_started.push_back(FlatStorageTask {
                    start_index: start,
                    end_index: i,
                    start_hash: H256::zero(),
                    end_hash: None,
                });
            }
            for &(start_hash, end_hash) in intervals.iter() {
                tasks_queue_not_started.push_back(FlatStorageTask {
                    start_index: i,
                    end_index: i + 1,
                    start_hash,
                    end_hash: Some(end_hash),
                });
            }
        } else {
            let chunk_start = *bulk_chunk_start.get_or_insert(i);
            if i + 1 - chunk_start >= MAX_ADAPTIVE_STORAGE_BATCH {
                tasks_queue_not_started.push_back(FlatStorageTask {
                    start_index: chunk_start,
                    end_index: i + 1,
                    start_hash: H256::zero(),
                    end_hash: None,
                });
                bulk_chunk_start = None;
            }
        }
    }
    if let Some(start) = bulk_chunk_start {
        tasks_queue_not_started.push_back(FlatStorageTask {
            start_index: start,
            end_index: groups.len(),
            start_hash: H256::zero(),
            end_hash: None,
        });
    }

    const MAX_STORAGE_RESPONSES: usize = 128;
    let (task_sender, mut task_receiver) =
        mpsc::channel::<FlatStorageTaskResult>(MAX_STORAGE_RESPONSES);
    let mut outstanding = 0usize;
    let mut task_count = tasks_queue_not_started.len();
    let mut completed_tasks = 0usize;
    let mut completed = vec![false; groups.len()];
    let mut deferred_stale = vec![false; groups.len()];
    let mut rep_offsets = vec![0usize; groups.len()];
    let mut proof_mismatch_counts: HashMap<usize, u8> = HashMap::new();
    let mut peer_failure_counts: HashMap<usize, u8> = HashMap::new();
    let mut bulk_peer_failures: HashMap<(usize, usize), u8> = HashMap::new();
    let mut consecutive_stale_responses: u32 = 0;
    let mut mass_stale_triggered = false;
    const MAX_CONSECUTIVE_STALE_RESPONSES: u32 = 64;
    let mut peers_busy = false;

    let mut progress_window = Instant::now();
    let mut telemetry_window_start = SNAP_TELEMETRY.snapshot();
    let mut serving_peers: HashSet<H256> = HashSet::new();
    let mut failed_batches = 0u64;
    let mut last_slot_progress = Instant::now();
    let mut last_stall_warn = Instant::now();

    let mut loop_err: Option<SyncError> = None;

    // P1-6: Wrap the coordinator loop so `writers.finish().await` ALWAYS runs on EVERY exit
    // path (including `?` errors), guaranteeing zero shard writers can outlive this call.
    let loop_res: Result<(), SyncError> = async {
        loop {
            if completed_tasks >= task_count {
                break;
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
                writer_queue_depth = writers.queue_depth(),
                reused_accounts = stats.accounts_reused,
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
        let wait_for_resp =
            tasks_queue_not_started.is_empty() || outstanding >= MAX_STORAGE_RESPONSES;
        let waiting_on_peers = wait_for_resp || peers_busy;
        let wait_start = waiting_on_peers.then(Instant::now);
        let received = if wait_for_resp {
            tokio::time::timeout(Duration::from_secs(1), task_receiver.recv())
                .await
                .ok()
                .flatten()
        } else if peers_busy {
            tokio::time::timeout(Duration::from_millis(10), task_receiver.recv())
                .await
                .ok()
                .flatten()
        } else {
            task_receiver.try_recv().ok()
        };
        if let Some(started) = wait_start {
            SNAP_TELEMETRY.record_wait_peer(started.elapsed());
        }

        if let Some(result) = received {
            let FlatStorageTaskResult {
                start_index,
                outcome,
                worker_outcome,
                peer_id,
                remaining_start,
                remaining_end,
                remaining_hash_range: (hash_start, hash_end),
                task_start_hash,
                rep_gen,
                wait_peer_ms,
                verify_cpu_ms,
            } = result;
            outstanding -= 1;
            completed_tasks += 1;
            stats.wait_peer_ms += wait_peer_ms;
            stats.verify_cpu_ms += verify_cpu_ms;

            if (hash_end.is_some() && deferred_stale[start_index])
                || (remaining_start + 1 == remaining_end && deferred_stale[remaining_start])
            {
                // Late reply for a group (or completed/failed sibling interval) already deferred to healing.
                continue;
            }

            match outcome {
                FlatStorageOutcome::PeerFailure => {
                    record_worker_feedback(peers, peer_id, worker_outcome)?;
                    failed_batches += 1;
                    // Genuine timeout/disconnect: bisect bulk batches after 2 failures, and
                    // defer repeatedly failing single-account tasks after 4 consecutive failures
                    // so transport failures never spin indefinitely without hitting retry budget.
                    if allow_bounded_deferral
                        && remaining_start + 1 < remaining_end
                        && hash_end.is_none()
                    {
                        let count = bulk_peer_failures
                            .entry((remaining_start, remaining_end))
                            .and_modify(|c| *c = c.saturating_add(1))
                            .or_insert(1);
                        if *count >= 2 {
                            let mid = remaining_start + (remaining_end - remaining_start) / 2;
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                start_index: remaining_start,
                                end_index: mid,
                                start_hash: H256::zero(),
                                end_hash: None,
                            });
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                start_index: mid,
                                end_index: remaining_end,
                                start_hash: H256::zero(),
                                end_hash: None,
                            });
                            task_count += 2;
                            continue;
                        }
                    } else if allow_bounded_deferral
                        && remaining_start + 1 == remaining_end
                        && rep_gen == rep_offsets[remaining_start]
                    {
                        let owners = groups[remaining_start].owners.accounts();
                        let count = peer_failure_counts
                            .entry(remaining_start)
                            .and_modify(|c| *c = c.saturating_add(1))
                            .or_insert(1);
                        if *count >= peer_fail_defer_threshold {
                            deferred_stale[remaining_start] = true;
                            for &acct in owners {
                                account_storage_roots.healed_accounts.insert(acct);
                                account_storage_roots.incomplete_bulk_accounts.insert(acct);
                                account_storage_roots
                                    .accounts_with_storage_root
                                    .remove(&acct);
                                if track_dispatched_failures {
                                    stats.dispatched_failed_accounts.insert(acct);
                                }
                            }
                            stats.accounts_deferred_stale_root += owners.len() as u64;
                            continue;
                        }
                    }
                    tasks_queue_not_started.push_back(FlatStorageTask {
                        start_index: remaining_start,
                        end_index: remaining_end,
                        start_hash: hash_start,
                        end_hash: hash_end,
                    });
                    task_count += 1;
                }
                FlatStorageOutcome::EmptyResponse => {
                    record_worker_feedback(peers, peer_id, worker_outcome)?;
                    failed_batches += 1;
                    if allow_bounded_deferral {
                        if roots_may_be_stale {
                            if remaining_start + 1 < remaining_end
                                || rep_gen == rep_offsets[remaining_start]
                            {
                                consecutive_stale_responses =
                                    consecutive_stale_responses.saturating_add(1);
                            }
                            if consecutive_stale_responses >= MAX_CONSECUTIVE_STALE_RESPONSES {
                                mass_stale_triggered = true;
                                warn!(
                                    consecutive_stale_responses,
                                    "Mass stale/disappeared storage cohort detected on refreshed pivot; transferring remaining accounts to healing"
                                );
                                for (idx, group) in groups.iter().enumerate() {
                                    if !completed[idx] && !deferred_stale[idx] {
                                        deferred_stale[idx] = true;
                                        for &acct in group.owners.accounts() {
                                            account_storage_roots.healed_accounts.insert(acct);
                                            account_storage_roots
                                                .incomplete_bulk_accounts
                                                .insert(acct);
                                            account_storage_roots
                                                .accounts_with_storage_root
                                                .remove(&acct);
                                        }
                                        stats.accounts_deferred_stale_root +=
                                            group.owners.accounts().len() as u64;
                                    }
                                }
                                break;
                            }
                        }
                        if remaining_start + 1 < remaining_end && hash_end.is_none() {
                            let mid = remaining_start + (remaining_end - remaining_start) / 2;
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                start_index: remaining_start,
                                end_index: mid,
                                start_hash: H256::zero(),
                                end_hash: None,
                            });
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                start_index: mid,
                                end_index: remaining_end,
                                start_hash: H256::zero(),
                                end_hash: None,
                            });
                            task_count += 2;
                            continue;
                        }
                        if remaining_start + 1 == remaining_end
                            && rep_gen == rep_offsets[remaining_start]
                        {
                            let owners = groups[remaining_start].owners.accounts();
                            let max_reps = owners.len().min(3);
                            if rep_offsets[remaining_start] + 1 < max_reps {
                                rep_offsets[remaining_start] += 1;
                                peer_failure_counts.remove(&remaining_start);
                            } else {
                                let count = peer_failure_counts
                                    .entry(remaining_start)
                                    .and_modify(|c| *c = c.saturating_add(1))
                                    .or_insert(1);
                                if *count >= empty_defer_threshold {
                                    deferred_stale[remaining_start] = true;
                                    for &acct in owners {
                                        account_storage_roots.healed_accounts.insert(acct);
                                        account_storage_roots.incomplete_bulk_accounts.insert(acct);
                                        account_storage_roots
                                            .accounts_with_storage_root
                                            .remove(&acct);
                                        if track_dispatched_failures {
                                            stats.dispatched_failed_accounts.insert(acct);
                                        }
                                    }
                                    stats.accounts_deferred_stale_root += owners.len() as u64;
                                    continue;
                                }
                            }
                        }
                    }
                    tasks_queue_not_started.push_back(FlatStorageTask {
                        start_index: remaining_start,
                        end_index: remaining_end,
                        start_hash: hash_start,
                        end_hash: hash_end,
                    });
                    task_count += 1;
                }
                FlatStorageOutcome::EmptyIntervalVerified => {
                    consecutive_stale_responses = 0;
                    peer_failure_counts.remove(&start_index);
                    proof_mismatch_counts.remove(&start_index);
                    if track_progressed {
                        for &acct in groups[start_index].owners.accounts() {
                            stats.progressed_accounts.insert(acct);
                        }
                    }
                    record_worker_feedback(peers, peer_id, worker_outcome)?;
                    serving_peers.insert(peer_id);
                    if let Some(hash_end) = hash_end {
                        clear_completed_interval(
                            account_storage_roots,
                            groups[start_index].owners.accounts(),
                            &mut completed[start_index],
                            (task_start_hash, hash_end),
                        )?;
                    }
                }
                FlatStorageOutcome::ProofMismatch => {
                    // P0-1: On a refreshed pivot before state healing updates modified contracts'
                    // storage roots:
                    // 1. Bisect failed bulk tasks so one changed contract cannot block 299 others.
                    // 2. For shared-root single groups, rotate across up to 3 owners (tracking
                    //    `rep_gen` so stale replies from an older rep never consume the new rep's
                    //    budget, P2-5).
                    // 3. When deferring after 2 mismatches, ATOMICALLY remove all group owners from
                    //    `accounts_with_storage_root` and transfer them to `healed_accounts` (with
                    //    lazy O(1) skip of queued siblings via `deferred_stale`, P2-6).
                    record_worker_feedback(peers, peer_id, worker_outcome)?;
                    failed_batches += 1;
                    if roots_may_be_stale {
                        if remaining_start + 1 < remaining_end
                            || rep_gen == rep_offsets[remaining_start]
                        {
                            consecutive_stale_responses =
                                consecutive_stale_responses.saturating_add(1);
                        }
                        if consecutive_stale_responses >= MAX_CONSECUTIVE_STALE_RESPONSES {
                            mass_stale_triggered = true;
                            warn!(
                                consecutive_stale_responses,
                                "Mass proof-mismatch cohort detected on refreshed pivot; transferring remaining accounts to healing"
                            );
                            for (idx, group) in groups.iter().enumerate() {
                                if !completed[idx] && !deferred_stale[idx] {
                                    deferred_stale[idx] = true;
                                    for &acct in group.owners.accounts() {
                                        account_storage_roots.healed_accounts.insert(acct);
                                        account_storage_roots.incomplete_bulk_accounts.insert(acct);
                                        account_storage_roots
                                            .accounts_with_storage_root
                                            .remove(&acct);
                                    }
                                    stats.accounts_deferred_stale_root +=
                                        group.owners.accounts().len() as u64;
                                }
                            }
                            break;
                        }
                    }
                    if allow_bounded_deferral && remaining_start + 1 == remaining_end {
                        if rep_gen == rep_offsets[remaining_start] {
                            let owners = groups[remaining_start].owners.accounts();
                            let max_reps = owners.len().min(3);
                            if rep_offsets[remaining_start] + 1 < max_reps {
                                rep_offsets[remaining_start] += 1;
                                proof_mismatch_counts.remove(&remaining_start);
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    start_index: remaining_start,
                                    end_index: remaining_end,
                                    start_hash: hash_start,
                                    end_hash: hash_end,
                                });
                                task_count += 1;
                                continue;
                            }
                            let count = proof_mismatch_counts
                                .entry(remaining_start)
                                .and_modify(|c| *c = c.saturating_add(1))
                                .or_insert(1);
                            if *count >= proof_mismatch_defer_threshold {
                                deferred_stale[remaining_start] = true;
                                for &acct in owners {
                                    account_storage_roots.healed_accounts.insert(acct);
                                    account_storage_roots.incomplete_bulk_accounts.insert(acct);
                                    account_storage_roots
                                        .accounts_with_storage_root
                                        .remove(&acct);
                                    if track_dispatched_failures {
                                        stats.dispatched_failed_accounts.insert(acct);
                                    }
                                }
                                stats.accounts_deferred_stale_root += owners.len() as u64;
                                continue;
                            }
                        }
                    } else if allow_bounded_deferral
                        && remaining_start + 1 < remaining_end
                        && hash_end.is_none()
                    {
                        let mid = remaining_start + (remaining_end - remaining_start) / 2;
                        tasks_queue_not_started.push_back(FlatStorageTask {
                            start_index: remaining_start,
                            end_index: mid,
                            start_hash: H256::zero(),
                            end_hash: None,
                        });
                        tasks_queue_not_started.push_back(FlatStorageTask {
                            start_index: mid,
                            end_index: remaining_end,
                            start_hash: H256::zero(),
                            end_hash: None,
                        });
                        task_count += 2;
                        continue;
                    }
                    tasks_queue_not_started.push_back(FlatStorageTask {
                        start_index: remaining_start,
                        end_index: remaining_end,
                        start_hash: hash_start,
                        end_hash: hash_end,
                    });
                    task_count += 1;
                }
                FlatStorageOutcome::Verified(account_storages) => {
                    // Reset consecutive per-group failure counters whenever verified storage
                    // arrives for those groups so transient P2P noise on a 16-interval
                    // mega-contract never accumulates across 2,000+ successful requests.
                    let verified_end = (start_index + account_storages.len()).min(groups.len());
                    for (idx, group) in groups
                        .iter()
                        .enumerate()
                        .take(verified_end)
                        .skip(start_index)
                    {
                        peer_failure_counts.remove(&idx);
                        proof_mismatch_counts.remove(&idx);
                        if track_progressed {
                            for &acct in group.owners.accounts() {
                                stats.progressed_accounts.insert(acct);
                            }
                        }
                    }
                    if hash_end.is_none() {
                        completed[start_index..remaining_start].fill(true);
                    }

                    if remaining_start < remaining_end {
                        if hash_start.is_zero() {
                            tasks_queue_not_started.push_back(FlatStorageTask {
                                start_index: remaining_start,
                                end_index: remaining_end,
                                start_hash: H256::zero(),
                                end_hash: None,
                            });
                            task_count += 1;
                        } else if let Some(hash_end) = hash_end {
                            if hash_start <= hash_end {
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    start_index: remaining_start,
                                    end_index: remaining_end,
                                    start_hash: hash_start,
                                    end_hash: Some(hash_end),
                                });
                                task_count += 1;

                                let accounts = groups[remaining_start].owners.accounts();
                                let owner = interval_owner(account_storage_roots, accounts)
                                    .ok_or_else(|| {
                                        SnapError::InternalError(
                                            "missing storage interval owner".into(),
                                        )
                                    })?;
                                let (old_start, _) = account_storage_roots
                                    .accounts_with_storage_root
                                    .get_mut(&owner)
                                    .and_then(|(_, ranges)| {
                                        ranges
                                            .iter_mut()
                                            .find(|range| **range == (task_start_hash, hash_end))
                                    })
                                    .ok_or_else(|| {
                                        SnapError::InternalError(
                                            "missing partial storage interval".into(),
                                        )
                                    })?;
                                *old_start = hash_start;
                                account_storage_roots
                                    .healed_accounts
                                    .extend(accounts.iter().copied());
                            } else {
                                let found = clear_completed_interval(
                                    account_storage_roots,
                                    groups[remaining_start].owners.accounts(),
                                    &mut completed[remaining_start],
                                    (task_start_hash, hash_end),
                                )?;
                                if !found {
                                    loop_err = Some(SyncError::Snap(SnapError::InternalError(
                                        "Storage range overran an interval no account tracks"
                                            .into(),
                                    )));
                                    break;
                                }
                            }
                        } else {
                            // Split big storage account into parallel sub-intervals.
                            if remaining_start + 1 < remaining_end {
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    start_index: remaining_start + 1,
                                    end_index: remaining_end,
                                    start_hash: H256::zero(),
                                    end_hash: None,
                                });
                                task_count += 1;
                            }
                            let start_hash_u256 = U256::from_big_endian(&hash_start.0);
                            let missing_storage_range = U256::MAX - start_hash_u256;
                            for account in groups[remaining_start].owners.accounts() {
                                account_storage_roots.healed_accounts.insert(*account);
                            }
                            let slot_count = account_storages
                                .last()
                                .map(|v| v.len())
                                .ok_or(SnapError::NoAccountStorages)?
                                .max(1);
                            let storage_density = start_hash_u256 / slot_count;
                            let target_width = storage_density
                                .saturating_mul(U256::from(10_000))
                                .max(U256::one());
                            let chunk_count = usize::try_from(missing_storage_range / target_width)
                                .unwrap_or(ACCOUNT_RANGE_CHUNK_COUNT)
                                .clamp(1, ACCOUNT_RANGE_CHUNK_COUNT);
                            let chunk_size = missing_storage_range / chunk_count;

                            let first_acc_hash = *groups[remaining_start]
                                .owners
                                .accounts()
                                .first()
                                .ok_or_else(|| {
                                    SnapError::InternalError("Empty accounts vector".into())
                                })?;

                            let (served_root, intervals) = account_storage_roots
                                .accounts_with_storage_root
                                .entry(first_acc_hash)
                                .or_default();
                            if intervals.is_empty() {
                                *served_root = Some(groups[remaining_start].root);
                                for i in 0..chunk_count {
                                    let start = start_hash_u256 + chunk_size * i;
                                    let end = if i + 1 == chunk_count {
                                        U256::MAX
                                    } else {
                                        start + chunk_size - 1
                                    };
                                    intervals
                                        .push((H256::from_uint(&start), H256::from_uint(&end)));
                                }
                            }
                            for &(start_hash, end_hash) in intervals.iter() {
                                tasks_queue_not_started.push_back(FlatStorageTask {
                                    start_index: remaining_start,
                                    end_index: remaining_start + 1,
                                    start_hash,
                                    end_hash: Some(end_hash),
                                });
                                task_count += 1;
                            }
                        }
                    } else if let Some(hash_end) = hash_end {
                        clear_completed_interval(
                            account_storage_roots,
                            groups[start_index].owners.accounts(),
                            &mut completed[start_index],
                            (task_start_hash, hash_end),
                        )?;
                    }

                    record_worker_feedback(peers, peer_id, worker_outcome)?;
                    if account_storages.is_empty() {
                        failed_batches += 1;
                        continue;
                    }
                    serving_peers.insert(peer_id);

                    // Record ONLY unique proof-verified slots in unique_verified_slots &
                    // storage_leaves_downloaded; track shared-storage-root reuse separately
                    // in shared_root_dedup_slots so reported slots/sec is never inflated.
                    let mut unique_slots = 0usize;
                    for (i, s) in account_storages.iter().enumerate() {
                        let owners = groups[start_index + i].owners.accounts().len();
                        let u = s.len();
                        unique_slots += u;
                        SNAP_TELEMETRY.record_storage_batch_verified(u, owners, 0);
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
                        let index = start_index + i;
                        let accounts = groups[index].owners.accounts();
                        // P1-2: A complete storage range (`hash_end.is_none()` and not truncated)
                        // on a resumed/refreshed sync replaces any prior staged slots so deleted
                        // keys from an earlier pivot or crash can never resurrect.
                        let is_complete_range =
                            task_start_hash.is_zero() && hash_end.is_none() && completed[index];
                        if !is_complete_range
                            && deferral_mode != StorageRangeDeferralMode::FreshRootsBoundedDeferral
                        {
                            stats.touched_accounts.extend(accounts.iter().copied());
                        }
                        if let Err(err) = writers
                            .push_shared_with_replace(
                                accounts,
                                storage.slots,
                                replace_existing_slots && is_complete_range,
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
                }
            }
        }

        if block_is_stale(pivot_header) {
            debug!(
                pivot = pivot_header.number,
                slots_downloaded = stats.slots_downloaded,
                remaining_tasks = tasks_queue_not_started.len(),
                "Pivot became stale during flat storage download; stopping round for immediate refresh"
            );
            stats.pivot_went_stale = true;
            break;
        }

        if tasks_queue_not_started.is_empty() || outstanding >= MAX_STORAGE_RESPONSES {
            continue;
        }

        let Some((peer_id, connection, permit, tuning, sched_guard)) = peers
            .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
            .await
            .inspect_err(|err| warn!(%err, "Error requesting a peer for flat storage ranges"))
            .unwrap_or(None)
        else {
            if !peers_busy {
                trace!("Missing free peers in stream_storage_ranges_flat");
            }
            peers_busy = true;
            continue;
        };
        peers_busy = false;

        let Some(mut task) = tasks_queue_not_started.pop_front() else {
            continue;
        };
        // P2-6: Lazy O(1) cancellation of queued tasks for already-deferred groups.
        if task.start_index + 1 == task.end_index && deferred_stale[task.start_index] {
            completed_tasks += 1;
            continue;
        }

        // Slice bulk storage tasks to this peer's adaptive batch size so fast peers
        // pull larger batches while slow peers stay compact.
        if task.end_hash.is_none()
            && task.end_index.saturating_sub(task.start_index) > tuning.storage_batch_size
        {
            let split_at = task.start_index + tuning.storage_batch_size;
            let remainder = FlatStorageTask {
                start_index: split_at,
                end_index: task.end_index,
                start_hash: H256::zero(),
                end_hash: None,
            };
            task.end_index = split_at;
            tasks_queue_not_started.push_front(remainder);
            task_count += 1;
        }

        let rep_gen = if task.start_index + 1 == task.end_index {
            rep_offsets[task.start_index]
        } else {
            0
        };
        let (chunk_account_hashes, chunk_storage_roots): (Vec<_>, Vec<_>) = groups
            [task.start_index..task.end_index]
            .iter()
            .enumerate()
            .map(|(offset, group)| {
                let owners = group.owners.accounts();
                let rep = rep_offsets[task.start_index + offset] % owners.len();
                (owners[rep], group.root)
            })
            .unzip();

        outstanding += 1;
        let tx = task_sender.clone();
        let worker_peers = peers.clone();
        tokio::spawn(request_flat_storage_worker(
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
            tx,
        ));
    }
    Ok(())
    }
    .await;

    // P1-6: Always drain all 16 parallel shard writers BEFORE returning on EVERY path!
    let finish_res = writers.finish().await;

    loop_res?;
    if let Some(err) = loop_err {
        return Err(err);
    }
    let (disk_write_ms, _written_slots) = finish_res?;
    stats.disk_write_ms = disk_write_ms;

    // Record every completed account's verified storage root (P1) and remove from pending.
    for (idx, (group, &done)) in groups.iter().zip(completed.iter()).enumerate() {
        if done && !deferred_stale[idx] {
            for &account in group.owners.accounts() {
                account_storage_roots
                    .accounts_with_storage_root
                    .remove(&account);
                // All intervals for this account completed in this bulk pass, so it is no longer
                // an incomplete bulk download (even if a multi-interval contract remains queued
                // in `healed_accounts` for a quick local-root / stale-slot verification).
                account_storage_roots
                    .incomplete_bulk_accounts
                    .remove(&account);
                // Sound multi-interval fast-path: if this account was proven to have ZERO prior
                // staged slots before this round, started from empty intervals, was not already
                // queued in `healed_accounts`, and completed every contiguous Merkle-verified
                // sub-range covering `[0x00..=0xff]` against `group.root`, its staged storage is
                // mathematically guaranteed to hash to `group.root` — skip redundant re-scanning!
                if started_from_zero[idx]
                    && clean_empty_scope.is_clean_empty(account)
                    && !preexisting_healed.contains(&account)
                    && account_storage_roots.healed_accounts.remove(&account)
                {
                    stats.clean_multi_interval_verified += 1;
                }
                if !account_storage_roots.healed_accounts.contains(&account) {
                    account_storage_roots
                        .verified_storage_roots
                        .insert(account, group.root);
                }
                stats.accounts_completed += 1;
            }
        }
    }

    stats.elapsed_ms = round_start.elapsed().as_millis() as u64;
    Ok((stats, mass_stale_triggered))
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
    tx: mpsc::Sender<FlatStorageTaskResult>,
) {
    let start = task.start_index;
    let end = task.end_index;
    let start_hash = task.start_hash;
    let limit_hash = task.end_hash.unwrap_or(HASH_MAX);
    let proof_err = || {
        if roots_may_be_stale {
            VerifyFailure::StaleRootMismatch
        } else {
            VerifyFailure::InvalidProof
        }
    };

    let verify_cpu_us = AtomicU64::new(0);
    let hedged = send_hedged_snap_request(
        &peers,
        &SUPPORTED_SNAP_CAPABILITIES,
        peer_id,
        connection,
        permit,
        sched_guard,
        tuning,
        |request_id, response_bytes| {
            RLPxMessage::GetStorageRanges(GetStorageRanges {
                id: request_id,
                root_hash: state_root,
                account_hashes: chunk_account_hashes.clone(),
                starting_hash: start_hash,
                limit_hash,
                response_bytes,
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
            // P1-5: For a split big-account interval (`end_hash.is_some()`), a server can
            // legitimately return an empty slot list with a Merkle absence proof when no slots
            // exist at or after `start_hash`. Verify the proof and mark the interval complete!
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
                            end,
                            end,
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

                // Zero TrieNode allocation: verify_range checks proof & root hash directly.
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

                // Filter out any boundary overrun past inclusive `limit_hash` on interval requests.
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

            let (remaining_start, remaining_end, remaining_start_hash) = if should_continue {
                let Some(last_hash) = verified.last().and_then(|s| s.range_end) else {
                    return Err(VerifyFailure::TimeoutOrEmpty);
                };
                let next_hash_u256 = U256::from_big_endian(&last_hash.0).saturating_add(1.into());
                let next_hash = H256::from_uint(&next_hash_u256);
                (
                    start.saturating_add(verified.len()).saturating_sub(1),
                    end,
                    next_hash,
                )
            } else {
                (start.saturating_add(verified.len()), end, H256::zero())
            };

            Ok((
                (
                    FlatStorageOutcome::Verified(verified),
                    remaining_start,
                    remaining_end,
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
    let (outcome, worker_outcome, remaining_start, remaining_end, remaining_hash_range) =
        match hedged.result {
            Ok((outcome, remaining_start, remaining_end, remaining_hash_range)) => (
                outcome,
                WorkerOutcome::Verified {
                    verified_bytes: hedged.verified_bytes,
                    rtt: hedged.rtt,
                },
                remaining_start,
                remaining_end,
                remaining_hash_range,
            ),
            Err(VerifyFailure::StaleRootMismatch) => (
                FlatStorageOutcome::ProofMismatch,
                WorkerOutcome::StaleRootMismatch,
                start,
                end,
                (start_hash, task.end_hash),
            ),
            Err(VerifyFailure::InvalidProof) => (
                FlatStorageOutcome::ProofMismatch,
                WorkerOutcome::InvalidProof,
                start,
                end,
                (start_hash, task.end_hash),
            ),
            Err(VerifyFailure::StaleEmptyResponse) => (
                FlatStorageOutcome::EmptyResponse,
                WorkerOutcome::StaleRootMismatch,
                start,
                end,
                (start_hash, task.end_hash),
            ),
            Err(VerifyFailure::EmptyResponse) => (
                FlatStorageOutcome::EmptyResponse,
                WorkerOutcome::TimeoutOrEmpty { rtt: hedged.rtt },
                start,
                end,
                (start_hash, task.end_hash),
            ),
            Err(VerifyFailure::TimeoutOrEmpty) => (
                FlatStorageOutcome::PeerFailure,
                WorkerOutcome::TimeoutOrEmpty { rtt: hedged.rtt },
                start,
                end,
                (start_hash, task.end_hash),
            ),
        };

    let _ = tx
        .send(FlatStorageTaskResult {
            start_index: start,
            outcome,
            worker_outcome,
            peer_id: final_peer_id,
            remaining_start,
            remaining_end,
            remaining_hash_range,
            task_start_hash: start_hash,
            rep_gen,
            wait_peer_ms,
            verify_cpu_ms,
        })
        .await;
}

// =============================================================================
// PIPELINED EARLY ACCOUNT -> STORAGE STREAMER (OVERLAPS WITH ACCOUNT DOWNLOAD)
// =============================================================================

/// Compute a non-starving concurrent batch cap for early Account -> Storage overlap based on the
/// live snap peer count so cold startup's initial account + header ramp always keeps priority,
/// while spare peers saturate storage downloads once `>= 16` peers connect.
#[inline]
pub(crate) fn early_storage_inflight_cap(snap_peers: usize) -> usize {
    const MAX_EARLY_INFLIGHT: usize = 96;
    if snap_peers == 0 {
        0
    } else if snap_peers < 4 {
        1
    } else if snap_peers < 16 {
        snap_peers
    } else {
        snap_peers.saturating_mul(3).min(MAX_EARLY_INFLIGHT)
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
    /// Accounts whose full storage was downloaded and cryptographically verified during account download.
    pub verified_roots: HashMap<H256, H256>,
    /// Every account for which ANY storage slot was written to flat staging during early overlap
    /// (always a superset of `verified_roots.keys()`).
    pub touched_accounts: HashSet<H256>,
    pub stats: StorageIngestStats,
}

impl EarlyFlatStoragePipeline {
    pub async fn spawn(
        peers: PeerHandler,
        pivot_header: BlockHeader,
        staging: Arc<SnapFlatStaging>,
    ) -> Self {
        let writers = ParallelFlatStorageWriters::spawn(staging).await;
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_worker = cancelled.clone();
        let pivot_epoch = Arc::new(AtomicU64::new(0));
        let (pivot_tx, mut pivot_rx) = watch::channel((0u64, pivot_header.clone()));
        let (tx, mut rx) = mpsc::channel::<(u64, Vec<(H256, H256)>)>(256);
        let handle = tokio::spawn(async move {
            let mut result = EarlyStorageResult::default();
            // Bounded VecDeque (~8 MiB RAM) holds incoming contracts while grouping duplicate
            // storage roots into shared fetches without back-pressuring account downloads.
            const MAX_EARLY_PENDING: usize = 32_768;
            const HANDOFF_DRAIN_DEADLINE: Duration = Duration::from_secs(2);
            let mut pending: VecDeque<(H256, H256)> = VecDeque::new();
            let mut queued_accounts: HashSet<H256> = HashSet::new();
            // Tracks active in-flight worker count per account AND per JoinSet task ID so
            // `latest_desired` is strictly bounded to `O(MAX_EARLY_PENDING + in-flight)` even
            // if a single worker panics/aborts while other workers stay active.
            let mut inflight_account_counts: HashMap<H256, usize> = HashMap::new();
            let mut inflight_by_task: HashMap<tokio::task::Id, Vec<H256>> = HashMap::new();
            // Tracks latest desired `(epoch, storage_root)` for currently queued or in-flight
            // accounts (even on cache hits!) so `A -> B -> A` with a delayed `B` response can
            // never overwrite `A` (P2-2).
            let mut latest_desired: HashMap<H256, (u64, H256)> = HashMap::new();
            let mut current_pivot = pivot_header;
            let mut current_epoch: u64 = 0;
            let mut worker_set: tokio::task::JoinSet<EarlyStorageBatchMsg> =
                tokio::task::JoinSet::new();
            let mut cached_snap_peers = peers
                .peer_table
                .peer_count_by_capabilities(SUPPORTED_SNAP_CAPABILITIES.to_vec())
                .await
                .unwrap_or(0);
            let mut last_peer_poll = Instant::now();
            let mut oldest_pending_since: Option<Instant> = None;

            let mut channel_closed = false;
            let mut closed_at: Option<Instant> = None;

            // P1-2: Unconditionally read `borrow_and_update()` (NEVER guard with `has_changed()`,
            // because `pivot_rx.changed()` already marks the value as seen!).
            let apply_pivot_update =
                |pivot_rx: &mut watch::Receiver<(u64, BlockHeader)>,
                 current_epoch: &mut u64,
                 current_pivot: &mut BlockHeader,
                 pending: &mut VecDeque<(H256, H256)>,
                 queued_accounts: &mut HashSet<H256>,
                 inflight_account_counts: &HashMap<H256, usize>,
                 latest_desired: &mut HashMap<H256, (u64, H256)>,
                 oldest_pending_since: &mut Option<Instant>| {
                    let (new_epoch, new_pivot) = pivot_rx.borrow_and_update().clone();
                    if new_epoch > *current_epoch {
                        *current_epoch = new_epoch;
                        *current_pivot = new_pivot;
                        // Drop queued accounts from the old pivot so we never request old
                        // storage roots against the new pivot's state_root, and prune
                        // `latest_desired` to only accounts still in flight.
                        pending.clear();
                        queued_accounts.clear();
                        latest_desired.retain(|acct, _| inflight_account_counts.contains_key(acct));
                        *oldest_pending_since = None;
                    }
                };

            let handle_enqueue_batch =
                |batch_epoch: u64,
                 batch: Vec<(H256, H256)>,
                 current_epoch: u64,
                 result: &EarlyStorageResult,
                 inflight_account_counts: &HashMap<H256, usize>,
                 latest_desired: &mut HashMap<H256, (u64, H256)>,
                 pending: &mut VecDeque<(H256, H256)>,
                 queued_accounts: &mut HashSet<H256>| {
                    if batch_epoch != current_epoch {
                        return;
                    }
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
                        if result.verified_roots.get(&acct) == Some(&root) {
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
                };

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
                        &inflight_account_counts,
                        &mut latest_desired,
                        &mut oldest_pending_since,
                    );

                    // Drain incoming account batches without blocking, explicitly catching
                    // `TryRecvError::Disconnected` BEFORE dispatching new work (P2-4).
                    if !channel_closed {
                        loop {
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
                                            &inflight_account_counts,
                                            &mut latest_desired,
                                            &mut oldest_pending_since,
                                        );
                                    }
                                    handle_enqueue_batch(
                                        batch_epoch,
                                        batch,
                                        current_epoch,
                                        &result,
                                        &inflight_account_counts,
                                        &mut latest_desired,
                                        &mut pending,
                                        &mut queued_accounts,
                                    );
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

                    // Drain finished worker tasks from `JoinSet` without blocking (P2-3).
                    while let Some(joined) = worker_set.try_join_next_with_id() {
                        match joined {
                            Ok((
                                task_id,
                                (
                                    peer_id,
                                    resp_epoch,
                                    dispatched_accts,
                                    outcome,
                                    worker_outcome,
                                    wms,
                                    vms,
                                ),
                            )) => {
                                let tracked =
                                    inflight_by_task.remove(&task_id).unwrap_or(dispatched_accts);
                                let apply_res = apply_early_worker_result(
                                    &peers,
                                    &writers,
                                    &mut result,
                                    &latest_desired,
                                    peer_id,
                                    resp_epoch,
                                    outcome,
                                    worker_outcome,
                                    wms,
                                    vms,
                                )
                                .await;
                                release_inflight_accounts(
                                    tracked,
                                    &mut inflight_account_counts,
                                    &queued_accounts,
                                    &mut latest_desired,
                                );
                                apply_res?;
                            }
                            Err(join_err) => {
                                if let Some(tracked) = inflight_by_task.remove(&join_err.id()) {
                                    release_inflight_accounts(
                                        tracked,
                                        &mut inflight_account_counts,
                                        &queued_accounts,
                                        &mut latest_desired,
                                    );
                                }
                                warn!(error = %join_err, "Early flat storage worker panicked/aborted; ignoring optional batch");
                            }
                        }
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
                        if pending.is_empty() {
                            oldest_pending_since = None;
                        } else if oldest_pending_since.is_none() {
                            oldest_pending_since = Some(Instant::now());
                        }
                        let ready_to_dispatch = pending.len() >= STORAGE_BATCH_SIZE
                            || oldest_pending_since
                                .is_some_and(|t| t.elapsed() >= Duration::from_millis(50));
                        if worker_set.len() < inflight_cap
                            && ready_to_dispatch
                            && let Ok(Some((peer_id, connection, permit, tuning, sched_guard))) =
                                peers.select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES).await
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
                                        let entry = inflight_account_counts.entry(acct).or_insert(0);
                                        *entry = entry.saturating_add(1);
                                        task_accts.push(acct);
                                    }
                                }
                                let state_root = current_pivot.state_root;
                                let dispatch_epoch = current_epoch;
                                let abort_handle = worker_set.spawn(async move {
                                    run_early_storage_batch(
                                        peer_id,
                                        connection,
                                        permit,
                                        sched_guard,
                                        tuning,
                                        state_root,
                                        dispatch_epoch,
                                        batch,
                                    )
                                    .await
                                });
                                inflight_by_task.insert(abort_handle.id(), task_accts);
                                continue;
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
                                &inflight_account_counts,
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
                                            &inflight_account_counts,
                                            &mut latest_desired,
                                            &mut oldest_pending_since,
                                        );
                                    }
                                    handle_enqueue_batch(
                                        batch_epoch,
                                        batch,
                                        current_epoch,
                                        &result,
                                        &inflight_account_counts,
                                        &mut latest_desired,
                                        &mut pending,
                                        &mut queued_accounts,
                                    );
                                }
                                None => {
                                    channel_closed = true;
                                    closed_at = Some(Instant::now());
                                }
                            }
                        }
                        maybe_joined = worker_set.join_next_with_id(), if !worker_set.is_empty() => {
                            if let Some(joined) = maybe_joined {
                                match joined {
                                    Ok((
                                        task_id,
                                        (
                                            peer_id,
                                            resp_epoch,
                                            dispatched_accts,
                                            outcome,
                                            worker_outcome,
                                            wms,
                                            vms,
                                        ),
                                    )) => {
                                        let tracked = inflight_by_task
                                            .remove(&task_id)
                                            .unwrap_or(dispatched_accts);
                                        let apply_res = apply_early_worker_result(
                                            &peers,
                                            &writers,
                                            &mut result,
                                            &latest_desired,
                                            peer_id,
                                            resp_epoch,
                                            outcome,
                                            worker_outcome,
                                            wms,
                                            vms,
                                        )
                                        .await;
                                        release_inflight_accounts(
                                            tracked,
                                            &mut inflight_account_counts,
                                            &queued_accounts,
                                            &mut latest_desired,
                                        );
                                        apply_res?;
                                    }
                                    Err(join_err) => {
                                        if let Some(tracked) = inflight_by_task.remove(&join_err.id()) {
                                            release_inflight_accounts(
                                                tracked,
                                                &mut inflight_account_counts,
                                                &queued_accounts,
                                                &mut latest_desired,
                                            );
                                        }
                                        warn!(error = %join_err, "Early flat storage worker panicked/aborted; ignoring optional batch");
                                    }
                                }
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
                writers.cancel_and_drain().await;
                return Ok(result);
            }
            let finish_res = writers.finish().await;
            loop_res?;
            let (disk_ms, _) = finish_res?;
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

type EarlyStorageBatchOutcome = Result<Vec<(Vec<H256>, H256, Arc<[(H256, U256)]>)>, ()>;
type EarlyStorageBatchMsg = (
    H256,
    u64,
    Vec<H256>,
    EarlyStorageBatchOutcome,
    WorkerOutcome,
    u64,
    u64,
);

#[allow(clippy::too_many_arguments)]
async fn apply_early_worker_result(
    peers: &PeerHandler,
    writers: &ParallelFlatStorageWriters,
    result: &mut EarlyStorageResult,
    latest_desired: &HashMap<H256, (u64, H256)>,
    peer_id: H256,
    resp_epoch: u64,
    outcome: EarlyStorageBatchOutcome,
    worker_outcome: WorkerOutcome,
    wms: u64,
    vms: u64,
) -> Result<(), SyncError> {
    result.stats.wait_peer_ms = result.stats.wait_peer_ms.saturating_add(wms);
    result.stats.verify_cpu_ms = result.stats.verify_cpu_ms.saturating_add(vms);
    let _ = record_worker_feedback(peers, peer_id, worker_outcome);
    if let Ok(completed_list) = outcome {
        for (owners, root, slots) in completed_list {
            let mut fresh_owners: Vec<H256> = Vec::new();
            let mut replace_owners: Vec<H256> = Vec::new();
            for acct in owners {
                // P2-2: Reject any response superseded by a newer desired `(epoch, root)`.
                if let Some(&(desired_ep, desired_root)) = latest_desired.get(&acct)
                    && (resp_epoch < desired_ep
                        || (resp_epoch == desired_ep && root != desired_root))
                {
                    continue;
                }
                if result.verified_roots.get(&acct) == Some(&root) {
                    continue;
                }
                if result.touched_accounts.contains(&acct) {
                    replace_owners.push(acct);
                } else {
                    fresh_owners.push(acct);
                }
            }
            let total_owners = fresh_owners.len().saturating_add(replace_owners.len());
            if total_owners == 0 {
                continue;
            }
            let n = slots.len();
            SNAP_TELEMETRY.record_storage_batch_verified(n, total_owners, 0);
            if !fresh_owners.is_empty() {
                for &acct in &fresh_owners {
                    result.touched_accounts.insert(acct);
                }
                writers
                    .push_shared_with_replace(&fresh_owners, Arc::clone(&slots), false)
                    .await?;
                for acct in fresh_owners {
                    result.verified_roots.insert(acct, root);
                }
            }
            if !replace_owners.is_empty() {
                for &acct in &replace_owners {
                    result.touched_accounts.insert(acct);
                }
                writers
                    .push_shared_with_replace(&replace_owners, slots, true)
                    .await?;
                for acct in replace_owners {
                    result.verified_roots.insert(acct, root);
                }
            }
            let n_u64 = u64::try_from(n).unwrap_or(u64::MAX);
            let owners_u64 = u64::try_from(total_owners).unwrap_or(u64::MAX);
            result.stats.slots_downloaded = result.stats.slots_downloaded.saturating_add(n_u64);
            result.stats.accounts_completed =
                result.stats.accounts_completed.saturating_add(owners_u64);
            METRICS.storage_leaves_downloaded.inc_by(n_u64);
        }
    }
    Ok(())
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
    batch: Vec<(H256, Vec<H256>)>,
) -> EarlyStorageBatchMsg {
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
        response_bytes: tuning.response_bytes,
    });

    let peer_t0 = Instant::now();
    let response = connection.outgoing_request(request, tuning.timeout).await;
    drop(permit);
    drop(sched_guard);
    let rtt = peer_t0.elapsed();
    let wait_ms = u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX);

    let verify_t0 = Instant::now();
    let (outcome, wire_bytes) = 'check: {
        let Ok(RLPxMessage::StorageRanges(StorageRanges { slots, proof, .. })) = response else {
            break 'check (Err(()), 0u64);
        };
        if slots.is_empty() || slots.len() > batch.len() {
            break 'check (Err(()), 0u64);
        }
        let wire_bytes =
            u64::try_from(slots.length().saturating_add(proof.length())).unwrap_or(u64::MAX);
        let proof_vecs = encodable_to_proof(&proof);
        let last_idx = slots.len().saturating_sub(1);
        let mut out = Vec::with_capacity(slots.len());
        for (i, acct_slots) in slots.into_iter().enumerate() {
            if acct_slots.is_empty() {
                break 'check (Err(()), 0u64);
            }
            let Some((root, owners)) = batch.get(i) else {
                break 'check (Err(()), 0u64);
            };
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
            match verify_range(*root, &H256::zero(), &keys, &vals, edge) {
                Ok(false) => {
                    // Complete verified storage for this contract (and any shared-root clones)!
                    let flat: Arc<[(H256, U256)]> = acct_slots
                        .into_iter()
                        .map(|s| (s.hash, s.data))
                        .collect::<Vec<_>>()
                        .into();
                    out.push((owners.clone(), *root, flat));
                }
                Ok(true) => {
                    // Partial large contract: leave for main storage downloader to split cleanly.
                    break;
                }
                Err(_) => break 'check (Err(()), 0u64),
            }
        }
        (Ok(out), wire_bytes)
    };
    let verify_elapsed = verify_t0.elapsed();
    SNAP_TELEMETRY.record_verify_cpu(verify_elapsed);
    let verify_ms = u64::try_from(verify_elapsed.as_millis()).unwrap_or(u64::MAX);
    let worker_outcome = match &outcome {
        Ok(_) => WorkerOutcome::Verified {
            verified_bytes: wire_bytes,
            rtt,
        },
        Err(()) => WorkerOutcome::TimeoutOrEmpty { rtt },
    };
    (
        peer_id,
        pivot_epoch,
        dispatched_accts,
        outcome,
        worker_outcome,
        wait_ms,
        verify_ms,
    )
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
        assert_eq!(early_storage_inflight_cap(7), 7);
        assert_eq!(early_storage_inflight_cap(10), 10);
        assert_eq!(early_storage_inflight_cap(16), 48);
        assert_eq!(early_storage_inflight_cap(64), 96);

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
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0], (c1, root_c));
        assert!(queued.contains(&c1));
        assert!(!queued.contains(&a1));
        assert!(!queued.contains(&a2));
        assert!(!queued.contains(&b1));
    }
}
