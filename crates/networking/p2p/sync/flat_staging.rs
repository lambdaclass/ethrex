//! Direct 16-shard sorted flat-state staging for EthrexDB Snap/1 sync.
//!
//! Replaces the throwaway RocksDB trie (`snap1_trie_scratch`) on the EthrexDB
//! (`is_inline_merkle_v2()`) path with append-only, sorted flat segment files
//! partitioned across 16 shards by the top nibble (`account_hash.0[0] >> 4`).
//!
//! Key properties:
//! - Zero RocksDB trie construction (~255 GiB Mainnet write-amp eliminated).
//! - 16 independent shard locks for lock-free cross-shard parallel writes.
//! - Crash-consistent generation manifest (`manifest.bin`) referencing the exact
//!   active segment set `(file_id, logical_seq)` per shard, synced in dependency
//!   order (segment `sync_data` + rename -> dir sync -> manifest `sync_data` +
//!   rename -> dir sync). Unreferenced/orphaned files are ignored on resume so
//!   failed unlinks can never resurrect tombstoned records.
//! - Size-tiered contiguous shard compaction keeping open FDs strictly bounded
//!   (`<= MAX_RUNS_PER_SHARD`) with O(log N) write amplification (no quadratic
//!   rewrite of accumulated shard data).
//! - Zero-seek monotonic `StagingSlotOpener` cursor for single-pass EthrexDB v6
//!   streaming bulk load (with `sparse_index` rewind for 2-pass >4,096-slot
//!   contracts).
//! - Parallel 16-shard streaming MPT hash index (`FlatAccountHashIndex` /
//!   `FlatStorageHashIndex`) with streaming dirty-subtree hashing (zero full
//!   state materialization) and streaming bounded-memory range deletions.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustc_hash::{FxHashMap, FxHashSet};

use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::AccountState;
use ethrex_common::{BigEndianHash, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::Store;
use ethrex_storage::api::{
    BuiltShard, BuiltShardSlotIter, BulkAccountIter, BulkSlotIter, FlatStateSlotOpener,
    ShardedBulkLoadSession, ShardedFlatStateSlotOpener, ShardedFlatStateSource,
    StagedInlineMerkleV2Pivot,
};
use ethrex_storage::error::StoreError;
use ethrex_trie::node::{BranchNode, ExtensionNode, LeafNode, Node};
use ethrex_trie::{Nibbles, NodeHash};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use tracing::{debug, error, info, warn};

use crate::snap::stall_probe::Wait;
use crate::sync::SyncError;
use crate::sync::verified_roots::VerifiedStorageRoots;

mod built_shards;

use built_shards::{
    AccountDigests, BuiltFrom, KEEP_STAGED_STORAGE_BYTES, NO_RECORD, ParkedSession, RecordHash,
    ReleaseRecord, StorageBase, create_released_dir, load_records,
};
pub use built_shards::{discard_unfinished_state_file, reclaim_unfinished_space};

/// Number of top-nibble shards (`0x0..=0xF`).
pub const SHARD_COUNT: usize = 16;

/// Subdirectory under `datadir` holding staged flat state for EthrexDB Snap/1.
pub const FLAT_STAGING_DIR_NAME: &str = "snap1_flat_staging";

/// Prefix for atomically retired staging directories queued for background deletion.
pub const FLAT_STAGING_DELETING_PREFIX: &str = "snap1_flat_staging.deleting.";

/// Returns `true` iff `name` matches the exact generated retired-staging trash directory grammar
/// `snap1_flat_staging.deleting.<pid>.<nanos>.<seq>` (three non-empty ASCII-digit segments).
/// Rejects arbitrary operator directories such as `snap1_flat_staging.deleting.backup`.
pub fn is_retired_staging_trash_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix(FLAT_STAGING_DELETING_PREFIX) else {
        return false;
    };
    let mut parts = suffix.split('.');
    let Some(pid) = parts.next() else {
        return false;
    };
    let Some(nanos) = parts.next() else {
        return false;
    };
    let Some(seq) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    [pid, nanos, seq]
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Limits concurrent background deletions of retired staging directories so live tip catchup
/// disk I/O stays polite even across back-to-back retries.
static ASYNC_STAGING_DELETE_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Monotonic sequence counter ensuring retired staging trash paths never collide within a process.
static ASYNC_STAGING_DELETE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Normalized paths of retired staging directories currently owned by an active deleter task or
/// sweep so concurrent sweeps never race in-flight background deletions.
static ACTIVE_TRASH_DELETIONS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct ActiveTrashDeletionGuard {
    key: PathBuf,
}

impl ActiveTrashDeletionGuard {
    fn normalized_key(parent: &Path, name: &std::ffi::OsStr) -> PathBuf {
        let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        canon_parent.join(name)
    }

    fn try_claim(parent: &Path, name: &std::ffi::OsStr) -> Option<Self> {
        let key = Self::normalized_key(parent, name);
        let inserted = {
            let mut guard = ACTIVE_TRASH_DELETIONS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(key.clone())
        };
        if inserted { Some(Self { key }) } else { None }
    }
}

impl Drop for ActiveTrashDeletionGuard {
    fn drop(&mut self) {
        let mut guard = ACTIVE_TRASH_DELETIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&self.key);
    }
}

fn remove_dir_all_cancellable(
    root: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> std::io::Result<bool> {
    ethrex_storage::remove_dir_all_cancellable_nofollow(root, || cancel.is_cancelled())
}

fn remove_trash_dir_logged(trash_dir: &Path, cancel: &tokio_util::sync::CancellationToken) -> bool {
    remove_trash_dir_logged_unless(trash_dir, || cancel.is_cancelled())
}

fn remove_trash_dir_logged_unless(trash_dir: &Path, is_cancelled: impl Fn() -> bool) -> bool {
    let t0 = Instant::now();
    match ethrex_storage::remove_dir_all_cancellable_nofollow(trash_dir, &is_cancelled) {
        Ok(true) => {
            info!(
                path = %trash_dir.display(),
                elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                "Removed retired snap1_flat_staging directory in background"
            );
            true
        }
        Ok(false) => {
            if is_cancelled() {
                info!(
                    path = %trash_dir.display(),
                    elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "Interrupted background snap1_flat_staging removal on shutdown (startup sweep will reclaim remainder)"
                );
            }
            false
        }
        Err(err) => {
            warn!(
                path = %trash_dir.display(),
                error = %err,
                "Failed to remove retired snap1_flat_staging directory"
            );
            false
        }
    }
}

/// The deletions of staging areas whose sync has ended well, which a node that stops waits for.
///
/// On Mainnet these are 130 GiB, and deleting them took 3 to 13 seconds. The log says by then that the
/// sync is complete. Giving up at once left all of it in the data directory until the next start.
pub(crate) struct FinishedSyncCleanup {
    running: AtomicUsize,
    /// When to give up, once the node stops.
    deadline: OnceLock<Instant>,
}

static FINISHED_SYNC_CLEANUP: FinishedSyncCleanup = FinishedSyncCleanup::new();

/// Gives the deletion of the last sync's temporary files, if one is running, until `deadline`. To be
/// called as soon as the node stops.
pub fn limit_finished_sync_cleanup(deadline: Instant) {
    FINISHED_SYNC_CLEANUP.limit(deadline);
}

/// Waits for that deletion until it ends or its limit is over. The node has to hold the lock on its
/// data directory meanwhile.
pub async fn wait_for_finished_sync_cleanup() {
    FINISHED_SYNC_CLEANUP.wait().await;
}

/// One deletion that is running, or about to.
struct RunningCleanup(&'static FinishedSyncCleanup);

impl Drop for RunningCleanup {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Fields are dropped in this order: whoever sees that nothing runs any more may claim the directory.
struct FinishedStaging {
    trash_dir: PathBuf,
    _active: ActiveTrashDeletionGuard,
    running: RunningCleanup,
}

impl FinishedSyncCleanup {
    const fn new() -> Self {
        Self {
            running: AtomicUsize::new(0),
            deadline: OnceLock::new(),
        }
    }

    fn limit(&self, deadline: Instant) {
        // The first one counts.
        let _ = self.deadline.set(deadline);
    }

    fn give_up(&self) -> bool {
        self.deadline.get().is_some_and(|at| Instant::now() >= *at)
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire) > 0
    }

    /// Looks now and then rather than being told, so that nothing but the timer can hold it up: neither
    /// a file system that does not answer nor busy threads. Without a limit it does not wait.
    async fn wait(&self) {
        while self.is_running() && self.deadline.get().is_some() && !self.give_up() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn reserve(&'static self) -> RunningCleanup {
        self.running.fetch_add(1, Ordering::AcqRel);
        RunningCleanup(self)
    }
}

impl FinishedStaging {
    /// Deletes on a thread of its own, which no stopping runtime drops or waits for. If there is no
    /// thread, the next start of the node deletes the directory.
    fn delete(self) {
        let path = self.trash_dir.clone();
        let thread = std::thread::Builder::new().name("staging-cleanup".into());
        let started = thread.spawn(move || {
            // All of it: a closure takes only the fields it uses, and the others would be dropped as soon
            // as the thread has started.
            let this = self;
            let cleanup = this.running.0;
            remove_trash_dir_logged_unless(&this.trash_dir, || cleanup.give_up());
        });
        if let Err(err) = started {
            warn!(
                path = %path.display(),
                error = %err,
                "No thread to delete the temporary files of the snap sync. The next start deletes them"
            );
        }
    }
}

/// Atomically renames `dir` (`snap1_flat_staging`) to a uniquely named sibling
/// `snap1_flat_staging.deleting.<pid>.<nanos>.<seq>` directory and returns its path + active
/// ownership guard for bounded background deletion. Falls back to synchronous `remove_dir_all`
/// if `rename` fails, and propagates operational metadata errors instead of treating them as
/// absence.
fn retire_staging_dir_to_trash(
    dir: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<(PathBuf, ActiveTrashDeletionGuard)>, SyncError> {
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(io_err(format!(
                "stat flat staging dir {}: {err}",
                dir.display()
            )));
        }
    }
    let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        if let Err(err) = remove_dir_all_cancellable(dir, cancel)
            && err.kind() != ErrorKind::NotFound
        {
            return Err(io_err(format!("remove flat staging dir: {err}")));
        }
        return Ok(None);
    };

    let seq = ASYNC_STAGING_DELETE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let trash_name = format!("{FLAT_STAGING_DELETING_PREFIX}{pid}.{nanos}.{seq}");
    let trash_dir = parent.join(&trash_name);
    let Some(active_guard) =
        ActiveTrashDeletionGuard::try_claim(parent, std::ffi::OsStr::new(&trash_name))
    else {
        if let Err(err) = remove_dir_all_cancellable(dir, cancel)
            && err.kind() != ErrorKind::NotFound
        {
            return Err(io_err(format!("remove flat staging dir: {err}")));
        }
        return Ok(None);
    };

    match fs::rename(dir, &trash_dir) {
        Ok(()) => {
            if let Err(err) = sync_dir(parent) {
                warn!(
                    path = %parent.display(),
                    error = %err,
                    "Failed to fsync parent dir after retiring snap1_flat_staging"
                );
            }
            Ok(Some((trash_dir, active_guard)))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            drop(active_guard);
            Ok(None)
        }
        Err(err) => {
            drop(active_guard);
            warn!(
                src = %dir.display(),
                dst = %trash_dir.display(),
                error = %err,
                "Failed to atomically rename snap1_flat_staging for async deletion; falling back to cancellable no-follow removal"
            );
            if let Err(rm_err) = remove_dir_all_cancellable(dir, cancel)
                && rm_err.kind() != ErrorKind::NotFound
            {
                return Err(io_err(format!("remove flat staging dir: {rm_err}")));
            }
            Ok(None)
        }
    }
}

fn spawn_delete_retired_staging_dir_on(
    rt: &tokio::runtime::Handle,
    trash_dir: PathBuf,
    active_guard: ActiveTrashDeletionGuard,
    cancel: tokio_util::sync::CancellationToken,
) {
    rt.spawn(async move {
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            res = ASYNC_STAGING_DELETE_SEM.acquire() => {
                match res {
                    Ok(permit) => permit,
                    Err(_) => return,
                }
            }
        };
        let _ = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _active = active_guard;
            let _ = remove_trash_dir_logged(&trash_dir, &cancel);
        })
        .await;
    });
}

/// Synchronously sweeps any stale `snap1_flat_staging.deleting.<pid>.<nanos>.<seq>` directories
/// under `datadir` left behind by a prior crash, skipping directories currently owned by an
/// in-process background deletion task, ignoring non-directory entries (including symlinks),
/// and ignoring malformed names that do not match [`is_retired_staging_trash_name`].
#[cfg(test)]
pub fn sweep_stale_deleting_staging_dirs_sync(datadir: &Path) -> usize {
    sweep_stale_deleting_staging_dirs_cancellable(
        datadir,
        &tokio_util::sync::CancellationToken::new(),
    )
}

fn sweep_stale_deleting_staging_dirs_cancellable(
    datadir: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> usize {
    if cancel.is_cancelled() {
        return 0;
    }
    let mut entries = match fs::read_dir(datadir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::NotFound => return 0,
        Err(err) => {
            warn!(
                path = %datadir.display(),
                error = %err,
                "Failed to read datadir while sweeping stale snap1_flat_staging.deleting.* dirs"
            );
            return 0;
        }
    };
    let mut swept = 0usize;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let Some(entry_res) = entries.next() else {
            break;
        };
        let Ok(entry) = entry_res else {
            continue;
        };
        if cancel.is_cancelled() {
            break;
        }
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !is_retired_staging_trash_name(name_str) {
            continue;
        }
        // `file_type()` does NOT follow symlinks, so a rogue symlink can never be recursively deleted.
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let Some(_claim) = ActiveTrashDeletionGuard::try_claim(datadir, &file_name) else {
            continue;
        };
        if remove_trash_dir_logged(&entry.path(), cancel) {
            swept = swept.saturating_add(1);
        }
    }
    swept
}

/// Spawns a bounded, shutdown-cancellable background sweep of any crash-leftover
/// `snap1_flat_staging.deleting.<pid>.<nanos>.<seq>` directories under `datadir` without
/// blocking node startup or delaying graceful shutdown.
pub fn spawn_sweep_stale_deleting_staging_dirs(
    datadir: PathBuf,
    cancel: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            res = ASYNC_STAGING_DELETE_SEM.acquire() => {
                match res {
                    Ok(permit) => permit,
                    Err(_) => return,
                }
            }
        };
        let _ = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _ = sweep_stale_deleting_staging_dirs_cancellable(&datadir, &cancel);
        })
        .await;
    });
}

/// Atomically retires a superseded `snap1_flat_staging` directory under the cycle barrier and
/// schedules deletion on a bounded, shutdown-cancellable background task from inside the blocking
/// retirement step so external future cancellation can never orphan a successfully renamed trash
/// directory and SIGTERM never blocks Tokio runtime shutdown.
pub async fn retire_and_delete_staging_dir_async(
    staging_dir: PathBuf,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), SyncError> {
    let barrier = crate::sync::snap_cycle_barrier(staging_dir.parent().unwrap_or(&staging_dir));
    let destroy_guard = barrier.read_owned().await;
    let rt = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        let _guard = destroy_guard;
        if let Some((trash_dir, active_guard)) = retire_staging_dir_to_trash(&staging_dir, &cancel)?
        {
            spawn_delete_retired_staging_dir_on(&rt, trash_dir, active_guard, cancel);
        }
        Ok(())
    })
    .await??;
    Ok(())
}

/// In-memory sparse index stride for account runs (smaller stride = faster range seeks).
const ACCOUNT_SPARSE_INDEX_STRIDE: usize = 256;

/// In-memory sparse index stride for storage runs.
const STORAGE_SPARSE_INDEX_STRIDE: usize = 1024;

/// Maximum uncompacted sorted runs allowed per account shard, and per byte-shard of storage, before
/// triggering size-tiered compaction (`48` gives plenty of headroom across logarithmic power-of-8 tiers so
/// heavy mega-contract shards never fall into quadratic tail-merging).
const MAX_RUNS_PER_SHARD: usize = 48;

/// [`MAX_RUNS_PER_SHARD`] of storage where file descriptors are plentiful.
///
/// A Mainnet byte-shard gets about 35 runs of up to 20 MB, and one with a giant contract up to 400. With
/// this limit only the latter are merged now and then. A lower one has them rewritten several times, which
/// blocks the writer of the shard for up to 25 seconds each time.
const MANY_STORAGE_RUNS_PER_SHARD: usize = 256;

/// `RLIMIT_NOFILE` from which [`MANY_STORAGE_RUNS_PER_SHARD`] applies. Builders, healing and writers
/// open at most about 17,000 run files together then.
const MANY_STORAGE_RUNS_MIN_NOFILE: u64 = 65_536;

fn storage_run_limit(soft_nofile: Option<u64>) -> usize {
    if soft_nofile.is_some_and(|limit| limit >= MANY_STORAGE_RUNS_MIN_NOFILE) {
        MANY_STORAGE_RUNS_PER_SHARD
    } else {
        MAX_RUNS_PER_SHARD
    }
}

/// Maximum runs per shard retained right before 16-shard parallel EthrexDB v6 bulk ingestion
/// (`16 shards × (16 account + 16 storage) = 512` max reader FDs, safely under `ulimit -n 1024`
/// while keeping `StagingSlotOpener` heap fan-in shallow).
const MAX_INGEST_RUNS_PER_SHARD: usize = 16;

/// Hard FD safety ceiling for runs per shard during healing before forcing heavy compaction.
pub(crate) const MAX_HEALING_RUNS_PER_SHARD: usize = 64;

/// Maximum account shards scanned concurrently during parallel account hash-index build/refresh
/// and resume scans (dynamically clamped by `adaptive_shard_wave_width` under low `RLIMIT_NOFILE`
/// such as `ulimit -n 1024`, while scanning all 16 shards in one wave on high-FD hosts).
pub(crate) const MAX_PARALLEL_ACCOUNT_SCAN_SHARDS: usize = 16;

/// Maximum individual run size compacted inline during healing overlay flushes so tiny
/// healing writes never stall behind multi-GiB shard rewrites.
const HEALING_SMALL_RUN_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Minimum contiguous runs merged during a size-tiered compaction step.
const TIER_COMPACT_MIN_RUNS: usize = 4;

/// Maximum contiguous runs merged in a single compaction step (bounds compaction latency).
const MAX_COMPACT_FAN_IN: usize = 8;

/// Baseline open unsynced segment file descriptors retained per shard on low-FD environments
/// (`ulimit -n < 8192`, bounding total unsynced FDs to `<= 32 * 8 = 256`).
const MAX_UNSYNCED_FDS_PER_SHARD: usize = 8;

/// Whether live open-FD enumeration (`/proc/self/fd`) is supported on this platform.
const FD_PROBE_SUPPORTED: bool = cfg!(target_os = "linux");

/// Compute the per-shard unsynced segment FD cap from live `RLIMIT_NOFILE` headroom
/// (`soft_limit - open_fds`).
///
/// When `soft_limit >= 8,192` and at least `4,096` free FDs remain available for RocksDB, P2P
/// sockets, EthrexDB, and compaction bursts, allows holding up to `MAX_RUNS_PER_SHARD` (`48`)
/// original writing FDs per shard (`<= 1,536` FDs across 32 shards), eliminating thousands of
/// mid-download `fdatasync()` barriers while still checking every surviving segment's original
/// writing FD (`errseq_t`) in parallel during `commit_manifest()`. If free FD headroom shrinks
/// below the safety reserve — or if `/proc/self/limits` or `/proc/self/fd` probing fails on Linux
/// (which can itself signal `EMFILE`) — tightens immediately down to `0..=8` and triggers a
/// cross-shard drain BEFORE creating new segments or opening compaction inputs.
#[inline]
fn unsynced_fd_cap_for_headroom(
    soft_limit: Option<u64>,
    open_fds: Option<u64>,
    fd_probe_supported: bool,
) -> usize {
    const HIGH_FD_RESERVE: u64 = 4_096;
    const CRITICAL_FD_FLOOR: u64 = 1_024;
    const LOW_LIMIT_FD_FLOOR: u64 = 512;

    match (soft_limit, open_fds) {
        (Some(soft), Some(open)) => {
            let available = soft.saturating_sub(open);
            if soft >= 8_192 {
                if available >= HIGH_FD_RESERVE {
                    MAX_RUNS_PER_SHARD
                } else if available < CRITICAL_FD_FLOOR {
                    0
                } else {
                    usize::try_from(available / 256)
                        .unwrap_or(MAX_UNSYNCED_FDS_PER_SHARD)
                        .min(MAX_UNSYNCED_FDS_PER_SHARD)
                }
            } else if available < LOW_LIMIT_FD_FLOOR {
                0
            } else {
                MAX_UNSYNCED_FDS_PER_SHARD
            }
        }
        _ => {
            if fd_probe_supported {
                // On Linux, failing to open `/proc/self/limits` or `/proc/self/fd` can mean
                // `EMFILE`: drain immediately.
                0
            } else {
                MAX_UNSYNCED_FDS_PER_SHARD
            }
        }
    }
}

/// Flush in-memory healing overlay to a disk segment once it grows past this many entries.
const ACCOUNT_OVERLAY_FLUSH_LIMIT: usize = 200_000;
/// Flush per-shard in-memory storage overlay once it reaches 16,384 entries (~2.8 MiB worst-case
/// including BTreeMap node overhead), keeping 4 concurrent replacement tombstone scans `<= 12 MiB`.
const STORAGE_OVERLAY_FLUSH_LIMIT: usize = 16_384;
/// Bounded per-shard flush limit for [`StorageHealWriteBatch`] so giant range deletions stay
/// compact in RAM (~2.5 MiB/shard cap) while normal healing responses still flush once.
const STORAGE_HEAL_BATCH_FLUSH_LIMIT: usize = 32_768;

/// Bounded chunk size for streaming range deletions so tombstones never spike RAM.
const DELETE_STREAM_BATCH_SIZE: usize = 4_096;

/// Default depth for the in-memory account MPT hash cache (depth 5 = 1,048,576 buckets ≈ 37 MiB).
pub const ACCOUNT_HASH_CACHE_DEPTH: usize = 5;

/// Default depth for per-contract storage MPT hash cache during storage healing.
pub const STORAGE_HASH_CACHE_DEPTH: usize = 4;

const ACCOUNT_SEG_MAGIC: &[u8; 8] = b"EXFLATAC";
const STORAGE_SEG_MAGIC: &[u8; 8] = b"EXFLATST";
const MANIFEST_MAGIC: &[u8; 8] = b"EXFLATM2";
const MANIFEST_VERSION_V2: u32 = 2;
/// Without the release records, and with files of several byte-shards.
const MANIFEST_VERSION_V3: u32 = 3;
const MANIFEST_VERSION: u32 = 4;
const SEG_END_MAGIC: &[u8; 8] = b"EXFLATND";
const ACCOUNT_SEG_VERSION_V2: u32 = 2;
const ACCOUNT_SEG_VERSION_V3: u32 = 3;
const STORAGE_SEG_VERSION_V2: u32 = 2;
const STORAGE_SEG_VERSION_V3: u32 = 3;
const STORAGE_V3_SAME_ACCOUNT_BIT: u8 = 0x80;
const STORAGE_V3_RESERVED_BIT: u8 = 0x40;
const STORAGE_V3_VLEN_MASK: u8 = 0x3f;
/// Tag bits of a live account of an [`ACCOUNT_SEG_VERSION_V3`] segment. The high four bits are the
/// length of the nonce. Version 2 has the tag 1 for a live account, and both have 0 for a tombstone, so
/// each record says itself how to read it.
const ACCOUNT_V3_LIVE_BIT: u8 = 0x08;
const ACCOUNT_V3_CODE_BIT: u8 = 0x04;
const ACCOUNT_V3_STORAGE_BIT: u8 = 0x02;
const ACCOUNT_V3_RESERVED_BIT: u8 = 0x01;
/// Tag, length of the balance, key, nonce, balance, storage root and code hash.
const MAX_ACCOUNT_V3_RECORD_LEN: usize = 2 + 32 + 8 + 32 + 32 + 32;
const SEG_HEADER_LEN: u64 = 12;
const SEG_FOOTER_LEN: u64 = 16;

const IO_BUF_CAPACITY: usize = 128 * 1024;
/// Total combined account + storage `BufReader` memory budget per parallel bulk-ingestion worker
/// (`8 MiB`/worker -> `<= 128 MiB` strict ceiling across all 16 concurrent EthrexDB v6 bulk
/// workers regardless of whether a shard has 4 runs or 64 account + 64 storage runs).
const BULK_WORKER_READ_BUF_BUDGET: usize = 8 * 1024 * 1024;
const MIN_BULK_READ_IO_BUF_CAPACITY: usize = 32 * 1024;
const MAX_BULK_READ_IO_BUF_CAPACITY: usize = 128 * 1024;
/// Seek-friendly per-run `BufReader` ceiling for `OpenStorageRun` (`64 KiB`): avoids 8× read
/// amplification on Pass 2a/2b random seeks across storage runs while still buffering same-bucket
/// rewinds in RAM via `BufReader::seek_relative`.
const STORAGE_RUN_SEEK_READ_BUF_CAPACITY: usize = 64 * 1024;
const WRITE_IO_BUF_CAPACITY: usize = 1024 * 1024;
const RANGE_READ_BUF_CAPACITY: usize = 16 * 1024;

/// Max merged slots cached between Pass 2a and Pass 2b on a single bulk-load worker (~8 MiB/worker).
const REWIND_SLOT_CACHE_CAP: usize = 131_072;

/// Compute per-run `BufReader` capacity from the fixed per-worker budget
/// (`BULK_WORKER_READ_BUF_BUDGET = 8 MiB`) given the worker's combined open account + storage run
/// count. Sequential account shards (`<= 64` combined runs) get up to `128 KiB`; dense shards (up
/// to `64 + 64 = 128` runs) scale smoothly down to `64 KiB` so aggregate bulk-reader buffers
/// NEVER exceed `128 MiB` across all 16 workers. With [`MANY_STORAGE_RUNS_PER_SHARD`] the minimum
/// per run makes that up to 10 MiB per worker.
#[inline]
fn bulk_read_buf_capacity_for_runs(combined_open_runs: usize) -> usize {
    BULK_WORKER_READ_BUF_BUDGET
        .checked_div(combined_open_runs.max(1))
        .unwrap_or(MAX_BULK_READ_IO_BUF_CAPACITY)
        .clamp(MIN_BULK_READ_IO_BUF_CAPACITY, MAX_BULK_READ_IO_BUF_CAPACITY)
}

/// Seek-friendly `BufReader` capacity for `OpenStorageRun`, capped at `64 KiB` to eliminate
/// large-buffer discard/refill amplification during Pass 2a/2b random seeks.
#[inline]
fn bulk_storage_read_buf_capacity_for_runs(combined_open_runs: usize) -> usize {
    bulk_read_buf_capacity_for_runs(combined_open_runs).min(STORAGE_RUN_SEEK_READ_BUF_CAPACITY)
}

/// Safety cap for per-D3-bucket exact run-offset memo entries in `ActiveShardCursor`.
const BUCKET_OFFSET_MEMO_CAP: usize = 32_768;

/// Per-bucket capacity of [`VerifiedCodeSet`] (16 * 262,144 = 4,194,304 unique code hashes ≈ 128 MiB).
const VERIFIED_CODE_PER_BUCKET_CAP: usize = 262_144;

/// Bounded 16-way sharded set of `code_hash` values already verified present in `Store`.
///
/// Partitioned by `code_hash.0[0] >> 4` for lock-free cross-shard scalability across 16 workers.
/// Only hashes positively confirmed via `store.has_account_code(h) == Ok(true)` should ever be
/// inserted, guaranteeing 100% bytecode completeness without repeated RocksDB / CodeSlab lookups.
pub struct VerifiedCodeSet {
    buckets: [RwLock<FxHashSet<H256>>; SHARD_COUNT],
    per_bucket_cap: usize,
}

impl Default for VerifiedCodeSet {
    fn default() -> Self {
        Self::new()
    }
}

impl VerifiedCodeSet {
    pub fn new() -> Self {
        Self::with_per_bucket_cap(VERIFIED_CODE_PER_BUCKET_CAP)
    }

    pub fn with_per_bucket_cap(per_bucket_cap: usize) -> Self {
        Self {
            buckets: std::array::from_fn(|_| RwLock::new(FxHashSet::default())),
            per_bucket_cap,
        }
    }

    #[inline]
    pub fn contains(&self, code_hash: &H256) -> bool {
        let idx = usize::from(code_hash.0[0] >> 4);
        self.buckets
            .get(idx)
            .and_then(|bucket| bucket.read().ok().map(|g| g.contains(code_hash)))
            .unwrap_or(false)
    }

    #[inline]
    pub fn insert(&self, code_hash: H256) {
        let idx = usize::from(code_hash.0[0] >> 4);
        if let Some(bucket) = self.buckets.get(idx)
            && let Ok(mut g) = bucket.write()
            && g.len() < self.per_bucket_cap
        {
            g.insert(code_hash);
        }
    }
}

/// Strict leaf mutex serializing `/proc/self/limits` and `/proc/self/fd` probes across all
/// threads so concurrent callers never open `N` simultaneous probe descriptors (which could
/// inflate each other's FD counts or exhaust tight `RLIMIT_NOFILE`).
#[cfg(target_os = "linux")]
static FD_PROBE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(target_os = "linux")]
fn read_nofile_soft_limit_locked() -> Option<u64> {
    if let Ok(contents) = std::fs::read_to_string("/proc/self/limits") {
        for line in contents.lines() {
            if let Some(rest) = line.strip_prefix("Max open files")
                && let Some(soft_str) = rest.split_whitespace().next()
            {
                if soft_str == "unlimited" {
                    return Some(u64::MAX);
                }
                if let Ok(limit) = soft_str.parse::<u64>() {
                    return Some(limit);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_open_fd_count_locked() -> Option<u64> {
    std::fs::read_dir("/proc/self/fd")
        .ok()
        .and_then(|mut iter| {
            iter.try_fold(0u64, |acc, entry| entry.ok().map(|_| acc.saturating_add(1)))
        })
        .map(|n| n.saturating_sub(1))
}

/// Read the current process's soft `RLIMIT_NOFILE` limit without `unsafe` under [`FD_PROBE_LOCK`].
/// Returns `None` on non-Linux or if `/proc/self/limits` cannot be opened/parsed (avoiding any
/// silent `1024` fallback on Linux that could overestimate a genuinely lower limit or mask `EMFILE`).
pub(crate) fn process_nofile_soft_limit() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let _probe_guard = FD_PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        read_nofile_soft_limit_locked()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Count currently open file descriptors for this process without `unsafe` under [`FD_PROBE_LOCK`].
/// Returns `None` on non-Linux or if `/proc/self/fd` cannot be opened or enumerated completely.
#[cfg(test)]
fn process_open_fd_count() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let _probe_guard = FD_PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        read_open_fd_count_locked()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Atomically sample `(soft_nofile_limit, open_fd_count)` sequentially under [`FD_PROBE_LOCK`] so
/// neither `/proc/self/limits` nor `/proc/self/fd` ever overlaps another probe in the process.
fn probe_fd_limits_atomic() -> (Option<u64>, Option<u64>) {
    #[cfg(target_os = "linux")]
    {
        let _probe_guard = FD_PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let soft = read_nofile_soft_limit_locked();
        let open = read_open_fd_count_locked();
        (soft, open)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (None, None)
    }
}

/// Compute effective remaining transient FD headroom for [`SnapFlatStaging::reserve_fds`].
///
/// - When `fd_probe_supported == true` (Linux): requires BOTH `soft_limit` and `open_fds` to be
///   known (`Some`), subtracting kernel slack (`16` when `soft_limit >= 512`, else `4`) and
///   currently `reserved_fds`. Returns `None` if either probe failed.
/// - When `fd_probe_supported == false` (non-Linux without `/proc/self/fd`): uses a conservative
///   fallback limit (`soft_limit.unwrap_or(1024)`), reserves `512` FDs for sockets/DB/runtime, and
///   subtracts `retained_unsynced_fds`, tracked `open_reader_fds`, and `reserved_fds`.
#[inline]
fn compute_effective_fd_headroom(
    soft_limit: Option<u64>,
    open_fds: Option<u64>,
    fd_probe_supported: bool,
    reserved_fds: usize,
    retained_unsynced_fds: usize,
    open_reader_fds: usize,
) -> Option<usize> {
    if fd_probe_supported {
        let soft = soft_limit?;
        let open = open_fds?;
        let slack = if soft >= 512 { 16u64 } else { 4u64 };
        let available = soft.saturating_sub(open).saturating_sub(slack);
        Some(
            usize::try_from(available)
                .unwrap_or(usize::MAX)
                .saturating_sub(reserved_fds),
        )
    } else {
        const NON_LINUX_FALLBACK_SOFT_LIMIT: u64 = 1_024;
        const NON_LINUX_EXTERNAL_FD_RESERVE: u64 = 512;
        let soft = soft_limit.unwrap_or(NON_LINUX_FALLBACK_SOFT_LIMIT);
        let staging_budget = usize::try_from(soft.saturating_sub(NON_LINUX_EXTERNAL_FD_RESERVE))
            .unwrap_or(usize::MAX);
        Some(
            staging_budget
                .saturating_sub(retained_unsynced_fds)
                .saturating_sub(open_reader_fds)
                .saturating_sub(reserved_fds),
        )
    }
}

/// Compute a headroom-aware parallel shard wave width (`1..=max_width`) without needing a
/// `SnapFlatStaging` instance (used during checkpoint resume in `open_from_manifest`).
#[inline]
fn headroom_shard_wave_width(fds_per_shard: usize, max_width: usize) -> usize {
    let per_shard = fds_per_shard.max(1);
    let cap = max_width.max(1);
    let (soft_limit, open_fds) = probe_fd_limits_atomic();
    compute_effective_fd_headroom(soft_limit, open_fds, FD_PROBE_SUPPORTED, 0, 0, 0)
        .map_or(1, |avail| {
            avail.checked_div(per_shard).unwrap_or(1).clamp(1, cap)
        })
}

/// Compute the maximum runs per shard allowed for EthrexDB v6 parallel bulk ingestion from the
/// process's *available* file descriptor headroom (`soft_limit - currently_open_fds`), reserving
/// 4,352 FDs for RocksDB (`max_open_files = -1`), P2P sockets, EthrexDB, and retained unsynced FDs.
///
/// Worst-case simultaneous staging readers across `max_workers` parallel EthrexDB bulk workers is
/// `max_workers * (account_runs + storage_runs) <= (2 * max_workers) * limit`.
#[cfg(test)]
fn compute_ingest_run_limit(
    soft_limit: Option<u64>,
    open_fds: Option<u64>,
    fd_probe_supported: bool,
) -> Option<usize> {
    compute_ingest_run_limit_for_workers(soft_limit, open_fds, fd_probe_supported, 16)
}

fn compute_ingest_run_limit_for_workers(
    soft_limit: Option<u64>,
    open_fds: Option<u64>,
    fd_probe_supported: bool,
    max_workers: usize,
) -> Option<usize> {
    const FD_SAFETY_RESERVE: u64 = 4_096 + 256;
    let readers_per_run_slot = u64::try_from(max_workers.max(1).saturating_mul(2)).unwrap_or(64);
    const MIN_INGEST_FD_HEADROOM: u64 = 128; // >= 1-worker staging readers + runtime slack

    match (soft_limit, open_fds) {
        (Some(soft), Some(open)) => {
            let available = soft.saturating_sub(open);
            if available < MIN_INGEST_FD_HEADROOM {
                return None;
            }
            let reader_budget = available.saturating_sub(FD_SAFETY_RESERVE);
            let max_runs =
                usize::try_from(reader_budget.checked_div(readers_per_run_slot).unwrap_or(0))
                    .unwrap_or(MAX_HEALING_RUNS_PER_SHARD);
            let healing_run_limit = storage_run_limit(Some(soft))
                .saturating_add(MAX_HEALING_RUNS_PER_SHARD - MAX_RUNS_PER_SHARD);
            Some(max_runs.clamp(1, healing_run_limit))
        }
        (soft_opt, None) => {
            if fd_probe_supported {
                // On Linux, failing to open `/proc/self/limits` or `/proc/self/fd` can itself
                // signal `EMFILE`; refuse to guess so ingestion fails explicitly instead.
                return None;
            }
            let soft = soft_opt.unwrap_or(1_024);
            if soft < MIN_INGEST_FD_HEADROOM {
                return None;
            }
            let reader_budget = soft.saturating_sub(FD_SAFETY_RESERVE);
            let max_runs =
                usize::try_from(reader_budget.checked_div(readers_per_run_slot).unwrap_or(0))
                    .unwrap_or(MAX_INGEST_RUNS_PER_SHARD);
            Some(max_runs.clamp(1, MAX_INGEST_RUNS_PER_SHARD))
        }
        (None, Some(_)) => None,
    }
}

/// Partition shard index (`0..16`) for an account hash, keyed by top nibble.
#[inline]
pub fn shard_for_account(account_hash: H256) -> usize {
    usize::from(account_hash.0[0] >> 4)
}

/// Convert a nibble prefix (`len <= 64`) into the inclusive `[lo, hi]` `H256` key range.
pub fn nibble_prefix_range(prefix: &Nibbles) -> (H256, H256) {
    let mut lo = [0x00u8; 32];
    let mut hi = [0xffu8; 32];
    let raw = prefix.as_ref();
    let len = raw.len().min(64);
    for (i, &nibble) in raw.iter().take(len).enumerate() {
        let byte_idx = i / 2;
        if let (Some(lo_b), Some(hi_b)) = (lo.get_mut(byte_idx), hi.get_mut(byte_idx)) {
            if i % 2 == 0 {
                *lo_b = (*lo_b & 0x0f) | (nibble << 4);
                *hi_b = (*hi_b & 0x0f) | (nibble << 4);
            } else {
                *lo_b = (*lo_b & 0xf0) | (nibble & 0x0f);
                *hi_b = (*hi_b & 0xf0) | (nibble & 0x0f);
            }
        }
    }
    (H256(lo), H256(hi))
}

/// Outcome of deadline-bounded per-contract storage hash index construction (P1-6).
pub enum StorageIndexBuildOutcome {
    Ready(H256, FlatStorageHashIndex),
    /// Per-wave preparation budget elapsed while indexing this contract; dispatch already-ready work!
    PrepBudgetExceeded,
    /// Pivot staleness deadline elapsed.
    Stale,
}

/// Persisted resumable progress restored from a verified `manifest.bin`.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct StagingProgress {
    pub genesis_hash: H256,
    pub accounts_complete: bool,
    pub pivot_number: u64,
    pub pivot_hash: H256,
    pub pivot_state_root: H256,
    /// Accounts whose full storage has been cryptographically verified for the recorded `storage_root`.
    pub verified_storage_roots: VerifiedStorageRoots,
}

#[derive(Clone, Copy)]
struct ManifestRunRef {
    file_id: u64,
    seq: u64,
    /// Only of storage, and only since version 4.
    byte_shard: Option<u8>,
    content_sha256: [u8; 32],
}

struct LoadedManifest {
    progress: StagingProgress,
    /// The release record of each byte-shard, see [`built_shards`]. Empty before version 4.
    released: Vec<RecordHash>,
    account_runs: [Vec<ManifestRunRef>; SHARD_COUNT],
    storage_runs: [Vec<ManifestRunRef>; SHARD_COUNT],
}

enum ManifestLoadOutcome {
    Missing,
    Corrupt(String),
    Loaded(Box<LoadedManifest>),
}

#[derive(Debug, Clone)]
struct AccountRunMeta {
    /// Unique monotonic file identifier (`run_{file_id:06}.seg`).
    file_id: u64,
    /// Logical merge-priority sequence number (higher wins on duplicate keys).
    seq: u64,
    path: PathBuf,
    size_bytes: u64,
    min_key: H256,
    max_key: H256,
    sparse_index: Arc<[(H256, u64)]>,
    /// Full-file SHA-256 digest computed while writing or resume-indexing this segment
    /// (verified end-to-end when compacting runs without intermediate `sync_data()`).
    content_sha256: [u8; 32],
    /// Original writing file descriptor held until `sync_data()` completes so Linux VFS
    /// asynchronous writeback errors (`errseq_t`) can never be lost by closing & reopening.
    pending_sync_file: Option<Arc<PendingSyncFile>>,
}

/// Compact 4 KiB (`32,768`-bit, `k = 3`) per-run in-memory Bloom filter keyed by `account_hash`.
///
/// Built inline during segment write and resume recovery for runs containing `<= 8,192` distinct
/// accounts (dropping cleanly to `None` on denser compacted runs so it never saturates). Lets
/// single-account storage lookups during Delta Storage Healing and replacement tombstoning skip
/// `95%+` of non-matching disk runs in ~3 ns with ZERO disk seeks or file reads.
const ACCOUNT_BLOOM_WORDS: usize = 512;
const ACCOUNT_BLOOM_BIT_MASK: u16 = 0x7fff; // 32,768 bits = 512 * 64
const ACCOUNT_BLOOM_MAX_DISTINCT_ACCOUNTS: usize = 8_192;

#[derive(Clone)]
struct AccountBloom {
    bits: Box<[u64; ACCOUNT_BLOOM_WORDS]>,
}

impl std::fmt::Debug for AccountBloom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountBloom")
            .field("bits", &(ACCOUNT_BLOOM_WORDS.saturating_mul(64)))
            .finish()
    }
}

impl AccountBloom {
    fn new() -> Self {
        Self {
            bits: Box::new([0u64; ACCOUNT_BLOOM_WORDS]),
        }
    }

    #[inline]
    fn bit_positions(account_hash: H256) -> [u16; 3] {
        let b = &account_hash.0;
        // Skip `b[0]` because every account in a shard shares the top nibble of `b[0]`.
        [
            u16::from_le_bytes([b[1], b[2]]) & ACCOUNT_BLOOM_BIT_MASK,
            u16::from_le_bytes([b[3], b[4]]) & ACCOUNT_BLOOM_BIT_MASK,
            u16::from_le_bytes([b[5], b[6]]) & ACCOUNT_BLOOM_BIT_MASK,
        ]
    }

    #[inline]
    fn insert(&mut self, account_hash: H256) {
        for pos in Self::bit_positions(account_hash) {
            let word_idx = usize::from(pos >> 6);
            let bit_mask = 1u64 << (pos & 63);
            if let Some(word) = self.bits.get_mut(word_idx) {
                *word |= bit_mask;
            }
        }
    }

    #[inline]
    fn may_contain(&self, account_hash: H256) -> bool {
        for pos in Self::bit_positions(account_hash) {
            let word_idx = usize::from(pos >> 6);
            let bit_mask = 1u64 << (pos & 63);
            if self
                .bits
                .get(word_idx)
                .is_some_and(|word| (*word & bit_mask) == 0)
            {
                return false;
            }
        }
        true
    }
}

/// A sorted file of storage slots of accounts that all begin with the same byte, so that the staged
/// storage of a byte-shard can be deleted without touching that of its siblings.
#[derive(Clone)]
struct StorageRunMeta {
    file_id: u64,
    seq: u64,
    path: PathBuf,
    size_bytes: u64,
    compact_v3: bool,
    min_account: H256,
    max_account: H256,
    sparse_index: Arc<[(H256, H256, u64)]>,
    /// Optional 4 KiB per-run account Bloom filter (`None` for runs with >8,192 distinct accounts).
    account_bloom: Option<Arc<AccountBloom>>,
    /// Full-file SHA-256 digest computed while writing or resume-indexing this segment
    /// (verified end-to-end when compacting runs without intermediate `sync_data()`).
    content_sha256: [u8; 32],
    /// Original writing file descriptor held until `sync_data()` completes (with atomic FD lease).
    pending_sync_file: Option<Arc<PendingSyncFile>>,
    /// Not a file, but all storage of a byte-shard that was released, see [`built_shards`].
    built: Option<Arc<dyn BuiltShard>>,
}

#[derive(Default)]
struct AccountShard {
    next_file_id: u64,
    next_seq: u64,
    runs_epoch: u64,
    runs: Vec<AccountRunMeta>,
    /// File IDs referenced by the last durably committed `manifest.bin` (P1-1).
    /// Compaction MUST NOT unlink any file in this set until a newer manifest is durable.
    committed_file_ids: HashSet<u64>,
    overlay: BTreeMap<H256, Option<AccountState>>,
}

type StorageOverlaySnapshot = Arc<Vec<((H256, H256), Option<U256>)>>;

#[derive(Default)]
struct StorageShard {
    next_file_id: u64,
    next_seq: u64,
    runs_epoch: u64,
    runs: Vec<StorageRunMeta>,
    /// Of each byte-shard, what is below its runs.
    bases: [Option<StorageBase>; 16],
    /// File IDs referenced by the last durably committed `manifest.bin` (P1-1).
    /// Compaction MUST NOT unlink any file in this set until a newer manifest is durable.
    committed_file_ids: HashSet<u64>,
    overlay: BTreeMap<(H256, H256), Option<U256>>,
    /// Sorted snapshot of entries currently being flushed to disk by `flush_storage_overlay`.
    /// Kept visible to concurrent readers until the new run is published into `runs` so
    /// pipelined storage healing prep never observes a visibility gap.
    flushing_overlay: Option<StorageOverlaySnapshot>,
}

impl StorageShard {
    /// Files of each byte-shard of this shard.
    fn runs_per_byte_shard(&self) -> [usize; 16] {
        let mut counts = [0usize; 16];
        for run in &self.runs {
            if let Some(count) = counts.get_mut(usize::from(run.byte_shard() & 0x0f)) {
                *count = count.saturating_add(1);
            }
        }
        counts
    }

    /// How many files a reader of one account or byte-shard has to open at most.
    fn max_runs_per_byte_shard(&self) -> usize {
        self.runs_per_byte_shard().into_iter().max().unwrap_or(0)
    }

    /// Files of one byte-shard to merge, oldest first, and whether it has nothing that is older.
    ///
    /// `None` once no byte-shard has more than `max_runs`. Up to `healing_run_limit`, if there is one,
    /// only small files are merged.
    fn pick_merge(
        &self,
        max_runs: usize,
        healing_run_limit: Option<usize>,
        max_fan_in: usize,
    ) -> Option<(Vec<StorageRunMeta>, bool)> {
        let counts = self.runs_per_byte_shard();
        let mut too_many: Vec<(usize, usize)> = counts
            .into_iter()
            .enumerate()
            .filter(|&(_, count)| count > max_runs.max(1))
            .collect();
        too_many.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        too_many.into_iter().find_map(|(byte, count)| {
            let runs: Vec<&StorageRunMeta> = self
                .runs
                .iter()
                .filter(|run| usize::from(run.byte_shard() & 0x0f) == byte)
                .collect();
            let sizes: Vec<u64> = runs.iter().map(|run| run.size_bytes).collect();
            let (start, end) = if healing_run_limit.is_some_and(|limit| count <= limit) {
                pick_small_healing_compaction_window_with_fan_in(&sizes, max_fan_in)?
            } else {
                pick_tiered_compaction_window_with_fan_in(&sizes, max_fan_in)
            };
            let window = runs.get(start..=end)?.iter().map(|&run| {
                let mut run = run.clone();
                // The writer's descriptor must not live on in this copy.
                run.pending_sync_file = None;
                run
            });
            let has_base = self.bases.get(byte).is_some_and(Option::is_some);
            Some((window.collect(), start == 0 && !has_base))
        })
    }

    fn next_run_ids(&mut self) -> (u64, u64) {
        let ids = (self.next_file_id, self.next_seq);
        self.next_file_id = self.next_file_id.saturating_add(1);
        self.next_seq = self.next_seq.saturating_add(1);
        ids
    }

    fn publish_run(&mut self, run: StorageRunMeta) {
        self.runs.push(run);
        self.runs.sort_by_key(|r| r.seq);
        self.runs_epoch = self.runs_epoch.wrapping_add(1);
    }
}

impl StorageRunMeta {
    fn byte_shard(&self) -> u8 {
        self.min_account.0[0]
    }

    /// Only files written before each was limited to one byte-shard.
    fn spans_byte_shards(&self) -> bool {
        self.min_account.0[0] != self.max_account.0[0]
    }
}

fn merge_storage_overlays(
    guard: &StorageShard,
    lo: (H256, H256),
    hi: (H256, H256),
) -> Vec<(H256, H256, Option<U256>)> {
    let Some(flushing) = guard.flushing_overlay.as_deref() else {
        return guard
            .overlay
            .range(lo..=hi)
            .map(|((a, s), v)| (*a, *s, *v))
            .collect();
    };
    let start = flushing.partition_point(|(k, _)| *k < lo);
    let end = flushing.partition_point(|(k, _)| *k <= hi);
    let slice = flushing.get(start..end).unwrap_or_default();
    let mut f_iter = slice.iter().peekable();
    let mut o_iter = guard.overlay.range(lo..=hi).peekable();
    let mut merged = Vec::with_capacity(slice.len().saturating_add(8));
    loop {
        match (f_iter.peek(), o_iter.peek()) {
            (Some(&&(fk, fv)), Some(&(&ok, &ov))) => match fk.cmp(&ok) {
                std::cmp::Ordering::Less => {
                    merged.push((fk.0, fk.1, fv));
                    f_iter.next();
                }
                std::cmp::Ordering::Greater => {
                    merged.push((ok.0, ok.1, ov));
                    o_iter.next();
                }
                std::cmp::Ordering::Equal => {
                    // Newer `overlay` wins on duplicate keys.
                    merged.push((ok.0, ok.1, ov));
                    f_iter.next();
                    o_iter.next();
                }
            },
            (Some(&&(fk, fv)), None) => {
                merged.push((fk.0, fk.1, fv));
                f_iter.next();
            }
            (None, Some(&(&ok, &ov))) => {
                merged.push((ok.0, ok.1, ov));
                o_iter.next();
            }
            (None, None) => break,
        }
    }
    merged
}

/// Synchronized FD counters inside [`FdBudget`] (strict leaf lock: never acquires any other lock).
/// Process-wide leaf mutex serializing FD-headroom probing and reservation admission across
/// `SnapFlatStaging` and outbound RLPx `DialRamp` handshakes so staging reservations and pending
/// outbound sockets can never race past `RLIMIT_NOFILE` (even under `ulimit -n 1024`).
///
/// Lock order: NEVER acquired while holding `fd_budget.state` (always `GLOBAL_FD_ADMISSION_LOCK`
/// -> `fd_budget.state` if both are needed) and NEVER held across blocking I/O or `.await`.
static GLOBAL_FD_ADMISSION_LOCK: Mutex<()> = Mutex::new(());

/// Global count of FDs currently reserved across all active `SnapFlatStaging` instances.
static ACTIVE_STAGING_RESERVED_FDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Registered active outbound `DialRamp` semaphores `(weak_sem, capacity)` so staging FD
/// admission sees the exact live count of in-flight outbound handshake sockets (`cap - avail`).
static ACTIVE_DIAL_RAMPS: Mutex<Vec<(std::sync::Weak<tokio::sync::Semaphore>, usize)>> =
    Mutex::new(Vec::new());

/// Register an outbound `DialRamp` semaphore with the shared process FD coordinator.
pub(crate) fn register_dial_ramp_semaphore(sem: &Arc<tokio::sync::Semaphore>, capacity: usize) {
    if let Ok(mut list) = ACTIVE_DIAL_RAMPS.lock() {
        list.retain(|(w, _)| w.strong_count() > 0);
        list.push((Arc::downgrade(sem), capacity));
    }
}

/// Exact live count of in-flight outbound ramp dials across all registered `DialRamp`s.
fn active_pending_ramp_dials() -> usize {
    let Ok(mut list) = ACTIVE_DIAL_RAMPS.lock() else {
        return 0;
    };
    let mut total = 0usize;
    list.retain(|(weak, cap)| {
        let Some(sem) = weak.upgrade() else {
            return false;
        };
        let in_flight = cap.saturating_sub(sem.available_permits());
        total = total.saturating_add(in_flight);
        true
    });
    total
}

/// Atomically check live process FD headroom (accounting for open FDs, active staging
/// reservations, and in-flight ramp dials) and acquire one `DialRamp` semaphore permit under
/// `GLOBAL_FD_ADMISSION_LOCK`. Fails closed (`None`) on Linux if `/proc/self/limits` or
/// `/proc/self/fd` cannot be read or if remaining free FDs would dip below `headroom_floor`.
pub(crate) fn try_acquire_fd_guarded_ramp_dial_permit(
    sem: &Arc<tokio::sync::Semaphore>,
    headroom_floor: usize,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let _global_guard = GLOBAL_FD_ADMISSION_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if FD_PROBE_SUPPORTED {
        // Sample process-wide pending commitments BEFORE probing `/proc/self/fd` so a staging
        // reservation converting into open FDs between the two observations is counted at worst
        // conservatively twice, never zero times.
        let staging_reserved = ACTIVE_STAGING_RESERVED_FDS.load(Ordering::Acquire);
        let pending_dials = active_pending_ramp_dials();
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        let (soft, open) = match (soft_limit, open_fds) {
            (Some(s), Some(o)) => (s, o),
            _ => return None,
        };
        if soft != u64::MAX {
            let soft_usize = usize::try_from(soft).unwrap_or(usize::MAX);
            let open_usize = usize::try_from(open).unwrap_or(usize::MAX);
            let free = soft_usize
                .saturating_sub(open_usize)
                .saturating_sub(staging_reserved)
                .saturating_sub(pending_dials);
            if free <= headroom_floor {
                return None;
            }
        }
    }
    sem.clone().try_acquire_owned().ok()
}

#[derive(Debug, Default)]
struct FdBudgetState {
    reserved_fds: usize,
    /// Subset of `reserved_fds` currently reserved by in-flight `ReaderLeaseKind::Cached` opens
    /// (`AccountShardReaderCache` / `StorageShardReaderCache`), preventing concurrent threads from
    /// racing past the aggregate quarter-limit cached reader FD ceiling.
    reserved_cached_reader_fds: usize,
    /// Open descriptors held by independently progressing streaming iterators ([`LiveAccountIter`]).
    /// Callers never invoke `reserve_fds()` while holding a streaming iterator, so waiting on
    /// `open_streaming_reader_fds > 0` during temporary scan bursts is strictly deadlock-free.
    open_streaming_reader_fds: usize,
    /// Open descriptors held by reusable shard reader caches (`AccountShardReaderCache` /
    /// `StorageShardReaderCache`), which callers may retain across waves while requesting more FDs.
    open_cached_reader_fds: usize,
    retained_writer_fds: usize,
    /// Monotonic counter bumped whenever a new writer FD is attached to a published segment so
    /// waiting `reserve_fds` calls know a newly retained writer must be drained before failing.
    writer_lease_epoch: u64,
    #[cfg(test)]
    cached_reader_fd_ceiling_override: Option<usize>,
}

impl FdBudgetState {
    #[inline]
    fn total_open_reader_fds(&self) -> usize {
        self.open_streaming_reader_fds
            .saturating_add(self.open_cached_reader_fds)
    }

    #[inline]
    fn cached_reader_fd_ceiling(&self, soft_limit: Option<u64>) -> usize {
        #[cfg(test)]
        if let Some(cap) = self.cached_reader_fd_ceiling_override {
            return cap;
        }
        let soft = soft_limit
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1_024);
        SnapFlatStaging::storage_hash_index_cache_fd_budget(soft, usize::MAX)
    }
}

/// Cross-shard file descriptor admission budget so concurrent flushes, compactions, and reader
/// opens cannot collectively oversubscribe `RLIMIT_NOFILE` into `EMFILE`, with atomic transitions
/// from transient reservations into persistent reader/writer leases.
#[derive(Debug, Default)]
struct FdBudget {
    state: Mutex<FdBudgetState>,
    notify: Condvar,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReaderLeaseKind {
    /// Finite, self-progressing streaming scan ([`LiveAccountIter`]); safe for `reserve_fds` to
    /// wait on when temporarily saturating FD headroom across parallel shard scans.
    Streaming,
    /// Reusable reader cache retained across waves; counted against capacity but never waited on.
    Cached,
}

/// RAII lease tracking open staging reader descriptors (atomically converted from [`FdReservationGuard`]).
struct OpenFdLease {
    budget: Arc<FdBudget>,
    count: usize,
    kind: ReaderLeaseKind,
}

impl Drop for OpenFdLease {
    fn drop(&mut self) {
        if self.count == 0 {
            return;
        }
        if let Ok(mut state) = self.budget.state.lock() {
            match self.kind {
                ReaderLeaseKind::Streaming => {
                    state.open_streaming_reader_fds =
                        state.open_streaming_reader_fds.saturating_sub(self.count);
                }
                ReaderLeaseKind::Cached => {
                    state.open_cached_reader_fds =
                        state.open_cached_reader_fds.saturating_sub(self.count);
                }
            }
        }
        self.budget.notify.notify_all();
    }
}

/// RAII lease tracking a retained unsynced writing descriptor (atomically converted from [`FdReservationGuard`]).
#[derive(Debug)]
struct WriterFdLease {
    budget: Arc<FdBudget>,
}

impl Drop for WriterFdLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.budget.state.lock() {
            state.retained_writer_fds = state.retained_writer_fds.saturating_sub(1);
        }
        self.budget.notify.notify_all();
    }
}

/// Retained original writing file handle paired with its [`WriterFdLease`] so closing the last
/// `Arc<PendingSyncFile>` atomically releases both the OS descriptor and the budget charge.
#[derive(Debug)]
struct PendingSyncFile {
    file: File,
    /// Linux reports a failed writeback once per descriptor, so a second sync would succeed although
    /// data is missing, and a manifest naming this file would become durable. Held during a sync, so
    /// that nobody else syncs between the failure and its record here.
    sync_failed: Mutex<bool>,
    _lease: Option<WriterFdLease>,
}

impl PendingSyncFile {
    fn new_unleased(file: File) -> Self {
        Self {
            file,
            sync_failed: Mutex::new(false),
            _lease: None,
        }
    }

    /// Syncs the file. Once that failed, it fails for good.
    fn sync_data(&self) -> std::io::Result<()> {
        self.sync_with(File::sync_data)
    }

    fn sync_with(&self, sync: impl FnOnce(&File) -> std::io::Result<()>) -> std::io::Result<()> {
        let mut failed = self
            .sync_failed
            .lock()
            .map_err(|_| std::io::Error::other("an earlier sync of this file panicked"))?;
        if *failed {
            return Err(std::io::Error::other("an earlier sync of this file failed"));
        }
        let result = sync(&self.file);
        *failed = result.is_err();
        result
    }
}

pub(crate) struct FdReservationGuard {
    budget: Arc<FdBudget>,
    count: usize,
    cached_reader_count: usize,
}

impl FdReservationGuard {
    #[inline]
    fn count(&self) -> usize {
        self.count
    }

    /// Atomically convert this transient reservation into a persistent reader lease for
    /// `opened_count` actually opened descriptors under the single `FdBudget` lock.
    fn convert_to_reader_lease(
        self,
        opened_count: usize,
        kind: ReaderLeaseKind,
    ) -> Option<OpenFdLease> {
        let (lease, _extra) = self.convert_to_reader_lease_keeping_reserved(opened_count, 0, kind);
        lease
    }

    /// Atomically convert this transient reservation into a reader lease for `opened_count`
    /// physically opened descriptors while keeping `keep_reserved` unmaterialized descriptors
    /// charged in `state.reserved_fds` (so Linux `/proc/self/fd` accounting never loses promised
    /// FDs that have not been opened yet!).
    fn convert_to_reader_lease_keeping_reserved(
        mut self,
        opened_count: usize,
        keep_reserved: usize,
        kind: ReaderLeaseKind,
    ) -> (Option<OpenFdLease>, Option<FdReservationGuard>) {
        let kept = keep_reserved.min(self.count);
        let released = self.count.saturating_sub(kept);
        let released_cached = self.cached_reader_count;
        self.count = 0;
        self.cached_reader_count = 0;
        if let Ok(mut state) = self.budget.state.lock() {
            state.reserved_fds = state.reserved_fds.saturating_sub(released);
            ACTIVE_STAGING_RESERVED_FDS.fetch_sub(released, Ordering::AcqRel);
            state.reserved_cached_reader_fds = state
                .reserved_cached_reader_fds
                .saturating_sub(released_cached);
            match kind {
                ReaderLeaseKind::Streaming => {
                    state.open_streaming_reader_fds =
                        state.open_streaming_reader_fds.saturating_add(opened_count);
                }
                ReaderLeaseKind::Cached => {
                    state.open_cached_reader_fds =
                        state.open_cached_reader_fds.saturating_add(opened_count);
                }
            }
        }
        self.budget.notify.notify_all();
        let lease = if opened_count > 0 {
            Some(OpenFdLease {
                budget: Arc::clone(&self.budget),
                count: opened_count,
                kind,
            })
        } else {
            None
        };
        let extra_guard = if kept > 0 {
            Some(FdReservationGuard {
                budget: Arc::clone(&self.budget),
                count: kept,
                cached_reader_count: 0,
            })
        } else {
            None
        };
        (lease, extra_guard)
    }

    /// Atomically convert this transient reservation into a retained writer lease attached to
    /// `pending_sync_file` under the single `FdBudget` lock.
    ///
    /// MUST be called while holding the shard's `write()` lock so no awakened waiter can drain the
    /// shard before the new run (with its `pending_sync_file`) is published in `guard.runs`.
    fn attach_writer_lease(mut self, pending_sync_file: &mut Option<Arc<PendingSyncFile>>) {
        let released = self.count;
        let released_cached = self.cached_reader_count;
        self.count = 0;
        self.cached_reader_count = 0;
        let retain_one = pending_sync_file.is_some();
        if let Ok(mut state) = self.budget.state.lock() {
            state.reserved_fds = state.reserved_fds.saturating_sub(released);
            ACTIVE_STAGING_RESERVED_FDS.fetch_sub(released, Ordering::AcqRel);
            state.reserved_cached_reader_fds = state
                .reserved_cached_reader_fds
                .saturating_sub(released_cached);
            if retain_one {
                state.retained_writer_fds = state.retained_writer_fds.saturating_add(1);
                state.writer_lease_epoch = state.writer_lease_epoch.wrapping_add(1);
            }
        }
        if let Some(pending) = pending_sync_file.as_mut()
            && let Some(inner) = Arc::get_mut(pending)
        {
            inner._lease = Some(WriterFdLease {
                budget: Arc::clone(&self.budget),
            });
        }
        self.budget.notify.notify_all();
    }
}

/// Outcome of [`SnapFlatStaging::try_reserve_fds`], separating granted reservations from
/// quiescent headroom exhaustion so readers can compact oversized shards on exact available FDs.
enum FdReserveOutcome {
    Granted(FdReservationGuard),
    InsufficientHeadroom {
        effective_avail: usize,
        compact_target: Option<usize>,
        err: SyncError,
    },
}

impl Drop for FdReservationGuard {
    fn drop(&mut self) {
        if self.count == 0 && self.cached_reader_count == 0 {
            return;
        }
        if let Ok(mut state) = self.budget.state.lock() {
            state.reserved_fds = state.reserved_fds.saturating_sub(self.count);
            ACTIVE_STAGING_RESERVED_FDS.fetch_sub(self.count, Ordering::AcqRel);
            state.reserved_cached_reader_fds = state
                .reserved_cached_reader_fds
                .saturating_sub(self.cached_reader_count);
        }
        self.budget.notify.notify_all();
    }
}

/// Process-unique monotonic ID generator binding reconciliation tokens to one `SnapFlatStaging`.
static NEXT_STAGING_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Thread-safe, 16-shard sorted flat-state staging store for EthrexDB Snap/1 sync.
pub struct SnapFlatStaging {
    /// Lets background builders behave as if the file descriptors only sufficed for this many runs.
    #[cfg(all(test, feature = "ethrexdb"))]
    pub(crate) max_runs_by_descriptors: AtomicUsize,
    /// Runs a storage shard may have before some are merged, see [`MANY_STORAGE_RUNS_PER_SHARD`].
    pub(crate) storage_run_limit: usize,
    instance_id: u64,
    root_dir: PathBuf,
    account_shards: [RwLock<AccountShard>; SHARD_COUNT],
    storage_shards: [RwLock<StorageShard>; SHARD_COUNT],
    account_io_locks: [Mutex<()>; SHARD_COUNT],
    storage_io_locks: [Mutex<()>; SHARD_COUNT],
    /// Serializes manifest publication and retired-file garbage collection.
    manifest_lock: Mutex<()>,
    /// Serializes cross-shard unsynced-FD drains so concurrent writers under FD pressure never
    /// issue redundant `sync_data()` calls on the same descriptors. Always ordered AFTER
    /// per-shard `io_locks` and BEFORE leaf `account_shards`/`storage_shards` locks.
    fd_drain_lock: Mutex<()>,
    /// Cross-shard FD reservation and lease coordinator (strict leaf lock; never acquires any
    /// other lock while held).
    fd_budget: Arc<FdBudget>,
    /// Paths of compacted segments that belonged to the previous committed manifest generation.
    /// Retained on disk until the replacement `manifest.bin` is durably fsynced & renamed (P1-1).
    retired_committed_files: Mutex<Vec<PathBuf>>,
    /// What was found on resume, until [`Self::open_released_storage`].
    release_records: Mutex<Vec<ReleaseRecord>>,
    parked_session: Mutex<Option<ParkedSession>>,
    /// Staged storage up to this size is not deleted before the end of the sync.
    pub(crate) keep_staged_storage_bytes: AtomicU64,
    /// Per-byte-prefix (`account_hash.0[0]`) monotonic mutation generation counter incremented
    /// under the shard write lock on every logical account or storage mutation (write, upsert,
    /// tombstone, or replacement clear). Allows [`StreamingV6BulkCoordinator`] to verify whether
    /// a pre-built byte-shard is still exact at finalization and rebuild ONLY mutated shards.
    byte_shard_gen: [AtomicU64; 256],
    /// Per-top-nibble-shard epoch tracking account overlay-to-run transitions (odd while an account
    /// overlay flush is in flight outside the shard write lock, even when quiescent). Storage needs
    /// no counterpart: in-flight storage entries stay visible in `StorageShard::flushing_overlay`.
    acct_phys_epoch: [AtomicU64; SHARD_COUNT],
    /// Raised with every change of an account, see [`Self::account_gen`].
    account_gen: AtomicU64,
}

fn io_err(msg: impl Into<String>) -> SyncError {
    SyncError::FileSystem(msg.into())
}

fn store_io_err(msg: impl Into<String>) -> StoreError {
    StoreError::Custom(msg.into())
}

/// Durably synchronize a directory's entries and propagate OS errors (P1-2).
fn sync_dir(dir: &Path) -> Result<(), SyncError> {
    let f = File::open(dir).map_err(|e| io_err(format!("open dir {}: {e}", dir.display())))?;
    f.sync_all()
        .map_err(|e| io_err(format!("fsync dir {}: {e}", dir.display())))?;
    Ok(())
}

/// Returns `true` when an `io::Error` indicates a transient/operational OS failure
/// rather than missing or structurally corrupt data (P1-4).
fn is_operational_io_error(err: &std::io::Error) -> bool {
    !matches!(
        err.kind(),
        ErrorKind::NotFound | ErrorKind::UnexpectedEof | ErrorKind::InvalidData
    )
}

impl SnapFlatStaging {
    /// Open or resume a staging directory under `root_dir`.
    ///
    /// - Missing manifest or genesis mismatch: wipes stale directory and starts fresh.
    /// - Structurally corrupt manifest or missing/corrupt committed segment: logs warning,
    ///   wipes corrupt staging, and starts fresh.
    /// - Transient/operational I/O error (`PermissionDenied`, `TooManyOpenFiles`, etc.):
    ///   returns `Err` WITHOUT deleting existing staging data (P1-4).
    #[cfg(test)]
    pub fn open_or_resume(
        root_dir: PathBuf,
        genesis_hash: H256,
    ) -> Result<(Self, Option<StagingProgress>), SyncError> {
        Self::open_or_resume_cancellable(
            root_dir,
            genesis_hash,
            &tokio_util::sync::CancellationToken::new(),
        )
    }

    /// Shutdown-cancellable variant of [`Self::open_or_resume`] so open-time trash sweeps and
    /// stale staging resets yield immediately on SIGTERM instead of delaying Tokio shutdown.
    pub fn open_or_resume_cancellable(
        root_dir: PathBuf,
        genesis_hash: H256,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(Self, Option<StagingProgress>), SyncError> {
        // Restrict implicit open-time trash sweeps strictly to the designated staging directory
        // name so tests passing a raw temporary root never sweep `/tmp`.
        if root_dir.file_name() == Some(std::ffi::OsStr::new(FLAT_STAGING_DIR_NAME))
            && let Some(parent) = root_dir.parent().filter(|p| !p.as_os_str().is_empty())
        {
            let _ = sweep_stale_deleting_staging_dirs_cancellable(parent, cancel);
        }
        if cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        let spill_dir = root_dir.join("verified_roots_spill");
        if spill_dir.exists() {
            let _ = remove_dir_all_cancellable(&spill_dir, cancel);
        }
        let loaded = match load_manifest_cancellable(&root_dir, cancel)? {
            ManifestLoadOutcome::Missing => None,
            ManifestLoadOutcome::Corrupt(reason) => {
                warn!(
                    path = %root_dir.display(),
                    reason,
                    "Flat staging manifest is structurally corrupt; starting fresh"
                );
                None
            }
            ManifestLoadOutcome::Loaded(manifest) => {
                if manifest.progress.genesis_hash == genesis_hash {
                    Some(manifest)
                } else {
                    warn!(
                        path = %root_dir.display(),
                        "Flat staging manifest belongs to a different genesis; starting fresh"
                    );
                    None
                }
            }
        };

        if let Some(manifest) = loaded {
            match Self::open_from_manifest(root_dir.clone(), &manifest, cancel)? {
                Some(staging) => {
                    info!(
                        accounts_complete = manifest.progress.accounts_complete,
                        verified_storage_accounts = manifest.progress.verified_storage_roots.len(),
                        pivot = manifest.progress.pivot_number,
                        "Resuming existing EthrexDB Snap/1 flat staging generation"
                    );
                    // Its references do not say which byte-shard they belong to, so they could not be
                    // told from those of a released one later.
                    if manifest.released.is_empty() {
                        let progress = &manifest.progress;
                        staging.commit_manifest(
                            progress.genesis_hash,
                            progress.accounts_complete,
                            progress.pivot_number,
                            progress.pivot_hash,
                            progress.pivot_state_root,
                            &progress.verified_storage_roots,
                        )?;
                    }
                    return Ok((staging, Some(manifest.progress)));
                }
                None => {
                    warn!(
                        path = %root_dir.display(),
                        "Committed flat staging segment missing or corrupt on resume; discarding staging"
                    );
                }
            }
        }

        if root_dir.exists() {
            let removed = remove_dir_all_cancellable(&root_dir, cancel)
                .map_err(|e| io_err(format!("failed to clear stale flat staging: {e}")))?;
            if !removed && cancel.is_cancelled() {
                return Err(SyncError::TargetSuperseded);
            }
        }
        let staging = Self::open_empty(root_dir)?;
        Ok((staging, None))
    }

    /// Open a guaranteed-fresh staging directory (removing any prior contents and sweeping any
    /// crash-leftover `snap1_flat_staging.deleting.*` sibling directories so disk space is
    /// reclaimed before downloading new staging data).
    #[cfg(test)]
    pub fn open_fresh(root_dir: PathBuf) -> Result<Self, SyncError> {
        Self::open_fresh_cancellable(root_dir, &tokio_util::sync::CancellationToken::new())
    }

    /// Shutdown-cancellable variant of [`Self::open_fresh`] so open-time trash sweeps and stale
    /// staging resets yield immediately on SIGTERM instead of delaying Tokio shutdown.
    pub fn open_fresh_cancellable(
        root_dir: PathBuf,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Self, SyncError> {
        if root_dir.file_name() == Some(std::ffi::OsStr::new(FLAT_STAGING_DIR_NAME))
            && let Some(parent) = root_dir.parent().filter(|p| !p.as_os_str().is_empty())
        {
            let _ = sweep_stale_deleting_staging_dirs_cancellable(parent, cancel);
        }
        if cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        if root_dir.exists() {
            let removed = remove_dir_all_cancellable(&root_dir, cancel)
                .map_err(|e| io_err(format!("failed to clear flat staging: {e}")))?;
            if !removed && cancel.is_cancelled() {
                return Err(SyncError::TargetSuperseded);
            }
        }
        Self::open_empty(root_dir)
    }

    fn open_empty(root_dir: PathBuf) -> Result<Self, SyncError> {
        let mut account_shards = Vec::with_capacity(SHARD_COUNT);
        let mut storage_shards = Vec::with_capacity(SHARD_COUNT);

        for shard in 0..SHARD_COUNT {
            fs::create_dir_all(account_shard_dir(&root_dir, shard))
                .map_err(|e| io_err(format!("create account shard dir: {e}")))?;
            fs::create_dir_all(storage_shard_dir(&root_dir, shard))
                .map_err(|e| io_err(format!("create storage shard dir: {e}")))?;
            account_shards.push(RwLock::new(AccountShard::default()));
            storage_shards.push(RwLock::new(StorageShard::default()));
        }
        create_released_dir(&root_dir)?;
        // P1-2 + P1-7: Durably sync newly created staging directories AND staging root's parent.
        sync_dir(&root_dir.join("accounts"))?;
        sync_dir(&root_dir.join("storage"))?;
        sync_dir(&root_dir)?;
        if let Some(parent) = root_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            sync_dir(parent)?;
        }

        let account_shards: [RwLock<AccountShard>; SHARD_COUNT] = account_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let storage_shards: [RwLock<StorageShard>; SHARD_COUNT] = storage_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;

        Ok(Self {
            #[cfg(all(test, feature = "ethrexdb"))]
            max_runs_by_descriptors: AtomicUsize::new(usize::MAX),
            storage_run_limit: storage_run_limit(process_nofile_soft_limit()),
            instance_id: NEXT_STAGING_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            root_dir,
            account_shards,
            storage_shards,
            account_io_locks: std::array::from_fn(|_| Mutex::new(())),
            storage_io_locks: std::array::from_fn(|_| Mutex::new(())),
            manifest_lock: Mutex::new(()),
            fd_drain_lock: Mutex::new(()),
            fd_budget: Arc::new(FdBudget::default()),
            retired_committed_files: Mutex::new(Vec::new()),
            release_records: Mutex::default(),
            parked_session: Mutex::default(),
            keep_staged_storage_bytes: AtomicU64::new(KEEP_STAGED_STORAGE_BYTES),
            byte_shard_gen: std::array::from_fn(|_| AtomicU64::new(0)),
            acct_phys_epoch: std::array::from_fn(|_| AtomicU64::new(0)),
            account_gen: AtomicU64::new(0),
        })
    }

    /// Reload ONLY the exact committed segment set referenced by `manifest` (P1-1 + P1-3).
    /// Indexes all 16 shards in parallel via Rayon for fast resume on multi-hundred-GiB staging.
    /// Returns `Ok(None)` if any committed segment is missing or structurally corrupt,
    /// and `Err(...)` on transient operational I/O errors (preserving staging on disk).
    fn open_from_manifest(
        root_dir: PathBuf,
        manifest: &LoadedManifest,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Option<Self>, SyncError> {
        create_released_dir(&root_dir)?;
        let Some(records) = load_records(&root_dir, &manifest.released)? else {
            return Ok(None);
        };
        // An older manifest is replaced before anything is released.
        if manifest.released.is_empty() && !records.is_empty() {
            return Ok(None);
        }
        // Everything that the manifest has of these is part of what was built.
        let is_superseded = |byte_shard: u8| {
            records
                .iter()
                .any(|r| r.byte_shard() == byte_shard && r.newer_than_manifest)
        };
        type LoadedShard = (
            AccountShard,
            StorageShard,
            PathBuf,
            HashSet<u64>,
            PathBuf,
            HashSet<u64>,
            Vec<PathBuf>,
        );

        let wave_width = headroom_shard_wave_width(1, SHARD_COUNT);
        let mut shard_results: Vec<Result<Option<LoadedShard>, SyncError>> =
            Vec::with_capacity(SHARD_COUNT);
        for wave_start in (0..SHARD_COUNT).step_by(wave_width) {
            let wave_end = wave_start.saturating_add(wave_width).min(SHARD_COUNT);
            if cancel.is_cancelled() {
                return Err(SyncError::TargetSuperseded);
            }
            let wave: Vec<Result<Option<LoadedShard>, SyncError>> = (wave_start..wave_end)
                .into_par_iter()
                .map(|shard| {
                    if cancel.is_cancelled() {
                        return Err(SyncError::TargetSuperseded);
                    }
                    let acct_dir = account_shard_dir(&root_dir, shard);
                    let stor_dir = storage_shard_dir(&root_dir, shard);
                    fs::create_dir_all(&acct_dir)
                        .map_err(|e| io_err(format!("create account shard dir: {e}")))?;
                    fs::create_dir_all(&stor_dir)
                        .map_err(|e| io_err(format!("create storage shard dir: {e}")))?;

                    let mut acct_shard = AccountShard::default();
                    let mut active_acct_files = HashSet::new();
                    for run_ref in manifest
                        .account_runs
                        .get(shard)
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                    {
                        if cancel.is_cancelled() {
                            return Err(SyncError::TargetSuperseded);
                        }
                        let path = seg_path(&acct_dir, run_ref.file_id);
                        match index_account_run_file(&path, run_ref.file_id, run_ref.seq, cancel)? {
                            Some(meta) if meta.content_sha256 == run_ref.content_sha256 => {
                                active_acct_files.insert(run_ref.file_id);
                                acct_shard.next_file_id = acct_shard
                                    .next_file_id
                                    .max(run_ref.file_id.saturating_add(1));
                                acct_shard.next_seq =
                                    acct_shard.next_seq.max(run_ref.seq.saturating_add(1));
                                acct_shard.runs.push(meta);
                            }
                            Some(_) => {
                                warn!(
                                    shard,
                                    file_id = run_ref.file_id,
                                    "Committed account staging segment failed persisted SHA-256 verification on resume; rejecting checkpoint"
                                );
                                return Ok(None);
                            }
                            None => return Ok(None),
                        }
                    }
                    acct_shard.runs.sort_by_key(|r| r.seq);
                    acct_shard.committed_file_ids = active_acct_files.clone();

                    let mut stor_shard = StorageShard::default();
                    let mut active_stor_files = HashSet::new();
                    for run_ref in manifest
                        .storage_runs
                        .get(shard)
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                    {
                        if cancel.is_cancelled() {
                            return Err(SyncError::TargetSuperseded);
                        }
                        stor_shard.next_file_id = stor_shard
                            .next_file_id
                            .max(run_ref.file_id.saturating_add(1));
                        stor_shard.next_seq =
                            stor_shard.next_seq.max(run_ref.seq.saturating_add(1));
                        if run_ref.byte_shard.is_some_and(is_superseded) {
                            continue;
                        }
                        let path = seg_path(&stor_dir, run_ref.file_id);
                        match index_storage_run_file(&path, run_ref.file_id, run_ref.seq, cancel)? {
                            Some(meta) if meta.content_sha256 == run_ref.content_sha256 => {
                                active_stor_files.insert(run_ref.file_id);
                                stor_shard.runs.push(meta);
                            }
                            Some(_) => {
                                warn!(
                                    shard,
                                    file_id = run_ref.file_id,
                                    "Committed storage staging segment failed persisted SHA-256 verification on resume; rejecting checkpoint"
                                );
                                return Ok(None);
                            }
                            None => return Ok(None),
                        }
                    }
                    stor_shard.runs.sort_by_key(|r| r.seq);
                    stor_shard.committed_file_ids = active_stor_files.clone();
                    let replaced = split_runs_by_byte_shard(&mut stor_shard, &stor_dir)?;
                    for record in &records {
                        if usize::from(record.byte_shard() >> 4) != shard {
                            continue;
                        }
                        let base = record.as_base();
                        stor_shard.next_seq =
                            stor_shard.next_seq.max(base.seq().saturating_add(1));
                        if let Some(slot) = stor_shard.base_mut(record.byte_shard()) {
                            *slot = Some(base);
                        }
                    }
                    active_stor_files.extend(stor_shard.runs.iter().map(|r| r.file_id));

                    Ok(Some((
                        acct_shard,
                        stor_shard,
                        acct_dir,
                        active_acct_files,
                        stor_dir,
                        active_stor_files,
                        replaced,
                    )))
                })
                .collect();
            shard_results.extend(wave);
        }

        let mut loaded_shards = Vec::with_capacity(SHARD_COUNT);
        for res in shard_results {
            match res? {
                Some(shard_data) => loaded_shards.push(shard_data),
                None => return Ok(None),
            }
        }

        let mut account_shards = Vec::with_capacity(SHARD_COUNT);
        let mut storage_shards = Vec::with_capacity(SHARD_COUNT);
        let mut retired_committed_files = Vec::new();
        for (
            acct_shard,
            stor_shard,
            acct_dir,
            active_acct_files,
            stor_dir,
            active_stor_files,
            replaced,
        ) in loaded_shards
        {
            retired_committed_files.extend(replaced);
            // Garbage-collect any unreferenced `.seg` or `.tmp` files outside the committed manifest
            // (so failed unlinks from prior compactions or crashed writes can never resurrect keys).
            cleanup_unreferenced_files(&acct_dir, &active_acct_files, cancel)?;
            cleanup_unreferenced_files(&stor_dir, &active_stor_files, cancel)?;

            account_shards.push(RwLock::new(acct_shard));
            storage_shards.push(RwLock::new(stor_shard));
        }

        let account_shards: [RwLock<AccountShard>; SHARD_COUNT] = account_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let storage_shards: [RwLock<StorageShard>; SHARD_COUNT] = storage_shards
            .try_into()
            .map_err(|_| SyncError::FlatStatePoisoned)?;

        Ok(Some(Self {
            #[cfg(all(test, feature = "ethrexdb"))]
            max_runs_by_descriptors: AtomicUsize::new(usize::MAX),
            storage_run_limit: storage_run_limit(process_nofile_soft_limit()),
            instance_id: NEXT_STAGING_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            root_dir,
            account_shards,
            storage_shards,
            account_io_locks: std::array::from_fn(|_| Mutex::new(())),
            storage_io_locks: std::array::from_fn(|_| Mutex::new(())),
            manifest_lock: Mutex::new(()),
            fd_drain_lock: Mutex::new(()),
            fd_budget: Arc::new(FdBudget::default()),
            retired_committed_files: Mutex::new(retired_committed_files),
            release_records: Mutex::new(records),
            parked_session: Mutex::default(),
            keep_staged_storage_bytes: AtomicU64::new(KEEP_STAGED_STORAGE_BYTES),
            byte_shard_gen: std::array::from_fn(|_| AtomicU64::new(0)),
            acct_phys_epoch: std::array::from_fn(|_| AtomicU64::new(0)),
            account_gen: AtomicU64::new(0),
        }))
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Process-unique instance identity for this [`SnapFlatStaging`] handle.
    #[inline]
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// Hold `account_io_locks[shard]` on a helper OS thread in tests to block background shard
    /// compaction deterministically across async cancellation boundaries without holding a
    /// `std::sync::MutexGuard` across `.await`. Drop the returned sender to release the lock.
    #[cfg(all(test, feature = "ethrexdb"))]
    pub fn hold_account_io_lock_for_test(
        self: &Arc<Self>,
        shard: usize,
    ) -> std::sync::mpsc::Sender<()> {
        let staging = Arc::clone(self);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _guard = staging
                .account_io_lock(shard)
                .expect("valid shard")
                .lock()
                .expect("account_io_lock poisoned");
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        let _ = locked_rx.recv();
        release_tx
    }

    /// Current monotonic mutation generation for single-byte prefix `byte_shard` (`0x00..=0xff`).
    #[inline]
    pub fn byte_shard_gen(&self, byte_shard: u8) -> u64 {
        self.byte_shard_gen
            .get(usize::from(byte_shard))
            .map_or(0, |counter| counter.load(Ordering::SeqCst))
    }

    /// Snapshot all 256 byte-shard mutation generation counters atomically per shard.
    pub fn all_byte_shard_gens(&self) -> Box<[u64]> {
        (0..V6_SHARD_COUNT)
            .map(|i| {
                self.byte_shard_gen
                    .get(i)
                    .map_or(0, |counter| counter.load(Ordering::SeqCst))
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    /// Current physical account overlay-transition epoch for `top_shard` (`0..16`). Even = quiescent;
    /// odd = account overlay flush in flight.
    #[inline]
    fn acct_phys_epoch(&self, top_shard: usize) -> u64 {
        self.acct_phys_epoch
            .get(top_shard)
            .map_or(1, |epoch| epoch.load(Ordering::SeqCst))
    }

    /// Returns `true` if any account or storage mutation under `byte_shard` has not reached a
    /// published run yet (read-only bulk cursors with `overlay_known_empty = true` do not scan
    /// overlays). Pending writes to sibling byte-shards of the same top-nibble shard are ignored.
    ///
    /// Together with an unchanged [`Self::byte_shard_gen`] sampled before this call and after a
    /// build, a `false` result proves that the build saw every mutation of `byte_shard`: no entry
    /// was waiting when it started, and a later one would have advanced the generation.
    fn byte_shard_has_pending_overlay(&self, byte_shard: u8) -> bool {
        let top_shard = usize::from(byte_shard >> 4);
        let (lo, hi) = byte_shard_key_range(byte_shard);
        // The epoch turns odd under the same write lock that empties the overlay, so both must be
        // read under one read guard.
        let acct_pending = self
            .account_shard(top_shard)
            .ok()
            .and_then(|l| l.read().ok())
            .is_none_or(|g| {
                !self.acct_phys_epoch(top_shard).is_multiple_of(2)
                    || g.overlay.range(lo..=hi).next().is_some()
            });
        if acct_pending {
            return true;
        }
        self.storage_shard(top_shard)
            .ok()
            .and_then(|l| l.read().ok())
            .is_none_or(|g| {
                let slot_lo = (lo, H256::zero());
                let slot_hi = (hi, H256::repeat_byte(0xff));
                g.overlay.range(slot_lo..=slot_hi).next().is_some()
                    || g.flushing_overlay.as_ref().is_some_and(|entries| {
                        let first = entries.partition_point(|&(key, _)| key < slot_lo);
                        entries.get(first).is_some_and(|&(key, _)| key <= slot_hi)
                    })
            })
    }

    /// Number of `(account, storage)` runs whose key range overlaps `byte_shard`, i.e. the files a
    /// bulk worker opens to build it.
    fn overlapping_run_counts(&self, byte_shard: u8) -> Result<(usize, usize), SyncError> {
        let top_shard = usize::from(byte_shard >> 4);
        let (lo, hi) = byte_shard_key_range(byte_shard);
        let accounts = self
            .account_shard(top_shard)?
            .read()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .runs
            .iter()
            .filter(|r| r.max_key >= lo && r.min_key <= hi)
            .count();
        let storage = self
            .storage_shard(top_shard)?
            .read()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .runs
            .iter()
            .filter(|r| r.max_account >= lo && r.min_account <= hi)
            .count();
        Ok((accounts, storage))
    }

    /// Differs from an earlier value if any account was written, replaced or deleted since. Changes of
    /// storage slots do not count.
    pub fn account_gen(&self) -> u64 {
        self.account_gen.load(Ordering::SeqCst)
    }

    /// Call under the write lock of the shard, together with the change.
    fn bump_account_gen(&self) {
        self.account_gen.fetch_add(1, Ordering::SeqCst);
    }

    #[inline]
    fn bump_byte_shard_gen(&self, byte_shard: u8) {
        if let Some(counter) = self.byte_shard_gen.get(usize::from(byte_shard)) {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn bump_byte_shard_mask(&self, mask: &[u64; 4]) {
        for (word_idx, &word) in mask.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let bit = usize::try_from(bits.trailing_zeros()).unwrap_or(0);
                let idx = word_idx.saturating_mul(64).saturating_add(bit);
                if let Some(counter) = self.byte_shard_gen.get(idx) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                bits &= bits.wrapping_sub(1);
            }
        }
    }

    #[inline]
    fn account_shard(&self, shard: usize) -> Result<&RwLock<AccountShard>, SyncError> {
        self.account_shards
            .get(shard)
            .ok_or(SyncError::FlatStatePoisoned)
    }

    #[inline]
    fn storage_shard(&self, shard: usize) -> Result<&RwLock<StorageShard>, SyncError> {
        self.storage_shards
            .get(shard)
            .ok_or(SyncError::FlatStatePoisoned)
    }

    #[inline]
    fn account_io_lock(&self, shard: usize) -> Result<&Mutex<()>, SyncError> {
        self.account_io_locks
            .get(shard)
            .ok_or(SyncError::FlatStatePoisoned)
    }

    #[inline]
    /// Blocks every write to the storage of `shard` until dropped.
    #[cfg(all(test, feature = "ethrexdb"))]
    pub(crate) fn hold_storage_writes(&self, shard: usize) -> std::sync::MutexGuard<'_, ()> {
        self.storage_io_lock(shard).unwrap().lock().unwrap()
    }

    fn storage_io_lock(&self, shard: usize) -> Result<&Mutex<()>, SyncError> {
        self.storage_io_locks
            .get(shard)
            .ok_or(SyncError::FlatStatePoisoned)
    }

    /// Execute a blocking closure touching this staging directory while holding the persistent
    /// snap-cycle barrier read guard, so external future cancellation can never overlap with a
    /// subsequent sync cycle reopening or destroying the same staging directory (P1-1).
    pub async fn spawn_blocking_guarded<F, T>(self: &Arc<Self>, f: F) -> Result<T, SyncError>
    where
        F: FnOnce(&SnapFlatStaging) -> Result<T, SyncError> + Send + 'static,
        T: Send + 'static,
    {
        self.spawn_blocking_guarded_handle(f).await.await?
    }

    /// Spawn a blocking task on `SnapFlatStaging` while holding the cycle barrier read guard and
    /// return its [`tokio::task::JoinHandle`] so callers can overlap background index preparation
    /// with concurrent network I/O and still deterministically drain/join on every exit path.
    pub async fn spawn_blocking_guarded_handle<F, T>(
        self: &Arc<Self>,
        f: F,
    ) -> tokio::task::JoinHandle<Result<T, SyncError>>
    where
        F: FnOnce(&SnapFlatStaging) -> Result<T, SyncError> + Send + 'static,
        T: Send + 'static,
    {
        let cycle_guard =
            crate::sync::snap_cycle_read(self.root_dir.parent().unwrap_or(&self.root_dir)).await;
        let staging = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = cycle_guard;
            f(&staging)
        })
    }

    /// Maximum number of on-disk sorted run files currently openable across any account or
    /// storage shard (minimum 1), used to bound parallel reader-cache file descriptors.
    pub fn max_shard_runs(&self) -> usize {
        let mut max_runs = 1usize;
        for (acct_lock, stor_lock) in self.account_shards.iter().zip(self.storage_shards.iter()) {
            if let Ok(guard) = acct_lock.read() {
                max_runs = max_runs.max(guard.runs.len());
            }
            if let Ok(guard) = stor_lock.read() {
                max_runs = max_runs.max(guard.max_runs_per_byte_shard());
            }
        }
        max_runs
    }

    /// Commit a crash-consistent generation manifest (`manifest.bin`) referencing the exact
    /// current durable segment set and `verified_storage_roots` (P1-1 + P1-2 + P1-3 + P1-12).
    ///
    /// Directory inside this staging generation used for bounded-RAM verified-root shard spills.
    pub fn verified_roots_spill_dir(&self) -> PathBuf {
        self.root_dir.join("verified_roots_spill")
    }

    /// Flushes storage overlays BEFORE account overlays, durably fsyncs every unsynced active
    /// segment and shard directory in parallel, and only then atomically installs `manifest.bin`
    /// so a crash never observes verified roots pointing at unsynced segments.
    pub fn commit_manifest(
        &self,
        genesis_hash: H256,
        accounts_complete: bool,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        verified_storage_roots: &VerifiedStorageRoots,
    ) -> Result<(), SyncError> {
        self.commit_manifest_if(
            genesis_hash,
            accounts_complete,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            verified_storage_roots,
            || Ok(()),
        )
    }

    /// [`Self::commit_manifest`], but keeps the previous manifest if `usable` fails right before
    /// the new one would replace it, or if a file that the new one names is gone by then.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_manifest_if(
        &self,
        genesis_hash: H256,
        accounts_complete: bool,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        verified_storage_roots: &VerifiedStorageRoots,
        usable: impl FnOnce() -> Result<(), SyncError>,
    ) -> Result<(), SyncError> {
        let _manifest_guard = self
            .manifest_lock
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;

        // Flush storage overlays first, then account overlays (prevents P1-2 stale-slot skew).
        self.flush_all_overlays()?;

        // Acquire all shard I/O locks in deterministic order so no concurrent write or compaction
        // can mutate `runs` or retire files between snapshot, fsync, manifest rename, and GC (P2-1).
        let mut acct_io_guards = Vec::with_capacity(SHARD_COUNT);
        for lock in &self.account_io_locks {
            acct_io_guards.push(lock.lock().map_err(|_| SyncError::FlatStatePoisoned)?);
        }
        let mut stor_io_guards = Vec::with_capacity(SHARD_COUNT);
        for lock in &self.storage_io_locks {
            stor_io_guards.push(lock.lock().map_err(|_| SyncError::FlatStatePoisoned)?);
        }

        let mut acct_refs: [Vec<ManifestRunRef>; SHARD_COUNT] = Default::default();
        let mut stor_refs: [Vec<ManifestRunRef>; SHARD_COUNT] = Default::default();
        let mut unsynced_acct: [Vec<(u64, Arc<PendingSyncFile>)>; SHARD_COUNT] = Default::default();
        let mut unsynced_stor: [Vec<(u64, Arc<PendingSyncFile>)>; SHARD_COUNT] = Default::default();
        let mut active_paths: HashSet<PathBuf> = HashSet::new();
        let mut released: Vec<RecordHash> = Vec::with_capacity(V6_SHARD_COUNT);
        for ((((acct_lock, stor_lock), acct_ref), stor_ref), (unsynced_a, unsynced_s)) in self
            .account_shards
            .iter()
            .zip(self.storage_shards.iter())
            .zip(acct_refs.iter_mut())
            .zip(stor_refs.iter_mut())
            .zip(unsynced_acct.iter_mut().zip(unsynced_stor.iter_mut()))
        {
            {
                let guard = acct_lock.read().map_err(|_| SyncError::FlatStatePoisoned)?;
                *acct_ref = guard
                    .runs
                    .iter()
                    .map(|r| ManifestRunRef {
                        file_id: r.file_id,
                        seq: r.seq,
                        byte_shard: None,
                        content_sha256: r.content_sha256,
                    })
                    .collect();
                for run in &guard.runs {
                    active_paths.insert(run.path.clone());
                    if let Some(ref f) = run.pending_sync_file {
                        unsynced_a.push((run.file_id, Arc::clone(f)));
                    }
                }
            }
            {
                let guard = stor_lock.read().map_err(|_| SyncError::FlatStatePoisoned)?;
                *stor_ref = guard
                    .runs
                    .iter()
                    .map(|r| ManifestRunRef {
                        file_id: r.file_id,
                        seq: r.seq,
                        byte_shard: Some(r.byte_shard()),
                        content_sha256: r.content_sha256,
                    })
                    .collect();
                released.extend(
                    guard
                        .bases
                        .iter()
                        .map(|base| base.as_ref().map_or(NO_RECORD, StorageBase::record)),
                );
                for run in &guard.runs {
                    active_paths.insert(run.path.clone());
                    if let Some(ref f) = run.pending_sync_file {
                        unsynced_s.push((run.file_id, Arc::clone(f)));
                    }
                }
            }
        }

        // Step 1: Fsync every unsynced active segment on its ORIGINAL writing FD (preserving Linux
        // VFS `errseq_t` writeback error reporting; opens ZERO new FDs). Use scoped OS threads rather
        // than the global Rayon pool so holding all 32 shard `io_lock`s can never deadlock against
        // Rayon readers waiting to acquire a shard `io_lock` for compaction.
        let sync_results: Vec<Result<(), SyncError>> = std::thread::scope(|scope| {
            let mut results = Vec::with_capacity(SHARD_COUNT);
            let mut handles = Vec::with_capacity(SHARD_COUNT);
            for shard in 0..SHARD_COUNT {
                let acct_slice = unsynced_acct
                    .get(shard)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let stor_slice = unsynced_stor
                    .get(shard)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if acct_slice.is_empty() && stor_slice.is_empty() {
                    continue;
                }
                let sync_shard = move || -> Result<(), SyncError> {
                    for (fid, file) in acct_slice {
                        file.sync_data()
                            .map_err(|e| io_err(format!("fsync account seg {fid}: {e}")))?;
                    }
                    for (fid, file) in stor_slice {
                        file.sync_data()
                            .map_err(|e| io_err(format!("fsync storage seg {fid}: {e}")))?;
                    }
                    Ok(())
                };
                match std::thread::Builder::new().spawn_scoped(scope, sync_shard) {
                    Ok(h) => handles.push(h),
                    Err(_) => results.push(sync_shard()),
                }
            }
            for h in handles {
                results.push(h.join().unwrap_or(Err(SyncError::FlatStatePoisoned)));
            }
            results
        });
        for res in sync_results {
            res?;
        }
        // Step 2: Release all newly synced writer descriptors BEFORE opening directory FDs so
        // tight `RLIMIT_NOFILE` has maximum headroom for directory syncs and manifest write.
        for ((acct_lock, stor_lock), (unsynced_a, unsynced_s)) in self
            .account_shards
            .iter()
            .zip(self.storage_shards.iter())
            .zip(unsynced_acct.iter().zip(unsynced_stor.iter()))
        {
            if !unsynced_a.is_empty() {
                let synced_ids: HashSet<u64> = unsynced_a.iter().map(|(id, _)| *id).collect();
                let mut guard = acct_lock
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                for run in &mut guard.runs {
                    if synced_ids.contains(&run.file_id) {
                        run.pending_sync_file = None;
                    }
                }
            }
            if !unsynced_s.is_empty() {
                let synced_ids: HashSet<u64> = unsynced_s.iter().map(|(id, _)| *id).collect();
                let mut guard = stor_lock
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                for run in &mut guard.runs {
                    if synced_ids.contains(&run.file_id) {
                        run.pending_sync_file = None;
                    }
                }
            }
        }
        drop(unsynced_acct);
        drop(unsynced_stor);
        // Step 3: Sync shard directories in headroom-aware waves under `FdBudget` admission
        // using scoped threads (never blocking on the global Rayon pool while holding `io_lock`s).
        let dir_wave_width = self.adaptive_shard_wave_width(1, SHARD_COUNT);
        for wave_start in (0..SHARD_COUNT).step_by(dir_wave_width) {
            let wave_end = wave_start.saturating_add(dir_wave_width).min(SHARD_COUNT);
            let dir_results: Vec<Result<(), SyncError>> = std::thread::scope(|scope| {
                let mut results = Vec::with_capacity(wave_end.saturating_sub(wave_start));
                let mut handles = Vec::with_capacity(wave_end.saturating_sub(wave_start));
                for shard in wave_start..wave_end {
                    let sync_dirs = move || -> Result<(), SyncError> {
                        let _fd_guard = self.reserve_fds(false, shard, 1, 1)?;
                        sync_dir(&account_shard_dir(&self.root_dir, shard))?;
                        sync_dir(&storage_shard_dir(&self.root_dir, shard))?;
                        Ok(())
                    };
                    match std::thread::Builder::new().spawn_scoped(scope, sync_dirs) {
                        Ok(h) => handles.push(h),
                        Err(_) => results.push(sync_dirs()),
                    }
                }
                for h in handles {
                    results.push(h.join().unwrap_or(Err(SyncError::FlatStatePoisoned)));
                }
                results
            });
            for res in dir_results {
                res?;
            }
        }
        {
            let _fd_guard = self.reserve_fds(false, 0, 1, 1)?;
            sync_dir(&self.root_dir.join("accounts"))?;
            sync_dir(&self.root_dir.join("storage"))?;
        }

        let tmp = self.root_dir.join("manifest.bin.tmp");
        let dst = self.root_dir.join("manifest.bin");
        // Compute exact verified-root cardinality BEFORE acquiring `_manifest_fd_guard` so any
        // dirty-shard spill reconciliation never performs a nested `FdBudget` reservation while
        // the manifest reservation is held (P0-1).
        let verified_count = u64::try_from(
            verified_storage_roots
                .try_len()
                .map_err(|e| io_err(format!("count manifest verified roots: {e}")))?,
        )
        .map_err(|_| io_err("manifest verified count overflow"))?;
        // Reserve 1 FD for `manifest.bin.tmp` plus 1 FD when `verified_storage_roots` has
        // non-empty spilled shards so `try_for_each_entry()` stays within `FdBudget`.
        let manifest_min_fds = if verified_storage_roots.has_spilled_shards() && verified_count > 0
        {
            2
        } else {
            1
        };
        let _manifest_fd_guard = self.reserve_fds(false, 0, manifest_min_fds, 2)?;
        let mut f = File::create(&tmp).map_err(|e| io_err(format!("create manifest tmp: {e}")))?;
        let mut w = BufWriter::with_capacity(WRITE_IO_BUF_CAPACITY, Sha256Writer::new(&mut f));

        w.write_all(MANIFEST_MAGIC)
            .map_err(|e| io_err(format!("write manifest magic: {e}")))?;
        w.write_all(&MANIFEST_VERSION.to_le_bytes())
            .map_err(|e| io_err(format!("write manifest ver: {e}")))?;
        w.write_all(&genesis_hash.0)
            .map_err(|e| io_err(format!("write manifest genesis: {e}")))?;
        w.write_all(&[u8::from(accounts_complete)])
            .map_err(|e| io_err(format!("write manifest flag: {e}")))?;
        w.write_all(&pivot_number.to_le_bytes())
            .map_err(|e| io_err(format!("write manifest pivot num: {e}")))?;
        w.write_all(&pivot_hash.0)
            .map_err(|e| io_err(format!("write manifest pivot hash: {e}")))?;
        w.write_all(&pivot_state_root.0)
            .map_err(|e| io_err(format!("write manifest pivot root: {e}")))?;

        for runs in &acct_refs {
            let run_count = u32::try_from(runs.len())
                .map_err(|_| io_err("manifest acct run count overflow"))?;
            w.write_all(&run_count.to_le_bytes())
                .map_err(|e| io_err(format!("write manifest acct run count: {e}")))?;
            for run in runs {
                w.write_all(&run.file_id.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest acct file_id: {e}")))?;
                w.write_all(&run.seq.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest acct seq: {e}")))?;
                w.write_all(&run.content_sha256)
                    .map_err(|e| io_err(format!("write manifest acct sha256: {e}")))?;
            }
        }
        for runs in &stor_refs {
            let run_count = u32::try_from(runs.len())
                .map_err(|_| io_err("manifest stor run count overflow"))?;
            w.write_all(&run_count.to_le_bytes())
                .map_err(|e| io_err(format!("write manifest stor run count: {e}")))?;
            for run in runs {
                w.write_all(&run.file_id.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest stor file_id: {e}")))?;
                w.write_all(&run.seq.to_le_bytes())
                    .map_err(|e| io_err(format!("write manifest stor seq: {e}")))?;
                w.write_all(&[run.byte_shard.unwrap_or_default()])
                    .map_err(|e| io_err(format!("write manifest stor byte-shard: {e}")))?;
                w.write_all(&run.content_sha256)
                    .map_err(|e| io_err(format!("write manifest stor sha256: {e}")))?;
            }
        }

        for hash in &released {
            w.write_all(hash)
                .map_err(|e| io_err(format!("write manifest release record: {e}")))?;
        }

        // Stream verified_storage_roots directly without cloning into a temporary Vec (P1-12).
        w.write_all(&verified_count.to_le_bytes())
            .map_err(|e| io_err(format!("write manifest verified count: {e}")))?;
        let mut written_verified = 0u64;
        if verified_count > 0 {
            verified_storage_roots
                .try_for_each_entry(|acct, root| {
                    w.write_all(&acct.0)?;
                    w.write_all(&root.0)?;
                    written_verified = written_verified.saturating_add(1);
                    Ok(())
                })
                .map_err(|e| io_err(format!("write manifest verified entry: {e}")))?;
        }
        if written_verified != verified_count {
            return Err(io_err(format!(
                "manifest verified count mismatch: expected {verified_count}, wrote {written_verified}"
            )));
        }

        w.write_all(SEG_END_MAGIC)
            .map_err(|e| io_err(format!("write manifest end: {e}")))?;
        w.flush()
            .map_err(|e| io_err(format!("flush manifest tmp: {e}")))?;
        let sha_writer = w
            .into_inner()
            .map_err(|e| io_err(format!("finalize manifest writer: {}", e.error())))?;
        let (file_ref, manifest_sha256) = sha_writer.into_parts();
        file_ref
            .write_all(&manifest_sha256)
            .map_err(|e| io_err(format!("write manifest sha256: {e}")))?;
        f.sync_data()
            .map_err(|e| io_err(format!("fsync manifest tmp: {e}")))?;
        drop(f);
        for path in &active_paths {
            fs::metadata(path)
                .map_err(|e| io_err(format!("manifest names {}: {e}", path.display())))?;
        }
        usable()?;
        fs::rename(&tmp, &dst).map_err(|e| io_err(format!("rename manifest: {e}")))?;
        sync_dir(&self.root_dir)?;
        drop(_manifest_fd_guard);

        // P1-1: Replacement manifest is now durable on disk. Update each shard's committed
        // generation set and garbage-collect any compacted files retired from earlier generations.
        for ((acct_lock, stor_lock), (acct_ref, stor_ref)) in self
            .account_shards
            .iter()
            .zip(self.storage_shards.iter())
            .zip(acct_refs.iter().zip(stor_refs.iter()))
        {
            {
                let mut guard = acct_lock
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.committed_file_ids = acct_ref.iter().map(|r| r.file_id).collect();
            }
            {
                let mut guard = stor_lock
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.committed_file_ids = stor_ref.iter().map(|r| r.file_id).collect();
            }
        }
        let to_gc: Vec<PathBuf> = {
            let mut guard = self
                .retired_committed_files
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            std::mem::take(&mut *guard)
        };
        drop(stor_io_guards);
        drop(acct_io_guards);
        for path in to_gc {
            if !active_paths.contains(&path) {
                let _ = fs::remove_file(path);
            }
        }
        Ok(())
    }

    fn drain_account_shard_unsynced_fds_to_cap(
        &self,
        shard: usize,
        fd_cap: usize,
    ) -> Result<(), SyncError> {
        let to_sync: Vec<(u64, Arc<PendingSyncFile>)> = {
            let guard = self
                .account_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let unsynced: Vec<(u64, Arc<PendingSyncFile>)> = guard
                .runs
                .iter()
                .filter_map(|r| {
                    r.pending_sync_file
                        .as_ref()
                        .map(|f| (r.file_id, Arc::clone(f)))
                })
                .collect();
            if unsynced.len() <= fd_cap {
                return Ok(());
            }
            let excess = unsynced.len().saturating_sub(fd_cap);
            unsynced.into_iter().take(excess).collect()
        };
        for (fid, file) in &to_sync {
            file.sync_data()
                .map_err(|e| io_err(format!("fsync account seg {fid}: {e}")))?;
        }
        let synced_ids: HashSet<u64> = to_sync.into_iter().map(|(id, _)| id).collect();
        let mut guard = self
            .account_shard(shard)?
            .write()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        for run in &mut guard.runs {
            if synced_ids.contains(&run.file_id) {
                run.pending_sync_file = None;
            }
        }
        Ok(())
    }

    fn drain_storage_shard_unsynced_fds_to_cap(
        &self,
        shard: usize,
        fd_cap: usize,
    ) -> Result<(), SyncError> {
        let to_sync: Vec<(u64, Arc<PendingSyncFile>)> = {
            let guard = self
                .storage_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let unsynced: Vec<(u64, Arc<PendingSyncFile>)> = guard
                .runs
                .iter()
                .filter_map(|r| {
                    r.pending_sync_file
                        .as_ref()
                        .map(|f| (r.file_id, Arc::clone(f)))
                })
                .collect();
            if unsynced.len() <= fd_cap {
                return Ok(());
            }
            let excess = unsynced.len().saturating_sub(fd_cap);
            unsynced.into_iter().take(excess).collect()
        };
        for (fid, file) in &to_sync {
            file.sync_data()
                .map_err(|e| io_err(format!("fsync storage seg {fid}: {e}")))?;
        }
        let synced_ids: HashSet<u64> = to_sync.into_iter().map(|(id, _)| id).collect();
        let mut guard = self
            .storage_shard(shard)?
            .write()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        for run in &mut guard.runs {
            if synced_ids.contains(&run.file_id) {
                run.pending_sync_file = None;
            }
        }
        Ok(())
    }

    /// Writes what is only in memory to runs, and syncs every run that is not synced yet.
    fn sync_all_runs(&self) -> Result<(), SyncError> {
        self.flush_all_overlays()?;
        let _drain_guard = self
            .fd_drain_lock
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        self.drain_all_shards_unsynced_fds_to_cap(0)
    }

    /// Drain excess retained unsynced writing FDs across ALL 16 account + 16 storage shards down
    /// to `fd_cap` per shard. Acquires only brief leaf shard read/write locks (never `io_locks`),
    /// so it is deadlock-free even when invoked while holding another shard's `io_lock`.
    fn drain_all_shards_unsynced_fds_to_cap(&self, fd_cap: usize) -> Result<(), SyncError> {
        for s in 0..SHARD_COUNT {
            self.drain_account_shard_unsynced_fds_to_cap(s, fd_cap)?;
        }
        for s in 0..SHARD_COUNT {
            self.drain_storage_shard_unsynced_fds_to_cap(s, fd_cap)?;
        }
        Ok(())
    }

    /// Proactively enforce process FD headroom BEFORE opening new segment files or compaction
    /// inputs (and after flushes). When free FDs are abundant (`fd_cap == MAX_RUNS_PER_SHARD`),
    /// checks only the active shard without acquiring `fd_drain_lock` or touching the other 31
    /// shards; whenever headroom tightens (`fd_cap < MAX_RUNS_PER_SHARD`), serializes a
    /// deadlock-free drain across all 32 shards under `fd_drain_lock` (re-sampling headroom after
    /// acquiring the lock to avoid redundant concurrent sync storms).
    fn ensure_unsynced_fd_headroom(
        &self,
        is_storage: bool,
        active_shard: usize,
    ) -> Result<(), SyncError> {
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        let fd_cap = unsynced_fd_cap_for_headroom(soft_limit, open_fds, FD_PROBE_SUPPORTED);
        if fd_cap < MAX_RUNS_PER_SHARD {
            let _drain_guard = self
                .fd_drain_lock
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let (fresh_soft, fresh_open) = probe_fd_limits_atomic();
            let fresh_cap =
                unsynced_fd_cap_for_headroom(fresh_soft, fresh_open, FD_PROBE_SUPPORTED);
            if fresh_cap < MAX_RUNS_PER_SHARD {
                return self.drain_all_shards_unsynced_fds_to_cap(fresh_cap);
            }
            if is_storage {
                return self.drain_storage_shard_unsynced_fds_to_cap(active_shard, fresh_cap);
            }
            return self.drain_account_shard_unsynced_fds_to_cap(active_shard, fresh_cap);
        }
        let has_excess = if is_storage {
            self.storage_shard(active_shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?
                .runs
                .iter()
                .filter(|r| r.pending_sync_file.is_some())
                .count()
                > fd_cap
        } else {
            self.account_shard(active_shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?
                .runs
                .iter()
                .filter(|r| r.pending_sync_file.is_some())
                .count()
                > fd_cap
        };
        if !has_excess {
            return Ok(());
        }
        // Not under `fd_drain_lock`: a shard may do this with every run it writes, and must not hold
        // up the others while the disk is slow.
        if is_storage {
            self.drain_storage_shard_unsynced_fds_to_cap(active_shard, fd_cap)
        } else {
            self.drain_account_shard_unsynced_fds_to_cap(active_shard, fd_cap)
        }
    }

    fn flush_excess_unsynced_account_fds_locked(&self, shard: usize) -> Result<(), SyncError> {
        self.ensure_unsynced_fd_headroom(false, shard)
    }

    fn flush_excess_unsynced_storage_fds_locked(&self, shard: usize) -> Result<(), SyncError> {
        self.ensure_unsynced_fd_headroom(true, shard)
    }

    /// Reserve between `min_fds` and `desired_fds` transient file descriptors across concurrent
    /// staging operations (flushes, compactions, and reader opens) before opening files.
    ///
    /// Drains retained unsynced FDs across all 32 shards when headroom tightens, reprobes live
    /// `/proc/self/fd` usage, accounts for FDs already reserved by concurrent operations (waiting
    /// on [`FdBudget::notify`] to serialize when tight), and fails explicitly if headroom remains
    /// insufficient after draining all unsynced FDs with zero concurrent reservations.
    /// Reserve `count` transient FDs on behalf of an external staging collaborator (such as
    /// `VerifiedStorageRoots` spill lookups and rewrites) so concurrent writers/compactions wait
    /// cleanly on `reserved_fds > 0` instead of failing with `InsufficientHeadroom`.
    pub(crate) fn reserve_external_fds(
        &self,
        count: usize,
    ) -> Result<FdReservationGuard, SyncError> {
        self.reserve_fds(false, 0, count, count)
    }

    fn reserve_fds(
        &self,
        is_storage: bool,
        active_shard: usize,
        min_fds: usize,
        desired_fds: usize,
    ) -> Result<FdReservationGuard, SyncError> {
        match self.try_reserve_fds(is_storage, active_shard, min_fds, desired_fds)? {
            FdReserveOutcome::Granted(guard) => Ok(guard),
            FdReserveOutcome::InsufficientHeadroom { err, .. } => Err(err),
        }
    }

    /// Inner FD admission returning [`FdReserveOutcome::InsufficientHeadroom`] with exact
    /// quiescent available FDs (after all transient reservations/streaming readers finish and all
    /// retained writer FDs have been drained) so readers can trigger targeted compaction and retry.
    fn try_reserve_fds(
        &self,
        is_storage: bool,
        active_shard: usize,
        min_fds: usize,
        desired_fds: usize,
    ) -> Result<FdReserveOutcome, SyncError> {
        self.try_reserve_fds_inner(is_storage, active_shard, min_fds, desired_fds, false)
    }

    /// Cached-reader FD admission enforcing BOTH live process FD headroom AND the aggregate
    /// quarter-limit cached reader FD ceiling (`min(soft_nofile / 4, MAX_CACHE_FDS)`) atomically
    /// under `fd_budget.state.lock()` so no open or post-flush reopen can ever exceed the ceiling.
    fn try_reserve_cached_reader_fds(
        &self,
        is_storage: bool,
        active_shard: usize,
        needed: usize,
    ) -> Result<FdReserveOutcome, SyncError> {
        self.try_reserve_fds_inner(is_storage, active_shard, needed, needed, true)
    }

    fn try_reserve_fds_inner(
        &self,
        is_storage: bool,
        active_shard: usize,
        min_fds: usize,
        desired_fds: usize,
        for_cached_reader: bool,
    ) -> Result<FdReserveOutcome, SyncError> {
        if min_fds == 0 && desired_fds == 0 {
            return Ok(FdReserveOutcome::Granted(FdReservationGuard {
                budget: Arc::clone(&self.fd_budget),
                count: 0,
                cached_reader_count: 0,
            }));
        }
        let desired = desired_fds.max(min_fds);
        self.ensure_unsynced_fd_headroom(is_storage, active_shard)?;
        let mut last_drained_epoch: Option<u64> = None;
        let mut drained_once = false;
        loop {
            let _global_guard = GLOBAL_FD_ADMISSION_LOCK
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut state = self
                .fd_budget
                .state
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            // Sample process-wide staging reservations and pending ramp dials BEFORE probing
            // `/proc/self/fd` so descriptors opened mid-probe can never escape both counts.
            let process_reserved = ACTIVE_STAGING_RESERVED_FDS
                .load(Ordering::Acquire)
                .max(state.reserved_fds);
            let pending_dials = active_pending_ramp_dials();
            let (soft_limit, open_fds) = probe_fd_limits_atomic();
            let raw_effective_avail = compute_effective_fd_headroom(
                soft_limit,
                open_fds,
                FD_PROBE_SUPPORTED,
                process_reserved.saturating_add(pending_dials),
                state.retained_writer_fds,
                state.total_open_reader_fds(),
            );
            let effective_avail = if for_cached_reader {
                let cache_cap = state.cached_reader_fd_ceiling(soft_limit);
                let cache_used = state
                    .open_cached_reader_fds
                    .saturating_add(state.reserved_cached_reader_fds);
                let cache_avail = cache_cap.saturating_sub(cache_used);
                raw_effective_avail.map(|eff| eff.min(cache_avail))
            } else {
                raw_effective_avail
            };
            if let Some(eff) = effective_avail
                && eff >= min_fds
            {
                let grant = eff.min(desired);
                state.reserved_fds = state.reserved_fds.saturating_add(grant);
                ACTIVE_STAGING_RESERVED_FDS.fetch_add(grant, Ordering::AcqRel);
                let cached_reader_count = if for_cached_reader {
                    state.reserved_cached_reader_fds =
                        state.reserved_cached_reader_fds.saturating_add(grant);
                    grant
                } else {
                    0
                };
                return Ok(FdReserveOutcome::Granted(FdReservationGuard {
                    budget: Arc::clone(&self.fd_budget),
                    count: grant,
                    cached_reader_count,
                }));
            }
            if state.reserved_fds > 0 || state.open_streaming_reader_fds > 0 {
                // Release the process-wide admission lock BEFORE waiting on the condvar so
                // concurrent releases and ramp dials never stall behind our wait.
                drop(_global_guard);
                let _waited = self
                    .fd_budget
                    .notify
                    .wait(state)
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                continue;
            }
            let should_drain = !drained_once
                || (state.retained_writer_fds > 0
                    && last_drained_epoch != Some(state.writer_lease_epoch));
            if should_drain {
                let epoch = state.writer_lease_epoch;
                drop(state);
                drop(_global_guard);
                let _drain_guard = self
                    .fd_drain_lock
                    .lock()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                self.drain_all_shards_unsynced_fds_to_cap(0)?;
                drained_once = true;
                last_drained_epoch = Some(epoch);
                continue;
            }
            drop(_global_guard);
            let bounded_avail = effective_avail.unwrap_or(0);
            let raw_avail = raw_effective_avail.unwrap_or(0);
            let compact_target = if raw_avail >= 3 && bounded_avail >= 1 {
                Some(bounded_avail.min(raw_avail.saturating_sub(1)))
            } else {
                None
            };
            return Ok(FdReserveOutcome::InsufficientHeadroom {
                effective_avail: bounded_avail,
                compact_target,
                err: io_err(format!(
                    "insufficient file descriptor headroom for staging operation \
                     (soft_limit={soft_limit:?}, open_fds={open_fds:?}, need>={min_fds}, \
                     for_cached_reader={for_cached_reader}, bounded_avail={bounded_avail})"
                )),
            });
        }
    }

    #[cfg(test)]
    fn set_cached_reader_fd_ceiling_for_test(&self, cap: usize) {
        if let Ok(mut state) = self.fd_budget.state.lock() {
            state.cached_reader_fd_ceiling_override = Some(cap);
        }
    }

    /// Aggregate cached reader FD ceiling (`min(soft_nofile / 4, MAX_CACHE_FDS)`), respecting
    /// test overrides when compiled under `#[cfg(test)]`.
    fn reader_cache_fd_ceiling(&self) -> usize {
        let (soft_limit, _) = probe_fd_limits_atomic();
        self.fd_budget
            .state
            .lock()
            .map(|state| state.cached_reader_fd_ceiling(soft_limit))
            .unwrap_or(0)
    }

    /// Return a headroom-aware per-shard run cap (`Some(cap)` with `1 <= cap < runs_len`) whenever
    /// `runs_len` exceeds sustainable steady-state FD headroom (including healing shards with
    /// `49..=64` runs!). Requires `steady_upper >= 3` so compaction can merge 2 inputs + 1 output.
    ///
    /// On Linux, `/proc/self/fd` includes `k <= reserved_fds` materialized transient descriptors
    /// from active reservations, so true quiescent capacity lies in `[avail + R, avail + 2*R]`.
    /// Using the upper bound `avail + 2*R + retained + streaming` avoids prematurely forcing heavy
    /// multi-GB compaction during concurrent transient bursts while still enforcing exact
    /// compaction whenever quiescent headroom is genuinely constrained (`R == 0` -> exact).
    fn headroom_run_cap_for_runs(&self, runs_len: usize) -> Option<usize> {
        if runs_len <= 1 {
            return None;
        }
        let state = self.fd_budget.state.lock().ok()?;
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        let avail = compute_effective_fd_headroom(
            soft_limit,
            open_fds,
            FD_PROBE_SUPPORTED,
            state.reserved_fds,
            state.retained_writer_fds,
            state.total_open_reader_fds(),
        )?;
        let reserved_upper = if FD_PROBE_SUPPORTED {
            state.reserved_fds.saturating_mul(2)
        } else {
            state.reserved_fds
        };
        let steady_upper = avail
            .saturating_add(reserved_upper)
            .saturating_add(state.retained_writer_fds)
            .saturating_add(state.open_streaming_reader_fds);
        if steady_upper < 3 {
            return None;
        }
        let cap = steady_upper.saturating_sub(1).max(1);
        (runs_len > cap).then_some(cap)
    }

    /// Live available FD headroom right now (including drainable retained writer FDs, excluding
    /// currently open cached reader FDs). Used by `flat_healing` to verify foreground waves fit.
    pub(crate) fn live_available_fd_headroom(&self) -> usize {
        let Ok(state) = self.fd_budget.state.lock() else {
            return 0;
        };
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        compute_effective_fd_headroom(
            soft_limit,
            open_fds,
            FD_PROBE_SUPPORTED,
            state.reserved_fds,
            state.retained_writer_fds,
            state.total_open_reader_fds(),
        )
        .map_or(0, |avail| avail.saturating_add(state.retained_writer_fds))
    }

    /// Live total staging FD headroom available for cached readers + foreground waves combined
    /// (adds back `open_cached_reader_fds` and drainable `retained_writer_fds`).
    pub(crate) fn live_available_fd_headroom_including_cached(&self) -> usize {
        let Ok(state) = self.fd_budget.state.lock() else {
            return 0;
        };
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        compute_effective_fd_headroom(
            soft_limit,
            open_fds,
            FD_PROBE_SUPPORTED,
            state.reserved_fds,
            state.retained_writer_fds,
            state.total_open_reader_fds(),
        )
        .map_or(0, |avail| {
            avail
                .saturating_add(state.retained_writer_fds)
                .saturating_add(state.open_cached_reader_fds)
        })
    }

    /// Compute a headroom-aware wave width (`1..=max_width`) accounting for active `FdBudget`
    /// reservations, retained writer FDs, open readers, and an async-networking socket reserve
    /// (`min(soft_limit / 4, 256)` so outbound dialing + P2P sockets never hit `EMFILE` during
    /// parallel shard scans under `ulimit -n 1024`).
    fn adaptive_shard_wave_width(&self, fds_per_shard: usize, max_width: usize) -> usize {
        let per_shard = fds_per_shard.max(1);
        let cap = max_width.max(1);
        let (reserved_fds, retained_writer_fds, open_reader_fds) = self
            .fd_budget
            .state
            .lock()
            .map(|s| {
                (
                    s.reserved_fds,
                    s.retained_writer_fds,
                    s.total_open_reader_fds(),
                )
            })
            .unwrap_or((0, 0, 0));
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        let net_reserve = soft_limit
            .map(|soft| usize::try_from(soft / 4).unwrap_or(256).min(256))
            .unwrap_or(256);
        compute_effective_fd_headroom(
            soft_limit,
            open_fds,
            FD_PROBE_SUPPORTED,
            reserved_fds,
            retained_writer_fds,
            open_reader_fds,
        )
        .map_or(1, |avail| {
            avail
                .saturating_sub(net_reserve)
                .checked_div(per_shard)
                .unwrap_or(1)
                .clamp(1, cap)
        })
    }

    /// Write a batch of verified accounts belonging to `shard` as one sorted segment.
    pub fn write_account_batch(
        &self,
        shard: usize,
        mut entries: Vec<(H256, AccountState)>,
    ) -> Result<(), SyncError> {
        if entries.is_empty() {
            return Ok(());
        }
        let _io_guard = self
            .account_io_lock(shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        // Flush any pending overlay entries first so prior healing tombstones receive a strictly
        // lower `seq` than this batch and can never shadow newly written accounts.
        self.flush_account_overlay_locked(shard)?;
        entries.sort_by_key(|a| a.0);
        dedup_keep_last(&mut entries, |a, b| a.0 == b.0);
        let mut touched_bytes = [0u64; 4];
        for (k, _) in &entries {
            let b = usize::from(k.0[0]);
            if let Some(word) = touched_bytes.get_mut(b >> 6) {
                *word |= 1u64 << (b & 63);
            }
        }

        let (file_id, seq) = {
            let mut guard = self
                .account_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let file_id = guard.next_file_id;
            let seq = guard.next_seq;
            guard.next_file_id = guard.next_file_id.saturating_add(1);
            guard.next_seq = guard.next_seq.saturating_add(1);
            (file_id, seq)
        };

        let fd_guard = self.reserve_fds(false, shard, 1, 1)?;
        let dir = account_shard_dir(&self.root_dir, shard);
        let mut meta = write_account_run_file(
            &dir,
            file_id,
            seq,
            entries.into_iter().map(|(k, v)| (k, Some(v))),
        )?;
        let runs_len = {
            let mut guard = self
                .account_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            // Publish `meta` BEFORE converting `fd_guard` so no awakened waiter can drain the
            // shard before `meta.pending_sync_file` is visible in `guard.runs`.
            fd_guard.attach_writer_lease(&mut meta.pending_sync_file);
            guard.runs.push(meta);
            guard.runs.sort_by_key(|r| r.seq);
            guard.runs_epoch = guard.runs_epoch.wrapping_add(1);
            self.bump_byte_shard_mask(&touched_bytes);
            self.bump_account_gen();
            guard.runs.len()
        };
        if let Some(cap) = self.headroom_run_cap_for_runs(runs_len) {
            self.compact_account_shard_to_limit_locked(shard, false, cap.min(MAX_RUNS_PER_SHARD))?;
        } else if runs_len > MAX_RUNS_PER_SHARD {
            self.compact_account_shard_locked(shard, false)?;
        }
        self.flush_excess_unsynced_account_fds_locked(shard)?;
        Ok(())
    }

    /// Write a batch of verified storage slots belonging to `shard` as one sorted segment.
    #[cfg(test)]
    pub fn write_storage_batch(
        &self,
        shard: usize,
        entries: Vec<(H256, H256, U256)>,
    ) -> Result<(), SyncError> {
        self.write_storage_batch_sorted_mode(shard, entries, true)
    }

    /// Write a batch of verified storage slots belonging to `shard` as one sorted segment,
    /// performing CPU sorting BEFORE acquiring the per-shard I/O lock.
    ///
    /// When `needs_stable_sort == false`, the caller guarantees every `(account_hash, slot_hash)`
    /// pair in `entries` is strictly unique, enabling zero-allocation `sort_unstable_by` (which
    /// eliminates the 2× merge-sort scratch buffer and is ~2× faster). When `needs_stable_sort ==
    /// true`, preserves exact FIFO last-write-wins order via stable `sort_by` + `dedup_keep_last`.
    pub fn write_storage_batch_sorted_mode(
        &self,
        shard: usize,
        mut entries: Vec<(H256, H256, U256)>,
        needs_stable_sort: bool,
    ) -> Result<(), SyncError> {
        if entries.is_empty() {
            return Ok(());
        }
        if needs_stable_sort {
            entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            dedup_keep_last(&mut entries, |a, b| a.0 == b.0 && a.1 == b.1);
        } else {
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            // Release-mode uniqueness guard: reject duplicate keys loudly instead of silently
            // writing ambiguously ordered records if a future caller violates the contract.
            if entries.windows(2).any(|w| match w {
                [a, b] => a.0 == b.0 && a.1 == b.1,
                _ => false,
            }) {
                return Err(io_err(
                    "write_storage_batch_sorted_mode(needs_stable_sort=false) received duplicate key",
                ));
            }
        }
        let wait = Wait::ShardLock.start();
        let _io_guard = self
            .storage_io_lock(shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        drop(wait);
        // Flush any pending overlay entries (e.g. healing tombstones from deleted/cleared slots)
        // FIRST so they receive a strictly lower `seq` than this bulk run and can NEVER shadow
        // newly downloaded storage values.
        self.flush_storage_overlay_locked(shard)?;

        let wait = Wait::ShardWrite.start();
        for part in entries.chunk_by(|a, b| a.0.0[0] == b.0.0[0]) {
            let records = part.iter().map(|&(a, s, v)| (a, s, Some(v)));
            self.write_storage_part_locked(shard, records, true)?;
        }
        drop(wait);
        let runs_len = self.storage_shard_run_count(shard)?;
        if let Some(cap) = self.headroom_run_cap_for_runs(runs_len) {
            self.compact_storage_shard_to_limit_locked(
                shard,
                false,
                cap.min(self.storage_run_limit),
            )?;
        } else if runs_len > self.storage_run_limit {
            self.compact_storage_shard_locked(shard, false)?;
        }
        self.flush_excess_unsynced_storage_fds_locked(shard)?;
        Ok(())
    }

    /// Writes a file of sorted slots that belong to one byte-shard, and shows it to readers.
    fn write_storage_part_locked(
        &self,
        shard: usize,
        records: impl Iterator<Item = (H256, H256, Option<U256>)>,
        is_mutation: bool,
    ) -> Result<(), SyncError> {
        let (file_id, seq) = self
            .storage_shard(shard)?
            .write()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .next_run_ids();
        let fd_guard = self.reserve_fds(true, shard, 1, 1)?;
        let dir = storage_shard_dir(&self.root_dir, shard);
        let mut meta = write_storage_run_file(&dir, file_id, seq, records)?;
        let byte_shard = meta.byte_shard();
        let mut guard = self
            .storage_shard(shard)?
            .write()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        // Publish `meta` BEFORE converting `fd_guard` so no awakened waiter can drain the
        // shard before `meta.pending_sync_file` is visible in `guard.runs`.
        fd_guard.attach_writer_lease(&mut meta.pending_sync_file);
        guard.publish_run(meta);
        if is_mutation {
            self.bump_byte_shard_gen(byte_shard);
        }
        Ok(())
    }

    /// Point lookup of a live account across overlay and on-disk runs.
    #[cfg(all(test, feature = "ethrexdb"))]
    pub fn get_account(&self, account_hash: H256) -> Result<Option<AccountState>, SyncError> {
        let mut cache = AccountShardReaderCache::new();
        self.get_account_cached(&mut cache, account_hash)
    }

    /// Fast point lookup of a live account reusing open shard readers from `cache` (zero
    /// per-account `File::open` overhead).
    pub fn get_account_cached(
        &self,
        cache: &mut AccountShardReaderCache,
        account_hash: H256,
    ) -> Result<Option<AccountState>, SyncError> {
        let shard = shard_for_account(account_hash);
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, account_hash, account_hash)?;
        let mut iter =
            CachedAccountMergeIter::new(runs, overlay_slice, account_hash, account_hash)?;
        match iter.next() {
            Some(Ok((_, state))) => Ok(Some(state)),
            Some(Err(e)) => Err(e),
            None => Ok(None),
        }
    }

    /// O(1)-seek existence check returning `true` iff `account_hash` currently has at least one
    /// live staged storage slot on disk or in overlay, reusing open shard readers from `cache`
    /// without scanning the account's full storage or building a hash index.
    pub fn account_has_any_storage_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
    ) -> Result<bool, SyncError> {
        let shard = shard_for_account(account_hash);
        let lo = (account_hash, H256::zero());
        let hi = (account_hash, H256::repeat_byte(0xff));
        // Fast path: if the in-memory overlay already holds any live slot for `account_hash`,
        // return `true` immediately without copying overlay entries or touching disk runs.
        {
            let guard = self
                .storage_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.overlay.range(lo..=hi).any(|(_, v)| v.is_some()) {
                return Ok(true);
            }
        }
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let mut iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?;
        match iter.next() {
            Some(Ok(_)) => Ok(true),
            Some(Err(e)) => Err(e),
            None => Ok(false),
        }
    }

    /// Upsert a healed account into the shard overlay (flushing to disk if oversized).
    #[cfg(test)]
    pub fn upsert_account(&self, account_hash: H256, state: AccountState) -> Result<(), SyncError> {
        let shard = shard_for_account(account_hash);
        let needs_flush = {
            let mut guard = self
                .account_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.overlay.insert(account_hash, Some(state));
            self.bump_byte_shard_gen(account_hash.0[0]);
            self.bump_account_gen();
            guard.overlay.len() >= ACCOUNT_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            self.flush_account_overlay(shard)?;
        }
        Ok(())
    }

    /// Upsert a healed account into the shard overlay, releasing cached account and storage
    /// reader descriptors ONLY if the overlay reaches `ACCOUNT_OVERLAY_FLUSH_LIMIT` and must flush.
    pub fn upsert_account_releasing_caches(
        &self,
        acct_cache: &mut AccountShardReaderCache,
        stor_cache: &mut StorageShardReaderCache,
        account_hash: H256,
        state: AccountState,
    ) -> Result<(), SyncError> {
        let shard = shard_for_account(account_hash);
        let needs_flush = {
            let mut guard = self
                .account_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.overlay.insert(account_hash, Some(state));
            self.bump_byte_shard_gen(account_hash.0[0]);
            self.bump_account_gen();
            guard.overlay.len() >= ACCOUNT_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            acct_cache.clear();
            stor_cache.clear();
            self.flush_account_overlay(shard)?;
        }
        Ok(())
    }

    /// Stream-delete every live account in inclusive `[lo, hi]` except optional `keep`
    /// in bounded memory chunks (P1-8), invoking `on_deleted` per chunk so even a 100M-account
    /// deletion stays O(1) RAM.
    #[cfg(test)]
    pub fn delete_account_range(
        &self,
        lo: H256,
        hi: H256,
        keep: Option<H256>,
        mut on_deleted: impl FnMut(H256) -> Result<(), SyncError>,
    ) -> Result<u64, SyncError> {
        let mut cache = AccountShardReaderCache::new();
        self.delete_account_range_cached(&mut cache, lo, hi, keep, |batch| {
            for &del in batch {
                on_deleted(del)?;
            }
            Ok(())
        })
    }

    fn tombstone_account_chunk(&self, shard: usize, keys: &[H256]) -> Result<(), SyncError> {
        let needs_flush = {
            let mut guard = self
                .account_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let mut touched_bytes = [0u64; 4];
            for &key in keys {
                guard.overlay.insert(key, None);
                let b = usize::from(key.0[0]);
                if let Some(word) = touched_bytes.get_mut(b >> 6) {
                    *word |= 1u64 << (b & 63);
                }
            }
            self.bump_byte_shard_mask(&touched_bytes);
            self.bump_account_gen();
            guard.overlay.len() >= ACCOUNT_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            self.flush_account_overlay(shard)?;
        }
        Ok(())
    }

    /// Upsert a healed storage slot into the shard overlay (test helper; production healing
    /// batches mutations per response via [`StorageHealWriteBatch`]).
    #[cfg(test)]
    pub fn upsert_slot(
        &self,
        account_hash: H256,
        slot_hash: H256,
        value: U256,
    ) -> Result<(), SyncError> {
        let shard = shard_for_account(account_hash);
        let entry = if value.is_zero() { None } else { Some(value) };
        let needs_flush = {
            let mut guard = self.storage_shards[shard]
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.overlay.insert((account_hash, slot_hash), entry);
            self.bump_byte_shard_gen(account_hash.0[0]);
            guard.overlay.len() >= STORAGE_OVERLAY_FLUSH_LIMIT
        };
        if needs_flush {
            self.flush_storage_overlay(shard)?;
        }
        Ok(())
    }

    /// Flush all buffered storage mutations for a single shard in one write-lock acquisition.
    fn flush_storage_heal_write_batch_shard(
        &self,
        shard: usize,
        batch: &mut StorageHealWriteBatch,
    ) -> Result<(), SyncError> {
        let entries = batch
            .per_shard
            .get_mut(shard)
            .ok_or(SyncError::FlatStatePoisoned)?;
        if entries.is_empty() {
            return Ok(());
        }
        let needs_flush = {
            let mut guard = self
                .storage_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let mut touched_bytes = [0u64; 4];
            for (account_hash, slot_hash, entry) in entries.drain(..) {
                let b = usize::from(account_hash.0[0]);
                if let Some(word) = touched_bytes.get_mut(b >> 6) {
                    *word |= 1u64 << (b & 63);
                }
                guard.overlay.insert((account_hash, slot_hash), entry);
            }
            self.bump_byte_shard_mask(&touched_bytes);
            guard.overlay.len() >= STORAGE_OVERLAY_FLUSH_LIMIT
        };
        if entries.capacity() > STORAGE_HEAL_BATCH_FLUSH_LIMIT {
            entries.shrink_to(STORAGE_HEAL_BATCH_FLUSH_LIMIT);
        }
        if needs_flush {
            self.flush_storage_overlay(shard)?;
        }
        Ok(())
    }

    /// Apply every per-shard mutation buffered in `batch` with a single write-lock acquisition
    /// per touched shard (avoiding per-leaf write locks and mid-response reader-cache invalidation).
    pub fn apply_storage_heal_write_batch(
        &self,
        batch: &mut StorageHealWriteBatch,
    ) -> Result<(), SyncError> {
        for shard in 0..SHARD_COUNT {
            if batch
                .per_shard
                .get(shard)
                .is_some_and(|entries| !entries.is_empty())
            {
                self.flush_storage_heal_write_batch_shard(shard, batch)?;
            }
        }
        Ok(())
    }

    /// Insert a bounded chunk of storage deletion tombstones into `shard`'s overlay, releasing
    /// `cache`'s open reader descriptors BEFORE triggering any intermediate overlay flush so
    /// streaming replacement/delete scans can never exhaust their own flush FD headroom.
    fn tombstone_storage_chunk_releasing_cache(
        &self,
        cache: &mut StorageShardReaderCache,
        shard: usize,
        account_hash: H256,
        slots: Vec<H256>,
    ) -> Result<(), SyncError> {
        let mut offset = 0usize;
        while offset < slots.len() {
            let needs_flush = {
                let mut guard = self
                    .storage_shard(shard)?
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                let avail = STORAGE_OVERLAY_FLUSH_LIMIT.saturating_sub(guard.overlay.len());
                if avail == 0 {
                    true
                } else {
                    let take = slots.len().saturating_sub(offset).min(avail);
                    let end = offset.saturating_add(take);
                    if let Some(chunk) = slots.get(offset..end) {
                        for &slot in chunk {
                            guard.overlay.insert((account_hash, slot), None);
                        }
                        if !chunk.is_empty() {
                            self.bump_byte_shard_gen(account_hash.0[0]);
                        }
                    }
                    offset = end;
                    guard.overlay.len() >= STORAGE_OVERLAY_FLUSH_LIMIT
                }
            };
            if needs_flush {
                cache.clear();
                self.flush_storage_overlay(shard)?;
            }
        }
        Ok(())
    }

    /// Collect up to `limit` live storage slot hashes for `account_hash` in inclusive
    /// `[slot_lo, slot_hi]` (excluding optional `keep`), returning `(slots, next_slot_lo)` so
    /// callers can drop or clear `cache` between bounded checkpoints before flushing overlays.
    #[allow(clippy::too_many_arguments)]
    fn collect_live_slots_chunk_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        shard: usize,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
        keep: Option<H256>,
        limit: usize,
    ) -> Result<(Vec<H256>, Option<H256>), SyncError> {
        if slot_lo > slot_hi || limit == 0 {
            return Ok((Vec::new(), None));
        }
        let lo = (account_hash, slot_lo);
        let hi = (account_hash, slot_hi);
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?;
        let mut out = Vec::with_capacity(limit.min(DELETE_STREAM_BATCH_SIZE));
        for item in iter {
            let (_, slot, _) = item?;
            if keep == Some(slot) {
                continue;
            }
            out.push(slot);
            if out.len() >= limit {
                let next_lo = inc_h256_opt(slot).filter(|&k| k <= slot_hi);
                return Ok((out, next_lo));
            }
        }
        Ok((out, None))
    }
}

/// Minimum tombstoned slot count in a single `clear_accounts_storage_for_replacement_batch` call
/// that triggers immediate full-shard compaction (`max_runs = 1`, dropping all tombstones at
/// `start_idx == 0`) so clearing an incomplete mega-contract immediately reclaims gigabytes of
/// dead slots instead of dragging dead tombstone runs through Bulk Storage and EthrexDB v6 build.
///
/// Not with [`MANY_STORAGE_RUNS_PER_SHARD`]: rewriting a Mainnet shard takes about 20 seconds, in
/// which nothing can be downloaded to it, while its readers only skip the dead slots of that one
/// contract.
const MEGA_CLEAR_COMPACT_THRESHOLD: u64 = 250_000;

/// Helper matching `CachedStorageRun::position_for_range` account range + Bloom pre-filter.
#[inline]
fn storage_run_may_contain_account(meta: &StorageRunMeta, acct: H256) -> bool {
    if acct < meta.min_account || acct > meta.max_account {
        return false;
    }
    meta.account_bloom
        .as_ref()
        .is_none_or(|bloom| bloom.may_contain(acct))
}

/// Single-pass O(1)-RAM streaming tombstone iterator across sorted `accounts` in one shard.
///
/// Opens each matching run file at most once and seeks forward sequentially per account, emitting
/// `(account_hash, slot_hash, None)` in strictly ascending `(account_hash, slot_hash)` order for
/// every currently live slot belonging to `accounts`.
struct MultiAccountTombstoneIter<'a> {
    runs: &'a mut [CachedStorageRun],
    accounts: &'a [H256],
    acct_idx: usize,
    heap: BinaryHeap<StorageHeapItem>,
    hi: (H256, H256),
    failed: bool,
    tombstoned_slots: &'a mut u64,
    touched_byte_mask: &'a mut u16,
}

impl<'a> MultiAccountTombstoneIter<'a> {
    fn new(
        runs: &'a mut [CachedStorageRun],
        accounts: &'a [H256],
        tombstoned_slots: &'a mut u64,
        touched_byte_mask: &'a mut u16,
    ) -> Self {
        Self {
            runs,
            accounts,
            acct_idx: 0,
            heap: BinaryHeap::new(),
            hi: (H256::zero(), H256::zero()),
            failed: false,
            tombstoned_slots,
            touched_byte_mask,
        }
    }

    fn seed_next_account(&mut self) -> Result<bool, SyncError> {
        while let Some(&acct) = self.accounts.get(self.acct_idx) {
            self.acct_idx = self.acct_idx.saturating_add(1);
            let lo = (acct, H256::zero());
            let hi = (acct, H256::repeat_byte(0xff));
            self.hi = hi;
            self.heap.clear();
            for (idx, run) in self.runs.iter_mut().enumerate() {
                if run.position_for_range(lo, hi)?
                    && let Some((a, s, v)) = run.advance()?
                {
                    self.heap.push(StorageHeapItem {
                        key: (a, s),
                        seq: run.seq,
                        source_idx: idx,
                        value: v,
                    });
                }
            }
            if !self.heap.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn refill(&mut self, source_idx: usize) -> Result<(), SyncError> {
        let run = self
            .runs
            .get_mut(source_idx)
            .ok_or(SyncError::FlatStatePoisoned)?;
        if run.peeked.is_some_and(|(a, s, _)| (a, s) <= self.hi)
            && let Some((a, s, v)) = run.advance()?
        {
            self.heap.push(StorageHeapItem {
                key: (a, s),
                seq: run.seq,
                source_idx,
                value: v,
            });
        }
        Ok(())
    }
}

impl Iterator for MultiAccountTombstoneIter<'_> {
    type Item = Result<(H256, H256, Option<U256>), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            if self.heap.is_empty() {
                match self.seed_next_account() {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(err) => {
                        self.failed = true;
                        return Some(Err(err));
                    }
                }
            }
            let Some(winner) = self.heap.pop() else {
                continue;
            };
            if let Err(err) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(err));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if let Some(dup) = self.heap.pop()
                    && let Err(err) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(err));
                }
            }
            if winner.value.is_some() {
                *self.tombstoned_slots = self.tombstoned_slots.saturating_add(1);
                let sub = u16::from(winner.key.0.0[0] & 0x0f);
                *self.touched_byte_mask |= 1u16 << sub;
                return Some(Ok((winner.key.0, winner.key.1, None)));
            }
        }
    }
}

impl SnapFlatStaging {
    /// Batched storage tombstone replacement for a single shard:
    /// opens matching run files AT MOST ONCE under `storage_io_lock(shard)` and streams all live
    /// slots for `accounts` directly into ONE single sorted compact-v3 tombstone run file (using
    /// an O(matching runs) merge heap plus the sorted accounts slice and standard 72B/1024-slot
    /// output sparse index, eliminating the O(N²) 16,384-slot overlay flush + tiered compaction
    /// storm when clearing multi-million-slot mega-contracts). When `>= MEGA_CLEAR_COMPACT_THRESHOLD`
    /// slots are tombstoned and few runs per shard are allowed, immediately compacts the shard to `1` run (`start_idx == 0`, dropping
    /// all tombstones) so zero dead tombstone gigabytes linger through Bulk Storage or EthrexDB v6
    /// shard building. Falls back to the bounded sequential overlay-tombstone path if extreme
    /// low-FD headroom (`effective_avail == matching_count < 3`) prevents simultaneous read+write.
    pub fn clear_accounts_storage_for_replacement_batch(
        &self,
        shard: usize,
        accounts: &[H256],
    ) -> Result<(), SyncError> {
        if accounts.is_empty() {
            return Ok(());
        }
        let mut sorted: Vec<H256> = accounts.to_vec();
        sorted.sort_unstable();
        sorted.dedup();

        let io_guard = self
            .storage_io_lock(shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;

        // P2-3: Flush any existing overlay entries (live slots OR existing tombstones) for
        // `sorted` accounts to disk FIRST so all live slots live in sorted runs and existing
        // overlay tombstones remain strictly ordered before the replacement run.
        let mut needs_overlay_flush = false;
        {
            let guard = self
                .storage_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if !guard.overlay.is_empty() {
                for &acct in &sorted {
                    let lo = (acct, H256::zero());
                    let hi = (acct, H256::repeat_byte(0xff));
                    if guard.overlay.range(lo..=hi).next().is_some() {
                        needs_overlay_flush = true;
                        break;
                    }
                }
            }
        }
        if needs_overlay_flush {
            self.flush_storage_overlay_locked(shard)?;
        }

        // Reserve `matching_runs.len()` reader FDs + 1 output writer FD atomically, auto-compacting
        // under tight `RLIMIT_NOFILE` headroom just like `StorageShardReaderCache::prepare_shard`.
        let mut compacted = false;
        let mut use_low_fd_sequential_fallback = false;
        let streaming_reservation = loop {
            let (matching_count, has_base) = {
                let guard = self
                    .storage_shard(shard)?
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                let runs = guard.runs.iter().filter(|r| {
                    sorted
                        .iter()
                        .any(|&a| storage_run_may_contain_account(r, a))
                });
                let has_base = sorted.iter().any(|a| guard.base(a.0[0]).is_some());
                (runs.count(), has_base)
            };
            if matching_count == 0 && !has_base {
                return Ok(());
            }
            let needed = matching_count.saturating_add(1);
            match self.try_reserve_fds(true, shard, needed, needed)? {
                FdReserveOutcome::Granted(fd_guard) => {
                    let guard = self
                        .storage_shard(shard)?
                        .read()
                        .map_err(|_| SyncError::FlatStatePoisoned)?;
                    let mut matching: Vec<StorageRunMeta> = guard
                        .runs
                        .iter()
                        .filter(|r| {
                            sorted
                                .iter()
                                .any(|&a| storage_run_may_contain_account(r, a))
                        })
                        .map(|r| {
                            let mut cloned = r.clone();
                            cloned.pending_sync_file = None;
                            cloned
                        })
                        .collect();
                    if matching.len() > matching_count {
                        drop(guard);
                        drop(fd_guard);
                        continue;
                    }
                    if let (Some(first), Some(last)) = (sorted.first(), sorted.last()) {
                        matching.extend(guard.bases_as_runs(shard, *first, *last)?);
                    }
                    if matching.is_empty() {
                        return Ok(());
                    }
                    break Some((matching, fd_guard));
                }
                FdReserveOutcome::InsufficientHeadroom {
                    effective_avail,
                    compact_target,
                    err,
                } => {
                    let runs_len = self
                        .storage_shard(shard)?
                        .read()
                        .map_err(|_| SyncError::FlatStatePoisoned)?
                        .max_runs_per_byte_shard();
                    if !compacted && runs_len > 1 && effective_avail >= 3 {
                        compacted = true;
                        // `compact_target` already accounts for the output writer FD.
                        let target_cap = compact_target
                            .unwrap_or(1)
                            .max(1)
                            .min(runs_len.saturating_sub(1));
                        self.compact_storage_shard_to_limit_locked(shard, false, target_cap)?;
                        self.flush_excess_unsynced_storage_fds_locked(shard)?;
                        continue;
                    }
                    // Extreme low-FD fallback (e.g. `effective_avail == 2` with `2` runs): drop
                    // `io_guard` and stream-tombstone via the bounded overlay path which releases
                    // reader FDs before opening the single output writer FD.
                    if effective_avail >= matching_count {
                        use_low_fd_sequential_fallback = true;
                        break None;
                    }
                    return Err(err);
                }
            }
        };

        if use_low_fd_sequential_fallback {
            drop(io_guard);
            let mut cache = StorageShardReaderCache {
                active: None,
                lease_kind: ReaderLeaseKind::Streaming,
            };
            let mut flush_overlay = false;
            for acct in sorted {
                let mut cursor = Some(H256::zero());
                while let Some(slot_lo) = cursor {
                    let (chunk, next_lo) = self.collect_live_slots_chunk_cached(
                        &mut cache,
                        shard,
                        acct,
                        slot_lo,
                        H256::repeat_byte(0xff),
                        None,
                        DELETE_STREAM_BATCH_SIZE,
                    )?;
                    if !chunk.is_empty() {
                        flush_overlay = true;
                        self.tombstone_storage_chunk_releasing_cache(
                            &mut cache, shard, acct, chunk,
                        )?;
                    }
                    cursor = next_lo;
                }
            }
            drop(cache);
            if flush_overlay {
                self.flush_storage_overlay(shard)?;
            }
            return Ok(());
        }

        let Some((matching_runs, fd_guard)) = streaming_reservation else {
            return Ok(());
        };

        let mut tombstoned_slots = 0u64;
        let mut touched_byte_mask = 0u16;
        let mut new_runs = {
            let mut open_runs = Vec::with_capacity(matching_runs.len());
            for meta in &matching_runs {
                open_runs.push(CachedStorageRun::open(meta)?);
            }
            let mut tombstone_iter = MultiAccountTombstoneIter::new(
                &mut open_runs,
                &sorted,
                &mut tombstoned_slots,
                &mut touched_byte_mask,
            );
            self.write_storage_runs_by_byte(shard, &mut tombstone_iter)?
        };
        let Some(last) = new_runs.last_mut() else {
            return Ok(());
        };

        let runs_len = {
            let mut guard = self
                .storage_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            fd_guard.attach_writer_lease(&mut last.pending_sync_file);
            for run in new_runs {
                guard.publish_run(run);
            }
            let shard_hi = u8::try_from(shard).unwrap_or(0) << 4;
            for off in 0u8..16 {
                if (touched_byte_mask & (1u16 << u16::from(off))) != 0 {
                    self.bump_byte_shard_gen(shard_hi | off);
                }
            }
            guard.max_runs_per_byte_shard()
        };

        if tombstoned_slots >= MEGA_CLEAR_COMPACT_THRESHOLD
            && runs_len > 1
            && self.storage_run_limit <= MAX_RUNS_PER_SHARD
        {
            self.compact_storage_shard_to_limit_locked(shard, false, 1)?;
        } else if let Some(cap) = self.headroom_run_cap_for_runs(runs_len) {
            self.compact_storage_shard_to_limit_locked(
                shard,
                false,
                cap.min(self.storage_run_limit),
            )?;
        } else if runs_len > self.storage_run_limit {
            self.compact_storage_shard_locked(shard, true)?;
        }
        self.flush_excess_unsynced_storage_fds_locked(shard)?;
        Ok(())
    }
}

impl SnapFlatStaging {
    /// Scan all live storage slots for `account_hash` in inclusive `[slot_lo, slot_hi]`
    /// in strictly ascending `slot_hash` order.
    #[cfg(test)]
    pub fn scan_slots_range(
        &self,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
    ) -> Result<Vec<(H256, U256)>, SyncError> {
        if slot_lo > slot_hi {
            return Ok(Vec::new());
        }
        let shard = shard_for_account(account_hash);
        let mut cache = StorageShardReaderCache::new();
        let mut out = Vec::new();
        self.for_each_live_slot_in_range_cached(
            &mut cache,
            shard,
            account_hash,
            slot_lo,
            slot_hi,
            |slot, val| {
                out.push((slot, val));
                Ok(())
            },
        )?;
        Ok(out)
    }

    /// Flush all in-memory overlays to sorted segments (storage overlays BEFORE account overlays
    /// so storage tombstones are always durable before updated account roots — P1-2).
    pub fn flush_all_overlays(&self) -> Result<(), SyncError> {
        for shard in 0..SHARD_COUNT {
            self.flush_storage_overlay(shard)?;
        }
        for shard in 0..SHARD_COUNT {
            self.flush_account_overlay(shard)?;
        }
        Ok(())
    }

    fn flush_account_overlay(&self, shard: usize) -> Result<(), SyncError> {
        let _io_guard = self
            .account_io_lock(shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        self.flush_account_overlay_locked(shard)
    }

    fn flush_account_overlay_locked(&self, shard: usize) -> Result<(), SyncError> {
        {
            let guard = self
                .account_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.overlay.is_empty() {
                return Ok(());
            }
        }
        // Reserve FD headroom BEFORE extracting `guard.overlay` so an unrelated shard's sync error
        // or FD exhaustion can never discard accepted overlay mutations.
        let fd_guard = self.reserve_fds(false, shard, 1, 1)?;
        let (overlay, file_id, seq) = {
            let mut guard = self
                .account_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.overlay.is_empty() {
                return Ok(());
            }
            let overlay = std::mem::take(&mut guard.overlay);
            let file_id = guard.next_file_id;
            let seq = guard.next_seq;
            guard.next_file_id = guard.next_file_id.saturating_add(1);
            guard.next_seq = guard.next_seq.saturating_add(1);
            if let Some(ep) = self.acct_phys_epoch.get(shard) {
                ep.fetch_add(1, Ordering::SeqCst);
            }
            (overlay, file_id, seq)
        };
        struct PhysEpochGuard<'a>(&'a [AtomicU64; SHARD_COUNT], usize, bool);
        impl Drop for PhysEpochGuard<'_> {
            fn drop(&mut self) {
                if !self.2
                    && let Some(ep) = self.0.get(self.1)
                {
                    ep.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        let mut phys_guard = PhysEpochGuard(&self.acct_phys_epoch, shard, false);
        let dir = account_shard_dir(&self.root_dir, shard);
        let mut meta =
            match write_account_run_file(&dir, file_id, seq, overlay.iter().map(|(&k, &v)| (k, v)))
            {
                Ok(meta) => meta,
                Err(err) => {
                    if let Ok(lock) = self.account_shard(shard)
                        && let Ok(mut guard) = lock.write()
                    {
                        for (k, v) in overlay {
                            guard.overlay.entry(k).or_insert(v);
                        }
                        if let Some(ep) = self.acct_phys_epoch.get(shard) {
                            ep.fetch_add(1, Ordering::SeqCst);
                            phys_guard.2 = true;
                        }
                    }
                    return Err(err);
                }
            };
        let runs_len = {
            let mut guard = self
                .account_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            fd_guard.attach_writer_lease(&mut meta.pending_sync_file);
            guard.runs.push(meta);
            guard.runs.sort_by_key(|r| r.seq);
            guard.runs_epoch = guard.runs_epoch.wrapping_add(1);
            if let Some(ep) = self.acct_phys_epoch.get(shard) {
                ep.fetch_add(1, Ordering::SeqCst);
                phys_guard.2 = true;
            }
            guard.runs.len()
        };
        if let Some(cap) = self.headroom_run_cap_for_runs(runs_len) {
            self.compact_account_shard_to_limit_locked(shard, false, cap.min(MAX_RUNS_PER_SHARD))?;
        } else if runs_len > MAX_RUNS_PER_SHARD {
            // Defer heavy multi-GiB compaction during healing overlay flushes; only merge small
            // delta runs unless the hard FD safety ceiling is exceeded.
            self.compact_account_shard_locked(shard, true)?;
        }
        self.flush_excess_unsynced_account_fds_locked(shard)?;
        Ok(())
    }

    fn flush_storage_overlay(&self, shard: usize) -> Result<(), SyncError> {
        let _io_guard = self
            .storage_io_lock(shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        self.flush_storage_overlay_locked(shard)
    }

    fn flush_storage_overlay_locked(&self, shard: usize) -> Result<(), SyncError> {
        {
            let guard = self
                .storage_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.overlay.is_empty() {
                return Ok(());
            }
        }
        let flushing = {
            let mut guard = self
                .storage_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.overlay.is_empty() {
                return Ok(());
            }
            let entries: Vec<((H256, H256), Option<U256>)> =
                std::mem::take(&mut guard.overlay).into_iter().collect();
            let flushing = Arc::new(entries);
            guard.flushing_overlay = Some(Arc::clone(&flushing));
            flushing
        };
        let written = flushing
            .chunk_by(|((a, _), _), ((b, _), _)| a.0[0] == b.0[0])
            .try_for_each(|part| {
                let records = part.iter().map(|&((a, s), v)| (a, s, v));
                self.write_storage_part_locked(shard, records, false)
            });
        let runs_len = {
            let mut guard = self
                .storage_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            guard.flushing_overlay = None;
            if let Err(err) = written {
                // Some of it may be in a file by now, which says the same.
                for &((a, s), v) in flushing.iter() {
                    guard.overlay.entry((a, s)).or_insert(v);
                }
                return Err(err);
            }
            guard.max_runs_per_byte_shard()
        };
        if let Some(cap) = self.headroom_run_cap_for_runs(runs_len) {
            self.compact_storage_shard_to_limit_locked(
                shard,
                false,
                cap.min(self.storage_run_limit),
            )?;
        } else if runs_len > self.storage_run_limit {
            self.compact_storage_shard_locked(shard, true)?;
        }
        self.flush_excess_unsynced_storage_fds_locked(shard)?;
        Ok(())
    }

    /// Size-tiered contiguous compaction for an account shard (P1-10 + P1-3).
    ///
    /// Selects a bounded contiguous window `[start..=end]` (`<= MAX_COMPACT_FAN_IN`) of
    /// same-tier (or smallest-bytes) runs so accumulated multi-GB runs are NOT rewritten on
    /// every flush. When `healing_defer_heavy` is true, only merges small runs
    /// (`<= HEALING_SMALL_RUN_MAX_BYTES`) unless total runs exceed `MAX_HEALING_RUNS_PER_SHARD`.
    fn compact_account_shard_locked(
        &self,
        shard: usize,
        healing_defer_heavy: bool,
    ) -> Result<(), SyncError> {
        self.compact_account_shard_to_limit_locked(shard, healing_defer_heavy, MAX_RUNS_PER_SHARD)
    }

    fn compact_account_shard_to_limit_locked(
        &self,
        shard: usize,
        healing_defer_heavy: bool,
        max_runs: usize,
    ) -> Result<(), SyncError> {
        loop {
            {
                let guard = self
                    .account_shard(shard)?
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                if guard.runs.len() <= max_runs {
                    return Ok(());
                }
                if healing_defer_heavy && guard.runs.len() <= MAX_HEALING_RUNS_PER_SHARD {
                    let sizes: Vec<u64> = guard.runs.iter().map(|r| r.size_bytes).collect();
                    if pick_small_healing_compaction_window_with_fan_in(&sizes, MAX_COMPACT_FAN_IN)
                        .is_none()
                    {
                        return Ok(());
                    }
                }
            }

            // Reserve `3..=MAX_COMPACT_FAN_IN + 1` transient FDs BEFORE selecting fan-in and
            // opening compaction inputs + output so concurrent shard compactions serialize cleanly
            // or narrow fan-in under tight `RLIMIT_NOFILE` instead of hitting `EMFILE`.
            let fd_guard =
                self.reserve_fds(false, shard, 3, MAX_COMPACT_FAN_IN.saturating_add(1))?;
            let max_fan_in = fd_guard
                .count()
                .saturating_sub(1)
                .clamp(2, MAX_COMPACT_FAN_IN);

            let (window, start_idx, new_file_id) = {
                let mut guard = self
                    .account_shard(shard)?
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                if guard.runs.len() <= max_runs {
                    return Ok(());
                }
                let sizes: Vec<u64> = guard.runs.iter().map(|r| r.size_bytes).collect();
                let (s, e) =
                    if healing_defer_heavy && guard.runs.len() <= MAX_HEALING_RUNS_PER_SHARD {
                        let Some(win) =
                            pick_small_healing_compaction_window_with_fan_in(&sizes, max_fan_in)
                        else {
                            return Ok(());
                        };
                        win
                    } else {
                        pick_tiered_compaction_window_with_fan_in(&sizes, max_fan_in)
                    };
                let mut slice = guard
                    .runs
                    .get(s..=e)
                    .ok_or(SyncError::FlatStatePoisoned)?
                    .to_vec();
                // Drop cloned `pending_sync_file` handles from the compaction snapshot immediately.
                for r in &mut slice {
                    r.pending_sync_file = None;
                }
                let file_id = guard.next_file_id;
                guard.next_file_id = guard.next_file_id.saturating_add(1);
                (slice, s, file_id)
            };

            let keep_tombstones = start_idx > 0;
            let logical_seq = window.last().map_or(0, |r| r.seq);
            // Compaction reads every byte of each input run (header + records + footer + EOF)
            // through a streaming SHA-256 verifier checked against `run.content_sha256` before
            // replacing `guard.runs` or unlinking any input. This detects silent page-cache
            // eviction/writeback corruption without issuing thousands of NVMe `fdatasync()`
            // barriers on doomed temporary input runs; `new_meta`'s own writing FD is
            // `sync_data()`ed before any manifest references it.
            let mut merged = AccountMergeIter::from_runs_for_compaction(&window, keep_tombstones)?;

            let old_file_ids: HashSet<u64> = window.iter().map(|r| r.file_id).collect();
            let old_entries: Vec<(u64, PathBuf)> =
                window.into_iter().map(|r| (r.file_id, r.path)).collect();
            let dir = account_shard_dir(&self.root_dir, shard);
            let new_meta =
                write_account_run_file_fallible_opt(&dir, new_file_id, logical_seq, &mut merged)?;
            if let Err(e) = merged.verify_all_compaction_inputs() {
                if let Some(meta) = &new_meta {
                    let _ = fs::remove_file(&meta.path);
                }
                return Err(e);
            }
            drop(merged);

            let mut defer_unlink = Vec::new();
            let mut immediate_unlink = Vec::new();
            {
                let mut guard = self
                    .account_shard(shard)?
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.runs.retain(|r| !old_file_ids.contains(&r.file_id));
                if let Some(mut meta) = new_meta {
                    fd_guard.attach_writer_lease(&mut meta.pending_sync_file);
                    guard.runs.push(meta);
                    guard.runs.sort_by_key(|r| r.seq);
                } else {
                    drop(fd_guard);
                }
                guard.runs_epoch = guard.runs_epoch.wrapping_add(1);
                for (fid, path) in old_entries {
                    if guard.committed_file_ids.contains(&fid) {
                        defer_unlink.push(path);
                    } else {
                        immediate_unlink.push(path);
                    }
                }
            }
            if !defer_unlink.is_empty() {
                self.retired_committed_files
                    .lock()
                    .map_err(|_| SyncError::FlatStatePoisoned)?
                    .extend(defer_unlink);
            }
            for p in immediate_unlink {
                let _ = fs::remove_file(p);
            }
        }
    }

    /// Size-tiered contiguous compaction for a storage shard (P1-10 + P1-3).
    /// Writes sorted slots into one file per byte-shard. Readers do not see them yet.
    fn write_storage_runs_by_byte(
        &self,
        shard: usize,
        entries: &mut dyn Iterator<Item = Result<(H256, H256, Option<U256>), SyncError>>,
    ) -> Result<Vec<StorageRunMeta>, SyncError> {
        let dir = storage_shard_dir(&self.root_dir, shard);
        let next_ids = || -> Result<(u64, u64), SyncError> {
            Ok(self
                .storage_shard(shard)?
                .write()
                .map_err(|_| SyncError::FlatStatePoisoned)?
                .next_run_ids())
        };
        write_storage_runs_by_byte(&dir, next_ids, entries)
    }

    fn compact_storage_shard_locked(
        &self,
        shard: usize,
        healing_defer_heavy: bool,
    ) -> Result<(), SyncError> {
        self.compact_storage_shard_to_limit_locked(
            shard,
            healing_defer_heavy,
            self.storage_run_limit,
        )
    }

    /// Runs a byte-shard may have while it is healed before large ones are merged.
    pub(crate) fn storage_healing_run_limit(&self) -> usize {
        self.storage_run_limit
            .saturating_add(MAX_HEALING_RUNS_PER_SHARD - MAX_RUNS_PER_SHARD)
    }

    fn compact_storage_shard_to_limit_locked(
        &self,
        shard: usize,
        healing_defer_heavy: bool,
        max_runs: usize,
    ) -> Result<(), SyncError> {
        let healing_run_limit = self.storage_healing_run_limit();
        let started = Instant::now();
        let mut merged_bytes = 0u64;
        let result = self.merge_storage_runs_to_limit_locked(
            shard,
            healing_defer_heavy,
            max_runs,
            healing_run_limit,
            &mut merged_bytes,
        );
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_secs(2) {
            info!(
                shard,
                max_runs,
                merged_mib = merged_bytes >> 20,
                elapsed_ms = elapsed.as_millis(),
                "Slow merge of staged storage runs"
            );
        }
        result
    }

    fn merge_storage_runs_to_limit_locked(
        &self,
        shard: usize,
        healing_defer_heavy: bool,
        max_runs: usize,
        healing_run_limit: usize,
        merged_bytes: &mut u64,
    ) -> Result<(), SyncError> {
        loop {
            {
                let guard = self
                    .storage_shard(shard)?
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                if guard
                    .pick_merge(
                        max_runs,
                        healing_defer_heavy.then_some(healing_run_limit),
                        MAX_COMPACT_FAN_IN,
                    )
                    .is_none()
                {
                    return Ok(());
                }
            }

            // Reserve `3..=MAX_COMPACT_FAN_IN + 1` transient FDs BEFORE selecting fan-in and
            // opening compaction inputs + output so concurrent shard compactions serialize cleanly
            // or narrow fan-in under tight `RLIMIT_NOFILE` instead of hitting `EMFILE`.
            let fd_guard =
                self.reserve_fds(true, shard, 3, MAX_COMPACT_FAN_IN.saturating_add(1))?;
            let max_fan_in = fd_guard
                .count()
                .saturating_sub(1)
                .clamp(2, MAX_COMPACT_FAN_IN);

            let (window, keep_tombstones, new_file_id) = {
                let mut guard = self
                    .storage_shard(shard)?
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                let Some((window, is_oldest)) = guard.pick_merge(
                    max_runs,
                    healing_defer_heavy.then_some(healing_run_limit),
                    max_fan_in,
                ) else {
                    return Ok(());
                };
                let file_id = guard.next_file_id;
                guard.next_file_id = guard.next_file_id.saturating_add(1);
                (window, !is_oldest, file_id)
            };

            let logical_seq = window.last().map_or(0, |r| r.seq);
            // Compaction reads every byte of each input run (header + records + footer + EOF)
            // through a streaming SHA-256 verifier checked against `run.content_sha256` before
            // replacing `guard.runs` or unlinking any input. This detects silent page-cache
            // eviction/writeback corruption without issuing thousands of NVMe `fdatasync()`
            // barriers on doomed temporary input runs; `new_meta`'s own writing FD is
            // `sync_data()`ed before any manifest references it.
            let _wait = Wait::ShardCompaction.start();
            *merged_bytes = window
                .iter()
                .fold(*merged_bytes, |sum, run| sum.saturating_add(run.size_bytes));
            let mut merged = StorageMergeIter::from_runs_for_compaction(&window, keep_tombstones)?;

            let old_file_ids: HashSet<u64> = window.iter().map(|r| r.file_id).collect();
            let old_entries: Vec<(u64, PathBuf)> =
                window.into_iter().map(|r| (r.file_id, r.path)).collect();
            let dir = storage_shard_dir(&self.root_dir, shard);
            let new_meta =
                write_storage_run_file_fallible_opt(&dir, new_file_id, logical_seq, &mut merged)?;
            if let Err(e) = merged.verify_all_compaction_inputs() {
                if let Some(meta) = &new_meta {
                    let _ = fs::remove_file(&meta.path);
                }
                return Err(e);
            }
            drop(merged);

            let mut defer_unlink = Vec::new();
            let mut immediate_unlink = Vec::new();
            {
                let mut guard = self
                    .storage_shard(shard)?
                    .write()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard.runs.retain(|r| !old_file_ids.contains(&r.file_id));
                if let Some(mut meta) = new_meta {
                    fd_guard.attach_writer_lease(&mut meta.pending_sync_file);
                    guard.runs.push(meta);
                    guard.runs.sort_by_key(|r| r.seq);
                } else {
                    drop(fd_guard);
                }
                guard.runs_epoch = guard.runs_epoch.wrapping_add(1);
                for (fid, path) in old_entries {
                    if guard.committed_file_ids.contains(&fid) {
                        defer_unlink.push(path);
                    } else {
                        immediate_unlink.push(path);
                    }
                }
            }
            if !defer_unlink.is_empty() {
                self.retired_committed_files
                    .lock()
                    .map_err(|_| SyncError::FlatStatePoisoned)?
                    .extend(defer_unlink);
            }
            for p in immediate_unlink {
                let _ = fs::remove_file(p);
            }
        }
    }

    /// Iterate all live accounts in a single shard in ascending order (for parallel 16-shard scans).
    pub fn iter_account_shard_all(&self, shard: usize) -> Result<LiveAccountIter, SyncError> {
        self.open_account_shard_range_with_extra(shard, H256::zero(), H256::repeat_byte(0xff), 0)
    }

    /// Iterate all live accounts in a single shard while reserving `extra_fds` additional
    /// descriptors inside the returned [`LiveAccountIter`]'s waitable streaming lease (e.g. `+1`
    /// for spilled `VerifiedStorageRoots` batch reads during resume), compacting oversized shards
    /// so `retained_runs + extra_fds` fits strictly within live headroom even at wave width `1`.
    pub(crate) fn iter_account_shard_all_with_extra_fds(
        &self,
        shard: usize,
        extra_fds: usize,
    ) -> Result<LiveAccountIter, SyncError> {
        self.open_account_shard_range_with_extra(
            shard,
            H256::zero(),
            H256::repeat_byte(0xff),
            extra_fds,
        )
    }

    /// Iterate live accounts in a single shard starting from inclusive `lo` in ascending order
    /// (O(log N) sparse-index seek for streaming disk-backed storage feeders).
    pub fn iter_account_shard_from(
        &self,
        shard: usize,
        lo: H256,
    ) -> Result<LiveAccountIter, SyncError> {
        self.open_account_shard_range_with_extra(shard, lo, H256::repeat_byte(0xff), 0)
    }

    /// Up to `limit` `(account_hash, storage_root)` pairs of accounts with storage in `shard`,
    /// ascending from inclusive `from`. Fewer than `limit` means the shard is exhausted.
    pub fn contracts_in_shard_from(
        &self,
        shard: usize,
        from: H256,
        limit: usize,
    ) -> Result<Vec<(H256, H256)>, SyncError> {
        self.iter_account_shard_from(shard, from)?
            .filter_map(|entry| match entry {
                Ok((acct, state)) => (state.storage_root != *EMPTY_TRIE_HASH)
                    .then_some(Ok((acct, state.storage_root))),
                Err(err) => Some(Err(err)),
            })
            .take(limit)
            .collect()
    }

    /// Accounts of `expected` (ascending `(account_hash, storage_root)` pairs within `shard`) that
    /// are missing or have another storage root.
    pub fn accounts_with_other_root(
        &self,
        shard: usize,
        expected: &[(H256, H256)],
    ) -> Result<Vec<H256>, SyncError> {
        let (Some(&(first, _)), Some(&(last, _))) = (expected.first(), expected.last()) else {
            return Ok(Vec::new());
        };
        let mut other = Vec::new();
        let mut expected = expected.iter().copied().peekable();
        for entry in self.open_account_shard_range(shard, first, last)? {
            let (acct, state) = entry?;
            while let Some((missing, _)) = expected.next_if(|&(key, _)| key < acct) {
                other.push(missing);
            }
            if let Some((_, root)) = expected.next_if(|&(key, _)| key == acct)
                && root != state.storage_root
            {
                other.push(acct);
            }
        }
        other.extend(expected.map(|(missing, _)| missing));
        Ok(other)
    }

    fn open_account_shard_range(
        &self,
        shard: usize,
        lo: H256,
        hi: H256,
    ) -> Result<LiveAccountIter, SyncError> {
        self.open_account_shard_range_with_extra(shard, lo, hi, 0)
    }

    fn open_account_shard_range_with_extra(
        &self,
        shard: usize,
        lo: H256,
        hi: H256,
        extra_fds: usize,
    ) -> Result<LiveAccountIter, SyncError> {
        let mut compacted = false;
        loop {
            let needed = {
                let guard = self
                    .account_shard(shard)?
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                guard
                    .runs
                    .iter()
                    .filter(|r| r.max_key >= lo && r.min_key <= hi)
                    .count()
            };
            let reserve_total = needed.saturating_add(extra_fds);
            let fd_guard = if reserve_total > 0 {
                match self.try_reserve_fds(false, shard, reserve_total, reserve_total)? {
                    FdReserveOutcome::Granted(guard) => Some(guard),
                    FdReserveOutcome::InsufficientHeadroom {
                        effective_avail,
                        err,
                        ..
                    } => {
                        if !compacted && needed > 1 && effective_avail >= 3 {
                            compacted = true;
                            let max_runs_fitting = effective_avail.saturating_sub(extra_fds).max(1);
                            let target_cap = effective_avail
                                .saturating_sub(1)
                                .min(max_runs_fitting)
                                .clamp(1, needed.saturating_sub(1));
                            let _io_guard = self
                                .account_io_lock(shard)?
                                .lock()
                                .map_err(|_| SyncError::FlatStatePoisoned)?;
                            self.compact_account_shard_to_limit_locked(shard, false, target_cap)?;
                            continue;
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            let storage_runs_in_shard = self
                .storage_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?
                .runs
                .len();
            let guard = self
                .account_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            let actual_overlapping = guard
                .runs
                .iter()
                .filter(|r| r.max_key >= lo && r.min_key <= hi)
                .count();
            if actual_overlapping > needed {
                drop(guard);
                drop(fd_guard);
                continue;
            }
            let read_buf_cap = bulk_read_buf_capacity_for_runs(
                actual_overlapping.saturating_add(storage_runs_in_shard),
            );
            let overlay_slice: Vec<(H256, Option<AccountState>)> = guard
                .overlay
                .range(lo..=hi)
                .map(|(k, v)| (*k, *v))
                .collect();
            let inner = AccountMergeIter::from_runs(
                &guard.runs,
                Some(overlay_slice),
                lo,
                hi,
                false,
                read_buf_cap,
            )?;
            let retained_file_sources = inner.open_file_source_count();
            drop(guard);
            // Atomically convert physically opened file sources into a streaming reader lease
            // while keeping unmaterialized `extra_fds` charged in `reserved_fds` so Linux
            // `/proc/self/fd` accounting never loses the promised descriptor before it is opened.
            let (fd_lease, extra_fd_guard) = match fd_guard {
                Some(g) => g.convert_to_reader_lease_keeping_reserved(
                    retained_file_sources,
                    extra_fds,
                    ReaderLeaseKind::Streaming,
                ),
                None => (None, None),
            };
            return Ok(LiveAccountIter {
                inner,
                _fd_lease: fd_lease,
                _extra_fd_guard: extra_fd_guard,
            });
        }
    }

    /// Collect up to `limit` live account hashes in `shard` within inclusive `[lo, hi]`
    /// (excluding optional `keep`), returning `(accounts, next_lo)` so callers can release
    /// `cache` before flushing overlays or invoking callbacks that open storage readers.
    fn collect_live_accounts_chunk_cached(
        &self,
        cache: &mut AccountShardReaderCache,
        shard: usize,
        lo: H256,
        hi: H256,
        keep: Option<H256>,
        limit: usize,
    ) -> Result<(Vec<H256>, Option<H256>), SyncError> {
        if lo > hi || limit == 0 {
            return Ok((Vec::new(), None));
        }
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let iter = CachedAccountMergeIter::new(runs, overlay_slice, lo, hi)?;
        let mut out = Vec::with_capacity(limit.min(DELETE_STREAM_BATCH_SIZE));
        for item in iter {
            let (acct, _) = item?;
            if keep == Some(acct) {
                continue;
            }
            out.push(acct);
            if out.len() >= limit {
                let next_lo = inc_h256_opt(acct).filter(|&k| k <= hi);
                return Ok((out, next_lo));
            }
        }
        Ok((out, None))
    }

    /// Stream-delete every live account in inclusive `[lo, hi]` except optional `keep`,
    /// reusing open shard readers from `cache` (releasing `cache` before any non-empty tombstone
    /// chunk or `on_deleted` callback so nested storage scans and account overlay flushes never
    /// collide with open account reader descriptors under tight `RLIMIT_NOFILE`).
    pub fn delete_account_range_cached(
        &self,
        cache: &mut AccountShardReaderCache,
        lo: H256,
        hi: H256,
        keep: Option<H256>,
        mut on_deleted_batch: impl FnMut(&[H256]) -> Result<(), SyncError>,
    ) -> Result<u64, SyncError> {
        if lo > hi {
            return Ok(0);
        }
        let first_shard = shard_for_account(lo);
        let last_shard = shard_for_account(hi);
        let mut total_deleted = 0u64;
        for shard in first_shard..=last_shard {
            let shard_u8 = u8::try_from(shard).map_err(|_| SyncError::FlatStatePoisoned)?;
            let mut shard_min = H256::zero();
            shard_min.0[0] = shard_u8 << 4;
            let mut shard_max = H256::repeat_byte(0xff);
            shard_max.0[0] = (shard_u8 << 4) | 0x0f;
            let shard_lo = lo.max(shard_min);
            let shard_hi = hi.min(shard_max);
            let mut cursor = Some(shard_lo);
            while let Some(cur_lo) = cursor {
                let (chunk, next_lo) = self.collect_live_accounts_chunk_cached(
                    cache,
                    shard,
                    cur_lo,
                    shard_hi,
                    keep,
                    DELETE_STREAM_BATCH_SIZE,
                )?;
                if !chunk.is_empty() {
                    // Release account reader FDs BEFORE tombstoning (which may flush the account
                    // overlay) and BEFORE invoking `on_deleted_batch` (which opens storage readers
                    // once across the entire same-shard batch).
                    cache.clear();
                    self.tombstone_account_chunk(shard, &chunk)?;
                    on_deleted_batch(&chunk)?;
                    total_deleted = total_deleted
                        .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                }
                cursor = next_lo;
            }
        }
        Ok(total_deleted)
    }

    /// Stream-delete every live storage slot for `account_hash` in `[slot_lo, slot_hi]`
    /// except optional `keep`, reusing open shard readers from `cache`.
    pub fn delete_slot_range_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
        keep: Option<H256>,
    ) -> Result<(), SyncError> {
        if slot_lo > slot_hi {
            return Ok(());
        }
        let shard = shard_for_account(account_hash);
        let mut cursor = Some(slot_lo);
        while let Some(cur_lo) = cursor {
            let (chunk, next_lo) = self.collect_live_slots_chunk_cached(
                cache,
                shard,
                account_hash,
                cur_lo,
                slot_hi,
                keep,
                DELETE_STREAM_BATCH_SIZE,
            )?;
            if !chunk.is_empty() {
                self.tombstone_storage_chunk_releasing_cache(cache, shard, account_hash, chunk)?;
            }
            cursor = next_lo;
        }
        Ok(())
    }

    /// Collect tombstones for every live storage slot of `account_hash` in `[slot_lo, slot_hi]`
    /// except optional `keep` into `batch`, reusing open shard readers from `cache` without
    /// mutating the shard overlay mid-response (releasing `cache` before auto-flushing if `batch`
    /// exceeds the bounded overlay flush limit so giant deletions stay O(1) RAM and FD-safe).
    pub fn collect_delete_slot_range_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
        keep: Option<H256>,
        batch: &mut StorageHealWriteBatch,
    ) -> Result<(), SyncError> {
        if slot_lo > slot_hi {
            return Ok(());
        }
        let shard = shard_for_account(account_hash);
        let mut cursor = Some(slot_lo);
        while let Some(cur_lo) = cursor {
            let (chunk, next_lo) = self.collect_live_slots_chunk_cached(
                cache,
                shard,
                account_hash,
                cur_lo,
                slot_hi,
                keep,
                DELETE_STREAM_BATCH_SIZE,
            )?;
            for slot in chunk {
                batch.push_tombstone(account_hash, slot);
            }
            if batch
                .per_shard
                .get(shard)
                .is_some_and(|v| v.len() >= STORAGE_HEAL_BATCH_FLUSH_LIMIT)
            {
                cache.clear();
                self.flush_storage_heal_write_batch_shard(shard, batch)?;
            }
            cursor = next_lo;
        }
        Ok(())
    }

    #[cfg(test)]
    fn for_each_live_slot_in_range_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        shard: usize,
        account_hash: H256,
        slot_lo: H256,
        slot_hi: H256,
        mut f: impl FnMut(H256, U256) -> Result<(), SyncError>,
    ) -> Result<(), SyncError> {
        let lo = (account_hash, slot_lo);
        let hi = (account_hash, slot_hi);
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?;
        for item in iter {
            let (_, slot, val) = item?;
            f(slot, val)?;
        }
        Ok(())
    }

    /// Inspect all 16 children of an account `Node::Branch` at `path` (`1 <= path.len() < 64`)
    /// in ONE SINGLE streaming pass over `[lo(path), hi(path)]` using `cache`, simultaneously:
    /// - computing exact local MPT hashes for every `BranchChildAction::HashChild` nibble, and
    /// - streaming tombstones for every `BranchChildAction::DeleteEmpty` nibble in O(1) RAM.
    pub fn inspect_account_branch_cached(
        &self,
        cache: &mut AccountShardReaderCache,
        path: &Nibbles,
        actions: &[BranchChildAction; 16],
        mut on_deleted_batch: impl FnMut(&[H256]) -> Result<(), SyncError>,
    ) -> Result<[Option<H256>; 16], SyncError> {
        let depth = path.len();
        debug_assert!((1..64).contains(&depth));
        let shard = usize::from(
            *path
                .as_ref()
                .first()
                .ok_or(SyncError::InvalidRangeReceived)?,
        );
        let (lo, hi) = nibble_prefix_range(path);
        let mut child_hashes: [Option<H256>; 16] = [None; 16];
        let mut buf = Vec::with_capacity(512);
        let mut cursor = Some(lo);

        while let Some(cur_lo) = cursor {
            let mut pending_delete: Vec<H256> = Vec::new();
            let mut resume_at: Option<H256> = None;
            {
                let (runs, overlay_slice) = cache.prepare_shard(self, shard, cur_lo, hi)?;
                let mut iter =
                    CachedAccountMergeIter::new(runs, overlay_slice, cur_lo, hi)?.peekable();

                while let Some(peek_res) = iter.peek() {
                    let nib = match peek_res {
                        Ok((k, _)) => nibble_at(*k, depth),
                        Err(_) => {
                            if let Some(Err(e)) = iter.next() {
                                return Err(e);
                            }
                            break;
                        }
                    };
                    let nib_idx = usize::from(nib);
                    let Some(&action) = actions.get(nib_idx) else {
                        return Err(SyncError::InvalidRangeReceived);
                    };
                    match action {
                        BranchChildAction::SkipInline => {
                            while let Some(peek_res) = iter.peek() {
                                match peek_res {
                                    Ok((k, _)) if nibble_at(*k, depth) == nib => {
                                        let _ = iter.next();
                                    }
                                    Err(_) => {
                                        if let Some(Err(e)) = iter.next() {
                                            return Err(e);
                                        }
                                    }
                                    _ => break,
                                }
                            }
                        }
                        BranchChildAction::DeleteEmpty => {
                            let mut last_del: Option<H256> = None;
                            while let Some(peek_res) = iter.peek() {
                                match peek_res {
                                    Ok((k, _)) if nibble_at(*k, depth) == nib => {
                                        if let Some(Ok((del_key, _))) = iter.next() {
                                            last_del = Some(del_key);
                                            pending_delete.push(del_key);
                                            if pending_delete.len() >= DELETE_STREAM_BATCH_SIZE {
                                                break;
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        if let Some(Err(e)) = iter.next() {
                                            return Err(e);
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            if let Some(last) = last_del {
                                resume_at = inc_h256_opt(last).filter(|&k| k <= hi);
                                // Exit inner `iter` scope so `cache.clear()` can release account
                                // reader FDs BEFORE tombstoning (may flush) and `on_deleted`
                                // (which opens storage readers).
                                break;
                            }
                        }
                        BranchChildAction::HashChild => {
                            let mut child_iter = std::iter::from_fn(|| match iter.peek() {
                                Some(Ok((k, _))) if nibble_at(*k, depth) == nib => {
                                    iter.next().map(|res| {
                                        res.map(|(k, acct)| {
                                            (
                                                Nibbles::from_bytes(&k.0)
                                                    .slice(depth.saturating_add(1), 65),
                                                acct.encode_to_vec(),
                                            )
                                        })
                                    })
                                }
                                Some(Err(_)) => iter.next().map(|res| match res {
                                    Err(e) => Err(e),
                                    Ok(_) => unreachable!(),
                                }),
                                _ => None,
                            });
                            if let Some(node) = hash_sorted_subtrie_stream(&mut child_iter)?
                                && let Some(slot_out) = child_hashes.get_mut(nib_idx)
                            {
                                *slot_out = Some(
                                    node.compute_hash_no_alloc(&mut buf, &NativeCrypto)
                                        .finalize(&NativeCrypto),
                                );
                            }
                        }
                    }
                }
            }
            if !pending_delete.is_empty() {
                cache.clear();
                self.tombstone_account_chunk(shard, &pending_delete)?;
                on_deleted_batch(&pending_delete)?;
                cursor = resume_at;
            } else {
                cursor = None;
            }
        }

        Ok(child_hashes)
    }

    /// Inspect all 16 children of a storage `Node::Branch` at `storage_path` (`storage_path.len() < 64`)
    /// in ONE SINGLE streaming pass over `[lo(storage_path), hi(storage_path)]` using `cache`,
    /// recording any `DeleteEmpty` tombstones into `write_batch` instead of acquiring write locks per nibble.
    pub fn inspect_storage_branch_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
        storage_path: &Nibbles,
        actions: &[BranchChildAction; 16],
        write_batch: &mut StorageHealWriteBatch,
    ) -> Result<[Option<H256>; 16], SyncError> {
        let depth = storage_path.len();
        debug_assert!(depth < 64);
        let shard = shard_for_account(account_hash);
        let (slot_lo, slot_hi) = nibble_prefix_range(storage_path);
        let hi = (account_hash, slot_hi);
        let mut child_hashes: [Option<H256>; 16] = [None; 16];
        let mut buf = Vec::with_capacity(512);
        let mut cursor = Some(slot_lo);

        while let Some(cur_lo) = cursor {
            if write_batch
                .per_shard
                .get(shard)
                .is_some_and(|v| v.len() >= STORAGE_HEAL_BATCH_FLUSH_LIMIT)
            {
                cache.clear();
                self.flush_storage_heal_write_batch_shard(shard, write_batch)?;
            }
            let lo = (account_hash, cur_lo);
            let mut need_flush = false;
            let mut resume_at: Option<H256> = None;
            {
                let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
                let mut iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?.peekable();

                while let Some(peek_res) = iter.peek() {
                    let nib = match peek_res {
                        Ok((_, slot, _)) => nibble_at(*slot, depth),
                        Err(_) => {
                            if let Some(Err(e)) = iter.next() {
                                return Err(e);
                            }
                            break;
                        }
                    };
                    let nib_idx = usize::from(nib);
                    let Some(&action) = actions.get(nib_idx) else {
                        return Err(SyncError::InvalidRangeReceived);
                    };
                    match action {
                        BranchChildAction::SkipInline => {
                            while let Some(peek_res) = iter.peek() {
                                match peek_res {
                                    Ok((_, slot, _)) if nibble_at(*slot, depth) == nib => {
                                        let _ = iter.next();
                                    }
                                    Err(_) => {
                                        if let Some(Err(e)) = iter.next() {
                                            return Err(e);
                                        }
                                    }
                                    _ => break,
                                }
                            }
                        }
                        BranchChildAction::DeleteEmpty => {
                            while let Some(peek_res) = iter.peek() {
                                match peek_res {
                                    Ok((_, slot, _)) if nibble_at(*slot, depth) == nib => {
                                        if let Some(Ok((_, del_slot, _))) = iter.next() {
                                            write_batch.push_tombstone(account_hash, del_slot);
                                            if write_batch.per_shard.get(shard).is_some_and(|v| {
                                                v.len() >= STORAGE_HEAL_BATCH_FLUSH_LIMIT
                                            }) {
                                                need_flush = true;
                                                resume_at = inc_h256_opt(del_slot)
                                                    .filter(|&s| s <= slot_hi);
                                                break;
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        if let Some(Err(e)) = iter.next() {
                                            return Err(e);
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            if need_flush {
                                break;
                            }
                        }
                        BranchChildAction::HashChild => {
                            let mut child_iter = std::iter::from_fn(|| match iter.peek() {
                                Some(Ok((_, slot, _))) if nibble_at(*slot, depth) == nib => {
                                    iter.next().map(|res| {
                                        res.map(|(_, s, val)| {
                                            (
                                                Nibbles::from_bytes(&s.0)
                                                    .slice(depth.saturating_add(1), 65),
                                                val.encode_to_vec(),
                                            )
                                        })
                                    })
                                }
                                Some(Err(_)) => iter.next().map(|res| match res {
                                    Err(e) => Err(e),
                                    Ok(_) => unreachable!(),
                                }),
                                _ => None,
                            });
                            if let Some(node) = hash_sorted_subtrie_stream(&mut child_iter)?
                                && let Some(slot_out) = child_hashes.get_mut(nib_idx)
                            {
                                *slot_out = Some(
                                    node.compute_hash_no_alloc(&mut buf, &NativeCrypto)
                                        .finalize(&NativeCrypto),
                                );
                            }
                        }
                    }
                }
            }
            if need_flush {
                cache.clear();
                self.flush_storage_heal_write_batch_shard(shard, write_batch)?;
                cursor = resume_at;
            } else {
                cursor = None;
            }
        }

        Ok(child_hashes)
    }

    /// Build a parallel 16-shard streaming MPT hash index over all staged accounts.
    ///
    /// Compute an FD-headroom-aware parallel shard wave width (`1..=MAX_PARALLEL_ACCOUNT_SCAN_SHARDS`)
    /// so full and incremental multi-shard account scans automatically narrow their wave width
    /// under tight `RLIMIT_NOFILE` instead of oversubscribing cached or streaming reader FDs.
    fn adaptive_account_scan_wave_width(&self) -> usize {
        self.adaptive_account_scan_wave_width_with_extra_fds(0)
    }

    /// Compute a headroom-aware parallel account-scan wave width (`1..=MAX_PARALLEL_ACCOUNT_SCAN_SHARDS`),
    /// charging `extra_fds_per_shard` additional descriptors per shard (e.g. `+1` when resume scans
    /// also open spilled `VerifiedStorageRoots` files alongside each shard reader).
    pub(crate) fn adaptive_account_scan_wave_width_with_extra_fds(
        &self,
        extra_fds_per_shard: usize,
    ) -> usize {
        let max_acct_runs = self
            .account_shards
            .iter()
            .filter_map(|lock| lock.read().ok().map(|g| g.runs.len()))
            .max()
            .unwrap_or(1)
            .max(1)
            .saturating_add(extra_fds_per_shard);
        self.adaptive_shard_wave_width(max_acct_runs, MAX_PARALLEL_ACCOUNT_SCAN_SHARDS)
    }

    /// [`Self::build_account_hash_index_on`] without threads.
    #[cfg(test)]
    pub fn build_account_hash_index(
        &self,
        max_cache_depth: usize,
    ) -> Result<(H256, FlatAccountHashIndex), SyncError> {
        self.build_account_hash_index_on(max_cache_depth, None)
    }

    /// Populates exact `SubtrieSummary` buckets at depth `max_cache_depth` (clamped to `<= 5`)
    /// in a single O(1)-RAM pass per shard and propagates bottom-up `depth -> 0` so subsequent
    /// healing waves update ONLY dirty leaf buckets in O(dirty) time without rescanning shards.
    /// Scans on `threads`, or one shard after another without them.
    pub(crate) fn build_account_hash_index_on(
        &self,
        max_cache_depth: usize,
        threads: Option<&rayon::ThreadPool>,
    ) -> Result<(H256, FlatAccountHashIndex), SyncError> {
        let depth = max_cache_depth.min(MAX_FLAT_ACCOUNT_CACHE_DEPTH);
        let mut index = FlatAccountHashIndex::empty(depth);

        if depth == 0 {
            let summary = self.compute_account_subtrie_summary_all()?;
            let mut buf = Vec::with_capacity(512);
            index.set_slot_summary(0, 0, summary, &mut buf);
            let root = index.root_hash().unwrap_or(*EMPTY_TRIE_HASH);
            return Ok((root, index));
        }

        let scan_wave_width = self.adaptive_account_scan_wave_width();

        let mut shard_buckets: Vec<Result<Vec<(usize, SubtrieSummary)>, SyncError>> =
            Vec::with_capacity(SHARD_COUNT);
        for wave_start in (0..SHARD_COUNT).step_by(scan_wave_width) {
            let wave_end = wave_start.saturating_add(scan_wave_width).min(SHARD_COUNT);
            let scan = |shard: usize| -> Result<Vec<(usize, SubtrieSummary)>, SyncError> {
                let mut iter = self
                    .open_account_shard_range(shard, H256::zero(), H256::repeat_byte(0xff))?
                    .peekable();
                let mut out = Vec::new();
                let mut scratch = SubtrieHashScratch::new();
                let mut buf = Vec::with_capacity(512);
                while let Some(peek_res) = iter.peek() {
                    let first_key = match peek_res {
                        Ok((k, _)) => *k,
                        Err(_) => {
                            if let Some(Err(e)) = iter.next() {
                                return Err(e);
                            }
                            break;
                        }
                    };
                    let bucket_idx = key_prefix_index(first_key, depth);
                    let mut bucket_iter = std::iter::from_fn(|| match iter.peek() {
                        Some(Ok((k, _))) if key_prefix_index(*k, depth) == bucket_idx => {
                            iter.next().map(|res| {
                                res.map(|(k, acct)| {
                                    (
                                        Nibbles::from_bytes(&k.0).slice(depth, 65),
                                        acct.encode_to_vec(),
                                    )
                                })
                            })
                        }
                        Some(Err(_)) => iter.next().map(|res| match res {
                            Err(e) => Err(e),
                            Ok(_) => unreachable!(),
                        }),
                        _ => None,
                    });
                    if let Some(node) =
                        hash_sorted_subtrie_stream_with_scratch(&mut bucket_iter, &mut scratch)?
                    {
                        let summary = SubtrieSummary::from_node(node, &mut buf);
                        out.push((bucket_idx, summary));
                    }
                }
                Ok(out)
            };
            let wave = wave_start..wave_end;
            shard_buckets.extend(match threads {
                Some(threads) => threads.install(|| wave.into_par_iter().map(scan).collect()),
                None => wave.map(scan).collect::<Vec<_>>(),
            });
        }

        let mut buf = Vec::with_capacity(512);
        let mut active_parents: Vec<usize> = Vec::new();
        for res in shard_buckets {
            for (bucket_idx, summary) in res? {
                index.set_slot_summary(depth, bucket_idx, summary, &mut buf);
                active_parents.push(bucket_idx >> 4);
            }
        }

        index.propagate_up_from(depth, active_parents, &mut buf);
        let root = index.root_hash().unwrap_or(*EMPTY_TRIE_HASH);
        Ok((root, index))
    }

    fn compute_account_subtrie_summary_all(&self) -> Result<SubtrieSummary, SyncError> {
        let mut rlp_iter = self
            .iter_all_accounts()
            .map(|res| res.map(|(k, acct)| (Nibbles::from_bytes(&k.0), acct.encode_to_vec())));
        let Some(node) = hash_sorted_subtrie_stream(&mut rlp_iter)? else {
            return Ok(SubtrieSummary::Empty);
        };
        let mut buf = Vec::with_capacity(512);
        Ok(SubtrieSummary::from_node(node, &mut buf))
    }

    fn compute_account_bucket_summary_cached(
        &self,
        cache: &mut AccountShardReaderCache,
        path: &Nibbles,
    ) -> Result<SubtrieSummary, SyncError> {
        let depth = path.len();
        debug_assert!(depth >= 1);
        let shard = usize::from(
            *path
                .as_ref()
                .first()
                .ok_or(SyncError::InvalidRangeReceived)?,
        );
        let (lo, hi) = nibble_prefix_range(path);
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let iter = CachedAccountMergeIter::new(runs, overlay_slice, lo, hi)?;
        let mut rlp_iter = iter.map(|res| {
            res.map(|(k, acct)| {
                let suffix = Nibbles::from_bytes(&k.0).slice(depth, 65);
                (suffix, acct.encode_to_vec())
            })
        });
        let Some(node) = hash_sorted_subtrie_stream(&mut rlp_iter)? else {
            return Ok(SubtrieSummary::Empty);
        };
        let mut buf = Vec::with_capacity(512);
        Ok(SubtrieSummary::from_node(node, &mut buf))
    }

    /// Build a per-contract storage MPT hash index in one streaming sequential pass.
    #[cfg(test)]
    pub fn build_storage_hash_index(
        &self,
        account_hash: H256,
        max_cache_depth: usize,
    ) -> Result<(H256, FlatStorageHashIndex), SyncError> {
        let mut cache = StorageShardReaderCache::new();
        match self.build_storage_hash_index_until_cached(
            &mut cache,
            account_hash,
            max_cache_depth,
            u64::MAX,
            None,
            None,
        )? {
            StorageIndexBuildOutcome::Ready(root, idx) => Ok((root, idx)),
            _ => Err(io_err("unbounded storage hash index build interrupted")),
        }
    }

    /// Build a per-contract storage MPT hash index, checking `staleness_timestamp`,
    /// optional `(prep_deadline, has_ready)`, and optional `cancel_flag` every 4,096 raw merge
    /// steps (including tombstones and shadowed duplicates) while reusing open shard file handles
    /// from `cache` (P1-3 / P1-6 / P1-9). When `has_ready` transitions to `true` from any
    /// concurrent worker, the deadline activates dynamically so a huge contract on one shard
    /// never starves ready contracts on other shards.
    pub fn build_storage_hash_index_until_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
        max_cache_depth: usize,
        staleness_timestamp: u64,
        prep_deadline: Option<(Instant, &AtomicBool)>,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<StorageIndexBuildOutcome, SyncError> {
        if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Ok(StorageIndexBuildOutcome::PrepBudgetExceeded);
        }
        let depth = max_cache_depth.min(STORAGE_HASH_CACHE_DEPTH);
        let shard = shard_for_account(account_hash);
        let lo = (account_hash, H256::zero());
        let hi = (account_hash, H256::repeat_byte(0xff));
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let mut raw_iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?;
        let mut ops = 0usize;
        let hit_stale = Cell::new(false);
        let hit_prep_budget = Cell::new(false);

        let mut step_iter = std::iter::from_fn(|| {
            match raw_iter.next_until(staleness_timestamp, prep_deadline, cancel_flag, &mut ops)? {
                Ok(StorageStep::Item(slot_hash, val)) => Some(Ok((slot_hash, val))),
                Ok(StorageStep::Stale) => {
                    hit_stale.set(true);
                    None
                }
                Ok(StorageStep::PrepBudgetExceeded) => {
                    hit_prep_budget.set(true);
                    None
                }
                Err(e) => Some(Err(e)),
            }
        })
        .peekable();

        let mut idx = FlatStorageHashIndex::empty(depth);
        let mut scratch = SubtrieHashScratch::new();
        let mut buf = Vec::with_capacity(512);

        if depth == 0 {
            let mut rlp_iter = step_iter.map(|res| {
                res.map(|(slot_hash, val)| (Nibbles::from_bytes(&slot_hash.0), val.encode_to_vec()))
            });
            let built = hash_sorted_subtrie_stream_with_scratch(&mut rlp_iter, &mut scratch)?;
            if hit_stale.get() {
                return Ok(StorageIndexBuildOutcome::Stale);
            }
            if hit_prep_budget.get() {
                return Ok(StorageIndexBuildOutcome::PrepBudgetExceeded);
            }
            if let Some(node) = built {
                let summary = SubtrieSummary::from_node(node, &mut buf);
                idx.set_node(Nibbles::default(), summary, &mut buf);
            }
            let root = idx.root_hash().unwrap_or(*EMPTY_TRIE_HASH);
            return Ok(StorageIndexBuildOutcome::Ready(root, idx));
        }

        let mut active_parents: HashSet<Nibbles> = HashSet::new();
        while let Some(peek_res) = step_iter.peek() {
            let first_slot = match peek_res {
                Ok((slot, _)) => *slot,
                Err(_) => {
                    if let Some(Err(e)) = step_iter.next() {
                        return Err(e);
                    }
                    break;
                }
            };
            let bucket_idx = key_prefix_index(first_slot, depth);
            let bucket_path = leaf_idx_to_nibbles(bucket_idx, depth);
            let mut bucket_iter = std::iter::from_fn(|| match step_iter.peek() {
                Some(Ok((s, _))) if key_prefix_index(*s, depth) == bucket_idx => {
                    step_iter.next().map(|res| {
                        res.map(|(s, val)| {
                            (
                                Nibbles::from_bytes(&s.0).slice(depth, 65),
                                val.encode_to_vec(),
                            )
                        })
                    })
                }
                Some(Err(_)) => step_iter.next().map(|res| match res {
                    Err(e) => Err(e),
                    Ok(_) => unreachable!(),
                }),
                _ => None,
            });
            let built = hash_sorted_subtrie_stream_with_scratch(&mut bucket_iter, &mut scratch)?;
            if hit_stale.get() {
                return Ok(StorageIndexBuildOutcome::Stale);
            }
            if hit_prep_budget.get() {
                return Ok(StorageIndexBuildOutcome::PrepBudgetExceeded);
            }
            if let Some(node) = built {
                let summary = SubtrieSummary::from_node(node, &mut buf);
                let parent_path = bucket_path.slice(0, depth.saturating_sub(1));
                idx.set_node(bucket_path, summary, &mut buf);
                active_parents.insert(parent_path);
            }
        }
        if hit_stale.get() {
            return Ok(StorageIndexBuildOutcome::Stale);
        }
        if hit_prep_budget.get() {
            return Ok(StorageIndexBuildOutcome::PrepBudgetExceeded);
        }

        idx.propagate_up(active_parents, &mut buf);
        let root = idx.root_hash().unwrap_or(*EMPTY_TRIE_HASH);
        Ok(StorageIndexBuildOutcome::Ready(root, idx))
    }

    /// Number of currently committed on-disk storage runs in `shard`.
    /// Files of the byte-shard of `shard` that has the most, see [`StorageShard::max_runs_per_byte_shard`].
    pub(crate) fn storage_shard_run_count(&self, shard: usize) -> Result<usize, SyncError> {
        Ok(self
            .storage_shard(shard)?
            .read()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .max_runs_per_byte_shard())
    }

    /// Compact `shard` down to at most `max_runs` runs (flushing excess unsynced FDs) when a
    /// strict reader-cache FD ceiling (`soft_nofile / 4`) is smaller than the shard's current run
    /// count.
    pub(crate) fn compact_storage_shard_to_run_limit(
        &self,
        shard: usize,
        max_runs: usize,
    ) -> Result<(), SyncError> {
        let target = max_runs.max(1);
        if self.storage_shard_run_count(shard)? <= target {
            return Ok(());
        }
        let _io = self
            .storage_io_lock(shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        self.compact_storage_shard_to_limit_locked(shard, false, target)?;
        self.flush_excess_unsynced_storage_fds_locked(shard)?;
        Ok(())
    }

    /// Compute the strict reader-cache FD ceiling (`min(soft_nofile / 4, MAX_CACHE_FDS,
    /// live_headroom)`) for standalone parallel storage hash index construction.
    #[inline]
    fn storage_hash_index_cache_fd_budget(soft_nofile: usize, live_headroom: usize) -> usize {
        let peak_runs = storage_run_limit(u64::try_from(soft_nofile).ok())
            .saturating_add(MAX_HEALING_RUNS_PER_SHARD - MAX_RUNS_PER_SHARD + 1);
        let max_cache_fds = (SHARD_COUNT + 1).saturating_mul(peak_runs);
        (soft_nofile / 4).min(max_cache_fds).min(live_headroom)
    }

    /// Parallel 16-nibble storage MPT hash index builder for heavy/mega contracts (e.g. USDT/USDC/WETH
    /// during `draining_deferred_heavy`). Splits the contract's slot space across the 16 top-nibble
    /// subtrees `0x0..=0xf` in FD-safe Rayon waves, producing a bit-for-bit identical
    /// [`FlatStorageHashIndex`] and root hash up to 16× faster than single-threaded scanning.
    pub fn build_storage_hash_index_parallel(
        &self,
        account_hash: H256,
        max_cache_depth: usize,
        staleness_timestamp: u64,
        max_parallel_nibbles: usize,
    ) -> Result<StorageIndexBuildOutcome, SyncError> {
        let depth = max_cache_depth.min(STORAGE_HASH_CACHE_DEPTH);
        let shard = shard_for_account(account_hash);
        let cache_fd_budget = self
            .reader_cache_fd_ceiling()
            .min(self.live_available_fd_headroom());
        let mut shard_runs = self.storage_shard_run_count(shard)?;
        if shard_runs > cache_fd_budget {
            if cache_fd_budget == 0 {
                return Err(io_err(format!(
                    "insufficient reader-cache FD budget for storage hash index \
                     (shard_runs={shard_runs}, cache_fd_budget=0)"
                )));
            }
            self.compact_storage_shard_to_run_limit(shard, cache_fd_budget)?;
            shard_runs = self.storage_shard_run_count(shard)?;
            if shard_runs > cache_fd_budget {
                return Err(io_err(format!(
                    "storage shard {shard} still exceeds reader-cache FD budget after compaction \
                     (shard_runs={shard_runs}, cache_fd_budget={cache_fd_budget})"
                )));
            }
        }
        // Strictly serialize to 1 worker whenever aggregate worst-case slot capacity is 0
        // (matching `healing_reader_cache_total_slots == 0` in `flat_healing`).
        let peak_runs = self.max_shard_runs().max(MAX_HEALING_RUNS_PER_SHARD + 1);
        let aggregate_slots = cache_fd_budget.checked_div(peak_runs).unwrap_or(0);
        let fd_safe_waves = if aggregate_slots == 0 {
            1
        } else if shard_runs == 0 {
            max_parallel_nibbles.clamp(1, 16)
        } else {
            cache_fd_budget
                .checked_div(shard_runs)
                .unwrap_or(0)
                .min(max_parallel_nibbles.clamp(1, 16))
        };
        if depth == 0 || fd_safe_waves <= 1 {
            let mut cache = StorageShardReaderCache::new();
            return self.build_storage_hash_index_until_cached(
                &mut cache,
                account_hash,
                depth,
                staleness_timestamp,
                None,
                None,
            );
        }

        let stale_flag = AtomicBool::new(false);
        let mut all_buckets: Vec<(Nibbles, SubtrieSummary)> = Vec::new();
        for wave_start in (0u8..16u8).step_by(fd_safe_waves) {
            if stale_flag.load(Ordering::Acquire) {
                return Ok(StorageIndexBuildOutcome::Stale);
            }
            let wave_end = wave_start
                .saturating_add(u8::try_from(fd_safe_waves).unwrap_or(16))
                .min(16);
            let wave_res: Vec<Result<Vec<(Nibbles, SubtrieSummary)>, SyncError>> = (wave_start
                ..wave_end)
                .into_par_iter()
                .map(|nib| -> Result<Vec<(Nibbles, SubtrieSummary)>, SyncError> {
                    if stale_flag.load(Ordering::Acquire) {
                        return Ok(Vec::new());
                    }
                    let mut slot_lo = [0x00u8; 32];
                    slot_lo[0] = nib << 4;
                    let mut slot_hi = [0xffu8; 32];
                    slot_hi[0] = (nib << 4) | 0x0f;
                    let lo = (account_hash, H256::from(slot_lo));
                    let hi = (account_hash, H256::from(slot_hi));
                    let mut cache = StorageShardReaderCache::new();
                    let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
                    let mut raw_iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?;
                    let mut ops = 0usize;
                    let hit_stale = Cell::new(false);
                    let mut step_iter = std::iter::from_fn(|| {
                        match raw_iter.next_until(
                            staleness_timestamp,
                            None,
                            Some(&stale_flag),
                            &mut ops,
                        )? {
                            Ok(StorageStep::Item(slot_hash, val)) => Some(Ok((slot_hash, val))),
                            Ok(StorageStep::Stale | StorageStep::PrepBudgetExceeded) => {
                                hit_stale.set(true);
                                stale_flag.store(true, Ordering::Release);
                                None
                            }
                            Err(e) => Some(Err(e)),
                        }
                    })
                    .peekable();

                    let mut out = Vec::new();
                    let mut scratch = SubtrieHashScratch::new();
                    let mut buf = Vec::with_capacity(512);
                    while let Some(peek_res) = step_iter.peek() {
                        let first_slot = match peek_res {
                            Ok((slot, _)) => *slot,
                            Err(_) => {
                                if let Some(Err(e)) = step_iter.next() {
                                    return Err(e);
                                }
                                break;
                            }
                        };
                        let bucket_idx = key_prefix_index(first_slot, depth);
                        let bucket_path = leaf_idx_to_nibbles(bucket_idx, depth);
                        let mut bucket_iter = std::iter::from_fn(|| match step_iter.peek() {
                            Some(Ok((s, _))) if key_prefix_index(*s, depth) == bucket_idx => {
                                step_iter.next().map(|res| {
                                    res.map(|(s, val)| {
                                        (
                                            Nibbles::from_bytes(&s.0).slice(depth, 65),
                                            val.encode_to_vec(),
                                        )
                                    })
                                })
                            }
                            Some(Err(_)) => step_iter.next().map(|res| match res {
                                Err(e) => Err(e),
                                Ok(_) => unreachable!(),
                            }),
                            _ => None,
                        });
                        if let Some(node) =
                            hash_sorted_subtrie_stream_with_scratch(&mut bucket_iter, &mut scratch)?
                        {
                            if hit_stale.get() {
                                return Ok(Vec::new());
                            }
                            out.push((bucket_path, SubtrieSummary::from_node(node, &mut buf)));
                        }
                        if hit_stale.get() {
                            return Ok(Vec::new());
                        }
                    }
                    Ok(out)
                })
                .collect();
            for res in wave_res {
                all_buckets.extend(res?);
            }
            if stale_flag.load(Ordering::Acquire) {
                return Ok(StorageIndexBuildOutcome::Stale);
            }
        }

        let mut idx = FlatStorageHashIndex::empty(depth);
        // Reserve space for the leaves plus their bounded ancestor count (capped at the exact
        // depth-4 radix-16 tree maximum `69,905`, avoiding 2× over-allocation to 229k buckets).
        let est_nodes = all_buckets
            .len()
            .saturating_add(all_buckets.len() / 15)
            .saturating_add(16)
            .min(storage_prefix_total_slots(depth));
        idx.nodes.reserve(est_nodes);
        let mut buf = Vec::with_capacity(512);
        let mut active_parents: HashSet<Nibbles> = HashSet::new();
        for (bucket_path, summary) in all_buckets {
            let parent_path = bucket_path.slice(0, depth.saturating_sub(1));
            idx.set_node(bucket_path, summary, &mut buf);
            active_parents.insert(parent_path);
        }
        idx.propagate_up(active_parents, &mut buf);
        let root = idx.root_hash().unwrap_or(*EMPTY_TRIE_HASH);
        Ok(StorageIndexBuildOutcome::Ready(root, idx))
    }

    /// Stream-compute the exact MPT hash of the account subtrie rooted at `path` in O(1) RAM
    /// using cached shard readers (P1-8).
    pub fn compute_account_subtrie_hash_cached(
        &self,
        cache: &mut AccountShardReaderCache,
        path: &Nibbles,
    ) -> Result<Option<H256>, SyncError> {
        if path.is_empty() {
            let mut rlp_iter = self
                .iter_all_accounts()
                .map(|res| res.map(|(k, acct)| (Nibbles::from_bytes(&k.0), acct.encode_to_vec())));
            let Some(node) = hash_sorted_subtrie_stream(&mut rlp_iter)? else {
                return Ok(None);
            };
            let mut buf = Vec::with_capacity(512);
            return Ok(Some(
                node.compute_hash_no_alloc(&mut buf, &NativeCrypto)
                    .finalize(&NativeCrypto),
            ));
        }
        let shard = usize::from(
            *path
                .as_ref()
                .first()
                .ok_or(SyncError::InvalidRangeReceived)?,
        );
        let (lo, hi) = nibble_prefix_range(path);
        let prefix_len = path.len();
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let iter = CachedAccountMergeIter::new(runs, overlay_slice, lo, hi)?;
        let mut rlp_iter = iter.map(move |res| {
            res.map(|(k, acct)| {
                let suffix = Nibbles::from_bytes(&k.0).slice(prefix_len, 65);
                (suffix, acct.encode_to_vec())
            })
        });
        let Some(node) = hash_sorted_subtrie_stream(&mut rlp_iter)? else {
            return Ok(None);
        };
        let mut buf = Vec::with_capacity(512);
        Ok(Some(
            node.compute_hash_no_alloc(&mut buf, &NativeCrypto)
                .finalize(&NativeCrypto),
        ))
    }

    /// Stream-compute the exact MPT hash of `account_hash`'s storage subtrie rooted at
    /// `storage_path` in O(1) RAM using cached shard readers (P1-8).
    pub fn compute_storage_subtrie_hash_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
        storage_path: &Nibbles,
    ) -> Result<Option<H256>, SyncError> {
        let (slot_lo, slot_hi) = nibble_prefix_range(storage_path);
        let shard = shard_for_account(account_hash);
        let prefix_len = storage_path.len();
        let lo = (account_hash, slot_lo);
        let hi = (account_hash, slot_hi);
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?;
        let mut rlp_iter = iter.map(move |res| {
            res.map(|(_, s, val)| {
                let suffix = Nibbles::from_bytes(&s.0).slice(prefix_len, 65);
                (suffix, val.encode_to_vec())
            })
        });
        let Some(node) = hash_sorted_subtrie_stream(&mut rlp_iter)? else {
            return Ok(None);
        };
        let mut buf = Vec::with_capacity(512);
        Ok(Some(
            node.compute_hash_no_alloc(&mut buf, &NativeCrypto)
                .finalize(&NativeCrypto),
        ))
    }

    #[cfg(test)]
    fn compute_storage_bucket_summary_cached(
        &self,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
        storage_path: &Nibbles,
    ) -> Result<SubtrieSummary, SyncError> {
        let (slot_lo, slot_hi) = nibble_prefix_range(storage_path);
        let shard = shard_for_account(account_hash);
        let prefix_len = storage_path.len();
        let lo = (account_hash, slot_lo);
        let hi = (account_hash, slot_hi);
        let (runs, overlay_slice) = cache.prepare_shard(self, shard, lo, hi)?;
        let iter = CachedStorageMergeIter::new(runs, overlay_slice, lo, hi)?;
        let mut rlp_iter = iter.map(move |res| {
            res.map(|(_, s, val)| {
                let suffix = Nibbles::from_bytes(&s.0).slice(prefix_len, 65);
                (suffix, val.encode_to_vec())
            })
        });
        let Some(node) = hash_sorted_subtrie_stream(&mut rlp_iter)? else {
            return Ok(SubtrieSummary::Empty);
        };
        let mut buf = Vec::with_capacity(512);
        Ok(SubtrieSummary::from_node(node, &mut buf))
    }

    /// Iterate all staged live accounts in strictly ascending `H256` order across all 16 shards,
    /// keeping only one shard's run handles open at a time.
    pub fn iter_all_accounts(&self) -> AllAccountsIter<'_> {
        self.iter_accounts_range(H256::zero(), H256::repeat_byte(0xff))
    }

    /// Iterate staged live accounts in inclusive `[lo, hi]` in strictly ascending order,
    /// opening one shard at a time (O(1) RAM).
    pub fn iter_accounts_range(&self, lo: H256, hi: H256) -> AllAccountsIter<'_> {
        if lo > hi {
            return AllAccountsIter {
                staging: self,
                lo,
                hi,
                next_shard: SHARD_COUNT,
                end_shard: SHARD_COUNT,
                current: None,
            };
        }
        AllAccountsIter {
            staging: self,
            lo,
            hi,
            next_shard: shard_for_account(lo),
            end_shard: shard_for_account(hi).saturating_add(1),
            current: None,
        }
    }

    /// Stream staged flat state across all 16 disjoint shards in parallel directly into an
    /// off-line verified EthrexDB Format v6 staging file WITHOUT mutating live `ethrexdb.dat`,
    /// enforcing release-mode bytecode completeness. Activate under `Store::lock_fcu` via
    /// `target_store.activate_staged_inline_merkle_v2_pivot(staged)`.
    #[allow(dead_code)]
    pub fn stage_into_ethrexdb_v6(
        &self,
        target_store: &Store,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
    ) -> Result<Box<dyn ethrex_storage::api::StagedInlineMerkleV2Pivot>, SyncError> {
        self.stage_into_ethrexdb_v6_with_verified_codes(
            target_store,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            None,
        )
    }

    /// Like [`Self::stage_into_ethrexdb_v6`], reusing a shared [`VerifiedCodeSet`] of code hashes
    /// already confirmed present and cryptographically verified in `target_store` (e.g. from
    /// `reconcile_required_flat_bytecodes`) so repeated RocksDB / CodeSlab checks are eliminated
    /// while every uncached code hash is still directly verified via
    /// `target_store.verify_account_code_integrity`.
    pub fn stage_into_ethrexdb_v6_with_verified_codes(
        &self,
        target_store: &Store,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        pre_verified_codes: Option<Arc<VerifiedCodeSet>>,
    ) -> Result<Box<dyn ethrex_storage::api::StagedInlineMerkleV2Pivot>, SyncError> {
        self.flush_all_overlays()?;
        {
            // Drain all retained unsynced writing FDs across all 32 shards BEFORE measuring live
            // `/proc/self/fd` headroom for EthrexDB v6 bulk ingestion.
            let _drain_guard = self
                .fd_drain_lock
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            self.drain_all_shards_unsynced_fds_to_cap(0)?;
        }
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        let ingest_run_limit =
            compute_ingest_run_limit_for_workers(soft_limit, open_fds, FD_PROBE_SUPPORTED, 32)
                .ok_or_else(|| {
                    SyncError::Store(StoreError::Custom(format!(
                        "insufficient file descriptor headroom for ethrexdb v6 bulk ingestion \
                         (soft_limit={soft_limit:?}, open_fds={open_fds:?}); raise `ulimit -n` (recommended >= 65536)"
                    )))
                })?;
        let compact_shard = |shard: usize| -> Result<(), SyncError> {
            self.flush_and_compact_shard_for_ingest(shard, ingest_run_limit)
        };
        if ingest_run_limit >= MAX_INGEST_RUNS_PER_SHARD {
            (0..SHARD_COUNT)
                .into_par_iter()
                .try_for_each(compact_shard)?;
        } else {
            // Tight FD headroom: compact shards sequentially (`<= MAX_COMPACT_FAN_IN + 1` FDs)
            // instead of 16 shards concurrently to avoid hitting `EMFILE` during compaction.
            for shard in 0..SHARD_COUNT {
                compact_shard(shard)?;
            }
        }

        let source = SnapStagingShardedSource {
            staging: self,
            target_store,
            verified_codes: pre_verified_codes.unwrap_or_else(|| Arc::new(VerifiedCodeSet::new())),
            verify_codes: true,
            shard_ranges: shard_ranges_256(),
            staging_err_sink: None,
            digests: None,
            hard_cancel: None,
        };

        let staged = match target_store.stage_inline_merkle_v2_sharded_pivot(
            pivot_number,
            pivot_hash,
            Some(pivot_state_root),
            true,
            &source,
        ) {
            Ok(handle) => handle,
            Err(StoreError::StateRootMismatch(roots)) => {
                return Err(SyncError::StateRootMismatch(roots.0, roots.1));
            }
            Err(err) => return Err(SyncError::Store(err)),
        };
        let computed = staged.computed_root();
        if computed != pivot_state_root {
            return Err(SyncError::StateRootMismatch(pivot_state_root, computed));
        }
        Ok(staged)
    }

    /// Stream staged flat state across all 16 disjoint shards in parallel directly into
    /// `target_store`'s EthrexDB Format v6 bulk builder and immediately activate it.
    #[cfg(all(test, feature = "ethrexdb"))]
    pub fn ingest_into_ethrexdb_v6(
        &self,
        target_store: &Store,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
    ) -> Result<H256, SyncError> {
        self.ingest_into_ethrexdb_v6_with_verified_codes(
            target_store,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            None,
        )
    }

    /// Like [`Self::ingest_into_ethrexdb_v6`], reusing a shared [`VerifiedCodeSet`].
    #[cfg(all(test, feature = "ethrexdb"))]
    pub fn ingest_into_ethrexdb_v6_with_verified_codes(
        &self,
        target_store: &Store,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        pre_verified_codes: Option<Arc<VerifiedCodeSet>>,
    ) -> Result<H256, SyncError> {
        let staged = self.stage_into_ethrexdb_v6_with_verified_codes(
            target_store,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            pre_verified_codes,
        )?;
        target_store
            .activate_staged_inline_merkle_v2_pivot(staged)
            .map_err(SyncError::Store)
    }

    /// Remove the entire staging directory from disk under the persistent cycle barrier using
    /// shutdown-cancellable, no-follow directory-handle traversal (P1-1 / P1-5).
    pub async fn destroy_cancellable(
        self,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(), SyncError> {
        let dir = self.root_dir.clone();
        let barrier = crate::sync::snap_cycle_barrier(dir.parent().unwrap_or(&dir));
        let destroy_guard = barrier.read_owned().await;
        drop(self);
        tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
            let _guard = destroy_guard;
            if let Err(e) = remove_dir_all_cancellable(&dir, &cancel)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(io_err(format!("remove flat staging dir: {e}")));
            }
            Ok(())
        })
        .await??;
        Ok(())
    }

    /// Remove the entire staging directory from disk under the persistent cycle barrier.
    #[cfg(test)]
    pub async fn destroy(self) -> Result<(), SyncError> {
        self.destroy_cancellable(tokio_util::sync::CancellationToken::new())
            .await
    }

    /// Atomically retires the staging directory to a unique sibling trash path under the
    /// persistent cycle barrier (`< 1 ms`) and schedules deletion on a bounded background task
    /// from inside the blocking retirement step so external future cancellation can never orphan
    /// a successfully renamed directory and post-activation live FullSync catchup starts
    /// immediately without waiting on multi-minute `remove_dir_all` of 130+ GiB of staging files.
    ///
    /// A stopping node waits for the deletion, see [`FinishedSyncCleanup`].
    pub async fn destroy_async(
        self,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(), SyncError> {
        self.destroy_async_in(cancel, &FINISHED_SYNC_CLEANUP).await
    }

    async fn destroy_async_in(
        self,
        cancel: tokio_util::sync::CancellationToken,
        cleanup: &'static FinishedSyncCleanup,
    ) -> Result<(), SyncError> {
        // From before the first wait, so that a node that stops now waits as well.
        let running = cleanup.reserve();
        let dir = self.root_dir.clone();
        let barrier = crate::sync::snap_cycle_barrier(dir.parent().unwrap_or(&dir));
        let destroy_guard = barrier.read_owned().await;
        drop(self);
        tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
            let _guard = destroy_guard;
            if let Some((trash_dir, active_guard)) = retire_staging_dir_to_trash(&dir, &cancel)? {
                info!(
                    path = %trash_dir.display(),
                    "Deleting the temporary files of the snap sync. Until then they add to the size of the data directory"
                );
                FinishedStaging {
                    trash_dir,
                    _active: active_guard,
                    running,
                }
                .delete();
            }
            Ok(())
        })
        .await??;
        Ok(())
    }

    /// Flush overlays and compact a single top-nibble shard `shard` (`0..16`) down to at most
    /// `ingest_run_limit` account and storage runs while releasing excess unsynced writer FDs.
    pub fn flush_and_compact_shard_for_ingest(
        &self,
        shard: usize,
        ingest_run_limit: usize,
    ) -> Result<(), SyncError> {
        {
            let _io = self
                .account_io_lock(shard)?
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            self.flush_account_overlay_locked(shard)?;
            self.compact_account_shard_to_limit_locked(shard, false, ingest_run_limit)?;
            self.flush_excess_unsynced_account_fds_locked(shard)?;
        }
        {
            let _io = self
                .storage_io_lock(shard)?
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            self.flush_storage_overlay_locked(shard)?;
            self.compact_storage_shard_to_limit_locked(shard, false, ingest_run_limit)?;
            self.flush_excess_unsynced_storage_fds_locked(shard)?;
        }
        Ok(())
    }

    /// Prepare `byte_shards` of the top-nibble shard `shard` for EthrexDB v6 building: publish
    /// pending overlays and bound the number of runs any of them overlaps to `ingest_run_limit`.
    ///
    /// Unlike [`Self::flush_and_compact_shard_for_ingest`] this may run while sibling byte-shards
    /// are still being downloaded. Compacting storage then blocks their writer for as long as the
    /// merge takes, so pass [`Self::storage_run_limit`], which writers keep to, while there are any.
    pub(crate) fn prepare_byte_shards_for_ingest(
        &self,
        shard: usize,
        byte_shards: &[u8],
        ingest_run_limit: usize,
    ) -> Result<(), SyncError> {
        {
            let _io = self
                .account_io_lock(shard)?
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            self.flush_account_overlay_locked(shard)?;
            // Without need, these would be merged for every group of byte-shards that gets ready.
            let account_run_limit = if ingest_run_limit >= MAX_RUNS_PER_SHARD {
                MAX_RUNS_PER_SHARD
            } else {
                ingest_run_limit.min(MAX_INGEST_RUNS_PER_SHARD)
            };
            self.compact_account_shard_to_limit_locked(shard, false, account_run_limit)?;
            self.flush_excess_unsynced_account_fds_locked(shard)?;
        }
        let _io = self
            .storage_io_lock(shard)?
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        self.flush_storage_overlay_locked(shard)?;
        crate::sync::crash_point("during_shard_preparation");
        for &byte_shard in byte_shards {
            if self.overlapping_run_counts(byte_shard)?.1 > ingest_run_limit {
                self.compact_storage_shard_to_limit_locked(shard, false, ingest_run_limit)?;
                self.flush_excess_unsynced_storage_fds_locked(shard)?;
                break;
            }
        }
        Ok(())
    }

    /// Total number of on-disk bytes currently occupied by the staging directory.
    pub fn disk_usage_bytes(&self) -> u64 {
        dir_size_bytes(&self.root_dir)
    }

    /// Estimate exact active byte-shard (`0..16` low-nibble offsets within `top`) staging weights
    /// directly from in-memory active run metadata and sparse-index byte spans (zero disk I/O,
    /// excludes retired committed segments) for LPT heaviest-first dispatch.
    pub fn active_byte_shard_weight_bytes_for_top_shard(&self, top: usize) -> [u64; 16] {
        let mut weights = [0u64; 16];
        if let Ok(lock) = self.storage_shard(top)
            && let Ok(guard) = lock.read()
        {
            for (weight, base) in weights.iter_mut().zip(&guard.bases) {
                *weight = base.as_ref().map_or(0, StorageBase::staged_bytes);
            }
            for run in &guard.runs {
                if run.sparse_index.is_empty() {
                    if usize::from(run.min_account.0[0] >> 4) == top {
                        let off = usize::from(run.min_account.0[0] & 0x0f);
                        if let Some(w) = weights.get_mut(off) {
                            *w = w.saturating_add(run.size_bytes);
                        }
                    }
                    continue;
                }
                for (i, &(acct, _, off)) in run.sparse_index.iter().enumerate() {
                    let next_off = run
                        .sparse_index
                        .get(i.saturating_add(1))
                        .map_or(run.size_bytes, |&(_, _, o)| o);
                    let span = next_off.saturating_sub(off);
                    if usize::from(acct.0[0] >> 4) == top {
                        let nibble = usize::from(acct.0[0] & 0x0f);
                        if let Some(w) = weights.get_mut(nibble) {
                            *w = w.saturating_add(span);
                        }
                    }
                }
            }
        }
        if let Ok(lock) = self.account_shard(top)
            && let Ok(guard) = lock.read()
        {
            for run in &guard.runs {
                if run.sparse_index.is_empty() {
                    if usize::from(run.min_key.0[0] >> 4) == top {
                        let off = usize::from(run.min_key.0[0] & 0x0f);
                        if let Some(w) = weights.get_mut(off) {
                            *w = w.saturating_add(run.size_bytes);
                        }
                    }
                    continue;
                }
                for (i, &(acct, off)) in run.sparse_index.iter().enumerate() {
                    let next_off = run
                        .sparse_index
                        .get(i.saturating_add(1))
                        .map_or(run.size_bytes, |&(_, o)| o);
                    let span = next_off.saturating_sub(off);
                    if usize::from(acct.0[0] >> 4) == top {
                        let nibble = usize::from(acct.0[0] & 0x0f);
                        if let Some(w) = weights.get_mut(nibble) {
                            *w = w.saturating_add(span);
                        }
                    }
                }
            }
        }
        weights
    }

    /// Total active in-memory account + storage run bytes for `top_shard` (`0..16`), zero disk I/O.
    pub fn top_shard_active_weight_bytes(&self, top: usize) -> u64 {
        self.active_byte_shard_weight_bytes_for_top_shard(top)
            .into_iter()
            .fold(0u64, u64::saturating_add)
    }

    /// Estimate exact active byte-shard (`0x00..=0xff`) staging weights directly from in-memory
    /// active run metadata and sparse-index byte spans (zero disk I/O, excludes retired committed
    /// segments) for LPT heaviest-first burst dispatch.
    pub fn active_byte_shard_weight_bytes(&self) -> [u64; V6_SHARD_COUNT] {
        let mut weights = [0u64; V6_SHARD_COUNT];
        for top in 0..SHARD_COUNT {
            let sub = self.active_byte_shard_weight_bytes_for_top_shard(top);
            let base = top.saturating_mul(16);
            for (i, w) in sub.into_iter().enumerate() {
                if let Some(slot) = weights.get_mut(base.saturating_add(i)) {
                    *slot = w;
                }
            }
        }
        weights
    }
}

/// Number of single-byte prefix shards (`0x00..=0xff`) used by EthrexDB v6 streaming bulk load.
pub const V6_SHARD_COUNT: usize = 256;

/// Inclusive account-hash range covered by `byte_shard`.
#[inline]
fn byte_shard_key_range(byte_shard: u8) -> (H256, H256) {
    let mut lo = H256::zero();
    let mut hi = H256::repeat_byte(0xff);
    lo.0[0] = byte_shard;
    hi.0[0] = byte_shard;
    (lo, hi)
}

/// Minimum process `RLIMIT_NOFILE` soft limit required to spawn background EthrexDB v6 shard
/// builder threads concurrently with Bulk Storage (low-FD hosts fall back cleanly to burst-only).
const MIN_SOFT_NOFILE_FOR_BG_V6_BUILD: u64 = 4_096;

/// Sealed proof token produced ONLY by `reconcile_required_flat_bytecodes` after scanning every
/// live account across all 16 staging shards and verifying every existing and newly downloaded
/// contract bytecode via `Store::verify_account_code_integrity`.
///
/// Binds strictly to `(staging_instance_id, store_instance_token)`, the exact `256`-entry staging
/// mutation generation snapshot, AND the per-byte-shard SHA-256 commitment over all ordered
/// `(account_hash, code_hash)` pairs observed during reconciliation so silent staging corruption
/// between background shard build and reconciliation is caught fail-closed. Once reconciliation
/// finishes, `ethrexdb.code` is immutable and [`StreamingV6BulkCoordinator::finish`] runs an
/// unconditional uncached on-disk `CodeSlab::scrub_all()` (`Store::scrub_code_slab_on_disk`)
/// concurrently with the final shard burst (or directly when zero burst shards remain) and joins
/// it fail-closed before stitching/publication.
pub struct ReconciledFlatBytecodes {
    reconciled: u64,
    verified_codes: Arc<VerifiedCodeSet>,
    staging_instance_id: u64,
    store_instance_token: Option<Arc<()>>,
    code_commitments: Box<[[u8; 32]]>,
    verified_gens: Option<Box<[u64]>>,
}

impl ReconciledFlatBytecodes {
    pub(crate) fn from_verified_reconciliation(
        reconciled: u64,
        verified_codes: Arc<VerifiedCodeSet>,
        staging_instance_id: u64,
        store_instance_token: Option<Arc<()>>,
        code_commitments: Box<[[u8; 32]]>,
        verified_gens: Option<Box<[u64]>>,
    ) -> Self {
        Self {
            reconciled,
            verified_codes,
            staging_instance_id,
            store_instance_token,
            code_commitments,
            verified_gens,
        }
    }

    #[inline]
    pub fn reconciled(&self) -> u64 {
        self.reconciled
    }

    #[inline]
    pub fn verified_codes(&self) -> Arc<VerifiedCodeSet> {
        Arc::clone(&self.verified_codes)
    }

    #[inline]
    pub(crate) fn matches_owner(
        &self,
        staging_instance_id: u64,
        store_instance_token: Option<&Arc<()>>,
    ) -> bool {
        if self.staging_instance_id != staging_instance_id {
            return false;
        }
        match (&self.store_instance_token, store_instance_token) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn covers_byte_shard(
        &self,
        byte_shard: u8,
        live_gen: u64,
        built_commitment: [u8; 32],
        staging_instance_id: u64,
        store_instance_token: Option<&Arc<()>>,
    ) -> bool {
        if !self.matches_owner(staging_instance_id, store_instance_token) {
            return false;
        }
        let idx = usize::from(byte_shard);
        let gen_matches = self
            .verified_gens
            .as_ref()
            .and_then(|gens| gens.get(idx))
            .is_some_and(|&recorded| recorded == live_gen);
        let commitment_matches = self
            .code_commitments
            .get(idx)
            .is_some_and(|&recorded| recorded == built_commitment);
        gen_matches && commitment_matches
    }
}

/// Summary counters returned by [`StreamingV6BulkCoordinator::finish_with_stats`] in tests.
#[cfg(all(test, feature = "ethrexdb"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingV6FinishStats {
    pub pre_built_shards: usize,
    pub dirty_rebuilt_shards: usize,
    pub burst_shards: usize,
    pub burst_workers: usize,
    pub reset_session: bool,
}

#[inline]
fn shard_ranges_256() -> [(u8, u8); V6_SHARD_COUNT] {
    std::array::from_fn(|i| {
        let b = u8::try_from(i).unwrap_or(u8::MAX);
        (b, b)
    })
}

/// Update a per-byte-shard SHA-256 contract-code commitment with one non-empty-code account.
#[inline]
pub(crate) fn update_shard_code_commitment(hasher: &mut Sha256, acct_hash: H256, code_hash: H256) {
    if code_hash != *EMPTY_KECCAK_HASH {
        hasher.update(acct_hash.0);
        hasher.update(code_hash.0);
    }
}

struct ErrorTrackingSlotOpener<'a> {
    inner: StagingSlotOpener<'a>,
    staging_err_sink: Option<Arc<Mutex<Option<SyncError>>>>,
    hard_cancel: Option<&'a AtomicBool>,
}

impl<'a> ShardedFlatStateSlotOpener<'a> for ErrorTrackingSlotOpener<'a> {
    fn open_slots(&mut self, account_hash: H256) -> Result<BulkSlotIter<'a>, StoreError> {
        if self
            .hard_cancel
            .is_some_and(|hc| hc.load(Ordering::Relaxed))
        {
            return Err(StoreError::Custom(
                "background v6 shard build cancelled".into(),
            ));
        }
        let iter = match ShardedFlatStateSlotOpener::open_slots(&mut self.inner, account_hash) {
            Ok(it) => it,
            Err(err) => {
                if let Some(ref sink) = self.staging_err_sink
                    && let Ok(mut slot) = sink.lock()
                    && slot.is_none()
                {
                    *slot = Some(SyncError::FileSystem(format!(
                        "background staging slot open failed: {err}"
                    )));
                }
                return Err(err);
            }
        };
        let sink = self.staging_err_sink.clone();
        let hard_cancel = self.hard_cancel;
        let mut seen_slots: u32 = 0;
        Ok(Box::new(iter.map(move |res| {
            // Inspect and latch genuine staging errors BEFORE cooperative hard-cancellation so a
            // real durability/I/O error coinciding with a checkpoint is never masked (P1-1).
            let pair = match res {
                Ok(pair) => pair,
                Err(err) => {
                    if let Some(ref sink) = sink
                        && let Ok(mut slot) = sink.lock()
                        && slot.is_none()
                    {
                        *slot = Some(SyncError::FileSystem(format!(
                            "background staging slot read failed: {err}"
                        )));
                    }
                    return Err(err);
                }
            };
            let check = (seen_slots & 0xfff) == 0;
            seen_slots = seen_slots.wrapping_add(1);
            if check && hard_cancel.is_some_and(|hc| hc.load(Ordering::Relaxed)) {
                return Err(StoreError::Custom(
                    "background v6 shard build cancelled".into(),
                ));
            }
            Ok(pair)
        })))
    }
}

struct SnapStagingShardedSource<'a> {
    staging: &'a SnapFlatStaging,
    target_store: &'a Store,
    verified_codes: Arc<VerifiedCodeSet>,
    verify_codes: bool,
    shard_ranges: [(u8, u8); V6_SHARD_COUNT],
    /// When `Some`, any `SyncError` yielded by `SnapFlatStaging` account or storage iterators
    /// (including `try_reserve_fds_inner` -> `PendingSyncFile::sync_data` durability errors!) is
    /// latched unconditionally before converting to `StoreError` (P1-2).
    staging_err_sink: Option<Arc<Mutex<Option<SyncError>>>>,
    /// When `Some`, accumulates digests over the accounts streamed during this shard build, and
    /// over their code hashes (P1-5).
    digests: Option<Arc<Mutex<AccountDigests>>>,
    /// Optional cooperative hard-cancel flag polled periodically during account/slot streaming so
    /// stale-pivot abort or drop interrupts an in-flight mega-shard in milliseconds instead of
    /// blocking for minutes (never latched into `staging_err_sink`).
    hard_cancel: Option<&'a AtomicBool>,
}

impl ShardedFlatStateSource for SnapStagingShardedSource<'_> {
    fn shard_ranges(&self) -> &[(u8, u8)] {
        &self.shard_ranges
    }

    fn open_shard<'a>(
        &'a self,
        _shard_idx: usize,
        bucket_lo: u8,
        bucket_hi: u8,
    ) -> Result<
        (
            BulkAccountIter<'a>,
            Box<dyn ShardedFlatStateSlotOpener<'a> + 'a>,
        ),
        StoreError,
    > {
        let mut lo_bytes = [0u8; 32];
        lo_bytes[0] = bucket_lo;
        let mut hi_bytes = [0xffu8; 32];
        hi_bytes[0] = bucket_hi;
        let lo = H256::from(lo_bytes);
        let hi = H256::from(hi_bytes);
        let target_store = self.target_store;
        let shared_verified = Arc::clone(&self.verified_codes);
        let verify_codes = self.verify_codes;
        let err_sink = self.staging_err_sink.clone();
        let digests = self.digests.clone();
        let hard_cancel = self.hard_cancel;
        // Small thread-local L1 cache in front of the 16-bucket shared `VerifiedCodeSet`
        // avoids even uncontended `RwLock::read` for hot proxy/ERC-20 bytecodes.
        let mut local_verified: FxHashSet<H256> = FxHashSet::default();
        let mut seen_accts: u32 = 0;
        let accounts: BulkAccountIter<'a> = Box::new(
            self.staging.iter_accounts_range(lo, hi).map(move |res| {
                // Inspect and latch genuine staging errors BEFORE cooperative hard-cancellation
                // so a real durability/I/O error (e.g. `PendingSyncFile::sync_data`) coinciding
                // with a checkpoint is never masked by synthetic cancellation (P1-1).
                let (acct_hash, account) = match res {
                    Ok(pair) => pair,
                    Err(sync_err) => {
                        let msg = sync_err.to_string();
                        if let Some(ref sink) = err_sink
                            && let Ok(mut slot) = sink.lock()
                            && slot.is_none()
                        {
                            *slot = Some(sync_err);
                        }
                        return Err(store_io_err(msg));
                    }
                };
                let check = (seen_accts & 0xfff) == 0;
                seen_accts = seen_accts.wrapping_add(1);
                if check && hard_cancel.is_some_and(|hc| hc.load(Ordering::Relaxed)) {
                    return Err(StoreError::Custom(
                        "background v6 shard build cancelled".into(),
                    ));
                }
                if let Some(digests) = &digests
                    && let Ok(mut digests) = digests.lock()
                {
                    digests.add(acct_hash, &account);
                }
                if verify_codes
                    && account.code_hash != *EMPTY_KECCAK_HASH
                    && !local_verified.contains(&account.code_hash)
                {
                    if !shared_verified.contains(&account.code_hash) {
                        let code_ok = match target_store
                            .verify_account_code_integrity(account.code_hash)
                        {
                            Ok(ok) => ok,
                            Err(err) => {
                                // Pass #6 P1: Cold-cache CodeSlab CRC32C/IO corruption MUST be
                                // latched as non-recoverable `SyncError::FileSystem` so the sync
                                // loop never retries forever against a corrupt slab.
                                if let Some(ref sink) = err_sink
                                    && let Ok(mut slot) = sink.lock()
                                    && slot.is_none()
                                {
                                    *slot = Some(SyncError::FileSystem(format!(
                                        "bytecode integrity read failed for {:x} (account {:x}): {err}",
                                        account.code_hash, acct_hash
                                    )));
                                }
                                return Err(err);
                            }
                        };
                        if !code_ok {
                            return Err(StoreError::Custom(format!(
                                "missing or corrupt bytecode {:x} for account {:x} before pivot activation",
                                account.code_hash, acct_hash
                            )));
                        }
                        shared_verified.insert(account.code_hash);
                    }
                    if local_verified.len() < 65_536 {
                        local_verified.insert(account.code_hash);
                    }
                }
                Ok((acct_hash, account))
            }),
        );
        let opener: Box<dyn ShardedFlatStateSlotOpener<'a> + 'a> =
            Box::new(ErrorTrackingSlotOpener {
                inner: StagingSlotOpener::new_read_only_for_range(self.staging, lo, hi),
                staging_err_sink: self.staging_err_sink.clone(),
                hard_cancel: self.hard_cancel,
            });
        Ok((accounts, opener))
    }
}

/// Threads for long parallel work of a sync. In the shared pool it would hold up everything else that
/// uses it for as long as it takes, up to the peer table, whose requests then time out. `None` if the
/// threads can not be started: do the work one by one then.
pub(crate) fn own_threads(name: &'static str, threads: usize) -> Option<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(move |i| format!("{name}-{i}"))
        .build()
        .inspect_err(|err| tracing::warn!(%err, name, "No threads for parallel work"))
        .ok()
}

#[derive(Default)]
struct BgV6ShardQueue {
    /// Quiescent byte-shards grouped as `(weight_bytes, top_shard, byte_shards)` awaiting overlay
    /// flush and run-count bounding before fanning out `byte_shards` into `ready_byte_shards`, popped heaviest-first.
    pending_top_shards: Vec<(u64, usize, Vec<u8>)>,
    /// Compacted byte-shards `(weight_bytes, byte_shard)` prioritized heaviest-first (LPT) so
    /// giant mega-contract byte-shards build concurrently during Bulk Storage instead of tailing
    /// solo during finalization.
    ready_byte_shards: BinaryHeap<(u64, u8)>,
    /// Top-shard groups being prepared, whose byte-shards are about to become ready.
    preparing: usize,
    /// No more byte-shards will be submitted. Workers exit once everything queued is built.
    closed: bool,
}

impl BgV6ShardQueue {
    fn pop_heaviest_pending_top_shard(&mut self) -> Option<(usize, Vec<u8>)> {
        let best_idx = self
            .pending_top_shards
            .iter()
            .enumerate()
            .max_by(|(_, (wa, ta, _)), (_, (wb, tb, _))| wa.cmp(wb).then_with(|| tb.cmp(ta)))
            .map(|(idx, _)| idx)?;
        let (_, top_shard, bytes) = self.pending_top_shards.swap_remove(best_idx);
        Some((top_shard, bytes))
    }
}

/// A byte-shard takes a few seconds, unless a giant contract in it keeps one thread busy.
fn log_slow_shard_build(
    staging: &SnapFlatStaging,
    byte_shard: u8,
    started: Instant,
    phase: &'static str,
) {
    let elapsed = started.elapsed();
    if elapsed >= Duration::from_secs(45) {
        let weights =
            staging.active_byte_shard_weight_bytes_for_top_shard(usize::from(byte_shard >> 4));
        info!(
            byte_shard,
            phase,
            staged_mib = weights
                .get(usize::from(byte_shard & 0x0f))
                .map_or(0, |weight| weight >> 20),
            elapsed_ms = elapsed.as_millis(),
            "Slow EthrexDB byte-shard build"
        );
    }
}

/// Workers that join those already serving a queue.
struct ExtraWorkers {
    count: usize,
    /// The run limit of the others.
    run_limit: usize,
}

/// Marks a top-shard group taken from [`BgV6ShardQueue`] as prepared when dropped, also if the
/// worker panics, so workers of a closed queue never wait for it forever.
struct PreparingGuard<'a>(&'a (Mutex<BgV6ShardQueue>, Condvar));

impl Drop for PreparingGuard<'_> {
    fn drop(&mut self) {
        let (lock, cvar) = self.0;
        let mut queue = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.preparing = queue.preparing.saturating_sub(1);
        cvar.notify_all();
    }
}

type BuiltShardGens = Arc<Mutex<Box<[Option<BuiltFrom>]>>>;

/// Streams quiescent byte-shards (`0x00..=0xff`) from [`SnapFlatStaging`] directly into an
/// off-line EthrexDB Format v6 `V6ShardedBulkSession` concurrently with Bulk Storage, running
/// hot-page-cache per-shard on-disk cryptographic verification immediately after each shard build.
///
/// - **Overlap concurrency & memory:** Spawns `2` background workers on `<= 40 GiB` (or unknown
///   RAM) hosts (`max_workers <= 8`), `4` on `40..48 GiB` UTILITY hosts, or `8` on confirmed
///   `>= 48 GiB` UTILITY hosts with `max_workers > 16` (where EthrexDB uses `4+4 = 8 MiB/worker`
///   -> `<= 64 MiB` aggregate EthrexDB scratch plus bounded staging reader buffers & rewind
///   caches), stepping down (`8 -> 4 -> 2 -> 0`) under tight FD headroom (`ulimit -n < 4096`).
/// - **Snapshot & dirty-shard tracking:** Compares [`SnapFlatStaging::byte_shard_gen`] before and
///   after every background build and requires that no mutation of the byte-shard was still waiting
///   in an overlay when the build started; any mutated shard is rebuilt at [`Self::finish`].
///   Sibling byte-shards of the same top-nibble shard may still be downloading during a build.
///   Authoritative staging compaction/durability/reader errors are latched separately from
///   disposable session errors and propagated fail-closed.
/// - **Verification & durability boundary:** Every shard's flat and Merkle pages are verified
///   cryptographically from disk immediately after construction via `build_and_verify_shard` while
///   hot in OS page cache. During [`Self::finish`], `ethrexdb.code` is immutable (zero concurrent
///   writes) and an unconditional uncached on-disk `CodeSlab::scrub_all()` runs concurrently with
///   the final shard burst (or directly when `burst_workers == 0`) and joins fail-closed BEFORE
///   stitching the 256 verified shard summaries, verifying top-level fanout pages & exact expected
///   state root fail-closed, and calling `fsync` before runtime open. Post-verification silent
///   bitrot of already-verified immutable leaf or CodeSlab records prior to activation is outside
///   the bulk-load verification boundary and is detected on runtime page/record CRC32C reads.
/// - **Non-blocking cancellation-safe lifecycle:** Every background worker owns a clone of the
///   `snap_cycle_barrier` read guard so cancelling any future can never release the barrier while a
///   worker is still touching staging. [`Drop`] offloads worker join + `.staging.*` cleanup onto
///   `spawn_blocking` whenever workers OR an unfinalized session remain on a Tokio runtime thread.
pub struct StreamingV6BulkCoordinator {
    store: Store,
    staging: Arc<SnapFlatStaging>,
    pivot_state_root: H256,
    session: Option<Arc<Box<dyn ShardedBulkLoadSession>>>,
    work: Arc<(Mutex<BgV6ShardQueue>, Condvar)>,
    built_gens: BuiltShardGens,
    bg_built_count: Arc<AtomicUsize>,
    bg_failed_attempts: Arc<AtomicUsize>,
    bg_abandoned_builds: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    /// Interrupts in-flight background `build_and_verify_shard` iterators within milliseconds on
    /// stale-pivot abort / Drop (left `false` during polite pauses so in-flight shards complete).
    hard_cancel: Arc<AtomicBool>,
    /// Speculative EthrexDB session error or background thread panic (safe to reset session).
    bg_session_err: Arc<AtomicBool>,
    /// Authoritative `SnapFlatStaging` compaction/durability/reader failure (MUST propagate fail-closed!).
    staging_err: Arc<Mutex<Option<SyncError>>>,
    bg_workers: usize,
    /// Runs per byte-shard that background workers read without compacting first.
    bg_run_limit: usize,
    /// The last byte-shards were submitted and workers build them until the queue is empty.
    draining: bool,
    submitted_byte_shards: Box<[bool]>,
    handles: Vec<std::thread::JoinHandle<()>>,
    _cycle_guard: Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>>,
    #[cfg(all(test, feature = "ethrexdb"))]
    compaction_dequeued: Arc<tokio::sync::Notify>,
}

impl Drop for StreamingV6BulkCoordinator {
    fn drop(&mut self) {
        // Publish `cancel` BEFORE `hard_cancel` so workers never observe hard-cancel with
        // `cancel == false`.
        self.cancel.store(true, Ordering::Release);
        self.hard_cancel.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.work;
            if let Ok(mut q) = lock.lock() {
                q.pending_top_shards.clear();
                q.ready_byte_shards.clear();
                q.closed = true;
                cvar.notify_all();
            }
        }
        let handles = std::mem::take(&mut self.handles);
        let session = self.session.take();
        let guard = self._cycle_guard.take();
        let staging = Arc::clone(&self.staging);
        let built_gens = Arc::clone(&self.built_gens);
        let failed = Arc::clone(&self.bg_session_err);
        let park = move || {
            if let Some(session) = session {
                Self::park(&staging, session, &built_gens, &failed);
            }
        };
        let staging_err = Arc::clone(&self.staging_err);
        let log_unreported_error = move || {
            if let Ok(mut err) = staging_err.lock()
                && let Some(err) = err.take()
            {
                error!(%err, "Background v6 build could not read or write the staging area");
            }
        };
        // P2-3: Offload BOTH active worker join AND paused/zero-worker PageStore teardown + unlink
        // whenever a Tokio runtime is available so Drop never blocks an executor thread.
        if !handles.is_empty()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn_blocking(move || {
                for handle in handles {
                    let _ = handle.join();
                }
                log_unreported_error();
                park();
                drop(guard);
            });
            return;
        }
        for handle in handles {
            let _ = handle.join();
        }
        log_unreported_error();
        park();
        drop(guard);
    }
}

/// The scrub of all stored bytecodes on a thread of its own, which is over when this is dropped.
struct CodeScrub(Option<std::thread::JoinHandle<(Result<(), StoreError>, u64)>>);

impl CodeScrub {
    fn run(store: &Store) -> (Result<(), StoreError>, u64) {
        let started = Instant::now();
        let scrubbed = store.scrub_code_slab_on_disk();
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        (scrubbed, elapsed_ms)
    }

    fn start(store: Store) -> Self {
        Self(
            std::thread::Builder::new()
                .name("v6-codeslab-scrub".to_string())
                .spawn(move || Self::run(&store))
                .ok(),
        )
    }

    /// The result of the scrub in `early`, or of one that runs now if there is none.
    fn finish(early: &Mutex<Option<Self>>, store: &Store) -> (Result<(), StoreError>, u64) {
        let handle = early
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|scrub| scrub.0.take());
        match handle {
            Some(handle) => handle.join().unwrap_or_else(|_| {
                (
                    Err(StoreError::Custom("bytecode scrub panicked".to_string())),
                    0,
                )
            }),
            None => Self::run(store),
        }
    }

    /// `error`, which ended the build, or what the scrub in `early` found if that is worse.
    fn or_worse(early: &Mutex<Option<Self>>, error: SyncError) -> SyncError {
        let handle = early
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|scrub| scrub.0.take());
        let scrubbed = handle.map_or(Ok(()), |handle| {
            handle.join().map_or_else(
                |_| Err(StoreError::Custom("bytecode scrub panicked".to_string())),
                |(scrubbed, _)| scrubbed,
            )
        });
        match scrubbed {
            Ok(()) => error,
            Err(scrub) => {
                tracing::error!(%scrub, %error, "The bytecodes are bad, and the build failed as well");
                SyncError::more_severe(error, scrub_error(scrub))
            }
        }
    }
}

/// What a failed scrub of the bytecodes means for a sync: bad data on this machine, which trying again
/// does not mend.
fn scrub_error(err: StoreError) -> SyncError {
    SyncError::FileSystem(format!(
        "ethrexdb CodeSlab integrity scrub failed before pivot activation: {err}"
    ))
}

impl Drop for CodeScrub {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = handle.join();
        }
    }
}

impl StreamingV6BulkCoordinator {
    #[allow(clippy::too_many_arguments)]
    fn spawn_bg_workers_for(
        store: &Store,
        staging: &Arc<SnapFlatStaging>,
        session: &Arc<Box<dyn ShardedBulkLoadSession>>,
        work: &Arc<(Mutex<BgV6ShardQueue>, Condvar)>,
        built_gens: &BuiltShardGens,
        bg_built_count: &Arc<AtomicUsize>,
        bg_failed_attempts: &Arc<AtomicUsize>,
        bg_abandoned_builds: &Arc<AtomicUsize>,
        cancel: &Arc<AtomicBool>,
        hard_cancel: &Arc<AtomicBool>,
        bg_session_err: &Arc<AtomicBool>,
        staging_err: &Arc<Mutex<Option<SyncError>>>,
        cycle_guard: &Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
        extra_workers: Option<ExtraWorkers>,
        #[cfg(all(test, feature = "ethrexdb"))] compaction_dequeued: &Arc<tokio::sync::Notify>,
    ) -> (Vec<std::thread::JoinHandle<()>>, usize) {
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        let max_workers = session.max_workers();
        // Confirmed >= 48 GiB UTILITY hosts with `max_workers > 16` (where EthrexDB selects the
        // 4 + 4 = 8 MiB/worker scratch budget) spawn 8 background workers (8 * 8 MiB = 64 MiB
        // exact aggregate EthrexDB scratch -> overlaps ~190-220/256 shards during Bulk Storage
        // while staying comfortably <= 4.8 GiB VmHWM); 40..48 GiB or `max_workers == 16` uses 4;
        // <= 40 GiB SIGMA or unknown RAM stays conservatively at 2.
        const BG_V6_UTILITY_8_MIN_RAM_BYTES: usize = 48 * 1024 * 1024 * 1024;
        let is_confirmed_large_utility = ethrex_storage::detected_memory_limit_bytes()
            .is_some_and(|limit| limit >= BG_V6_UTILITY_8_MIN_RAM_BYTES);
        let planned_bg = if soft_limit.is_some_and(|s| s < MIN_SOFT_NOFILE_FOR_BG_V6_BUILD) {
            0
        } else if let Some(extra) = &extra_workers {
            extra.count
        } else if max_workers <= 8 {
            2
        } else if is_confirmed_large_utility && max_workers > 16 {
            8
        } else {
            4
        };
        let mut bg_workers = 0usize;
        // Reading every run a writer may leave behind takes more descriptors than reading a
        // compacted shard, but does not need the shard writer to wait for a compaction.
        let mut run_limit = MAX_INGEST_RUNS_PER_SHARD;
        // Workers of one queue must agree on whether they compact a shard before reading it.
        let least_run_limit = extra_workers
            .as_ref()
            .map_or(MAX_INGEST_RUNS_PER_SHARD, |extra| extra.run_limit);
        for cand in [planned_bg, planned_bg / 2, 4, 2] {
            if cand == 0 || cand > planned_bg {
                continue;
            }
            let lim = compute_ingest_run_limit_for_workers(
                soft_limit,
                open_fds,
                FD_PROBE_SUPPORTED,
                cand,
            );
            #[cfg(all(test, feature = "ethrexdb"))]
            let lim = lim.map(|l| l.min(staging.max_runs_by_descriptors.load(Ordering::Relaxed)));
            if lim.is_some_and(|l| l >= least_run_limit) {
                bg_workers = cand;
                if extra_workers.is_some() {
                    run_limit = least_run_limit;
                } else if lim.is_some_and(|l| l >= staging.storage_run_limit) {
                    run_limit = staging.storage_run_limit;
                }
                break;
            }
        }
        let mut handles = Vec::with_capacity(bg_workers);

        for worker_idx in 0..bg_workers {
            let w_store = store.clone();
            let w_staging = Arc::clone(staging);
            let w_session = Arc::clone(session);
            let w_work = Arc::clone(work);
            let w_built_gens = Arc::clone(built_gens);
            let w_built_count = Arc::clone(bg_built_count);
            let w_failed_attempts = Arc::clone(bg_failed_attempts);
            let w_abandoned_builds = Arc::clone(bg_abandoned_builds);
            let w_cancel = Arc::clone(cancel);
            let w_hard_cancel = Arc::clone(hard_cancel);
            let w_session_err = Arc::clone(bg_session_err);
            let w_staging_err = Arc::clone(staging_err);
            // P0-1: Every worker thread owns a clone of the shared cycle-barrier read guard for
            // its entire lifetime so future cancellation can NEVER release `snap_cycle_barrier`
            // while a background worker is still touching `SnapFlatStaging`.
            let w_cycle_guard = Arc::clone(cycle_guard);
            #[cfg(all(test, feature = "ethrexdb"))]
            let w_compaction_dequeued = Arc::clone(compaction_dequeued);
            let builder = std::thread::Builder::new().name(format!("v6-shard-bg-{worker_idx}"));
            match builder.spawn(move || {
                let _worker_cycle_guard = w_cycle_guard;
                let dummy_codes = Arc::new(VerifiedCodeSet::new());
                let ranges = shard_ranges_256();
                loop {
                    let next_job = {
                        let (lock, cvar) = &*w_work;
                        let Ok(mut q) = lock.lock() else {
                            break;
                        };
                        loop {
                            if w_cancel.load(Ordering::Acquire) {
                                break None;
                            }
                            // Compact newly quiescent top-shards FIRST (heaviest first) so all
                            // their byte-shards enter the global LPT max-heap before workers grab
                            // smaller byte-shards from an earlier top-shard.
                            if let Some((top_shard, bytes)) = q.pop_heaviest_pending_top_shard() {
                                q.preparing = q.preparing.saturating_add(1);
                                break Some(Ok((top_shard, bytes)));
                            }
                            if let Some((_weight, byte_shard)) = q.ready_byte_shards.pop() {
                                break Some(Err(byte_shard));
                            }
                            if q.closed && q.preparing == 0 {
                                break None;
                            }
                            let Ok(next_q) = cvar.wait(q) else {
                                break None;
                            };
                            q = next_q;
                        }
                    };
                    let Some(job) = next_job else {
                        break;
                    };
                    match job {
                        Ok((top_shard, byte_shards)) => {
                            let _preparing = PreparingGuard(&w_work);
                            #[cfg(all(test, feature = "ethrexdb"))]
                            w_compaction_dequeued.notify_waiters();
                            if let Err(err) = w_staging.prepare_byte_shards_for_ingest(
                                top_shard,
                                &byte_shards,
                                run_limit,
                            ) {
                                // P1-3: Authoritative staging compaction/durability errors MUST
                                // ALWAYS be latched (even during cancel) and propagated fail-closed
                                // rather than silently masked by a session reset.
                                warn!(
                                    top_shard,
                                    error = %err,
                                    "Authoritative flat staging compaction failed in background v6 worker"
                                );
                                if let Ok(mut slot) = w_staging_err.lock()
                                    && slot.is_none()
                                {
                                    *slot = Some(err);
                                }
                                w_cancel.store(true, Ordering::Release);
                                w_work.1.notify_all();
                                break;
                            }
                            if w_cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let byte_weights =
                                w_staging.active_byte_shard_weight_bytes_for_top_shard(top_shard);
                            let (lock, cvar) = &*w_work;
                            if let Ok(mut q) = lock.lock()
                                && !w_cancel.load(Ordering::Acquire)
                            {
                                for b in byte_shards {
                                    let weight = byte_weights
                                        .get(usize::from(b & 0x0f))
                                        .copied()
                                        .unwrap_or(0);
                                    q.ready_byte_shards.push((weight, b));
                                }
                                cvar.notify_all();
                            }
                        }
                        Err(byte_shard) => {
                            // Sample the generation BEFORE checking overlays (see
                            // `byte_shard_has_pending_overlay`). Writes to sibling byte-shards may
                            // continue throughout the build and do not affect either check.
                            let gen_before = w_staging.byte_shard_gen(byte_shard);
                            if w_staging.byte_shard_has_pending_overlay(byte_shard) {
                                debug!(
                                    byte_shard,
                                    "Skipping background v6 byte-shard build with pending overlay entries"
                                );
                                continue;
                            }
                            let digests = Arc::new(Mutex::new(AccountDigests::default()));
                            let source = SnapStagingShardedSource {
                                staging: &w_staging,
                                target_store: &w_store,
                                verified_codes: Arc::clone(&dummy_codes),
                                verify_codes: false,
                                shard_ranges: ranges,
                                staging_err_sink: Some(Arc::clone(&w_staging_err)),
                                digests: Some(Arc::clone(&digests)),
                                hard_cancel: Some(w_hard_cancel.as_ref()),
                            };
                            let build_t0 = Instant::now();
                            let build_res =
                                w_session.build_and_verify_shard(usize::from(byte_shard), &source);
                            log_slow_shard_build(&w_staging, byte_shard, build_t0, "background");
                            let snapshot_stable =
                                w_staging.byte_shard_gen(byte_shard) == gen_before;
                            match build_res {
                                Ok(()) => {
                                    // P1-4: A completed shard with a strictly stable snapshot is
                                    // valid even if `pause_bg_workers_async` set `w_cancel` while
                                    // this shard was in flight! Record its `(gen, code_commitment)`
                                    // so resume/finish reuses it instead of abandoning disk pages;
                                    // count unstable snapshots explicitly in `bg_abandoned_builds`.
                                    if snapshot_stable
                                        && let Ok(digests) = digests.lock()
                                        && let Ok(mut gens) = w_built_gens.lock()
                                        && let Some(slot) = gens.get_mut(usize::from(byte_shard))
                                    {
                                        let from = digests.clone().finish(gen_before);
                                        if slot.is_none() {
                                            w_built_count.fetch_add(1, Ordering::Relaxed);
                                        }
                                        *slot = Some(from);
                                        drop(gens);
                                        if let Err(err) = w_staging.after_build(
                                            w_session.as_ref().as_ref(),
                                            byte_shard,
                                            &from,
                                        ) {
                                            error!(byte_shard, %err, "Deleting staged storage failed");
                                            if let Ok(mut slot) = w_staging_err.lock() {
                                                slot.get_or_insert(err);
                                            }
                                            w_cancel.store(true, Ordering::Release);
                                            w_work.1.notify_all();
                                            break;
                                        }
                                    } else {
                                        w_abandoned_builds.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                Err(err) => {
                                    // P1-2: Check authoritative staging error latch FIRST (before
                                    // snapshot stability or cancel!) so staging durability/I/O
                                    // failures triggered inside `iter_accounts_range` or slot reads
                                    // are NEVER swallowed as disposable session errors.
                                    if w_staging_err.lock().is_ok_and(|slot| slot.is_some()) {
                                        warn!(
                                            byte_shard,
                                            error = %err,
                                            "Authoritative staging error during background v6 shard read"
                                        );
                                        w_cancel.store(true, Ordering::Release);
                                        w_work.1.notify_all();
                                        break;
                                    }
                                    w_failed_attempts.fetch_add(1, Ordering::Relaxed);
                                    if !snapshot_stable
                                        || w_cancel.load(Ordering::Acquire)
                                        || w_hard_cancel.load(Ordering::Acquire)
                                    {
                                        debug!(
                                            byte_shard,
                                            error = %err,
                                            "Background v6 byte-shard build raced with staging mutation or cancel; will rebuild cleanly at finish"
                                        );
                                    } else {
                                        warn!(
                                            byte_shard,
                                            error = %err,
                                            "Background v6 byte-shard build failed; falling back to fresh session at finish"
                                        );
                                        w_session_err.store(true, Ordering::Release);
                                        w_cancel.store(true, Ordering::Release);
                                        w_work.1.notify_all();
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }) {
                Ok(handle) => handles.push(handle),
                Err(err) => {
                    warn!(
                        worker_idx,
                        error = %err,
                        "Failed to spawn background v6 shard worker thread"
                    );
                    break;
                }
            }
        }
        (handles, run_limit)
    }

    /// Goes on with the state file that an earlier coordinator has worked on, if there is one. What it
    /// has built from data that has not changed since is good for any pivot.
    #[allow(clippy::type_complexity)]
    fn open_session(
        store: &Store,
        staging: &SnapFlatStaging,
    ) -> Result<(Arc<Box<dyn ShardedBulkLoadSession>>, BuiltShardGens), SyncError> {
        if let Some(parked) = staging.take_parked_session()? {
            return Ok((parked.session, parked.built_from));
        }
        if staging.has_released_storage() {
            return Err(io_err(
                "the state file with the released storage is not open",
            ));
        }
        let session = store
            .open_durable_sharded_bulk_session(&shard_ranges_256(), &[])
            .map_err(SyncError::Store)?
            .ok_or_else(|| io_err("no new state file"))?;
        let built_from = Arc::new(Mutex::new(vec![None; V6_SHARD_COUNT].into_boxed_slice()));
        Ok((Arc::new(session), built_from))
    }

    fn unchanged_shards(
        staging: &SnapFlatStaging,
        built_from: &BuiltShardGens,
    ) -> Result<Box<[bool]>, SyncError> {
        let built_from = built_from
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        let unchanged = (0..=u8::MAX).zip(built_from.iter()).map(|(byte, from)| {
            from.is_some_and(|from| from.mutation_gen == staging.byte_shard_gen(byte))
        });
        Ok(unchanged.collect())
    }

    /// Open a streaming EthrexDB v6 bulk session for `pivot_state_root` and spawn bounded
    /// background shard builder threads (when FD headroom permits). Returns `Ok(None)` on
    /// non-EthrexDB stores.
    pub fn try_open(
        store: Store,
        staging: Arc<SnapFlatStaging>,
        pivot_state_root: H256,
        cycle_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    ) -> Result<Option<Self>, SyncError> {
        if !store.is_inline_merkle_v2() {
            return Ok(None);
        }
        let (session, built_gens) = Self::open_session(&store, &staging)?;
        let max_workers = session.max_workers();
        let submitted_byte_shards = Self::unchanged_shards(&staging, &built_gens)?;
        let already_built = submitted_byte_shards.iter().filter(|built| **built).count();
        let work = Arc::new((Mutex::new(BgV6ShardQueue::default()), Condvar::new()));
        let bg_built_count = Arc::new(AtomicUsize::new(already_built));
        let bg_failed_attempts = Arc::new(AtomicUsize::new(0));
        let bg_abandoned_builds = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let hard_cancel = Arc::new(AtomicBool::new(false));
        let bg_session_err = Arc::new(AtomicBool::new(false));
        let staging_err = Arc::new(Mutex::new(None));
        #[cfg(all(test, feature = "ethrexdb"))]
        let compaction_dequeued = Arc::new(tokio::sync::Notify::new());

        let (handles, bg_run_limit) = Self::spawn_bg_workers_for(
            &store,
            &staging,
            &session,
            &work,
            &built_gens,
            &bg_built_count,
            &bg_failed_attempts,
            &bg_abandoned_builds,
            &cancel,
            &hard_cancel,
            &bg_session_err,
            &staging_err,
            &cycle_guard,
            None,
            #[cfg(all(test, feature = "ethrexdb"))]
            &compaction_dequeued,
        );
        let actual_bg_workers = handles.len();
        info!(
            bg_workers = actual_bg_workers,
            max_burst_workers = max_workers,
            already_built,
            pivot_root = %pivot_state_root,
            "Opened streaming EthrexDB v6 sharded bulk-load session"
        );
        Ok(Some(Self {
            store,
            staging,
            pivot_state_root,
            session: Some(session),
            work,
            built_gens,
            bg_built_count,
            bg_failed_attempts,
            bg_abandoned_builds,
            cancel,
            hard_cancel,
            bg_session_err,
            staging_err,
            bg_workers: actual_bg_workers,
            bg_run_limit,
            draining: false,
            submitted_byte_shards,
            handles,
            _cycle_guard: Some(cycle_guard),
            #[cfg(all(test, feature = "ethrexdb"))]
            compaction_dequeued,
        }))
    }

    /// Open a burst-only EthrexDB v6 sharded bulk session (`bg_workers = 0`) for immediate
    /// parallel finalization via [`Self::finish`] when no background overlap session was active.
    pub fn open_burst_only(
        store: Store,
        staging: Arc<SnapFlatStaging>,
        pivot_state_root: H256,
    ) -> Result<Self, SyncError> {
        let (session, built_gens) = Self::open_session(&store, &staging)?;
        Ok(Self {
            store,
            staging,
            pivot_state_root,
            session: Some(session),
            work: Arc::new((Mutex::new(BgV6ShardQueue::default()), Condvar::new())),
            built_gens,
            bg_built_count: Arc::new(AtomicUsize::new(0)),
            bg_failed_attempts: Arc::new(AtomicUsize::new(0)),
            bg_abandoned_builds: Arc::new(AtomicUsize::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            hard_cancel: Arc::new(AtomicBool::new(false)),
            bg_session_err: Arc::new(AtomicBool::new(false)),
            staging_err: Arc::new(Mutex::new(None)),
            bg_workers: 0,
            bg_run_limit: MAX_INGEST_RUNS_PER_SHARD,
            draining: false,
            submitted_byte_shards: vec![false; V6_SHARD_COUNT].into_boxed_slice(),
            handles: Vec::new(),
            _cycle_guard: None,
            #[cfg(all(test, feature = "ethrexdb"))]
            compaction_dequeued: Arc::new(tokio::sync::Notify::new()),
        })
    }

    #[cfg(all(test, feature = "ethrexdb"))]
    pub fn compaction_dequeued_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.compaction_dequeued)
    }

    #[inline]
    pub fn pivot_state_root(&self) -> H256 {
        self.pivot_state_root
    }

    /// Whether byte-shards can be built while siblings in their top-nibble shard are still being
    /// written, without making the shard writer wait for a compaction. If not, submit byte-shards
    /// only once their whole top-nibble shard is quiescent.
    #[inline]
    pub fn builds_beside_writers(&self) -> bool {
        self.bg_run_limit >= self.staging.storage_run_limit
    }

    #[inline]
    pub fn is_background_active(&self) -> bool {
        self.bg_workers > 0
            && !self.cancel.load(Ordering::Acquire)
            && !self.bg_session_err.load(Ordering::Acquire)
            && self.staging_err.lock().is_ok_and(|slot| slot.is_none())
    }

    /// Returns `true` if `byte_shard` is already queued, building or built for this pivot.
    #[inline]
    pub fn is_byte_shard_submitted(&self, byte_shard: u8) -> bool {
        self.submitted_byte_shards
            .get(usize::from(byte_shard))
            .copied()
            .unwrap_or(true)
    }

    #[inline]
    pub fn pre_built_count(&self) -> usize {
        self.bg_built_count.load(Ordering::Relaxed)
    }

    /// Clone the active cycle-barrier read guard (when background workers are running) so
    /// co-running [`crate::sync::storage_ingest::ParallelFlatStorageWriters`] reuse it instead of
    /// issuing a nested `snap_cycle_barrier.read_owned().await`.
    #[inline]
    pub fn cycle_guard(&self) -> Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>> {
        self._cycle_guard.as_ref().map(Arc::clone)
    }

    fn take_staging_error(&self) -> Result<(), SyncError> {
        let mut guard = self
            .staging_err
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?;
        if let Some(err) = guard.take() {
            return Err(err);
        }
        Ok(())
    }

    /// Resume background shard builder threads on an existing paused coordinator for another
    /// same-pivot bulk storage round (P2-1). Offloads blocking staging-size traversal onto
    /// `spawn_blocking` WITHOUT cloning `self.session` into the detached task and BEFORE mutating
    /// coordinator state or spawning threads, so cancelling the future mid-await never detaches
    /// untracked workers, leaks a session `Arc` reference, or corrupts queue state.
    pub async fn resume_bg_workers_async(
        &mut self,
        cycle_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
    ) -> Result<(), SyncError> {
        self.take_staging_error()?;
        if !self.handles.is_empty() || self.bg_session_err.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(session) = self.session.as_ref().map(Arc::clone) else {
            return Ok(());
        };
        if let Ok(gens) = self.built_gens.lock() {
            for (slot, built) in self.submitted_byte_shards.iter_mut().zip(gens.iter()) {
                *slot = built.is_some();
            }
        }
        self.cancel.store(false, Ordering::Release);
        self.hard_cancel.store(false, Ordering::Release);
        {
            let (lock, _) = &*self.work;
            if let Ok(mut q) = lock.lock() {
                q.pending_top_shards.clear();
                q.ready_byte_shards.clear();
                q.preparing = 0;
                q.closed = false;
            }
        }
        let (handles, bg_run_limit) = Self::spawn_bg_workers_for(
            &self.store,
            &self.staging,
            &session,
            &self.work,
            &self.built_gens,
            &self.bg_built_count,
            &self.bg_failed_attempts,
            &self.bg_abandoned_builds,
            &self.cancel,
            &self.hard_cancel,
            &self.bg_session_err,
            &self.staging_err,
            &cycle_guard,
            None,
            #[cfg(all(test, feature = "ethrexdb"))]
            &self.compaction_dequeued,
        );
        self.bg_workers = handles.len();
        self.bg_run_limit = bg_run_limit;
        self.handles = handles;
        self._cycle_guard = Some(cycle_guard);
        Ok(())
    }

    /// Stop and join all background shard builder threads off the Tokio executor and release the
    /// cycle-barrier read guard, keeping the underlying `V6ShardedBulkSession` and all pre-built
    /// shard state intact for [`Self::finish`]. When `cancel_inflight` is `true` (stale-pivot
    /// rotation, proactive pivot refresh, or fatal error), sets `hard_cancel` so any in-flight
    /// mega-shard exits within milliseconds instead of blocking for minutes on a doomed pivot.
    /// Propagates any authoritative `SnapFlatStaging` failure latched by a background worker
    /// (P1-2 / P1-3).
    pub async fn pause_or_abort_bg_workers_async(
        &mut self,
        cancel_inflight: bool,
    ) -> Result<(), SyncError> {
        if cancel_inflight {
            // Publish `cancel` BEFORE `hard_cancel` so workers observing hard-cancel always see
            // cancellation cleanly without tripping `bg_session_err`.
            self.cancel.store(true, Ordering::Release);
            self.hard_cancel.store(true, Ordering::Release);
        }
        self.pause_bg_workers_async().await
    }

    /// Stop and join all background shard builder threads off the Tokio executor and release the
    /// cycle-barrier read guard, keeping the underlying `V6ShardedBulkSession` and all pre-built
    /// shard state intact for [`Self::finish`]. Propagates any authoritative `SnapFlatStaging`
    /// failure latched by a background worker (P1-2 / P1-3).
    pub async fn pause_bg_workers_async(&mut self) -> Result<(), SyncError> {
        self.cancel.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.work;
            if let Ok(mut q) = lock.lock() {
                q.pending_top_shards.clear();
                q.ready_byte_shards.clear();
                q.closed = true;
                cvar.notify_all();
            }
        }
        let handles = std::mem::take(&mut self.handles);
        let join_guard = self._cycle_guard.as_ref().map(Arc::clone);
        let session_err_flag = Arc::clone(&self.bg_session_err);
        if !handles.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                // P0-1: Hold `join_guard` alongside worker-owned guards until every handle joins.
                let _guard = join_guard;
                for handle in handles {
                    if handle.join().is_err() {
                        tracing::error!("Background v6 shard worker thread panicked");
                        session_err_flag.store(true, Ordering::Release);
                    }
                }
            })
            .await;
        }
        self.draining = false;
        self.bg_workers = 0;
        let _ = self._cycle_guard.take();
        self.take_staging_error()
    }

    /// Build `byte_shards` and everything still queued with as many workers as [`Self::finish`]
    /// would use, and return at once. For use after the last storage slot has arrived: healing and
    /// bytecodes can go on meanwhile, and a byte-shard they change is rebuilt by [`Self::finish`],
    /// which first waits for the workers.
    ///
    /// Workers keep the cycle barrier's read guard until they exit. The coordinator gives up its
    /// own, so a queued exclusive waiter is only ever held up by work that does not wait for it.
    ///
    /// Returns `false` and does nothing if there are no workers, and then still has the guard.
    #[must_use]
    pub fn build_rest_in_background(&mut self, byte_shards: &[u8]) -> bool {
        if !self.is_background_active() || self._cycle_guard.is_none() {
            return false;
        }
        for top_shard in 0..SHARD_COUNT {
            let ready = byte_shards
                .iter()
                .copied()
                .filter(|b| usize::from(b >> 4) == top_shard)
                .collect();
            self.submit_quiescent_byte_shards(top_shard, ready);
        }
        let (Some(session), Some(cycle_guard)) = (self.session.as_ref(), self._cycle_guard.take())
        else {
            return false;
        };
        let extra_workers = session.max_workers().saturating_sub(self.handles.len());
        let (extra, _) = Self::spawn_bg_workers_for(
            &self.store,
            &self.staging,
            session,
            &self.work,
            &self.built_gens,
            &self.bg_built_count,
            &self.bg_failed_attempts,
            &self.bg_abandoned_builds,
            &self.cancel,
            &self.hard_cancel,
            &self.bg_session_err,
            &self.staging_err,
            &cycle_guard,
            Some(ExtraWorkers {
                count: extra_workers,
                run_limit: self.bg_run_limit,
            }),
            #[cfg(all(test, feature = "ethrexdb"))]
            &self.compaction_dequeued,
        );
        self.handles.extend(extra);
        self.bg_workers = self.handles.len();
        self.draining = true;
        let (lock, cvar) = &*self.work;
        if let Ok(mut q) = lock.lock() {
            q.closed = true;
            cvar.notify_all();
        }
        true
    }

    /// Whether [`Self::build_rest_in_background`] was called and no pause or resume since.
    #[inline]
    pub fn is_draining(&self) -> bool {
        self.draining
    }

    /// Enqueue quiescent `byte_shards` belonging to `top_shard` (`0..16`) for background
    /// `build_and_verify_shard`. May be called repeatedly for one `top_shard` as more of its
    /// byte-shards become quiescent; already submitted ones are ignored. Returns `true` if any
    /// byte-shard was queued.
    pub fn submit_quiescent_byte_shards(&mut self, top_shard: usize, byte_shards: Vec<u8>) -> bool {
        if !self.is_background_active() {
            return false;
        }
        let mut filtered = Vec::with_capacity(byte_shards.len());
        for b in byte_shards {
            if usize::from(b >> 4) != top_shard {
                continue;
            }
            if let Some(byte_slot) = self.submitted_byte_shards.get_mut(usize::from(b))
                && !*byte_slot
            {
                *byte_slot = true;
                filtered.push(b);
            }
        }
        if filtered.is_empty() {
            return false;
        }
        let top_weight = self.staging.top_shard_active_weight_bytes(top_shard);
        let (lock, cvar) = &*self.work;
        if let Ok(mut q) = lock.lock()
            && !self.cancel.load(Ordering::Acquire)
        {
            q.pending_top_shards.push((top_weight, top_shard, filtered));
            cvar.notify_all();
            return true;
        }
        false
    }

    fn stop_and_join_bg_workers(&mut self) {
        self.cancel.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.work;
            if let Ok(mut q) = lock.lock() {
                q.pending_top_shards.clear();
                q.ready_byte_shards.clear();
                q.closed = true;
                cvar.notify_all();
            }
        }
        self.join_bg_workers();
    }

    fn join_bg_workers(&mut self) {
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                tracing::error!("Background v6 shard worker thread panicked");
                self.bg_session_err.store(true, Ordering::Release);
            }
        }
        self.bg_workers = 0;
    }

    /// Synchronously stop background workers, leave the state file to the next coordinator, and
    /// release the cycle-barrier read guard.
    pub fn abort(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.hard_cancel.store(true, Ordering::Release);
        self.stop_and_join_bg_workers();
        if let Some(session) = self.session.take() {
            Self::park(
                &self.staging,
                session,
                &self.built_gens,
                &self.bg_session_err,
            );
        }
        let _ = self._cycle_guard.take();
    }

    /// Leaves the state file to the next coordinator, unless it is of no use to it.
    fn park(
        staging: &SnapFlatStaging,
        session: Arc<Box<dyn ShardedBulkLoadSession>>,
        built_from: &BuiltShardGens,
        failed: &AtomicBool,
    ) {
        if !failed.load(Ordering::Acquire) || staging.has_released_storage() {
            staging.park_session(ParkedSession {
                session,
                built_from: Arc::clone(built_from),
            });
        }
    }

    /// Offload [`Self::abort`] onto `spawn_blocking` so Tokio workers never block waiting for an
    /// in-flight background shard build to finish on pivot rotation or cancel.
    ///
    /// The staging area outlives the session, so a failure to read or write it that a worker ran
    /// into is returned even though the session is given up.
    pub async fn abort_async(mut self) -> Result<(), SyncError> {
        tokio::task::spawn_blocking(move || {
            self.abort();
            self.take_staging_error()
        })
        .await?
    }

    /// Where workers record the first failure of the staging area they run into.
    pub(crate) fn staging_error(&self) -> Arc<Mutex<Option<SyncError>>> {
        Arc::clone(&self.staging_err)
    }

    /// The first failure of the staging area a worker has run into so far, if any.
    pub fn check_staging(&self) -> Result<(), SyncError> {
        self.take_staging_error()
    }

    /// Stop background workers, compact any remaining uncompacted shards, rebuild ONLY unbuilt or
    /// mutated byte-shards across all `max_workers` in parallel (with hot-page-cache per-shard
    /// verification), stitch the 256 shards in ~5–20 ms via `V6ShardedBulkSession::finish`, and
    /// return the staged off-line pivot handle for atomic activation.
    pub fn finish(
        self,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        reconciled: Option<ReconciledFlatBytecodes>,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, SyncError> {
        let (staged, _stats) =
            self.finish_inner(pivot_number, pivot_hash, pivot_state_root, reconciled)?;
        Ok(staged)
    }

    #[cfg(all(test, feature = "ethrexdb"))]
    pub fn finish_with_stats(
        self,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        reconciled: Option<ReconciledFlatBytecodes>,
    ) -> Result<(Box<dyn StagedInlineMerkleV2Pivot>, StreamingV6FinishStats), SyncError> {
        let (
            staged,
            (pre_built_shards, dirty_rebuilt_shards, burst_shards, burst_workers, reset_session),
        ) = self.finish_inner(pivot_number, pivot_hash, pivot_state_root, reconciled)?;
        Ok((
            staged,
            StreamingV6FinishStats {
                pre_built_shards,
                dirty_rebuilt_shards,
                burst_shards,
                burst_workers,
                reset_session,
            },
        ))
    }

    #[allow(clippy::type_complexity)]
    fn finish_inner(
        self,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        reconciled: Option<ReconciledFlatBytecodes>,
    ) -> Result<
        (
            Box<dyn StagedInlineMerkleV2Pivot>,
            (usize, usize, usize, usize, bool),
        ),
        SyncError,
    > {
        // Every required bytecode is stored by now and none is written before the activation, so the scrub
        // can go on beside all that follows.
        let early_scrub = Mutex::new(
            reconciled
                .is_some()
                .then(|| CodeScrub::start(self.store.clone())),
        );
        self.finish_beside_scrub(
            pivot_number,
            pivot_hash,
            pivot_state_root,
            reconciled,
            &early_scrub,
        )
        .map_err(|err| CodeScrub::or_worse(&early_scrub, err))
    }

    #[allow(clippy::type_complexity)]
    fn finish_beside_scrub(
        mut self,
        pivot_number: u64,
        pivot_hash: H256,
        pivot_state_root: H256,
        reconciled: Option<ReconciledFlatBytecodes>,
        early_scrub: &Mutex<Option<CodeScrub>>,
    ) -> Result<
        (
            Box<dyn StagedInlineMerkleV2Pivot>,
            (usize, usize, usize, usize, bool),
        ),
        SyncError,
    > {
        let total_t0 = Instant::now();
        // Step 1: Stop background workers immediately so remaining shards burst at full
        // `max_workers` (32 on UTILITY / 8 on SIGMA) rather than draining at 2–4 threads (or wait
        // for them if they already are that many, see `build_rest_in_background`),
        // and propagate any authoritative staging compaction/durability/reader error fail-closed.
        let drain_t0 = Instant::now();
        // Nothing writes to the staging area any more except the workers, which merge runs, so most of
        // it can be synced while they build. Step 3 syncs what they add.
        let staging = Arc::clone(&self.staging);
        let synced = std::thread::scope(|scope| {
            let sync = std::thread::Builder::new()
                .name("v6-staging-sync".into())
                .spawn_scoped(scope, || staging.sync_all_runs())
                .map_err(|err| io_err(format!("start the sync of the staging area: {err}")));
            if self.draining {
                self.join_bg_workers();
            } else {
                self.stop_and_join_bg_workers();
            }
            sync?.join().unwrap_or(Err(SyncError::FlatStatePoisoned))
        });
        // A worker that comes across a file whose sync has failed only knows that it did.
        if let Err(sync_err) = synced {
            return Err(match self.take_staging_error() {
                Ok(()) => sync_err,
                Err(worker_err) => {
                    tracing::error!(%sync_err, %worker_err, "Syncing the staging area and building from it failed");
                    SyncError::more_severe(sync_err, worker_err)
                }
            });
        }
        self.take_staging_error()?;
        let drain_ms = u64::try_from(drain_t0.elapsed().as_millis()).unwrap_or(u64::MAX);

        // Step 2: Unwrap the sole `ShardedBulkLoadSession` owner to read its planned `max_workers`.
        let mut session = match self.session.take() {
            Some(arc_sess) => Arc::try_unwrap(arc_sess).map_err(|_| {
                SyncError::Store(StoreError::Custom(
                    "StreamingV6BulkCoordinator session still referenced after joining workers"
                        .into(),
                ))
            })?,
            None => self
                .store
                .open_durable_sharded_bulk_session(&shard_ranges_256(), &[])
                .map_err(SyncError::Store)?
                .ok_or_else(|| io_err("no new state file"))?,
        };

        // Step 3: Flush overlays, drain retained unsynced FDs, and size the per-shard run limit to
        // live FD headroom for actual `session.max_workers()` (P1-4).
        let compact_t0 = Instant::now();
        self.staging.sync_all_runs()?;
        let (soft_limit, open_fds) = probe_fd_limits_atomic();
        let planned_workers = session.max_workers();
        let ingest_run_limit = compute_ingest_run_limit_for_workers(
            soft_limit,
            open_fds,
            FD_PROBE_SUPPORTED,
            planned_workers,
        )
        .ok_or_else(|| {
            SyncError::Store(StoreError::Custom(format!(
                "insufficient file descriptor headroom for ethrexdb v6 bulk ingestion \
                 (soft_limit={soft_limit:?}, open_fds={open_fds:?}, planned_workers={planned_workers}); raise `ulimit -n` (recommended >= 65536)"
            )))
        })?;
        // Step 4: Classify clean pre-built, dirty-rebuilt, and unbuilt byte-shards via exact
        // `byte_shard_gen`, and enforce shard-count, abandoned-build, and unconditional physical
        // staging-file bloat guards (P1-4).
        let gens_snapshot = self
            .built_gens
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .clone();
        let mut clean_pre_built: Vec<(usize, u64, [u8; 32])> = Vec::new();
        let mut dirty_rebuilt_count = 0usize;
        let mut remaining_shards: Vec<usize> = Vec::new();
        for (shard_idx, recorded) in gens_snapshot.iter().enumerate() {
            let b = u8::try_from(shard_idx).unwrap_or(u8::MAX);
            let live_gen = self.staging.byte_shard_gen(b);
            let completed = session.is_shard_completed(shard_idx);
            if completed
                && let Some(from) = *recorded
                && from.mutation_gen == live_gen
            {
                clean_pre_built.push((shard_idx, live_gen, from.codes));
            } else {
                if completed || recorded.is_some() {
                    dirty_rebuilt_count = dirty_rebuilt_count.saturating_add(1);
                }
                remaining_shards.push(shard_idx);
            }
        }

        let failed_attempts = self.bg_failed_attempts.load(Ordering::Acquire);
        let abandoned_builds = self.bg_abandoned_builds.load(Ordering::Acquire);
        // The storage that was released is only in this session. Pages of failed or replaced builds are
        // used again, so nothing else speaks against going on with it.
        let released = self.staging.has_released_storage();
        let reset_session = self.bg_session_err.load(Ordering::Acquire) && !released;
        if reset_session {
            // Drop old session FIRST so its temporary staging file is unlinked before allocating
            // a fresh staging file (zero concurrent double-disk peak!).
            drop(session);
            session = self
                .store
                .open_durable_sharded_bulk_session(&shard_ranges_256(), &[])
                .map_err(SyncError::Store)?
                .ok_or_else(|| io_err("no new state file"))?;
            clean_pre_built.clear();
            dirty_rebuilt_count = 0;
            remaining_shards = (0..V6_SHARD_COUNT).collect();
        }

        // Bound open runs only for byte-shards that still have to be built. Shards whose
        // byte-shards were all pre-built are not read again and need no compaction.
        let mut remaining_by_top: [Vec<u8>; SHARD_COUNT] = Default::default();
        for &shard_idx in &remaining_shards {
            if let Ok(b) = u8::try_from(shard_idx)
                && let Some(bytes) = remaining_by_top.get_mut(usize::from(b >> 4))
            {
                bytes.push(b);
            }
        }
        let prepare_shard = |(shard, bytes): (usize, &Vec<u8>)| -> Result<(), SyncError> {
            if bytes.is_empty() {
                return Ok(());
            }
            self.staging
                .prepare_byte_shards_for_ingest(shard, bytes, ingest_run_limit)
        };
        let threads = (ingest_run_limit >= MAX_INGEST_RUNS_PER_SHARD
            && !remaining_shards.is_empty())
        .then(|| own_threads("v6-prepare", rayon::current_num_threads()))
        .flatten();
        if let Some(threads) = threads {
            threads.install(|| {
                remaining_by_top
                    .par_iter()
                    .enumerate()
                    .try_for_each(prepare_shard)
            })?;
        } else {
            remaining_by_top
                .iter()
                .enumerate()
                .try_for_each(prepare_shard)?;
        }
        let compact_ms = u64::try_from(compact_t0.elapsed().as_millis()).unwrap_or(u64::MAX);

        let staging_id = self.staging.instance_id();
        let store_token = self.store.backend_instance_token();
        // P1-2: Validate BOTH staging and backend ownership BEFORE trusting the token's
        // `verified_codes` cache or reconciliation proof so a token from store A can NEVER
        // authorize cached verification or skip uncached CodeSlab scrubbing on store B!
        let valid_reconciled =
            reconciled.filter(|r| r.matches_owner(staging_id, store_token.as_ref()));
        let verified_codes = valid_reconciled
            .as_ref()
            .map(ReconciledFlatBytecodes::verified_codes)
            .unwrap_or_else(|| Arc::new(VerifiedCodeSet::new()));
        // P1-1 + P1-5: Fail-closed bytecode integrity verification for every clean pre-built shard
        // not cryptographically bound (staging instance, store instance, generation, AND SHA-256
        // ordered `(account_hash, code_hash)` commitment!) by `valid_reconciled`. On fallback,
        // recompute the shard's ordered `(account_hash, code_hash)` commitment and reject any
        // silent staging divergence against `built_commitment`!
        for &(shard_idx, live_gen, built_commitment) in &clean_pre_built {
            let b = u8::try_from(shard_idx).unwrap_or(u8::MAX);
            if valid_reconciled.as_ref().is_some_and(|r| {
                r.covers_byte_shard(
                    b,
                    live_gen,
                    built_commitment,
                    staging_id,
                    store_token.as_ref(),
                )
            }) {
                continue;
            }
            let mut fallback_hasher = Sha256::new();
            let mut lo_bytes = [0u8; 32];
            lo_bytes[0] = b;
            let mut hi_bytes = [0xffu8; 32];
            hi_bytes[0] = b;
            for res in self
                .staging
                .iter_accounts_range(H256::from(lo_bytes), H256::from(hi_bytes))
            {
                let (acct_hash, account) = res?;
                if account.code_hash != *EMPTY_KECCAK_HASH {
                    update_shard_code_commitment(
                        &mut fallback_hasher,
                        acct_hash,
                        account.code_hash,
                    );
                    if !verified_codes.contains(&account.code_hash) {
                        if !self
                            .store
                            .verify_account_code_integrity(account.code_hash)
                            .map_err(|err| {
                                SyncError::FileSystem(format!(
                                    "bytecode integrity read failed for {:x} (account {:x}): {err}",
                                    account.code_hash, acct_hash
                                ))
                            })?
                        {
                            return Err(SyncError::Store(StoreError::Custom(format!(
                                "missing or corrupt bytecode {:x} for account {:x} before pivot activation",
                                account.code_hash, acct_hash
                            ))));
                        }
                        verified_codes.insert(account.code_hash);
                    }
                }
            }
            let fallback_digest: [u8; 32] = fallback_hasher.finalize().into();
            if fallback_digest != built_commitment {
                return Err(SyncError::FileSystem(format!(
                    "pre-built byte-shard {b:#04x} account/code commitment mismatch between background build and final verification (possible silent staging corruption)"
                )));
            }
        }

        // LPT (Longest-Processing-Time-First) scheduling: dispatch byte-shards descending by
        // exact active per-byte-shard sparse-index byte weight (excluding retired committed runs)
        // so any mega-contract byte-shard launches FIRST at T=0 across all burst workers instead
        // of waiting behind smaller siblings in ascending `0..255` order.
        let byte_shard_weights = self.staging.active_byte_shard_weight_bytes();
        remaining_shards.sort_unstable_by(|&a, &b| {
            let weight_a = byte_shard_weights.get(a).copied().unwrap_or(0);
            let weight_b = byte_shard_weights.get(b).copied().unwrap_or(0);
            weight_b.cmp(&weight_a).then_with(|| a.cmp(&b))
        });

        // Step 5: Re-probe live FD headroom after compaction (fail-closed on Linux probe failure
        // or insufficient 1-worker headroom, P2-2) and clamp burst concurrency safely against
        // actual combined account + storage runs per shard.
        let burst_t0 = Instant::now();
        let burst_shards = remaining_shards.len();
        let burst_workers = if remaining_shards.is_empty() {
            0
        } else {
            let (post_soft, post_open) = probe_fd_limits_atomic();
            let mut max_open_runs = 0usize;
            for &b in remaining_by_top.iter().flatten() {
                let (accounts, storage) = self.staging.overlapping_run_counts(b)?;
                max_open_runs = max_open_runs.max(accounts.saturating_add(storage));
            }
            let fds_per_worker = u64::try_from(max_open_runs.max(1).saturating_add(2))
                .unwrap_or(64)
                .max(1);
            let fd_capped_workers = match (post_soft, post_open) {
                (Some(soft), Some(open)) => {
                    const BURST_FD_RESERVE: u64 = 4_096 + 256;
                    const MIN_SINGLE_WORKER_SLACK: u64 = 64;
                    let post_avail = soft.saturating_sub(open);
                    if post_avail < fds_per_worker.saturating_add(MIN_SINGLE_WORKER_SLACK) {
                        return Err(SyncError::Store(StoreError::Custom(format!(
                            "insufficient post-compaction file descriptor headroom for ethrexdb v6 burst \
                             (soft_limit={soft}, open_fds={open}, fds_per_worker={fds_per_worker})"
                        ))));
                    }
                    if ingest_run_limit < MAX_INGEST_RUNS_PER_SHARD {
                        1
                    } else {
                        let reader_budget = post_avail.saturating_sub(BURST_FD_RESERVE);
                        let calc =
                            usize::try_from(reader_budget.checked_div(fds_per_worker).unwrap_or(0))
                                .unwrap_or(session.max_workers());
                        calc.clamp(1, session.max_workers())
                    }
                }
                _ => {
                    if FD_PROBE_SUPPORTED {
                        return Err(SyncError::Store(StoreError::Custom(format!(
                            "failed to re-probe Linux file descriptor headroom before ethrexdb v6 burst \
                             (soft_limit={post_soft:?}, open_fds={post_open:?})"
                        ))));
                    }
                    if ingest_run_limit < MAX_INGEST_RUNS_PER_SHARD {
                        1
                    } else {
                        session.max_workers()
                    }
                }
            };
            fd_capped_workers.min(remaining_shards.len()).max(1)
        };
        let scrub_ms = if burst_workers > 0 {
            let next_idx = AtomicUsize::new(0);
            let abort_flag = AtomicBool::new(false);
            let first_err: Mutex<Option<SyncError>> = Mutex::new(None);
            // P1-3: Preserve authoritative non-recoverable `SnapFlatStaging` failures during the
            // final burst instead of downgrading them to recoverable `SyncError::Store`.
            let burst_staging_err: Arc<Mutex<Option<SyncError>>> = Arc::new(Mutex::new(None));
            // Phase 6.5: Run the mandatory uncached on-disk `CodeSlab::scrub_all()` concurrently
            // with the final shard burst (zero writes happen to `CodeSlab` during burst, and
            // `CodeSlab::get` only takes read locks), hiding the ~50s sequential scrub behind
            // `burst_ms` while still completing fail-closed BEFORE `finish_inline_merkle_v2_sharded_bulk_session`.
            let scrub_err: Mutex<Option<SyncError>> = Mutex::new(None);
            let scrub_ms_atomic = AtomicU64::new(0);
            let ranges = shard_ranges_256();
            let session_ref: &dyn ShardedBulkLoadSession = &*session;
            let staging_ref: &SnapFlatStaging = &self.staging;
            let store_ref: &Store = &self.store;
            let remaining_ref: &[usize] = &remaining_shards;
            let verified_ref: &Arc<VerifiedCodeSet> = &verified_codes;
            let burst_staging_err_ref: &Arc<Mutex<Option<SyncError>>> = &burst_staging_err;
            let scrub_err_ref: &Mutex<Option<SyncError>> = &scrub_err;
            let scrub_ms_ref: &AtomicU64 = &scrub_ms_atomic;

            std::thread::scope(|scope| {
                let abort_flag_scrub = &abort_flag;
                let run_scrub = move || {
                    let (scrubbed, elapsed_ms) = CodeScrub::finish(early_scrub, store_ref);
                    if let Err(err) = scrubbed {
                        abort_flag_scrub.store(true, Ordering::Release);
                        if let Ok(mut slot) = scrub_err_ref.lock()
                            && slot.is_none()
                        {
                            *slot = Some(scrub_error(err));
                        }
                    }
                    scrub_ms_ref.store(elapsed_ms, Ordering::Release);
                };
                let scrub_handle = std::thread::Builder::new()
                    .name("v6-codeslab-scrub".to_string())
                    .spawn_scoped(scope, run_scrub)
                    .ok();

                let mut burst_handles = Vec::with_capacity(burst_workers);
                for worker_idx in 0..burst_workers {
                    let next_idx = &next_idx;
                    let abort_flag = &abort_flag;
                    let first_err = &first_err;
                    let run_worker = move || {
                        let mut source = SnapStagingShardedSource {
                            staging: staging_ref,
                            target_store: store_ref,
                            verified_codes: Arc::clone(verified_ref),
                            verify_codes: true,
                            shard_ranges: ranges,
                            staging_err_sink: Some(Arc::clone(burst_staging_err_ref)),
                            digests: None,
                            hard_cancel: None,
                        };
                        loop {
                            if abort_flag.load(Ordering::Acquire) {
                                break;
                            }
                            let pos = next_idx.fetch_add(1, Ordering::AcqRel);
                            let Some(&shard_idx) = remaining_ref.get(pos) else {
                                break;
                            };
                            let build_t0 = Instant::now();
                            let digests = Arc::new(Mutex::new(AccountDigests::default()));
                            source.digests = Some(Arc::clone(&digests));
                            let mutation_gen = u8::try_from(shard_idx)
                                .map_or(0, |b| staging_ref.byte_shard_gen(b));
                            let build_res = session_ref.build_and_verify_shard(shard_idx, &source);
                            if let Ok(byte_shard) = u8::try_from(shard_idx) {
                                log_slow_shard_build(staging_ref, byte_shard, build_t0, "final");
                            }
                            if let Err(err) = build_res {
                                abort_flag.store(true, Ordering::Release);
                                if let Ok(mut slot) = first_err.lock()
                                    && slot.is_none()
                                {
                                    *slot = Some(SyncError::Store(err));
                                }
                                break;
                            }
                            let from = digests.lock().map(|d| d.clone().finish(mutation_gen));
                            if let (Ok(from), Ok(byte_shard)) = (from, u8::try_from(shard_idx))
                                && let Err(err) =
                                    staging_ref.after_build(session_ref, byte_shard, &from)
                            {
                                abort_flag.store(true, Ordering::Release);
                                if let Ok(mut slot) = burst_staging_err_ref.lock() {
                                    slot.get_or_insert(err);
                                }
                                break;
                            }
                        }
                    };
                    match std::thread::Builder::new()
                        .name(format!("v6-shard-burst-{worker_idx}"))
                        .spawn_scoped(scope, run_worker)
                    {
                        Ok(h) => burst_handles.push(h),
                        Err(_) => run_worker(),
                    }
                }
                if scrub_handle.is_none() {
                    run_scrub();
                }
                for h in burst_handles {
                    if h.join().is_err() {
                        abort_flag.store(true, Ordering::Release);
                        if let Ok(mut slot) = first_err.lock()
                            && slot.is_none()
                        {
                            *slot = Some(SyncError::FlatStatePoisoned);
                        }
                    }
                }
                if let Some(h) = scrub_handle
                    && h.join().is_err()
                {
                    abort_flag.store(true, Ordering::Release);
                    if let Ok(mut slot) = scrub_err_ref.lock()
                        && slot.is_none()
                    {
                        *slot = Some(SyncError::FlatStatePoisoned);
                    }
                }
            });
            let scrub_elapsed = scrub_ms_atomic.load(Ordering::Acquire);
            // P1-3 + P1-1: Inspect authoritative non-recoverable staging and CodeSlab scrub
            // errors FIRST so they are never masked by a disposable `SyncError::Store` wrapper.
            let staging_err = burst_staging_err
                .lock()
                .map_err(|_| SyncError::FlatStatePoisoned)?
                .take();
            let scrub_err = scrub_err
                .into_inner()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            match (staging_err, scrub_err) {
                (Some(staging), Some(scrub)) => {
                    tracing::error!(%staging, %scrub, "The bytecodes are bad, and the build failed as well");
                    return Err(SyncError::more_severe(staging, scrub));
                }
                (Some(err), None) | (None, Some(err)) => return Err(err),
                (None, None) => {}
            }
            if let Some(err) = first_err
                .into_inner()
                .map_err(|_| SyncError::FlatStatePoisoned)?
            {
                return Err(err);
            }
            scrub_elapsed
        } else {
            // All 256 shards were pre-built cleanly: still run mandatory uncached on-disk
            // `CodeSlab::scrub_all()` right before stitching/publication.
            let (scrubbed, elapsed_ms) = CodeScrub::finish(early_scrub, &self.store);
            scrubbed.map_err(scrub_error)?;
            elapsed_ms
        };
        let burst_ms = u64::try_from(burst_t0.elapsed().as_millis()).unwrap_or(u64::MAX);

        // Step 6: Stitch 256 shards (~5–20 ms), verify exact state root fail-closed, fsync, open
        // in runtime I/O mode, and attach `.lidx` (each shard was verified hot on disk immediately
        // after construction; finalization verifies stitched fanout commitments without re-reading
        // every leaf page).
        let finalize_t0 = Instant::now();
        self.staging.close_released_storage()?;
        let staged = match self.store.finish_inline_merkle_v2_sharded_bulk_session(
            session,
            pivot_number,
            pivot_hash,
            Some(pivot_state_root),
        ) {
            Ok(handle) => handle,
            Err(StoreError::StateRootMismatch(roots)) => {
                return Err(SyncError::StateRootMismatch(roots.0, roots.1));
            }
            Err(err) => return Err(SyncError::Store(err)),
        };
        let computed = staged.computed_root();
        if computed != pivot_state_root {
            return Err(SyncError::StateRootMismatch(pivot_state_root, computed));
        }
        let finalize_ms = u64::try_from(finalize_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let total_ms = u64::try_from(total_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let pre_built_shards = clean_pre_built.len();
        info!(
            block = pivot_number,
            root = %computed,
            pre_built_shards,
            dirty_rebuilt_shards = dirty_rebuilt_count,
            failed_attempts,
            abandoned_builds,
            burst_shards,
            burst_workers,
            reset_session,
            drain_ms,
            compact_ms,
            burst_ms,
            scrub_ms,
            finalize_ms,
            total_ms,
            "Finished streaming EthrexDB v6 sharded bulk-load session"
        );
        let _ = self._cycle_guard.take();
        Ok((
            staged,
            (
                pre_built_shards,
                dirty_rebuilt_count,
                burst_shards,
                burst_workers,
                reset_session,
            ),
        ))
    }
}

/// Per-nibble action for single-scan branch inspection during flat healing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchChildAction {
    /// Target branch slot is empty: delete any local keys under this nibble.
    DeleteEmpty,
    /// Target branch slot is a 32-byte hash: compute exact local subtrie hash.
    HashChild,
    /// Target branch slot is an inline node (applied recursively): skip scanning.
    SkipInline,
}

#[inline]
#[allow(clippy::indexing_slicing)] // hot nibble accessor: callers guarantee pos < 64 so pos / 2 < 32
fn nibble_at(key: H256, pos: usize) -> u8 {
    let byte = key.0[pos / 2];
    if pos.is_multiple_of(2) {
        byte >> 4
    } else {
        byte & 0x0f
    }
}

#[inline]
fn key_prefix_index(key: H256, depth: usize) -> usize {
    let mut idx = 0usize;
    for pos in 0..depth {
        idx = (idx << 4) | usize::from(nibble_at(key, pos));
    }
    idx
}

#[inline]
fn nibbles_prefix_index(path: &Nibbles) -> usize {
    let mut idx = 0usize;
    for &n in path.as_ref() {
        idx = (idx << 4) | usize::from(n & 0x0f);
    }
    idx
}

fn leaf_idx_to_nibbles(leaf_idx: usize, depth: usize) -> Nibbles {
    let mut nibs = Vec::with_capacity(depth);
    for shift in (0..depth).rev() {
        let nibble = u8::try_from((leaf_idx >> shift.saturating_mul(4)) & 0x0f).unwrap_or(0);
        nibs.push(nibble);
    }
    Nibbles::from_hex(nibs)
}

#[inline]
fn inc_h256_opt(h: H256) -> Option<H256> {
    let v = U256::from_big_endian(&h.0);
    v.checked_add(U256::one())
        .map(|next| H256::from_uint(&next))
}

#[inline]
fn inc_storage_key_opt(a: H256, s: H256) -> Option<(H256, H256)> {
    if let Some(next_s) = inc_h256_opt(s) {
        Some((a, next_s))
    } else {
        inc_h256_opt(a).map(|next_a| (next_a, H256::zero()))
    }
}

/// Exact MPT subtrie homomorphism used by both [`FlatAccountHashIndex`] and
/// [`FlatStorageHashIndex`] for exact bottom-up O(dirty) incremental recomputation.
#[derive(Debug, Clone, Default)]
enum SubtrieSummary {
    #[default]
    Empty,
    Single {
        rel_path: Nibbles,
        value: Vec<u8>,
    },
    Branch {
        ext_prefix: Nibbles,
        child_hash: NodeHash,
    },
}

impl SubtrieSummary {
    fn from_node(node: Node, buf: &mut Vec<u8>) -> Self {
        match node {
            Node::Leaf(leaf) => Self::Single {
                rel_path: leaf.partial,
                value: leaf.value,
            },
            Node::Extension(ext) => Self::Branch {
                ext_prefix: ext.prefix,
                child_hash: *ext.child.compute_hash_no_alloc(buf, &NativeCrypto),
            },
            Node::Branch(branch) => Self::Branch {
                ext_prefix: Nibbles::default(),
                child_hash: branch.compute_hash_no_alloc(buf, &NativeCrypto),
            },
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn to_node_hash(&self, buf: &mut Vec<u8>) -> Option<NodeHash> {
        match self {
            Self::Empty => None,
            Self::Single { rel_path, value } => Some(
                LeafNode {
                    partial: rel_path.clone(),
                    value: value.clone(),
                }
                .compute_hash_no_alloc(buf, &NativeCrypto),
            ),
            Self::Branch {
                ext_prefix,
                child_hash,
            } => {
                if ext_prefix.is_empty() {
                    Some(*child_hash)
                } else {
                    Some(
                        ExtensionNode {
                            prefix: ext_prefix.clone(),
                            child: (*child_hash).into(),
                        }
                        .compute_hash_no_alloc(buf, &NativeCrypto),
                    )
                }
            }
        }
    }
}

fn combine_children(children: &[SubtrieSummary; 16], buf: &mut Vec<u8>) -> SubtrieSummary {
    let mut non_empty_count = 0usize;
    let mut single_idx = 0usize;
    for (i, c) in children.iter().enumerate() {
        if !c.is_empty() {
            non_empty_count = non_empty_count.saturating_add(1);
            single_idx = i;
        }
    }
    match non_empty_count {
        0 => SubtrieSummary::Empty,
        1 => match children.get(single_idx) {
            None | Some(SubtrieSummary::Empty) => SubtrieSummary::Empty,
            Some(SubtrieSummary::Single { rel_path, value }) => {
                let mut p = rel_path.clone();
                if let Ok(nibble) = u8::try_from(single_idx) {
                    p.prepend(nibble);
                }
                SubtrieSummary::Single {
                    rel_path: p,
                    value: value.clone(),
                }
            }
            Some(SubtrieSummary::Branch {
                ext_prefix,
                child_hash,
            }) => {
                let mut p = ext_prefix.clone();
                if let Ok(nibble) = u8::try_from(single_idx) {
                    p.prepend(nibble);
                }
                SubtrieSummary::Branch {
                    ext_prefix: p,
                    child_hash: *child_hash,
                }
            }
        },
        _ => {
            let mut branch = BranchNode {
                choices: BranchNode::EMPTY_CHOICES,
                value: vec![],
            };
            for (choice, child) in branch.choices.iter_mut().zip(children.iter()) {
                if let Some(nh) = child.to_node_hash(buf) {
                    *choice = nh.into();
                }
            }
            let h = branch.compute_hash_no_alloc(buf, &NativeCrypto);
            SubtrieSummary::Branch {
                ext_prefix: Nibbles::default(),
                child_hash: h,
            }
        }
    }
}

const MAX_FLAT_ACCOUNT_CACHE_DEPTH: usize = 5;

#[inline]
const fn flat_level_offset(depth: usize) -> usize {
    match depth {
        0 => 0,
        1 => 1,
        2 => 17,
        3 => 273,
        4 => 4_369,
        5 => 69_905,
        _ => 1_118_481,
    }
}

const KIND_EMPTY: u8 = 0;
const KIND_DIRECT_HASHED_BRANCH: u8 = 1;
const KIND_SPECIAL: u8 = 2;

/// Compact flat-array MPT hash index for account healing (`max_depth <= 5`, ~37 MiB total)
/// supporting O(1) zero-allocation lookups and exact O(dirty) incremental bottom-up refreshes.
#[derive(Debug)]
pub struct FlatAccountHashIndex {
    max_depth: usize,
    hashes: Vec<H256>,
    kinds: Vec<u8>,
    specials: HashMap<usize, SubtrieSummary>,
    dirty_bits: Vec<u64>,
    dirty_leaves: HashSet<usize>,
}

impl Default for FlatAccountHashIndex {
    fn default() -> Self {
        Self::empty(0)
    }
}

impl FlatAccountHashIndex {
    pub fn empty(max_depth: usize) -> Self {
        let depth = max_depth.min(MAX_FLAT_ACCOUNT_CACHE_DEPTH);
        let total = flat_level_offset(depth.saturating_add(1));
        Self {
            max_depth: depth,
            hashes: vec![H256::zero(); total],
            kinds: vec![KIND_EMPTY; total],
            specials: HashMap::new(),
            dirty_bits: vec![0u64; total.div_ceil(64)],
            dirty_leaves: HashSet::new(),
        }
    }

    #[inline]
    pub fn max_depth(&self) -> usize {
        self.max_depth
    }

    #[inline]
    pub fn has_dirty(&self) -> bool {
        !self.dirty_leaves.is_empty()
    }

    #[inline]
    fn slot_at(&self, depth: usize, idx_in_level: usize) -> usize {
        flat_level_offset(depth).saturating_add(idx_in_level)
    }

    #[inline]
    fn slot_for_path(&self, path: &Nibbles) -> usize {
        self.slot_at(path.len(), nibbles_prefix_index(path))
    }

    #[inline]
    #[allow(clippy::indexing_slicing)] // flat index slots are bounded by flat_level_offset(max_depth + 1)
    fn is_dirty_slot(&self, slot: usize) -> bool {
        (self.dirty_bits[slot >> 6] & (1u64 << (slot & 63))) != 0
    }

    #[inline]
    #[allow(clippy::indexing_slicing)] // flat index slots are bounded by flat_level_offset(max_depth + 1)
    fn set_dirty_slot(&mut self, slot: usize) {
        self.dirty_bits[slot >> 6] |= 1u64 << (slot & 63);
    }

    #[inline]
    #[allow(clippy::indexing_slicing)] // flat index slots are bounded by flat_level_offset(max_depth + 1)
    fn clear_dirty_slot(&mut self, slot: usize) {
        self.dirty_bits[slot >> 6] &= !(1u64 << (slot & 63));
    }

    #[allow(clippy::indexing_slicing)] // hot hash-index table update; slot bounded by flat_level_offset(max_depth + 1)
    fn set_slot_summary(
        &mut self,
        depth: usize,
        idx_in_level: usize,
        summary: SubtrieSummary,
        buf: &mut Vec<u8>,
    ) {
        let slot = self.slot_at(depth, idx_in_level);
        match summary {
            SubtrieSummary::Empty => {
                self.kinds[slot] = KIND_EMPTY;
                self.hashes[slot] = H256::zero();
                self.specials.remove(&slot);
            }
            SubtrieSummary::Branch {
                ref ext_prefix,
                child_hash: NodeHash::Hashed(h),
            } if ext_prefix.is_empty() => {
                self.kinds[slot] = KIND_DIRECT_HASHED_BRANCH;
                self.hashes[slot] = h;
                self.specials.remove(&slot);
            }
            other => {
                let finalized = other
                    .to_node_hash(buf)
                    .map_or(H256::zero(), |nh| nh.finalize(&NativeCrypto));
                self.kinds[slot] = KIND_SPECIAL;
                self.hashes[slot] = finalized;
                self.specials.insert(slot, other);
            }
        }
    }

    #[allow(clippy::indexing_slicing)] // hot hash-index table read; slot bounded by flat_level_offset(max_depth + 1)
    fn get_slot_summary(&self, depth: usize, idx_in_level: usize) -> SubtrieSummary {
        let slot = self.slot_at(depth, idx_in_level);
        match self.kinds[slot] {
            KIND_EMPTY => SubtrieSummary::Empty,
            KIND_DIRECT_HASHED_BRANCH => SubtrieSummary::Branch {
                ext_prefix: Nibbles::default(),
                child_hash: NodeHash::Hashed(self.hashes[slot]),
            },
            _ => self.specials.get(&slot).cloned().unwrap_or_default(),
        }
    }

    fn propagate_up_from(
        &mut self,
        start_depth: usize,
        mut parent_indices: Vec<usize>,
        buf: &mut Vec<u8>,
    ) {
        for d in (0..start_depth).rev() {
            parent_indices.sort_unstable();
            parent_indices.dedup();
            let mut next_parents = Vec::with_capacity(parent_indices.len());
            for p in parent_indices {
                let children: [SubtrieSummary; 16] = std::array::from_fn(|i| {
                    self.get_slot_summary(d.saturating_add(1), (p << 4) | i)
                });
                let combined = combine_children(&children, buf);
                self.set_slot_summary(d, p, combined, buf);
                self.clear_dirty_slot(self.slot_at(d, p));
                if d > 0 {
                    next_parents.push(p >> 4);
                }
            }
            parent_indices = next_parents;
        }
    }

    /// Return the exact cached root hash if the root is clean (`None` if dirty).
    pub fn root_hash(&self) -> Option<H256> {
        if self.is_dirty_slot(0) {
            return None;
        }
        if self.kinds.first().copied() == Some(KIND_EMPTY) {
            Some(*EMPTY_TRIE_HASH)
        } else {
            self.hashes.first().copied()
        }
    }

    /// If `path` is within cache depth and clean, returns `Some(is_empty)` in O(1) without disk I/O.
    pub fn is_empty_clean(&self, path: &Nibbles) -> Option<bool> {
        if path.len() <= self.max_depth {
            let slot = self.slot_for_path(path);
            if !self.is_dirty_slot(slot) {
                return Some(self.kinds.get(slot).copied() == Some(KIND_EMPTY));
            }
        }
        None
    }

    pub fn invalidate_key(&mut self, key: H256) {
        let leaf_idx = key_prefix_index(key, self.max_depth);
        self.mark_leaf_dirty(leaf_idx);
    }

    fn mark_leaf_dirty(&mut self, leaf_idx: usize) {
        if !self.dirty_leaves.insert(leaf_idx) {
            return;
        }
        let mut idx = leaf_idx;
        for d in (0..=self.max_depth).rev() {
            let slot = self.slot_at(d, idx);
            if self.is_dirty_slot(slot) {
                break;
            }
            self.set_dirty_slot(slot);
            idx >>= 4;
        }
    }

    /// Incrementally recompute ONLY dirty leaf buckets in parallel across shards (opening each
    /// touched shard's runs ONCE) and propagate exact MPT hashes bottom-up to the root in RAM.
    /// Returns the number of leaf buckets recomputed.
    pub fn refresh_dirty(&mut self, staging: &SnapFlatStaging) -> Result<usize, SyncError> {
        if self.dirty_leaves.is_empty() {
            return Ok(0);
        }
        let depth = self.max_depth;
        if depth == 0 {
            let summary = staging.compute_account_subtrie_summary_all()?;
            let mut buf = Vec::with_capacity(512);
            self.set_slot_summary(0, 0, summary, &mut buf);
            self.clear_dirty_slot(0);
            self.dirty_leaves.clear();
            return Ok(1);
        }

        let mut per_shard: [Vec<usize>; SHARD_COUNT] = Default::default();
        let shard_shift = 4usize.saturating_mul(depth.saturating_sub(1));
        let mut total_dirty = 0usize;
        for &leaf_idx in &self.dirty_leaves {
            let shard = leaf_idx >> shard_shift;
            if let Some(bucket) = per_shard.get_mut(shard) {
                bucket.push(leaf_idx);
                total_dirty = total_dirty.saturating_add(1);
            }
        }

        let mut active_shards: Vec<Vec<usize>> = per_shard
            .into_iter()
            .filter(|buckets| !buckets.is_empty())
            .collect();
        let mut shard_updates: Vec<Result<Vec<(usize, SubtrieSummary)>, SyncError>> =
            Vec::with_capacity(active_shards.len());
        while !active_shards.is_empty() {
            // Re-sample FD-aware wave width on every wave so incremental refreshes narrow
            // parallelism cleanly under tight `RLIMIT_NOFILE` without holding cached FDs across waves.
            let wave_width = staging.adaptive_account_scan_wave_width();
            let split_at = active_shards.len().min(wave_width);
            let wave: Vec<Vec<usize>> = active_shards.drain(..split_at).collect();
            let wave_res: Vec<Result<Vec<(usize, SubtrieSummary)>, SyncError>> = wave
                .into_par_iter()
                .map(|mut buckets| {
                    buckets.sort_unstable();
                    let mut cache = AccountShardReaderCache::new_transient();
                    let mut out = Vec::with_capacity(buckets.len());
                    for leaf_idx in buckets {
                        let path = leaf_idx_to_nibbles(leaf_idx, depth);
                        let summary =
                            staging.compute_account_bucket_summary_cached(&mut cache, &path)?;
                        out.push((leaf_idx, summary));
                    }
                    Ok(out)
                })
                .collect();
            shard_updates.extend(wave_res);
        }

        let mut computed: Vec<(usize, SubtrieSummary)> = Vec::with_capacity(total_dirty);
        for res in shard_updates {
            computed.extend(res?);
        }
        let mut buf = Vec::with_capacity(512);
        let mut parent_indices = Vec::with_capacity(computed.len());
        for (leaf_idx, summary) in computed {
            self.set_slot_summary(depth, leaf_idx, summary, &mut buf);
            self.clear_dirty_slot(self.slot_at(depth, leaf_idx));
            parent_indices.push(leaf_idx >> 4);
        }
        self.propagate_up_from(depth, parent_indices, &mut buf);
        self.dirty_leaves.clear();
        self.dirty_bits.fill(0);
        Ok(total_dirty)
    }

    /// Returns `true` iff the local flat account subtrie at `path` hashes to `expected_hash`.
    #[cfg(test)]
    pub fn matches_subtree(
        &self,
        staging: &SnapFlatStaging,
        path: &Nibbles,
        expected_hash: H256,
    ) -> Result<bool, SyncError> {
        let mut cache = AccountShardReaderCache::new();
        self.matches_subtree_cached(staging, &mut cache, path, expected_hash)
    }

    /// Cached-reader variant of [`Self::matches_subtree`].
    ///
    /// Clean paths at depth `<= max_depth` answer in O(1) (~5 ns, zero disk I/O).
    /// Dirty shallow paths (`len < max_depth`) return `Ok(false)` immediately so healing
    /// fetches the single authenticated node and descends instead of rescanning huge subtrees.
    pub fn matches_subtree_cached(
        &self,
        staging: &SnapFlatStaging,
        cache: &mut AccountShardReaderCache,
        path: &Nibbles,
        expected_hash: H256,
    ) -> Result<bool, SyncError> {
        if path.len() <= self.max_depth {
            let slot = self.slot_for_path(path);
            if self.is_dirty_slot(slot) {
                if path.len() < self.max_depth {
                    return Ok(false);
                }
            } else {
                if self.kinds.get(slot).copied() == Some(KIND_EMPTY) {
                    return Ok(path.is_empty() && expected_hash == *EMPTY_TRIE_HASH);
                }
                return Ok(self.hashes.get(slot).copied() == Some(expected_hash));
            }
        }
        Ok(staging.compute_account_subtrie_hash_cached(cache, path)? == Some(expected_hash))
    }
}

/// Total prefix-tree slots at depths `0..=max_depth` (`sum_{d=0..=max_depth} 16^d`),
/// capped at `STORAGE_HASH_CACHE_DEPTH` (`4` -> `69,905` slots = `8,744 B` bitset).
#[inline]
fn storage_prefix_total_slots(max_depth: usize) -> usize {
    let d = max_depth.min(STORAGE_HASH_CACHE_DEPTH);
    let mut total = 0usize;
    let mut level = 1usize;
    for _ in 0..=d {
        total = total.saturating_add(level);
        level = level.saturating_mul(16);
    }
    total
}

#[inline]
fn storage_prefix_bitset_words(max_depth: usize) -> usize {
    storage_prefix_total_slots(max_depth).div_ceil(64)
}

#[inline]
fn storage_leaf_bitset_words(max_depth: usize) -> usize {
    let d = max_depth.min(STORAGE_HASH_CACHE_DEPTH);
    (1usize << d.saturating_mul(4)).div_ceil(64)
}

/// Exact worst-case dirty bitset memory (bytes) for `FlatStorageHashIndex` at `max_depth`
/// (`<= 16,936 B` at `depth = 4`, fixed for the entire lifetime regardless of invalidation count).
#[inline]
fn storage_max_dirty_bitset_bytes(max_depth: usize) -> usize {
    storage_prefix_bitset_words(max_depth)
        .saturating_add(storage_leaf_bitset_words(max_depth))
        .saturating_mul(std::mem::size_of::<u64>())
}

#[inline]
fn storage_prefix_bit_index(path: &Nibbles, max_depth: usize) -> Option<usize> {
    let len = path.len();
    if len > max_depth.min(STORAGE_HASH_CACHE_DEPTH) {
        return None;
    }
    let mut base = 0usize;
    let mut level = 1usize;
    for _ in 0..len {
        base = base.saturating_add(level);
        level = level.saturating_mul(16);
    }
    let mut idx = 0usize;
    for &nib in path.as_ref() {
        idx = (idx << 4) | usize::from(nib & 0x0f);
    }
    Some(base.saturating_add(idx))
}

#[inline]
fn storage_leaf_bit_index(path: &Nibbles, max_depth: usize) -> Option<usize> {
    let d = max_depth.min(STORAGE_HASH_CACHE_DEPTH);
    if path.len() != d {
        return None;
    }
    let mut idx = 0usize;
    for &nib in path.as_ref() {
        idx = (idx << 4) | usize::from(nib & 0x0f);
    }
    Some(idx)
}

#[inline]
fn bitset_contains(words: &[u64], bit: usize) -> bool {
    words
        .get(bit >> 6)
        .is_some_and(|&w| (w & (1u64 << (bit & 63))) != 0)
}

#[inline]
fn bitset_insert(words: &mut Vec<u64>, total_words: usize, bit: usize) {
    if words.is_empty() {
        // Exact-size allocation (never over-allocates 4 words for shallow depths 0..=1).
        *words = vec![0u64; total_words];
    }
    if let Some(w) = words.get_mut(bit >> 6) {
        *w |= 1u64 << (bit & 63);
    }
}

#[inline]
fn bitset_remove(words: &mut [u64], bit: usize) {
    if let Some(w) = words.get_mut(bit >> 6) {
        *w &= !(1u64 << (bit & 63));
    }
}

/// Sparse cached upper-depth MPT hash index for a single contract's flat storage healing,
/// supporting O(1) clean lookups and exact O(dirty) incremental bottom-up refreshes.
///
/// Dirty tracking uses lazily allocated fixed-size bitsets (`<= 16.5 KiB` worst-case at depth 4)
/// so post-admission invalidations during healing have strictly bounded, near-zero heap growth.
#[derive(Debug, Default)]
pub struct FlatStorageHashIndex {
    max_depth: usize,
    nodes: HashMap<Nibbles, (H256, SubtrieSummary)>,
    dirty_leaf_bits: Vec<u64>,
    dirty_prefix_bits: Vec<u64>,
}

impl FlatStorageHashIndex {
    pub fn empty(max_depth: usize) -> Self {
        Self {
            max_depth: max_depth.min(STORAGE_HASH_CACHE_DEPTH),
            nodes: HashMap::new(),
            dirty_leaf_bits: Vec::new(),
            dirty_prefix_bits: Vec::new(),
        }
    }

    /// Exact O(1) lifetime upper-bound heap-memory estimate (bytes) covering hash-table buckets,
    /// per-node `Nibbles`/`SubtrieSummary` heap payloads, AND the fixed worst-case dirty bitsets
    /// (`<= 16.5 KiB` at depth 4). Because dirty tracking is fixed-size bitsets, post-admission
    /// `invalidate_key`/`invalidate_prefix` calls can NEVER exceed this admitted byte bound!
    pub fn approx_memory_bytes(&self) -> usize {
        let map_table = self.nodes.capacity().saturating_mul(
            std::mem::size_of::<(Nibbles, (H256, SubtrieSummary))>().saturating_add(16),
        );
        let entry_heap = self.nodes.len().saturating_mul(160);
        std::mem::size_of::<Self>()
            .saturating_add(map_table)
            .saturating_add(storage_max_dirty_bitset_bytes(self.max_depth))
            .saturating_add(entry_heap)
    }

    #[inline]
    fn is_prefix_dirty(&self, path: &Nibbles) -> bool {
        storage_prefix_bit_index(path, self.max_depth)
            .is_some_and(|bit| bitset_contains(&self.dirty_prefix_bits, bit))
    }

    #[inline]
    fn mark_prefix_dirty(&mut self, path: &Nibbles) {
        if let Some(bit) = storage_prefix_bit_index(path, self.max_depth) {
            bitset_insert(
                &mut self.dirty_prefix_bits,
                storage_prefix_bitset_words(self.max_depth),
                bit,
            );
        }
    }

    #[inline]
    fn clear_prefix_dirty(&mut self, path: &Nibbles) {
        if let Some(bit) = storage_prefix_bit_index(path, self.max_depth) {
            bitset_remove(&mut self.dirty_prefix_bits, bit);
        }
    }

    #[inline]
    fn mark_leaf_dirty(&mut self, path: &Nibbles) {
        if let Some(bit) = storage_leaf_bit_index(path, self.max_depth) {
            bitset_insert(
                &mut self.dirty_leaf_bits,
                storage_leaf_bitset_words(self.max_depth),
                bit,
            );
        }
    }

    #[inline]
    pub fn max_depth(&self) -> usize {
        self.max_depth
    }

    fn set_node(&mut self, path: Nibbles, summary: SubtrieSummary, buf: &mut Vec<u8>) {
        if summary.is_empty() {
            self.nodes.remove(&path);
        } else {
            let h = summary
                .to_node_hash(buf)
                .map_or(H256::zero(), |nh| nh.finalize(&NativeCrypto));
            self.nodes.insert(path, (h, summary));
        }
    }

    fn propagate_up(&mut self, mut active_parents: HashSet<Nibbles>, buf: &mut Vec<u8>) {
        for d in (0..self.max_depth).rev() {
            let mut next_parents = HashSet::new();
            for p in active_parents {
                if p.len() != d {
                    continue;
                }
                let children: [SubtrieSummary; 16] = std::array::from_fn(|i| {
                    let nibble = u8::try_from(i).unwrap_or(0);
                    let child_path = p.append_new(nibble);
                    self.nodes
                        .get(&child_path)
                        .map_or_else(SubtrieSummary::default, |(_, s)| s.clone())
                });
                let combined = combine_children(&children, buf);
                if d > 0 {
                    next_parents.insert(p.slice(0, d.saturating_sub(1)));
                }
                self.clear_prefix_dirty(&p);
                self.set_node(p, combined, buf);
            }
            active_parents = next_parents;
        }
    }

    pub fn root_hash(&self) -> Option<H256> {
        let root = Nibbles::default();
        if self.is_prefix_dirty(&root) {
            return None;
        }
        Some(self.nodes.get(&root).map_or(*EMPTY_TRIE_HASH, |(h, _)| *h))
    }

    pub fn is_empty_clean(&self, path: &Nibbles) -> Option<bool> {
        if path.len() <= self.max_depth && !self.is_prefix_dirty(path) {
            return Some(!self.nodes.contains_key(path));
        }
        None
    }

    pub fn invalidate_prefix(&mut self, path: &Nibbles) {
        let cap = path.len().min(self.max_depth);
        for d in 0..=cap {
            self.mark_prefix_dirty(&path.slice(0, d));
        }
        if path.len() >= self.max_depth {
            self.mark_leaf_dirty(&path.slice(0, self.max_depth));
        } else {
            // Mark any existing cached leaf buckets under `path` as dirty.
            let prefix_len = path.len();
            let matching_leaves: Vec<Nibbles> = self
                .nodes
                .keys()
                .filter(|k| k.len() == self.max_depth && k.count_prefix(path) == prefix_len)
                .cloned()
                .collect();
            for leaf in matching_leaves {
                for d in prefix_len..=self.max_depth {
                    self.mark_prefix_dirty(&leaf.slice(0, d));
                }
                self.mark_leaf_dirty(&leaf);
            }
        }
    }

    pub fn invalidate_key(&mut self, slot_hash: H256) {
        let nib = Nibbles::from_bytes(&slot_hash.0);
        self.invalidate_prefix(&nib);
    }

    /// Incrementally recompute ONLY dirty leaf buckets for `account_hash` and propagate
    /// bottom-up in RAM. Returns the number of leaf buckets recomputed.
    #[cfg(test)]
    pub fn refresh_dirty(
        &mut self,
        staging: &SnapFlatStaging,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
    ) -> Result<usize, SyncError> {
        let any_dirty_leaf = self.dirty_leaf_bits.iter().any(|&w| w != 0);
        let any_dirty_prefix = self.dirty_prefix_bits.iter().any(|&w| w != 0);
        if !any_dirty_leaf && !any_dirty_prefix {
            return Ok(0);
        }
        let depth = self.max_depth;
        let mut buf = Vec::with_capacity(512);
        if depth == 0 {
            let summary = staging.compute_storage_bucket_summary_cached(
                cache,
                account_hash,
                &Nibbles::default(),
            )?;
            self.set_node(Nibbles::default(), summary, &mut buf);
            self.dirty_leaf_bits.fill(0);
            self.dirty_prefix_bits.fill(0);
            return Ok(1);
        }

        let mut leaves: Vec<Nibbles> = Vec::new();
        for (word_idx, &word) in self.dirty_leaf_bits.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let tz = usize::try_from(bits.trailing_zeros()).unwrap_or(0);
                let leaf_idx = word_idx.saturating_mul(64).saturating_add(tz);
                leaves.push(leaf_idx_to_nibbles(leaf_idx, depth));
                bits &= bits.wrapping_sub(1);
            }
        }
        let recomputed = leaves.len();
        let mut computed = Vec::with_capacity(recomputed);
        for leaf in leaves {
            let summary =
                staging.compute_storage_bucket_summary_cached(cache, account_hash, &leaf)?;
            computed.push((leaf, summary));
        }
        let mut active_parents = HashSet::with_capacity(recomputed);
        for (leaf, summary) in computed {
            self.clear_prefix_dirty(&leaf);
            active_parents.insert(leaf.slice(0, depth - 1));
            self.set_node(leaf, summary, &mut buf);
        }
        self.propagate_up(active_parents, &mut buf);
        self.dirty_leaf_bits.fill(0);
        self.dirty_prefix_bits.fill(0);
        Ok(recomputed)
    }

    #[allow(dead_code)]
    pub fn matches_subtree(
        &self,
        staging: &SnapFlatStaging,
        account_hash: H256,
        storage_path: &Nibbles,
        expected_hash: H256,
    ) -> Result<bool, SyncError> {
        let mut cache = StorageShardReaderCache::new();
        self.matches_subtree_cached(
            staging,
            &mut cache,
            account_hash,
            storage_path,
            expected_hash,
        )
    }

    pub fn matches_subtree_cached(
        &self,
        staging: &SnapFlatStaging,
        cache: &mut StorageShardReaderCache,
        account_hash: H256,
        storage_path: &Nibbles,
        expected_hash: H256,
    ) -> Result<bool, SyncError> {
        if storage_path.len() <= self.max_depth {
            if self.is_prefix_dirty(storage_path) {
                if storage_path.len() < self.max_depth {
                    return Ok(false);
                }
            } else {
                if let Some((h, _)) = self.nodes.get(storage_path) {
                    return Ok(*h == expected_hash);
                }
                return Ok(storage_path.is_empty() && expected_hash == *EMPTY_TRIE_HASH);
            }
        }
        Ok(
            staging.compute_storage_subtrie_hash_cached(cache, account_hash, storage_path)?
                == Some(expected_hash),
        )
    }
}

// =============================================================================
// PER-BATCH REUSABLE SHARD READER CACHES (ZERO PER-CALL File::open STORMS)
// =============================================================================

struct CachedAccountRun {
    seq: u64,
    min_key: H256,
    max_key: H256,
    sparse_index: Arc<[(H256, u64)]>,
    reader: BufReader<File>,
    pos: u64,
    data_end: u64,
    peeked: Option<(H256, Option<AccountState>)>,
    /// Invariant: `self.peeked` is the exact first record in this run with `key >= valid_from_key`.
    valid_from_key: Option<H256>,
}

impl CachedAccountRun {
    fn open(meta: &AccountRunMeta) -> Result<Self, SyncError> {
        let file =
            File::open(&meta.path).map_err(|e| io_err(format!("open cached account run: {e}")))?;
        let data_end = file
            .metadata()
            .map_err(|e| io_err(format!("stat cached account run: {e}")))?
            .len()
            .saturating_sub(SEG_FOOTER_LEN);
        Ok(Self {
            seq: meta.seq,
            min_key: meta.min_key,
            max_key: meta.max_key,
            sparse_index: Arc::clone(&meta.sparse_index),
            reader: BufReader::with_capacity(RANGE_READ_BUF_CAPACITY, file),
            pos: 0,
            data_end,
            peeked: None,
            valid_from_key: None,
        })
    }

    fn seek_to_offset(&mut self, offset: u64) -> Result<(), SyncError> {
        self.valid_from_key = None;
        self.peeked = None;
        self.reader
            .seek(SeekFrom::Start(offset))
            .map_err(|e| io_err(format!("seek cached account run: {e}")))?;
        self.pos = offset;
        self.peeked = read_account_record(&mut self.reader, &mut self.pos, self.data_end)?;
        Ok(())
    }

    fn position_for_range(&mut self, lo: H256, hi: H256) -> Result<bool, SyncError> {
        if lo > self.max_key || hi < self.min_key {
            return Ok(false);
        }
        let can_reuse = self.valid_from_key.is_some_and(|v| lo >= v);
        if can_reuse {
            match self.peeked {
                None => return Ok(false),
                Some((k, _)) if k > hi => return Ok(false),
                Some((k, _)) if k >= lo => return Ok(true),
                Some(_) => {
                    self.valid_from_key = None;
                    let sparse_off = seek_offset_for_account(&self.sparse_index, lo);
                    if sparse_off > self.pos {
                        self.seek_to_offset(sparse_off)?;
                    }
                    while let Some((k, _)) = self.peeked {
                        if k < lo {
                            self.peeked = read_account_record(
                                &mut self.reader,
                                &mut self.pos,
                                self.data_end,
                            )?;
                        } else {
                            break;
                        }
                    }
                    self.valid_from_key = Some(lo);
                    return Ok(self.peeked.is_some_and(|(k, _)| k <= hi));
                }
            }
        }
        let sparse_off = seek_offset_for_account(&self.sparse_index, lo);
        self.seek_to_offset(sparse_off)?;
        while let Some((k, _)) = self.peeked {
            if k < lo {
                self.peeked = read_account_record(&mut self.reader, &mut self.pos, self.data_end)?;
            } else {
                break;
            }
        }
        self.valid_from_key = Some(lo);
        Ok(self.peeked.is_some_and(|(k, _)| k <= hi))
    }

    fn advance(&mut self) -> Result<Option<(H256, Option<AccountState>)>, SyncError> {
        self.valid_from_key = None;
        let out = self.peeked.take();
        if let Some((k, _)) = out {
            self.peeked = read_account_record(&mut self.reader, &mut self.pos, self.data_end)?;
            self.valid_from_key = inc_h256_opt(k);
        }
        Ok(out)
    }
}

/// Reusable single-shard open file cache for account healing and incremental index refreshes.
/// Holds at most one shard's run files open at a time (strictly bounded FDs).
pub struct AccountShardReaderCache {
    active: Option<(usize, u64, Vec<CachedAccountRun>, Option<OpenFdLease>)>,
    lease_kind: ReaderLeaseKind,
}

impl Default for AccountShardReaderCache {
    fn default() -> Self {
        Self::new()
    }
}

type PreparedAccountShard<'a> = (
    &'a mut [CachedAccountRun],
    Vec<(H256, Option<AccountState>)>,
);

impl AccountShardReaderCache {
    pub fn new() -> Self {
        Self {
            active: None,
            lease_kind: ReaderLeaseKind::Cached,
        }
    }

    /// Create a transient cache whose open reader FDs are classified as `ReaderLeaseKind::Streaming`
    /// (waitable by `reserve_fds`). ONLY for read-only, self-contained finite scans (such as
    /// `FlatAccountHashIndex::refresh_dirty`) that never invoke callbacks, never flush, and never
    /// acquire an `io_lock` while holding an open reader lease.
    pub(crate) fn new_transient() -> Self {
        Self {
            active: None,
            lease_kind: ReaderLeaseKind::Streaming,
        }
    }

    /// Release all cached open account segment descriptors and their associated [`OpenFdLease`].
    pub fn clear(&mut self) {
        self.active = None;
    }

    fn prepare_shard(
        &mut self,
        staging: &SnapFlatStaging,
        shard: usize,
        lo: H256,
        hi: H256,
    ) -> Result<PreparedAccountShard<'_>, SyncError> {
        let mut compacted = false;
        loop {
            let needed = {
                let guard = staging
                    .account_shard(shard)?
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                let cache_hit = self
                    .active
                    .as_ref()
                    .is_some_and(|(s, ep, _, _)| *s == shard && *ep == guard.runs_epoch);
                if cache_hit {
                    let overlay_slice: Vec<(H256, Option<AccountState>)> = guard
                        .overlay
                        .range(lo..=hi)
                        .map(|(k, v)| (*k, *v))
                        .collect();
                    drop(guard);
                    let (_, _, runs, _) =
                        self.active.as_mut().ok_or(SyncError::FlatStatePoisoned)?;
                    return Ok((runs.as_mut_slice(), overlay_slice));
                }
                guard.runs.len()
            };
            // Drop any previously cached reader FDs BEFORE reserving new FDs or compacting.
            self.active = None;
            let fd_guard = if needed > 0 {
                let reserve_outcome = if self.lease_kind == ReaderLeaseKind::Cached {
                    staging.try_reserve_cached_reader_fds(false, shard, needed)?
                } else {
                    staging.try_reserve_fds(false, shard, needed, needed)?
                };
                match reserve_outcome {
                    FdReserveOutcome::Granted(guard) => Some(guard),
                    FdReserveOutcome::InsufficientHeadroom {
                        compact_target,
                        err,
                        ..
                    } => {
                        if !compacted
                            && needed > 1
                            && let Some(cap) = compact_target
                        {
                            compacted = true;
                            let target_cap = cap.clamp(1, needed.saturating_sub(1));
                            let _io_guard = staging
                                .account_io_lock(shard)?
                                .lock()
                                .map_err(|_| SyncError::FlatStatePoisoned)?;
                            staging
                                .compact_account_shard_to_limit_locked(shard, false, target_cap)?;
                            staging.flush_excess_unsynced_account_fds_locked(shard)?;
                            continue;
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            let guard = staging
                .account_shard(shard)?
                .read()
                .map_err(|_| SyncError::FlatStatePoisoned)?;
            if guard.runs.len() > needed {
                drop(guard);
                drop(fd_guard);
                continue;
            }
            let overlay_slice: Vec<(H256, Option<AccountState>)> = guard
                .overlay
                .range(lo..=hi)
                .map(|(k, v)| (*k, *v))
                .collect();
            let mut opened = Vec::with_capacity(guard.runs.len());
            for meta in &guard.runs {
                opened.push(CachedAccountRun::open(meta)?);
            }
            let opened_len = opened.len();
            let fd_lease =
                fd_guard.and_then(|g| g.convert_to_reader_lease(opened_len, self.lease_kind));
            self.active = Some((shard, guard.runs_epoch, opened, fd_lease));
            drop(guard);
            let (_, _, runs, _) = self.active.as_mut().ok_or(SyncError::FlatStatePoisoned)?;
            return Ok((runs.as_mut_slice(), overlay_slice));
        }
    }
}

struct CachedAccountMergeIter<'a> {
    runs: &'a mut [CachedAccountRun],
    overlay: std::vec::IntoIter<(H256, Option<AccountState>)>,
    heap: BinaryHeap<AccountHeapItem>,
    hi: H256,
    failed: bool,
}

impl<'a> CachedAccountMergeIter<'a> {
    fn new(
        runs: &'a mut [CachedAccountRun],
        overlay_vec: Vec<(H256, Option<AccountState>)>,
        lo: H256,
        hi: H256,
    ) -> Result<Self, SyncError> {
        let mut heap = BinaryHeap::new();
        for (idx, run) in runs.iter_mut().enumerate() {
            if run.position_for_range(lo, hi)?
                && let Some((k, v)) = run.advance()?
            {
                heap.push(AccountHeapItem {
                    key: k,
                    seq: run.seq,
                    source_idx: idx,
                    value: v,
                });
            }
        }
        let mut overlay = overlay_vec.into_iter();
        if let Some((k, v)) = overlay.next()
            && k <= hi
        {
            heap.push(AccountHeapItem {
                key: k,
                seq: u64::MAX,
                source_idx: usize::MAX,
                value: v,
            });
        }
        Ok(Self {
            runs,
            overlay,
            heap,
            hi,
            failed: false,
        })
    }

    fn refill(&mut self, source_idx: usize) -> Result<(), SyncError> {
        if source_idx == usize::MAX {
            if let Some((k, v)) = self.overlay.next()
                && k <= self.hi
            {
                self.heap.push(AccountHeapItem {
                    key: k,
                    seq: u64::MAX,
                    source_idx: usize::MAX,
                    value: v,
                });
            }
            return Ok(());
        }
        let run = self
            .runs
            .get_mut(source_idx)
            .ok_or(SyncError::FlatStatePoisoned)?;
        if run.peeked.is_some_and(|(k, _)| k <= self.hi)
            && let Some((k, v)) = run.advance()?
        {
            self.heap.push(AccountHeapItem {
                key: k,
                seq: run.seq,
                source_idx,
                value: v,
            });
        }
        Ok(())
    }
}

impl Iterator for CachedAccountMergeIter<'_> {
    type Item = Result<(H256, AccountState), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if let Some(val) = winner.value {
                return Some(Ok((winner.key, val)));
            }
        }
    }
}

/// Rows of a built shard that are read to get to a later one, before it is looked up.
const BUILT_ROWS_TO_SKIP: usize = 256;

fn next_built_slot(
    rows: &mut BuiltShardSlotIter,
) -> Result<Option<(H256, H256, Option<U256>)>, SyncError> {
    let row = rows
        .next()
        .transpose()
        .map_err(|e| io_err(format!("read a slot of a built shard: {e}")))?;
    Ok(row.map(|(account, slot, value)| (account, slot, Some(value))))
}

struct CachedStorageRun {
    seq: u64,
    compact_v3: bool,
    min_account: H256,
    max_account: H256,
    sparse_index: Arc<[(H256, H256, u64)]>,
    account_bloom: Option<Arc<AccountBloom>>,
    path: PathBuf,
    /// `None` until a range is read that the run may have entries of.
    reader: Option<BufReader<File>>,
    pos: u64,
    data_end: u64,
    prev_account: Option<H256>,
    peeked: Option<(H256, H256, Option<U256>)>,
    valid_from_key: Option<(H256, H256)>,
    /// Instead of a file, see [`StorageRunMeta::built`], and the rows from the current position on.
    built: Option<Arc<dyn BuiltShard>>,
    built_rows: Option<BuiltShardSlotIter>,
}

impl CachedStorageRun {
    fn open(meta: &StorageRunMeta) -> Result<Self, SyncError> {
        let mut run = Self::closed(meta);
        run.open_file()?;
        Ok(run)
    }

    fn closed(meta: &StorageRunMeta) -> Self {
        Self {
            seq: meta.seq,
            compact_v3: meta.compact_v3,
            min_account: meta.min_account,
            max_account: meta.max_account,
            sparse_index: Arc::clone(&meta.sparse_index),
            account_bloom: meta.account_bloom.as_ref().map(Arc::clone),
            path: meta.path.clone(),
            reader: None,
            pos: 0,
            data_end: 0,
            prev_account: None,
            peeked: None,
            valid_from_key: None,
            built: meta.built.clone(),
            built_rows: None,
        }
    }

    /// Only while the shard is locked, as a merge may delete the file otherwise.
    fn open_file(&mut self) -> Result<(), SyncError> {
        if self.built.is_some() {
            return Ok(());
        }
        let file =
            File::open(&self.path).map_err(|e| io_err(format!("open cached storage run: {e}")))?;
        self.data_end = file
            .metadata()
            .map_err(|e| io_err(format!("stat cached storage run: {e}")))?
            .len()
            .saturating_sub(SEG_FOOTER_LEN);
        self.reader = Some(BufReader::with_capacity(RANGE_READ_BUF_CAPACITY, file));
        Ok(())
    }

    /// Whether a file has to be opened to read `lo..=hi`.
    fn needs_file(&self, lo: (H256, H256), hi: (H256, H256)) -> bool {
        self.built.is_none() && self.reader.is_none() && self.may_overlap(lo, hi)
    }

    fn read_next(&mut self) -> Result<(), SyncError> {
        if let Some(rows) = &mut self.built_rows {
            self.peeked = next_built_slot(rows)?;
            return Ok(());
        }
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| io_err("cached storage run was not opened".to_string()))?;
        self.peeked = read_storage_record(
            reader,
            &mut self.pos,
            self.data_end,
            self.compact_v3,
            &mut self.prev_account,
        )?;
        Ok(())
    }

    /// Whether the run may have entries of `lo..=hi`.
    fn may_overlap(&self, lo: (H256, H256), hi: (H256, H256)) -> bool {
        if lo.0 > self.max_account || hi.0 < self.min_account {
            return false;
        }
        lo.0 != hi.0
            || self
                .account_bloom
                .as_ref()
                .is_none_or(|bloom| bloom.may_contain(lo.0))
    }

    fn seek_to_offset(&mut self, offset: u64) -> Result<(), SyncError> {
        self.valid_from_key = None;
        self.peeked = None;
        self.prev_account = None;
        self.reader
            .as_mut()
            .ok_or_else(|| io_err("cached storage run was not opened".to_string()))?
            .seek(SeekFrom::Start(offset))
            .map_err(|e| io_err(format!("seek cached storage run: {e}")))?;
        self.pos = offset;
        self.read_next()?;
        Ok(())
    }

    fn position_for_range(
        &mut self,
        lo: (H256, H256),
        hi: (H256, H256),
    ) -> Result<bool, SyncError> {
        if !self.may_overlap(lo, hi) {
            return Ok(false);
        }
        let can_reuse = self.valid_from_key.is_some_and(|v| lo >= v);
        if let Some(built) = &self.built {
            let built = Arc::clone(built);
            self.valid_from_key = None;
            let mut skipped = 0usize;
            while can_reuse && skipped < BUILT_ROWS_TO_SKIP && self.is_before(lo) {
                self.read_next()?;
                skipped = skipped.saturating_add(1);
            }
            if !can_reuse || self.is_before(lo) {
                self.built_rows = Some(built.slots_from(lo.0, lo.1));
                self.read_next()?;
            }
            self.valid_from_key = Some(lo);
            return Ok(self.peeked.is_some_and(|(a, s, _)| (a, s) <= hi));
        }
        if can_reuse {
            match self.peeked {
                None => return Ok(false),
                Some((a, s, _)) if (a, s) > hi => return Ok(false),
                Some((a, s, _)) if (a, s) >= lo => return Ok(true),
                Some(_) => {
                    self.valid_from_key = None;
                    let sparse_off = seek_offset_for_storage(&self.sparse_index, lo);
                    if sparse_off > self.pos {
                        self.seek_to_offset(sparse_off)?;
                    }
                    while let Some((a, s, _)) = self.peeked {
                        if (a, s) < lo {
                            self.read_next()?;
                        } else {
                            break;
                        }
                    }
                    self.valid_from_key = Some(lo);
                    return Ok(self.peeked.is_some_and(|(a, s, _)| (a, s) <= hi));
                }
            }
        }
        let sparse_off = seek_offset_for_storage(&self.sparse_index, lo);
        self.seek_to_offset(sparse_off)?;
        while let Some((a, s, _)) = self.peeked {
            if (a, s) < lo {
                self.read_next()?;
            } else {
                break;
            }
        }
        self.valid_from_key = Some(lo);
        Ok(self.peeked.is_some_and(|(a, s, _)| (a, s) <= hi))
    }

    fn is_before(&self, key: (H256, H256)) -> bool {
        self.peeked.is_some_and(|(a, s, _)| (a, s) < key)
    }

    fn advance(&mut self) -> Result<Option<(H256, H256, Option<U256>)>, SyncError> {
        self.valid_from_key = None;
        let out = self.peeked.take();
        if let Some((a, s, _)) = out {
            self.read_next()?;
            self.valid_from_key = inc_storage_key_opt(a, s);
        }
        Ok(out)
    }
}

/// Per-shard batched storage mutations collected across a single `GetTrieNodes` healing
/// response and flushed ONCE per touched shard via [`SnapFlatStaging::apply_storage_heal_write_batch`].
#[derive(Default)]
pub struct StorageHealWriteBatch {
    per_shard: [Vec<(H256, H256, Option<U256>)>; SHARD_COUNT],
}

impl StorageHealWriteBatch {
    /// Buffer a storage slot upsert (zero value becomes a tombstone).
    #[inline]
    pub fn push_upsert(&mut self, account_hash: H256, slot_hash: H256, value: U256) {
        let shard = shard_for_account(account_hash);
        let entry = if value.is_zero() { None } else { Some(value) };
        if let Some(bucket) = self.per_shard.get_mut(shard) {
            bucket.push((account_hash, slot_hash, entry));
        }
    }

    /// Buffer a storage slot deletion tombstone.
    #[inline]
    pub fn push_tombstone(&mut self, account_hash: H256, slot_hash: H256) {
        let shard = shard_for_account(account_hash);
        if let Some(bucket) = self.per_shard.get_mut(shard) {
            bucket.push((account_hash, slot_hash, None));
        }
    }
}

/// Reusable single-shard open file cache for storage healing and replacement batches.
pub struct StorageShardReaderCache {
    active: Option<(usize, u64, Vec<CachedStorageRun>, Vec<OpenFdLease>)>,
    lease_kind: ReaderLeaseKind,
}

impl Default for StorageShardReaderCache {
    fn default() -> Self {
        Self::new()
    }
}

type PreparedStorageShard<'a> = (&'a mut [CachedStorageRun], Vec<(H256, H256, Option<U256>)>);

impl StorageShardReaderCache {
    pub fn new() -> Self {
        Self {
            active: None,
            lease_kind: ReaderLeaseKind::Cached,
        }
    }

    /// Release all cached open segment descriptors and their associated [`OpenFdLease`].
    pub fn clear(&mut self) {
        self.active = None;
    }

    /// Readers of the runs that may have entries of `lo..=hi`, and what overlays have of them.
    ///
    /// The other runs of the shard are there too, but stay closed: there can be hundreds, most of
    /// which end before a contract or begin after it.
    fn prepare_shard(
        &mut self,
        staging: &SnapFlatStaging,
        shard: usize,
        lo: (H256, H256),
        hi: (H256, H256),
    ) -> Result<PreparedStorageShard<'_>, SyncError> {
        let to_open =
            |runs: &[CachedStorageRun]| runs.iter().filter(|run| run.needs_file(lo, hi)).count();
        let mut compacted = false;
        let mut fd_guard: Option<FdReservationGuard> = None;
        loop {
            let needed = {
                // Runs are opened while this is held, so that a merge cannot delete them before.
                let guard = staging
                    .storage_shard(shard)?
                    .read()
                    .map_err(|_| SyncError::FlatStatePoisoned)?;
                if self
                    .active
                    .as_ref()
                    .is_none_or(|(s, epoch, _, _)| *s != shard || *epoch != guard.runs_epoch)
                {
                    let bases =
                        guard.bases_as_runs(shard, H256::zero(), H256::repeat_byte(0xff))?;
                    let runs = bases.iter().chain(&guard.runs);
                    let runs = runs.map(CachedStorageRun::closed).collect();
                    self.active = Some((shard, guard.runs_epoch, runs, Vec::new()));
                }
                let (_, _, runs, leases) =
                    self.active.as_mut().ok_or(SyncError::FlatStatePoisoned)?;
                let needed = to_open(runs);
                let reserved = fd_guard.as_ref().map_or(0, FdReservationGuard::count);
                if needed <= reserved {
                    let opened = runs
                        .iter_mut()
                        .filter(|run| run.needs_file(lo, hi))
                        .try_for_each(CachedStorageRun::open_file);
                    if let Err(err) = opened {
                        self.active = None;
                        return Err(err);
                    }
                    if let Some(lease) = fd_guard
                        .take()
                        .and_then(|guard| guard.convert_to_reader_lease(needed, self.lease_kind))
                    {
                        leases.push(lease);
                    }
                    let overlay_slice = merge_storage_overlays(&guard, lo, hi);
                    drop(guard);
                    let (_, _, runs, _) =
                        self.active.as_mut().ok_or(SyncError::FlatStatePoisoned)?;
                    return Ok((runs.as_mut_slice(), overlay_slice));
                }
                needed
            };
            // Not while the shard is locked, as this may have to sync or merge its runs.
            fd_guard = None;
            // A reservation may wait until streaming readers are closed, so also for our own.
            if self.lease_kind == ReaderLeaseKind::Streaming
                && self
                    .active
                    .as_ref()
                    .is_some_and(|(_, _, _, leases)| !leases.is_empty())
            {
                self.active = None;
                continue;
            }
            let reserve_outcome = if self.lease_kind == ReaderLeaseKind::Cached {
                staging.try_reserve_cached_reader_fds(true, shard, needed)?
            } else {
                staging.try_reserve_fds(true, shard, needed, needed)?
            };
            match reserve_outcome {
                FdReserveOutcome::Granted(guard) => fd_guard = Some(guard),
                FdReserveOutcome::InsufficientHeadroom {
                    compact_target,
                    err,
                    ..
                } => {
                    // Try again without the descriptors that this cache holds itself.
                    let holds_descriptors = self
                        .active
                        .take()
                        .is_some_and(|(_, _, _, leases)| !leases.is_empty());
                    if holds_descriptors {
                        continue;
                    }
                    if !compacted
                        && needed > 1
                        && let Some(cap) = compact_target
                    {
                        compacted = true;
                        let target_cap = cap.clamp(1, needed.saturating_sub(1));
                        let _io_guard = staging
                            .storage_io_lock(shard)?
                            .lock()
                            .map_err(|_| SyncError::FlatStatePoisoned)?;
                        staging.compact_storage_shard_to_limit_locked(shard, false, target_cap)?;
                        staging.flush_excess_unsynced_storage_fds_locked(shard)?;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }
}

struct CachedStorageMergeIter<'a> {
    runs: &'a mut [CachedStorageRun],
    overlay: std::vec::IntoIter<(H256, H256, Option<U256>)>,
    heap: BinaryHeap<StorageHeapItem>,
    hi: (H256, H256),
    failed: bool,
}

impl<'a> CachedStorageMergeIter<'a> {
    fn new(
        runs: &'a mut [CachedStorageRun],
        overlay_vec: Vec<(H256, H256, Option<U256>)>,
        lo: (H256, H256),
        hi: (H256, H256),
    ) -> Result<Self, SyncError> {
        let mut heap = BinaryHeap::new();
        for (idx, run) in runs.iter_mut().enumerate() {
            if run.position_for_range(lo, hi)?
                && let Some((a, s, v)) = run.advance()?
            {
                heap.push(StorageHeapItem {
                    key: (a, s),
                    seq: run.seq,
                    source_idx: idx,
                    value: v,
                });
            }
        }
        let mut overlay = overlay_vec.into_iter();
        if let Some((a, s, v)) = overlay.next()
            && (a, s) <= hi
        {
            heap.push(StorageHeapItem {
                key: (a, s),
                seq: u64::MAX,
                source_idx: usize::MAX,
                value: v,
            });
        }
        Ok(Self {
            runs,
            overlay,
            heap,
            hi,
            failed: false,
        })
    }

    fn refill(&mut self, source_idx: usize) -> Result<(), SyncError> {
        if source_idx == usize::MAX {
            if let Some((a, s, v)) = self.overlay.next()
                && (a, s) <= self.hi
            {
                self.heap.push(StorageHeapItem {
                    key: (a, s),
                    seq: u64::MAX,
                    source_idx: usize::MAX,
                    value: v,
                });
            }
            return Ok(());
        }
        let run = self
            .runs
            .get_mut(source_idx)
            .ok_or(SyncError::FlatStatePoisoned)?;
        if run.peeked.is_some_and(|(a, s, _)| (a, s) <= self.hi)
            && let Some((a, s, v)) = run.advance()?
        {
            self.heap.push(StorageHeapItem {
                key: (a, s),
                seq: run.seq,
                source_idx,
                value: v,
            });
        }
        Ok(())
    }

    fn next_until(
        &mut self,
        staleness_timestamp: u64,
        prep_deadline: Option<(Instant, &AtomicBool)>,
        cancel_flag: Option<&AtomicBool>,
        ops: &mut usize,
    ) -> Option<Result<StorageStep, SyncError>> {
        if self.failed {
            return None;
        }
        loop {
            if (*ops).is_multiple_of(4096) {
                if staleness_timestamp != u64::MAX
                    && crate::utils::current_unix_time() > staleness_timestamp
                {
                    return Some(Ok(StorageStep::Stale));
                }
                if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Some(Ok(StorageStep::PrepBudgetExceeded));
                }
                if let Some((dl, has_ready)) = prep_deadline
                    && has_ready.load(Ordering::Acquire)
                    && Instant::now() >= dl
                {
                    return Some(Ok(StorageStep::PrepBudgetExceeded));
                }
            }
            *ops = ops.wrapping_add(1);
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if (*ops).is_multiple_of(4096) {
                    if staleness_timestamp != u64::MAX
                        && crate::utils::current_unix_time() > staleness_timestamp
                    {
                        return Some(Ok(StorageStep::Stale));
                    }
                    if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                        return Some(Ok(StorageStep::PrepBudgetExceeded));
                    }
                    if let Some((dl, has_ready)) = prep_deadline
                        && has_ready.load(Ordering::Acquire)
                        && Instant::now() >= dl
                    {
                        return Some(Ok(StorageStep::PrepBudgetExceeded));
                    }
                }
                *ops = ops.wrapping_add(1);
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if let Some(val) = winner.value {
                return Some(Ok(StorageStep::Item(winner.key.1, val)));
            }
        }
    }
}

impl Iterator for CachedStorageMergeIter<'_> {
    type Item = Result<(H256, H256, U256), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if let Some(val) = winner.value {
                return Some(Ok((winner.key.0, winner.key.1, val)));
            }
        }
    }
}

/// Streaming iterator across staged account shards in strictly ascending `H256` order.
pub struct AllAccountsIter<'a> {
    staging: &'a SnapFlatStaging,
    lo: H256,
    hi: H256,
    next_shard: usize,
    end_shard: usize,
    current: Option<LiveAccountIter>,
}

impl Iterator for AllAccountsIter<'_> {
    type Item = Result<(H256, AccountState), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(iter) = self.current.as_mut() {
                if let Some(item) = iter.next() {
                    return Some(item);
                }
                self.current = None;
            }
            if self.next_shard >= self.end_shard {
                return None;
            }
            let shard = self.next_shard;
            self.next_shard = self.next_shard.saturating_add(1);
            match self
                .staging
                .open_account_shard_range(shard, self.lo, self.hi)
            {
                Ok(iter) => self.current = Some(iter),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

#[inline]
fn d3_bucket_key(account_hash: H256) -> u16 {
    (u16::from(account_hash.0[0]) << 4) | (u16::from(account_hash.0[1]) >> 4)
}

struct OpenStorageRun {
    meta: StorageRunMeta,
    /// `None` if it is not a file, see [`StorageRunMeta::built`].
    reader: Option<BufReader<File>>,
    /// The rows of such a run from the current position on.
    built_rows: Option<BuiltShardSlotIter>,
    /// Start file offset of the currently `peeked` record.
    peeked_offset: u64,
    /// File offset immediately after the currently `peeked` record.
    pos: u64,
    data_end: u64,
    prev_account: Option<H256>,
    /// Currently buffered head record `(account_hash, slot_hash, value_opt)` at or ahead of cursor.
    peeked: Option<(H256, H256, Option<U256>)>,
}

impl OpenStorageRun {
    fn open_at(
        meta: StorageRunMeta,
        start_account: Option<H256>,
        read_buf_cap: usize,
    ) -> Result<Self, StoreError> {
        if let Some(built) = meta.built.clone() {
            let mut run = Self {
                meta,
                reader: None,
                built_rows: Some(built.slots_from(start_account.unwrap_or_default(), H256::zero())),
                peeked_offset: 0,
                pos: 0,
                data_end: 0,
                prev_account: None,
                peeked: None,
            };
            run.read_next_into_peeked()?;
            return Ok(run);
        }
        let mut file = File::open(&meta.path)
            .map_err(|e| store_io_err(format!("open storage run {}: {e}", meta.path.display())))?;
        let data_end = file
            .metadata()
            .map_err(|e| store_io_err(format!("stat storage run: {e}")))?
            .len()
            .saturating_sub(SEG_FOOTER_LEN);
        let start_offset = start_account
            .map(|lo| seek_offset_for_storage(&meta.sparse_index, (lo, H256::zero())))
            .unwrap_or(SEG_HEADER_LEN);
        file.seek(SeekFrom::Start(start_offset))
            .map_err(|e| store_io_err(format!("seek storage run start: {e}")))?;
        let mut reader = BufReader::with_capacity(read_buf_cap, file);
        let mut pos = start_offset;
        let mut prev_account = None;
        let peeked = read_storage_record(
            &mut reader,
            &mut pos,
            data_end,
            meta.compact_v3,
            &mut prev_account,
        )
        .map_err(|e| store_io_err(e.to_string()))?;
        Ok(Self {
            meta,
            reader: Some(reader),
            built_rows: None,
            peeked_offset: start_offset,
            pos,
            data_end,
            prev_account,
            peeked,
        })
    }

    #[inline]
    fn read_next_into_peeked(&mut self) -> Result<(), StoreError> {
        if let Some(rows) = &mut self.built_rows {
            self.peeked = next_built_slot(rows).map_err(|e| store_io_err(e.to_string()))?;
            return Ok(());
        }
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| store_io_err("storage run without a file"))?;
        self.peeked_offset = self.pos;
        self.peeked = read_storage_record(
            reader,
            &mut self.pos,
            self.data_end,
            self.meta.compact_v3,
            &mut self.prev_account,
        )
        .map_err(|e| store_io_err(e.to_string()))?;
        Ok(())
    }

    #[inline]
    fn advance(&mut self) -> Result<Option<(H256, H256, Option<U256>)>, StoreError> {
        let out = self.peeked.take();
        if out.is_some() {
            self.read_next_into_peeked()?;
        }
        Ok(out)
    }

    fn seek_to_offset(&mut self, offset: u64) -> Result<(), StoreError> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| store_io_err("storage run without a file"))?;
        if offset != self.pos {
            // Preserve `BufReader`'s already-buffered bytes on same-bucket forward/backward seeks
            // via `seek_relative` (0 syscalls when `offset` falls inside the active 64 KiB buffer;
            // exact seek fallback when outside).
            if let Some(delta_i128) = i128::from(offset).checked_sub(i128::from(self.pos))
                && let Ok(delta) = i64::try_from(delta_i128)
            {
                reader
                    .seek_relative(delta)
                    .map_err(|e| store_io_err(format!("seek_relative storage run: {e}")))?;
            } else {
                reader
                    .seek(SeekFrom::Start(offset))
                    .map_err(|e| store_io_err(format!("seek storage run: {e}")))?;
            }
            self.pos = offset;
        }
        self.prev_account = None;
        self.read_next_into_peeked()
    }

    /// Seek directly to the exact first-record offset of `target` recorded in `bucket_offsets`
    /// (zero sparse-index search, zero linear skip of preceding records).
    fn seek_exact_account(&mut self, offset: u64, target: H256) -> Result<bool, StoreError> {
        if self.meta.built.is_some() {
            return self.position_at_rewind(target);
        }
        if self.peeked.is_some_and(|(a, _, _)| a == target) && self.peeked_offset == offset {
            return Ok(true);
        }
        self.seek_to_offset(offset)?;
        Ok(self.peeked.is_some_and(|(acct, _, _)| acct == target))
    }

    /// Advance monotonically forward to `target` (valid ONLY when `target` is strictly greater than
    /// every prior high-water target, guaranteeing this run's current position is at or before
    /// `target`). Uses a forward `sparse_index` jump when resuming after an earlier-bucket rewind.
    fn position_at_forward(&mut self, target: H256) -> Result<bool, StoreError> {
        if target < self.meta.min_account || target > self.meta.max_account {
            return Ok(false);
        }
        match self.peeked {
            None => return Ok(false),
            Some((acct, _, _)) if acct > target => return Ok(false),
            Some((acct, _, _)) if acct == target => return Ok(true),
            Some(_) => {}
        }
        if self.meta.built.is_some() {
            for _ in 0..BUILT_ROWS_TO_SKIP {
                self.read_next_into_peeked()?;
                match self.peeked {
                    Some((acct, _, _)) if acct < target => {}
                    peeked => return Ok(peeked.is_some_and(|(acct, _, _)| acct == target)),
                }
            }
            return self.position_at_rewind(target);
        }
        let sparse_off = seek_offset_for_storage(&self.meta.sparse_index, (target, H256::zero()));
        if sparse_off > self.pos {
            self.seek_to_offset(sparse_off)?;
        }
        while let Some((acct, _, _)) = self.peeked {
            if acct < target {
                self.read_next_into_peeked()?;
            } else {
                break;
            }
        }
        Ok(self.peeked.is_some_and(|(acct, _, _)| acct == target))
    }

    /// Rewind/reposition via `sparse_index` when `target <= high_water_target` and no exact offset
    /// was memoized for `target`.
    fn position_at_rewind(&mut self, target: H256) -> Result<bool, StoreError> {
        if target < self.meta.min_account || target > self.meta.max_account {
            return Ok(false);
        }
        if let Some(built) = &self.meta.built {
            self.built_rows = Some(built.slots_from(target, H256::zero()));
            self.read_next_into_peeked()?;
            return Ok(self.peeked.is_some_and(|(acct, _, _)| acct == target));
        }
        let offset = seek_offset_for_storage(&self.meta.sparse_index, (target, H256::zero()));
        self.seek_to_offset(offset)?;
        while let Some((acct, _, _)) = self.peeked {
            if acct < target {
                self.read_next_into_peeked()?;
            } else {
                break;
            }
        }
        Ok(self.peeked.is_some_and(|(acct, _, _)| acct == target))
    }
}

struct ActiveShardCursor {
    shard: usize,
    runs: Vec<OpenStorageRun>,
    overlay_known_empty: bool,
    /// Strict maximum `target` ever requested on this cursor. A request is fresh monotonic iff
    /// `high_water_target.is_none_or(|hw| target > hw)`.
    high_water_target: Option<H256>,
    /// Minimum `account_hash` across all `runs[i].peeked` valid on fresh monotonic advances.
    /// If `target < min_next_account` during Pass 1, NO run has slots for `target` -> O(1) skip!
    min_next_account: Option<H256>,
    /// Current D=3 bucket prefix for `bucket_offsets` (cleared automatically on bucket change).
    current_d3_bucket: Option<u16>,
    /// Exact `(run_idx, first_record_offset)` for contracts visited in Pass 1 of the current D=3
    /// bucket, enabling O(1) exact-run seeks on Pass 2a & Pass 2b rewinds.
    bucket_offsets: FxHashMap<H256, Vec<(usize, u64)>>,
    /// Single-entry Pass 2a -> Pass 2b merged slot cache for contracts up to `REWIND_SLOT_CACHE_CAP`
    /// slots (~4 MiB/worker), eliminating disk I/O + heap merge on Pass 2b.
    last_rewind_cache: Option<(H256, Vec<(H256, U256)>)>,
    /// Optional `[lo, hi]` account-range filter used when opening run files for a 1-byte sub-shard.
    range_filter: Option<(H256, H256)>,
}

impl ActiveShardCursor {
    fn open(
        staging: &SnapFlatStaging,
        shard: usize,
        overlay_known_empty: bool,
        range_filter: Option<(H256, H256)>,
    ) -> Result<Self, StoreError> {
        let account_runs_in_shard = {
            let guard = staging
                .account_shards
                .get(shard)
                .ok_or_else(|| store_io_err("invalid account shard index"))?
                .read()
                .map_err(|_| store_io_err("account shard lock poisoned"))?;
            guard
                .runs
                .iter()
                .filter(|meta| {
                    range_filter.is_none_or(|(lo, hi)| !(meta.max_key < lo || meta.min_key > hi))
                })
                .count()
        };
        let start_account = range_filter.map(|(lo, _)| lo);
        // Open every file while holding the shard lock: writers of sibling byte-shards may compact
        // concurrently, and compaction unlinks its inputs once they leave `runs`.
        let runs = {
            let guard = staging
                .storage_shards
                .get(shard)
                .ok_or_else(|| store_io_err("invalid storage shard index"))?
                .read()
                .map_err(|_| store_io_err("storage shard lock poisoned"))?;
            let metas: Vec<&StorageRunMeta> = guard
                .runs
                .iter()
                .filter(|meta| {
                    range_filter
                        .is_none_or(|(lo, hi)| !(meta.max_account < lo || meta.min_account > hi))
                })
                .collect();
            let read_buf_cap = bulk_storage_read_buf_capacity_for_runs(
                metas.len().saturating_add(account_runs_in_shard),
            );
            let (low, high) = range_filter.unwrap_or((H256::zero(), H256::repeat_byte(0xff)));
            let bases = guard
                .bases_as_runs(shard, low, high)
                .map_err(|e| store_io_err(e.to_string()))?;
            let mut runs = Vec::with_capacity(metas.len().saturating_add(bases.len()));
            for meta in bases.iter().chain(metas) {
                let mut meta = meta.clone();
                // Do not extend the lifetime of the writer's descriptor for the whole build.
                meta.pending_sync_file = None;
                runs.push(OpenStorageRun::open_at(meta, start_account, read_buf_cap)?);
            }
            runs
        };
        let min_next_account = runs
            .iter()
            .filter_map(|r| r.peeked.map(|(a, _, _)| a))
            .min();
        Ok(Self {
            shard,
            runs,
            overlay_known_empty,
            high_water_target: None,
            min_next_account,
            current_d3_bucket: None,
            bucket_offsets: FxHashMap::default(),
            last_rewind_cache: None,
            range_filter,
        })
    }

    #[inline]
    fn recompute_min_next_account(&mut self) {
        self.min_next_account = self
            .runs
            .iter()
            .filter_map(|r| r.peeked.map(|(a, _, _)| a))
            .min();
    }
}

/// Streaming `FlatStateSlotOpener` over `SnapFlatStaging`.
///
/// Keeps one shard's `BufReader<File>` handles open across all contracts in that shard
/// with O(1) EOA skipping (`min_next_account`), zero-heap single-run streaming, per-bucket
/// exact-offset memoization for 2/3-pass large (>4,096-slot) contracts, and single-entry
/// Pass 2a -> Pass 2b merged slot caching.
pub struct StagingSlotOpener<'a> {
    staging: &'a SnapFlatStaging,
    overlay_known_empty: bool,
    range_filter: Option<(H256, H256)>,
    active_shard: Rc<RefCell<Option<ActiveShardCursor>>>,
}

impl<'a> StagingSlotOpener<'a> {
    #[allow(dead_code)]
    pub fn new(staging: &'a SnapFlatStaging) -> Self {
        Self {
            staging,
            overlay_known_empty: false,
            range_filter: None,
            active_shard: Rc::new(RefCell::new(None)),
        }
    }

    /// Construct a read-only opener for immutable post-flush bulk ingestion (eliminates per-account
    /// storage-shard `RwLock::read` acquisitions and enables O(1) EOA fast-skip + Pass 2a->2b cache).
    #[allow(dead_code)]
    pub fn new_read_only(staging: &'a SnapFlatStaging) -> Self {
        Self {
            staging,
            overlay_known_empty: true,
            range_filter: None,
            active_shard: Rc::new(RefCell::new(None)),
        }
    }

    /// Like [`Self::new_read_only`], restricting opened run files to runs whose `[min_account, max_account]`
    /// overlaps `[lo, hi]` (for sub-sharded 256-bucket parallel bulk ingestion).
    pub fn new_read_only_for_range(staging: &'a SnapFlatStaging, lo: H256, hi: H256) -> Self {
        Self {
            staging,
            overlay_known_empty: true,
            range_filter: Some((lo, hi)),
            active_shard: Rc::new(RefCell::new(None)),
        }
    }

    fn open_slots_owned(&self, account_hash: H256) -> Result<BulkSlotIter<'static>, StoreError> {
        let shard = shard_for_account(account_hash);
        let effective_filter = self
            .range_filter
            .filter(|&(lo, hi)| account_hash >= lo && account_hash <= hi);
        let mut cursor = {
            let existing = self.active_shard.borrow_mut().take();
            match existing {
                Some(c) if c.shard == shard && c.range_filter == effective_filter => c,
                _ => ActiveShardCursor::open(
                    self.staging,
                    shard,
                    self.overlay_known_empty,
                    effective_filter,
                )?,
            }
        };

        let is_fresh_monotonic = cursor.high_water_target.is_none_or(|hw| account_hash > hw);

        // Pass 2b instant RAM hit: if Pass 2a just finished merging this exact contract cleanly
        // into `last_rewind_cache` (<= 65,536 slots), hand the merged Vec straight over!
        if !is_fresh_monotonic
            && cursor.overlay_known_empty
            && cursor
                .last_rewind_cache
                .as_ref()
                .is_some_and(|(acct, _)| *acct == account_hash)
            && let Some((_, cached_slots)) = cursor.last_rewind_cache.take()
        {
            *self.active_shard.borrow_mut() = Some(cursor);
            return Ok(Box::new(cached_slots.into_iter().map(Ok)));
        }

        // Fresh monotonic O(1) EOA fast-skip: when overlays are empty and `target < min_next_account`,
        // NO run in this shard has any record for `account_hash` -> zero lock, zero loop, zero malloc!
        if is_fresh_monotonic && cursor.overlay_known_empty {
            match cursor.min_next_account {
                None if cursor.high_water_target.is_none() => {
                    cursor.high_water_target = Some(account_hash);
                    *self.active_shard.borrow_mut() = Some(cursor);
                    return Ok(Box::new(std::iter::empty()));
                }
                Some(min_acct) if account_hash < min_acct => {
                    cursor.high_water_target = Some(account_hash);
                    *self.active_shard.borrow_mut() = Some(cursor);
                    return Ok(Box::new(std::iter::empty()));
                }
                _ => {}
            }
        }

        if is_fresh_monotonic {
            cursor.high_water_target = Some(account_hash);
            cursor.last_rewind_cache = None;
            let b = d3_bucket_key(account_hash);
            if cursor.current_d3_bucket != Some(b) {
                cursor.current_d3_bucket = Some(b);
                cursor.bucket_offsets.clear();
            }
        } else {
            // Rewind invalidates monotonic lower bound until the next fresh monotonic advance.
            cursor.min_next_account = None;
        }

        let overlay_vec: Vec<(H256, Option<U256>)> = if cursor.overlay_known_empty {
            Vec::new()
        } else {
            let lo = (account_hash, H256::zero());
            let hi = (account_hash, H256::repeat_byte(0xff));
            let guard = self
                .staging
                .storage_shards
                .get(shard)
                .ok_or_else(|| store_io_err("invalid storage shard index"))?
                .read()
                .map_err(|_| store_io_err("storage shard lock poisoned"))?;
            if guard.overlay.is_empty() && guard.flushing_overlay.is_none() {
                Vec::new()
            } else {
                merge_storage_overlays(&guard, lo, hi)
                    .into_iter()
                    .map(|(_, s, v)| (s, v))
                    .collect()
            }
        };

        let mut matching_runs: Vec<(usize, u64)> = Vec::new();
        if is_fresh_monotonic {
            for (idx, run) in cursor.runs.iter_mut().enumerate() {
                if run.position_at_forward(account_hash)? {
                    matching_runs.push((idx, run.peeked_offset));
                }
            }
            if !matching_runs.is_empty() && cursor.bucket_offsets.len() < BUCKET_OFFSET_MEMO_CAP {
                cursor
                    .bucket_offsets
                    .insert(account_hash, matching_runs.clone());
            }
        } else if let Some(memo) = cursor.bucket_offsets.get(&account_hash).cloned() {
            for (idx, off) in memo {
                if let Some(run) = cursor.runs.get_mut(idx)
                    && run.seek_exact_account(off, account_hash)?
                {
                    matching_runs.push((idx, off));
                }
            }
        } else {
            for (idx, run) in cursor.runs.iter_mut().enumerate() {
                if run.position_at_rewind(account_hash)? {
                    matching_runs.push((idx, run.peeked_offset));
                }
            }
        }

        // Zero-allocation empty return (EOA or account with no staged slots).
        if matching_runs.is_empty() && overlay_vec.is_empty() {
            if is_fresh_monotonic {
                cursor.recompute_min_next_account();
            }
            *self.active_shard.borrow_mut() = Some(cursor);
            return Ok(Box::new(std::iter::empty()));
        }

        // Record merged slots during Pass 2a rewind so Pass 2b hits RAM when `<= REWIND_SLOT_CACHE_CAP`.
        let record_rewind_cache = !is_fresh_monotonic && cursor.overlay_known_empty;

        // Zero-heap fast path when exactly 1 run contains `account_hash` and overlay is empty.
        if overlay_vec.is_empty()
            && let [(run_idx, _)] = matching_runs.as_slice()
        {
            return Ok(Box::new(SingleRunAccountSlotIter {
                active_shard: Rc::clone(&self.active_shard),
                cursor: Some(cursor),
                run_idx: *run_idx,
                account_hash,
                is_fresh_monotonic,
                rewind_cache: record_rewind_cache.then(Vec::new),
                exhausted: false,
                failed: false,
            }));
        }

        let mut heap = BinaryHeap::with_capacity(matching_runs.len().saturating_add(1));
        for (idx, _) in matching_runs {
            let Some(run) = cursor.runs.get_mut(idx) else {
                continue;
            };
            if let Some((_, slot, val)) = run.advance()? {
                heap.push(SlotMergeEntry {
                    slot,
                    seq: run.meta.seq,
                    source_idx: idx,
                    value: val,
                });
            }
        }
        let mut overlay = overlay_vec.into_iter();
        if let Some((slot, val)) = overlay.next() {
            heap.push(SlotMergeEntry {
                slot,
                seq: u64::MAX,
                source_idx: usize::MAX,
                value: val,
            });
        }

        Ok(Box::new(ActiveAccountSlotIter {
            active_shard: Rc::clone(&self.active_shard),
            cursor: Some(cursor),
            account_hash,
            overlay,
            heap,
            is_fresh_monotonic,
            rewind_cache: record_rewind_cache.then(Vec::new),
            exhausted: false,
            failed: false,
        }))
    }
}

struct SingleRunAccountSlotIter {
    active_shard: Rc<RefCell<Option<ActiveShardCursor>>>,
    cursor: Option<ActiveShardCursor>,
    run_idx: usize,
    account_hash: H256,
    is_fresh_monotonic: bool,
    rewind_cache: Option<Vec<(H256, U256)>>,
    exhausted: bool,
    failed: bool,
}

impl Drop for SingleRunAccountSlotIter {
    fn drop(&mut self) {
        if let Some(mut cursor) = self.cursor.take() {
            // P2-7: Never return a damaged cursor after an I/O or decode failure.
            if self.failed {
                return;
            }
            if self.is_fresh_monotonic && self.exhausted {
                cursor.recompute_min_next_account();
            } else if !self.exhausted {
                cursor.min_next_account = None;
            }
            if self.exhausted
                && let Some(cached) = self.rewind_cache.take()
            {
                cursor.last_rewind_cache = Some((self.account_hash, cached));
            }
            let mut slot = self.active_shard.borrow_mut();
            if slot.is_none() {
                *slot = Some(cursor);
            }
        }
    }
}

impl Iterator for SingleRunAccountSlotIter {
    type Item = Result<(H256, U256), StoreError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.exhausted {
            return None;
        }
        let cursor = self.cursor.as_mut()?;
        let run = cursor.runs.get_mut(self.run_idx)?;
        loop {
            match run.peeked {
                Some((acct, _, _)) if acct == self.account_hash => match run.advance() {
                    Ok(Some((_, slot, Some(val)))) => {
                        if let Some(cache) = self.rewind_cache.as_mut() {
                            if cache.len() < REWIND_SLOT_CACHE_CAP {
                                cache.push((slot, val));
                            } else {
                                self.rewind_cache = None;
                            }
                        }
                        return Some(Ok((slot, val)));
                    }
                    Ok(Some((_, _, None))) => continue,
                    Ok(None) => {
                        self.exhausted = true;
                        return None;
                    }
                    Err(e) => {
                        self.failed = true;
                        return Some(Err(e));
                    }
                },
                _ => {
                    self.exhausted = true;
                    return None;
                }
            }
        }
    }
}

struct ActiveAccountSlotIter {
    active_shard: Rc<RefCell<Option<ActiveShardCursor>>>,
    cursor: Option<ActiveShardCursor>,
    account_hash: H256,
    overlay: std::vec::IntoIter<(H256, Option<U256>)>,
    heap: BinaryHeap<SlotMergeEntry>,
    is_fresh_monotonic: bool,
    rewind_cache: Option<Vec<(H256, U256)>>,
    exhausted: bool,
    failed: bool,
}

struct SlotMergeEntry {
    slot: H256,
    seq: u64,
    source_idx: usize,
    value: Option<U256>,
}

impl PartialEq for SlotMergeEntry {
    fn eq(&self, other: &Self) -> bool {
        self.slot == other.slot && self.seq == other.seq
    }
}

impl Eq for SlotMergeEntry {}

impl PartialOrd for SlotMergeEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SlotMergeEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .slot
            .cmp(&self.slot)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl Drop for ActiveAccountSlotIter {
    fn drop(&mut self) {
        if let Some(mut cursor) = self.cursor.take() {
            // P2-7: Never return a damaged cursor after an I/O or decode failure.
            if self.failed {
                return;
            }
            if self.is_fresh_monotonic && self.exhausted {
                cursor.recompute_min_next_account();
            } else if !self.exhausted {
                cursor.min_next_account = None;
            }
            if self.exhausted
                && let Some(cached) = self.rewind_cache.take()
            {
                cursor.last_rewind_cache = Some((self.account_hash, cached));
            }
            let mut slot = self.active_shard.borrow_mut();
            if slot.is_none() {
                *slot = Some(cursor);
            }
        }
    }
}

impl ActiveAccountSlotIter {
    fn refill(&mut self, source_idx: usize) -> Result<(), StoreError> {
        if source_idx == usize::MAX {
            if let Some((slot, val)) = self.overlay.next() {
                self.heap.push(SlotMergeEntry {
                    slot,
                    seq: u64::MAX,
                    source_idx: usize::MAX,
                    value: val,
                });
            }
            return Ok(());
        }
        if let Some(cursor) = self.cursor.as_mut()
            && let Some(run) = cursor.runs.get_mut(source_idx)
            && run.peeked.is_some_and(|(a, _, _)| a == self.account_hash)
            && let Some((_, slot, val)) = run.advance()?
        {
            self.heap.push(SlotMergeEntry {
                slot,
                seq: run.meta.seq,
                source_idx,
                value: val,
            });
        }
        Ok(())
    }
}

impl Iterator for ActiveAccountSlotIter {
    type Item = Result<(H256, U256), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.exhausted {
            return None;
        }
        loop {
            let Some(winner) = self.heap.pop() else {
                self.exhausted = true;
                return None;
            };
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.slot == winner.slot) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if let Some(val) = winner.value {
                if let Some(cache) = self.rewind_cache.as_mut() {
                    if cache.len() < REWIND_SLOT_CACHE_CAP {
                        cache.push((winner.slot, val));
                    } else {
                        self.rewind_cache = None;
                    }
                }
                return Some(Ok((winner.slot, val)));
            }
        }
    }
}

impl FlatStateSlotOpener for StagingSlotOpener<'_> {
    fn open_slots<'a>(&'a self, account_hash: H256) -> Result<BulkSlotIter<'a>, StoreError> {
        self.open_slots_owned(account_hash)
    }
}

impl<'a> ShardedFlatStateSlotOpener<'a> for StagingSlotOpener<'a> {
    fn open_slots(&mut self, account_hash: H256) -> Result<BulkSlotIter<'a>, StoreError> {
        self.open_slots_owned(account_hash)
    }
}

// =============================================================================
// SIZE-TIERED COMPACTION WINDOW SELECTION (P1-10)
// =============================================================================

/// Unbounded logarithmic power-of-8 size tiers starting at 16 MiB (matching `MAX_COMPACT_FAN_IN = 8`):
/// `0: <16 MiB`, `1: 16..128 MiB`, `2: 128 MiB..1 GiB`, `3: 1..8 GiB`,
/// `4: 8..64 GiB`, `5: 64..512 GiB`, ... up to `u64::MAX`.
fn size_tier(size_bytes: u64) -> u8 {
    let shifted = size_bytes >> 24;
    if shifted == 0 {
        0
    } else {
        u8::try_from(64u32.saturating_sub(shifted.leading_zeros()))
            .unwrap_or(64)
            .div_ceil(3)
    }
}

/// Pick a contiguous window `(start, end)` (inclusive) of `2..=MAX_COMPACT_FAN_IN` runs to merge
/// with strictly `O(log N)` write amplification across arbitrary scale:
/// - Pass 1 (strict same-tier collapse, `==`): collapses contiguous spans of `>= 4` runs in the
///   same power-of-8 tier (preferring largest fan-in up to 8, then lowest tier, then min bytes).
/// - Pass 2 (Universal Compaction minimum amplification ratio): when no same-tier span of `>= 4`
///   exists, picks the contiguous window of `2..=8` runs that maximizes `other_bytes / total_bytes`
///   where `other_bytes = total_bytes - max_run_bytes` (so `[8G, 8G]` at ratio `0.50` is always
///   chosen over `[16G, 2M, 2M, 2M]` at ratio `0.00037`, eliminating quadratic tail rewrites!).
#[cfg(test)]
fn pick_tiered_compaction_window(sizes: &[u64]) -> (usize, usize) {
    pick_tiered_compaction_window_with_fan_in(sizes, MAX_COMPACT_FAN_IN)
}

#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // sliding-window compaction math bounded by sizes.len()
fn pick_tiered_compaction_window_with_fan_in(sizes: &[u64], max_fan_in: usize) -> (usize, usize) {
    let n = sizes.len();
    if n <= 2 {
        return (0, n.saturating_sub(1));
    }
    let fan_in = max_fan_in.clamp(2, MAX_COMPACT_FAN_IN);
    let min_tier_runs = TIER_COMPACT_MIN_RUNS.min(fan_in);
    let max_tier = sizes.iter().map(|&s| size_tier(s)).max().unwrap_or(0);
    // Pass 1 (strict same-tier collapse, `==`).
    let mut best_same_tier: Option<(usize, u8, u128, usize, usize)> = None;
    for target_tier in 0..=max_tier {
        let mut i = 0;
        while i < n {
            if size_tier(sizes[i]) == target_tier {
                let start = i;
                while i < n && size_tier(sizes[i]) == target_tier {
                    i += 1;
                }
                let span_len = i - start;
                if span_len >= min_tier_runs {
                    let win_len = span_len.min(fan_in);
                    let mut sum: u128 = sizes[start..start + win_len]
                        .iter()
                        .map(|&v| u128::from(v))
                        .sum();
                    let consider = |best: &mut Option<(usize, u8, u128, usize, usize)>,
                                    s: usize,
                                    e: usize,
                                    wsum: u128| {
                        let better = match *best {
                            None => true,
                            Some((b_len, b_tier, b_sum, _, _)) => {
                                win_len > b_len
                                    || (win_len == b_len
                                        && (target_tier < b_tier
                                            || (target_tier == b_tier && wsum < b_sum)))
                            }
                        };
                        if better {
                            *best = Some((win_len, target_tier, wsum, s, e));
                        }
                    };
                    consider(&mut best_same_tier, start, start + win_len - 1, sum);
                    for s in (start + 1)..=(i - win_len) {
                        sum = sum - u128::from(sizes[s - 1]) + u128::from(sizes[s + win_len - 1]);
                        consider(&mut best_same_tier, s, s + win_len - 1, sum);
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    if let Some((_, _, _, s, e)) = best_same_tier {
        return (s, e);
    }

    // Pass 2 (Universal Compaction minimum amplification ratio over contiguous windows of len 2..=fan_in):
    // Maximize `other / wsum` (where `other = wsum - wmax`), tie-breaking by smaller `wsum`.
    // Scale down by `>> 3` only if `wsum >= 2^63` so cross-multiplication in `u128` never overflows.
    let mut best: Option<(u128, u128, usize, usize)> = None;
    for s in 0..n {
        let mut wsum = u128::from(sizes[s]);
        let mut wmax = u128::from(sizes[s]);
        let max_e = (s + fan_in).min(n);
        for (e, &sz_u64) in sizes.iter().enumerate().take(max_e).skip(s + 1) {
            let sz = u128::from(sz_u64);
            wsum += sz;
            if sz > wmax {
                wmax = sz;
            }
            let other = wsum - wmax;
            let better = match best {
                None => true,
                Some((bo, bt, _, _)) => {
                    let shift_a = if wsum >= (1u128 << 63) { 3 } else { 0 };
                    let shift_b = if bt >= (1u128 << 63) { 3 } else { 0 };
                    let lhs = (other >> shift_a) * (bt >> shift_b);
                    let rhs = (bo >> shift_b) * (wsum >> shift_a);
                    lhs > rhs || (lhs == rhs && wsum < bt)
                }
            };
            if better {
                best = Some((other, wsum, s, e));
            }
        }
    }
    best.map_or((0, n.saturating_sub(1)), |(_, _, s, e)| (s, e))
}

#[cfg(test)]
fn pick_small_healing_compaction_window(sizes: &[u64]) -> Option<(usize, usize)> {
    pick_small_healing_compaction_window_with_fan_in(sizes, MAX_COMPACT_FAN_IN)
}

/// During healing overlay flushes, only compact contiguous small delta runs (`<= HEALING_SMALL_RUN_MAX_BYTES`)
/// so tiny healing appends never trigger multi-GiB shard rewrites.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // sliding-window compaction math bounded by sizes.len()
fn pick_small_healing_compaction_window_with_fan_in(
    sizes: &[u64],
    max_fan_in: usize,
) -> Option<(usize, usize)> {
    let n = sizes.len();
    let fan_in = max_fan_in.clamp(2, MAX_COMPACT_FAN_IN);
    let min_runs = TIER_COMPACT_MIN_RUNS.min(fan_in);
    let mut best_win: Option<(usize, usize, u64)> = None;
    let mut i = 0;
    while i < n {
        if sizes[i] <= HEALING_SMALL_RUN_MAX_BYTES {
            let start = i;
            while i < n && sizes[i] <= HEALING_SMALL_RUN_MAX_BYTES {
                i += 1;
            }
            let span_len = i - start;
            if span_len >= min_runs {
                let win_len = span_len.min(fan_in);
                let mut sum: u64 = sizes[start..start + win_len].iter().sum();
                if best_win.is_none_or(|(_, _, bsum)| sum < bsum) {
                    best_win = Some((start, start + win_len - 1, sum));
                }
                for s in (start + 1)..=(i - win_len) {
                    sum = sum - sizes[s - 1] + sizes[s + win_len - 1];
                    if best_win.is_none_or(|(_, _, bsum)| sum < bsum) {
                        best_win = Some((s, s + win_len - 1, sum));
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    best_win.map(|(s, e, _)| (s, e))
}

// =============================================================================
// STREAMING BOTTOM-UP SORTED MPT HASHER (ZERO DISK WRITES)
// =============================================================================

#[derive(Debug, Default)]
struct HashStackFrame {
    path: Nibbles,
    branch: BranchNode,
}

#[allow(clippy::large_enum_variant)]
enum HashCenterElem {
    Branch(BranchNode),
    Leaf(Vec<u8>),
}

struct HashCenter {
    path: Nibbles,
    elem: HashCenterElem,
}

fn hash_is_child(key: &Nibbles, parent: &HashStackFrame) -> bool {
    key.count_prefix(&parent.path) == parent.path.len()
}

fn hash_create_parent(current: &HashCenter, next_path: &Nibbles) -> HashStackFrame {
    let prefix = current.path.slice(0, current.path.count_prefix(next_path));
    HashStackFrame {
        path: prefix,
        branch: BranchNode {
            choices: BranchNode::EMPTY_CHOICES,
            value: vec![],
        },
    }
}

struct SubtrieHashScratch {
    buf: Vec<u8>,
    stack: Vec<HashStackFrame>,
}

impl SubtrieHashScratch {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
            stack: Vec::with_capacity(64),
        }
    }
}

fn attach_to_parent(
    current: HashCenter,
    parent: &mut HashStackFrame,
    buf: &mut Vec<u8>,
) -> Result<Node, SyncError> {
    let mut rel = current.path;
    rel.skip_prefix(&parent.path);
    let Some(index) = rel.next() else {
        return Err(SyncError::FileSystem(
            "duplicate or unsorted key in flat staging hash builder".into(),
        ));
    };
    let node: Node = match current.elem {
        HashCenterElem::Branch(branch) => {
            if rel.is_empty() {
                branch.into()
            } else {
                let child_hash = branch.compute_hash_no_alloc(buf, &NativeCrypto);
                ExtensionNode {
                    prefix: rel,
                    child: child_hash.into(),
                }
                .into()
            }
        }
        HashCenterElem::Leaf(value) => LeafNode {
            partial: rel,
            value,
        }
        .into(),
    };
    let node_hash = node.compute_hash_no_alloc(buf, &NativeCrypto);
    let Some(slot) = parent.branch.choices.get_mut(usize::from(index)) else {
        return Err(SyncError::FileSystem(
            "nibble index out of range in flat staging hash builder".into(),
        ));
    };
    *slot = node_hash.into();
    Ok(node)
}

fn hash_sorted_subtrie_stream<I>(iter: &mut I) -> Result<Option<Node>, SyncError>
where
    I: Iterator<Item = Result<(Nibbles, Vec<u8>), SyncError>>,
{
    let mut scratch = SubtrieHashScratch::new();
    hash_sorted_subtrie_stream_with_scratch(iter, &mut scratch)
}

fn hash_sorted_subtrie_stream_with_scratch<I>(
    iter: &mut I,
    scratch: &mut SubtrieHashScratch,
) -> Result<Option<Node>, SyncError>
where
    I: Iterator<Item = Result<(Nibbles, Vec<u8>), SyncError>>,
{
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    let (first_path, first_val) = first?;
    scratch.stack.clear();

    if first_path.is_empty() || first_path.as_ref() == [16] {
        let leaf: Node = LeafNode {
            partial: first_path,
            value: first_val,
        }
        .into();
        return Ok(Some(leaf));
    }

    let mut current_parent = HashStackFrame::default();
    let mut current_node = HashCenter {
        path: first_path,
        elem: HashCenterElem::Leaf(first_val),
    };

    for next_res in iter {
        let (next_path, next_val) = next_res?;

        while !hash_is_child(&next_path, &current_parent) {
            let _ = attach_to_parent(current_node, &mut current_parent, &mut scratch.buf)?;
            let completed = HashCenter {
                path: current_parent.path,
                elem: HashCenterElem::Branch(current_parent.branch),
            };
            current_parent = scratch.stack.pop().ok_or_else(|| {
                SyncError::FileSystem("flat staging hash builder stack underflow".into())
            })?;
            current_node = completed;
        }

        if current_node.path.count_prefix(&current_parent.path)
            == current_node.path.count_prefix(&next_path)
        {
            let _ = attach_to_parent(current_node, &mut current_parent, &mut scratch.buf)?;
        } else {
            let mut new_parent = hash_create_parent(&current_node, &next_path);
            let _ = attach_to_parent(current_node, &mut new_parent, &mut scratch.buf)?;
            scratch.stack.push(current_parent);
            current_parent = new_parent;
        }

        current_node = HashCenter {
            path: next_path,
            elem: HashCenterElem::Leaf(next_val),
        };
    }

    let mut last_node = attach_to_parent(current_node, &mut current_parent, &mut scratch.buf)?;
    while let Some(mut parent_node) = scratch.stack.pop() {
        last_node = attach_to_parent(
            HashCenter {
                path: current_parent.path,
                elem: HashCenterElem::Branch(current_parent.branch),
            },
            &mut parent_node,
            &mut scratch.buf,
        )?;
        current_parent = parent_node;
    }

    let valid_count = current_parent
        .branch
        .choices
        .iter()
        .filter(|c| c.is_valid())
        .count();

    let root_node: Node = if valid_count == 1 {
        let Some((index, child)) = current_parent
            .branch
            .choices
            .into_iter()
            .enumerate()
            .find(|(_, c)| c.is_valid())
        else {
            return Err(SyncError::FileSystem(
                "missing single valid child in hash builder".into(),
            ));
        };
        let nibble = u8::try_from(index).map_err(|_| {
            SyncError::FileSystem("child index out of range in hash builder".into())
        })?;
        match &mut last_node {
            Node::Branch(_) => ExtensionNode {
                prefix: Nibbles::from_hex(vec![nibble]),
                child,
            }
            .into(),
            Node::Extension(ext) => {
                ext.prefix.prepend(nibble);
                last_node
            }
            Node::Leaf(leaf) => {
                leaf.partial.prepend(nibble);
                last_node
            }
        }
    } else {
        current_parent.branch.into()
    };

    Ok(Some(root_node))
}

// =============================================================================
// MANIFEST & SEGMENT FILE I/O + K-WAY MERGE ITERATORS
// =============================================================================

fn account_shard_dir(root: &Path, shard: usize) -> PathBuf {
    root.join("accounts").join(format!("shard_{shard:02x}"))
}

fn storage_shard_dir(root: &Path, shard: usize) -> PathBuf {
    root.join("storage").join(format!("shard_{shard:02x}"))
}

fn seg_path(dir: &Path, file_id: u64) -> PathBuf {
    dir.join(format!("run_{file_id:06}.seg"))
}

fn parse_file_id(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("run_")?.strip_suffix(".seg")?;
    stem.parse().ok()
}

fn cleanup_unreferenced_files(
    dir: &Path,
    active: &HashSet<u64>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), SyncError> {
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let mut entries = fs::read_dir(dir).map_err(|e| io_err(format!("read shard dir: {e}")))?;
    loop {
        if cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        let Some(entry_res) = entries.next() else {
            break;
        };
        let entry = entry_res.map_err(|e| io_err(format!("read shard dir entry: {e}")))?;
        if cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        let p = entry.path();
        if p.extension().is_some_and(|ext| ext == "tmp") {
            let _ = fs::remove_file(&p);
            continue;
        }
        if let Some(fid) = parse_file_id(&p)
            && !active.contains(&fid)
        {
            let _ = fs::remove_file(&p);
        }
    }
    Ok(())
}

#[cfg(test)]
fn load_manifest(root: &Path) -> Result<ManifestLoadOutcome, SyncError> {
    load_manifest_cancellable(root, &tokio_util::sync::CancellationToken::new())
}

fn load_manifest_cancellable(
    root: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ManifestLoadOutcome, SyncError> {
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let path = root.join("manifest.bin");
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ManifestLoadOutcome::Missing),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("open flat staging manifest: {e}")));
        }
        Err(e) => return Ok(ManifestLoadOutcome::Corrupt(e.to_string())),
    };

    let mut r = BufReader::with_capacity(IO_BUF_CAPACITY, file);
    let mut manifest_hasher = Sha256::new();
    let mut read_bytes = |buf: &mut [u8]| -> Result<Option<()>, SyncError> {
        match r.read_exact(buf) {
            Ok(()) => {
                manifest_hasher.update(&*buf);
                Ok(Some(()))
            }
            Err(e) if is_operational_io_error(&e) => {
                Err(io_err(format!("read flat staging manifest: {e}")))
            }
            Err(_) => Ok(None),
        }
    };

    let mut hdr = [0u8; 117];
    if read_bytes(&mut hdr)?.is_none() {
        return Ok(ManifestLoadOutcome::Corrupt("truncated header".into()));
    }
    if &hdr[..8] != MANIFEST_MAGIC {
        return Ok(ManifestLoadOutcome::Corrupt("magic mismatch".into()));
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if ver == MANIFEST_VERSION_V2 {
        return Ok(ManifestLoadOutcome::Corrupt(
            "legacy manifest version 2 lacks persisted segment SHA-256 digests; discarding checkpoint for fresh verified staging".into(),
        ));
    }
    if ver != MANIFEST_VERSION && ver != MANIFEST_VERSION_V3 {
        return Ok(ManifestLoadOutcome::Corrupt(format!(
            "unsupported manifest version {ver}"
        )));
    }
    let genesis_hash = H256::from_slice(&hdr[12..44]);
    let accounts_complete = hdr[44] != 0;
    let pivot_number = u64::from_le_bytes([
        hdr[45], hdr[46], hdr[47], hdr[48], hdr[49], hdr[50], hdr[51], hdr[52],
    ]);
    let pivot_hash = H256::from_slice(&hdr[53..85]);
    let pivot_state_root = H256::from_slice(&hdr[85..117]);

    let mut account_runs: [Vec<ManifestRunRef>; SHARD_COUNT] = Default::default();
    let mut storage_runs: [Vec<ManifestRunRef>; SHARD_COUNT] = Default::default();
    let mut u32_buf = [0u8; 4];
    let mut entry48 = [0u8; 48];

    for runs in &mut account_runs {
        if read_bytes(&mut u32_buf)?.is_none() {
            return Ok(ManifestLoadOutcome::Corrupt("truncated acct count".into()));
        }
        let Ok(n) = usize::try_from(u32::from_le_bytes(u32_buf)) else {
            return Ok(ManifestLoadOutcome::Corrupt("acct count overflow".into()));
        };
        if n > 10_000 {
            return Ok(ManifestLoadOutcome::Corrupt("excessive acct runs".into()));
        }
        runs.reserve(n);
        let mut seen_file_ids: HashSet<u64> = HashSet::with_capacity(n);
        let mut prev_seq: Option<u64> = None;
        for _ in 0..n {
            if read_bytes(&mut entry48)?.is_none() {
                return Ok(ManifestLoadOutcome::Corrupt("truncated acct entry".into()));
            }
            let file_id = u64::from_le_bytes(entry48[0..8].try_into().unwrap_or([0; 8]));
            let seq = u64::from_le_bytes(entry48[8..16].try_into().unwrap_or([0; 8]));
            let content_sha256: [u8; 32] = entry48[16..48].try_into().unwrap_or([0; 32]);
            if !seen_file_ids.insert(file_id) {
                return Ok(ManifestLoadOutcome::Corrupt(
                    "duplicate acct file_id in manifest".into(),
                ));
            }
            if prev_seq.is_some_and(|prev| seq <= prev) {
                return Ok(ManifestLoadOutcome::Corrupt(
                    "non-increasing acct seq order in manifest".into(),
                ));
            }
            prev_seq = Some(seq);
            runs.push(ManifestRunRef {
                file_id,
                seq,
                byte_shard: None,
                content_sha256,
            });
        }
    }
    for runs in &mut storage_runs {
        if read_bytes(&mut u32_buf)?.is_none() {
            return Ok(ManifestLoadOutcome::Corrupt("truncated stor count".into()));
        }
        let Ok(n) = usize::try_from(u32::from_le_bytes(u32_buf)) else {
            return Ok(ManifestLoadOutcome::Corrupt("stor count overflow".into()));
        };
        if n > 10_000 {
            return Ok(ManifestLoadOutcome::Corrupt("excessive stor runs".into()));
        }
        runs.reserve(n);
        let mut seen_file_ids: HashSet<u64> = HashSet::with_capacity(n);
        let mut prev_seq: Option<u64> = None;
        for _ in 0..n {
            if read_bytes(&mut entry48)?.is_none() {
                return Ok(ManifestLoadOutcome::Corrupt("truncated stor entry".into()));
            }
            // Where version 4 has the byte-shard, version 3 goes on with the digest.
            let mut byte_shard = None;
            if ver == MANIFEST_VERSION {
                let mut last = [0u8; 1];
                if read_bytes(&mut last)?.is_none() {
                    return Ok(ManifestLoadOutcome::Corrupt("truncated stor entry".into()));
                }
                byte_shard = entry48.get(16).copied();
                entry48.copy_within(17..48, 16);
                entry48[47] = last[0];
            }
            let file_id = u64::from_le_bytes(entry48[0..8].try_into().unwrap_or([0; 8]));
            let seq = u64::from_le_bytes(entry48[8..16].try_into().unwrap_or([0; 8]));
            let content_sha256: [u8; 32] = entry48[16..48].try_into().unwrap_or([0; 32]);
            if !seen_file_ids.insert(file_id) {
                return Ok(ManifestLoadOutcome::Corrupt(
                    "duplicate stor file_id in manifest".into(),
                ));
            }
            if prev_seq.is_some_and(|prev| seq <= prev) {
                return Ok(ManifestLoadOutcome::Corrupt(
                    "non-increasing stor seq order in manifest".into(),
                ));
            }
            prev_seq = Some(seq);
            runs.push(ManifestRunRef {
                file_id,
                seq,
                byte_shard,
                content_sha256,
            });
        }
    }

    let mut released = Vec::new();
    if ver == MANIFEST_VERSION {
        released = vec![NO_RECORD; V6_SHARD_COUNT];
        for hash in &mut released {
            if read_bytes(hash)?.is_none() {
                return Ok(ManifestLoadOutcome::Corrupt(
                    "truncated release records".into(),
                ));
            }
        }
    }

    let mut u64_buf = [0u8; 8];
    if read_bytes(&mut u64_buf)?.is_none() {
        return Ok(ManifestLoadOutcome::Corrupt(
            "truncated verified count".into(),
        ));
    }
    let Ok(verified_count) = usize::try_from(u64::from_le_bytes(u64_buf)) else {
        return Ok(ManifestLoadOutcome::Corrupt(
            "verified count overflow".into(),
        ));
    };
    let mut verified_storage_roots =
        VerifiedStorageRoots::with_spill_dir(root.join("verified_roots_spill"));
    let mut last_key_per_shard: [Option<H256>; SHARD_COUNT] = [None; SHARD_COUNT];
    let mut pair64 = [0u8; 64];
    for i in 0..verified_count {
        if i & 1023 == 0 && cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        if read_bytes(&mut pair64)?.is_none() {
            return Ok(ManifestLoadOutcome::Corrupt(
                "truncated verified entry".into(),
            ));
        }
        let acct = H256::from_slice(&pair64[..32]);
        let sroot = H256::from_slice(&pair64[32..64]);
        let shard = shard_for_account(acct);
        let strictly_monotonic = last_key_per_shard
            .get(shard)
            .copied()
            .flatten()
            .is_none_or(|prev| acct > prev);
        if strictly_monotonic {
            if let Some(slot) = last_key_per_shard.get_mut(shard) {
                *slot = Some(acct);
            }
            verified_storage_roots
                .try_insert_fresh_sorted(acct, sroot)
                .map_err(|e| io_err(format!("spill verified storage roots on resume: {e}")))?;
        } else {
            verified_storage_roots
                .try_insert(acct, sroot)
                .map_err(|e| io_err(format!("spill verified storage roots on resume: {e}")))?;
        }
    }

    let mut end = [0u8; 8];
    if read_bytes(&mut end)?.is_none() || &end != SEG_END_MAGIC {
        return Ok(ManifestLoadOutcome::Corrupt("footer magic mismatch".into()));
    }
    drop(read_bytes);
    let actual_manifest_sha256: [u8; 32] = manifest_hasher.finalize().into();
    let mut expected_manifest_sha256 = [0u8; 32];
    match r.read_exact(&mut expected_manifest_sha256) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read flat staging manifest sha256: {e}")));
        }
        Err(_) => {
            return Ok(ManifestLoadOutcome::Corrupt(
                "truncated manifest sha256 trailer".into(),
            ));
        }
    }
    let mut trailing = [0u8; 1];
    match r.read(&mut trailing) {
        Ok(0) => {}
        Ok(_) => {
            return Ok(ManifestLoadOutcome::Corrupt(
                "unexpected trailing bytes past manifest footer".into(),
            ));
        }
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("check flat staging manifest EOF: {e}")));
        }
        Err(_) => {
            return Ok(ManifestLoadOutcome::Corrupt(
                "failed reading manifest EOF".into(),
            ));
        }
    }
    if actual_manifest_sha256 != expected_manifest_sha256 {
        return Ok(ManifestLoadOutcome::Corrupt(
            "manifest SHA-256 integrity checksum mismatch".into(),
        ));
    }

    Ok(ManifestLoadOutcome::Loaded(Box::new(LoadedManifest {
        released,
        progress: StagingProgress {
            genesis_hash,
            accounts_complete,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            verified_storage_roots,
        },
        account_runs,
        storage_runs,
    })))
}

fn dedup_keep_last<T>(items: &mut Vec<T>, same_key: impl Fn(&T, &T) -> bool) {
    let len = items.len();
    if len <= 1 {
        return;
    }
    let mut write_idx = 0usize;
    for read_idx in 0..len {
        if let (Some(cur), Some(next)) =
            (items.get(read_idx), items.get(read_idx.saturating_add(1)))
            && same_key(cur, next)
        {
            continue;
        }
        if write_idx != read_idx {
            items.swap(write_idx, read_idx);
        }
        write_idx = write_idx.saturating_add(1);
    }
    items.truncate(write_idx);
}

/// RAII guard that removes a temporary `.seg.tmp` file on drop unless disarmed after rename.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

struct Sha256Writer<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> Sha256Writer<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn into_parts(self) -> (W, [u8; 32]) {
        let digest: [u8; 32] = self.hasher.finalize().into();
        (self.inner, digest)
    }
}

impl<W: Write> Write for Sha256Writer<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        if let Some(written) = buf.get(..n) {
            self.hasher.update(written);
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct Sha256Reader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Sha256Reader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finalize_digest(&self) -> [u8; 32] {
        self.hasher.clone().finalize().into()
    }
}

impl<R: Read> Read for Sha256Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if let Some(read_bytes) = buf.get(..n) {
            self.hasher.update(read_bytes);
        }
        Ok(n)
    }
}

fn verify_streaming_footer_and_digest(
    reader: &mut BufReader<Sha256Reader<File>>,
    expected_records: u64,
    expected_sha256: [u8; 32],
    kind: &str,
) -> Result<(), SyncError> {
    let mut ftr = [0u8; 16];
    reader
        .read_exact(&mut ftr)
        .map_err(|e| io_err(format!("read {kind} compaction footer: {e}")))?;
    if &ftr[8..16] != SEG_END_MAGIC {
        return Err(io_err(format!(
            "corrupt {kind} compaction segment: invalid end magic"
        )));
    }
    let ftr_count = u64::from_le_bytes([
        ftr[0], ftr[1], ftr[2], ftr[3], ftr[4], ftr[5], ftr[6], ftr[7],
    ]);
    if ftr_count != expected_records {
        return Err(io_err(format!(
            "corrupt {kind} compaction segment: record count mismatch (footer={ftr_count}, read={expected_records})"
        )));
    }
    let mut trailing = [0u8; 1];
    let extra = reader
        .read(&mut trailing)
        .map_err(|e| io_err(format!("check {kind} compaction EOF: {e}")))?;
    if extra != 0 {
        return Err(io_err(format!(
            "corrupt {kind} compaction segment: unexpected trailing bytes past footer"
        )));
    }
    let actual = reader.get_ref().finalize_digest();
    if actual != expected_sha256 {
        return Err(io_err(format!(
            "corrupt {kind} compaction segment: SHA-256 content mismatch (possible writeback error or page corruption)"
        )));
    }
    Ok(())
}

fn write_seg_header_with_version(
    w: &mut impl Write,
    magic: &[u8; 8],
    version: u32,
) -> Result<(), SyncError> {
    w.write_all(magic)
        .map_err(|e| io_err(format!("write segment magic: {e}")))?;
    w.write_all(&version.to_le_bytes())
        .map_err(|e| io_err(format!("write segment version: {e}")))?;
    Ok(())
}

fn write_seg_footer(w: &mut impl Write, count: u64) -> Result<(), SyncError> {
    w.write_all(&count.to_le_bytes())
        .map_err(|e| io_err(format!("write segment count: {e}")))?;
    w.write_all(SEG_END_MAGIC)
        .map_err(|e| io_err(format!("write segment end magic: {e}")))?;
    w.flush()
        .map_err(|e| io_err(format!("flush segment file: {e}")))?;
    Ok(())
}

/// Validates framing of an existing segment. Returns `Ok(None)` if structurally corrupt,
/// or `Err` on operational I/O failure (P1-4).
fn validate_seg_framing(
    file: &mut File,
    expected_magic: &[u8; 8],
) -> Result<Option<(u32, u64, u64, u64)>, SyncError> {
    let file_len = file
        .metadata()
        .map_err(|e| io_err(format!("stat segment: {e}")))?
        .len();
    if file_len < SEG_HEADER_LEN.saturating_add(SEG_FOOTER_LEN) {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| io_err(format!("seek header: {e}")))?;
    let mut hdr = [0u8; 12];
    match file.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read header: {e}")));
        }
        Err(_) => return Ok(None),
    }
    if &hdr[..8] != expected_magic {
        return Ok(None);
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let valid_ver = if expected_magic == STORAGE_SEG_MAGIC {
        ver == STORAGE_SEG_VERSION_V2 || ver == STORAGE_SEG_VERSION_V3
    } else {
        ver == ACCOUNT_SEG_VERSION_V2 || ver == ACCOUNT_SEG_VERSION_V3
    };
    if !valid_ver {
        return Ok(None);
    }
    let footer_offset = i64::try_from(SEG_FOOTER_LEN)
        .ok()
        .and_then(i64::checked_neg)
        .ok_or_else(|| io_err("invalid footer length"))?;
    file.seek(SeekFrom::End(footer_offset))
        .map_err(|e| io_err(format!("seek footer: {e}")))?;
    let mut ftr = [0u8; 16];
    match file.read_exact(&mut ftr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read footer: {e}")));
        }
        Err(_) => return Ok(None),
    }
    if &ftr[8..16] != SEG_END_MAGIC {
        return Ok(None);
    }
    let count = u64::from_le_bytes([
        ftr[0], ftr[1], ftr[2], ftr[3], ftr[4], ftr[5], ftr[6], ftr[7],
    ]);
    let data_end = file_len.saturating_sub(SEG_FOOTER_LEN);
    Ok(Some((ver, count, data_end, file_len)))
}

fn write_account_run_file(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: impl Iterator<Item = (H256, Option<AccountState>)>,
) -> Result<AccountRunMeta, SyncError> {
    let mut wrapped = entries.map(Ok);
    write_account_run_file_fallible_opt(dir, file_id, seq, &mut wrapped)?
        .ok_or_else(|| io_err("attempted to write empty account run"))
}

fn write_account_run_file_fallible_opt(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: &mut dyn Iterator<Item = Result<(H256, Option<AccountState>), SyncError>>,
) -> Result<Option<AccountRunMeta>, SyncError> {
    let tmp_path = dir.join(format!("run_{file_id:06}.seg.tmp"));
    let final_path = seg_path(dir, file_id);
    // Declared BEFORE `file`/`w` so any early error drops/closes `w` before unlinking `tmp_path`.
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
    let file = File::create(&tmp_path).map_err(|e| io_err(format!("create account seg: {e}")))?;
    let mut w = BufWriter::with_capacity(WRITE_IO_BUF_CAPACITY, Sha256Writer::new(file));
    write_seg_header_with_version(&mut w, ACCOUNT_SEG_MAGIC, ACCOUNT_SEG_VERSION_V3)?;

    let mut offset: u64 = SEG_HEADER_LEN;
    let mut count: u64 = 0;
    let mut min_key = H256::repeat_byte(0xff);
    let mut max_key = H256::zero();
    let mut sparse_index = Vec::new();
    let mut rec_buf = Vec::with_capacity(MAX_ACCOUNT_V3_RECORD_LEN);

    for item in entries {
        let (key, state_opt) = item?;
        if count == 0 {
            min_key = key;
        }
        max_key = key;
        if count.is_multiple_of(u64::try_from(ACCOUNT_SPARSE_INDEX_STRIDE).unwrap_or(1)) {
            sparse_index.push((key, offset));
        }
        encode_account_record(&mut rec_buf, key, state_opt.as_ref());
        w.write_all(&rec_buf)
            .map_err(|e| io_err(format!("write account rec: {e}")))?;
        offset = offset.saturating_add(u64::try_from(rec_buf.len()).unwrap_or(u64::MAX));
        count = count.saturating_add(1);
    }

    if count == 0 {
        return Ok(None);
    }

    write_seg_footer(&mut w, count)?;
    let hw = w
        .into_inner()
        .map_err(|e| io_err(format!("flush account seg: {}", e.error())))?;
    let (file, content_sha256) = hw.into_parts();
    fs::rename(&tmp_path, &final_path).map_err(|e| io_err(format!("rename account seg: {e}")))?;
    tmp_guard.disarm();
    let size_bytes = offset.saturating_add(SEG_FOOTER_LEN);

    Ok(Some(AccountRunMeta {
        file_id,
        seq,
        path: final_path,
        size_bytes,
        min_key,
        max_key,
        sparse_index: sparse_index.into(),
        content_sha256,
        pending_sync_file: Some(Arc::new(PendingSyncFile::new_unleased(file))),
    }))
}

/// Most accounts have no code, no storage, and a nonce and a balance of a few bytes, so a record leaves
/// out what is empty and all leading zeros. Every account has exactly one encoding.
fn encode_account_record(out: &mut Vec<u8>, key: H256, state: Option<&AccountState>) {
    out.clear();
    let Some(state) = state else {
        out.push(0);
        out.extend_from_slice(&key.0);
        return;
    };
    let nonce = state.nonce.to_be_bytes();
    let nonce = trim_leading_zeros(&nonce);
    let balance = state.balance.to_big_endian();
    let balance = trim_leading_zeros(&balance);
    let has_storage = state.storage_root != *EMPTY_TRIE_HASH;
    let has_code = state.code_hash != *EMPTY_KECCAK_HASH;
    let mut tag = ACCOUNT_V3_LIVE_BIT | (u8::try_from(nonce.len()).unwrap_or(8) << 4);
    if has_storage {
        tag |= ACCOUNT_V3_STORAGE_BIT;
    }
    if has_code {
        tag |= ACCOUNT_V3_CODE_BIT;
    }
    out.push(tag);
    out.extend_from_slice(&key.0);
    out.push(u8::try_from(balance.len()).unwrap_or(32));
    out.extend_from_slice(nonce);
    out.extend_from_slice(balance);
    if has_storage {
        out.extend_from_slice(&state.storage_root.0);
    }
    if has_code {
        out.extend_from_slice(&state.code_hash.0);
    }
}

fn trim_leading_zeros(bytes: &[u8]) -> &[u8] {
    let zeros = bytes.iter().take_while(|&&b| b == 0).count();
    bytes.get(zeros..).unwrap_or_default()
}

/// Distinguishes structural segment corruption from operational OS I/O errors (P1-3).
enum SegReadError {
    Corrupt(String),
    Io(std::io::Error),
}

impl From<SegReadError> for SyncError {
    fn from(err: SegReadError) -> Self {
        match err {
            SegReadError::Corrupt(msg) => io_err(msg),
            SegReadError::Io(e) => io_err(format!("segment I/O error: {e}")),
        }
    }
}

fn read_account_record_checked(
    reader: &mut impl BufRead,
    pos: &mut u64,
    data_end: u64,
) -> Result<Option<(H256, Option<AccountState>)>, SegReadError> {
    if *pos >= data_end {
        return Ok(None);
    }
    if data_end.saturating_sub(*pos) < 33 {
        return Err(SegReadError::Corrupt(
            "truncated account record header".into(),
        ));
    }
    let mut head = [0u8; 33];
    reader.read_exact(&mut head).map_err(|e| {
        if is_operational_io_error(&e) {
            SegReadError::Io(e)
        } else {
            SegReadError::Corrupt(format!("account header read: {e}"))
        }
    })?;
    *pos = pos.saturating_add(33);
    let key = H256::from_slice(&head[1..33]);
    match head[0] {
        0 => Ok(Some((key, None))),
        1 => {
            if data_end.saturating_sub(*pos) < 104 {
                return Err(SegReadError::Corrupt(
                    "truncated account record body".into(),
                ));
            }
            let mut body = [0u8; 104];
            reader.read_exact(&mut body).map_err(|e| {
                if is_operational_io_error(&e) {
                    SegReadError::Io(e)
                } else {
                    SegReadError::Corrupt(format!("account body read: {e}"))
                }
            })?;
            *pos = pos.saturating_add(104);
            let nonce = u64::from_be_bytes([
                body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
            ]);
            let balance = U256::from_big_endian(&body[8..40]);
            let storage_root = H256::from_slice(&body[40..72]);
            let code_hash = H256::from_slice(&body[72..104]);
            Ok(Some((
                key,
                Some(AccountState {
                    nonce,
                    balance,
                    storage_root,
                    code_hash,
                }),
            )))
        }
        tag => {
            read_account_v3_body(reader, pos, data_end, tag).map(|state| Some((key, Some(state))))
        }
    }
}

fn read_segment_bytes(
    reader: &mut impl BufRead,
    pos: &mut u64,
    data_end: u64,
    buf: &mut [u8],
) -> Result<(), SegReadError> {
    let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    if data_end.saturating_sub(*pos) < len {
        return Err(SegReadError::Corrupt(
            "truncated account record body".into(),
        ));
    }
    reader
        .read_exact(buf)
        .map_err(|e| map_seg_read_err("account body read", e))?;
    *pos = pos.saturating_add(len);
    Ok(())
}

/// Reads an integer of `len` bytes, which may not begin with a zero, into the end of the zeroed `buf`.
fn read_trimmed_integer(
    reader: &mut impl BufRead,
    pos: &mut u64,
    data_end: u64,
    buf: &mut [u8],
    len: usize,
) -> Result<(), SegReadError> {
    let bytes = buf
        .len()
        .checked_sub(len)
        .and_then(|start| buf.get_mut(start..))
        .ok_or_else(|| SegReadError::Corrupt(format!("invalid integer length {len}")))?;
    read_segment_bytes(reader, pos, data_end, bytes)?;
    if bytes.first() == Some(&0) {
        return Err(SegReadError::Corrupt(
            "leading zero in an integer of an account record".into(),
        ));
    }
    Ok(())
}

/// What follows the tag and the key of a live account of an [`ACCOUNT_SEG_VERSION_V3`] segment.
fn read_account_v3_body(
    reader: &mut impl BufRead,
    pos: &mut u64,
    data_end: u64,
    tag: u8,
) -> Result<AccountState, SegReadError> {
    let nonce_len = usize::from(tag >> 4);
    if tag & ACCOUNT_V3_LIVE_BIT == 0 || tag & ACCOUNT_V3_RESERVED_BIT != 0 || nonce_len > 8 {
        return Err(SegReadError::Corrupt(format!(
            "invalid account record tag 0x{tag:02x}"
        )));
    }
    let mut balance_len = [0u8; 1];
    let mut nonce = [0u8; 8];
    let mut balance = [0u8; 32];
    read_segment_bytes(reader, pos, data_end, &mut balance_len)?;
    read_trimmed_integer(reader, pos, data_end, &mut nonce, nonce_len)?;
    let balance_len = usize::from(balance_len[0]);
    read_trimmed_integer(reader, pos, data_end, &mut balance, balance_len)?;
    let mut storage_root = *EMPTY_TRIE_HASH;
    if tag & ACCOUNT_V3_STORAGE_BIT != 0 {
        read_segment_bytes(reader, pos, data_end, &mut storage_root.0)?;
        if storage_root == *EMPTY_TRIE_HASH {
            return Err(SegReadError::Corrupt("explicit empty storage root".into()));
        }
    }
    let mut code_hash = *EMPTY_KECCAK_HASH;
    if tag & ACCOUNT_V3_CODE_BIT != 0 {
        read_segment_bytes(reader, pos, data_end, &mut code_hash.0)?;
        if code_hash == *EMPTY_KECCAK_HASH {
            return Err(SegReadError::Corrupt("explicit empty code hash".into()));
        }
    }
    Ok(AccountState {
        nonce: u64::from_be_bytes(nonce),
        balance: U256::from_big_endian(&balance),
        storage_root,
        code_hash,
    })
}

fn read_account_record(
    reader: &mut impl BufRead,
    pos: &mut u64,
    data_end: u64,
) -> Result<Option<(H256, Option<AccountState>)>, SyncError> {
    read_account_record_checked(reader, pos, data_end).map_err(SyncError::from)
}

fn index_account_run_file(
    path: &Path,
    file_id: u64,
    seq: u64,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<AccountRunMeta>, SyncError> {
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("open account seg: {e}")));
        }
        Err(_) => return Ok(None),
    };
    let Some((_ver, expected_count, data_end, size_bytes)) =
        validate_seg_framing(&mut file, ACCOUNT_SEG_MAGIC)?
    else {
        return Ok(None);
    };
    if expected_count == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| io_err(format!("seek account start: {e}")))?;
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, Sha256Reader::new(file));
    let mut hdr = [0u8; 12];
    match reader.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read account seg header: {e}")));
        }
        Err(_) => return Ok(None),
    }
    let mut pos = SEG_HEADER_LEN;
    let mut count = 0u64;
    let mut min_key = H256::repeat_byte(0xff);
    let mut max_key = H256::zero();
    let mut prev_key: Option<H256> = None;
    let mut sparse_index = Vec::new();

    while pos < data_end {
        if count & 4095 == 0 && cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        let rec_offset = pos;
        let rec = match read_account_record_checked(&mut reader, &mut pos, data_end) {
            Ok(r) => r,
            Err(SegReadError::Corrupt(_)) => return Ok(None),
            Err(SegReadError::Io(e)) => return Err(io_err(format!("read account seg: {e}"))),
        };
        let Some((key, _)) = rec else {
            break;
        };
        // P2-2: Reject non-strictly-increasing keys so corrupt checkpoints rebuild cleanly.
        if prev_key.is_some_and(|prev| key <= prev) {
            return Ok(None);
        }
        prev_key = Some(key);
        if count == 0 {
            min_key = key;
        }
        max_key = key;
        if count.is_multiple_of(u64::try_from(ACCOUNT_SPARSE_INDEX_STRIDE).unwrap_or(1)) {
            sparse_index.push((key, rec_offset));
        }
        count = count.saturating_add(1);
    }
    if count != expected_count || pos != data_end {
        return Ok(None);
    }
    let mut ftr = [0u8; 16];
    match reader.read_exact(&mut ftr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read account seg footer: {e}")));
        }
        Err(_) => return Ok(None),
    }
    if &ftr[8..16] != SEG_END_MAGIC {
        return Ok(None);
    }
    let mut trailing = [0u8; 1];
    match reader.read(&mut trailing) {
        Ok(0) => {}
        Ok(_) => return Ok(None),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("check account seg EOF: {e}")));
        }
        Err(_) => return Ok(None),
    }
    let content_sha256 = reader.get_ref().finalize_digest();
    Ok(Some(AccountRunMeta {
        file_id,
        seq,
        path: path.to_path_buf(),
        size_bytes,
        min_key,
        max_key,
        sparse_index: sparse_index.into(),
        content_sha256,
        pending_sync_file: None,
    }))
}

fn seek_offset_for_account(index: &[(H256, u64)], target: H256) -> u64 {
    let idx = index.partition_point(|(k, _)| *k <= target);
    let slot = idx.saturating_sub(1);
    index.get(slot).map_or(SEG_HEADER_LEN, |(_, off)| *off)
}

#[inline]
#[allow(clippy::indexing_slicing)] // hot 32-byte minimal BE encoder: first_nz <= 32, len = 32 - first_nz
fn encode_u256_minimal_be(val: U256, out: &mut [u8; 32]) -> usize {
    if val.is_zero() {
        return 0;
    }
    let full = val.to_big_endian();
    let first_nz = full.iter().position(|&b| b != 0).unwrap_or(32);
    let len = 32usize.saturating_sub(first_nz);
    out[..len].copy_from_slice(&full[first_nz..]);
    len
}

fn write_storage_run_file(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: impl Iterator<Item = (H256, H256, Option<U256>)>,
) -> Result<StorageRunMeta, SyncError> {
    let mut wrapped = entries.map(Ok);
    write_storage_run_file_fallible_opt(dir, file_id, seq, &mut wrapped)?
        .ok_or_else(|| io_err("attempted to write empty storage run"))
}

#[inline]
fn decode_u256_minimal_be_checked(bytes: &[u8]) -> Result<U256, SegReadError> {
    // P2-8: Reject non-canonical minimal big-endian encodings (empty slice or leading zero byte,
    // which includes `vlen=1, [0x00]` masquerading as live `Some(U256::zero())` instead of a
    // `vlen=0` tombstone).
    if bytes.first().is_none_or(|&b| b == 0) {
        return Err(SegReadError::Corrupt(
            "non-canonical leading zero in storage value".into(),
        ));
    }
    if bytes.len() <= 8 {
        let mut buf = [0u8; 8];
        if let Some(dst) = buf.get_mut(8usize.saturating_sub(bytes.len())..) {
            dst.copy_from_slice(bytes);
        }
        return Ok(U256::from(u64::from_be_bytes(buf)));
    }
    Ok(U256::from_big_endian(bytes))
}

fn write_storage_run_file_fallible_opt(
    dir: &Path,
    file_id: u64,
    seq: u64,
    entries: &mut dyn Iterator<Item = Result<(H256, H256, Option<U256>), SyncError>>,
) -> Result<Option<StorageRunMeta>, SyncError> {
    let tmp_path = dir.join(format!("run_{file_id:06}.seg.tmp"));
    let final_path = seg_path(dir, file_id);
    // Declared BEFORE `file`/`w` so any early error drops/closes `w` before unlinking `tmp_path`.
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
    let file = File::create(&tmp_path).map_err(|e| io_err(format!("create storage seg: {e}")))?;
    let mut w = BufWriter::with_capacity(WRITE_IO_BUF_CAPACITY, Sha256Writer::new(file));
    write_seg_header_with_version(&mut w, STORAGE_SEG_MAGIC, STORAGE_SEG_VERSION_V3)?;

    let mut offset: u64 = SEG_HEADER_LEN;
    let mut count: u64 = 0;
    let mut min_account = H256::repeat_byte(0xff);
    let mut max_account = H256::zero();
    let mut prev_account: Option<H256> = None;
    let mut last_bloom_account: Option<H256> = None;
    let mut distinct_accounts: usize = 0;
    let mut account_bloom: Option<AccountBloom> = Some(AccountBloom::new());
    let mut sparse_index = Vec::new();
    let mut val_buf = [0u8; 32];
    let mut rec_buf = [0u8; 97];

    for item in entries {
        let (acct, slot, val_opt) = item?;
        if count == 0 {
            min_account = acct;
        }
        max_account = acct;
        if last_bloom_account != Some(acct) {
            last_bloom_account = Some(acct);
            distinct_accounts = distinct_accounts.saturating_add(1);
            if distinct_accounts > ACCOUNT_BLOOM_MAX_DISTINCT_ACCOUNTS {
                account_bloom = None;
            } else if let Some(bloom) = account_bloom.as_mut() {
                bloom.insert(acct);
            }
        }
        let is_sparse_boundary =
            count.is_multiple_of(u64::try_from(STORAGE_SPARSE_INDEX_STRIDE).unwrap_or(1));
        if is_sparse_boundary {
            sparse_index.push((acct, slot, offset));
        }
        let vlen = match val_opt {
            Some(v) => encode_u256_minimal_be(v, &mut val_buf),
            None => 0,
        };
        let vlen_u8 = u8::try_from(vlen).unwrap_or(32);
        let vlen_u64 = u64::from(vlen_u8);
        // Compact v3 account-prefix elision: omit the 32-byte `account_hash` for consecutive slots
        // of the same contract, while ALWAYS emitting full 32-byte `account_hash` at every sparse
        // index boundary and at the first slot of every contract so random seeks are self-contained.
        let same_account = !is_sparse_boundary && prev_account == Some(acct);
        if same_account {
            rec_buf[0] = STORAGE_V3_SAME_ACCOUNT_BIT | vlen_u8;
            rec_buf[1..33].copy_from_slice(&slot.0);
            let total_len = 33usize.saturating_add(vlen);
            if let (Some(dst), Some(src)) = (rec_buf.get_mut(33..total_len), val_buf.get(..vlen)) {
                dst.copy_from_slice(src);
            }
            if let Some(rec_slice) = rec_buf.get(..total_len) {
                w.write_all(rec_slice)
                    .map_err(|e| io_err(format!("write storage compact rec: {e}")))?;
            }
            offset = offset.saturating_add(33).saturating_add(vlen_u64);
        } else {
            rec_buf[0] = vlen_u8;
            rec_buf[1..33].copy_from_slice(&acct.0);
            rec_buf[33..65].copy_from_slice(&slot.0);
            let total_len = 65usize.saturating_add(vlen);
            if let (Some(dst), Some(src)) = (rec_buf.get_mut(65..total_len), val_buf.get(..vlen)) {
                dst.copy_from_slice(src);
            }
            if let Some(rec_slice) = rec_buf.get(..total_len) {
                w.write_all(rec_slice)
                    .map_err(|e| io_err(format!("write storage full rec: {e}")))?;
            }
            offset = offset.saturating_add(65).saturating_add(vlen_u64);
            prev_account = Some(acct);
        }
        count = count.saturating_add(1);
    }

    if count == 0 {
        return Ok(None);
    }

    write_seg_footer(&mut w, count)?;
    let hw = w
        .into_inner()
        .map_err(|e| io_err(format!("flush storage seg: {}", e.error())))?;
    let (file, content_sha256) = hw.into_parts();
    fs::rename(&tmp_path, &final_path).map_err(|e| io_err(format!("rename storage seg: {e}")))?;
    tmp_guard.disarm();
    let size_bytes = offset.saturating_add(SEG_FOOTER_LEN);

    Ok(Some(StorageRunMeta {
        file_id,
        seq,
        path: final_path,
        size_bytes,
        compact_v3: true,
        min_account,
        max_account,
        sparse_index: sparse_index.into(),
        account_bloom: account_bloom.map(Arc::new),
        content_sha256,
        pending_sync_file: Some(Arc::new(PendingSyncFile::new_unleased(file))),
        built: None,
    }))
}

/// Splits the files of an older version, which could have accounts of several byte-shards.
///
/// Returns the files that this replaces. The committed manifest still names them, so they have to stay
/// until the next one is written.
fn split_runs_by_byte_shard(
    shard: &mut StorageShard,
    dir: &Path,
) -> Result<Vec<PathBuf>, SyncError> {
    if !shard.runs.iter().any(StorageRunMeta::spans_byte_shards) {
        return Ok(Vec::new());
    }
    let mut replaced = Vec::new();
    let mut runs = Vec::new();
    for run in std::mem::take(&mut shard.runs) {
        if !run.spans_byte_shards() {
            runs.push(run);
            continue;
        }
        let mut entries =
            StorageMergeIter::from_runs_for_compaction(std::slice::from_ref(&run), true)?;
        let parts = write_storage_runs_by_byte(dir, || Ok(shard.next_run_ids()), &mut entries)?;
        entries.verify_all_compaction_inputs()?;
        for mut part in parts {
            if let Some(file) = part.pending_sync_file.take() {
                file.sync_data()
                    .map_err(|e| io_err(format!("sync split storage run: {e}")))?;
            }
            runs.push(part);
        }
        replaced.push(run.path);
    }
    // The parts of a file are as old as it was, compared with the files around it.
    for run in &mut runs {
        run.seq = shard.next_seq;
        shard.next_seq = shard.next_seq.saturating_add(1);
    }
    shard.runs = runs;
    Ok(replaced)
}

/// Splits sorted slots into one file per byte-shard. All but the last are synced and closed.
fn write_storage_runs_by_byte(
    dir: &Path,
    mut next_ids: impl FnMut() -> Result<(u64, u64), SyncError>,
    entries: &mut dyn Iterator<Item = Result<(H256, H256, Option<U256>), SyncError>>,
) -> Result<Vec<StorageRunMeta>, SyncError> {
    let mut runs: Vec<StorageRunMeta> = Vec::new();
    let mut next_part = None;
    loop {
        let first = match next_part.take().or_else(|| entries.next()) {
            None => return Ok(runs),
            Some(first) => first,
        };
        // Callers reserve a descriptor for one new file only.
        if let Some(file) = runs.last_mut().and_then(|run| run.pending_sync_file.take())
            && let Err(err) = file.sync_data()
        {
            for run in runs {
                let _ = fs::remove_file(&run.path);
            }
            return Err(io_err(format!("sync storage run: {err}")));
        }
        let written = first.and_then(|first| {
            let byte_shard = first.0.0[0];
            let mut part =
                std::iter::once(Ok(first)).chain(std::iter::from_fn(|| match entries.next()? {
                    Ok(entry) if entry.0.0[0] != byte_shard => {
                        next_part = Some(Ok(entry));
                        None
                    }
                    entry => Some(entry),
                }));
            let (file_id, seq) = next_ids()?;
            write_storage_run_file_fallible_opt(dir, file_id, seq, &mut part)
        });
        match written {
            Ok(run) => runs.extend(run),
            Err(err) => {
                for run in runs {
                    let _ = fs::remove_file(&run.path);
                }
                return Err(err);
            }
        }
    }
}

fn map_seg_read_err(ctx: &'static str, e: std::io::Error) -> SegReadError {
    if is_operational_io_error(&e) {
        SegReadError::Io(e)
    } else {
        SegReadError::Corrupt(format!("{ctx}: {e}"))
    }
}

fn read_storage_record_checked(
    reader: &mut impl BufRead,
    pos: &mut u64,
    data_end: u64,
    compact_v3: bool,
    prev_account: &mut Option<H256>,
) -> Result<Option<(H256, H256, Option<U256>)>, SegReadError> {
    if *pos >= data_end {
        return Ok(None);
    }
    let remaining = data_end.saturating_sub(*pos);

    // Zero-copy fast path directly from `BufReader`'s internal buffer (~99.5%+ of all records).
    let buf = reader
        .fill_buf()
        .map_err(|e| map_seg_read_err("storage fill_buf", e))?;
    if compact_v3 {
        if let Some(&tag) = buf.first() {
            if (tag & STORAGE_V3_RESERVED_BIT) != 0 {
                return Err(SegReadError::Corrupt(format!(
                    "invalid storage v3 tag 0x{tag:02x}"
                )));
            }
            let same_acct = (tag & STORAGE_V3_SAME_ACCOUNT_BIT) != 0;
            let vlen_u8 = tag & STORAGE_V3_VLEN_MASK;
            let vlen = usize::from(vlen_u8);
            if vlen > 32 {
                return Err(SegReadError::Corrupt(format!(
                    "invalid storage value length {vlen}"
                )));
            }
            let rec_len = if same_acct {
                33usize.saturating_add(vlen)
            } else {
                65usize.saturating_add(vlen)
            };
            let rec_len_u64 = u64::try_from(rec_len).unwrap_or(u64::MAX);
            if remaining < rec_len_u64 {
                return Err(SegReadError::Corrupt("truncated storage v3 record".into()));
            }
            if let Some(rec_slice) = buf.get(..rec_len) {
                let (acct, slot, val) = if same_acct {
                    let Some(prev) = *prev_account else {
                        return Err(SegReadError::Corrupt(
                            "storage v3 same-account record without prior account".into(),
                        ));
                    };
                    let slot = H256::from_slice(
                        rec_slice
                            .get(1..33)
                            .ok_or_else(|| SegReadError::Corrupt("short v3 slot".into()))?,
                    );
                    let val = if vlen == 0 {
                        None
                    } else {
                        let val_slice = rec_slice
                            .get(33..rec_len)
                            .ok_or_else(|| SegReadError::Corrupt("short v3 val".into()))?;
                        Some(decode_u256_minimal_be_checked(val_slice)?)
                    };
                    (prev, slot, val)
                } else {
                    let acct = H256::from_slice(
                        rec_slice
                            .get(1..33)
                            .ok_or_else(|| SegReadError::Corrupt("short v3 acct".into()))?,
                    );
                    let slot = H256::from_slice(
                        rec_slice
                            .get(33..65)
                            .ok_or_else(|| SegReadError::Corrupt("short v3 slot".into()))?,
                    );
                    let val = if vlen == 0 {
                        None
                    } else {
                        let val_slice = rec_slice
                            .get(65..rec_len)
                            .ok_or_else(|| SegReadError::Corrupt("short v3 val".into()))?;
                        Some(decode_u256_minimal_be_checked(val_slice)?)
                    };
                    *prev_account = Some(acct);
                    (acct, slot, val)
                };
                reader.consume(rec_len);
                *pos = pos.saturating_add(rec_len_u64);
                return Ok(Some((acct, slot, val)));
            }
        }
        // Slow path straddling `BufReader` boundary.
        let mut tag_b = [0u8; 1];
        reader
            .read_exact(&mut tag_b)
            .map_err(|e| map_seg_read_err("storage v3 tag read", e))?;
        let tag = tag_b[0];
        if (tag & STORAGE_V3_RESERVED_BIT) != 0 {
            return Err(SegReadError::Corrupt(format!(
                "invalid storage v3 tag 0x{tag:02x}"
            )));
        }
        let same_acct = (tag & STORAGE_V3_SAME_ACCOUNT_BIT) != 0;
        let vlen_u8 = tag & STORAGE_V3_VLEN_MASK;
        let vlen = usize::from(vlen_u8);
        if vlen > 32 {
            return Err(SegReadError::Corrupt(format!(
                "invalid storage value length {vlen}"
            )));
        }
        let rec_len = if same_acct {
            33usize.saturating_add(vlen)
        } else {
            65usize.saturating_add(vlen)
        };
        let rec_len_u64 = u64::try_from(rec_len).unwrap_or(u64::MAX);
        if remaining < rec_len_u64 {
            return Err(SegReadError::Corrupt("truncated storage v3 record".into()));
        }
        let body_len = rec_len.saturating_sub(1);
        let mut rest = [0u8; 96];
        let body_slice = rest
            .get_mut(..body_len)
            .ok_or_else(|| SegReadError::Corrupt("invalid storage v3 body length".into()))?;
        reader
            .read_exact(body_slice)
            .map_err(|e| map_seg_read_err("storage v3 body read", e))?;
        *pos = pos.saturating_add(rec_len_u64);
        if same_acct {
            let Some(prev) = *prev_account else {
                return Err(SegReadError::Corrupt(
                    "storage v3 same-account record without prior account".into(),
                ));
            };
            let slot = H256::from_slice(
                body_slice
                    .get(..32)
                    .ok_or_else(|| SegReadError::Corrupt("short v3 body slot".into()))?,
            );
            let val = if vlen == 0 {
                None
            } else {
                let val_slice = body_slice
                    .get(32..body_len)
                    .ok_or_else(|| SegReadError::Corrupt("short v3 body val".into()))?;
                Some(decode_u256_minimal_be_checked(val_slice)?)
            };
            Ok(Some((prev, slot, val)))
        } else {
            let acct = H256::from_slice(
                body_slice
                    .get(..32)
                    .ok_or_else(|| SegReadError::Corrupt("short v3 body acct".into()))?,
            );
            let slot = H256::from_slice(
                body_slice
                    .get(32..64)
                    .ok_or_else(|| SegReadError::Corrupt("short v3 body slot".into()))?,
            );
            let val = if vlen == 0 {
                None
            } else {
                let val_slice = body_slice
                    .get(64..body_len)
                    .ok_or_else(|| SegReadError::Corrupt("short v3 body val".into()))?;
                Some(decode_u256_minimal_be_checked(val_slice)?)
            };
            *prev_account = Some(acct);
            Ok(Some((acct, slot, val)))
        }
    } else {
        // Legacy v2 reader (`[32B acct][32B slot][1B vlen][vlen B val]`).
        if remaining < 65 {
            return Err(SegReadError::Corrupt(
                "truncated storage record header".into(),
            ));
        }
        if let Some(&vlen_u8) = buf.get(64) {
            let vlen = usize::from(vlen_u8);
            if vlen > 32 {
                return Err(SegReadError::Corrupt(format!(
                    "invalid storage value length {vlen}"
                )));
            }
            let rec_len = 65usize.saturating_add(vlen);
            let rec_len_u64 = u64::try_from(rec_len).unwrap_or(u64::MAX);
            if remaining < rec_len_u64 {
                return Err(SegReadError::Corrupt(
                    "truncated storage record value".into(),
                ));
            }
            if let Some(rec_slice) = buf.get(..rec_len) {
                let acct = H256::from_slice(
                    rec_slice
                        .get(..32)
                        .ok_or_else(|| SegReadError::Corrupt("short v2 acct".into()))?,
                );
                let slot = H256::from_slice(
                    rec_slice
                        .get(32..64)
                        .ok_or_else(|| SegReadError::Corrupt("short v2 slot".into()))?,
                );
                let val = if vlen == 0 {
                    None
                } else {
                    let val_slice = rec_slice
                        .get(65..rec_len)
                        .ok_or_else(|| SegReadError::Corrupt("short v2 val".into()))?;
                    Some(decode_u256_minimal_be_checked(val_slice)?)
                };
                reader.consume(rec_len);
                *pos = pos.saturating_add(rec_len_u64);
                *prev_account = Some(acct);
                return Ok(Some((acct, slot, val)));
            }
        }
        let mut head = [0u8; 65];
        reader
            .read_exact(&mut head)
            .map_err(|e| map_seg_read_err("storage rec head read", e))?;
        *pos = pos.saturating_add(65);
        let acct = H256::from_slice(&head[..32]);
        let slot = H256::from_slice(&head[32..64]);
        let vlen_u8 = head[64];
        let vlen = usize::from(vlen_u8);
        if vlen > 32 {
            return Err(SegReadError::Corrupt(format!(
                "invalid storage value length {vlen}"
            )));
        }
        *prev_account = Some(acct);
        if vlen == 0 {
            return Ok(Some((acct, slot, None)));
        }
        let vlen_u64 = u64::from(vlen_u8);
        if data_end.saturating_sub(*pos) < vlen_u64 {
            return Err(SegReadError::Corrupt(
                "truncated storage record value".into(),
            ));
        }
        let mut vbuf = [0u8; 32];
        let Some(val_slice) = vbuf.get_mut(..vlen) else {
            return Err(SegReadError::Corrupt(format!(
                "invalid storage value length {vlen}"
            )));
        };
        reader
            .read_exact(val_slice)
            .map_err(|e| map_seg_read_err("storage rec val read", e))?;
        *pos = pos.saturating_add(vlen_u64);
        Ok(Some((
            acct,
            slot,
            Some(decode_u256_minimal_be_checked(val_slice)?),
        )))
    }
}

#[inline]
fn read_storage_record(
    reader: &mut impl BufRead,
    pos: &mut u64,
    data_end: u64,
    compact_v3: bool,
    prev_account: &mut Option<H256>,
) -> Result<Option<(H256, H256, Option<U256>)>, SyncError> {
    read_storage_record_checked(reader, pos, data_end, compact_v3, prev_account)
        .map_err(SyncError::from)
}

fn index_storage_run_file(
    path: &Path,
    file_id: u64,
    seq: u64,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<StorageRunMeta>, SyncError> {
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("open storage seg: {e}")));
        }
        Err(_) => return Ok(None),
    };
    let Some((ver, expected_count, data_end, size_bytes)) =
        validate_seg_framing(&mut file, STORAGE_SEG_MAGIC)?
    else {
        return Ok(None);
    };
    let compact_v3 = ver == STORAGE_SEG_VERSION_V3;
    if expected_count == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| io_err(format!("seek storage start: {e}")))?;
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, Sha256Reader::new(file));
    let mut hdr = [0u8; 12];
    match reader.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read storage seg header: {e}")));
        }
        Err(_) => return Ok(None),
    }
    let mut pos = SEG_HEADER_LEN;
    let mut count = 0u64;
    let mut min_account = H256::repeat_byte(0xff);
    let mut max_account = H256::zero();
    let mut prev_key: Option<(H256, H256)> = None;
    let mut prev_account: Option<H256> = None;
    let mut last_bloom_account: Option<H256> = None;
    let mut distinct_accounts: usize = 0;
    let mut account_bloom: Option<AccountBloom> = Some(AccountBloom::new());
    let mut sparse_index = Vec::new();

    while pos < data_end {
        if count & 4095 == 0 && cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        let rec_offset = pos;
        let is_sparse_boundary =
            count.is_multiple_of(u64::try_from(STORAGE_SPARSE_INDEX_STRIDE).unwrap_or(1));
        if is_sparse_boundary {
            // Enforce that every sparse-index boundary in v3 is a self-contained full-account record.
            prev_account = None;
        }
        let rec = match read_storage_record_checked(
            &mut reader,
            &mut pos,
            data_end,
            compact_v3,
            &mut prev_account,
        ) {
            Ok(r) => r,
            Err(SegReadError::Corrupt(_)) => return Ok(None),
            Err(SegReadError::Io(e)) => return Err(io_err(format!("read storage seg: {e}"))),
        };
        let Some((acct, slot, _)) = rec else {
            break;
        };
        // P2-2: Reject non-strictly-increasing `(account, slot)` keys so malformed checkpoints
        // cannot survive resume and repeatedly fail EthrexDB ingestion.
        if prev_key.is_some_and(|prev| (acct, slot) <= prev) {
            return Ok(None);
        }
        prev_key = Some((acct, slot));
        if count == 0 {
            min_account = acct;
        }
        max_account = acct;
        if last_bloom_account != Some(acct) {
            last_bloom_account = Some(acct);
            distinct_accounts = distinct_accounts.saturating_add(1);
            if distinct_accounts > ACCOUNT_BLOOM_MAX_DISTINCT_ACCOUNTS {
                account_bloom = None;
            } else if let Some(bloom) = account_bloom.as_mut() {
                bloom.insert(acct);
            }
        }
        if is_sparse_boundary {
            sparse_index.push((acct, slot, rec_offset));
        }
        count = count.saturating_add(1);
    }
    if count != expected_count || pos != data_end {
        return Ok(None);
    }
    let mut ftr = [0u8; 16];
    match reader.read_exact(&mut ftr) {
        Ok(()) => {}
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("read storage seg footer: {e}")));
        }
        Err(_) => return Ok(None),
    }
    if &ftr[8..16] != SEG_END_MAGIC {
        return Ok(None);
    }
    let mut trailing = [0u8; 1];
    match reader.read(&mut trailing) {
        Ok(0) => {}
        Ok(_) => return Ok(None),
        Err(e) if is_operational_io_error(&e) => {
            return Err(io_err(format!("check storage seg EOF: {e}")));
        }
        Err(_) => return Ok(None),
    }
    let content_sha256 = reader.get_ref().finalize_digest();
    Ok(Some(StorageRunMeta {
        file_id,
        seq,
        path: path.to_path_buf(),
        size_bytes,
        compact_v3,
        min_account,
        max_account,
        sparse_index: sparse_index.into(),
        account_bloom: account_bloom.map(Arc::new),
        content_sha256,
        pending_sync_file: None,
        built: None,
    }))
}

fn seek_offset_for_storage(index: &[(H256, H256, u64)], target: (H256, H256)) -> u64 {
    let idx = index.partition_point(|(a, s, _)| (*a, *s) <= target);
    let slot = idx.saturating_sub(1);
    index.get(slot).map_or(SEG_HEADER_LEN, |(_, _, off)| *off)
}

// -----------------------------------------------------------------------------
// Account K-Way Merge Iterator
// -----------------------------------------------------------------------------

enum AccountSource {
    File {
        reader: BufReader<File>,
        pos: u64,
        data_end: u64,
    },
    VerifiedFile {
        reader: BufReader<Sha256Reader<File>>,
        pos: u64,
        data_end: u64,
        records_read: u64,
        expected_sha256: [u8; 32],
        verified: bool,
    },
    Overlay {
        iter: std::vec::IntoIter<(H256, Option<AccountState>)>,
    },
}

impl AccountSource {
    fn next_entry(&mut self) -> Result<Option<(H256, Option<AccountState>)>, SyncError> {
        match self {
            Self::File {
                reader,
                pos,
                data_end,
            } => read_account_record(reader, pos, *data_end),
            Self::VerifiedFile {
                reader,
                pos,
                data_end,
                records_read,
                expected_sha256,
                verified,
            } => {
                if let Some(rec) = read_account_record(reader, pos, *data_end)? {
                    *records_read = records_read.saturating_add(1);
                    return Ok(Some(rec));
                }
                if !*verified {
                    verify_streaming_footer_and_digest(
                        reader,
                        *records_read,
                        *expected_sha256,
                        "account",
                    )?;
                    *verified = true;
                }
                Ok(None)
            }
            Self::Overlay { iter } => Ok(iter.next()),
        }
    }
}

struct AccountHeapItem {
    key: H256,
    seq: u64,
    source_idx: usize,
    value: Option<AccountState>,
}

impl PartialEq for AccountHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.seq == other.seq
    }
}

impl Eq for AccountHeapItem {}

impl PartialOrd for AccountHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AccountHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .key
            .cmp(&self.key)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct AccountMergeIter {
    sources: Vec<(u64, AccountSource)>,
    heap: BinaryHeap<AccountHeapItem>,
    hi: H256,
    keep_tombstones: bool,
    failed: bool,
}

impl AccountMergeIter {
    fn from_runs(
        runs: &[AccountRunMeta],
        overlay: Option<Vec<(H256, Option<AccountState>)>>,
        lo: H256,
        hi: H256,
        keep_tombstones: bool,
        read_buf_cap: usize,
    ) -> Result<Self, SyncError> {
        let mut sources = Vec::new();
        let mut heap = BinaryHeap::new();

        for run in runs {
            if run.max_key < lo || run.min_key > hi {
                continue;
            }
            let mut file = File::open(&run.path)
                .map_err(|e| io_err(format!("open account merge run: {e}")))?;
            let data_end = file
                .metadata()
                .map_err(|e| io_err(format!("stat account merge run: {e}")))?
                .len()
                .saturating_sub(SEG_FOOTER_LEN);
            let start_offset = seek_offset_for_account(&run.sparse_index, lo);
            file.seek(SeekFrom::Start(start_offset))
                .map_err(|e| io_err(format!("seek account merge run: {e}")))?;
            let mut src = AccountSource::File {
                reader: BufReader::with_capacity(read_buf_cap, file),
                pos: start_offset,
                data_end,
            };
            while let Some((k, v)) = src.next_entry()? {
                if k < lo {
                    continue;
                }
                if k <= hi {
                    let source_idx = sources.len();
                    sources.push((run.seq, src));
                    heap.push(AccountHeapItem {
                        key: k,
                        seq: run.seq,
                        source_idx,
                        value: v,
                    });
                }
                break;
            }
        }

        if let Some(ov) = overlay
            && !ov.is_empty()
        {
            let mut src = AccountSource::Overlay {
                iter: ov.into_iter(),
            };
            if let Some((k, v)) = src.next_entry()?
                && k <= hi
            {
                let source_idx = sources.len();
                sources.push((u64::MAX, src));
                heap.push(AccountHeapItem {
                    key: k,
                    seq: u64::MAX,
                    source_idx,
                    value: v,
                });
            }
        }

        Ok(Self {
            sources,
            heap,
            hi,
            keep_tombstones,
            failed: false,
        })
    }

    fn open_file_source_count(&self) -> usize {
        self.sources
            .iter()
            .filter(|(_, src)| !matches!(src, AccountSource::Overlay { .. }))
            .count()
    }

    /// Open a full-file compaction merge over `runs` with end-to-end streaming header, record-count,
    /// end-magic, EOF, and SHA-256 verification on every input run.
    fn from_runs_for_compaction(
        runs: &[AccountRunMeta],
        keep_tombstones: bool,
    ) -> Result<Self, SyncError> {
        let mut sources = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len());
        let read_buf_cap = bulk_read_buf_capacity_for_runs(runs.len());

        for run in runs {
            let file = File::open(&run.path)
                .map_err(|e| io_err(format!("open account compaction run: {e}")))?;
            let file_len = file
                .metadata()
                .map_err(|e| io_err(format!("stat account compaction run: {e}")))?
                .len();
            if file_len != run.size_bytes
                || file_len < SEG_HEADER_LEN.saturating_add(SEG_FOOTER_LEN)
            {
                return Err(io_err(format!(
                    "corrupt account compaction segment {}: size mismatch (disk={file_len}, expected={})",
                    run.path.display(),
                    run.size_bytes
                )));
            }
            let data_end = file_len.saturating_sub(SEG_FOOTER_LEN);
            let mut reader = BufReader::with_capacity(read_buf_cap, Sha256Reader::new(file));
            let mut hdr = [0u8; 12];
            reader
                .read_exact(&mut hdr)
                .map_err(|e| io_err(format!("read account compaction header: {e}")))?;
            if &hdr[..8] != ACCOUNT_SEG_MAGIC {
                return Err(io_err("corrupt account compaction segment: invalid magic"));
            }
            let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
            if ver != ACCOUNT_SEG_VERSION_V2 && ver != ACCOUNT_SEG_VERSION_V3 {
                return Err(io_err(format!(
                    "corrupt account compaction segment: unexpected version {ver}"
                )));
            }
            let mut src = AccountSource::VerifiedFile {
                reader,
                pos: SEG_HEADER_LEN,
                data_end,
                records_read: 0,
                expected_sha256: run.content_sha256,
                verified: false,
            };
            let Some((k, v)) = src.next_entry()? else {
                return Err(io_err("corrupt account compaction segment: empty run"));
            };
            let source_idx = sources.len();
            sources.push((run.seq, src));
            heap.push(AccountHeapItem {
                key: k,
                seq: run.seq,
                source_idx,
                value: v,
            });
        }

        Ok(Self {
            sources,
            heap,
            hi: H256::repeat_byte(0xff),
            keep_tombstones,
            failed: false,
        })
    }

    fn verify_all_compaction_inputs(&self) -> Result<(), SyncError> {
        if self.failed {
            return Err(io_err("account compaction merge failed"));
        }
        for (_, src) in &self.sources {
            if let AccountSource::VerifiedFile {
                verified: false, ..
            } = src
            {
                return Err(io_err(
                    "account compaction input did not complete integrity verification",
                ));
            }
        }
        Ok(())
    }

    fn refill(&mut self, source_idx: usize) -> Result<(), SyncError> {
        let (seq, src) = self
            .sources
            .get_mut(source_idx)
            .ok_or(SyncError::FlatStatePoisoned)?;
        if let Some((k, v)) = src.next_entry()?
            && k <= self.hi
        {
            self.heap.push(AccountHeapItem {
                key: k,
                seq: *seq,
                source_idx,
                value: v,
            });
        }
        Ok(())
    }
}

impl Iterator for AccountMergeIter {
    type Item = Result<(H256, Option<AccountState>), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if winner.value.is_some() || self.keep_tombstones {
                return Some(Ok((winner.key, winner.value)));
            }
        }
    }
}

pub struct LiveAccountIter {
    inner: AccountMergeIter,
    _fd_lease: Option<OpenFdLease>,
    _extra_fd_guard: Option<FdReservationGuard>,
}

impl Iterator for LiveAccountIter {
    type Item = Result<(H256, AccountState), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.inner.next()? {
                Ok((k, Some(v))) => return Some(Ok((k, v))),
                Ok((_, None)) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Storage K-Way Merge Iterator
// -----------------------------------------------------------------------------

struct StorageSource {
    reader: BufReader<Sha256Reader<File>>,
    pos: u64,
    data_end: u64,
    compact_v3: bool,
    prev_account: Option<H256>,
    records_read: u64,
    expected_sha256: [u8; 32],
    verified: bool,
}

impl StorageSource {
    fn next_entry(&mut self) -> Result<Option<(H256, H256, Option<U256>)>, SyncError> {
        if let Some(rec) = read_storage_record(
            &mut self.reader,
            &mut self.pos,
            self.data_end,
            self.compact_v3,
            &mut self.prev_account,
        )? {
            self.records_read = self.records_read.saturating_add(1);
            return Ok(Some(rec));
        }
        if !self.verified {
            verify_streaming_footer_and_digest(
                &mut self.reader,
                self.records_read,
                self.expected_sha256,
                "storage",
            )?;
            self.verified = true;
        }
        Ok(None)
    }
}

struct StorageHeapItem {
    key: (H256, H256),
    seq: u64,
    source_idx: usize,
    value: Option<U256>,
}

impl PartialEq for StorageHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.seq == other.seq
    }
}

impl Eq for StorageHeapItem {}

impl PartialOrd for StorageHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StorageHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .key
            .cmp(&self.key)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct StorageMergeIter {
    sources: Vec<(u64, StorageSource)>,
    heap: BinaryHeap<StorageHeapItem>,
    hi: (H256, H256),
    keep_tombstones: bool,
    failed: bool,
}

impl StorageMergeIter {
    /// Open a full-file compaction merge over `runs` with end-to-end streaming header, record-count,
    /// end-magic, EOF, and SHA-256 verification on every input run.
    fn from_runs_for_compaction(
        runs: &[StorageRunMeta],
        keep_tombstones: bool,
    ) -> Result<Self, SyncError> {
        let mut sources = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len());

        for run in runs {
            let file = File::open(&run.path)
                .map_err(|e| io_err(format!("open storage compaction run: {e}")))?;
            let file_len = file
                .metadata()
                .map_err(|e| io_err(format!("stat storage compaction run: {e}")))?
                .len();
            if file_len != run.size_bytes
                || file_len < SEG_HEADER_LEN.saturating_add(SEG_FOOTER_LEN)
            {
                return Err(io_err(format!(
                    "corrupt storage compaction segment {}: size mismatch (disk={file_len}, expected={})",
                    run.path.display(),
                    run.size_bytes
                )));
            }
            let data_end = file_len.saturating_sub(SEG_FOOTER_LEN);
            let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, Sha256Reader::new(file));
            let mut hdr = [0u8; 12];
            reader
                .read_exact(&mut hdr)
                .map_err(|e| io_err(format!("read storage compaction header: {e}")))?;
            if &hdr[..8] != STORAGE_SEG_MAGIC {
                return Err(io_err("corrupt storage compaction segment: invalid magic"));
            }
            let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
            let expected_ver = if run.compact_v3 {
                STORAGE_SEG_VERSION_V3
            } else {
                STORAGE_SEG_VERSION_V2
            };
            if ver != expected_ver {
                return Err(io_err(format!(
                    "corrupt storage compaction segment: unexpected version {ver} (expected {expected_ver})"
                )));
            }
            let mut src = StorageSource {
                reader,
                pos: SEG_HEADER_LEN,
                data_end,
                compact_v3: run.compact_v3,
                prev_account: None,
                records_read: 0,
                expected_sha256: run.content_sha256,
                verified: false,
            };
            let Some((a, s, v)) = src.next_entry()? else {
                return Err(io_err("corrupt storage compaction segment: empty run"));
            };
            let source_idx = sources.len();
            sources.push((run.seq, src));
            heap.push(StorageHeapItem {
                key: (a, s),
                seq: run.seq,
                source_idx,
                value: v,
            });
        }

        Ok(Self {
            sources,
            heap,
            hi: (H256::repeat_byte(0xff), H256::repeat_byte(0xff)),
            keep_tombstones,
            failed: false,
        })
    }

    fn verify_all_compaction_inputs(&self) -> Result<(), SyncError> {
        if self.failed {
            return Err(io_err("storage compaction merge failed"));
        }
        for (_, src) in &self.sources {
            if !src.verified {
                return Err(io_err(
                    "storage compaction input did not complete integrity verification",
                ));
            }
        }
        Ok(())
    }

    fn refill(&mut self, source_idx: usize) -> Result<(), SyncError> {
        let (seq, src) = self
            .sources
            .get_mut(source_idx)
            .ok_or(SyncError::FlatStatePoisoned)?;
        if let Some((a, s, v)) = src.next_entry()?
            && (a, s) <= self.hi
        {
            self.heap.push(StorageHeapItem {
                key: (a, s),
                seq: *seq,
                source_idx,
                value: v,
            });
        }
        Ok(())
    }
}

impl Iterator for StorageMergeIter {
    type Item = Result<(H256, H256, Option<U256>), SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let winner = self.heap.pop()?;
            if let Err(e) = self.refill(winner.source_idx) {
                self.failed = true;
                return Some(Err(e));
            }
            while self.heap.peek().is_some_and(|top| top.key == winner.key) {
                if let Some(dup) = self.heap.pop()
                    && let Err(e) = self.refill(dup.source_idx)
                {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
            if winner.value.is_some() || self.keep_tombstones {
                return Some(Ok((winner.key.0, winner.key.1, winner.value)));
            }
        }
    }
}

enum StorageStep {
    Item(H256, U256),
    Stale,
    PrepBudgetExceeded,
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total = total.saturating_add(dir_size_bytes(&p));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Partition an account batch across all 16 shards in one pass.
#[cfg(test)]
pub fn partition_accounts_by_shard(
    accounts: impl IntoIterator<Item = (H256, AccountState)>,
) -> [Vec<(H256, AccountState)>; SHARD_COUNT] {
    let mut buckets: [Vec<(H256, AccountState)>; SHARD_COUNT] = Default::default();
    for (hash, state) in accounts {
        buckets[shard_for_account(hash)].push((hash, state));
    }
    buckets
}

#[inline]
pub fn log_staging_summary(staging: &SnapFlatStaging) {
    let bytes = staging.disk_usage_bytes();
    debug!(
        staging_dir = %staging.root_dir().display(),
        staging_mib = bytes / (1024 * 1024),
        "EthrexDB flat staging disk usage"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::utils::keccak;
    use ethrex_trie::Trie;

    fn account_states() -> Vec<AccountState> {
        let some = keccak(b"some");
        let mut states = Vec::new();
        for nonce in [0, 1, 0x80, 0x100, u64::MAX] {
            for balance in [U256::zero(), U256::one(), U256::from(256), U256::MAX] {
                for storage_root in [*EMPTY_TRIE_HASH, some, H256::zero()] {
                    for code_hash in [*EMPTY_KECCAK_HASH, some, H256::zero()] {
                        states.push(AccountState {
                            nonce,
                            balance,
                            storage_root,
                            code_hash,
                        });
                    }
                }
            }
        }
        states
    }

    #[test]
    fn account_records_round_trip_and_have_one_encoding() {
        let key = keccak(b"account");
        let read = |bytes: &[u8]| {
            let (mut reader, mut pos) = (bytes, 0);
            let end = u64::try_from(bytes.len()).unwrap();
            read_account_record_checked(&mut reader, &mut pos, end)
                .ok()
                .map(|record| (record, pos == end))
        };
        let mut record = Vec::new();
        for state in account_states().iter().map(Some).chain([None]) {
            encode_account_record(&mut record, key, state);
            assert!(record.len() <= MAX_ACCOUNT_V3_RECORD_LEN);
            assert_eq!(read(&record), Some((Some((key, state.copied())), true)));
            for len in 1..record.len() {
                assert!(read(&record[..len]).is_none(), "cut to {len} bytes");
            }
            // Whatever else can be read is the only encoding of what was read.
            for bit in 0..record.len() * 8 {
                let mut changed = record.clone();
                changed[bit / 8] ^= 1 << (bit % 8);
                if let Some((Some((key, state)), true)) = read(&changed)
                    && changed[0] != 1
                {
                    let mut again = Vec::new();
                    encode_account_record(&mut again, key, state.as_ref());
                    assert_eq!(again, changed);
                }
            }
        }
        // Most accounts look like this one.
        let state = AccountState {
            nonce: 5,
            balance: U256::from(1_234_567_890_123_456u64),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        };
        encode_account_record(&mut record, key, Some(&state));
        assert_eq!(record.len(), 1 + 32 + 1 + 1 + 7);
    }

    #[test]
    fn accounts_of_the_older_version_are_read_and_merged() {
        let dir = tempfile::tempdir().unwrap();
        let mut accounts: Vec<(H256, Option<AccountState>)> = account_states()
            .into_iter()
            .zip(0u64..)
            .map(|(state, i)| (keccak(i.to_be_bytes()), Some(state)))
            .collect();
        accounts.push((keccak(b"deleted"), None));
        accounts.sort_by_key(|(key, _)| *key);
        let mut file = Vec::new();
        write_seg_header_with_version(&mut file, ACCOUNT_SEG_MAGIC, ACCOUNT_SEG_VERSION_V2)
            .unwrap();
        for (key, state) in &accounts {
            file.push(u8::from(state.is_some()));
            file.extend_from_slice(&key.0);
            if let Some(state) = state {
                file.extend_from_slice(&state.nonce.to_be_bytes());
                file.extend_from_slice(&state.balance.to_big_endian());
                file.extend_from_slice(&state.storage_root.0);
                file.extend_from_slice(&state.code_hash.0);
            }
        }
        write_seg_footer(&mut file, u64::try_from(accounts.len()).unwrap()).unwrap();
        let path = seg_path(dir.path(), 0);
        fs::write(&path, file).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let old = index_account_run_file(&path, 0, 0, &cancel)
            .unwrap()
            .expect("valid");
        let newer = (accounts[7].0, None);
        let new = write_account_run_file(dir.path(), 1, 1, [newer].into_iter()).unwrap();
        let mut merged = AccountMergeIter::from_runs_for_compaction(&[old, new], true).unwrap();
        let run = write_account_run_file_fallible_opt(dir.path(), 2, 2, &mut merged)
            .unwrap()
            .unwrap();
        merged.verify_all_compaction_inputs().unwrap();
        accounts[7] = newer;
        let mut reader = CachedAccountRun::open(&run).unwrap();
        assert!(
            reader
                .position_for_range(H256::zero(), H256::repeat_byte(0xff))
                .unwrap()
        );
        let mut read = Vec::new();
        while let Some(record) = reader.advance().unwrap() {
            read.push(record);
        }
        assert_eq!(read, accounts);
        assert!(fs::metadata(&run.path).unwrap().len() < fs::metadata(&path).unwrap().len());
    }

    fn account_of_byte(byte: u8) -> H256 {
        let mut account = H256::repeat_byte(0x55);
        account.0[0] = byte;
        account
    }

    fn assert_runs_have_one_byte_shard(staging: &SnapFlatStaging, shard: usize) {
        let guard = staging.storage_shards[shard].read().unwrap();
        for run in &guard.runs {
            assert!(!run.spans_byte_shards(), "{}", run.path.display());
        }
        assert!(guard.runs.is_sorted_by(|a, b| a.seq < b.seq));
    }

    #[test]
    fn storage_runs_never_span_byte_shards() {
        let dir = tempfile::tempdir().unwrap();
        let mut staging = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        staging.storage_run_limit = 3;
        let mut expected: BTreeMap<(H256, H256), U256> = BTreeMap::new();
        let slot = |i: u64| keccak(i.to_be_bytes());
        for round in 0u64..12 {
            let entries: Vec<_> = (0x20u8..0x30)
                .step_by(5)
                .flat_map(|byte| {
                    (round..round + 40)
                        .map(move |i| (account_of_byte(byte), slot(i), U256::from(round + 1)))
                })
                .collect();
            expected.extend(entries.iter().map(|&(a, s, v)| ((a, s), v)));
            staging.write_storage_batch(2, entries).unwrap();
            // Deletes and rewrites through the overlay.
            for byte in [0x20, 0x2a, 0x2f] {
                let account = account_of_byte(byte);
                staging
                    .upsert_slot(account, slot(round), U256::zero())
                    .unwrap();
                expected.remove(&(account, slot(round)));
                staging
                    .upsert_slot(account, slot(round + 7), U256::from(99))
                    .unwrap();
                expected.insert((account, slot(round + 7)), U256::from(99));
            }
            staging.flush_all_overlays().unwrap();
            if round == 8 {
                let cleared = [account_of_byte(0x25), account_of_byte(0x2f)];
                staging
                    .clear_accounts_storage_for_replacement_batch(2, &cleared)
                    .unwrap();
                expected.retain(|(account, _), _| !cleared.contains(account));
            }
            assert_runs_have_one_byte_shard(&staging, 2);
            assert!(staging.storage_shard_run_count(2).unwrap() <= 4 + MAX_HEALING_RUNS_PER_SHARD);
        }
        staging.compact_storage_shard_to_run_limit(2, 1).unwrap();
        assert_eq!(staging.storage_shard_run_count(2).unwrap(), 1);
        assert_runs_have_one_byte_shard(&staging, 2);
        let opener = StagingSlotOpener::new(&staging);
        for byte in 0x20u8..0x30 {
            let account = account_of_byte(byte);
            let read: Vec<_> = opener
                .open_slots_owned(account)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let wanted: Vec<_> = expected
                .range((account, H256::zero())..=(account, H256::repeat_byte(0xff)))
                .map(|(&(_, slot), &value)| (slot, value))
                .collect();
            assert_eq!(read, wanted, "byte {byte:#x}");
        }
    }

    /// Version 3 has neither the byte-shard of a storage run nor the release records.
    fn write_as_version_3(path: &Path) {
        let manifest = fs::read(path).unwrap();
        let mut old = manifest[..117].to_vec();
        old[8..12].copy_from_slice(&MANIFEST_VERSION_V3.to_le_bytes());
        let mut rest = &manifest[117..manifest.len() - 32];
        let mut take = |len: usize| {
            let (head, tail) = rest.split_at(len);
            rest = tail;
            head
        };
        for shard in 0..2 * SHARD_COUNT {
            let count = take(4);
            old.extend_from_slice(count);
            for _ in 0..u32::from_le_bytes(count.try_into().unwrap()) {
                old.extend_from_slice(take(16));
                if shard >= SHARD_COUNT {
                    take(1);
                }
                old.extend_from_slice(take(32));
            }
        }
        take(V6_SHARD_COUNT * 32);
        old.extend_from_slice(rest);
        let digest = Sha256::digest(&old);
        old.extend_from_slice(&digest);
        fs::write(path, old).unwrap();
    }

    #[test]
    fn wide_storage_runs_of_the_older_version_are_split_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staging");
        let genesis = keccak(b"genesis");
        let slot = |i: u64| keccak(i.to_be_bytes());
        let (low, high) = (account_of_byte(0x31), account_of_byte(0x3e));
        let mut ordered: Vec<H256> = (0..50).map(slot).collect();
        ordered.sort_unstable();
        {
            let staging = SnapFlatStaging::open_fresh(root.clone()).unwrap();
            // In turn: both byte-shards, a newer one of one byte-shard, and a newer wide one.
            let shard_dir = storage_shard_dir(&root, 3);
            let wide = |value: u64| {
                let ordered = ordered.clone();
                [low, high].into_iter().flat_map(move |account| {
                    ordered
                        .clone()
                        .into_iter()
                        .step_by(usize::try_from(value).unwrap())
                        .map(move |slot| (account, slot, Some(U256::from(value))))
                })
            };
            let runs = vec![
                write_storage_run_file(&shard_dir, 0, 0, wide(1)).unwrap(),
                write_storage_run_file(&shard_dir, 1, 1, [(high, ordered[0], None)].into_iter())
                    .unwrap(),
                write_storage_run_file(&shard_dir, 2, 2, wide(3)).unwrap(),
            ];
            let mut guard = staging.storage_shards[3].write().unwrap();
            guard.runs = runs;
            guard.next_file_id = 3;
            guard.next_seq = 3;
            drop(guard);
            staging
                .commit_manifest(
                    genesis,
                    true,
                    1,
                    genesis,
                    genesis,
                    &VerifiedStorageRoots::default(),
                )
                .unwrap();
        }
        write_as_version_3(&root.join("manifest.bin"));
        // The first one replaces the manifest, and the second one resumes from that.
        for _ in 0..2 {
            let (staging, resumed) =
                SnapFlatStaging::open_or_resume(root.clone(), genesis).unwrap();
            assert_eq!(resumed.unwrap().pivot_number, 1);
            assert_runs_have_one_byte_shard(&staging, 3);
            let manifest = fs::read(root.join("manifest.bin")).unwrap();
            assert_eq!(manifest[8..12], MANIFEST_VERSION.to_le_bytes());
            let files = fs::read_dir(storage_shard_dir(&root, 3)).unwrap().count();
            assert_eq!(files, 5, "the wide files are gone");
            let opener = StagingSlotOpener::new(&staging);
            for account in [low, high] {
                let read: Vec<_> = opener
                    .open_slots_owned(account)
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let wanted: Vec<_> = ordered
                    .iter()
                    .enumerate()
                    .map(|(i, &slot)| (slot, U256::from(if i % 3 == 0 { 3 } else { 1 })))
                    .collect();
                assert_eq!(read, wanted);
            }
        }
    }

    /// A builder may fail, or find a file missing, while a manifest is being written.
    #[test]
    fn a_manifest_replaces_the_last_one_only_if_the_staging_area_is_usable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staging");
        let staging = SnapFlatStaging::open_fresh(root.clone()).unwrap();
        let account = |byte| (H256::repeat_byte(byte), make_account(1, 1));
        let roots = VerifiedStorageRoots::default();
        let manifest = || std::fs::read(root.join("manifest.bin")).unwrap();
        let commit = |pivot, usable: fn() -> Result<(), SyncError>| {
            let (genesis, root) = (H256::zero(), H256::zero());
            staging.commit_manifest_if(genesis, true, pivot, H256::zero(), root, &roots, usable)
        };
        staging.write_account_batch(0, vec![account(0x01)]).unwrap();
        commit(1, || Ok(())).unwrap();
        let first = manifest();

        staging.write_account_batch(0, vec![account(0x02)]).unwrap();
        assert!(commit(2, || Err(SyncError::FlatStatePoisoned)).is_err());
        assert_eq!(manifest(), first);

        // Its open descriptor can still be synced.
        staging.write_account_batch(1, vec![account(0x11)]).unwrap();
        let run = staging.account_shards[1].read().unwrap().runs[0]
            .path
            .clone();
        std::fs::remove_file(run).unwrap();
        assert!(commit(3, || Ok(())).is_err());
        assert_eq!(manifest(), first);
    }

    /// Linux forgets a failed writeback once it was reported to a descriptor.
    #[test]
    fn a_file_that_failed_to_sync_never_counts_as_synced() {
        let file = PendingSyncFile::new_unleased(tempfile::tempfile().unwrap());
        file.sync_data().unwrap();
        let failed = file.sync_with(|_| Err(std::io::Error::other("writeback")));
        assert!(failed.is_err());
        assert!(file.sync_data().is_err());
    }

    fn make_account(nonce: u64, balance: u64) -> AccountState {
        AccountState {
            nonce,
            balance: U256::from(balance),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        }
    }

    #[test]
    fn nibble_prefix_range_covers_exact_bounds() {
        assert_eq!(
            nibble_prefix_range(&Nibbles::default()),
            (H256::zero(), H256::repeat_byte(0xff))
        );
        let (lo, hi) = nibble_prefix_range(&Nibbles::from_hex(vec![0xa, 0x3, 0x5]));
        assert_eq!(lo.0[0], 0xa3);
        assert_eq!(lo.0[1], 0x50);
        assert_eq!(lo.0[2..], [0x00; 30]);
        assert_eq!(hi.0[0], 0xa3);
        assert_eq!(hi.0[1], 0x5f);
        assert_eq!(hi.0[2..], [0xff; 30]);
    }

    #[test]
    fn tiered_compaction_leaves_large_runs_untouched() {
        // 1 huge 512 MiB run followed by 8 small 4 MiB runs -> must compact ONLY [1..=8]!
        let sizes = vec![
            512 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
            4 * 1024 * 1024,
        ];
        assert_eq!(pick_tiered_compaction_window(&sizes), (1, 8));
    }

    #[test]
    fn account_hash_index_matches_trie_across_edge_cases() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Case 0: empty trie
        let staging = SnapFlatStaging::open_fresh(dir.path().join("empty")).expect("open");
        let (root, _idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, *EMPTY_TRIE_HASH);

        // Case 1: single account
        let staging = SnapFlatStaging::open_fresh(dir.path().join("single")).expect("open");
        let k1 = keccak(b"only-account");
        let a1 = make_account(1, 100);
        staging
            .write_account_batch(shard_for_account(k1), vec![(k1, a1)])
            .expect("write");
        let mut ref_trie = Trie::empty_in_memory();
        ref_trie
            .insert(k1.0.to_vec(), a1.encode_to_vec())
            .expect("insert");
        let expected = ref_trie.hash_no_commit(&NativeCrypto);
        let (root, idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, expected);
        assert!(
            idx.matches_subtree(&staging, &Nibbles::default(), expected)
                .expect("match root")
        );

        // Case 2: two accounts in the SAME shard sharing a 4-nibble prefix
        let staging = SnapFlatStaging::open_fresh(dir.path().join("same_shard")).expect("open");
        let mut k2a = H256::zero();
        k2a.0[0] = 0x5a;
        k2a.0[1] = 0xbc;
        k2a.0[2] = 0x10;
        let mut k2b = H256::zero();
        k2b.0[0] = 0x5a;
        k2b.0[1] = 0xbc;
        k2b.0[2] = 0x20;
        let a2a = make_account(2, 200);
        let a2b = make_account(3, 300);
        staging
            .write_account_batch(shard_for_account(k2a), vec![(k2b, a2b), (k2a, a2a)])
            .expect("write");
        let mut ref_trie = Trie::empty_in_memory();
        ref_trie
            .insert(k2a.0.to_vec(), a2a.encode_to_vec())
            .expect("insert");
        ref_trie
            .insert(k2b.0.to_vec(), a2b.encode_to_vec())
            .expect("insert");
        let expected = ref_trie.hash_no_commit(&NativeCrypto);
        let (root, idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, expected);
        assert!(
            idx.matches_subtree(&staging, &Nibbles::default(), expected)
                .expect("match root")
        );

        // Case 3: 500 accounts across all 16 shards + mutations + range deletion
        let staging = SnapFlatStaging::open_fresh(dir.path().join("many")).expect("open");
        let mut ref_map: BTreeMap<H256, AccountState> = BTreeMap::new();
        let mut batch = Vec::new();
        for i in 0u64..500 {
            let k = keccak(i.to_be_bytes());
            let a = make_account(i, i * 10 + 1);
            ref_map.insert(k, a);
            batch.push((k, a));
        }
        for (shard, entries) in partition_accounts_by_shard(batch).into_iter().enumerate() {
            staging.write_account_batch(shard, entries).expect("write");
        }
        for i in 0u64..10 {
            let k = keccak(i.to_be_bytes());
            let updated = make_account(i + 99, i * 777);
            ref_map.insert(k, updated);
            staging.upsert_account(k, updated).expect("upsert");
        }
        let (lo, hi) = nibble_prefix_range(&Nibbles::from_hex(vec![0x3]));
        let deleted = staging
            .delete_account_range(lo, hi, None, |d| {
                ref_map.remove(&d);
                Ok(())
            })
            .expect("del");
        assert!(deleted > 0);

        let mut ref_trie = Trie::empty_in_memory();
        for (k, a) in &ref_map {
            ref_trie
                .insert(k.0.to_vec(), a.encode_to_vec())
                .expect("insert");
        }
        let expected = ref_trie.hash_no_commit(&NativeCrypto);
        let (root, idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("hash");
        assert_eq!(root, expected);
        assert!(
            idx.matches_subtree(&staging, &Nibbles::default(), expected)
                .expect("root match")
        );
    }

    #[test]
    fn storage_staging_preserves_order_overwrites_tombstones_and_resumes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging_path = dir.path().join("stage");
        let genesis = H256::repeat_byte(0x11);
        let acct = keccak(b"contract-1");
        let shard = shard_for_account(acct);

        {
            let (staging, resumed) =
                SnapFlatStaging::open_or_resume(staging_path.clone(), genesis).expect("open");
            assert!(resumed.is_none());

            let s1 = keccak(1u64.to_be_bytes());
            let s2 = keccak(2u64.to_be_bytes());
            let s3 = keccak(3u64.to_be_bytes());
            staging
                .write_storage_batch(
                    shard,
                    vec![
                        (acct, s2, U256::from(20)),
                        (acct, s1, U256::from(10)),
                        (acct, s1, U256::from(11)),
                        (acct, s3, U256::from(30)),
                    ],
                )
                .expect("write 1");

            staging.upsert_slot(acct, s2, U256::from(22)).expect("upd");
            staging.upsert_slot(acct, s3, U256::zero()).expect("del");

            // Stray unreferenced .seg AND .tmp files simulating crashed write / failed unlink (P1-3).
            fs::write(
                storage_shard_dir(&staging_path, shard).join("run_999999.seg.tmp"),
                b"partial garbage",
            )
            .expect("write tmp");
            // Even a valid-looking unreferenced old segment with a resurrection of s3 must be ignored!
            let _ = write_storage_run_file(
                &storage_shard_dir(&staging_path, shard),
                888_888,
                999_999,
                std::iter::once((acct, s3, Some(U256::from(999)))),
            )
            .expect("write orphan seg");

            let mut verified = VerifiedStorageRoots::new();
            verified.insert(acct, H256::repeat_byte(0x44));
            staging
                .commit_manifest(
                    genesis,
                    true,
                    42,
                    H256::repeat_byte(0x22),
                    H256::repeat_byte(0x33),
                    &verified,
                )
                .expect("commit manifest");
        }

        // Reopen and verify unreferenced orphan segment was ignored/GC'd (P1-3) + resume works!
        let (staging, resumed) =
            SnapFlatStaging::open_or_resume(staging_path.clone(), genesis).expect("resume");
        let progress = resumed.expect("progress restored");
        assert!(progress.accounts_complete);
        assert_eq!(progress.verified_storage_roots.len(), 1);
        assert!(
            !storage_shard_dir(&staging_path, shard)
                .join("run_888888.seg")
                .exists(),
            "orphan segment must be cleaned up on manifest resume"
        );

        let slots = staging
            .scan_slots_range(acct, H256::zero(), H256::repeat_byte(0xff))
            .expect("scan");
        let mut expected = vec![
            (keccak(1u64.to_be_bytes()), U256::from(11)),
            (keccak(2u64.to_be_bytes()), U256::from(22)),
        ];
        expected.sort_by_key(|(k, _)| *k);
        assert_eq!(slots, expected);

        let mut ref_trie = Trie::empty_in_memory();
        for (k, v) in &expected {
            ref_trie
                .insert(k.0.to_vec(), v.encode_to_vec())
                .expect("insert");
        }
        let expected_root = ref_trie.hash_no_commit(&NativeCrypto);
        let (computed_root, _) = staging
            .build_storage_hash_index(acct, STORAGE_HASH_CACHE_DEPTH)
            .expect("storage hash");
        assert_eq!(computed_root, expected_root);

        // Two consecutive calls + ascending absent-account call (P1-11 monotonic zero-seek).
        let opener = StagingSlotOpener::new(&staging);
        let pass1: Vec<_> = opener
            .open_slots(acct)
            .expect("open 1")
            .collect::<Result<_, _>>()
            .expect("collect 1");
        let pass2: Vec<_> = opener
            .open_slots(acct)
            .expect("open 2")
            .collect::<Result<_, _>>()
            .expect("collect 2");
        assert_eq!(pass1, expected);
        assert_eq!(pass2, expected);

        // Missing committed segment invalidates resume cleanly (P1-1)!
        drop(opener);
        drop(staging);
        fs::remove_file(storage_shard_dir(&staging_path, shard).join("run_000000.seg"))
            .expect("remove committed seg");
        let (_fresh, resumed_after_loss) =
            SnapFlatStaging::open_or_resume(staging_path, genesis).expect("recover");
        assert!(
            resumed_after_loss.is_none(),
            "missing committed segment must invalidate manifest instead of restoring stale verified roots"
        );
    }

    /// Kill a separate process with uncommitted runs still open. Recovery must use the
    /// committed pivot and its exact verified set even after a sibling compaction or clear.
    #[cfg(unix)]
    #[test]
    fn snap_overlap_sigkill_recovers_committed_generation() {
        use std::io::{BufRead, Write};
        use std::os::unix::process::ExitStatusExt;
        use std::process::{Command, Stdio};

        const CHILD_DIR: &str = "ETHREX_SNAP_OVERLAP_CRASH_DIR";
        const PHASE: &str = "ETHREX_SNAP_OVERLAP_CRASH_PHASE";
        let genesis = keccak(b"genesis");
        let pivot = keccak(b"committed pivot");
        let base = H256::repeat_byte(0x21);
        // In the same byte-shard, as only files of one byte-shard are ever merged.
        let mut sibling = base;
        sibling.0[1] = 0x22;
        let slot = keccak(b"slot");
        let shard = shard_for_account(base);

        if let Some(path) = std::env::var_os(CHILD_DIR) {
            let phase = std::env::var(PHASE).expect("phase");
            let (st, progress) =
                SnapFlatStaging::open_or_resume(path.into(), genesis).expect("open");
            assert!(progress.is_some());
            let stop = |point: &str| {
                if phase == point {
                    println!("READY_FOR_KILL");
                    std::io::stdout().flush().expect("flush marker");
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    panic!("parent failed to kill child");
                }
            };
            st.upsert_account(sibling, make_account(2, 2))
                .expect("rotated account");
            st.flush_all_overlays().expect("publish account");
            stop("rotated");
            st.write_storage_batch(shard, vec![(sibling, slot, U256::from(2))])
                .expect("speculative slots");
            stop("published");
            let (lo, hi) = byte_shard_key_range(base.0[0]);
            let _reader =
                ActiveShardCursor::open(&st, shard, true, Some((lo, hi))).expect("pin v6 inputs");
            st.compact_storage_shard_to_run_limit(shard, 1)
                .expect("compact siblings");
            assert!(
                !st.retired_committed_files
                    .lock()
                    .expect("retired")
                    .is_empty()
            );
            stop("compacted");
            st.clear_accounts_storage_for_replacement_batch(shard, &[sibling])
                .expect("clear mismatch");
            stop("cleared");
            panic!("unknown crash phase");
        }

        for phase in ["rotated", "published", "compacted", "cleared"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("stage");
            let st = SnapFlatStaging::open_fresh(path.clone()).expect("fresh");
            st.write_storage_batch(shard, vec![(base, slot, U256::one())])
                .expect("base slots");
            let storage_root = st
                .build_storage_hash_index(base, 2)
                .expect("storage root")
                .0;
            let mut account = make_account(1, 1);
            account.storage_root = storage_root;
            st.write_account_batch(shard, vec![(base, account)])
                .expect("base account");
            let root = st.build_account_hash_index(2).expect("root").0;
            let mut verified = VerifiedStorageRoots::new();
            verified.insert_no_prev(base, storage_root);
            st.commit_manifest(genesis, true, 10, pivot, root, &verified)
                .expect("checkpoint");
            drop(st);

            let mut child = Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "sync::flat_staging::tests::snap_overlap_sigkill_recovers_committed_generation",
                    "--nocapture",
                ])
                .env(CHILD_DIR, &path)
                .env(PHASE, phase)
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn child");
            let stdout = child.stdout.take().expect("stdout");
            let ready = BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .any(|line| line.contains("READY_FOR_KILL"));
            if ready {
                child.kill().expect("SIGKILL");
            }
            let status = child.wait().expect("reap child");
            assert!(ready && status.signal() == Some(9), "{phase}: {status}");
            let (st, progress) = SnapFlatStaging::open_or_resume(path, genesis).expect("resume");
            let progress = progress.expect("committed generation");
            assert_eq!(progress.pivot_hash, pivot);
            assert_eq!(progress.pivot_state_root, root);
            assert_eq!(progress.verified_storage_roots.len(), 1);
            assert_eq!(
                progress.verified_storage_roots.get(&base),
                Some(storage_root)
            );
            assert_eq!(
                st.build_storage_hash_index(base, 2).expect("base").0,
                storage_root
            );
            assert_eq!(
                st.build_storage_hash_index(sibling, 2).expect("sibling").0,
                *EMPTY_TRIE_HASH
            );
            assert_eq!(
                st.build_account_hash_index(2).expect("recovered state").0,
                root
            );
        }
    }

    /// P1-1 + P1-3 regression test:
    /// 1. Commit manifest M0, trigger compaction of M0's segments, and simulate a crash BEFORE
    ///    manifest M1 is written -> reopening M0 MUST succeed with 100% of M0's committed slots!
    /// 2. Corrupt an internal record byte (`vlen = 255`) inside a committed segment while keeping
    ///    valid header/footer framing -> reopening MUST recover cleanly (`None`) instead of crashing!
    #[test]
    fn compaction_retains_committed_generation_until_manifest_and_corrupt_record_recovers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging_path = dir.path().join("stage");
        let genesis = H256::repeat_byte(0x77);
        let acct = H256::repeat_byte(0x2a);
        let shard = shard_for_account(acct);

        // 1. Write 4 runs and commit manifest M0.
        {
            let mut staging = SnapFlatStaging::open_fresh(staging_path.clone()).expect("fresh");
            staging.storage_run_limit = MAX_RUNS_PER_SHARD;
            for i in 0u64..4 {
                staging
                    .write_storage_batch(
                        shard,
                        vec![(acct, keccak(i.to_be_bytes()), U256::from(i + 1))],
                    )
                    .expect("write m0");
            }
            let mut verified = VerifiedStorageRoots::new();
            verified.insert(acct, H256::repeat_byte(0x99));
            staging
                .commit_manifest(
                    genesis,
                    true,
                    10,
                    H256::repeat_byte(0x10),
                    H256::repeat_byte(0x20),
                    &verified,
                )
                .expect("commit M0");

            // 2. Write enough additional runs past MAX_RUNS_PER_SHARD so compaction ACTUALLY
            //    compacts M0's committed segments WITHOUT committing M1 (P2-1).
            for i in 4u64..(MAX_RUNS_PER_SHARD as u64 + 7) {
                staging
                    .write_storage_batch(
                        shard,
                        vec![(acct, keccak(i.to_be_bytes()), U256::from(i + 1))],
                    )
                    .expect("write post-m0");
            }
            let retired_count = staging.retired_committed_files.lock().expect("lock").len();
            assert!(
                retired_count > 0,
                "compaction MUST have compacted M0 committed files and retained them in retired_committed_files"
            );
            assert!(
                staging.storage_shards[shard].read().expect("r").runs.len() <= MAX_RUNS_PER_SHARD,
                "shard must have compacted down to <= MAX_RUNS_PER_SHARD"
            );
        }

        // Reopen: M0 MUST still open cleanly with all 4 M0 slots intact!
        let (resumed_staging, resumed_prog) =
            SnapFlatStaging::open_or_resume(staging_path.clone(), genesis).expect("resume M0");
        assert!(
            resumed_prog.is_some(),
            "crash between compaction and M1 commit MUST preserve committed M0 generation (P1-1)"
        );
        let slots = resumed_staging
            .scan_slots_range(acct, H256::zero(), H256::repeat_byte(0xff))
            .expect("scan M0");
        assert_eq!(slots.len(), 4);
        drop(resumed_staging);

        // 3. Corrupt the v3 tag/value-length byte inside a committed storage segment (valid
        //    header/footer, invalid internal record tag = 0xff) -> open_or_resume must recover
        //    cleanly (P1-3).
        let seg0 = storage_shard_dir(&staging_path, shard).join("run_000000.seg");
        let mut raw = fs::read(&seg0).expect("read seg0");
        raw[SEG_HEADER_LEN as usize] = 0xff;
        fs::write(&seg0, raw).expect("write corrupt seg0");

        let (_fresh, after_corrupt) = SnapFlatStaging::open_or_resume(staging_path, genesis)
            .expect("recover from corrupt rec");
        assert!(
            after_corrupt.is_none(),
            "structurally corrupt internal record must invalidate checkpoint cleanly instead of fatal startup error (P1-3)"
        );
    }

    /// Regression test: incremental `FlatAccountHashIndex::refresh_dirty` and
    /// `FlatStorageHashIndex::refresh_dirty` recompute ONLY dirty leaf buckets (zero full-shard
    /// rescan) and match full `build_*_hash_index` + reference `Trie` bit-for-bit across
    /// upserts, deletions, single-key collapses, and shared-prefix extensions.
    #[test]
    fn incremental_hash_index_refresh_matches_full_recompute_bit_for_bit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging = SnapFlatStaging::open_fresh(dir.path().join("inc_stage")).expect("open");

        // Populate 2,000 accounts across all 16 shards (plus a deliberate shared-prefix pair).
        let mut ref_accounts: BTreeMap<H256, AccountState> = BTreeMap::new();
        let mut batch = Vec::new();
        for i in 0u64..2_000 {
            let k = keccak(i.to_be_bytes());
            let a = make_account(i, i * 13 + 7);
            ref_accounts.insert(k, a);
            batch.push((k, a));
        }
        let mut ext_a = H256::zero();
        ext_a.0[0] = 0xf0;
        ext_a.0[1] = 0x12;
        ext_a.0[2] = 0x34;
        ext_a.0[3] = 0x51;
        let mut ext_b = ext_a;
        ext_b.0[3] = 0x52;
        ref_accounts.insert(ext_a, make_account(10, 1000));
        ref_accounts.insert(ext_b, make_account(20, 2000));
        batch.push((ext_a, make_account(10, 1000)));
        batch.push((ext_b, make_account(20, 2000)));

        for (shard, entries) in partition_accounts_by_shard(batch).into_iter().enumerate() {
            staging.write_account_batch(shard, entries).expect("write");
        }

        let (initial_root, mut acct_idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("build initial");
        assert_eq!(acct_idx.root_hash(), Some(initial_root));

        // Mutate just 3 accounts and delete 1 (collapsing ext_a/ext_b to a single leaf!).
        let mut touched_keys = Vec::new();
        for i in 0u64..3 {
            let k = keccak(i.to_be_bytes());
            let upd = make_account(i + 500, i * 999 + 1);
            staging.upsert_account(k, upd).expect("upsert");
            acct_idx.invalidate_key(k);
            ref_accounts.insert(k, upd);
            touched_keys.push(k);
        }
        let (del_lo, del_hi) = (ext_b, ext_b);
        staging
            .delete_account_range(del_lo, del_hi, None, |del| {
                acct_idx.invalidate_key(del);
                ref_accounts.remove(&del);
                Ok(())
            })
            .expect("delete ext_b");
        touched_keys.push(ext_b);

        let expected_dirty_buckets: HashSet<usize> = touched_keys
            .iter()
            .map(|k| key_prefix_index(*k, acct_idx.max_depth()))
            .collect();
        let refreshed = acct_idx.refresh_dirty(&staging).expect("refresh dirty");
        assert_eq!(
            refreshed,
            expected_dirty_buckets.len(),
            "must recompute ONLY dirty depth-N buckets, never rescan all shards"
        );
        assert!(!acct_idx.has_dirty());

        let (full_root, full_idx) = staging
            .build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            .expect("full rebuild");
        let mut ref_trie = Trie::empty_in_memory();
        for (k, a) in &ref_accounts {
            ref_trie
                .insert(k.0.to_vec(), a.encode_to_vec())
                .expect("insert");
        }
        let expected_root = ref_trie.hash_no_commit(&NativeCrypto);
        assert_eq!(acct_idx.root_hash(), Some(expected_root));
        assert_eq!(full_root, expected_root);
        // Verify bit-for-bit equality at every cached depth (0..=max_depth)!
        assert_eq!(acct_idx.hashes, full_idx.hashes);
        assert_eq!(acct_idx.kinds, full_idx.kinds);

        // Now verify `FlatStorageHashIndex::refresh_dirty` bit-for-bit as well!
        let contract = keccak(b"incremental-storage-contract");
        let shard = shard_for_account(contract);
        let mut ref_slots: BTreeMap<H256, U256> = BTreeMap::new();
        let mut slot_batch = Vec::new();
        for i in 0u64..400 {
            let s = keccak(i.to_be_bytes());
            let v = U256::from(i + 1);
            ref_slots.insert(s, v);
            slot_batch.push((contract, s, v));
        }
        staging
            .write_storage_batch(shard, slot_batch)
            .expect("write slots");

        let (s_init_root, mut stor_idx) = staging
            .build_storage_hash_index(contract, STORAGE_HASH_CACHE_DEPTH)
            .expect("build storage idx");
        assert_eq!(stor_idx.root_hash(), Some(s_init_root));

        let s_upd = keccak(7u64.to_be_bytes());
        let s_del = keccak(8u64.to_be_bytes());
        staging
            .upsert_slot(contract, s_upd, U256::from(424242))
            .expect("upd slot");
        staging
            .upsert_slot(contract, s_del, U256::zero())
            .expect("del slot");
        ref_slots.insert(s_upd, U256::from(424242));
        ref_slots.remove(&s_del);
        stor_idx.invalidate_key(s_upd);
        stor_idx.invalidate_key(s_del);

        let mut stor_cache = StorageShardReaderCache::new();
        let stor_refreshed = stor_idx
            .refresh_dirty(&staging, &mut stor_cache, contract)
            .expect("refresh storage dirty");
        assert!(stor_refreshed <= 2);

        let (s_full_root, _) = staging
            .build_storage_hash_index(contract, STORAGE_HASH_CACHE_DEPTH)
            .expect("full storage rebuild");
        let mut ref_strie = Trie::empty_in_memory();
        for (s, v) in &ref_slots {
            ref_strie
                .insert(s.0.to_vec(), v.encode_to_vec())
                .expect("insert slot");
        }
        let expected_sroot = ref_strie.hash_no_commit(&NativeCrypto);
        assert_eq!(stor_idx.root_hash(), Some(expected_sroot));
        assert_eq!(s_full_root, expected_sroot);
    }

    /// Regression test: tiny healing overlay flushes must NOT trigger multi-GiB compaction stalls
    /// when a shard already holds large runs, and `pick_tiered_compaction_window` caps fan-in.
    #[test]
    fn healing_overlay_flushes_defer_heavy_compaction_of_large_runs() {
        // 48 large runs (512 MiB each) + 2 tiny healing runs (64 KiB each):
        // small-healing window must return None (deferring heavy rewrite!).
        let mut sizes = vec![512 * 1024 * 1024u64; MAX_RUNS_PER_SHARD];
        sizes.push(64 * 1024);
        sizes.push(64 * 1024);
        assert!(
            pick_small_healing_compaction_window(&sizes).is_none(),
            "tiny healing runs (< TIER_COMPACT_MIN_RUNS) must NOT force compaction of 512 MiB runs"
        );

        // Once 4 tiny healing runs accumulate, ONLY those tiny runs are selected!
        sizes.push(64 * 1024);
        sizes.push(64 * 1024);
        assert_eq!(
            pick_small_healing_compaction_window(&sizes),
            Some((MAX_RUNS_PER_SHARD, MAX_RUNS_PER_SHARD + 3))
        );

        // Tiered compaction fan-in is strictly capped at MAX_COMPACT_FAN_IN even with 20 small runs.
        let many_small = vec![4 * 1024 * 1024u64; 20];
        let (s, e) = pick_tiered_compaction_window(&many_small);
        assert_eq!(e - s + 1, MAX_COMPACT_FAN_IN);

        // End-to-end check on SnapFlatStaging: synthetic large-size_bytes runs in shard 0 are
        // untouched when flushing tiny healing overlays up to MAX_HEALING_RUNS_PER_SHARD.
        let dir = tempfile::tempdir().expect("tempdir");
        let staging = SnapFlatStaging::open_fresh(dir.path().join("defer_heal")).expect("open");
        let shard = 0usize;
        for i in 0..MAX_RUNS_PER_SHARD {
            let mut k = H256::zero();
            k.0[31] = i as u8;
            staging
                .write_account_batch(shard, vec![(k, make_account(i as u64, 1))])
                .expect("seed run");
        }
        // Mark seeded runs as large (512 MiB) so healing flush treats them as multi-hundred-MiB runs.
        let seeded_ids: HashSet<u64> = {
            let mut guard = staging.account_shards[shard].write().expect("w");
            for r in &mut guard.runs {
                r.size_bytes = 512 * 1024 * 1024;
            }
            guard.runs.iter().map(|r| r.file_id).collect()
        };

        // Flush 3 tiny healing overlays (runs = MAX_RUNS_PER_SHARD + 3 <= MAX_HEALING_RUNS_PER_SHARD):
        // NONE of the 48 large runs may be rewritten!
        for j in 0..3u8 {
            let mut k = H256::zero();
            k.0[30] = 1;
            k.0[31] = j;
            staging
                .upsert_account(k, make_account(100 + j as u64, 2))
                .expect("upsert");
            staging.flush_account_overlay(shard).expect("flush heal");
        }
        let current_ids: HashSet<u64> = staging.account_shards[shard]
            .read()
            .expect("r")
            .runs
            .iter()
            .map(|r| r.file_id)
            .collect();
        assert!(
            seeded_ids.is_subset(&current_ids),
            "healing overlay flush must NEVER compact large base runs"
        );
    }

    /// Regression test: offloading flat hash index build & incremental refresh to `spawn_blocking`
    /// keeps async Tokio tasks responsive (`< 50 ms` scheduling latency) even on a 2-worker runtime.
    #[test]
    fn tokio_async_tasks_stay_responsive_during_flat_index_rebuild() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build 2-worker runtime");

        rt.block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let staging = std::sync::Arc::new(
                SnapFlatStaging::open_fresh(dir.path().join("rt_stage")).expect("open"),
            );
            let mut batch = Vec::with_capacity(8_000);
            for i in 0u64..8_000 {
                batch.push((keccak(i.to_be_bytes()), make_account(i, i * 3 + 1)));
            }
            for (shard, entries) in partition_accounts_by_shard(batch).into_iter().enumerate() {
                staging.write_account_batch(shard, entries).expect("write");
            }

            let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let done_hb = done.clone();
            let heartbeat = tokio::spawn(async move {
                let mut max_jitter = std::time::Duration::ZERO;
                let mut ticks = 0u32;
                while !done_hb.load(std::sync::atomic::Ordering::Acquire) {
                    let t0 = Instant::now();
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    let elapsed = t0.elapsed();
                    let jitter = elapsed.saturating_sub(std::time::Duration::from_millis(5));
                    if jitter > max_jitter {
                        max_jitter = jitter;
                    }
                    ticks += 1;
                }
                (ticks, max_jitter)
            });

            let st = staging.clone();
            let (_, mut idx) = tokio::task::spawn_blocking(move || {
                st.build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
            })
            .await
            .expect("join")
            .expect("build");

            for i in 0u64..32 {
                let k = keccak(i.to_be_bytes());
                staging
                    .upsert_account(k, make_account(i + 999, i * 5))
                    .expect("upsert");
                idx.invalidate_key(k);
            }
            let st2 = staging.clone();
            let _refreshed = tokio::task::spawn_blocking(move || idx.refresh_dirty(&st2))
                .await
                .expect("join refresh")
                .expect("refresh");

            done.store(true, std::sync::atomic::Ordering::Release);
            let (ticks, max_jitter) = heartbeat.await.expect("heartbeat join");
            assert!(ticks > 0, "heartbeat task must have run during rebuild");
            assert!(
                max_jitter < std::time::Duration::from_millis(50),
                "Tokio worker scheduling jitter ({max_jitter:?}) exceeded 50 ms during flat index rebuild"
            );
        });
    }

    #[test]
    fn compact_v3_storage_segment_size_savings_resume_and_random_seeks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("stage_v3");
        let genesis = keccak(b"v3-genesis");
        let staging = SnapFlatStaging::open_fresh(root.clone()).expect("open fresh");

        // Create 4 contracts in shard 0 with 1,500 slots each (> STORAGE_SPARSE_INDEX_STRIDE = 1024
        // so sparse-index boundary full-account records are exercised on seek and resume!).
        let mut contracts: Vec<(H256, Vec<(H256, U256)>)> = Vec::new();
        let mut batch = Vec::new();
        for c in 0u8..4 {
            let mut acct = [0u8; 32];
            acct[0] = 0x05; // shard 0
            acct[1] = c + 1;
            let acct_h = H256(acct);
            let mut slots = Vec::with_capacity(1_500);
            for s in 0u64..1_500 {
                let slot_h = keccak((u64::from(c) * 100_000 + s).to_be_bytes());
                let val = if s % 5 == 0 {
                    // >8 bytes U256 exercises full big-endian path
                    U256::from_big_endian(&keccak((s + 7).to_be_bytes()).0)
                } else {
                    // <=8 bytes U256 exercises fast 64-bit decode path
                    U256::from(s + 1)
                };
                slots.push((slot_h, val));
                batch.push((acct_h, slot_h, val));
            }
            slots.sort_by_key(|(k, _)| *k);
            contracts.push((acct_h, slots));
        }

        staging.write_storage_batch(0, batch).expect("write v3");
        staging
            .commit_manifest(
                genesis,
                true,
                1,
                H256::zero(),
                H256::zero(),
                &VerifiedStorageRoots::new(),
            )
            .expect("commit manifest");

        // Verify v3 segment is significantly smaller than uncompressed v2 (~65B+val/slot).
        let disk_bytes = staging.disk_usage_bytes();
        // 6,000 slots in v2 would be >= 6000 * (65 + 4) = ~414 KiB; v3 elides 32B/slot -> < 310 KiB.
        assert!(
            disk_bytes < 320 * 1024,
            "v3 compact storage segment expected < 320 KiB, got {disk_bytes} bytes"
        );

        drop(staging);
        let (resumed, prog) =
            SnapFlatStaging::open_or_resume(root, genesis).expect("resume v3 staging");
        assert!(prog.is_some(), "v3 manifest must resume cleanly");

        // Verify random seeks via `scan_slots_range` and `CachedStorageRun` (including past stride 1,024!).
        let mut cache = StorageShardReaderCache::new();
        for (acct_h, expected_slots) in &contracts {
            let got = resumed
                .scan_slots_range(*acct_h, H256::zero(), H256::repeat_byte(0xff))
                .expect("scan");
            assert_eq!(&got, expected_slots);
            // Seek straight to slot #1200 (past stride 1024).
            let mid_slot = expected_slots[1_200].0;
            let tail = resumed
                .scan_slots_range(*acct_h, mid_slot, H256::repeat_byte(0xff))
                .expect("scan mid");
            assert_eq!(&tail, &expected_slots[1_200..]);
            assert!(
                resumed
                    .account_has_any_storage_cached(&mut cache, *acct_h)
                    .expect("has storage cached")
            );
        }
    }

    #[test]
    fn legacy_v2_storage_segment_readable_alongside_v3() {
        let dir = tempfile::tempdir().expect("tempdir");
        let seg_dir = dir.path().join("segs");
        fs::create_dir_all(&seg_dir).expect("mkdir");

        // Manually write a valid legacy v2 storage segment file.
        let v2_path = seg_path(&seg_dir, 1);
        let acct = H256::from_low_u64_be(0x01);
        let s1 = H256::from_low_u64_be(10);
        let s2 = H256::from_low_u64_be(20);
        {
            let file = File::create(&v2_path).expect("create v2");
            let mut w = BufWriter::new(file);
            write_seg_header_with_version(&mut w, STORAGE_SEG_MAGIC, STORAGE_SEG_VERSION_V2)
                .expect("hdr");
            let mut vbuf = [0u8; 32];
            for (slot, val) in [(s1, U256::from(42)), (s2, U256::from(99))] {
                let vlen = encode_u256_minimal_be(val, &mut vbuf);
                w.write_all(&acct.0).unwrap();
                w.write_all(&slot.0).unwrap();
                w.write_all(&[vlen as u8]).unwrap();
                w.write_all(&vbuf[..vlen]).unwrap();
            }
            write_seg_footer(&mut w, 2).expect("ftr");
        }

        let meta =
            index_storage_run_file(&v2_path, 1, 1, &tokio_util::sync::CancellationToken::new())
                .expect("index v2")
                .expect("valid v2 meta");
        assert!(!meta.compact_v3);
        let mut iter =
            StorageMergeIter::from_runs_for_compaction(&[meta], false).expect("merge v2");
        let got: Vec<(H256, H256, Option<U256>)> = iter.by_ref().map(|r| r.expect("rec")).collect();
        iter.verify_all_compaction_inputs().expect("verified v2");
        assert_eq!(
            got,
            vec![
                (acct, s1, Some(U256::from(42))),
                (acct, s2, Some(U256::from(99))),
            ]
        );
    }

    #[test]
    fn staging_slot_opener_three_pass_bucket_rewind_and_cache_parity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging = SnapFlatStaging::open_fresh(dir.path().join("stage_3pass")).expect("open");

        // Build 2 D=3 buckets inside shard 0 (bucket 0x000 and bucket 0x001), mixing:
        // - EOAs (no storage)
        // - Single-run small contracts
        // - Multi-run contracts with overwrites & tombstones (exercising Pass 1 -> Pass 2a -> Pass 2b!)
        let make_acct = |b1: u8, id: u8| {
            let mut raw = [0u8; 32];
            raw[0] = 0x00;
            raw[1] = b1;
            raw[31] = id;
            H256(raw)
        };
        let b0_eoa1 = make_acct(0x00, 1);
        let b0_small = make_acct(0x00, 2);
        let b0_eoa2 = make_acct(0x00, 3);
        let b0_multi_a = make_acct(0x00, 4);
        let b0_multi_b = make_acct(0x00, 5);
        let b0_eoa3 = make_acct(0x00, 6);

        let b1_eoa1 = make_acct(0x10, 1);
        let b1_large = make_acct(0x10, 2);

        // Run 1: initial slots for b0_small, b0_multi_a, b0_multi_b, b1_large.
        let mut run1 = Vec::new();
        for i in 1u64..=10 {
            run1.push((b0_small, keccak((100 + i).to_be_bytes()), U256::from(i)));
        }
        for i in 1u64..=120 {
            run1.push((b0_multi_a, keccak((200 + i).to_be_bytes()), U256::from(i)));
        }
        for i in 1u64..=80 {
            run1.push((b0_multi_b, keccak((300 + i).to_be_bytes()), U256::from(i)));
        }
        for i in 1u64..=5_000 {
            run1.push((b1_large, keccak((10_000 + i).to_be_bytes()), U256::from(i)));
        }
        staging.write_storage_batch(0, run1).expect("run 1");

        // Run 2: overwrite + add slots on b0_multi_a & b0_multi_b, plus tombstone on b0_multi_a.
        let mut run2 = Vec::new();
        for i in 1u64..=20 {
            run2.push((
                b0_multi_a,
                keccak((200 + i).to_be_bytes()),
                U256::from(9_000 + i),
            ));
        }
        for i in 1u64..=10 {
            run2.push((
                b0_multi_b,
                keccak((400 + i).to_be_bytes()),
                U256::from(5_000 + i),
            ));
        }
        staging.write_storage_batch(0, run2).expect("run 2");
        // Write a tombstone into overlay then flush so run 3 has a deletion.
        staging
            .upsert_slot(b0_multi_a, keccak(201u64.to_be_bytes()), U256::zero())
            .expect("tombstone");
        staging.flush_all_overlays().expect("flush");

        let expected = |acct: H256| -> Vec<(H256, U256)> {
            staging
                .scan_slots_range(acct, H256::zero(), H256::repeat_byte(0xff))
                .expect("scan")
        };

        let mut opener = StagingSlotOpener::new_read_only(&staging);
        let read_open = |opener: &mut StagingSlotOpener<'_>, acct: H256| -> Vec<(H256, U256)> {
            opener
                .open_slots(acct)
                .expect("open")
                .map(|r| r.expect("slot"))
                .collect()
        };

        // Bucket 0 Pass 1 (strictly ascending).
        for acct in [b0_eoa1, b0_small, b0_eoa2, b0_multi_a, b0_multi_b, b0_eoa3] {
            assert_eq!(read_open(&mut opener, acct), expected(acct));
        }
        // Bucket 0 Pass 2a + Pass 2b for b0_multi_a (rewind #1 -> populates last_rewind_cache; rewind #2 -> RAM hit!).
        assert_eq!(read_open(&mut opener, b0_multi_a), expected(b0_multi_a));
        assert_eq!(read_open(&mut opener, b0_multi_a), expected(b0_multi_a));
        // Bucket 0 Pass 2a + Pass 2b for b0_multi_b (`b0_multi_b > b0_multi_a` yet STILL <= high_water!).
        assert_eq!(read_open(&mut opener, b0_multi_b), expected(b0_multi_b));
        assert_eq!(read_open(&mut opener, b0_multi_b), expected(b0_multi_b));
        // Bucket 0 rewind to an EOA (not in bucket_offsets -> sparse fallback -> empty).
        assert!(read_open(&mut opener, b0_eoa2).is_empty());

        // Bucket 1 Pass 1 (fresh monotonic advance past high_water after earlier-bucket rewinds!).
        assert!(read_open(&mut opener, b1_eoa1).is_empty());
        assert_eq!(read_open(&mut opener, b1_large), expected(b1_large));
        // Bucket 1 Pass 2a + Pass 2b for 5,000-slot single-run contract!
        assert_eq!(read_open(&mut opener, b1_large), expected(b1_large));
        assert_eq!(read_open(&mut opener, b1_large), expected(b1_large));
    }

    #[test]
    fn verified_code_set_sharded_dedup_and_cap() {
        let set = VerifiedCodeSet::with_per_bucket_cap(2);
        let mut h1 = [0u8; 32];
        h1[0] = 0x31;
        let mut h2 = [0u8; 32];
        h2[0] = 0x32;
        let mut h3 = [0u8; 32];
        h3[0] = 0x33;
        let mut other_bucket = [0u8; 32];
        other_bucket[0] = 0x91;

        assert!(!set.contains(&H256(h1)));
        set.insert(H256(h1));
        set.insert(H256(h2));
        set.insert(H256(h3)); // exceeds cap=2 in bucket 3 -> ignored safely
        set.insert(H256(other_bucket)); // bucket 9 still has capacity

        assert!(set.contains(&H256(h1)));
        assert!(set.contains(&H256(h2)));
        assert!(!set.contains(&H256(h3)));
        assert!(set.contains(&H256(other_bucket)));
    }

    #[test]
    fn compact_v3_rejects_noncanonical_leading_zero_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let seg_dir = dir.path().join("segs_noncanon");
        fs::create_dir_all(&seg_dir).expect("mkdir");

        // 1. `vlen = 1` with payload `[0x00]` (masquerading zero as live value instead of tombstone)
        //    and `vlen = 2` with payload `[0x00, 0x01]` MUST both be rejected as corrupt (P2-8).
        for (file_id, payload) in [(1u64, &[0x00u8][..]), (2u64, &[0x00u8, 0x01u8][..])] {
            let p = seg_path(&seg_dir, file_id);
            let file = File::create(&p).expect("create");
            let mut w = BufWriter::new(file);
            write_seg_header_with_version(&mut w, STORAGE_SEG_MAGIC, STORAGE_SEG_VERSION_V3)
                .expect("hdr");
            let acct = H256::from_low_u64_be(1);
            let slot = H256::from_low_u64_be(2);
            w.write_all(&[payload.len() as u8]).unwrap();
            w.write_all(&acct.0).unwrap();
            w.write_all(&slot.0).unwrap();
            w.write_all(payload).unwrap();
            write_seg_footer(&mut w, 1).expect("ftr");
            assert!(
                index_storage_run_file(
                    &p,
                    file_id,
                    1,
                    &tokio_util::sync::CancellationToken::new(),
                )
                    .expect("index")
                    .is_none(),
                "non-canonical storage value {payload:?} must be rejected as corrupt"
            );
        }
    }

    #[test]
    fn tiered_compaction_avoids_quadratic_write_amp_on_skewed_mega_shard() {
        // Verify unbounded power-of-8 logarithmic tier boundaries starting at 16 MiB.
        assert_eq!(size_tier(0), 0);
        assert_eq!(size_tier(16 * 1024 * 1024 - 1), 0);
        assert_eq!(size_tier(16 * 1024 * 1024), 1);
        assert_eq!(size_tier(128 * 1024 * 1024 - 1), 1);
        assert_eq!(size_tier(128 * 1024 * 1024), 2);
        assert_eq!(size_tier(1024 * 1024 * 1024), 3);
        assert_eq!(size_tier(8 * 1024 * 1024 * 1024), 4);
        assert_eq!(size_tier(64 * 1024 * 1024 * 1024), 5);

        // Simulates a heavily skewed mega-contract shard absorbing 1,000,000 flushes (~2.08 TiB!)
        // of ~2 MiB each plus intermittent 15 MiB bursts. Same-tier Pass 1 + Universal Compaction
        // minimum-amplification Pass 2 MUST keep run count <= MAX_RUNS_PER_SHARD AND write
        // amplification strictly O(log N) (< 8.0x at 200k flushes / 416 GiB and < 9.5x at 1M / 2 TiB!).
        let mut runs: Vec<u64> = Vec::new();
        let mut raw_bytes: u128 = 0;
        let mut compacted_bytes: u128 = 0;
        for step in 0..1_000_000u64 {
            let flush_sz = if step % 97 == 0 {
                15 * 1024 * 1024
            } else {
                2 * 1024 * 1024
            };
            runs.push(flush_sz);
            raw_bytes += u128::from(flush_sz);
            while runs.len() > MAX_RUNS_PER_SHARD {
                let (s, e) = pick_tiered_compaction_window(&runs);
                assert!(s < e && e < runs.len());
                let merged: u64 = runs[s..=e].iter().sum();
                compacted_bytes += u128::from(merged);
                runs.splice(s..=e, std::iter::once(merged));
            }
            if step + 1 == 200_000 {
                let wa_200k = compacted_bytes as f64 / raw_bytes as f64;
                assert!(
                    wa_200k < 8.0,
                    "expected < 8.0x write amp at 200k flushes (416 GiB), got {wa_200k:.2}x"
                );
            }
        }
        let write_amp = compacted_bytes as f64 / raw_bytes as f64;
        assert!(
            runs.len() <= MAX_RUNS_PER_SHARD,
            "run count exceeded MAX_RUNS_PER_SHARD: {}",
            runs.len()
        );
        assert!(
            write_amp < 9.5,
            "expected O(log N) write amplification (< 9.5x at 1M flushes / 2.08 TiB), got {write_amp:.2}x (final runs={})",
            runs.len()
        );
    }

    #[test]
    fn account_bloom_filter_skips_absent_runs_without_false_negatives_and_recovers_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let stage_dir = dir.path().join("bloom_stage");
        let genesis_hash = keccak(b"bloom-genesis");
        let staging = SnapFlatStaging::open_fresh(stage_dir.clone()).unwrap();

        // Write 512 distinct accounts in shard 0 (well under ACCOUNT_BLOOM_MAX_DISTINCT_ACCOUNTS).
        let mut present = Vec::with_capacity(512);
        let mut batch = Vec::with_capacity(512);
        for i in 0u64..512 {
            let mut h = keccak((0xA5u64 << 48 | i).to_be_bytes());
            h.0[0] = 0; // one byte-shard, so one run
            present.push(h);
            batch.push((h, keccak(i.to_be_bytes()), U256::from(i + 1)));
        }
        staging.write_storage_batch(0, batch).unwrap();
        staging
            .commit_manifest(
                genesis_hash,
                true,
                1,
                H256::zero(),
                H256::zero(),
                &VerifiedStorageRoots::new(),
            )
            .unwrap();

        let bloom = {
            let guard = staging.storage_shard(0).unwrap().read().unwrap();
            assert_eq!(guard.runs.len(), 1);
            guard.runs[0]
                .account_bloom
                .as_ref()
                .expect("expected bloom filter for 512-account run")
                .clone()
        };
        for &acct in &present {
            assert!(bloom.may_contain(acct), "zero false negatives allowed");
        }
        let mut false_positives = 0usize;
        for i in 10_000u64..12_000 {
            let mut h = keccak((0x5Au64 << 48 | i).to_be_bytes());
            h.0[0] &= 0x0f;
            if bloom.may_contain(h) {
                false_positives += 1;
            }
        }
        assert!(
            false_positives < 40,
            "expected <2% false positive rate across 2,000 absent probes, got {false_positives}/2000"
        );

        // Verify cached lookup returns exact presence for present & absent accounts AND survives reopen.
        let mut cache = StorageShardReaderCache::new();
        for &acct in present.iter().take(32) {
            assert!(
                staging
                    .account_has_any_storage_cached(&mut cache, acct)
                    .unwrap()
            );
        }
        for i in 20_000u64..20_032 {
            let mut h = keccak((0x5Bu64 << 48 | i).to_be_bytes());
            h.0[0] &= 0x0f;
            assert!(
                !staging
                    .account_has_any_storage_cached(&mut cache, h)
                    .unwrap()
            );
        }
        drop(cache);
        drop(staging);

        let (reopened, resumed) = SnapFlatStaging::open_or_resume(stage_dir, genesis_hash).unwrap();
        assert!(resumed.is_some());
        let reopened_bloom = {
            let guard = reopened.storage_shard(0).unwrap().read().unwrap();
            guard.runs[0]
                .account_bloom
                .as_ref()
                .expect("recovered run must rebuild bloom")
                .clone()
        };
        for &acct in &present {
            assert!(reopened_bloom.may_contain(acct));
        }
        #[cfg(target_os = "linux")]
        assert!(process_nofile_soft_limit().is_some_and(|l| l >= 256));
        // Verify FD headroom budgeting: high headroom skips pre-ingest compaction (64),
        // moderate headroom strictly obeys the 4,352 FD safety reserve without clamping up to 16,
        // tight headroom compacts down to 1 run/shard (<=32 readers), and exhausted or unprobeable
        // Linux headroom fails explicitly (`None`).
        assert_eq!(
            compute_ingest_run_limit(Some(65_536), Some(2_000), true),
            Some(MANY_STORAGE_RUNS_PER_SHARD + 16)
        );
        assert_eq!(
            compute_ingest_run_limit(Some(8_192), Some(3_712), true),
            Some(4)
        );
        // 32 burst workers double simultaneous account+storage reader FDs (64 readers/run-slot):
        assert_eq!(
            compute_ingest_run_limit_for_workers(Some(8_192), Some(3_712), true, 32),
            Some(2)
        );
        assert_eq!(
            compute_ingest_run_limit_for_workers(Some(65_536), Some(2_000), true, 32),
            Some(MANY_STORAGE_RUNS_PER_SHARD + 16)
        );
        assert_eq!(
            compute_ingest_run_limit(Some(8_192), Some(7_800), true),
            Some(1)
        );
        assert_eq!(
            compute_ingest_run_limit(Some(8_192), Some(8_100), true),
            None
        );
        assert_eq!(
            compute_ingest_run_limit(Some(1_024), Some(200), true),
            Some(1)
        );
        // On Linux (`fd_probe_supported = true`), failing to probe `/proc/self/limits` OR
        // `/proc/self/fd` MUST return `None` (never fall back to a guessed limit).
        assert_eq!(compute_ingest_run_limit(Some(65_536), None, true), None);
        assert_eq!(compute_ingest_run_limit(None, Some(200), true), None);
        assert_eq!(compute_ingest_run_limit(None, None, true), None);
        assert_eq!(
            compute_ingest_run_limit(Some(65_536), None, false),
            Some(MAX_INGEST_RUNS_PER_SHARD)
        );
        assert_eq!(compute_ingest_run_limit(Some(1_024), None, false), Some(1));
        assert_eq!(compute_ingest_run_limit(None, None, false), Some(1));
        assert_eq!(compute_ingest_run_limit(Some(64), None, false), None);
        // Verify live FD-headroom budgeting for retained unsynced segment FDs.
        assert_eq!(
            unsynced_fd_cap_for_headroom(Some(65_536), Some(2_000), true),
            MAX_RUNS_PER_SHARD
        );
        assert_eq!(
            unsynced_fd_cap_for_headroom(Some(8_192), Some(2_000), true),
            MAX_RUNS_PER_SHARD
        );
        assert_eq!(
            unsynced_fd_cap_for_headroom(Some(8_192), Some(4_500), true),
            MAX_UNSYNCED_FDS_PER_SHARD
        );
        assert_eq!(
            unsynced_fd_cap_for_headroom(Some(8_192), Some(7_500), true),
            0
        );
        assert_eq!(
            unsynced_fd_cap_for_headroom(Some(1_024), Some(200), true),
            MAX_UNSYNCED_FDS_PER_SHARD
        );
        assert_eq!(
            unsynced_fd_cap_for_headroom(Some(1_024), Some(700), true),
            0
        );
        // When `/proc/self/limits` or `/proc/self/fd` fails on Linux, cap MUST drop to 0.
        assert_eq!(unsynced_fd_cap_for_headroom(Some(65_536), None, true), 0);
        assert_eq!(unsynced_fd_cap_for_headroom(None, Some(200), true), 0);
        assert_eq!(
            unsynced_fd_cap_for_headroom(Some(65_536), None, false),
            MAX_UNSYNCED_FDS_PER_SHARD
        );
        // Verify `compute_effective_fd_headroom` fails explicitly on missing Linux probes and
        // deducts external reserve + retained writers + open readers + reservations on non-Linux.
        assert_eq!(
            compute_effective_fd_headroom(None, Some(100), true, 0, 0, 0),
            None
        );
        assert_eq!(
            compute_effective_fd_headroom(Some(1_024), None, true, 0, 0, 0),
            None
        );
        assert_eq!(
            compute_effective_fd_headroom(Some(1_024), Some(990), true, 6, 0, 0),
            Some(12)
        );
        assert_eq!(
            compute_effective_fd_headroom(None, None, false, 10, 100, 150),
            Some(252)
        );

        // Verify cross-shard drain clears retained unsynced FDs across ALL shards, not only the
        // currently active shard. Attach `pending_sync_file` explicitly so the test is
        // deterministic regardless of the host environment's `RLIMIT_NOFILE`.
        let mut acct_s1 = keccak(b"cross-shard-drain-s1");
        acct_s1.0[0] = (acct_s1.0[0] & 0x0f) | 0x10;
        let mut acct_s2 = keccak(b"cross-shard-drain-s2");
        acct_s2.0[0] = (acct_s2.0[0] & 0x0f) | 0x20;
        let slot = keccak(b"slot-0");
        reopened
            .write_storage_batch(1, vec![(acct_s1, slot, U256::from(1))])
            .unwrap();
        reopened
            .write_storage_batch(2, vec![(acct_s2, slot, U256::from(2))])
            .unwrap();
        for s in [1usize, 2usize] {
            let mut guard = reopened.storage_shard(s).unwrap().write().unwrap();
            let path = guard.runs[0].path.clone();
            guard.runs[0].pending_sync_file = Some(Arc::new(PendingSyncFile::new_unleased(
                File::open(&path).unwrap(),
            )));
        }
        reopened.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
        assert!(
            reopened.storage_shard(1).unwrap().read().unwrap().runs[0]
                .pending_sync_file
                .is_none()
        );
        assert!(
            reopened.storage_shard(2).unwrap().read().unwrap().runs[0]
                .pending_sync_file
                .is_none()
        );
    }

    #[test]
    fn compaction_rejects_corrupted_uncommitted_account_and_storage_runs() {
        use std::io::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let genesis_hash = H256::repeat_byte(0x44);
        let (staging, _) =
            SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash).unwrap();

        // Write 5 uncommitted account runs and 5 uncommitted storage runs into shard 0.
        for run_idx in 0u64..5 {
            let mut acct = keccak((0xA1u64 << 48 | run_idx).to_be_bytes());
            acct.0[0] &= 0x0f;
            let state = AccountState {
                nonce: run_idx.saturating_add(1),
                balance: U256::from(1_000_000u64.saturating_add(run_idx)),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCAK_HASH,
            };
            staging.write_account_batch(0, vec![(acct, state)]).unwrap();

            let slot = keccak((0xB2u64 << 48 | run_idx).to_be_bytes());
            staging
                .write_storage_batch(0, vec![(acct, slot, U256::from(0x1234_5678u64 + run_idx))])
                .unwrap();
        }

        // Flip 1 byte inside an account balance payload of uncommitted run 1 while preserving
        // exact file size, framing, header, and footer — simulating silent page-cache/writeback
        // corruption that framing-only checks would miss!
        let acct_run_path = {
            let guard = staging.account_shard(0).unwrap().read().unwrap();
            assert_eq!(guard.runs.len(), 5);
            guard.runs[1].path.clone()
        };
        {
            let mut f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&acct_run_path)
                .unwrap();
            // The last byte of the last record, which is the lowest one of a balance.
            let offset = f.metadata().unwrap().len() - SEG_FOOTER_LEN - 1;
            f.seek(SeekFrom::Start(offset)).unwrap();
            let mut b = [0u8; 1];
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0x01;
            f.seek(SeekFrom::Start(offset)).unwrap();
            f.write_all(&b).unwrap();
        }
        {
            let _io = staging.account_io_lock(0).unwrap().lock().unwrap();
            let err = staging.compact_account_shard_to_limit_locked(0, false, 1);
            assert!(
                err.is_err(),
                "account compaction MUST fail when an uncommitted input run fails SHA-256 verification"
            );
        }
        // Original 5 runs must remain untouched (none unlinked on failed compaction).
        {
            let guard = staging.account_shard(0).unwrap().read().unwrap();
            assert_eq!(guard.runs.len(), 5);
        }

        // Now flip 1 byte inside a storage value payload of uncommitted storage run 1!
        let stor_run_path = {
            let guard = staging.storage_shard(0).unwrap().read().unwrap();
            assert_eq!(guard.runs.len(), 5);
            guard.runs[1].path.clone()
        };
        {
            let mut f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&stor_run_path)
                .unwrap();
            // Offset 12 (header) + 65 (v3 full record head) + 3 (value LSB) = 80.
            f.seek(SeekFrom::Start(80)).unwrap();
            let mut b = [0u8; 1];
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0x01;
            f.seek(SeekFrom::Start(80)).unwrap();
            f.write_all(&b).unwrap();
        }
        {
            let _io = staging.storage_io_lock(0).unwrap().lock().unwrap();
            let err = staging.compact_storage_shard_to_limit_locked(0, false, 1);
            assert!(
                err.is_err(),
                "storage compaction MUST fail when an uncommitted input run fails SHA-256 verification"
            );
        }
        {
            let guard = staging.storage_shard(0).unwrap().read().unwrap();
            assert_eq!(guard.runs.len(), 5);
        }
    }

    #[test]
    fn resume_rejects_corrupted_committed_account_and_storage_segments() {
        use std::io::Write as _;

        // 1. Corrupt a committed STORAGE segment after manifest commit, reopen across restart,
        //    and verify the persisted SHA-256 rejects resuming the corrupted checkpoint.
        for corrupt_storage in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let genesis_hash = H256::repeat_byte(0x55);
            let (staging, _) =
                SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash).unwrap();

            for run_idx in 0u64..3 {
                let mut acct = keccak((0xC3u64 << 48 | run_idx).to_be_bytes());
                acct.0[0] &= 0x0f;
                let state = AccountState {
                    nonce: run_idx.saturating_add(1),
                    balance: U256::from(2_000_000u64.saturating_add(run_idx)),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                };
                staging.write_account_batch(0, vec![(acct, state)]).unwrap();
                let slot = keccak((0xD4u64 << 48 | run_idx).to_be_bytes());
                staging
                    .write_storage_batch(
                        0,
                        vec![(acct, slot, U256::from(0x5678_1234u64 + run_idx))],
                    )
                    .unwrap();
            }

            let verified = VerifiedStorageRoots::default();
            staging
                .commit_manifest(
                    genesis_hash,
                    true,
                    123,
                    H256::repeat_byte(0x11),
                    H256::repeat_byte(0x22),
                    &verified,
                )
                .unwrap();

            let target_path = if corrupt_storage {
                staging.storage_shard(0).unwrap().read().unwrap().runs[1]
                    .path
                    .clone()
            } else {
                staging.account_shard(0).unwrap().read().unwrap().runs[1]
                    .path
                    .clone()
            };
            drop(staging);

            // Flip 1 interior payload byte while preserving framing, count, ordering, and EOF.
            {
                let mut f = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&target_path)
                    .unwrap();
                let offset = f.metadata().unwrap().len() - SEG_FOOTER_LEN - 1;
                f.seek(SeekFrom::Start(offset)).unwrap();
                let mut b = [0u8; 1];
                f.read_exact(&mut b).unwrap();
                b[0] ^= 0x01;
                f.seek(SeekFrom::Start(offset)).unwrap();
                f.write_all(&b).unwrap();
                f.sync_data().unwrap();
            }

            let (_reopened, progress) =
                SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash).unwrap();
            assert!(
                progress.is_none(),
                "reopening MUST reject committed {} segment whose interior byte was corrupted",
                if corrupt_storage {
                    "storage"
                } else {
                    "account"
                }
            );
        }
    }

    #[test]
    fn manifest_v3_rejects_metadata_corruption_legacy_v2_and_trailing_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let genesis_hash = H256::repeat_byte(0x66);
        let (staging, _) =
            SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash).unwrap();

        let mut verified = VerifiedStorageRoots::default();
        for run_idx in 0u64..2 {
            let mut acct = keccak((0xF1u64 << 48 | run_idx).to_be_bytes());
            acct.0[0] &= 0x0f;
            let state = AccountState {
                nonce: run_idx.saturating_add(1),
                balance: U256::from(100u64.saturating_add(run_idx)),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCAK_HASH,
            };
            staging.write_account_batch(0, vec![(acct, state)]).unwrap();
            verified
                .try_insert(acct, keccak((0xF9u64 << 48 | run_idx).to_be_bytes()))
                .unwrap();
        }
        staging
            .commit_manifest(
                genesis_hash,
                true,
                777,
                H256::repeat_byte(0x33),
                H256::repeat_byte(0x44),
                &verified,
            )
            .unwrap();
        drop(staging);

        let manifest_path = tmp.path().join("manifest.bin");
        let valid_bytes = fs::read(&manifest_path).unwrap();
        let body_len = valid_bytes.len().saturating_sub(32);

        // 1. Independently mutating header fields (`accounts_complete` @ 44, `pivot_number` @ 45),
        //    a persisted run digest (@ 137), and a non-empty `verified_storage_roots` entry MUST
        //    all fail the full-manifest SHA-256 checksum (none trigger structural errors first).
        let verified_entry_offset = body_len.saturating_sub(8 + 64);
        for (label, offset) in [
            ("accounts_complete", 44usize),
            ("pivot_number", 45usize),
            ("run_sha256", 117 + 4 + 16),
            ("verified_root_entry", verified_entry_offset),
        ] {
            let mut mutated = valid_bytes.clone();
            mutated[offset] ^= 0x01;
            fs::write(&manifest_path, &mut mutated).unwrap();
            match load_manifest(tmp.path()).unwrap() {
                ManifestLoadOutcome::Corrupt(msg) => assert!(
                    msg.contains("SHA-256"),
                    "{label} mutation must be caught by manifest SHA-256, got: {msg}"
                ),
                _ => panic!("{label} mutation must be rejected"),
            }
        }

        // 2. Isolate structural validation by recomputing a VALID SHA-256 trailer after injecting
        //    a duplicate `file_id` and after injecting a non-increasing `seq`!
        let resign = |bytes: &mut [u8]| {
            let blen = bytes.len().saturating_sub(32);
            let digest: [u8; 32] = Sha256::digest(&bytes[..blen]).into();
            bytes[blen..].copy_from_slice(&digest);
        };
        // Duplicate `file_id`: copy run 0's `file_id` into run 1 (`117 + 4 + 48`).
        let mut dup_fid = valid_bytes.clone();
        let fid0 = dup_fid[121..129].to_vec();
        dup_fid[169..177].copy_from_slice(&fid0);
        resign(&mut dup_fid);
        fs::write(&manifest_path, &dup_fid).unwrap();
        match load_manifest(tmp.path()).unwrap() {
            ManifestLoadOutcome::Corrupt(msg) => assert!(
                msg.contains("duplicate"),
                "duplicate file_id must be rejected by structural check, got: {msg}"
            ),
            _ => panic!("duplicate file_id must be rejected"),
        }
        // Non-increasing `seq`: set run 1's `seq` equal to run 0's `seq` (`117 + 4 + 48 + 8`).
        let mut bad_seq = valid_bytes.clone();
        let seq0 = bad_seq[129..137].to_vec();
        bad_seq[177..185].copy_from_slice(&seq0);
        resign(&mut bad_seq);
        fs::write(&manifest_path, &bad_seq).unwrap();
        match load_manifest(tmp.path()).unwrap() {
            ManifestLoadOutcome::Corrupt(msg) => assert!(
                msg.contains("non-increasing"),
                "non-increasing seq must be rejected by structural check, got: {msg}"
            ),
            _ => panic!("non-increasing seq must be rejected"),
        }

        // 3. Appending a trailing byte past the SHA-256 trailer MUST be rejected.
        let mut with_trailing = valid_bytes.clone();
        with_trailing.push(0xAA);
        fs::write(&manifest_path, &with_trailing).unwrap();
        assert!(matches!(
            load_manifest(tmp.path()).unwrap(),
            ManifestLoadOutcome::Corrupt(_)
        ));

        // 4. Explicit legacy v2 manifest header MUST be rejected by version validation even with
        //    a valid recomputed SHA-256 trailer (isolating version check from checksum failure).
        let mut legacy_v2 = valid_bytes.clone();
        legacy_v2[8..12].copy_from_slice(&MANIFEST_VERSION_V2.to_le_bytes());
        resign(&mut legacy_v2);
        fs::write(&manifest_path, &legacy_v2).unwrap();
        match load_manifest(tmp.path()).unwrap() {
            ManifestLoadOutcome::Corrupt(msg) => assert!(
                msg.contains("legacy manifest version 2"),
                "legacy v2 manifest must be rejected by version check, got: {msg}"
            ),
            _ => panic!("legacy v2 manifest must be rejected"),
        }

        // 5. Restoring the valid v3 manifest loads cleanly and preserves all metadata.
        fs::write(&manifest_path, &valid_bytes).unwrap();
        let (_reopened, progress) =
            SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash).unwrap();
        let progress = progress.unwrap();
        assert_eq!(progress.pivot_number, 777);
        assert_eq!(progress.verified_storage_roots.len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn low_nofile_concurrent_flushes_and_compactions_avoid_emfile() {
        // Subprocess mode under tight `RLIMIT_NOFILE=128`: exercises exact FD boundaries with a
        // bounded wall-clock timeout so any future regression or deadlock fails CI fast:
        // 1. Exact reader saturation + multiple intermediate flushes (`effective_avail = 4`,
        //    3 initial runs, 33,000 live slots > 2 × STORAGE_OVERLAY_FLUSH_LIMIT),
        // 2. Concurrent replacement batches exceeding combined FD headroom (`5 + 5 > 8`),
        // 3. Account healing `delete_account_range_cached` + `inspect_account_branch_cached`
        //    callbacks opening storage readers (`5 + 5 > 8`) + `inspect_storage_branch_cached`
        //    exceeding `STORAGE_HEAL_BATCH_FLUSH_LIMIT` (33,000 tombstones),
        // 4. Simultaneous live streaming readers + concurrent shard writers/compactions +
        //    multi-shard `build_account_hash_index`/`refresh_dirty` + `commit_manifest`/reopen
        //    under `effective_avail = 4 < SHARD_COUNT`.
        const CHILD_ENV: &str = "ETHREX_TEST_LOW_NOFILE_COMPACTION_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let occupy_until_effective = |target_eff: u64| -> Vec<File> {
                let soft = process_nofile_soft_limit().unwrap();
                let current = process_open_fd_count().unwrap();
                let slack = if soft >= 512 { 16u64 } else { 4u64 };
                let to_occupy = soft
                    .saturating_sub(current)
                    .saturating_sub(target_eff.saturating_add(slack));
                (0..to_occupy)
                    .map(|_| File::open("/dev/null").unwrap())
                    .collect()
            };

            let tmp = tempfile::tempdir().unwrap();
            let genesis_hash = H256::repeat_byte(0x77);
            let (staging, _) =
                SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash).unwrap();
            let staging = Arc::new(staging);

            // --- Case 1: Exact reader saturation + multiple intermediate flushes (3 runs,
            // 33,000 slots > 2 × STORAGE_OVERLAY_FLUSH_LIMIT, effective_avail = 4). ---
            let mut mega_acct = keccak(b"low-nofile-mega-acct-33k");
            mega_acct.0[0] &= 0x0f; // shard 0
            for run_idx in 0u64..3 {
                let start = run_idx.saturating_mul(11_000);
                let end = start.saturating_add(11_000);
                let slots: Vec<(H256, H256, U256)> = (start..end)
                    .map(|i| (mega_acct, keccak(i.to_be_bytes()), U256::from(i + 1)))
                    .collect();
                staging.write_storage_batch(0, slots).unwrap();
            }
            staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
            {
                let _occupied = occupy_until_effective(4);
                staging
                    .clear_accounts_storage_for_replacement_batch(0, &[mega_acct])
                    .unwrap();
                let mut check_cache = StorageShardReaderCache::new();
                assert!(
                    !staging
                        .account_has_any_storage_cached(&mut check_cache, mega_acct)
                        .unwrap()
                );
            }

            // --- Case 2: Concurrent replacement scans exceeding combined FD headroom
            // (shard 1: 5 runs, shard 2: 5 runs, effective_avail = 8 => 5 + 5 > 8). ---
            let mut repl_acct_1 = keccak(b"low-nofile-repl-shard-1");
            repl_acct_1.0[0] = (repl_acct_1.0[0] & 0x0f) | (1u8 << 4);
            let mut repl_acct_2 = keccak(b"low-nofile-repl-shard-2");
            repl_acct_2.0[0] = (repl_acct_2.0[0] & 0x0f) | (2u8 << 4);
            for r in 0u64..5 {
                let s1 = keccak(((1u64 << 48) | r).to_be_bytes());
                let s2 = keccak(((2u64 << 48) | r).to_be_bytes());
                staging
                    .write_storage_batch(1, vec![(repl_acct_1, s1, U256::from(r + 1))])
                    .unwrap();
                staging
                    .write_storage_batch(2, vec![(repl_acct_2, s2, U256::from(r + 1))])
                    .unwrap();
            }
            staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
            {
                let _occupied = occupy_until_effective(8);
                let barrier = Arc::new(std::sync::Barrier::new(2));
                let h1 = {
                    let st = Arc::clone(&staging);
                    let b = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        b.wait();
                        st.clear_accounts_storage_for_replacement_batch(1, &[repl_acct_1])
                            .unwrap();
                    })
                };
                let h2 = {
                    let st = Arc::clone(&staging);
                    let b = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        b.wait();
                        st.clear_accounts_storage_for_replacement_batch(2, &[repl_acct_2])
                            .unwrap();
                    })
                };
                h1.join().expect("concurrent replacement shard 1 panicked");
                h2.join().expect("concurrent replacement shard 2 panicked");
            }
            {
                let mut check_cache = StorageShardReaderCache::new();
                assert!(
                    !staging
                        .account_has_any_storage_cached(&mut check_cache, repl_acct_1)
                        .unwrap()
                );
                assert!(
                    !staging
                        .account_has_any_storage_cached(&mut check_cache, repl_acct_2)
                        .unwrap()
                );
            }

            // --- Case 3: Account healing nested storage callbacks (`5 acct + 5 stor > 8`) +
            // `inspect_storage_branch_cached` exceeding `STORAGE_HEAL_BATCH_FLUSH_LIMIT`. ---
            // Shard 3: 5 account runs (under nibble prefix `0x30` for range delete and `0x31` for
            // branch delete) + 5 storage runs for those accounts.
            let mut range_del_accts = Vec::new();
            let mut branch_del_accts = Vec::new();
            for r in 0u64..5 {
                let mut a_range = keccak(((0x30u64 << 48) | r).to_be_bytes());
                a_range.0[0] = 0x30;
                let mut a_branch = keccak(((0x31u64 << 48) | r).to_be_bytes());
                a_branch.0[0] = 0x31;
                let state = AccountState {
                    nonce: r.saturating_add(1),
                    balance: U256::from(100u64.saturating_add(r)),
                    storage_root: keccak(r.to_be_bytes()),
                    code_hash: *EMPTY_KECCAK_HASH,
                };
                staging
                    .write_account_batch(3, vec![(a_range, state), (a_branch, state)])
                    .unwrap();
                let slot = keccak(((0x73u64 << 48) | r).to_be_bytes());
                staging
                    .write_storage_batch(
                        3,
                        vec![
                            (a_range, slot, U256::from(r + 1)),
                            (a_branch, slot, U256::from(r + 10)),
                        ],
                    )
                    .unwrap();
                range_del_accts.push(a_range);
                branch_del_accts.push(a_branch);
            }
            // Shard 4: one account with 33,000 slots (> STORAGE_HEAL_BATCH_FLUSH_LIMIT = 32,768)
            // all under storage nibble `0x0`, across 3 runs, to exercise `inspect_storage_branch_cached`
            // intermediate flush release under tight headroom (`effective_avail = 5`).
            let mut branch_stor_acct = keccak(b"low-nofile-branch-stor-33k");
            branch_stor_acct.0[0] = (branch_stor_acct.0[0] & 0x0f) | (4u8 << 4);
            for run_idx in 0u64..3 {
                let start = run_idx.saturating_mul(11_000);
                let end = start.saturating_add(11_000);
                let slots: Vec<(H256, H256, U256)> = (start..end)
                    .map(|i| {
                        let mut s = keccak(((0xB4u64 << 48) | i).to_be_bytes());
                        s.0[0] &= 0x0f; // nibble 0 at depth 0
                        (branch_stor_acct, s, U256::from(i + 1))
                    })
                    .collect();
                staging.write_storage_batch(4, slots).unwrap();
            }
            staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
            {
                let _occupied = occupy_until_effective(8);
                let mut acct_cache = AccountShardReaderCache::new();
                let mut stor_cache = StorageShardReaderCache::new();
                let (lo_30, hi_30) = nibble_prefix_range(&Nibbles::from_hex(vec![3, 0]));
                let del_range = staging
                    .delete_account_range_cached(
                        &mut acct_cache,
                        lo_30,
                        hi_30,
                        None,
                        |deleted_batch| {
                            for &del in deleted_batch {
                                staging.delete_slot_range_cached(
                                    &mut stor_cache,
                                    del,
                                    H256::zero(),
                                    H256::repeat_byte(0xff),
                                    None,
                                )?;
                            }
                            stor_cache.clear();
                            Ok(())
                        },
                    )
                    .unwrap();
                assert_eq!(del_range, 5);

                let mut actions = [BranchChildAction::SkipInline; 16];
                actions[1] = BranchChildAction::DeleteEmpty;
                let mut branch_deleted = 0usize;
                staging
                    .inspect_account_branch_cached(
                        &mut acct_cache,
                        &Nibbles::from_hex(vec![3]),
                        &actions,
                        |deleted_batch| {
                            for &del in deleted_batch {
                                branch_deleted = branch_deleted.saturating_add(1);
                                staging.delete_slot_range_cached(
                                    &mut stor_cache,
                                    del,
                                    H256::zero(),
                                    H256::repeat_byte(0xff),
                                    None,
                                )?;
                            }
                            stor_cache.clear();
                            Ok(())
                        },
                    )
                    .unwrap();
                assert_eq!(branch_deleted, 5);
                drop(acct_cache);
                drop(stor_cache);
            }
            // Exact 3-FD boundary (`3 runs + 1 writer = 4 > 3`): proves `inspect_storage_branch_cached`
            // releases `stor_cache` BEFORE flushing at `STORAGE_HEAL_BATCH_FLUSH_LIMIT` (32,768),
            // and `drop(stor_cache)` releases before final `apply_storage_heal_write_batch`.
            {
                let _occupied = occupy_until_effective(3);
                let mut stor_cache = StorageShardReaderCache::new();
                let mut write_batch = StorageHealWriteBatch::default();
                let mut actions = [BranchChildAction::SkipInline; 16];
                actions[0] = BranchChildAction::DeleteEmpty;
                staging
                    .inspect_storage_branch_cached(
                        &mut stor_cache,
                        branch_stor_acct,
                        &Nibbles::default(),
                        &actions,
                        &mut write_batch,
                    )
                    .unwrap();
                drop(stor_cache);
                staging
                    .apply_storage_heal_write_batch(&mut write_batch)
                    .unwrap();
                let mut check_cache = StorageShardReaderCache::new();
                assert!(
                    !staging
                        .account_has_any_storage_cached(&mut check_cache, branch_stor_acct)
                        .unwrap()
                );
            }

            // Case 3b: Exact 3-FD final-apply flush boundary (`16,500` tombstones: >= 16,384
            // overlay flush limit and < 32,768 heal-batch auto-flush limit, so ZERO intermediate
            // flush occurs during `inspect_storage_branch_cached` and the final
            // `apply_storage_heal_write_batch` MUST trigger a disk flush with 3 runs at 3 FDs).
            let mut final_flush_acct = keccak(b"low-nofile-final-apply-16500");
            final_flush_acct.0[0] = (final_flush_acct.0[0] & 0x0f) | (14u8 << 4);
            for run_idx in 0u64..3 {
                let start = run_idx.saturating_mul(5_500);
                let end = start.saturating_add(5_500);
                let slots: Vec<(H256, H256, U256)> = (start..end)
                    .map(|i| {
                        let mut s = keccak(((0xE4u64 << 48) | i).to_be_bytes());
                        s.0[0] &= 0x0f; // nibble 0 at depth 0
                        (final_flush_acct, s, U256::from(i + 1))
                    })
                    .collect();
                staging.write_storage_batch(14, slots).unwrap();
            }
            staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
            {
                let _occupied = occupy_until_effective(3);
                let mut stor_cache = StorageShardReaderCache::new();
                let mut write_batch = StorageHealWriteBatch::default();
                let mut actions = [BranchChildAction::SkipInline; 16];
                actions[0] = BranchChildAction::DeleteEmpty;
                staging
                    .inspect_storage_branch_cached(
                        &mut stor_cache,
                        final_flush_acct,
                        &Nibbles::default(),
                        &actions,
                        &mut write_batch,
                    )
                    .unwrap();
                assert_eq!(write_batch.per_shard[14].len(), 16_500);
                // Releasing `stor_cache` BEFORE `apply_storage_heal_write_batch` is mandatory here
                // (3 cached reader FDs + 1 flush writer FD = 4 > 3 effective FDs).
                drop(stor_cache);
                staging
                    .apply_storage_heal_write_batch(&mut write_batch)
                    .unwrap();
                let mut check_cache = StorageShardReaderCache::new();
                assert!(
                    !staging
                        .account_has_any_storage_cached(&mut check_cache, final_flush_acct)
                        .unwrap()
                );
            }

            // Oversized shard fallback (P1-1 / P1-2): seed 6 runs on shard 13, then drop effective
            // headroom to 4 (< 6) and verify cached storage read + streaming account read both
            // recover via targeted compaction instead of aborting.
            let mut oversized_acct = keccak(b"low-nofile-oversized-shard-13");
            oversized_acct.0[0] = (oversized_acct.0[0] & 0x0f) | (13u8 << 4);
            for r in 0u64..6 {
                let mut acct = keccak(((0xD1u64 << 48) | r).to_be_bytes());
                acct.0[0] = (acct.0[0] & 0x0f) | (13u8 << 4);
                let state = AccountState {
                    nonce: r.saturating_add(1),
                    balance: U256::from(r.saturating_add(1)),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                };
                staging
                    .write_account_batch(13, vec![(acct, state)])
                    .unwrap();
                let slot = keccak(((0xD2u64 << 48) | r).to_be_bytes());
                staging
                    .write_storage_batch(13, vec![(oversized_acct, slot, U256::from(r + 1))])
                    .unwrap();
            }
            staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
            {
                let _occupied = occupy_until_effective(4);
                let mut stor_cache = StorageShardReaderCache::new();
                assert!(
                    staging
                        .account_has_any_storage_cached(&mut stor_cache, oversized_acct)
                        .unwrap()
                );
                drop(stor_cache);
                let mut acct_count = 0usize;
                for item in staging.iter_account_shard_all(13).unwrap() {
                    item.unwrap();
                    acct_count += 1;
                }
                assert_eq!(acct_count, 6);
            }

            // --- Case 4: Simultaneous live streaming readers + concurrent shard writers &
            // compactions + overlapping `build_account_hash_index`/`refresh_dirty` + persistent
            // `StorageShardReaderCache` at the exact 4-FD boundary + `commit_manifest`/reopen
            // with populated `VerifiedStorageRoots`. ---
            let mut seed_acct = keccak(b"low-nofile-seed-acct");
            seed_acct.0[0] = (seed_acct.0[0] & 0x0f) | (5u8 << 4);
            let seed_slot = keccak(b"low-nofile-seed-slot");
            staging
                .write_storage_batch(5, vec![(seed_acct, seed_slot, U256::from(42u64))])
                .unwrap();
            let mut dirty_keys = Vec::new();
            for shard in 0usize..4 {
                let shard_u64 = u64::try_from(shard).unwrap();
                let shard_u8 = u8::try_from(shard).unwrap();
                for r in 0u64..3 {
                    let mut acct = keccak(((0x99u64 << 48) | (shard_u64 << 16) | r).to_be_bytes());
                    acct.0[0] = (acct.0[0] & 0x0f) | (shard_u8 << 4);
                    if r == 0 {
                        dirty_keys.push(acct);
                    }
                    let state = AccountState {
                        nonce: r.saturating_add(1),
                        balance: U256::from(10u64.saturating_add(r)),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    };
                    staging
                        .write_account_batch(shard, vec![(acct, state)])
                        .unwrap();
                }
            }
            staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();

            let mut persistent_cache = StorageShardReaderCache::new();
            assert!(
                staging
                    .account_has_any_storage_cached(&mut persistent_cache, seed_acct)
                    .unwrap()
            );
            let occupied = occupy_until_effective(4);

            // Launch 4 streaming readers, 6 concurrent shard writers + compactions, AND
            // multi-shard `build_account_hash_index`/`refresh_dirty` simultaneously at
            // `effective_avail = 4` behind one shared barrier while `persistent_cache` stays live!
            let shared_barrier = Arc::new(std::sync::Barrier::new(11));
            let reader_handles: Vec<_> = (0usize..4)
                .map(|shard| {
                    let st = Arc::clone(&staging);
                    let b = Arc::clone(&shared_barrier);
                    std::thread::spawn(move || {
                        b.wait();
                        for _ in 0..2 {
                            let mut count = 0usize;
                            for item in st.iter_account_shard_all(shard).unwrap() {
                                item.unwrap();
                                count += 1;
                            }
                            assert!(count >= 3);
                        }
                    })
                })
                .collect();
            let writer_handles: Vec<_> = (6usize..12)
                .map(|shard| {
                    let st = Arc::clone(&staging);
                    let b = Arc::clone(&shared_barrier);
                    std::thread::spawn(move || {
                        b.wait();
                        let shard_u64 = u64::try_from(shard).unwrap();
                        let shard_u8 = u8::try_from(shard).unwrap();
                        for run_idx in 0u64..8 {
                            let mut acct = keccak((shard_u64 << 32 | run_idx).to_be_bytes());
                            acct.0[0] = (acct.0[0] & 0x0f) | (shard_u8 << 4);
                            let slot = keccak((0xE5u64 << 48 | run_idx).to_be_bytes());
                            st.write_storage_batch(
                                shard,
                                vec![(acct, slot, U256::from(100u64 + run_idx))],
                            )
                            .unwrap();
                        }
                        let _io = st.storage_io_lock(shard).unwrap().lock().unwrap();
                        st.compact_storage_shard_to_limit_locked(shard, false, 1)
                            .unwrap();
                    })
                })
                .collect();
            let index_handle = {
                let st = Arc::clone(&staging);
                let b = Arc::clone(&shared_barrier);
                let dirty = dirty_keys.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let (_root, mut acct_idx) = st.build_account_hash_index(1).unwrap();
                    for key in dirty {
                        acct_idx.invalidate_key(key);
                    }
                    let refreshed = acct_idx.refresh_dirty(&st).unwrap();
                    assert_eq!(refreshed, 4);
                })
            };
            for h in reader_handles {
                h.join()
                    .expect("concurrent streaming reader thread panicked");
            }
            for h in writer_handles {
                h.join()
                    .expect("low-NOFILE shard compaction thread panicked");
            }
            index_handle
                .join()
                .expect("concurrent hash-index thread panicked");

            // Persistent reader cache continues serving after concurrent compaction.
            assert!(
                staging
                    .account_has_any_storage_cached(&mut persistent_cache, seed_acct)
                    .unwrap()
            );
            drop(persistent_cache);
            drop(occupied);

            // Manifest commit + resume under tight NOFILE with BOTH:
            // (a) a genuinely 16-shard spilled populated `VerifiedStorageRoots` at `effective_avail = 4`,
            // (b) a genuinely spilled, fully-tombstoned (`len() == 0 && has_spilled_shards()`)
            //     `VerifiedStorageRoots` committed at the EXACT 1-FD boundary (`effective_avail = 1`),
            //     proving `commit_manifest` reserves 1 FD and skips opening tombstoned spill files,
            // (c) `iter_account_shard_all_with_extra_fds(shard, 1)` at `effective_avail = 3`
            //     with a 3-run account shard compacting down to 2 runs so `2 + 1 = 3` fits strictly
            //     within effective headroom without touching kernel slack!
            {
                let spill_tmp = tempfile::tempdir().unwrap();
                let mut verified =
                    VerifiedStorageRoots::with_spill_dir(spill_tmp.path().to_path_buf());
                verified.attach_staging(&staging);
                verified.set_test_spill_limits(4, 32);
                let mut spilled_keys = Vec::new();
                for shard in 0u8..16 {
                    for i in 0u64..8 {
                        let mut k = keccak(((u64::from(shard) << 40) | i).to_be_bytes());
                        k.0[0] = (k.0[0] & 0x0f) | (shard << 4);
                        verified
                            .try_insert(
                                k,
                                keccak(((u64::from(shard) << 40) | (i + 1000)).to_be_bytes()),
                            )
                            .unwrap();
                        spilled_keys.push(k);
                    }
                }
                assert!(verified.has_spilled_shards());
                {
                    let _occupied = occupy_until_effective(4);
                    staging
                        .commit_manifest(
                            genesis_hash,
                            true,
                            999,
                            H256::repeat_byte(0xAA),
                            H256::repeat_byte(0xBB),
                            &verified,
                        )
                        .unwrap();
                    let (_reopened, progress) =
                        SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash)
                            .unwrap();
                    let progress = progress.unwrap();
                    assert_eq!(progress.pivot_number, 999);
                    assert_eq!(progress.verified_storage_roots.len(), spilled_keys.len());
                }

                // Verify `iter_account_shard_all_with_extra_fds(15, 1)` compacts a 3-run shard
                // down to <= 2 runs at `effective_avail = 3`, keeps the unmaterialized extra FD
                // charged in `reserved_fds` (so a competing reservation cannot steal it), AND
                // executes a real pre-reserved spilled lookup against `verified` while `iter` is live!
                for r in 0u64..3 {
                    let mut acct = keccak(((0xF5u64 << 48) | r).to_be_bytes());
                    acct.0[0] = (acct.0[0] & 0x0f) | (15u8 << 4);
                    let state = AccountState {
                        nonce: r.saturating_add(1),
                        balance: U256::from(1u64),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    };
                    staging
                        .write_account_batch(15, vec![(acct, state)])
                        .unwrap();
                }
                staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
                {
                    let _occupied = occupy_until_effective(3);
                    let mut iter = staging
                        .iter_account_shard_all_with_extra_fds(15, 1)
                        .unwrap();
                    // Shard 15 MUST have compacted from 3 runs to <= 2 runs so `runs + 1 <= 3`.
                    let runs_after = staging
                        .account_shard(15)
                        .unwrap()
                        .read()
                        .unwrap()
                        .runs
                        .len();
                    assert!(
                        runs_after <= 2,
                        "expected shard 15 to compact to <= 2 runs for extra_fds=1 at eff=3, got {runs_after}"
                    );
                    // Unmaterialized extra FD MUST remain charged in `reserved_fds` on Linux so
                    // effective headroom is 0 and no competing reservation can steal the spill FD!
                    {
                        let state = staging.fd_budget.state.lock().unwrap();
                        assert_eq!(state.reserved_fds, 1);
                        let (soft, open) = probe_fd_limits_atomic();
                        let eff_now = compute_effective_fd_headroom(
                            soft,
                            open,
                            FD_PROBE_SUPPORTED,
                            state.reserved_fds,
                            state.retained_writer_fds,
                            state.total_open_reader_fds(),
                        )
                        .unwrap();
                        assert_eq!(
                            eff_now, 0,
                            "promised spill FD must leave 0 unreserved effective FDs"
                        );
                    }
                    // Execute a real pre-reserved spilled lookup on shard 15 while `iter` is live!
                    let mut s15_pairs: Vec<(H256, H256)> = spilled_keys
                        .iter()
                        .copied()
                        .filter(|k| shard_for_account(*k) == 15)
                        .map(|k| (k, H256::zero()))
                        .collect();
                    s15_pairs.sort_unstable_by_key(|(k, _)| *k);
                    assert!(!s15_pairs.is_empty());
                    let found = verified
                        .try_lookup_sorted_shard_batch_pre_reserved(15, &s15_pairs)
                        .unwrap();
                    assert!(found.iter().all(Option::is_some));
                    let mut count = 0usize;
                    for item in &mut iter {
                        item.unwrap();
                        count += 1;
                    }
                    assert_eq!(count, 3);
                    drop(iter);
                }

                // Raise spill thresholds BEFORE removing every key so removals stay as hot
                // tombstones while spill files remain logically attached. Then unlink the spill
                // files on disk BEFORE committing at `effective_avail = 1`: if `commit_manifest`
                // either demands 2 FDs OR `try_for_each_entry` attempts to open any tombstoned
                // spill file, the commit fails deterministically!
                verified.set_test_spill_limits(1_000, 16_000);
                for k in &spilled_keys {
                    verified.remove(k);
                }
                assert!(verified.is_empty());
                assert!(
                    verified.has_spilled_shards(),
                    "fully tombstoned map must retain physical spill descriptors for 1-FD boundary test"
                );
                for entry in fs::read_dir(spill_tmp.path()).unwrap() {
                    let _ = fs::remove_file(entry.unwrap().path());
                }
                {
                    let _occupied = occupy_until_effective(1);
                    staging
                        .commit_manifest(
                            genesis_hash,
                            true,
                            1000,
                            H256::repeat_byte(0xCC),
                            H256::repeat_byte(0xDD),
                            &verified,
                        )
                        .unwrap();
                }
                {
                    let _occupied = occupy_until_effective(4);
                    let (_reopened2, progress2) =
                        SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash)
                            .unwrap();
                    let progress2 = progress2.unwrap();
                    assert_eq!(progress2.pivot_number, 1000);
                    assert!(progress2.verified_storage_roots.is_empty());
                }
            }
            for shard in 6..12 {
                let guard = staging.storage_shard(shard).unwrap().read().unwrap();
                assert_eq!(guard.max_runs_per_byte_shard(), 1);
            }
            return;
        }

        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("ulimit -n 128 && exec \"$1\" --exact \"sync::flat_staging::tests::low_nofile_concurrent_flushes_and_compactions_avoid_emfile\" --nocapture")
            .arg("sh")
            .arg(&exe)
            .env(CHILD_ENV, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn low-NOFILE child test");
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll low-NOFILE child") {
                break status;
            }
            if started.elapsed() >= std::time::Duration::from_secs(60) {
                let _ = child.kill();
                let out = child.wait_with_output().expect("reap timed-out child");
                panic!(
                    "low-NOFILE child timed out (possible FD deadlock):\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let out = child.wait_with_output().expect("collect low-NOFILE output");
        assert!(
            status.success(),
            "low-NOFILE child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn fd_budget_lease_transitions_and_cleanup_counters() {
        let tmp = tempfile::tempdir().unwrap();
        let genesis_hash = H256::repeat_byte(0x88);
        let (staging, _) =
            SnapFlatStaging::open_or_resume(tmp.path().to_path_buf(), genesis_hash).unwrap();

        let snapshot = || {
            let s = staging.fd_budget.state.lock().unwrap();
            (
                s.reserved_fds,
                s.open_streaming_reader_fds,
                s.open_cached_reader_fds,
                s.retained_writer_fds,
            )
        };
        assert_eq!(snapshot(), (0, 0, 0, 0));

        // 1. Direct reservation -> atomic conversion to cached/streaming reader leases -> drop.
        let r1 = staging.reserve_fds(false, 0, 2, 2).unwrap();
        assert_eq!(snapshot(), (2, 0, 0, 0));
        let cached_lease = r1.convert_to_reader_lease(2, ReaderLeaseKind::Cached);
        assert_eq!(snapshot(), (0, 0, 2, 0));
        let r2 = staging.reserve_fds(false, 0, 3, 3).unwrap();
        assert_eq!(snapshot(), (3, 0, 2, 0));
        let stream_lease = r2.convert_to_reader_lease(1, ReaderLeaseKind::Streaming);
        assert_eq!(snapshot(), (0, 1, 2, 0));
        drop(cached_lease);
        drop(stream_lease);
        assert_eq!(snapshot(), (0, 0, 0, 0));

        // 2. Writing 3 account runs retains writer leases (when headroom permits) and draining to 0
        //    returns `retained_writer_fds` cleanly to 0 on last-`Arc` drop.
        let mut keys = Vec::new();
        for run_idx in 0u64..3 {
            let mut acct = H256::zero();
            acct.0[0] = 0x00;
            acct.0[31] = u8::try_from(run_idx + 1).unwrap();
            keys.push(acct);
            let state = AccountState {
                nonce: run_idx + 1,
                balance: U256::from(100u64 + run_idx),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCAK_HASH,
            };
            staging.write_account_batch(0, vec![(acct, state)]).unwrap();
        }
        let retained_before_drain = staging
            .account_shard(0)
            .unwrap()
            .read()
            .unwrap()
            .runs
            .iter()
            .filter(|r| r.pending_sync_file.is_some())
            .count();
        assert_eq!(snapshot().3, retained_before_drain);
        staging.drain_all_shards_unsynced_fds_to_cap(0).unwrap();
        assert_eq!(snapshot(), (0, 0, 0, 0));

        // 3. `open_account_shard_range` leases ONLY overlapping retained file sources (0 for a
        //    disjoint key range, 1 for a single-key range matching 1 of 3 runs) and releases on drop.
        let disjoint_lo = H256::from_slice(&[
            0x0f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0x00,
        ]);
        let disjoint_hi = H256::from_slice(&[
            0x0f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff,
        ]);
        let disjoint_iter = staging
            .open_account_shard_range(0, disjoint_lo, disjoint_hi)
            .unwrap();
        assert_eq!(snapshot(), (0, 0, 0, 0));
        drop(disjoint_iter);

        let single_iter = staging
            .open_account_shard_range(0, keys[1], keys[1])
            .unwrap();
        assert_eq!(snapshot(), (0, 1, 0, 0));
        drop(single_iter);
        assert_eq!(snapshot(), (0, 0, 0, 0));

        // 4. `AccountShardReaderCache` leases all 3 runs in shard 0 and releases cleanly on drop.
        let mut cache = AccountShardReaderCache::new();
        assert!(
            staging
                .get_account_cached(&mut cache, keys[0])
                .unwrap()
                .is_some()
        );
        assert_eq!(snapshot(), (0, 0, 3, 0));
        drop(cache);
        assert_eq!(snapshot(), (0, 0, 0, 0));
    }

    #[test]
    fn build_storage_hash_index_parallel_matches_sequential_across_runs_and_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let staging = SnapFlatStaging::open_fresh(dir.path().join("stage")).unwrap();
        let acct = H256::from_slice(&[0x3a; 32]);
        let shard = shard_for_account(acct);

        // Spread slots across all 16 top-nibble subtrees, multiple on-disk runs, overwrites,
        // and tombstones/overlay mutations so every merge path is exercised.
        let mut run1 = Vec::new();
        for i in 0u64..1_024 {
            let slot = ethrex_common::utils::keccak(format!("slot-r1-{i}").as_bytes());
            run1.push((acct, slot, U256::from(i + 1)));
        }
        staging.write_storage_batch(shard, run1).unwrap();

        let mut run2 = Vec::new();
        for i in 0u64..512 {
            let slot = ethrex_common::utils::keccak(format!("slot-r1-{i}").as_bytes());
            run2.push((acct, slot, U256::from(i + 10_000)));
        }
        for i in 0u64..512 {
            let slot = ethrex_common::utils::keccak(format!("slot-r2-{i}").as_bytes());
            run2.push((acct, slot, U256::from(i + 50_000)));
        }
        staging.write_storage_batch(shard, run2).unwrap();

        // Add overlay upsert + tombstone without flushing.
        let ov_add = ethrex_common::utils::keccak(b"overlay-added");
        let ov_del = ethrex_common::utils::keccak(b"slot-r1-7");
        let mut wb = StorageHealWriteBatch::default();
        wb.push_upsert(acct, ov_add, U256::from(0xdead_beefu64));
        wb.push_tombstone(acct, ov_del);
        staging.apply_storage_heal_write_batch(&mut wb).unwrap();

        let (seq_root, seq_idx) = staging
            .build_storage_hash_index(acct, STORAGE_HASH_CACHE_DEPTH)
            .unwrap();
        let StorageIndexBuildOutcome::Ready(par_root, par_idx) = staging
            .build_storage_hash_index_parallel(acct, STORAGE_HASH_CACHE_DEPTH, u64::MAX, 16)
            .unwrap()
        else {
            panic!("expected Ready from parallel storage hash index build");
        };

        assert_eq!(par_root, seq_root);
        assert_eq!(par_idx.root_hash(), seq_idx.root_hash());
        assert_eq!(par_idx.nodes.len(), seq_idx.nodes.len());
        for nib in 0u8..16 {
            let p = Nibbles::from_hex(vec![nib]);
            assert_eq!(
                par_idx.nodes.get(&p).map(|(h, _)| *h),
                seq_idx.nodes.get(&p).map(|(h, _)| *h),
                "mismatch at nibble {nib:x}"
            );
        }
    }

    #[test]
    fn bulk_read_buf_capacity_respects_per_worker_budget_up_to_128_runs() {
        // <= 64 combined runs get the full 128 KiB sequential read buffer; storage seek runs cap at 64 KiB.
        assert_eq!(
            bulk_read_buf_capacity_for_runs(1),
            MAX_BULK_READ_IO_BUF_CAPACITY
        );
        assert_eq!(
            bulk_read_buf_capacity_for_runs(64),
            MAX_BULK_READ_IO_BUF_CAPACITY
        );
        assert_eq!(
            bulk_storage_read_buf_capacity_for_runs(1),
            STORAGE_RUN_SEEK_READ_BUF_CAPACITY
        );
        assert_eq!(
            bulk_storage_read_buf_capacity_for_runs(64),
            STORAGE_RUN_SEEK_READ_BUF_CAPACITY
        );
        // Up to 64 account + 64 storage = 128 combined runs stay strictly <= 8 MiB/worker
        // (<= 128 MiB across all 16 concurrent EthrexDB bulk workers).
        for combined_runs in 1..=128 {
            let cap = bulk_read_buf_capacity_for_runs(combined_runs);
            let stor_cap = bulk_storage_read_buf_capacity_for_runs(combined_runs);
            assert!(cap >= MIN_BULK_READ_IO_BUF_CAPACITY);
            assert!(cap <= MAX_BULK_READ_IO_BUF_CAPACITY);
            assert!(stor_cap <= STORAGE_RUN_SEEK_READ_BUF_CAPACITY);
            assert!(stor_cap <= cap);
            assert!(
                combined_runs.saturating_mul(cap) <= BULK_WORKER_READ_BUF_BUDGET,
                "combined_runs={combined_runs} cap={cap} exceeded per-worker budget"
            );
        }
    }

    #[test]
    fn open_storage_run_seek_relative_preserves_exact_records_inside_and_across_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let st = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        // Write > 160 KiB of v3 storage records across 3 accounts of one byte-shard so we test BOTH
        // in-buffer (`< 64 KiB`) and cross-buffer (`> 64 KiB`) forward/backward `seek_to_offset`.
        let mut a1_bytes = [0u8; 32];
        a1_bytes[1] = 0x01;
        let a1 = H256::from(a1_bytes);
        let mut a2_bytes = [0u8; 32];
        a2_bytes[1] = 0x02;
        let a2 = H256::from(a2_bytes);
        let mut a3_bytes = [0u8; 32];
        a3_bytes[1] = 0x03;
        let a3 = H256::from(a3_bytes);
        let shard = shard_for_account(a1);
        let mut batch = Vec::new();
        for i in 1u64..=100 {
            batch.push((a1, H256::from_low_u64_be(i), U256::from(1000 + i)));
        }
        for i in 1u64..=3000 {
            batch.push((a2, H256::from_low_u64_be(i), U256::from(10_000 + i)));
        }
        for i in 1u64..=100 {
            batch.push((a3, H256::from_low_u64_be(i), U256::from(50_000 + i)));
        }
        st.write_storage_batch_sorted_mode(shard, batch, false)
            .unwrap();
        let meta = st.storage_shards[shard].read().unwrap().runs[0].clone();
        let mut run = OpenStorageRun::open_at(meta, None, STORAGE_RUN_SEEK_READ_BUF_CAPACITY)
            .expect("open storage run");
        let off_a1 = run.peeked_offset;
        assert!(run.position_at_forward(a2).unwrap());
        let off_a2 = run.peeked_offset;
        assert!(run.position_at_forward(a3).unwrap());
        let off_a3 = run.peeked_offset;
        assert!(
            off_a3.saturating_sub(off_a1)
                > u64::try_from(STORAGE_RUN_SEEK_READ_BUF_CAPACITY).unwrap(),
            "test fixture must span multiple 64 KiB read buffers"
        );

        // Cross-buffer backward seek to a1, then in-buffer forward seek to a2, then back to a1, then cross-buffer forward to a3.
        assert!(run.seek_exact_account(off_a1, a1).unwrap());
        let mut a1_slots = Vec::new();
        while run.peeked.is_some_and(|(a, _, _)| a == a1) {
            let (_, s, v) = run.advance().unwrap().unwrap();
            a1_slots.push((s, v.unwrap()));
        }
        assert_eq!(a1_slots.len(), 100);
        assert_eq!(a1_slots[0], (H256::from_low_u64_be(1), U256::from(1001)));
        assert_eq!(a1_slots[99], (H256::from_low_u64_be(100), U256::from(1100)));

        // Rewind back inside the same 64 KiB buffer to a1 again!
        assert!(run.seek_exact_account(off_a1, a1).unwrap());
        assert_eq!(
            run.advance().unwrap(),
            Some((a1, H256::from_low_u64_be(1), Some(U256::from(1001))))
        );

        // Jump inside buffer to a2, verify first slot, then jump across buffers to a3!
        assert!(run.seek_exact_account(off_a2, a2).unwrap());
        assert_eq!(
            run.advance().unwrap(),
            Some((a2, H256::from_low_u64_be(1), Some(U256::from(10_001))))
        );
        assert!(run.seek_exact_account(off_a3, a3).unwrap());
        let mut a3_slots = Vec::new();
        while run.peeked.is_some_and(|(a, _, _)| a == a3) {
            let (_, s, v) = run.advance().unwrap().unwrap();
            a3_slots.push((s, v.unwrap()));
        }
        assert_eq!(a3_slots.len(), 100);
        assert_eq!(a3_slots[0], (H256::from_low_u64_be(1), U256::from(50_001)));
        assert_eq!(
            a3_slots[99],
            (H256::from_low_u64_be(100), U256::from(50_100))
        );
    }

    #[test]
    fn write_storage_batch_sorted_mode_matches_unique_and_preserves_stable_dups() {
        let dir = tempfile::tempdir().unwrap();
        let st_fast = SnapFlatStaging::open_fresh(dir.path().join("fast")).unwrap();
        let st_stable = SnapFlatStaging::open_fresh(dir.path().join("stable")).unwrap();
        let acct_a = H256::from_slice(&[0x31; 32]);
        let acct_b = H256::from_slice(&[0x32; 32]);
        let shard = shard_for_account(acct_a);
        assert_eq!(shard, shard_for_account(acct_b));

        let s1 = H256::from_low_u64_be(10);
        let s2 = H256::from_low_u64_be(20);
        let s3 = H256::from_low_u64_be(30);
        let unique_entries = vec![
            (acct_b, s2, U256::from(22)),
            (acct_a, s3, U256::from(13)),
            (acct_a, s1, U256::from(11)),
            (acct_b, s1, U256::from(21)),
        ];
        st_fast
            .write_storage_batch_sorted_mode(shard, unique_entries.clone(), false)
            .unwrap();
        st_stable
            .write_storage_batch_sorted_mode(shard, unique_entries, true)
            .unwrap();
        let mut c1 = StorageShardReaderCache::new();
        let mut c2 = StorageShardReaderCache::new();
        for acct in [acct_a, acct_b] {
            let r1 = st_fast
                .build_storage_hash_index_until_cached(&mut c1, acct, 2, u64::MAX, None, None)
                .unwrap();
            let r2 = st_stable
                .build_storage_hash_index_until_cached(&mut c2, acct, 2, u64::MAX, None, None)
                .unwrap();
            match (r1, r2) {
                (
                    StorageIndexBuildOutcome::Ready(h1, _),
                    StorageIndexBuildOutcome::Ready(h2, _),
                ) => assert_eq!(h1, h2),
                _ => panic!("expected ready outcomes"),
            }
        }

        // Duplicate entries with `needs_stable_sort = false` MUST be rejected loudly even in release builds.
        assert!(
            st_fast
                .write_storage_batch_sorted_mode(
                    shard,
                    vec![(acct_a, s2, U256::from(100)), (acct_a, s2, U256::from(200))],
                    false,
                )
                .is_err()
        );

        // Duplicate entries with `needs_stable_sort = true` MUST keep the last value.
        let dup_entries = vec![(acct_a, s2, U256::from(100)), (acct_a, s2, U256::from(200))];
        st_stable
            .write_storage_batch_sorted_mode(shard, dup_entries, true)
            .unwrap();
        let lo = (acct_a, s2);
        let hi = (acct_a, s2);
        let (runs, ov) = c2.prepare_shard(&st_stable, shard, lo, hi).unwrap();
        let mut iter = CachedStorageMergeIter::new(runs, ov, lo, hi).unwrap();
        assert_eq!(iter.next().unwrap().unwrap(), (acct_a, s2, U256::from(200)));
    }

    #[test]
    fn dense_depth4_storage_hash_index_stays_under_32_mib_reservation() {
        let depth = STORAGE_HASH_CACHE_DEPTH;
        let max_slots = storage_prefix_total_slots(depth);
        assert_eq!(max_slots, 69_905);
        let mut idx = FlatStorageHashIndex::empty(depth);
        idx.nodes.reserve(max_slots);
        // Populate every leaf + ancestor slot to verify the worst-case dense footprint stays
        // strictly below the 32 MiB pre-build reservation (`WORST_CASE_SINGLE_STORAGE_INDEX_BYTES`).
        let mut leaf_count = 0usize;
        for i in 0..(1usize << (depth * 4)) {
            let p = leaf_idx_to_nibbles(i, depth);
            idx.nodes.insert(p, (H256::zero(), SubtrieSummary::Empty));
            leaf_count += 1;
        }
        assert_eq!(leaf_count, 65_536);
        // Add all internal ancestors (depths 0..4 = 4,369 nodes).
        for d in 0..depth {
            for i in 0..(1usize << (d * 4)) {
                let p = leaf_idx_to_nibbles(i, d);
                idx.nodes.insert(p, (H256::zero(), SubtrieSummary::Empty));
            }
        }
        assert_eq!(idx.nodes.len(), max_slots);
        assert!(
            idx.approx_memory_bytes() <= 32 * 1024 * 1024,
            "dense depth-4 index estimate {} exceeded 32 MiB reservation",
            idx.approx_memory_bytes()
        );
    }

    #[test]
    fn tight_fd_budget_auto_compacts_40_runs_and_post_flush_reopen_at_cache_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let staging = SnapFlatStaging::open_fresh(dir.path().join("tight_fd")).unwrap();
        let acct = H256::from_slice(&[0x4b; 32]);
        let shard = shard_for_account(acct);

        // Create 40 distinct on-disk storage runs in one shard (matching the soft_nofile=128 ->
        // quarter-limit=32 FDs counterexample where 40 > 32).
        for run_idx in 0u64..40 {
            let slot = ethrex_common::utils::keccak(format!("tight-slot-{run_idx}").as_bytes());
            staging
                .write_storage_batch(shard, vec![(acct, slot, U256::from(run_idx + 1))])
                .unwrap();
        }
        let pre_runs = staging.storage_shard_run_count(shard).unwrap();
        assert!(
            pre_runs > 32,
            "test precondition failed: expected >32 initial runs, got {pre_runs}"
        );
        let (expected_root, _) = staging
            .build_storage_hash_index(acct, STORAGE_HASH_CACHE_DEPTH)
            .unwrap();

        // Impose the exact 32-FD quarter-limit cached reader ceiling (soft_nofile=128 -> 32)
        // WITHOUT calling any manual compaction helper!
        let quarter_budget = SnapFlatStaging::storage_hash_index_cache_fd_budget(128, 80);
        assert_eq!(quarter_budget, 32);
        staging.set_cached_reader_fd_ceiling_for_test(quarter_budget);

        // 1. Standalone parallel hash index builder MUST automatically compact <= 32 runs and
        //    match `expected_root` bit-for-bit.
        let StorageIndexBuildOutcome::Ready(par_root, _) = staging
            .build_storage_hash_index_parallel(acct, STORAGE_HASH_CACHE_DEPTH, u64::MAX, 16)
            .unwrap()
        else {
            panic!("expected Ready after automatic tight-FD compaction");
        };
        assert_eq!(par_root, expected_root);
        let post_runs = staging.storage_shard_run_count(shard).unwrap();
        assert!(
            post_runs <= quarter_budget,
            "post_runs={post_runs} exceeded quarter_budget={quarter_budget}"
        );

        // 2. Simulate an intermediate overlay flush pushing the shard back over the 32-FD ceiling
        //    (e.g. 33 runs) and verify `StorageShardReaderCache::prepare_shard` automatically
        //    enforces the ceiling on reopen (covering existence checks & foreground healing too!).
        let mut extra_idx = 40u64;
        while staging.storage_shard_run_count(shard).unwrap() <= quarter_budget {
            let slot = ethrex_common::utils::keccak(format!("extra-slot-{extra_idx}").as_bytes());
            staging
                .write_storage_batch(shard, vec![(acct, slot, U256::from(extra_idx + 1))])
                .unwrap();
            extra_idx += 1;
        }
        assert!(staging.storage_shard_run_count(shard).unwrap() > quarter_budget);
        let mut cache = StorageShardReaderCache::new();
        assert!(
            staging
                .account_has_any_storage_cached(&mut cache, acct)
                .unwrap()
        );
        assert!(staging.storage_shard_run_count(shard).unwrap() <= quarter_budget);
        let open_cached = staging
            .fd_budget
            .state
            .lock()
            .unwrap()
            .open_cached_reader_fds;
        assert!(
            open_cached <= quarter_budget,
            "open_cached_reader_fds={open_cached} exceeded quarter_budget={quarter_budget}"
        );
        cache.clear();

        // 3. Zero cached reader FD budget MUST fail closed instead of opening any cached FDs.
        staging.set_cached_reader_fd_ceiling_for_test(0);
        assert!(
            staging
                .account_has_any_storage_cached(&mut cache, acct)
                .is_err()
        );
    }

    #[tokio::test]
    async fn destroy_async_retires_immediately_and_startup_sweep_reclaims_crash_leftovers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let datadir = tmp.path();
        let staging_dir = datadir.join(FLAT_STAGING_DIR_NAME);

        // 1. Hold `ASYNC_STAGING_DELETE_SEM` to prove that retiring returns immediately after
        //    atomic rename WITHOUT waiting for the background `remove_dir_all` to finish!
        let staging = SnapFlatStaging::open_fresh(staging_dir.clone()).expect("open_fresh");
        let acct = H256::from_low_u64_be(0x1234);
        staging
            .write_account_batch(
                shard_for_account(acct),
                vec![(acct, AccountState::default())],
            )
            .expect("write account");
        assert!(staging_dir.exists());

        let held_delete_permit = ASYNC_STAGING_DELETE_SEM
            .acquire()
            .await
            .expect("hold delete sem");
        drop(staging);
        let cancel = tokio_util::sync::CancellationToken::new();
        retire_and_delete_staging_dir_async(staging_dir.clone(), cancel)
            .await
            .expect("retire");
        assert!(
            !staging_dir.exists(),
            "snap1_flat_staging must be atomically retired before destroy_async returns"
        );
        // Because we hold the deletion semaphore, the retired trash dir MUST still exist while
        // `destroy_async` already returned, proving deletion is truly asynchronous, AND a
        // concurrent sweep MUST skip it because it is claimed by the active background deleter!
        assert!(
            fs::read_dir(datadir).unwrap().flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(is_retired_staging_trash_name)
            }),
            "retired trash dir must still exist while background delete semaphore is held"
        );
        assert_eq!(
            sweep_stale_deleting_staging_dirs_sync(datadir),
            0,
            "sweep must skip trash dir claimed by in-flight destroy_async"
        );
        drop(held_delete_permit);

        // Poll briefly until the background deleter finishes removing the retired trash dir.
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while Instant::now() < deadline {
            let remaining_trash = fs::read_dir(datadir).unwrap().flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(is_retired_staging_trash_name)
            });
            if !remaining_trash {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !fs::read_dir(datadir).unwrap().flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(is_retired_staging_trash_name)
            }),
            "background deleter must remove retired snap1_flat_staging.deleting.<pid>.<nanos>.<seq> directory"
        );

        // 2. Crash-leftover exact-grammar trash directories MUST be swept, while malformed names
        //    (e.g. operator backup dirs), symlinks, unrelated dirs, and active claims MUST be preserved.
        let crashed_dir = datadir.join(format!("{FLAT_STAGING_DELETING_PREFIX}99999.123.1"));
        fs::create_dir_all(crashed_dir.join("storage/00")).expect("create crashed dir");
        fs::write(crashed_dir.join("storage/00/run.dat"), b"stale").expect("write stale");

        let operator_backup = datadir.join(format!("{FLAT_STAGING_DELETING_PREFIX}backup"));
        fs::create_dir_all(&operator_backup).expect("create operator backup");
        let malformed_two_part = datadir.join(format!("{FLAT_STAGING_DELETING_PREFIX}123.456"));
        fs::create_dir_all(&malformed_two_part).expect("create malformed dir");

        let active_name = format!("{FLAT_STAGING_DELETING_PREFIX}88888.456.2");
        let active_dir = datadir.join(&active_name);
        fs::create_dir_all(&active_dir).expect("create active dir");
        let active_claim =
            ActiveTrashDeletionGuard::try_claim(datadir, std::ffi::OsStr::new(&active_name))
                .expect("claim active trash");

        let unrelated_dir = datadir.join("keep_me");
        fs::create_dir_all(&unrelated_dir).expect("create unrelated dir");
        #[cfg(unix)]
        let symlink_trash = {
            let link = datadir.join(format!("{FLAT_STAGING_DELETING_PREFIX}77777.999.3"));
            std::os::unix::fs::symlink(&unrelated_dir, &link).expect("create symlink");
            link
        };

        let swept = sweep_stale_deleting_staging_dirs_sync(datadir);
        assert_eq!(
            swept, 1,
            "must sweep exactly the unclaimed exact-grammar crash-leftover dir"
        );
        assert!(!crashed_dir.exists(), "crashed trash dir must be deleted");
        assert!(
            operator_backup.exists(),
            "malformed operator backup dir must NEVER be deleted"
        );
        assert!(
            malformed_two_part.exists(),
            "malformed two-segment dir must NEVER be deleted"
        );
        assert!(
            active_dir.exists(),
            "in-flight active background deletion must not be raced by sweep"
        );
        assert!(unrelated_dir.exists(), "unrelated dir must be untouched");
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(&symlink_trash).is_ok(),
            "symlink with trash name must NEVER be followed or deleted"
        );

        // Once the active claim is released, `open_fresh` sweeps it cleanly before opening.
        drop(active_claim);
        let reopened = SnapFlatStaging::open_fresh(staging_dir.clone()).expect("open_fresh sweep");
        assert!(
            !active_dir.exists(),
            "open_fresh must sweep unclaimed trash dir"
        );
        assert!(staging_dir.exists());
        reopened.destroy().await.expect("cleanup");

        // 3. Shutdown cancellation MUST interrupt background deletion immediately without hanging,
        //    leaving the retired trash dir safely on disk for the next startup sweep to reclaim.
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let interrupted_dir = datadir.join(format!("{FLAT_STAGING_DELETING_PREFIX}55555.777.4"));
        fs::create_dir_all(interrupted_dir.join("storage/00")).expect("create interrupted dir");
        fs::write(interrupted_dir.join("storage/00/run.dat"), b"keep").expect("write keep");
        assert!(
            !remove_trash_dir_logged(&interrupted_dir, &cancel),
            "pre-cancelled removal must return false immediately"
        );
        assert!(
            interrupted_dir.join("storage/00/run.dat").exists(),
            "cancelled removal must preserve remaining trash for startup sweep"
        );
        assert_eq!(
            sweep_stale_deleting_staging_dirs_sync(datadir),
            1,
            "subsequent startup sweep must reclaim interrupted trash dir"
        );
        assert!(!interrupted_dir.exists());
    }

    /// A node that stops right after a sync deletes its temporary files all the same, also if its
    /// runtime is gone, unless the limit is over. Then the next start does.
    #[test]
    fn a_stop_right_after_the_sync_still_deletes_the_staging_area() {
        let staging_left = |datadir: &Path| {
            let entries = fs::read_dir(datadir).unwrap().flatten();
            let names = entries.map(|e| e.file_name().to_string_lossy().into_owned());
            names
                .filter(|name| name.starts_with(FLAT_STAGING_DIR_NAME))
                .count()
        };
        let wait = |cleanup: &FinishedSyncCleanup| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build();
            runtime.unwrap().block_on(cleanup.wait());
        };
        let sync_and_stop = |datadir: &Path, limit: Duration| {
            let cleanup: &'static _ = Box::leak(Box::new(FinishedSyncCleanup::new()));
            let dir = datadir.join(FLAT_STAGING_DIR_NAME);
            let staging = SnapFlatStaging::open_fresh(dir).unwrap();
            let stopped = tokio_util::sync::CancellationToken::new();
            stopped.cancel();
            cleanup.limit(Instant::now() + limit);
            cleanup.limit(Instant::now() + Duration::from_secs(3600));
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let destroyed = runtime.block_on(staging.destroy_async_in(stopped, cleanup));
            destroyed.unwrap();
            runtime.shutdown_background();
            let started = Instant::now();
            wait(cleanup);
            assert!(started.elapsed() < Duration::from_secs(30));
            cleanup
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        sync_and_stop(tmp.path(), Duration::from_secs(60));
        assert_eq!(staging_left(tmp.path()), 0);

        let cleanup = sync_and_stop(tmp.path(), Duration::ZERO);
        let started = Instant::now();
        while cleanup.is_running() {
            assert!(started.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(staging_left(tmp.path()), 1);
        assert_eq!(sweep_stale_deleting_staging_dirs_sync(tmp.path()), 1);
        assert_eq!(staging_left(tmp.path()), 0);

        // It does not wait longer than the limit for a deletion that hangs.
        let hangs: &'static _ = Box::leak(Box::new(FinishedSyncCleanup::new()));
        let _running = hangs.reserve();
        hangs.limit(Instant::now() + Duration::from_millis(50));
        let started = Instant::now();
        wait(hangs);
        assert!((50..30_000).contains(&started.elapsed().as_millis()));
        assert!(hangs.give_up());
    }

    #[test]
    fn clear_accounts_storage_for_replacement_streams_single_run_and_reclaims_mega_contract() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open_fresh");
        st.storage_run_limit = MAX_RUNS_PER_SHARD;

        // Place a mega-contract (300,000 slots > MEGA_CLEAR_COMPACT_THRESHOLD across 3 runs)
        // alongside a live sibling contract in shard 1.
        let mut mega_acct = keccak(b"phase6.5-mega-contract");
        mega_acct.0[0] = (mega_acct.0[0] & 0x0f) | (1u8 << 4); // shard 1
        let mut sibling_acct = keccak(b"phase6.5-sibling-contract");
        sibling_acct.0[0] = (sibling_acct.0[0] & 0x0f) | (1u8 << 4); // shard 1

        let sibling_slots: Vec<(H256, H256, U256)> = (0u64..128)
            .map(|i| {
                (
                    sibling_acct,
                    keccak((1_000_000u64 + i).to_be_bytes()),
                    U256::from(i + 1),
                )
            })
            .collect();
        st.write_storage_batch(1, sibling_slots)
            .expect("write sibling");

        for batch_idx in 0u64..3 {
            let start = batch_idx.saturating_mul(100_000);
            let end = start.saturating_add(100_000);
            let slots: Vec<(H256, H256, U256)> = (start..end)
                .map(|i| (mega_acct, keccak(i.to_be_bytes()), U256::from(i + 1)))
                .collect();
            st.write_storage_batch(1, slots).expect("write mega batch");
        }
        let size_before = st.disk_usage_bytes();
        assert!(
            size_before > 5 * 1024 * 1024,
            "300k slots must occupy > 5 MiB before clearing (got {size_before})"
        );

        let gen_before = st.byte_shard_gen(mega_acct.0[0]);
        st.clear_accounts_storage_for_replacement_batch(1, &[mega_acct])
            .expect("clear mega contract");
        assert!(
            st.byte_shard_gen(mega_acct.0[0]) > gen_before,
            "byte_shard_gen must advance on streaming replacement clear"
        );

        // Auto-compaction (`max_runs = 1`, `start_idx == 0`) MUST physically erase all 300k dead
        // slots + 300k tombstones from disk, shrinking shard 1 back to just the 128 sibling slots!
        let runs_after = st.storage_shards[1].read().expect("read").runs.len();
        assert_eq!(runs_after, 1, "mega clear must compact shard 1 to 1 run");
        let size_after = st.disk_usage_bytes();
        assert!(
            size_after < 64 * 1024,
            "shard 1 must shrink below 64 KiB after reclaiming 300k mega-contract slots (got {size_after})"
        );

        let mut cache = StorageShardReaderCache::new();
        assert!(
            !st.account_has_any_storage_cached(&mut cache, mega_acct)
                .expect("check mega cleared")
        );
        let got_sibling = st
            .scan_slots_range(sibling_acct, H256::zero(), H256::repeat_byte(0xff))
            .expect("scan sibling");
        assert_eq!(got_sibling.len(), 128);
    }

    /// With many runs allowed, only the smallest ones are merged, and nothing rewrites a whole
    /// shard: neither its writers, nor a builder, nor the removal of a large contract.
    #[test]
    fn many_runs_are_kept_and_large_ones_not_rewritten() {
        const SLOTS: u64 = 300_000;
        let dir = tempfile::tempdir().unwrap();
        let mut st = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        st.storage_run_limit = MANY_STORAGE_RUNS_PER_SHARD;
        let large = H256::repeat_byte(0x11);
        let slots = (0..SLOTS).map(|i| (large, keccak(i.to_be_bytes()), U256::one()));
        st.write_storage_batch(1, slots.collect()).unwrap();
        let ids = || -> HashSet<u64> {
            let shard = st.storage_shards[1].read().unwrap();
            shard.runs.iter().map(|run| run.file_id).collect()
        };
        let large_run = ids();
        let other = H256::repeat_byte(0x12);
        let slot = |i: u64| keccak(i.to_le_bytes());
        for i in 0..400 {
            let entry = (other, slot(i), U256::from(i + 1));
            st.write_storage_batch(1, vec![entry]).unwrap();
            assert!(st.storage_shard_run_count(1).unwrap() <= MANY_STORAGE_RUNS_PER_SHARD);
        }
        assert!(ids().len() > MANY_STORAGE_RUNS_PER_SHARD - MAX_COMPACT_FAN_IN);
        assert!(ids().is_superset(&large_run), "the large run was merged");

        let limit = compute_ingest_run_limit_for_workers(Some(65_536), Some(2_000), true, 8);
        assert!(limit.unwrap() >= MANY_STORAGE_RUNS_PER_SHARD);
        st.prepare_byte_shards_for_ingest(1, &[0x11, 0x12], MANY_STORAGE_RUNS_PER_SHARD)
            .unwrap();
        st.clear_accounts_storage_for_replacement_batch(1, &[large])
            .unwrap();
        assert!(ids().is_superset(&large_run), "the shard was rewritten");

        // A reader of one contract opens only the runs that may have it.
        let mut cache = StorageShardReaderCache::new();
        assert!(
            !st.account_has_any_storage_cached(&mut cache, large)
                .unwrap()
        );
        let open = |cache: &StorageShardReaderCache| {
            let (_, _, runs, leases) = cache.active.as_ref().unwrap();
            let open = runs.iter().filter(|run| run.reader.is_some()).count();
            assert_eq!(open, leases.iter().map(|lease| lease.count).sum::<usize>());
            (open, runs.len())
        };
        let (opened, runs) = open(&cache);
        assert!(opened <= 4 && runs > 200, "{opened} of {runs} opened");
        assert!(
            st.account_has_any_storage_cached(&mut cache, other)
                .unwrap()
        );
        assert_eq!(
            open(&cache),
            (runs, runs),
            "every run has slots of one of them"
        );

        let all = |account| {
            st.scan_slots_range(account, H256::zero(), H256::repeat_byte(0xff))
                .unwrap()
        };
        assert!(all(large).is_empty());
        let mut expected: Vec<_> = (0..400).map(|i| (slot(i), U256::from(i + 1))).collect();
        expected.sort_unstable();
        assert_eq!(all(other), expected);
    }

    /// The streaming readers a cache holds must not be what its next reservation waits for. Reading
    /// contracts in different runs with one cache gives them up first.
    #[test]
    fn a_streaming_cache_gives_up_its_readers_before_it_reserves_more() {
        let dir = tempfile::tempdir().unwrap();
        let st = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        let accounts = [H256::repeat_byte(0x11), H256::repeat_byte(0x12)];
        for account in accounts {
            st.write_storage_batch(1, vec![(account, H256::zero(), U256::one())])
                .unwrap();
        }
        for (lease_kind, open) in [
            (ReaderLeaseKind::Streaming, 1),
            (ReaderLeaseKind::Cached, 2),
        ] {
            let mut cache = StorageShardReaderCache::new();
            cache.lease_kind = lease_kind;
            for account in accounts {
                assert!(
                    st.account_has_any_storage_cached(&mut cache, account)
                        .unwrap()
                );
            }
            let (_, _, runs, leases) = cache.active.as_ref().unwrap();
            assert_eq!(runs.iter().filter(|run| run.reader.is_some()).count(), open);
            assert_eq!(leases.iter().map(|lease| lease.count).sum::<usize>(), open);
        }
    }

    #[test]
    fn runs_per_storage_shard_depend_on_the_descriptor_limit() {
        assert_eq!(storage_run_limit(None), MAX_RUNS_PER_SHARD);
        assert_eq!(storage_run_limit(Some(65_535)), MAX_RUNS_PER_SHARD);
        assert_eq!(storage_run_limit(Some(65_536)), MANY_STORAGE_RUNS_PER_SHARD);
    }

    #[test]
    fn sharded_source_hard_cancel_interrupts_without_latching_staging_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st =
            SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open fresh staging");
        let mut acct_bytes = [0u8; 32];
        acct_bytes[0] = 0x10;
        let acct = H256::from(acct_bytes);
        st.write_account_batch(1, vec![(acct, AccountState::default())])
            .expect("write account");
        st.write_storage_batch(1, vec![(acct, H256::from_low_u64_be(1), U256::from(42u64))])
            .expect("write slot");
        st.flush_all_overlays().expect("flush");

        let store = ethrex_storage::Store::new(
            "hard_cancel_sharded_source_test",
            ethrex_storage::EngineType::InMemory,
        )
        .expect("store");
        let err_sink: Arc<Mutex<Option<SyncError>>> = Arc::new(Mutex::new(None));
        let hard_cancel = AtomicBool::new(true);
        let source = SnapStagingShardedSource {
            staging: &st,
            target_store: &store,
            verified_codes: Arc::new(VerifiedCodeSet::new()),
            verify_codes: false,
            shard_ranges: shard_ranges_256(),
            staging_err_sink: Some(Arc::clone(&err_sink)),
            digests: None,
            hard_cancel: Some(&hard_cancel),
        };
        let (mut accts, mut opener) = source.open_shard(0x10, 0x10, 0x10).expect("open shard");
        let acct_err = accts
            .next()
            .expect("account item")
            .expect_err("hard_cancel must interrupt account stream");
        assert!(acct_err.to_string().contains("cancelled"));
        let slot_err = opener
            .open_slots(acct)
            .err()
            .expect("hard_cancel must interrupt open_slots");
        assert!(slot_err.to_string().contains("cancelled"));
        assert!(
            err_sink.lock().expect("lock").is_none(),
            "hard_cancel must never latch an authoritative staging_err_sink error"
        );
    }

    #[test]
    fn bg_v6_shard_queue_dispatches_heaviest_top_and_byte_shards_first() {
        let mut q = BgV6ShardQueue::default();
        q.pending_top_shards.push((100, 3, vec![0x30]));
        q.pending_top_shards.push((500, 1, vec![0x10]));
        q.pending_top_shards.push((500, 0, vec![0x00]));
        q.pending_top_shards.push((250, 2, vec![0x20]));
        // Heaviest first, deterministic smallest top_shard tie-break.
        assert_eq!(q.pop_heaviest_pending_top_shard(), Some((0, vec![0x00])));
        assert_eq!(q.pop_heaviest_pending_top_shard(), Some((1, vec![0x10])));
        assert_eq!(q.pop_heaviest_pending_top_shard(), Some((2, vec![0x20])));
        assert_eq!(q.pop_heaviest_pending_top_shard(), Some((3, vec![0x30])));
        assert_eq!(q.pop_heaviest_pending_top_shard(), None);

        q.ready_byte_shards.push((1_024, 0x01));
        q.ready_byte_shards.push((9_000_000, 0x7a));
        q.ready_byte_shards.push((500_000, 0x12));
        assert_eq!(q.ready_byte_shards.pop(), Some((9_000_000, 0x7a)));
        assert_eq!(q.ready_byte_shards.pop(), Some((500_000, 0x12)));
        assert_eq!(q.ready_byte_shards.pop(), Some((1_024, 0x01)));
        assert_eq!(q.ready_byte_shards.pop(), None);

        // Verify per-top-shard helper matches full 256-shard weight array bit-for-bit.
        let dir = tempfile::tempdir().expect("tempdir");
        let st =
            SnapFlatStaging::open_fresh(dir.path().join("staging")).expect("open fresh staging");
        let mut heavy = [0u8; 32];
        heavy[0] = 0x2a;
        let heavy_acct = H256::from(heavy);
        let mut light = [0u8; 32];
        light[0] = 0x20;
        let light_acct = H256::from(light);
        st.write_storage_batch(
            2,
            (0..2_048u64)
                .map(|i| (heavy_acct, H256::from_low_u64_be(i), U256::from(i + 1)))
                .collect(),
        )
        .expect("write heavy");
        st.write_storage_batch(
            2,
            vec![(light_acct, H256::from_low_u64_be(1), U256::from(7u64))],
        )
        .expect("write light");
        st.flush_all_overlays().expect("flush");

        let full = st.active_byte_shard_weight_bytes();
        let top2 = st.active_byte_shard_weight_bytes_for_top_shard(2);
        assert_eq!(&full[0x20..0x30], &top2[..]);
        assert!(
            top2[0x0a] > top2[0x00] * 10,
            "heavy byte-shard 0x2a ({}) must strictly outweigh light 0x20 ({})",
            top2[0x0a],
            top2[0x00]
        );
    }

    #[test]
    fn pending_overlay_check_ignores_sibling_byte_shards() {
        let dir = tempfile::tempdir().unwrap();
        let st = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        let mut key = [0x11u8; 32];
        key[0] = 0x25;
        let acct = H256::from(key);
        let slot = H256::repeat_byte(0x77);

        assert!(!st.byte_shard_has_pending_overlay(0x25));
        st.upsert_slot(acct, slot, U256::one()).unwrap();
        assert!(st.byte_shard_has_pending_overlay(0x25));
        assert!(!st.byte_shard_has_pending_overlay(0x24));
        assert!(!st.byte_shard_has_pending_overlay(0x26));

        // Entries taken by an in-flight storage flush are still pending until published.
        {
            let mut guard = st.storage_shards[2].write().unwrap();
            let taken: Vec<_> = std::mem::take(&mut guard.overlay).into_iter().collect();
            guard.flushing_overlay = Some(Arc::new(taken));
        }
        assert!(st.byte_shard_has_pending_overlay(0x25));
        assert!(!st.byte_shard_has_pending_overlay(0x26));
        st.storage_shards[2].write().unwrap().flushing_overlay = None;
        assert!(!st.byte_shard_has_pending_overlay(0x25));

        // An account flush does not expose its entries, so it blocks the whole top-nibble shard.
        st.acct_phys_epoch[2].fetch_add(1, Ordering::SeqCst);
        assert!(st.byte_shard_has_pending_overlay(0x26));
        assert!(!st.byte_shard_has_pending_overlay(0x36));
    }

    #[test]
    fn only_changes_of_accounts_make_an_early_root_outdated() {
        let dir = tempfile::tempdir().unwrap();
        let st = SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap();
        let acct = H256::repeat_byte(0x25);
        let shard = shard_for_account(acct);
        let state = |nonce| AccountState {
            nonce,
            ..Default::default()
        };
        let root = |st: &SnapFlatStaging| st.build_account_hash_index(2).unwrap().0;
        let mut last = (st.account_gen(), root(&st));
        let mut changed = |what: &str| {
            let now = (st.account_gen(), root(&st));
            assert_ne!(now.0, last.0, "{what}: generation");
            assert_ne!(now.1, last.1, "{what}: root");
            last = now;
        };

        st.write_account_batch(shard, vec![(acct, state(1))])
            .unwrap();
        changed("batch");
        st.upsert_account(acct, state(2)).unwrap();
        changed("upsert");
        st.upsert_account_releasing_caches(
            &mut AccountShardReaderCache::new(),
            &mut StorageShardReaderCache::new(),
            acct,
            state(3),
        )
        .unwrap();
        changed("upsert with caches");
        st.delete_account_range(acct, acct, None, |_| Ok(()))
            .unwrap();
        changed("delete");

        st.upsert_account(acct, state(4)).unwrap();
        let before = (st.account_gen(), root(&st));
        let slot = H256::repeat_byte(0x77);
        st.upsert_slot(acct, slot, U256::one()).unwrap();
        st.write_storage_batch(shard, vec![(acct, slot, U256::from(2))])
            .unwrap();
        st.clear_accounts_storage_for_replacement_batch(shard, &[acct])
            .unwrap();
        st.sync_all_runs().unwrap();
        assert_eq!((st.account_gen(), root(&st)), before);
        st.write_storage_batch(shard, vec![(acct, slot, U256::from(3))])
            .unwrap();
        st.sync_all_runs().unwrap();
        let accounts = st.account_shards[shard].read().unwrap();
        let storage = st.storage_shards[shard].read().unwrap();
        assert!(!accounts.runs.is_empty());
        assert!(accounts.runs.iter().all(|r| r.pending_sync_file.is_none()));
        assert!(!storage.runs.is_empty());
        assert!(storage.runs.iter().all(|r| r.pending_sync_file.is_none()));
    }

    /// Bad bytecodes SHALL NOT disappear behind an error of the build that is worth another try.
    #[test]
    fn a_failed_build_reports_what_the_scrub_beside_it_found() {
        let scrub = |result: Result<(), StoreError>| {
            let thread = std::thread::spawn(move || (result, 0));
            Mutex::new(Some(CodeScrub(Some(thread))))
        };
        let build = || SyncError::Store(StoreError::Custom("too few file descriptors".to_string()));
        assert!(build().is_recoverable());

        let bad = scrub(Err(StoreError::Custom("keccak mismatch".to_string())));
        let err = CodeScrub::or_worse(&bad, build());
        assert!(!err.is_recoverable(), "{err}");
        assert!(err.to_string().contains("keccak mismatch"), "{err}");

        for early in [scrub(Ok(())), Mutex::new(None)] {
            let err = CodeScrub::or_worse(&early, build());
            assert!(err.to_string().contains("too few"), "{err}");
        }
    }
}
