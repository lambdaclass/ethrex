//! Hybrid storage for EthrexDB live state and a pluggable
//! [`crate::backend::chain_history::ChainHistoryStore`] archival sidecar.
//!
//! Snap sync builds a scratch trie and streams verified state into a staged
//! Format v6 database. Headers, bodies, receipts, and metadata live behind the
//! zero-overhead [`crate::backend::chain_history::ChainHistoryStore`] trait boundary
//! (defaulting to [`crate::backend::chain_history::RocksDbChainHistory`] with static dispatch;
//! see `docs/developers/storage/rocksdb_removal_plan.md` for Stage 2 pure-Rust replacement).
//! Linux uses buffered io_uring by default. Set `ETHREXDB_IO_BACKEND` to
//! `uring-direct` or `posix` to override it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use arc_swap::{ArcSwap, ArcSwapOption};
use bytes::Bytes;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES,
    CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS, MISC_VALUES, STORAGE_FLATKEYVALUE,
    STORAGE_TRIE_NODES,
};
use crate::api::{
    BulkAccountIter, FlatStateSlotOpener, InlineMerkleV2PrefetchHandle, InlineMerkleV2Session,
    PinnedSliceResult, PrefixResult, RocksDbStats, SaveHotPagesOutcome, ShardedBulkLoadSession,
    ShardedFlatStateSource, SpeculativeBatchResult, SstFilterProbe, StagedInlineMerkleV2Pivot,
    StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch, V2CommitOutput,
};
use crate::backend::chain_history::{ChainHistoryStore, RocksDbChainHistory};
use crate::backend::ira_arena::{
    IraArenaConfig, IraPinMetrics, IraReadArena, ira_arena_enabled, ira_telemetry_enabled,
};
#[cfg(test)]
use crate::backend::rocksdb::RocksDBBackend;
use crate::error::StoreError;
use crate::store::{FLUSHED_UPTO_KEY, chain_data_key, decode_block_number};
use crate::utils::ChainDataIndex;
use rustc_hash::FxHashMap;

use ethrexdb::codec::{FlatAccountRow, rlp_decode_u256, rlp_encode_u256_stack};
use ethrexdb::{
    AccountHash, AccountState, At, BlockId, BranchLimits, BulkConfig, BulkError, CodeSlab, Config,
    Database, EMPTY_TRIE_HASH, EthrexSessionPrefetchHandle, EthrexStateStore, FlatBlockUpdate,
    H256, IoError, KeyTag, LeafDirStats, NibblePath, NodeKey, PageStore, PathUpdate,
    PosixFileStore, ReadSnapshot, SlotHash, StateDiff, StorageFilterStats, TranslatedEthrexKey,
    U256 as DbU256, V2BlockCommitSession, V6ShardedBulkSession, default_lidx_path, hash_address,
    hash_slot, keccak256, translate_ethrex_key,
};

#[cfg(target_os = "linux")]
use ethrexdb::{
    IoUringDirectStore, RECOMMENDED_ETHREX_BATCH_QUEUE_DEPTH, RECOMMENDED_ETHREX_WORKERS,
};

pub use crate::{
    ETHREXDB_CODE_FILENAME, ETHREXDB_PIVOT_MANIFEST_FILENAME, ETHREXDB_PREV_STATE_FILENAME,
    ETHREXDB_STATE_FILENAME,
};

/// Writer-priority `Send + Sync` publication fence separating concurrent block execution /
/// commit / rollback / flush operations (shared side) from exclusive database hot-swaps and
/// generation-consistent hybrid checkpoints (exclusive side), paired with a monotonic
/// generation counter bumped on every bulk activation.
struct PublicationFence {
    state: Mutex<FenceState>,
    cvar: Condvar,
}

struct FenceState {
    active_shared: usize,
    exclusive: bool,
    exclusive_waiting: usize,
    generation: u64,
    shared_threads: FxHashMap<std::thread::ThreadId, usize>,
}

struct FenceSharedGuard {
    fence: Arc<PublicationFence>,
    generation: u64,
    owner_thread: std::thread::ThreadId,
}

struct FenceExclusiveGuard {
    fence: Arc<PublicationFence>,
}

impl PublicationFence {
    fn new() -> Self {
        Self {
            state: Mutex::new(FenceState {
                active_shared: 0,
                exclusive: false,
                exclusive_waiting: 0,
                generation: 1,
                shared_threads: FxHashMap::default(),
            }),
            cvar: Condvar::new(),
        }
    }

    fn current_generation(&self) -> u64 {
        self.state.lock().map(|g| g.generation).unwrap_or(0)
    }

    fn acquire_shared(self: &Arc<Self>) -> Result<FenceSharedGuard, StoreError> {
        let tid = std::thread::current().id();
        let mut guard = self
            .state
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb publication fence poisoned".to_string()))?;
        let already_held_by_this_thread = guard.shared_threads.get(&tid).copied().unwrap_or(0) > 0;
        while guard.exclusive || (guard.exclusive_waiting > 0 && !already_held_by_this_thread) {
            guard = self.cvar.wait(guard).map_err(|_| {
                StoreError::Custom("ethrexdb publication fence poisoned".to_string())
            })?;
        }
        guard.active_shared += 1;
        *guard.shared_threads.entry(tid).or_insert(0) += 1;
        let generation = guard.generation;
        Ok(FenceSharedGuard {
            fence: Arc::clone(self),
            generation,
            owner_thread: tid,
        })
    }

    /// Short-lived shared acquisition used strictly to pair `(state_store, history_view)` during
    /// `begin_read` / `begin_snapshot_read` (microseconds, never held across user callbacks).
    /// Waits ONLY while an exclusive swap is actively running (`guard.exclusive`), never behind
    /// `exclusive_waiting`, so an active `EthrexDbV2Session` holder can never deadlock even if it
    /// migrates across async worker threads while a checkpoint queues for exclusive access.
    fn acquire_shared_short_read(self: &Arc<Self>) -> Result<FenceSharedGuard, StoreError> {
        let tid = std::thread::current().id();
        let mut guard = self
            .state
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb publication fence poisoned".to_string()))?;
        while guard.exclusive {
            guard = self.cvar.wait(guard).map_err(|_| {
                StoreError::Custom("ethrexdb publication fence poisoned".to_string())
            })?;
        }
        guard.active_shared += 1;
        *guard.shared_threads.entry(tid).or_insert(0) += 1;
        let generation = guard.generation;
        Ok(FenceSharedGuard {
            fence: Arc::clone(self),
            generation,
            owner_thread: tid,
        })
    }

    fn acquire_exclusive(self: &Arc<Self>) -> Result<FenceExclusiveGuard, StoreError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb publication fence poisoned".to_string()))?;
        guard.exclusive_waiting += 1;
        while guard.exclusive || guard.active_shared > 0 {
            guard = self.cvar.wait(guard).map_err(|_| {
                StoreError::Custom("ethrexdb publication fence poisoned".to_string())
            })?;
        }
        guard.exclusive_waiting -= 1;
        guard.exclusive = true;
        Ok(FenceExclusiveGuard {
            fence: Arc::clone(self),
        })
    }
}

impl FenceSharedGuard {
    #[inline]
    fn verify_current(&self) -> Result<(), StoreError> {
        let cur = self.fence.current_generation();
        if cur != self.generation {
            return Err(StoreError::Custom(format!(
                "ethrexdb generation retired during operation (started at {}, current {})",
                self.generation, cur
            )));
        }
        Ok(())
    }
}

impl Drop for FenceSharedGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.fence.state.lock() {
            guard.active_shared = guard.active_shared.saturating_sub(1);
            if let Some(cnt) = guard.shared_threads.get_mut(&self.owner_thread) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    guard.shared_threads.remove(&self.owner_thread);
                }
            }
            if guard.active_shared == 0 {
                self.fence.cvar.notify_all();
            }
        }
    }
}

impl FenceExclusiveGuard {
    fn bump_generation(&mut self) -> Result<u64, StoreError> {
        let mut guard =
            self.fence.state.lock().map_err(|_| {
                StoreError::Custom("ethrexdb publication fence poisoned".to_string())
            })?;
        guard.generation = guard.generation.saturating_add(1);
        Ok(guard.generation)
    }
}

impl Drop for FenceExclusiveGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.fence.state.lock() {
            guard.exclusive = false;
            self.fence.cvar.notify_all();
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PivotInstallManifest {
    phase: String,
    target_block_number: u64,
    target_block_hash: [u8; 32],
    target_state_root: [u8; 32],
    prev_block_number: u64,
    prev_block_hash: [u8; 32],
    prev_state_root: [u8; 32],
    #[serde(default = "default_true")]
    has_prev: bool,
    /// RocksDB durable canonical `(block_number, block_hash)` observed immediately before this
    /// pivot installation was staged. Used to reject false "committed" classification when a
    /// recovery pivot targets an already-canonical ancestor and fails before rewinding RocksDB.
    #[serde(default)]
    pre_install_rocks_head: Option<(u64, [u8; 32])>,
}

fn pivot_manifest_path(dir: &Path) -> PathBuf {
    dir.join(ETHREXDB_PIVOT_MANIFEST_FILENAME)
}

fn prev_state_path(dir: &Path) -> PathBuf {
    dir.join(ETHREXDB_PREV_STATE_FILENAME)
}

const MAX_PIVOT_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Opens `path` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` on Unix while protecting active
/// same-process POSIX `LOCK` inodes (pre-open check + post-open descriptor parking before any
/// validation rejection) so opening a symlinked/hard-linked alias can NEVER release another
/// database's `fcntl` lock in this process.
fn open_regular_nofollow_lock_safe(
    path: &Path,
    write: bool,
    require_exclusive_nlink: bool,
    label: &str,
) -> Result<(std::fs::File, std::fs::Metadata), StoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        if let Ok(pre_meta) = std::fs::symlink_metadata(path) {
            if pre_meta.file_type().is_symlink() || !pre_meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "refusing non-regular or symlinked {label} {}",
                    path.display()
                )));
            }
            if crate::store::is_active_process_lock_inode((pre_meta.dev(), pre_meta.ino())) {
                return Err(StoreError::LockError);
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(write).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK
                | rustix::fs::OFlags::CLOEXEC)
                .bits() as i32,
        );
        let file = opts.open(path).map_err(|e| {
            StoreError::Custom(format!(
                "failed opening {label} {} (O_NOFOLLOW): {e}",
                path.display()
            ))
        })?;
        let meta = file.metadata().map_err(|e| {
            StoreError::Custom(format!("failed fstat {label} {}: {e}", path.display()))
        })?;
        let file =
            crate::store::park_fd_if_active_process_lock_inode((meta.dev(), meta.ino()), file)?;
        if !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing non-regular {label} {}",
                path.display()
            )));
        }
        if require_exclusive_nlink && meta.nlink() != 1 {
            return Err(StoreError::Custom(format!(
                "refusing hard-linked {label} {} (nlink={})",
                path.display(),
                meta.nlink()
            )));
        }
        Ok((file, meta))
    }
    #[cfg(not(unix))]
    {
        let _ = require_exclusive_nlink;
        let pre_meta = std::fs::symlink_metadata(path).map_err(|e| {
            StoreError::Custom(format!("failed stat {label} {}: {e}", path.display()))
        })?;
        if pre_meta.file_type().is_symlink() || !pre_meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing non-regular or symlinked {label} {}",
                path.display()
            )));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(write)
            .open(path)
            .map_err(|e| {
                StoreError::Custom(format!("failed opening {label} {}: {e}", path.display()))
            })?;
        let meta = file.metadata().map_err(|e| {
            StoreError::Custom(format!("failed fstat {label} {}: {e}", path.display()))
        })?;
        if !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing non-regular {label} {}",
                path.display()
            )));
        }
        Ok((file, meta))
    }
}

fn read_pivot_manifest_safe(path: &Path, label: &str) -> Result<Vec<u8>, StoreError> {
    use std::io::Read as _;
    let (file, meta) = open_regular_nofollow_lock_safe(path, false, true, label)?;
    if meta.len() > MAX_PIVOT_MANIFEST_BYTES {
        return Err(StoreError::Custom(format!(
            "{label} {} exceeds max size ({} > {MAX_PIVOT_MANIFEST_BYTES})",
            path.display(),
            meta.len()
        )));
    }
    let mut raw = Vec::new();
    file.take(MAX_PIVOT_MANIFEST_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| StoreError::Custom(format!("read {label} {}: {e}", path.display())))?;
    if raw.len() as u64 > MAX_PIVOT_MANIFEST_BYTES {
        return Err(StoreError::Custom(format!(
            "{label} {} grew past max size during read",
            path.display()
        )));
    }
    Ok(raw)
}

fn write_pivot_manifest_atomic(
    dir: &Path,
    manifest: &PivotInstallManifest,
) -> Result<(), StoreError> {
    let final_path = pivot_manifest_path(dir);
    let tmp_path = dir.join(format!(
        "{ETHREXDB_PIVOT_MANIFEST_FILENAME}.tmp.{}",
        std::process::id()
    ));
    let bytes = serde_json::to_vec(manifest)
        .map_err(|e| StoreError::Custom(format!("serialize pivot manifest: {e}")))?;
    let mut tmp_guard = StagingFileGuard::new_disarmed(tmp_path.clone());
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC).bits() as i32,
            );
        }
        let mut f = opts.open(&tmp_path).map_err(|e| {
            StoreError::Custom(format!(
                "create pivot manifest tmp {}: {e}",
                tmp_path.display()
            ))
        })?;
        let meta = f.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "fstat pivot manifest tmp {}: {e}",
                tmp_path.display()
            ))
        })?;
        if !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "pivot manifest tmp {} is not a regular file",
                tmp_path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Err(StoreError::Custom(format!(
                    "pivot manifest tmp {} has unexpected nlink={}",
                    tmp_path.display(),
                    meta.nlink()
                )));
            }
            tmp_guard.arm_with_id((meta.dev(), meta.ino()));
        }
        #[cfg(not(unix))]
        tmp_guard.arm();
        f.write_all(&bytes).map_err(|e| {
            StoreError::Custom(format!(
                "write pivot manifest tmp {}: {e}",
                tmp_path.display()
            ))
        })?;
        f.sync_all().map_err(|e| {
            StoreError::Custom(format!(
                "fsync pivot manifest tmp {}: {e}",
                tmp_path.display()
            ))
        })?;
    }
    std::fs::rename(&tmp_path, &final_path).map_err(|e| {
        StoreError::Custom(format!(
            "rename pivot manifest {} -> {}: {e}",
            tmp_path.display(),
            final_path.display()
        ))
    })?;
    tmp_guard.disarm();
    fsync_dir(dir)?;
    Ok(())
}

fn fsync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| StoreError::Custom(format!("fsync dir {}: {e}", dir.display())))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn remove_file_if_exists(path: &Path) -> Result<(), StoreError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StoreError::Custom(format!(
            "remove {}: {e}",
            path.display()
        ))),
    }
}

/// Safely removes an orphaned or superseded `ethrexdb.dat.prev` backup only after proving it is a
/// non-symlinked regular file (not an active same-process `LOCK` inode) and either matches
/// `expected_self_inode` (our own live active state hard link whose `flock` is held by this
/// backend!) OR is unlocked (`flock(LOCK_EX | LOCK_NB)`) and does NOT carry `EDBCODE1` primary
/// slab magic.
fn safe_remove_prev_state_backup(
    prev_path: &Path,
    expected_self_inode: Option<(u64, u64)>,
) -> Result<(), StoreError> {
    if !path_try_exists(prev_path, "stat previous state backup before removal")? {
        return Ok(());
    }
    let (mut f, meta) = open_regular_nofollow_lock_safe(
        prev_path,
        false,
        false,
        "previous state backup before removal",
    )?;
    #[cfg(unix)]
    let matches_self_inode = {
        use std::os::unix::fs::MetadataExt;
        expected_self_inode == Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let matches_self_inode = {
        let _ = expected_self_inode;
        false
    };
    if !matches_self_inode {
        #[cfg(unix)]
        {
            use rustix::fs::{FlockOperation, flock};
            flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                StoreError::Custom(format!(
                    "refusing to remove actively locked file at previous state backup {}: {e}",
                    prev_path.display()
                ))
            })?;
        }
        if meta.len() >= 8 {
            use std::io::Read as _;
            let mut magic = [0u8; 8];
            f.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of previous state backup {}: {e}",
                    prev_path.display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "refusing to remove previous state backup {} containing primary EDBCODE1 slab data",
                    prev_path.display()
                )));
            }
        }
    }
    remove_file_if_exists(prev_path)?;
    drop(f);
    Ok(())
}

fn read_history_durable_canonical_head_with_get<F>(
    mut get: F,
) -> Result<Option<(u64, ethrex_common::H256)>, StoreError>
where
    F: FnMut(&'static str, &[u8]) -> Result<Option<Vec<u8>>, StoreError>,
{
    let Some(latest_bytes) = get(
        CHAIN_DATA,
        &chain_data_key(ChainDataIndex::LatestBlockNumber),
    )?
    else {
        return Ok(None);
    };
    let latest = decode_block_number(latest_bytes)?;
    let durable_num = match get(MISC_VALUES, FLUSHED_UPTO_KEY)? {
        Some(bytes) => decode_block_number(bytes)?.min(latest),
        None => latest,
    };
    let Some(hash_bytes) = get(CANONICAL_BLOCK_HASHES, &durable_num.to_le_bytes())? else {
        return Ok(None);
    };
    let hash = ethrex_common::H256::decode(&hash_bytes)?;
    Ok(Some((durable_num, hash)))
}

fn read_history_durable_canonical_head<H: ChainHistoryStore>(
    history: &H,
) -> Result<Option<(u64, ethrex_common::H256)>, StoreError> {
    let view = history.begin_read()?;
    read_history_durable_canonical_head_with_get(|table, key| view.get(table, key))
}

const ETHREXDB_LOCK_RETRY_STEP: std::time::Duration = std::time::Duration::from_millis(10);
const ETHREXDB_LOCK_RETRY_MAX: std::time::Duration = std::time::Duration::from_millis(500);

/// Retry typed `IoError::FileLocked` contention strictly within `500 ms` (`<= 10 ms` step) to
/// absorb Linux `io_uring` `io_ring_exit_work` asynchronous `flock(LOCK_EX)` teardown after
/// `SIGKILL` (observed up to ~63 ms after `waitpid()`), while failing closed within `500 ms` on
/// live-process lock contention and never retrying non-lock I/O or corruption errors.
fn retry_on_transient_flock<T, F>(mut op: F) -> Result<T, IoError>
where
    F: FnMut() -> Result<T, IoError>,
{
    let deadline = std::time::Instant::now() + ETHREXDB_LOCK_RETRY_MAX;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(IoError::FileLocked) => {
                let now = std::time::Instant::now();
                let Some(remaining) = deadline.checked_duration_since(now) else {
                    return Err(IoError::FileLocked);
                };
                if remaining.is_zero() {
                    return Err(IoError::FileLocked);
                }
                std::thread::sleep(remaining.min(ETHREXDB_LOCK_RETRY_STEP));
                if std::time::Instant::now() >= deadline {
                    return Err(IoError::FileLocked);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Returns `true` iff `err` is an operational I/O failure (including nested allocator/tree/leaf-dir
/// `IoError`s), NOT structural on-disk corruption (`CorruptPage`, `UnexpectedEof`, `NoValidRoot`,
/// `TruncatedFile`, `Page`, `UuidMismatch`, etc.).
fn is_ethrexdb_operational_io_error(err: &ethrexdb::DbError) -> bool {
    let io_err = match err {
        ethrexdb::DbError::Io(io) => Some(io),
        ethrexdb::DbError::Alloc(ethrexdb::AllocError::Io(io)) => Some(io),
        ethrexdb::DbError::Tree(ethrexdb::TreeError::Io(io)) => Some(io),
        ethrexdb::DbError::LeafDir(ethrexdb::LeafDirError::Io(io)) => Some(io),
        _ => None,
    };
    match io_err {
        Some(IoError::CorruptPage(_) | IoError::UnexpectedEof { .. }) => false,
        Some(_) => true,
        None => false,
    }
}

enum EthrexDbHeadCheck {
    Matches,
    Mismatch,
    Corrupt(StoreError),
}

/// Validates a state file (`ethrexdb.dat` or `ethrexdb.dat.prev`) during pivot recovery without
/// following symlinks or closing active same-process `LOCK` inodes. On Unix, requires `nlink == 1`
/// OR (`nlink == 2` shared exclusively with `companion_path` having the exact same `(dev, ino)` —
/// the legitimate pre-swap hard-link case).
#[allow(clippy::type_complexity)]
fn pin_and_validate_recovery_state_file(
    path: &Path,
    companion_path: Option<&Path>,
    label: &str,
) -> Result<(std::fs::File, Option<(u64, u64)>), StoreError> {
    let (file, meta) = open_regular_nofollow_lock_safe(path, false, false, label)?;
    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt;
        let id = (meta.dev(), meta.ino());
        let nlink = meta.nlink();
        if nlink != 1 {
            let shared_exclusively_with_companion = nlink == 2
                && companion_path.is_some_and(|cp| {
                    std::fs::symlink_metadata(cp).is_ok_and(|cm| {
                        !cm.file_type().is_symlink()
                            && cm.file_type().is_file()
                            && (cm.dev(), cm.ino()) == id
                    })
                });
            if !shared_exclusively_with_companion {
                return Err(StoreError::Custom(format!(
                    "refusing externally hard-linked {label} {} (nlink={nlink}) during pivot recovery",
                    path.display()
                )));
            }
        }
        Some(id)
    };
    #[cfg(not(unix))]
    let file_id = {
        let _ = (meta, companion_path);
        None
    };
    Ok((file, file_id))
}

fn open_posix_store_on_pinned_file(
    path: &Path,
    pinned_file: &std::fs::File,
    pinned_id: Option<(u64, u64)>,
    label: &str,
) -> Result<Arc<PosixFileStore>, StoreError> {
    let open_path = {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            let proc_p = PathBuf::from(format!("/proc/self/fd/{}", pinned_file.as_raw_fd()));
            if let (Some(exp_id), Ok(pm)) = (pinned_id, std::fs::metadata(&proc_p))
                && (pm.dev(), pm.ino()) == exp_id
            {
                proc_p
            } else {
                path.to_path_buf()
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pinned_id;
            path.to_path_buf()
        }
    };
    let store = Arc::new(
        retry_on_transient_flock(|| PosixFileStore::open(&open_path))
            .map_err(|e| StoreError::Custom(format!("open {label} {}: {e}", path.display())))?,
    );
    #[cfg(unix)]
    {
        use rustix::fs::{FlockOperation, flock};
        match flock(pinned_file, FlockOperation::NonBlockingLockExclusive) {
            Err(e) if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN => {}
            Ok(()) => {
                let _ = flock(pinned_file, FlockOperation::Unlock);
                drop(store);
                return Err(StoreError::Custom(format!(
                    "{label} {} does not hold exclusive flock on validated recovery descriptor",
                    path.display()
                )));
            }
            Err(e) => {
                drop(store);
                return Err(StoreError::Custom(format!(
                    "failed verifying exclusive flock on {label} {}: {e}",
                    path.display()
                )));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = pinned_file;
    Ok(store)
}

fn validate_ethrexdb_file_head_recovery(
    path: &Path,
    companion_path: Option<&Path>,
    expected: BlockId,
) -> Result<EthrexDbHeadCheck, StoreError> {
    let (pinned_file, pinned_id) =
        pin_and_validate_recovery_state_file(path, companion_path, "ethrexdb recovery state file")?;
    let store = open_posix_store_on_pinned_file(path, &pinned_file, pinned_id, "recovery state")?;
    let cfg = Config::default()
        .cache_bytes(16 * 1024 * 1024)
        .pin_upper_branches(false)
        .preallocate_page_frames(false)
        .disable_storage_row_cache()
        .async_checkpoint(false)
        .auto_checkpoint(false);
    let db = match Database::open(store, cfg) {
        Ok(db) => db,
        Err(err) if is_ethrexdb_operational_io_error(&err) => return Err(map_db_err(err)),
        Err(err) => return Ok(EthrexDbHeadCheck::Corrupt(map_db_err(err))),
    };
    let actual = db.head_block();
    db.shutdown().map_err(map_db_err)?;
    drop(pinned_file);
    if actual == expected {
        Ok(EthrexDbHeadCheck::Matches)
    } else {
        Ok(EthrexDbHeadCheck::Mismatch)
    }
}

fn validate_ethrexdb_file_head(
    path: &Path,
    expected: BlockId,
) -> Result<EthrexDbHeadCheck, StoreError> {
    let store = Arc::new(
        retry_on_transient_flock(|| PosixFileStore::open(path)).map_err(|e| {
            StoreError::Custom(format!("open {} for validation: {e}", path.display()))
        })?,
    );
    let cfg = Config::default()
        .cache_bytes(16 * 1024 * 1024)
        .pin_upper_branches(false)
        .preallocate_page_frames(false)
        .disable_storage_row_cache()
        .async_checkpoint(false)
        .auto_checkpoint(false);
    let db = match Database::open(store, cfg) {
        Ok(db) => db,
        Err(err) if is_ethrexdb_operational_io_error(&err) => return Err(map_db_err(err)),
        Err(err) => return Ok(EthrexDbHeadCheck::Corrupt(map_db_err(err))),
    };
    let actual = db.head_block();
    db.shutdown().map_err(map_db_err)?;
    if actual == expected {
        Ok(EthrexDbHeadCheck::Matches)
    } else {
        Ok(EthrexDbHeadCheck::Mismatch)
    }
}

/// Returns `true` iff `(block_number, block_hash)` is currently canonical in the sidecar's
/// durable metadata (`<= LatestBlockNumber` and matching `CANONICAL_BLOCK_HASHES`).
fn is_block_canonical_in_history<H: ChainHistoryStore>(
    history: &H,
    block_number: u64,
    block_hash: ethrex_common::H256,
) -> Result<bool, StoreError> {
    let Some((head_num, head_hash)) = read_history_durable_canonical_head(history)? else {
        return Ok(false);
    };
    if block_number > head_num {
        return Ok(false);
    }
    if block_number == head_num {
        return Ok(head_hash == block_hash);
    }
    let view = history.begin_read()?;
    let canon = view
        .get(CANONICAL_BLOCK_HASHES, &block_number.to_le_bytes())?
        .and_then(|bytes| ethrex_common::H256::decode(&bytes).ok());
    Ok(canon == Some(block_hash))
}

/// Returns `true` iff the live in-memory `state_store` genuinely holds `manifest`'s target block
/// or a canonical descendant of it — preventing an abandoned competing pivot from ever
/// masquerading as a committed installation when the sidecar already holds the target block.
fn live_state_matches_committed_manifest<H: ChainHistoryStore>(
    state_store: &EthrexStateStore,
    history: &H,
    manifest: &PivotInstallManifest,
) -> Result<bool, StoreError> {
    let db = state_store.database();
    let target = BlockId {
        number: manifest.target_block_number,
        hash: H256(manifest.target_block_hash),
        state_root: H256(manifest.target_state_root),
    };
    let live_durable = db.durable_head().block;
    if live_durable == target || db.head_block() == target {
        return Ok(true);
    }
    if db
        .begin_read(At::BlockHash(target.hash))
        .is_ok_and(|snap| snap.block() == target)
    {
        return Ok(true);
    }
    if live_durable.number > target.number {
        return is_block_canonical_in_history(
            history,
            live_durable.number,
            ethrex_common::H256::from(live_durable.hash.0),
        );
    }
    Ok(false)
}

/// Returns `true` iff the pivot installation described by `manifest` has already been durably
/// committed to canonical sidecar metadata — either the sidecar's canonical head is still at the
/// pivot block itself, or FullSync has already advanced canonical metadata beyond the pivot while
/// keeping the pivot block as a committed, non-stashed canonical ancestor.
fn is_pivot_manifest_committed_with_get<F>(
    manifest: &PivotInstallManifest,
    mut get: F,
) -> Result<bool, StoreError>
where
    F: FnMut(&'static str, &[u8]) -> Result<Option<Vec<u8>>, StoreError>,
{
    // Snap canonical publication atomically deletes `SNAP_RECOVERY_IN_PROGRESS_KEY` in the same
    // sidecar write batch. While that marker is still present on disk, this pivot installation
    // has NOT committed — even if `target_block_number` was already a canonical ancestor.
    if get(MISC_VALUES, crate::store::SNAP_RECOVERY_IN_PROGRESS_KEY)?.is_some() {
        return Ok(false);
    }
    let history_head = read_history_durable_canonical_head_with_get(&mut get)?;
    if let Some((pre_num, pre_hash)) = manifest.pre_install_rocks_head
        && pre_num > manifest.target_block_number
        && history_head == Some((pre_num, ethrex_common::H256::from(pre_hash)))
    {
        // Sidecar is still at the exact higher canonical head from before this installation;
        // a rewind to `target_block_number` never committed.
        return Ok(false);
    }
    let target_hash = ethrex_common::H256::from(manifest.target_block_hash);
    match history_head {
        Some((head_num, head_hash)) if head_num == manifest.target_block_number => {
            Ok(head_hash == target_hash)
        }
        Some((head_num, _)) if head_num > manifest.target_block_number => {
            let canon_at_target = get(
                CANONICAL_BLOCK_HASHES,
                &manifest.target_block_number.to_le_bytes(),
            )?
            .and_then(|bytes| ethrex_common::H256::decode(&bytes).ok());
            let header_present = get(HEADERS, &target_hash.encode_to_vec())?.is_some();
            let not_stashed = get(
                MISC_VALUES,
                &crate::store::stashed_accepted_key(target_hash),
            )?
            .is_none();
            Ok(canon_at_target == Some(target_hash) && header_present && not_stashed)
        }
        _ => Ok(false),
    }
}

fn is_pivot_manifest_committed<H: ChainHistoryStore>(
    history: &H,
    manifest: &PivotInstallManifest,
) -> Result<bool, StoreError> {
    let view = history.begin_read()?;
    is_pivot_manifest_committed_with_get(manifest, |table, key| view.get(table, key))
}

/// Inspects any on-disk pivot installation manifest. Returns `Ok(true)` when no uncommitted pivot
/// installation is active (cleaning up a stranded manifest + `.prev` backup if RocksDB already
/// committed the pivot or a canonical descendant), or `Ok(false)` when an uncommitted pivot
/// installation is genuinely still in progress.
fn path_try_exists(path: &Path, context: &str) -> Result<bool, StoreError> {
    path.try_exists()
        .map_err(|e| StoreError::Custom(format!("{context} {}: {e}", path.display())))
}

/// Verifies that `dir/ethrexdb.dat` is still attached on disk as a non-empty regular non-symlink
/// file matching `expected_live_inode` before discarding `ethrexdb.dat.prev` or
/// `ethrexdb.pivot_manifest`, so detaching/unlinking the live state file can never cause
/// finalization to destroy the sole remaining recoverable generation.
fn verify_live_state_file_attached(
    dir: &Path,
    expected_live_inode: Option<(u64, u64)>,
) -> Result<(), StoreError> {
    let live_path = dir.join(ETHREXDB_STATE_FILENAME);
    let meta = std::fs::symlink_metadata(&live_path).map_err(|e| {
        StoreError::Custom(format!(
            "refusing to finalize pivot: live state {} is missing or unreadable: {e}",
            live_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() == 0 {
        return Err(StoreError::Custom(format!(
            "refusing to finalize pivot: live state {} is empty or non-regular",
            live_path.display()
        )));
    }
    #[cfg(unix)]
    if let Some(exp_id) = expected_live_inode {
        use std::os::unix::fs::MetadataExt;
        let actual_id = (meta.dev(), meta.ino());
        if actual_id != exp_id {
            return Err(StoreError::Custom(format!(
                "refusing to finalize pivot: live state {} inode {actual_id:?} != active state_store inode {exp_id:?}",
                live_path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = expected_live_inode;
    Ok(())
}

fn try_reconcile_committed_pivot_manifest<H: ChainHistoryStore>(
    dir: &Path,
    history: &H,
    live_state: Option<&EthrexStateStore>,
    expected_live_inode: Option<(u64, u64)>,
    expected_prev_inode: Option<(u64, u64)>,
) -> Result<bool, StoreError> {
    let manifest_path = pivot_manifest_path(dir);
    if !path_try_exists(&manifest_path, "stat pivot manifest")? {
        return Ok(true);
    }
    let raw = read_pivot_manifest_safe(&manifest_path, "pivot manifest")?;
    let manifest: PivotInstallManifest = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::Custom(format!("parse pivot manifest: {e}")))?;
    if !is_pivot_manifest_committed(history, &manifest)? {
        return Ok(false);
    }
    if let Some(state_store) = live_state {
        if !live_state_matches_committed_manifest(state_store, history, &manifest)? {
            return Ok(false);
        }
        verify_live_state_file_attached(dir, expected_live_inode)?;
    }
    let prev_path = prev_state_path(dir);
    // Fsync the sidecar WAL containing the canonical FCU and `flushed_upto` marker BEFORE removing
    // either recovery file so power loss can never lose canonical commit metadata while leaving
    // neither manifest nor `.prev` available.
    history.sync_wal()?;
    if live_state.is_some() {
        // Revalidate `ethrexdb.dat` attachment AFTER `sync_wal()` and immediately before
        // destructive cleanup so detachment during WAL sync cannot destroy `.prev`.
        verify_live_state_file_attached(dir, expected_live_inode)?;
    }
    info!(
        target_block = manifest.target_block_number,
        target_hash = %ethrex_common::H256::from(manifest.target_block_hash),
        "Reconciling stranded completed pivot installation manifest before checkpointing"
    );
    safe_remove_prev_state_backup(&prev_path, expected_prev_inode)?;
    remove_file_if_exists(&manifest_path)?;
    fsync_dir(dir)?;
    Ok(true)
}

fn recover_incomplete_pivot_installation<H: ChainHistoryStore>(
    dir: &Path,
    history: &H,
) -> Result<(), StoreError> {
    // Clean up any leftover temporary manifest or backup copy files from a crash mid-write using
    // the exact shared numeric predicate so unrelated operator files are NEVER deleted.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && crate::is_ethrexdb_pivot_temp_filename(name)
            {
                safe_unlink_exclusive_regular_file(&entry.path());
            }
        }
    }

    let manifest_path = pivot_manifest_path(dir);
    let prev_path = prev_state_path(dir);
    let live_path = dir.join(ETHREXDB_STATE_FILENAME);

    let manifest_exists = manifest_path.try_exists().map_err(|e| {
        StoreError::Custom(format!(
            "stat pivot manifest {}: {e} (refusing to discard backup generation)",
            manifest_path.display()
        ))
    })?;
    if !manifest_exists {
        // No pending installation; ONLY discard a leftover `.prev` backup when `ethrexdb.dat` is
        // positively present, non-empty, regular, and opens cleanly as a valid EthrexDB database.
        // If `ethrexdb.dat` is missing or unreadable/corrupt, preserve `.prev` intact and refuse
        // ambiguous recovery so the sole remaining state backup is never destroyed.
        let prev_exists = prev_path.try_exists().map_err(|e| {
            StoreError::Custom(format!(
                "stat previous state backup {}: {e}",
                prev_path.display()
            ))
        })?;
        if prev_exists {
            match std::fs::symlink_metadata(&live_path) {
                Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file() && m.len() > 0 => {}
                Ok(_) => {
                    return Err(StoreError::Custom(format!(
                        "refusing to discard state backup {} while live state {} is empty or non-regular without a pivot manifest",
                        prev_path.display(),
                        live_path.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(StoreError::Custom(format!(
                        "refusing to discard state backup {} while live state {} is absent without a pivot manifest",
                        prev_path.display(),
                        live_path.display()
                    )));
                }
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "stat live state {} while verifying leftover backup {}: {e}",
                        live_path.display(),
                        prev_path.display()
                    )));
                }
            }
            let (pinned_live, pinned_live_id) = pin_and_validate_recovery_state_file(
                &live_path,
                Some(&prev_path),
                "live ethrexdb state",
            )?;
            let check_store = open_posix_store_on_pinned_file(
                &live_path,
                &pinned_live,
                pinned_live_id,
                "live ethrexdb state",
            )?;
            let check_cfg = Config::default()
                .cache_bytes(16 * 1024 * 1024)
                .pin_upper_branches(false)
                .preallocate_page_frames(false)
                .disable_storage_row_cache()
                .async_checkpoint(false)
                .auto_checkpoint(false);
            let check_db = Database::open(check_store, check_cfg).map_err(|e| {
                StoreError::Custom(format!(
                    "refusing to discard state backup {}: live state {} failed validation: {e}",
                    prev_path.display(),
                    live_path.display()
                ))
            })?;
            check_db.shutdown().map_err(map_db_err)?;
            drop(check_db);
            drop(pinned_live);
            safe_remove_prev_state_backup(&prev_path, None)?;
            fsync_dir(dir)?;
        }
        return Ok(());
    }

    let raw = read_pivot_manifest_safe(&manifest_path, "pivot manifest")?;
    let manifest: PivotInstallManifest = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::Custom(format!("parse pivot manifest: {e}")))?;

    let history_head = read_history_durable_canonical_head(history)?;
    let target_hash = ethrex_common::H256::from(manifest.target_block_hash);
    let history_reached_target = is_pivot_manifest_committed(history, &manifest)?;
    let target_block = BlockId {
        number: manifest.target_block_number,
        hash: H256(manifest.target_block_hash),
        state_root: H256(manifest.target_state_root),
    };
    // P0-1: Never accept a manifest as committed solely because the sidecar already names the
    // target block (e.g., after an abandoned competing pivot A left a pending manifest and a retry
    // staged already-canonical target B and crashed before rename). Positively verify that the live
    // `ethrexdb.dat` file itself actually holds `target_block`.
    let live_matches_target = if history_reached_target
        && path_try_exists(
            &live_path,
            "stat live ethrexdb during completed pivot verification",
        )? {
        matches!(
            validate_ethrexdb_file_head_recovery(&live_path, Some(&prev_path), target_block)?,
            EthrexDbHeadCheck::Matches
        )
    } else {
        false
    };

    if history_reached_target && live_matches_target {
        history.sync_wal()?;
        info!(
            target_block = manifest.target_block_number,
            target_hash = %target_hash,
            phase = %manifest.phase,
            "Recovering completed pivot installation: RocksDB and live ethrexdb.dat reached target; keeping new ethrexdb.dat"
        );
        safe_remove_prev_state_backup(&prev_path, None)?;
        remove_file_if_exists(&manifest_path)?;
        fsync_dir(dir)?;
        return Ok(());
    }

    warn!(
        target_block = manifest.target_block_number,
        target_hash = %target_hash,
        rocks_head = ?history_head,
        phase = %manifest.phase,
        "Recovering incomplete pivot installation: RocksDB did not reach target; restoring previous ethrexdb generation"
    );
    let expected_prev = BlockId {
        number: manifest.prev_block_number,
        hash: H256(manifest.prev_block_hash),
        state_root: H256(manifest.prev_state_root),
    };
    if path_try_exists(
        &prev_path,
        "stat previous state backup during pivot recovery",
    )? {
        match validate_ethrexdb_file_head_recovery(&prev_path, Some(&live_path), expected_prev)? {
            EthrexDbHeadCheck::Matches => {
                let stale_lidx = default_lidx_path(&live_path);
                if let Err(e) = remove_file_if_exists(&stale_lidx) {
                    warn!(
                        path = %stale_lidx.display(),
                        error = %e,
                        "Failed to remove stale .lidx during pivot recovery; continuing"
                    );
                }
                let stale_sflt = default_sflt_path(&live_path);
                if let Err(e) = remove_file_if_exists(&stale_sflt) {
                    warn!(
                        path = %stale_sflt.display(),
                        error = %e,
                        "Failed to remove stale .sflt during pivot recovery; continuing"
                    );
                }
                // Handle the pre-swap crash case where `.prev` was hard-linked to `ethrexdb.dat`
                // and POSIX `rename(prev, live)` would be a no-op leaving `nlink == 2`!
                #[cfg(unix)]
                let same_inode_as_live = {
                    use std::os::unix::fs::MetadataExt;
                    match (
                        std::fs::symlink_metadata(&prev_path),
                        std::fs::symlink_metadata(&live_path),
                    ) {
                        (Ok(pm), Ok(lm)) => {
                            pm.file_type().is_file()
                                && lm.file_type().is_file()
                                && (pm.dev(), pm.ino()) == (lm.dev(), lm.ino())
                        }
                        _ => false,
                    }
                };
                #[cfg(not(unix))]
                let same_inode_as_live = false;
                if same_inode_as_live {
                    safe_remove_prev_state_backup(&prev_path, None)?;
                    fsync_file_and_parent(&live_path, dir)?;
                } else {
                    std::fs::rename(&prev_path, &live_path).map_err(|e| {
                        StoreError::Custom(format!(
                            "restore previous ethrexdb {} -> {}: {e}",
                            prev_path.display(),
                            live_path.display()
                        ))
                    })?;
                    fsync_file_and_parent(&live_path, dir)?;
                }
            }
            EthrexDbHeadCheck::Mismatch | EthrexDbHeadCheck::Corrupt(_) => {
                // Never overwrite an intact live database with an invalid or truncated backup.
                let live_status =
                    if path_try_exists(&live_path, "stat live ethrexdb during pivot recovery")? {
                        Some(validate_ethrexdb_file_head_recovery(
                            &live_path,
                            Some(&prev_path),
                            expected_prev,
                        )?)
                    } else {
                        None
                    };
                match live_status {
                    Some(EthrexDbHeadCheck::Matches) => {
                        warn!(
                            prev_path = %prev_path.display(),
                            "Discarding invalid/truncated backup; live ethrexdb.dat already matches previous generation"
                        );
                        safe_remove_prev_state_backup(&prev_path, None)?;
                    }
                    Some(EthrexDbHeadCheck::Corrupt(live_err)) => return Err(live_err),
                    Some(EthrexDbHeadCheck::Mismatch) | None => {
                        return Err(StoreError::Custom(format!(
                            "incomplete pivot recovery failed: backup {} does not match recorded previous generation {:?}",
                            prev_path.display(),
                            expected_prev
                        )));
                    }
                }
            }
        }
    } else {
        // Uncommitted pivot manifest with no `.prev` backup (whether `has_prev == true` or a
        // legacy `has_prev == false`): NEVER accept an uncommitted pivot silently — verify live
        // `ethrexdb.dat` matches `expected_prev`, or fail closed!
        let live_status =
            if path_try_exists(&live_path, "stat live ethrexdb during pivot recovery")? {
                Some(validate_ethrexdb_file_head_recovery(
                    &live_path,
                    None,
                    expected_prev,
                )?)
            } else {
                None
            };
        match live_status {
            Some(EthrexDbHeadCheck::Matches) => {}
            Some(EthrexDbHeadCheck::Corrupt(live_err)) => return Err(live_err),
            Some(EthrexDbHeadCheck::Mismatch) | None => {
                return Err(StoreError::Custom(format!(
                    "incomplete pivot recovery failed: missing backup {} (has_prev={}) and live {} does not match recorded previous generation {:?}",
                    prev_path.display(),
                    manifest.has_prev,
                    live_path.display(),
                    expected_prev
                )));
            }
        }
    }
    remove_file_if_exists(&manifest_path)?;
    fsync_dir(dir)?;
    Ok(())
}

fn encode_raw_code_for_legacy_read(code_hash: [u8; 32], raw: &[u8]) -> Vec<u8> {
    let h = ethrex_common::H256::from(code_hash);
    let jd = ethrex_common::types::Code::compute_jumpdests(raw);
    let code = ethrex_common::types::Code::from_parts_unchecked(h, raw, jd);
    crate::store::encode_code(&code)
}

#[inline]
pub fn is_ethrexdb_state_table(table: &'static str) -> bool {
    matches!(
        table,
        ACCOUNT_FLATKEYVALUE | STORAGE_FLATKEYVALUE | ACCOUNT_TRIE_NODES | STORAGE_TRIE_NODES
    )
}

fn map_db_err(err: ethrexdb::DbError) -> StoreError {
    match err {
        ethrexdb::DbError::Bulk(BulkError::StateRootMismatch { expected, actual }) => {
            StoreError::StateRootMismatch(Box::new((
                ethrex_common::H256::from(expected.0),
                ethrex_common::H256::from(actual.0),
            )))
        }
        other => StoreError::Custom(format!("ethrexdb: {other}")),
    }
}

fn map_diff_err(err: ethrexdb::DiffError) -> StoreError {
    StoreError::Custom(format!("ethrexdb key/diff error: {err}"))
}

fn map_codec_err(err: ethrexdb::CodecError) -> StoreError {
    StoreError::Custom(format!("ethrexdb codec error: {err}"))
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse::<usize>().ok()
}

fn env_bool_default(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => match v.trim() {
            "1" | "true" | "TRUE" | "on" | "ON" => true,
            "0" | "false" | "FALSE" | "off" | "OFF" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

fn default_sflt_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".sflt");
    PathBuf::from(os)
}

fn auto_lidx_enabled_with_config(config_lidx: Option<bool>) -> bool {
    // Respect the underlying `ethrexdb` disable switch (`ETHREXDB_LIDX`), then `ethrex.toml`.
    if std::env::var_os("ETHREXDB_LIDX").is_some() {
        return env_bool_default("ETHREXDB_LIDX", true);
    }
    config_lidx.unwrap_or(true)
}

#[cfg(test)]
fn auto_lidx_enabled() -> bool {
    auto_lidx_enabled_with_config(None)
}

fn resolve_sflt_load_path(state_path: &Path, config_sflt_path: Option<&Path>) -> (PathBuf, bool) {
    if let Ok(v) = std::env::var("ETHREXDB_SFLT_PATH") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return (PathBuf::from(trimmed), true);
        }
    }
    if let Some(cfg_path) = config_sflt_path
        && !cfg_path.as_os_str().is_empty()
    {
        return (cfg_path.to_path_buf(), true);
    }
    (default_sflt_path(state_path), false)
}

/// Automatically load or rebuild a 1-hop `.lidx` [`ethrexdb::LeafDirectory`] for a non-empty
/// Format v2–v6 database. Rebuilding scans only `L1` branches (`~0.75 s` on Mainnet, zero `L0`
/// leaf reads) and is strictly best-effort so startup/activation never fails if sidecar I/O fails.
/// Always persists strictly to the canonical sidecar path `default_lidx_path(&state_path)`.
///
/// Returns `true` ONLY when this call actually persisted a freshly built `.lidx` sidecar to
/// `default_lidx` (`save_leaf_directory` returned `Ok(true)`).
fn attach_or_build_leaf_directory(
    db: &Database,
    default_lidx: &Path,
    load_existing: bool,
    save_after_build: bool,
    lidx_enabled: bool,
) -> bool {
    if !lidx_enabled || !db.is_format_v2() || db.durable_head().block.state_root == EMPTY_TRIE_HASH
    {
        return false;
    }

    // `Database::open` already auto-loads a valid `.lidx` sidecar; avoid loading a duplicate copy.
    if db.leaf_directory_stats().is_some() {
        return false;
    }

    if load_existing && default_lidx.exists() {
        let t0 = std::time::Instant::now();
        match db.load_leaf_directory(default_lidx) {
            Ok(Some(st)) => {
                info!(
                    path = %default_lidx.display(),
                    load_ms = format_args!("{:.2}", t0.elapsed().as_secs_f64() * 1000.0),
                    leaf_count = st.leaf_count,
                    memory_bytes = st.memory_bytes,
                    "Loaded bound ethrexdb .lidx leaf directory"
                );
                return false;
            }
            Ok(None) => {
                info!(
                    path = %default_lidx.display(),
                    "Existing ethrexdb .lidx sidecar is stale or invalid; rebuilding from L1 branches"
                );
            }
            Err(e) => {
                warn!(
                    path = %default_lidx.display(),
                    error = %e,
                    "Failed to load ethrexdb .lidx sidecar; rebuilding from L1 branches"
                );
            }
        }
    }

    let t_build = std::time::Instant::now();
    match db.build_leaf_directory() {
        Ok(st) => {
            info!(
                build_ms = format_args!("{:.2}", t_build.elapsed().as_secs_f64() * 1000.0),
                leaf_count = st.leaf_count,
                memory_bytes = st.memory_bytes,
                "Built and attached ethrexdb .lidx 1-hop leaf directory"
            );
            if save_after_build {
                return save_leaf_directory_best_effort(db, default_lidx);
            }
        }
        Err(e) => {
            warn!(
                error = %e,
                "Failed to build ethrexdb .lidx leaf directory; continuing with tree traversal"
            );
        }
    }
    false
}

fn save_leaf_directory_best_effort(db: &Database, default_lidx: &Path) -> bool {
    match db.save_leaf_directory(default_lidx) {
        Ok(true) => {
            info!(
                path = %default_lidx.display(),
                "Persisted ethrexdb .lidx leaf directory sidecar"
            );
            true
        }
        Ok(false) => false,
        Err(e) => {
            warn!(
                path = %default_lidx.display(),
                error = %e,
                "Failed to persist ethrexdb .lidx sidecar; in-memory leaf directory remains active"
            );
            false
        }
    }
}

/// Best-effort load of an existing bound `.sflt` sidecar on startup (zero startup delay if
/// missing; fail-closed on stale/corrupt/unkeyed sidecars, falling back cleanly to authoritative
/// reads). If an explicit `ETHREXDB_SFLT_PATH` misses and differs from the default sidecar path,
/// also checks the default sidecar before any opt-in rebuild so a previously auto-built sidecar
/// is reused instead of rebuilt on every restart.
fn try_load_bound_storage_filter(
    db: &Database,
    state_path: &Path,
    config_sflt_path: Option<&Path>,
) -> bool {
    let (primary_path, explicit_env) = resolve_sflt_load_path(state_path, config_sflt_path);
    if try_load_sflt_from_path(db, &primary_path, explicit_env) {
        return true;
    }
    if explicit_env {
        let fallback_default = default_sflt_path(state_path);
        if fallback_default != primary_path && fallback_default.exists() {
            return try_load_sflt_from_path(db, &fallback_default, false);
        }
    }
    false
}

fn try_load_sflt_from_path(db: &Database, sflt_path: &Path, explicit_env: bool) -> bool {
    if !sflt_path.exists() {
        return false;
    }
    let t_sflt = std::time::Instant::now();
    match db.load_storage_filter(sflt_path) {
        Ok(Some(st)) => {
            let load_ms = t_sflt.elapsed().as_secs_f64() * 1000.0;
            if explicit_env {
                eprintln!(
                    "[M14_SFLT_LOAD] path={} load_ms={:.2} mem_bytes={} num_blocks={} covered_contracts={} covered_slots={} all_storage={} disk_gen={} is_ribbon={} fp_bits={}",
                    sflt_path.display(),
                    load_ms,
                    st.memory_bytes,
                    st.num_blocks,
                    st.covered_contracts,
                    st.covered_slots,
                    st.all_storage_mode,
                    st.disk_generation,
                    st.is_ribbon,
                    st.fingerprint_bits,
                );
            }
            info!(
                path = %sflt_path.display(),
                load_ms = format_args!("{:.2}", load_ms),
                memory_bytes = st.memory_bytes,
                covered_contracts = st.covered_contracts,
                covered_slots = st.covered_slots,
                all_storage = st.all_storage_mode,
                is_ribbon = st.is_ribbon,
                fp_bits = st.fingerprint_bits,
                "Loaded bound ethrexdb .sflt storage filter sidecar"
            );
            true
        }
        Ok(None) => {
            info!(
                path = %sflt_path.display(),
                "Skipping stale, mismatched, or legacy unkeyed ethrexdb .sflt sidecar; using authoritative reads"
            );
            false
        }
        Err(e) => {
            warn!(
                path = %sflt_path.display(),
                error = %e,
                "Failed to load ethrexdb .sflt sidecar; continuing with authoritative reads"
            );
            false
        }
    }
}

const DEFAULT_AUTO_SFLT_BUDGET_MIB: usize = 64;
const DEFAULT_AUTO_SFLT_FP_BITS: u8 = 7;
const DEFAULT_AUTO_SFLT_TRIGGER_BLOCKS: u64 = 32;
const MAX_AUTO_SFLT_ATTEMPTS: u32 = 2;
const MAX_AUTO_SFLT_CANCELLATIONS: u32 = 2;
const AUTO_SFLT_OVERFLOW_COOLDOWN_MULT: u64 = 4;
const AUTO_SFLT_MIN_HEADROOM_BYTES: usize = 1024 * 1024 * 1024;

const AUTO_SFLT_OUTCOME_RUNNING: u8 = 0;
const AUTO_SFLT_OUTCOME_DONE: u8 = 1;
const AUTO_SFLT_OUTCOME_CANCELLED: u8 = 2;
const AUTO_SFLT_OUTCOME_ERR: u8 = 3;
const AUTO_SFLT_OUTCOME_OVERFLOW: u8 = 4;

#[inline]
fn default_auto_sflt_workers_for(cpus: usize) -> usize {
    if cpus <= 6 { 1 } else { 2 }
}

#[inline]
fn parse_bool_str(raw: Option<&str>, default: bool) -> bool {
    match raw.map(str::trim) {
        Some("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON") => true,
        Some("0" | "false" | "FALSE" | "no" | "NO" | "off" | "OFF") => false,
        _ => default,
    }
}

#[inline]
fn memory_headroom_sufficient(
    mem_available: Option<usize>,
    cgroup_headroom: Option<usize>,
) -> bool {
    if let Some(avail) = mem_available
        && avail < AUTO_SFLT_MIN_HEADROOM_BYTES
    {
        return false;
    }
    if let Some(cg) = cgroup_headroom
        && cg < AUTO_SFLT_MIN_HEADROOM_BYTES
    {
        return false;
    }
    true
}

#[inline]
fn is_snapshot_delta_overflow_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("delta capacity exceeded") || lower.contains("overflow")
}

#[cfg(any(target_os = "linux", test))]
fn cgroup_headroom_up_to_root(
    mount: &Path,
    relative: &str,
    limit_file: &str,
    usage_file: &str,
) -> Option<usize> {
    let mut dir = mount.join(relative.trim_start_matches('/'));
    let mut min_headroom: Option<usize> = None;
    loop {
        if let Some(limit) = std::fs::read_to_string(dir.join(limit_file))
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            && let Some(usage) = std::fs::read_to_string(dir.join(usage_file))
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
        {
            let rem = limit.saturating_sub(usage);
            min_headroom = Some(min_headroom.map_or(rem, |cur| cur.min(rem)));
        }
        if dir == mount || !dir.pop() {
            return min_headroom;
        }
    }
}

fn has_auto_sflt_memory_headroom() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mem_available = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
            s.lines().find_map(|line| {
                let rest = line.strip_prefix("MemAvailable:")?;
                let kib = rest.split_whitespace().next()?.parse::<usize>().ok()?;
                kib.checked_mul(1024)
            })
        });
        let cgroup_headroom =
            std::fs::read_to_string("/proc/self/cgroup")
                .ok()
                .and_then(|cgroups| {
                    let v2 = cgroups
                        .lines()
                        .find_map(|line| line.strip_prefix("0::"))
                        .and_then(|relative| {
                            cgroup_headroom_up_to_root(
                                Path::new("/sys/fs/cgroup"),
                                relative,
                                "memory.max",
                                "memory.current",
                            )
                        });
                    v2.or_else(|| {
                        let relative = cgroups.lines().find_map(|line| {
                            let mut fields = line.splitn(3, ':');
                            let controllers = fields.nth(1)?;
                            let path = fields.next()?;
                            controllers
                                .split(',')
                                .any(|controller| controller == "memory")
                                .then_some(path)
                        })?;
                        cgroup_headroom_up_to_root(
                            Path::new("/sys/fs/cgroup/memory"),
                            relative,
                            "memory.limit_in_bytes",
                            "memory.usage_in_bytes",
                        )
                    })
                });
        memory_headroom_sufficient(mem_available, cgroup_headroom)
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AutoSfltConfig {
    enabled: bool,
    budget_bytes: usize,
    trigger_blocks: u64,
    max_workers: usize,
}

impl AutoSfltConfig {
    #[cfg(test)]
    fn from_env_values(enabled_raw: Option<&str>, cpus: usize) -> Self {
        let enabled = parse_bool_str(enabled_raw, true);
        Self {
            enabled,
            budget_bytes: DEFAULT_AUTO_SFLT_BUDGET_MIB * 1024 * 1024,
            trigger_blocks: DEFAULT_AUTO_SFLT_TRIGGER_BLOCKS,
            max_workers: default_auto_sflt_workers_for(cpus),
        }
    }

    fn from_env_and_config(config_enabled: Option<bool>) -> Self {
        let cpus = ethrex_common::utils::effective_fast_cpus();
        let env_raw = std::env::var("ETHREXDB_AUTO_SFLT").ok();
        let default_enabled = config_enabled.unwrap_or(true);
        let enabled = parse_bool_str(env_raw.as_deref(), default_enabled);
        Self {
            enabled,
            budget_bytes: DEFAULT_AUTO_SFLT_BUDGET_MIB * 1024 * 1024,
            trigger_blocks: DEFAULT_AUTO_SFLT_TRIGGER_BLOCKS,
            max_workers: default_auto_sflt_workers_for(cpus),
        }
    }
}

#[cfg(test)]
struct AutoSfltTestHook {
    entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// When true, the test worker stays parked until `release_rx` fires even after `cancel` is set,
    /// allowing deterministic tests to verify that `flush_for_shutdown()` finishes the canonical
    /// durability flush BEFORE joining a stalled worker.
    ignore_cancel_until_release: bool,
}

struct ActiveAutoSfltJob {
    generation: u64,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    outcome: Arc<std::sync::atomic::AtomicU8>,
    handle: std::thread::JoinHandle<()>,
}

struct AutoSfltInner {
    config: AutoSfltConfig,
    generation: u64,
    live_commits: u64,
    next_trigger_blocks: u64,
    paused: usize,
    shutting_down: bool,
    triggered: bool,
    completed: bool,
    failures: u32,
    cancellations: u32,
    job: Option<ActiveAutoSfltJob>,
    #[cfg(test)]
    test_hook: Option<Arc<AutoSfltTestHook>>,
    #[cfg(test)]
    headroom_override: Option<bool>,
}

/// Coordinates automatic, non-blocking, snapshot-based background `l3hot64m` `.sflt` construction
/// after live blocks have trained `Database`'s `EmptySloadTracker`.
///
/// Strict concurrency & persistence invariants:
/// - Live automatic builds are **in-memory only**: `Database::save_storage_filter` is NEVER called
///   from the background worker (so live FCU `checkpoint_through` never blocks on filter
///   serialization/fsync, and no stale mid-run sidecar is written). EthrexDB's snapshot builder
///   still briefly takes its internal `checkpoint_lock` only for snapshot registration and final
///   publication, running all scanning, solving, and delta replay outside the lock.
///   Automatic sidecar persistence runs ONLY at `flush_for_shutdown()` strictly AFTER the
///   authoritative canonical durability flush completes, binding it to the exact final durable
///   generation.
/// - `signal_shutdown()` is **100% lock-free**: it sets `shutting_down` and signals the active
///   cancellation token via `ArcSwapOption` without acquiring any mutex, so optional filter work
///   can NEVER delay `flush_or_checkpoint_canonical()`.
/// - `state` is a **pure leaf lock**: NEVER held across `pub_fence`, `handle.join()`, `/proc` or
///   cgroup I/O, or `thread::spawn()`. Callers of `on_live_commit()` may hold `v2_branch_lock`;
///   `on_live_commit()` uses non-blocking `try_lock()` on the admission path (taking the brief
///   leaf `state.lock()` only to record an already-finished job outcome or newly spawned handle)
///   and NEVER joins an unfinished worker.
/// - `join_lock` serializes `pause_and_join()` / `join_after_shutdown()` (and non-blocking
///   `try_lock()` during spawn registration) outside `state`, and is NEVER acquired blockingly
///   while holding `ckpt_lock`, `v2_branch_lock`, or `pub_fence`.
/// - The background worker thread NEVER acquires `state`, `join_lock`, `swap_lock`, `ckpt_lock`,
///   `v2_branch_lock`, or `pub_fence`.
struct AutoSfltCoordinator {
    enabled: std::sync::atomic::AtomicBool,
    shutting_down: std::sync::atomic::AtomicBool,
    paused: std::sync::atomic::AtomicUsize,
    /// Generation for which auto-sflt is already attached/terminal (read-only 1-ns fast path;
    /// `u64::MAX` means not terminal for the active generation).
    fast_done_gen: AtomicU64,
    /// Lock-free pointer to the currently active worker's cancellation token so `signal_shutdown()`
    /// never blocks on any mutex before the authoritative durability flush.
    active_cancel: ArcSwapOption<std::sync::atomic::AtomicBool>,
    pub_fence: Arc<PublicationFence>,
    state: Mutex<AutoSfltInner>,
    join_lock: Mutex<()>,
}

struct AutoSfltPauseGuard<'a> {
    coord: &'a AutoSfltCoordinator,
    reset_generation: Option<u64>,
    cancelled_active_job: bool,
}

impl AutoSfltPauseGuard<'_> {
    fn reset_for_new_generation(&mut self, new_gen: u64) {
        self.reset_generation = Some(new_gen);
    }
}

impl Drop for AutoSfltPauseGuard<'_> {
    fn drop(&mut self) {
        {
            let mut st = self.coord.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(new_gen) = self.reset_generation {
                st.generation = new_gen;
                st.live_commits = 0;
                st.next_trigger_blocks = st.config.trigger_blocks;
                st.triggered = false;
                st.completed = false;
                st.failures = 0;
                st.cancellations = 0;
                self.coord.fast_done_gen.store(u64::MAX, Ordering::Release);
            } else if self.cancelled_active_job
                && !st.completed
                && !st.shutting_down
                && st.job.is_none()
            {
                if st.cancellations < MAX_AUTO_SFLT_CANCELLATIONS
                    && st.failures < MAX_AUTO_SFLT_ATTEMPTS
                {
                    st.live_commits = 0;
                    st.next_trigger_blocks = st.config.trigger_blocks;
                    st.triggered = false;
                } else {
                    st.triggered = true;
                    self.coord
                        .fast_done_gen
                        .store(st.generation, Ordering::Release);
                }
            }
            st.paused = st.paused.saturating_sub(1);
        }
        self.coord.paused.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AutoSfltCoordinator {
    fn new(
        pub_fence: Arc<PublicationFence>,
        config: AutoSfltConfig,
        already_attached: bool,
    ) -> Self {
        let initial_gen = pub_fence.current_generation();
        let fast_done = if already_attached {
            initial_gen
        } else {
            u64::MAX
        };
        Self {
            enabled: std::sync::atomic::AtomicBool::new(config.enabled),
            shutting_down: std::sync::atomic::AtomicBool::new(false),
            paused: std::sync::atomic::AtomicUsize::new(0),
            fast_done_gen: AtomicU64::new(fast_done),
            active_cancel: ArcSwapOption::from(None),
            pub_fence,
            state: Mutex::new(AutoSfltInner {
                next_trigger_blocks: config.trigger_blocks,
                config,
                generation: initial_gen,
                live_commits: 0,
                paused: 0,
                shutting_down: false,
                triggered: already_attached,
                completed: already_attached,
                failures: 0,
                cancellations: 0,
                job: None,
                #[cfg(test)]
                test_hook: None,
                #[cfg(test)]
                headroom_override: None,
            }),
            join_lock: Mutex::new(()),
        }
    }

    #[inline]
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn apply_job_outcome(
        &self,
        st: &mut AutoSfltInner,
        job_gen: u64,
        outcome: u8,
        joined_ok: bool,
    ) -> bool {
        if !joined_ok {
            warn!(
                "Background ethrexdb L3-hot .sflt worker panicked; continuing with authoritative reads"
            );
        }
        if st.generation != job_gen {
            return false;
        }
        if !joined_ok {
            st.failures = st.failures.saturating_add(1);
            if st.failures < MAX_AUTO_SFLT_ATTEMPTS && !st.shutting_down && !st.completed {
                st.live_commits = 0;
                st.next_trigger_blocks = st.config.trigger_blocks;
                st.triggered = false;
            } else {
                st.triggered = true;
                self.fast_done_gen.store(st.generation, Ordering::Release);
            }
            return false;
        }
        match outcome {
            AUTO_SFLT_OUTCOME_DONE => {
                st.completed = true;
                st.triggered = true;
                self.fast_done_gen.store(st.generation, Ordering::Release);
                false
            }
            AUTO_SFLT_OUTCOME_CANCELLED => {
                st.cancellations = st.cancellations.saturating_add(1);
                true
            }
            AUTO_SFLT_OUTCOME_OVERFLOW => {
                st.failures = st.failures.saturating_add(1);
                if st.failures < MAX_AUTO_SFLT_ATTEMPTS && !st.shutting_down {
                    st.live_commits = 0;
                    st.next_trigger_blocks = st
                        .config
                        .trigger_blocks
                        .saturating_mul(AUTO_SFLT_OVERFLOW_COOLDOWN_MULT);
                    st.triggered = false;
                } else {
                    st.triggered = true;
                    self.fast_done_gen.store(st.generation, Ordering::Release);
                }
                false
            }
            _ => {
                st.failures = st.failures.saturating_add(1);
                if st.failures < MAX_AUTO_SFLT_ATTEMPTS && !st.shutting_down {
                    st.live_commits = 0;
                    st.next_trigger_blocks = st.config.trigger_blocks;
                    st.triggered = false;
                } else {
                    st.triggered = true;
                    self.fast_done_gen.store(st.generation, Ordering::Release);
                }
                false
            }
        }
    }

    #[cfg(test)]
    fn configure_for_test(&self, cfg: AutoSfltConfig, already_attached: bool) {
        let _join_guard = self.join_lock.lock().unwrap_or_else(|e| e.into_inner());
        let prev_job = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.job.take()
        };
        if let Some(job) = prev_job {
            job.cancel.store(true, Ordering::Release);
            let _ = job.handle.join();
            self.active_cancel.store(None);
        }
        let cur_gen = self.pub_fence.current_generation();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.config = cfg;
        st.generation = cur_gen;
        st.live_commits = 0;
        st.next_trigger_blocks = cfg.trigger_blocks.max(1);
        st.failures = 0;
        st.cancellations = 0;
        st.completed = already_attached;
        st.triggered = already_attached;
        st.test_hook = None;
        // Decouple integration tests from host memory availability while keeping the real Linux
        // headroom parser unit-tested separately.
        st.headroom_override = Some(true);
        self.enabled.store(cfg.enabled, Ordering::Release);
        self.fast_done_gen.store(
            if already_attached { cur_gen } else { u64::MAX },
            Ordering::Release,
        );
    }

    #[cfg(test)]
    fn set_test_hook(&self, hook: Option<Arc<AutoSfltTestHook>>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.test_hook = hook;
    }

    #[cfg(test)]
    fn wait_for_idle_for_test(&self) {
        let _join_guard = self.join_lock.lock().unwrap_or_else(|e| e.into_inner());
        let job = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.job.take()
        };
        if let Some(job) = job {
            let job_gen = job.generation;
            let outcome_ref = Arc::clone(&job.outcome);
            job.handle
                .join()
                .expect("auto-sflt background worker panicked in test");
            self.active_cancel.store(None);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ =
                self.apply_job_outcome(&mut st, job_gen, outcome_ref.load(Ordering::Acquire), true);
        }
    }

    /// Pause new auto-sflt spawns and join any active worker outside `state` lock.
    /// NEVER call while holding `ckpt_lock`, `v2_branch_lock`, or `pub_fence`.
    fn pause_and_join(&self) -> AutoSfltPauseGuard<'_> {
        self.paused.fetch_add(1, Ordering::AcqRel);
        let _join_guard = self.join_lock.lock().unwrap_or_else(|e| e.into_inner());
        let job = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.paused = st.paused.saturating_add(1);
            st.job.take()
        };
        let mut cancelled_active_job = false;
        if let Some(job) = job {
            let job_gen = job.generation;
            let outcome_ref = Arc::clone(&job.outcome);
            job.cancel.store(true, Ordering::Release);
            let joined_ok = job.handle.join().is_ok();
            self.active_cancel.store(None);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            cancelled_active_job = self.apply_job_outcome(
                &mut st,
                job_gen,
                outcome_ref.load(Ordering::Acquire),
                joined_ok,
            );
        }
        AutoSfltPauseGuard {
            coord: self,
            reset_generation: None,
            cancelled_active_job,
        }
    }

    /// 100% lock-free shutdown signal: permanently closes future auto-sflt spawns and requests
    /// cooperative cancellation of any active worker without acquiring any mutex.
    fn signal_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(cancel) = self.active_cancel.load_full() {
            cancel.store(true, Ordering::Release);
        }
    }

    /// Reap any active background worker after `signal_shutdown()`. Called strictly AFTER the
    /// authoritative canonical durability flush in `flush_for_shutdown()` (and in `Drop`).
    fn join_after_shutdown(&self) {
        self.signal_shutdown();
        let _join_guard = self.join_lock.lock().unwrap_or_else(|e| e.into_inner());
        let job = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutting_down = true;
            st.job.take()
        };
        if let Some(job) = job {
            let job_gen = job.generation;
            let outcome_ref = Arc::clone(&job.outcome);
            job.cancel.store(true, Ordering::Release);
            let joined_ok = job.handle.join().is_ok();
            self.active_cancel.store(None);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.apply_job_outcome(
                &mut st,
                job_gen,
                outcome_ref.load(Ordering::Acquire),
                joined_ok,
            );
        }
    }

    /// Non-blocking live-commit admission hook invoked strictly AFTER dropping `pub_fence`.
    /// Callers may hold `v2_branch_lock`; `state` is held ONLY for pure in-memory bookkeeping
    /// (never across `pub_fence`, `handle.join()`, `/proc`/cgroup I/O, or `thread::spawn()`).
    fn on_live_commit(&self, store: &Arc<EthrexStateStore>, commit_gen: u64) {
        if !self.enabled.load(Ordering::Relaxed)
            || self.shutting_down.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire) > 0
            || self.fast_done_gen.load(Ordering::Acquire) == commit_gen
        {
            return;
        }
        // Check `pub_fence` generation strictly OUTSIDE `state`.
        if self.pub_fence.current_generation() != commit_gen {
            return;
        }

        // Step 1: Extract any already-finished job without blocking and join it OUTSIDE `state`.
        let finished_job = {
            let Ok(mut st) = self.state.try_lock() else {
                return;
            };
            if st.job.as_ref().is_some_and(|j| j.handle.is_finished()) {
                st.job.take()
            } else {
                None
            }
        };
        if let Some(prev) = finished_job {
            let job_gen = prev.generation;
            let outcome_ref = Arc::clone(&prev.outcome);
            let joined_ok = prev.handle.join().is_ok();
            self.active_cancel.store(None);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.apply_job_outcome(
                &mut st,
                job_gen,
                outcome_ref.load(Ordering::Acquire),
                joined_ok,
            );
        }

        // Step 2: Advance generation-scoped counter and check if threshold is met (pure leaf lock).
        let (cfg, headroom_override) = {
            let Ok(mut st) = self.state.try_lock() else {
                return;
            };
            if !st.config.enabled
                || st.shutting_down
                || self.shutting_down.load(Ordering::Acquire)
                || st.paused > 0
                || st.generation != commit_gen
                || st.triggered
                || st.completed
                || st.job.is_some()
            {
                return;
            }
            st.live_commits = st.live_commits.saturating_add(1);
            if st.live_commits < st.next_trigger_blocks {
                return;
            }
            #[cfg(test)]
            let hr = st.headroom_override;
            #[cfg(not(test))]
            let hr: Option<bool> = None;
            (st.config, hr)
        };

        // Step 3: Check DB state and host/cgroup memory headroom strictly OUTSIDE `state`.
        let db = store.database();
        if db.storage_filter_stats().is_some() {
            if let Ok(mut st) = self.state.try_lock()
                && st.generation == commit_gen
            {
                st.completed = true;
                st.triggered = true;
                self.fast_done_gen.store(commit_gen, Ordering::Release);
            }
            return;
        }
        if !db.is_format_v2()
            || db.durable_head().block.state_root == EMPTY_TRIE_HASH
            || db.empty_sload_total_misses() == 0
        {
            return;
        }
        let has_headroom = headroom_override.unwrap_or_else(has_auto_sflt_memory_headroom);
        if !has_headroom {
            if let Ok(mut st) = self.state.try_lock()
                && st.generation == commit_gen
                && !st.triggered
            {
                st.live_commits = 0;
            }
            return;
        }

        // Step 4: Non-blocking `join_lock.try_lock()` serializes thread registration against
        // `pause_and_join()` / `join_after_shutdown()` without ever blocking live commits.
        let Ok(_spawn_guard) = self.join_lock.try_lock() else {
            return;
        };
        if self.shutting_down.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire) > 0
            || self.pub_fence.current_generation() != commit_gen
        {
            return;
        }

        // Reserve launch slot under pure leaf `state` lock, then drop `state` BEFORE spawning.
        #[cfg(test)]
        let test_hook: Option<Arc<AutoSfltTestHook>>;
        {
            let Ok(mut st) = self.state.try_lock() else {
                return;
            };
            if !st.config.enabled
                || st.shutting_down
                || st.paused > 0
                || st.generation != commit_gen
                || st.triggered
                || st.completed
                || st.job.is_some()
            {
                return;
            }
            #[cfg(test)]
            {
                test_hook = st.test_hook.clone();
            }
            st.triggered = true;
        }

        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.active_cancel.store(Some(Arc::clone(&cancel)));
        // Re-check `shutting_down` AFTER publishing `active_cancel` so a concurrent lock-free
        // `signal_shutdown()` can never miss this token.
        if self.shutting_down.load(Ordering::Acquire) {
            cancel.store(true, Ordering::Release);
            self.active_cancel.store(None);
            return;
        }

        let worker_cancel = Arc::clone(&cancel);
        let outcome = Arc::new(std::sync::atomic::AtomicU8::new(AUTO_SFLT_OUTCOME_RUNNING));
        let worker_outcome = Arc::clone(&outcome);
        let target_store = Arc::clone(store);

        let spawn_res = std::thread::Builder::new()
            .name("ethrexdb-auto-sflt".to_string())
            .spawn(move || {
                #[cfg(test)]
                if let Some(hook) = test_hook {
                    if let Some(tx) = hook
                        .entered_tx
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = hook
                        .release_rx
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        while hook.ignore_cancel_until_release
                            || !worker_cancel.load(Ordering::Acquire)
                        {
                            match rx.recv_timeout(std::time::Duration::from_millis(5)) {
                                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                    break;
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            }
                        }
                    }
                }
                if worker_cancel.load(Ordering::Acquire) {
                    worker_outcome.store(AUTO_SFLT_OUTCOME_CANCELLED, Ordering::Release);
                    return;
                }
                // Cooperative `R1` yield: defer starting heavy multi-worker `.sflt` storage scans
                // while a latency-critical `engine_newPayload` window is active (capped at 200 ms
                // and polling cancellation at ~1 ms intervals so shutdown/pivot cancels stay prompt).
                ethrex_common::utils::new_payload_priority_fence()
                    .wait_until_idle_or_cancel(&worker_cancel);
                if worker_cancel.load(Ordering::Acquire) {
                    worker_outcome.store(AUTO_SFLT_OUTCOME_CANCELLED, Ordering::Release);
                    return;
                }
                let t0 = std::time::Instant::now();
                let misses = target_store.database().empty_sload_total_misses();
                let hot_contracts = target_store
                    .database()
                    .empty_sload_hot_contracts(1024)
                    .len();
                match target_store
                    .database()
                    .build_storage_filter_l3_hot_from_snapshot(
                        cfg.budget_bytes,
                        DEFAULT_AUTO_SFLT_FP_BITS,
                        cfg.max_workers,
                        &worker_cancel,
                    ) {
                    Ok(st_stats) => {
                        let build_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        info!(
                            build_ms = format_args!("{:.2}", build_ms),
                            empty_sload_misses = misses,
                            hot_contracts,
                            max_workers = cfg.max_workers,
                            memory_bytes = st_stats.memory_bytes,
                            covered_contracts = st_stats.covered_contracts,
                            covered_slots = st_stats.covered_slots,
                            is_ribbon = st_stats.is_ribbon,
                            fp_bits = st_stats.fingerprint_bits,
                            "Built and attached background ethrexdb L3-hot .sflt Ribbon filter (in-memory; sidecar persists on graceful shutdown)"
                        );
                        worker_outcome.store(AUTO_SFLT_OUTCOME_DONE, Ordering::Release);
                    }
                    Err(ethrexdb::DbError::StorageFilterCancelled)
                    | Err(ethrexdb::DbError::Shutdown) => {
                        info!(
                            elapsed_ms = format_args!("{:.2}", t0.elapsed().as_secs_f64() * 1000.0),
                            "Cancelled background ethrexdb L3-hot .sflt build cleanly"
                        );
                        worker_outcome.store(AUTO_SFLT_OUTCOME_CANCELLED, Ordering::Release);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let is_overflow = is_snapshot_delta_overflow_error(&msg);
                        warn!(
                            error = %msg,
                            is_overflow,
                            "Background ethrexdb L3-hot .sflt build failed; continuing with authoritative reads"
                        );
                        worker_outcome.store(
                            if is_overflow {
                                AUTO_SFLT_OUTCOME_OVERFLOW
                            } else {
                                AUTO_SFLT_OUTCOME_ERR
                            },
                            Ordering::Release,
                        );
                    }
                }
            });

        match spawn_res {
            Ok(handle) => {
                // `_spawn_guard` (`join_lock`) is held, so `join_after_shutdown` / `pause_and_join`
                // cannot race past us; store the handle under leaf `state` lock.
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.job = Some(ActiveAutoSfltJob {
                    generation: commit_gen,
                    cancel,
                    outcome,
                    handle,
                });
            }
            Err(e) => {
                self.active_cancel.store(None);
                warn!(
                    error = %e,
                    "Failed to spawn background ethrexdb .sflt builder thread; continuing with authoritative reads"
                );
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.generation == commit_gen {
                    st.failures = st.failures.saturating_add(1);
                    if st.failures < MAX_AUTO_SFLT_ATTEMPTS && !st.shutting_down {
                        st.live_commits = 0;
                        st.next_trigger_blocks = st.config.trigger_blocks;
                        st.triggered = false;
                    } else {
                        self.fast_done_gen.store(commit_gen, Ordering::Release);
                    }
                }
            }
        }
    }
}

fn save_sflt_best_effort(db: &Database, default_sflt: &Path) {
    match db.save_storage_filter(default_sflt) {
        Ok(true) => {
            info!(
                path = %default_sflt.display(),
                "Persisted ethrexdb .sflt storage filter sidecar"
            );
        }
        Ok(false) => {}
        Err(e) => {
            warn!(
                path = %default_sflt.display(),
                error = %e,
                "Failed to persist ethrexdb .sflt sidecar; in-memory filter remains active"
            );
        }
    }
}

/// Collapse ordered Ethereum `AccountUpdate`s into canonical `ethrexdb` flat-update vectors,
/// faithfully preserving producer-order `removed`, `removed_storage`, post-wipe storage writes,
/// and zero-value slot deletions. Shared by both canonical commits (`commit_flat_v2_block`) and
/// non-publishing isolated previews (`preview_flat_v2_state_root`).
#[allow(clippy::type_complexity)]
fn collapse_account_updates_to_flat(
    updates: &[ethrex_common::types::AccountUpdate],
) -> (
    Vec<(AccountHash, Option<AccountState>)>,
    Vec<(AccountHash, Vec<(SlotHash, Option<DbU256>)>)>,
    Vec<AccountHash>,
) {
    #[derive(Default)]
    struct WorkingDelta {
        removed: bool,
        was_removed_earlier: bool,
        wiped: bool,
        info: Option<AccountState>,
        slots: FxHashMap<SlotHash, Option<DbU256>>,
    }

    let mut per_acct: FxHashMap<AccountHash, WorkingDelta> =
        FxHashMap::with_capacity_and_hasher(updates.len(), Default::default());
    let mut order: Vec<AccountHash> = Vec::with_capacity(updates.len());

    for upd in updates {
        let acct_hash = hash_address(&upd.address.0);
        let delta = per_acct.entry(acct_hash).or_insert_with(|| {
            order.push(acct_hash);
            WorkingDelta::default()
        });

        if upd.removed {
            delta.removed = true;
            delta.was_removed_earlier = true;
            delta.wiped = true;
            delta.info = None;
            delta.slots.clear();
            continue;
        }

        if delta.removed {
            // Recreated later in the same block after removal!
            delta.removed = false;
        }

        if upd.removed_storage {
            delta.wiped = true;
            delta.slots.clear();
        }

        if let Some(ref info) = upd.info {
            delta.info = Some(convert_info_to_db(info));
        } else if delta.was_removed_earlier && delta.info.is_none() {
            // After an earlier removal in the same batch, any subsequent non-removed update
            // recreates the account starting from an empty AccountState (matching store.rs).
            delta.info = Some(AccountState::default());
        }

        for (raw_slot, val) in &upd.added_storage {
            let slot_hash = hash_slot(&raw_slot.0);
            let opt = if val.is_zero() {
                None
            } else {
                Some(convert_u256_to_db(*val))
            };
            delta.slots.insert(slot_hash, opt);
        }
    }

    let mut accounts: Vec<(AccountHash, Option<AccountState>)> = Vec::with_capacity(order.len());
    let mut storage = Vec::new();
    let mut wiped_storages: Vec<AccountHash> = Vec::new();

    for acct_hash in order {
        let Some(delta) = per_acct.remove(&acct_hash) else {
            continue;
        };
        if delta.removed {
            accounts.push((acct_hash, None));
            wiped_storages.push(acct_hash);
            continue;
        }
        if delta.wiped {
            wiped_storages.push(acct_hash);
        }
        if let Some(st) = delta.info {
            accounts.push((acct_hash, Some(st)));
        }
        if !delta.slots.is_empty() {
            storage.push((acct_hash, delta.slots.into_iter().collect()));
        }
    }

    (accounts, storage, wiped_storages)
}

#[inline]
fn convert_account_state(a: AccountState) -> ethrex_common::types::AccountState {
    ethrex_common::types::AccountState {
        nonce: a.nonce,
        balance: ethrex_common::U256::from_big_endian(&a.balance.0),
        storage_root: ethrex_common::H256::from(a.storage_root.0),
        code_hash: ethrex_common::H256::from(a.code_hash.0),
    }
}

#[inline]
fn convert_u256_to_db(v: ethrex_common::U256) -> DbU256 {
    DbU256(v.to_big_endian())
}

#[inline]
fn convert_info_to_db(info: &ethrex_common::types::AccountInfo) -> AccountState {
    AccountState {
        nonce: info.nonce,
        balance: convert_u256_to_db(info.balance),
        storage_root: EMPTY_TRIE_HASH,
        code_hash: H256(info.code_hash.0),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EthrexDbIoMode {
    /// Default Linux mode: prefer buffered `io_uring`, automatically falling back to
    /// `PosixFileStore` if `io_uring_setup` is rejected by the container/kernel (`EPERM`/`ENOSYS`,
    /// e.g. default Docker seccomp profile).
    AutoUringBuffered,
    /// Explicitly configured `ETHREXDB_IO_BACKEND=uring-buffered` (fail-closed if unavailable).
    UringBufferedExplicit,
    /// Explicitly configured `ETHREXDB_IO_BACKEND=uring-direct` or `ETHREXDB_DIRECT_IO=1`.
    UringDirect,
    /// Explicitly configured `ETHREXDB_IO_BACKEND=posix` or active seccomp fallback.
    Posix,
}

fn read_env_utf8_strict(var: &str) -> Result<Option<String>, StoreError> {
    match std::env::var_os(var) {
        None => Ok(None),
        Some(os) => os
            .into_string()
            .map(Some)
            .map_err(|_| StoreError::Custom(format!("non-UTF-8 value for {var}"))),
    }
}

impl EthrexDbIoMode {
    fn from_env_and_config_values(
        io_backend: Option<&str>,
        direct_io: Option<&str>,
        config_io_backend: Option<crate::store::EthrexDbIoBackend>,
        config_direct_io: Option<bool>,
    ) -> Result<Self, StoreError> {
        // Validate `ETHREXDB_DIRECT_IO` unconditionally so malformed values are never silently
        // masked when `ETHREXDB_IO_BACKEND` is also set.
        let parsed_direct_io = match direct_io.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw)
                if raw == "1"
                    || raw.eq_ignore_ascii_case("true")
                    || raw.eq_ignore_ascii_case("on") =>
            {
                Some(true)
            }
            Some(raw)
                if raw == "0"
                    || raw.eq_ignore_ascii_case("false")
                    || raw.eq_ignore_ascii_case("off") =>
            {
                Some(false)
            }
            Some(raw) => {
                return Err(StoreError::Custom(format!(
                    "invalid ETHREXDB_DIRECT_IO value '{raw}'; expected 0/1/true/false/on/off"
                )));
            }
        };

        let mode = if let Some(raw) = io_backend.map(str::trim).filter(|s| !s.is_empty()) {
            if raw.eq_ignore_ascii_case("posix") {
                Self::Posix
            } else if raw.eq_ignore_ascii_case("uring-direct")
                || raw.eq_ignore_ascii_case("direct")
                || raw.eq_ignore_ascii_case("uring")
            {
                Self::UringDirect
            } else if raw.eq_ignore_ascii_case("uring-buffered")
                || raw.eq_ignore_ascii_case("buffered")
            {
                Self::UringBufferedExplicit
            } else {
                return Err(StoreError::Custom(format!(
                    "invalid ETHREXDB_IO_BACKEND value '{raw}'; expected 'posix', 'uring-buffered', or 'uring-direct'"
                )));
            }
        } else if parsed_direct_io == Some(true) {
            Self::UringDirect
        } else if parsed_direct_io == Some(false) {
            match config_io_backend {
                Some(crate::store::EthrexDbIoBackend::Posix) => Self::Posix,
                Some(crate::store::EthrexDbIoBackend::UringBuffered) => Self::UringBufferedExplicit,
                _ => Self::AutoUringBuffered,
            }
        } else if let Some(cfg_backend) = config_io_backend {
            match cfg_backend {
                crate::store::EthrexDbIoBackend::Posix => Self::Posix,
                crate::store::EthrexDbIoBackend::UringBuffered => Self::UringBufferedExplicit,
                crate::store::EthrexDbIoBackend::UringDirect => Self::UringDirect,
            }
        } else if config_direct_io == Some(true) {
            Self::UringDirect
        } else {
            Self::AutoUringBuffered
        };

        #[cfg(not(target_os = "linux"))]
        if matches!(mode, Self::UringBufferedExplicit | Self::UringDirect) {
            return Err(StoreError::Custom(format!(
                "ETHREXDB_IO_BACKEND={} is only supported on Linux",
                mode.as_str()
            )));
        }

        Ok(mode)
    }

    #[cfg(test)]
    fn from_env_values(
        io_backend: Option<&str>,
        direct_io: Option<&str>,
    ) -> Result<Self, StoreError> {
        Self::from_env_and_config_values(io_backend, direct_io, None, None)
    }

    fn from_env_and_config(cfg: &crate::store::EthrexDbConfig) -> Result<Self, StoreError> {
        let io_backend = read_env_utf8_strict("ETHREXDB_IO_BACKEND")?;
        let direct_io = read_env_utf8_strict("ETHREXDB_DIRECT_IO")?;
        Self::from_env_and_config_values(
            io_backend.as_deref(),
            direct_io.as_deref(),
            cfg.io_backend,
            cfg.direct_io,
        )
    }

    #[cfg(any(target_os = "linux", test))]
    fn allows_posix_fallback(self) -> bool {
        matches!(self, Self::AutoUringBuffered)
    }

    fn staging_mode(self) -> Self {
        match self {
            Self::Posix => Self::Posix,
            // Explicit `uring-direct` uses buffered staging for bulk-load speed while preserving
            // fail-closed explicit io_uring semantics (NEVER silently falling back to Posix).
            Self::UringBufferedExplicit | Self::UringDirect => Self::UringBufferedExplicit,
            Self::AutoUringBuffered => Self::AutoUringBuffered,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::AutoUringBuffered | Self::UringBufferedExplicit => "uring-buffered",
            Self::UringDirect => "uring-direct",
            Self::Posix => "posix",
        }
    }
}

fn resolve_uring_params(config_workers: Option<usize>) -> (usize, usize) {
    #[cfg(target_os = "linux")]
    let queue_depth = RECOMMENDED_ETHREX_BATCH_QUEUE_DEPTH;
    #[cfg(not(target_os = "linux"))]
    let queue_depth = 256;
    #[cfg(target_os = "linux")]
    let default_workers = RECOMMENDED_ETHREX_WORKERS;
    #[cfg(not(target_os = "linux"))]
    let default_workers = 4;
    let workers = env_usize("ETHREXDB_WORKERS")
        .or(config_workers)
        .unwrap_or(default_workers);
    (queue_depth, workers)
}

pub(crate) fn validate_ethrexdb_io_config(
    cfg: &crate::store::EthrexDbConfig,
) -> Result<(), StoreError> {
    let _ = EthrexDbIoMode::from_env_and_config(cfg)?;
    Ok(())
}

fn crc32c_castagnoli(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

fn probe_dir_writable(dir: &Path, label: &str) -> Result<(), StoreError> {
    // Production auxiliary cleanup and constructor external-slab ancestor durability open `dir`
    // and every physical ancestor with `O_RDONLY | O_DIRECTORY`; verify full ancestor readability
    // BEFORE creating any probe file so preflight cannot pass on a search-only (`0o300`/`0o111`)
    // parent/ancestor and strand a probe or fail after `--removedb`!
    crate::store::validate_canonical_ancestors_readable_for_dir(dir).map_err(|pe| {
        StoreError::Custom(format!(
            "{label} parent directory {} failed ancestor readability check: {pe}",
            dir.display()
        ))
    })?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe_path = dir.join(format!(
        ".ethrexdb_slab_probe.{}.{nanos}",
        std::process::id()
    ));
    let mut probe_guard = StagingFileGuard::new_disarmed(probe_path.clone());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC).bits() as i32,
        );
    }
    let file = opts.open(&probe_path).map_err(|pe| {
        StoreError::Custom(format!(
            "{label} parent directory {} is not writable: {pe}",
            dir.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = file.metadata()
            && meta.file_type().is_file()
            && meta.nlink() == 1
        {
            probe_guard.arm_with_id((meta.dev(), meta.ino()));
        }
    }
    #[cfg(not(unix))]
    probe_guard.arm();
    drop(file);
    Ok(())
}

/// Returns normalized external CodeSlab paths (from BOTH `ETHREXDB_CODE_SLAB_PATH` AND any
/// previously persisted external binding in RocksDB `MISC_VALUES`) plus their `.cidx` and
/// `.cidx.tmp` sibling index paths, so CLI preflight can reject collisions with
fn is_directory_form_path_str(raw: &str) -> bool {
    raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.ends_with('/')
        || raw.ends_with(std::path::MAIN_SEPARATOR)
        || raw.ends_with("/.")
        || raw.ends_with("/..")
        || (std::path::MAIN_SEPARATOR != '/'
            && (raw.ends_with(&format!("{}.", std::path::MAIN_SEPARATOR))
                || raw.ends_with(&format!("{}..", std::path::MAIN_SEPARATOR))))
        || Path::new(raw).file_name().is_none()
}

fn normalize_path_preserving_leaf_for_slab(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut out = canon_parent;
            for comp in tail.into_iter().rev() {
                out.push(comp);
            }
            return out;
        }
        cur = parent;
    }
    abs
}

fn slab_paths_match(a: &Path, b: &Path) -> bool {
    a == b
        || normalize_path_preserving_leaf_for_slab(a) == normalize_path_preserving_leaf_for_slab(b)
}

/// Validates that a configured or persisted external CodeSlab pathname:
/// 1. Is a genuine file-form pathname (rejecting trailing `/`, `/.`, `/..`, `.`, `..`, or empty).
/// 2. Does not traverse ANY intermediate directory/symlink component inside `datadir` (such as
///    `<datadir>/snap1_trie_scratch/secrets/code.slab` where `secrets -> /external`), walking
///    every lexical prefix and symlink hop up to 40 hops and propagating traversal errors.
/// 3. If the final component lies inside `datadir`, only permits direct `<datadir>/ethrexdb.code`
///    or `<datadir>/code.slab` (never arbitrary files or subdirectories inside `datadir`).
fn ensure_code_slab_path_outside_datadir_conflicts(
    datadir: &Path,
    raw: &str,
    normalized: &Path,
) -> Result<(), StoreError> {
    if is_directory_form_path_str(raw) {
        return Err(StoreError::Custom(format!(
            "ETHREXDB_CODE_SLAB_PATH '{raw}' must specify a file path, not a directory"
        )));
    }
    if let Some(fname) = normalized.file_name().and_then(|n| n.to_str()) {
        let lower = fname.to_ascii_lowercase();
        if lower.ends_with(".cidx") || lower.ends_with(".cidx.tmp") {
            return Err(StoreError::Custom(format!(
                "ETHREXDB_CODE_SLAB_PATH '{raw}' uses reserved CodeSlab index suffix (.cidx / .cidx.tmp)"
            )));
        }
        let is_pure_rust_history_filename = matches!(
            fname,
            "format.id" | "manifest.bin" | "manifest.bin.tmp" | "durable.bin" | "durable.bin.tmp"
        ) || (fname.starts_with("seg-")
            && fname.ends_with(".dat"))
            || (fname.starts_with("wal-") && fname.ends_with(".log"));
        if matches!(
            fname,
            ETHREXDB_STATE_FILENAME
                | ETHREXDB_PREV_STATE_FILENAME
                | ETHREXDB_PIVOT_MANIFEST_FILENAME
                | "ethrexdb.dat.lidx"
                | "ethrexdb.dat.sflt"
                | "ethrexdb.dat.sflt.tmp"
                | "LOCK"
        ) || crate::is_ethrexdb_staging_or_sidecar_filename(fname)
            || crate::is_ethrexdb_pivot_temp_filename(fname)
            || is_pure_rust_history_filename
        {
            return Err(StoreError::Custom(format!(
                "ETHREXDB_CODE_SLAB_PATH '{raw}' uses reserved EthrexDB state/history/backup/lock filename '{fname}'"
            )));
        }
    }
    if normalized.parent().and_then(|p| p.file_name())
        == Some(std::ffi::OsStr::new(
            crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR,
        ))
    {
        return Err(StoreError::Custom(format!(
            "ETHREXDB_CODE_SLAB_PATH '{raw}' cannot reside inside a reserved '{}' directory",
            crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR
        )));
    }
    let norm_datadir = std::fs::canonicalize(datadir).unwrap_or_else(|_| datadir.to_path_buf());
    let mut prefix = PathBuf::new();
    let mut remaining_comps: Vec<std::ffi::OsString> = normalized
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let mut hops = 0usize;
    let mut idx = 0usize;
    while idx < remaining_comps.len() {
        let comp = &remaining_comps[idx];
        let is_final = idx + 1 == remaining_comps.len();
        if comp == std::ffi::OsStr::new("..") {
            if is_final {
                return Err(StoreError::Custom(format!(
                    "ETHREXDB_CODE_SLAB_PATH {} must specify a file path, not a directory",
                    normalized.display()
                )));
            }
            match std::fs::symlink_metadata(&prefix) {
                Ok(meta) if meta.is_dir() => {
                    prefix.pop();
                    idx += 1;
                    continue;
                }
                Ok(_) => {
                    return Err(StoreError::Custom(format!(
                        "ETHREXDB_CODE_SLAB_PATH {} traverses '..' through non-directory {}",
                        normalized.display(),
                        prefix.display()
                    )));
                }
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "ETHREXDB_CODE_SLAB_PATH {} contains unresolved parent traversal ('..') through missing/inaccessible directory {}: {e}",
                        normalized.display(),
                        prefix.display()
                    )));
                }
            }
        }
        prefix.push(comp);
        let check_prefix = normalize_path_preserving_leaf_for_slab(&prefix);
        if let Ok(rel) = check_prefix.strip_prefix(&norm_datadir) {
            if let Some(first) = rel.components().next().and_then(|c| c.as_os_str().to_str()) {
                let is_direct_managed = is_final
                    && rel.components().count() == 1
                    && (first == ETHREXDB_CODE_FILENAME || first == "code.slab");
                if !is_direct_managed {
                    return Err(StoreError::Custom(format!(
                        "ETHREXDB_CODE_SLAB_PATH {} inside or traversing datadir {} (component '{first}') collides with managed storage/identity paths; use a path outside datadir or unset ETHREXDB_CODE_SLAB_PATH",
                        normalized.display(),
                        datadir.display()
                    )));
                }
            } else if is_final {
                return Err(StoreError::Custom(format!(
                    "ETHREXDB_CODE_SLAB_PATH {} cannot point directly to datadir {}",
                    normalized.display(),
                    datadir.display()
                )));
            }
        }
        match std::fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if is_final {
                    return Err(StoreError::Custom(format!(
                        "ETHREXDB_CODE_SLAB_PATH {} cannot be a symlink",
                        normalized.display()
                    )));
                }
                hops += 1;
                if hops > 40 {
                    return Err(StoreError::Custom(format!(
                        "ETHREXDB_CODE_SLAB_PATH {} contains a symlink loop",
                        normalized.display()
                    )));
                }
                let link_target = std::fs::read_link(&prefix).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to read intermediate symlink {} for ETHREXDB_CODE_SLAB_PATH {}: {e}",
                        prefix.display(),
                        normalized.display()
                    ))
                })?;
                let resolved_hop = if link_target.is_absolute() {
                    link_target
                } else {
                    prefix
                        .parent()
                        .map(|p| p.join(&link_target))
                        .unwrap_or(link_target)
                };
                let mut rebuilt: Vec<std::ffi::OsString> = resolved_hop
                    .components()
                    .map(|c| c.as_os_str().to_os_string())
                    .collect();
                rebuilt.extend_from_slice(&remaining_comps[idx + 1..]);
                remaining_comps = rebuilt;
                prefix = PathBuf::new();
                idx = 0;
                continue;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to inspect path component {} for ETHREXDB_CODE_SLAB_PATH {}: {e}",
                    prefix.display(),
                    normalized.display()
                )));
            }
        }
        idx += 1;
    }
    Ok(())
}

const CODE_SLAB_PATH_META_KEY: &[u8] = b"ethrexdb_code_slab_path_v1";
const CODE_SLAB_FLOOR_META_KEY: &[u8] = b"ethrexdb_code_slab_floor_v1";
const MANAGED_CODE_SLAB_SENTINEL: &str = "@datadir/code.slab";
const CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL: &str = "@checkpoint/code.slab";

/// Advances the rolling cryptographic digest binding `CODE_SLAB_FLOOR_META_KEY` to the exact
/// sequence of `(offset, code_hash, len)` records in `ethrexdb.code`.
#[inline]
fn code_slab_digest_step(prev: [u8; 32], offset: u64, code_hash: [u8; 32], len: u32) -> [u8; 32] {
    let mut buf = [0u8; 76];
    buf[0..32].copy_from_slice(&prev);
    buf[32..40].copy_from_slice(&offset.to_le_bytes());
    buf[40..72].copy_from_slice(&code_hash);
    buf[72..76].copy_from_slice(&len.to_le_bytes());
    ethrex_common::utils::keccak(buf).0
}

fn encode_code_slab_floor(data_bytes: u64, num_codes: u64, prefix_digest: [u8; 32]) -> [u8; 48] {
    let mut out = [0u8; 48];
    out[0..8].copy_from_slice(&data_bytes.to_le_bytes());
    out[8..16].copy_from_slice(&num_codes.to_le_bytes());
    out[16..48].copy_from_slice(&prefix_digest);
    out
}

fn decode_code_slab_floor(raw: &[u8]) -> Result<(u64, u64, Option<[u8; 32]>), StoreError> {
    if raw.len() != 16 && raw.len() != 48 {
        return Err(StoreError::Custom(format!(
            "corrupt CodeSlab durability floor metadata: expected 16 or 48 bytes, got {}",
            raw.len()
        )));
    }
    let data_bytes = u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]);
    let num_codes = u64::from_le_bytes([
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
    ]);
    let digest = if raw.len() == 48 {
        let mut d = [0u8; 32];
        d.copy_from_slice(&raw[16..48]);
        Some(d)
    } else {
        None
    };
    Ok((data_bytes, num_codes, digest))
}

/// Incrementally advances `digest` over newly appended CodeSlab records in `from_offset..target_bytes`
/// using positional reads on `pinned_fd` (zero seek-cursor mutation, reading only 40-byte headers).
fn advance_code_slab_digest_from_fd(
    pinned_fd: &std::fs::File,
    code_path: &Path,
    from_offset: u64,
    mut digest: [u8; 32],
    target_bytes: u64,
) -> Result<[u8; 32], StoreError> {
    const CODE_HEADER_LEN: u64 = 64;
    const CODE_REC_HEADER_LEN: u64 = 40;
    const MAX_CODE_LEN: u64 = 16 * 1024 * 1024;
    let mut offset = from_offset.max(CODE_HEADER_LEN);
    if target_bytes < offset {
        return Err(StoreError::Custom(format!(
            "CodeSlab {} extent regressed ({target_bytes} < hashed offset {offset})",
            code_path.display()
        )));
    }
    while offset < target_bytes {
        let remaining = target_bytes - offset;
        if remaining < CODE_REC_HEADER_LEN {
            return Err(StoreError::Custom(format!(
                "CodeSlab {} truncated record header at offset {offset} while advancing floor digest",
                code_path.display()
            )));
        }
        let mut rec_hdr = [0u8; 40];
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            pinned_fd.read_exact_at(&mut rec_hdr, offset).map_err(|e| {
                StoreError::Custom(format!(
                    "failed positional read on CodeSlab {} at offset {offset}: {e}",
                    code_path.display()
                ))
            })?;
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut cloned = pinned_fd.try_clone().map_err(|e| {
                StoreError::Custom(format!(
                    "failed cloning CodeSlab {} descriptor: {e}",
                    code_path.display()
                ))
            })?;
            cloned.seek(SeekFrom::Start(offset)).map_err(|e| {
                StoreError::Custom(format!(
                    "failed seeking CodeSlab {} to {offset}: {e}",
                    code_path.display()
                ))
            })?;
            cloned.read_exact(&mut rec_hdr).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading CodeSlab {} record header at {offset}: {e}",
                    code_path.display()
                ))
            })?;
        }
        let mut hash_bytes = [0u8; 32];
        hash_bytes.copy_from_slice(&rec_hdr[0..32]);
        let len = u32::from_le_bytes([rec_hdr[32], rec_hdr[33], rec_hdr[34], rec_hdr[35]]);
        let rec_total = CODE_REC_HEADER_LEN + len as u64;
        if len == 0 || (len as u64) > MAX_CODE_LEN || rec_total > remaining {
            return Err(StoreError::Custom(format!(
                "CodeSlab {} invalid record length (len={len}) at offset {offset} while advancing floor digest",
                code_path.display()
            )));
        }
        digest = code_slab_digest_step(digest, offset, hash_bytes, len);
        offset += rec_total;
    }
    Ok(digest)
}

/// Reads a single metadata value strictly read-only from whichever chain-history backend
/// (`RocksDbChainHistory` or pure-Rust `EthrexDbChainHistory`) exists inside `datadir`.
fn read_history_metadata_value_readonly(
    datadir: &Path,
    table: &'static str,
    key: &[u8],
) -> Result<Option<Vec<u8>>, StoreError> {
    if datadir.join("CURRENT").try_exists().map_err(|e| {
        StoreError::Custom(format!(
            "failed to stat {}/CURRENT during read-only metadata lookup: {e}",
            datadir.display()
        ))
    })? {
        return RocksDbChainHistory::read_metadata_value_readonly(datadir, table, key);
    }
    if datadir
        .join(crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR)
        .try_exists()
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed to stat {}/{} during read-only metadata lookup: {e}",
                datadir.display(),
                crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR
            ))
        })?
    {
        return crate::backend::pure_rust_history::EthrexDbChainHistory::read_metadata_value_readonly(
            datadir, table, key,
        );
    }
    Ok(None)
}

/// Returns configured and persisted external CodeSlab paths plus their `.cidx` and `.cidx.tmp`
/// sibling index paths so CLI preflight can reject collisions with `--authrpc.jwtsecret`,
/// `node.key`, or `--ipcpath` before any destructive transition. When `skip_persisted` is `true`,
/// superseded persisted-history metadata reads are skipped (while all explicitly configured
/// `ETHREXDB_CODE_SLAB_PATH` / `[storage.ethrexdb]` paths are still validated).
pub(crate) fn configured_external_code_slab_paths_with_config_opts(
    datadir: &Path,
    cfg: &crate::store::EthrexDbConfig,
    skip_persisted: bool,
) -> Result<Vec<PathBuf>, StoreError> {
    if skip_persisted {
        return configured_external_code_slab_paths_for_opts::<RocksDbChainHistory>(
            datadir,
            cfg.code_slab_path.as_deref(),
            true,
        );
    }
    let has_current = datadir.join("CURRENT").try_exists().map_err(|e| {
        StoreError::Custom(format!(
            "failed to stat {}/CURRENT while discovering external CodeSlab paths: {e}",
            datadir.display()
        ))
    })?;
    let has_pure_rust = datadir
        .join(crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR)
        .try_exists()
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed to stat {}/{} while discovering external CodeSlab paths: {e}",
                datadir.display(),
                crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR
            ))
        })?;
    if has_pure_rust && !has_current {
        return configured_external_code_slab_paths_for_opts::<
            crate::backend::pure_rust_history::EthrexDbChainHistory,
        >(datadir, cfg.code_slab_path.as_deref(), false);
    }
    configured_external_code_slab_paths_for_opts::<RocksDbChainHistory>(
        datadir,
        cfg.code_slab_path.as_deref(),
        false,
    )
}

fn configured_external_code_slab_paths_for_opts<H: ChainHistoryStore>(
    datadir: &Path,
    config_code_slab_path: Option<&Path>,
    skip_persisted: bool,
) -> Result<Vec<PathBuf>, StoreError> {
    let mut slab_bases: Vec<PathBuf> = Vec::new();
    let normalize = |raw: &str| -> Result<PathBuf, StoreError> {
        let slab_path = PathBuf::from(raw);
        if slab_path.is_absolute() {
            Ok(slab_path)
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&slab_path))
                .map_err(|err| {
                    StoreError::Custom(format!(
                        "failed to resolve relative CodeSlab path {}: {err}",
                        slab_path.display()
                    ))
                })
        }
    };

    // Check persisted metadata FIRST so self-contained checkpoints (`@checkpoint/code.slab`)
    // ignore process-level `ETHREXDB_CODE_SLAB_PATH` / `config_code_slab_path` identically to
    // `EthrexDbHybridBackend::new` and `validate_ethrexdb_code_slab_config_readonly`.
    let persisted_raw = if skip_persisted {
        None
    } else {
        H::read_metadata_value_readonly(datadir, MISC_VALUES, CODE_SLAB_PATH_META_KEY)?
    };
    let persisted_str = persisted_raw
        .map(|raw| {
            String::from_utf8(raw).map_err(|err| {
                StoreError::Custom(format!("invalid UTF-8 in persisted CodeSlab path: {err}"))
            })
        })
        .transpose()?;
    let is_checkpoint_managed =
        persisted_str.as_deref() == Some(CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL);

    if !is_checkpoint_managed {
        let effective_slab_raw = match read_env_utf8_strict("ETHREXDB_CODE_SLAB_PATH")? {
            Some(raw) if !raw.trim().is_empty() => Some(raw),
            _ => match config_code_slab_path {
                Some(path) if !path.as_os_str().is_empty() => {
                    let s = path.to_str().ok_or_else(|| {
                        StoreError::Custom(format!(
                            "non-UTF-8 storage.ethrexdb.code_slab_path {}",
                            path.display()
                        ))
                    })?;
                    if s.trim().is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    }
                }
                _ => None,
            },
        };
        if let Some(slab_raw) = effective_slab_raw {
            let normalized = normalize(&slab_raw)?;
            ensure_code_slab_path_outside_datadir_conflicts(datadir, &slab_raw, &normalized)?;
            slab_bases.push(normalized);
        }
    }

    if let Some(s) = persisted_str
        && s != MANAGED_CODE_SLAB_SENTINEL
        && s != CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL
    {
        if s.trim().is_empty() {
            return Err(StoreError::Custom(
                "persisted CodeSlab path metadata is empty or whitespace-only".to_string(),
            ));
        }
        let normalized = normalize(&s)?;
        ensure_code_slab_path_outside_datadir_conflicts(datadir, &s, &normalized)?;
        slab_bases.push(normalized);
    }

    let mut out = Vec::with_capacity(slab_bases.len() * 3);
    for normalized in slab_bases {
        let cidx_path = ethrexdb::CodeSlab::index_path_for(&normalized);
        let mut cidx_tmp_os = cidx_path.as_os_str().to_os_string();
        cidx_tmp_os.push(".tmp");
        let cidx_tmp_path = PathBuf::from(cidx_tmp_os);
        out.push(normalized);
        out.push(cidx_path);
        out.push(cidx_tmp_path);
    }
    Ok(out)
}

fn parse_code_slab_env(raw: Option<&str>) -> Result<Option<bool>, StoreError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(v)
            if v.eq_ignore_ascii_case("0")
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("off") =>
        {
            Ok(Some(false))
        }
        Some(v)
            if v.eq_ignore_ascii_case("1")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("on") =>
        {
            Ok(Some(true))
        }
        Some(other) => Err(StoreError::Custom(format!(
            "invalid ETHREXDB_CODE_SLAB value '{other}'; expected 0/1/false/true/off/on"
        ))),
    }
}

fn validate_code_slab_header_readonly(slab_path: &Path, len: u64) -> Result<(), StoreError> {
    use std::io::Read as _;
    if len == 0 {
        return Ok(());
    }
    let (mut slab_file, _) = open_regular_nofollow_lock_safe(slab_path, false, false, "CodeSlab")?;
    let mut hdr = [0u8; 64];
    slab_file.read_exact(&mut hdr).map_err(|e| {
        StoreError::Custom(format!(
            "CodeSlab {} is shorter than 64-byte CodeSlab header: {e}",
            slab_path.display()
        ))
    })?;
    if &hdr[0..8] != b"EDBCODE1" {
        return Err(StoreError::Custom(format!(
            "CodeSlab {} has invalid CodeSlab header magic",
            slab_path.display()
        )));
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if ver != 1 {
        return Err(StoreError::Custom(format!(
            "CodeSlab {} has unsupported CodeSlab version {ver}",
            slab_path.display()
        )));
    }
    let stored_crc = u32::from_le_bytes([hdr[60], hdr[61], hdr[62], hdr[63]]);
    let computed_crc = crc32c_castagnoli(&hdr[0..60]);
    if stored_crc != computed_crc {
        return Err(StoreError::Custom(format!(
            "CodeSlab {} has invalid CodeSlab header CRC32C ({stored_crc:#010x} != {computed_crc:#010x})",
            slab_path.display()
        )));
    }
    Ok(())
}

/// Strictly read-only (zero writes, zero locks) validation of EthrexDB CodeSlab env + TOML
/// settings against `datadir` for `ethrex doctor`.
pub(crate) fn validate_ethrexdb_code_slab_config_readonly(
    datadir: &Path,
    cfg: &crate::store::EthrexDbConfig,
    ignore_persisted_metadata: bool,
) -> Result<(), StoreError> {
    // 1) Verify no EthrexDB target or pivot-recovery path inside `datadir` is blocked by a
    //    directory or non-regular file.
    if datadir.is_dir() {
        for filename in [
            ETHREXDB_STATE_FILENAME,
            "ethrexdb.dat.lidx",
            "ethrexdb.dat.sflt",
            "ethrexdb.dat.hotpages",
            ETHREXDB_CODE_FILENAME,
            "ethrexdb.code.cidx",
            "ethrexdb.code.cidx.tmp",
            ETHREXDB_PIVOT_MANIFEST_FILENAME,
            ETHREXDB_PREV_STATE_FILENAME,
        ] {
            let target = datadir.join(filename);
            match std::fs::symlink_metadata(&target) {
                Ok(meta) if !meta.file_type().is_file() => {
                    return Err(StoreError::Custom(format!(
                        "EthrexDB target path {} exists and is not a regular file",
                        target.display()
                    )));
                }
                Ok(meta) => {
                    if matches!(filename, "ethrexdb.code.cidx" | "ethrexdb.code.cidx.tmp") {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            if meta.nlink() != 1 {
                                return Err(StoreError::Custom(format!(
                                    "CodeSlab index path {} is hard-linked (nlink={})",
                                    target.display(),
                                    meta.nlink()
                                )));
                            }
                        }
                        if meta.len() >= 8 {
                            use std::io::Read as _;
                            let (mut f, _) = open_regular_nofollow_lock_safe(
                                &target,
                                false,
                                true,
                                "CodeSlab index path",
                            )?;
                            let mut magic = [0u8; 8];
                            f.read_exact(&mut magic).map_err(|e| {
                                StoreError::Custom(format!(
                                    "failed reading header of CodeSlab index path {}: {e}",
                                    target.display()
                                ))
                            })?;
                            if &magic == b"EDBCODE1" {
                                return Err(StoreError::Custom(format!(
                                    "CodeSlab index path {} contains primary EDBCODE1 slab data",
                                    target.display()
                                )));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed to stat EthrexDB target path {}: {e}",
                        target.display()
                    )));
                }
            }
        }
    }

    let code_slab_env = read_env_utf8_strict("ETHREXDB_CODE_SLAB")?;
    let parsed_code_slab = parse_code_slab_env(code_slab_env.as_deref())?.or(cfg.code_slab);
    let explicit_disable_code_slab = parsed_code_slab == Some(false);

    let normalize = |raw: &str| -> Result<PathBuf, StoreError> {
        let slab_path = PathBuf::from(raw);
        let normalized = if slab_path.is_absolute() {
            slab_path
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&slab_path))
                .map_err(|err| {
                    StoreError::Custom(format!(
                        "failed to resolve relative ETHREXDB_CODE_SLAB_PATH {}: {err}",
                        slab_path.display()
                    ))
                })?
        };
        if normalized.to_str().is_none() {
            return Err(StoreError::Custom(format!(
                "non-UTF-8 ETHREXDB_CODE_SLAB_PATH {}",
                normalized.display()
            )));
        }
        Ok(normalized)
    };

    // 2) Inspect persisted CodeSlab binding in sidecar metadata FIRST (strictly read-only) unless
    //    an authorized pending datadir reset will wipe existing metadata before open, so
    //    self-contained checkpoints (`@checkpoint/code.slab`) ignore process-level
    //    `ETHREXDB_CODE_SLAB_PATH` identically to `EthrexDbHybridBackend::new`.
    let managed_code_path = datadir.join(ETHREXDB_CODE_FILENAME);
    let persisted_code_slab_meta = if !ignore_persisted_metadata && datadir.is_dir() {
        read_history_metadata_value_readonly(datadir, MISC_VALUES, CODE_SLAB_PATH_META_KEY)?
            .map(|raw| -> Result<(PathBuf, bool, bool), StoreError> {
                let s = String::from_utf8(raw).map_err(|err| {
                    StoreError::Custom(format!("invalid UTF-8 in persisted CodeSlab path: {err}"))
                })?;
                if s == CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL {
                    Ok((managed_code_path.clone(), true, false))
                } else if s == MANAGED_CODE_SLAB_SENTINEL {
                    Ok((managed_code_path.clone(), false, false))
                } else if s.trim().is_empty() {
                    Err(StoreError::Custom(
                        "persisted CodeSlab path metadata is empty or whitespace-only".to_string(),
                    ))
                } else {
                    let normalized = normalize(&s)?;
                    ensure_code_slab_path_outside_datadir_conflicts(datadir, &s, &normalized)?;
                    Ok((normalized, false, true))
                }
            })
            .transpose()?
    } else {
        None
    };
    let is_checkpoint_managed_slab = matches!(persisted_code_slab_meta, Some((_, true, _)));

    let effective_slab_raw = if is_checkpoint_managed_slab {
        None
    } else {
        match read_env_utf8_strict("ETHREXDB_CODE_SLAB_PATH")? {
            Some(raw) if !raw.trim().is_empty() => Some(raw),
            _ => match cfg.code_slab_path.as_deref() {
                Some(path) if !path.as_os_str().is_empty() => {
                    let s = path.to_str().ok_or_else(|| {
                        StoreError::Custom(format!(
                            "non-UTF-8 storage.ethrexdb.code_slab_path {}",
                            path.display()
                        ))
                    })?;
                    if s.trim().is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    }
                }
                _ => None,
            },
        }
    };

    let requested_external_slab = match effective_slab_raw {
        Some(raw) => {
            let normalized = normalize(&raw)?;
            ensure_code_slab_path_outside_datadir_conflicts(datadir, &raw, &normalized)?;
            Some(normalized)
        }
        None => None,
    };

    let mut external_bases: Vec<PathBuf> = Vec::new();
    let mut check_managed_slab = requested_external_slab.is_none();
    let mut persisted_bound_managed = false;
    let mut persisted_slab_path_for_floor: Option<PathBuf> = None;
    if let Some(ref req) = requested_external_slab {
        external_bases.push(req.clone());
    }
    if let Some((persisted_path, is_checkpoint_managed, is_external)) = persisted_code_slab_meta {
        if explicit_disable_code_slab {
            return Err(StoreError::Custom(format!(
                "refusing to disable EthrexDB CodeSlab while datadir metadata binds persisted slab {} (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                persisted_path.display()
            )));
        }
        if !is_checkpoint_managed
            && let Some(ref requested) = requested_external_slab
            && !slab_paths_match(requested, &persisted_path)
        {
            return Err(StoreError::Custom(format!(
                "refusing to switch ETHREXDB_CODE_SLAB_PATH from persisted {} to {} (would hide persisted bytecodes)",
                persisted_path.display(),
                requested.display()
            )));
        }
        let pmeta = std::fs::symlink_metadata(&persisted_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                StoreError::Custom(format!(
                    "persisted EthrexDB CodeSlab {} is missing on disk; refusing to start with hidden bytecodes",
                    persisted_path.display()
                ))
            } else {
                StoreError::Custom(format!(
                    "failed to stat persisted EthrexDB CodeSlab {}: {e}",
                    persisted_path.display()
                ))
            }
        })?;
        if pmeta.file_type().is_symlink() || !pmeta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "persisted EthrexDB CodeSlab {} is a symlink or non-regular file; refusing to open",
                persisted_path.display()
            )));
        }
        if pmeta.len() < 64 {
            return Err(StoreError::Custom(format!(
                "persisted EthrexDB CodeSlab {} is truncated ({} bytes < 64-byte header); refusing to reinitialize and hide persisted bytecodes",
                persisted_path.display(),
                pmeta.len()
            )));
        }
        persisted_slab_path_for_floor = Some(persisted_path.clone());
        if is_external {
            if !external_bases
                .iter()
                .any(|existing| slab_paths_match(existing, &persisted_path))
            {
                external_bases.push(persisted_path);
            }
            // Persisted external binding takes precedence over any unrelated managed slab on disk.
            check_managed_slab = false;
        } else {
            check_managed_slab = true;
            persisted_bound_managed = true;
        }
    }

    // 3) Validate every external CodeSlab path (and its `.cidx` / `.cidx.tmp` siblings) strictly
    //    read-only without acquiring locks or creating/modifying any files.
    for slab_path in &external_bases {
        let cidx_path = ethrexdb::CodeSlab::index_path_for(slab_path);
        let mut cidx_tmp_os = cidx_path.as_os_str().to_os_string();
        cidx_tmp_os.push(".tmp");
        let cidx_tmp_path = PathBuf::from(cidx_tmp_os);
        for (idx_target, check_writable) in [(&cidx_path, false), (&cidx_tmp_path, true)] {
            match std::fs::symlink_metadata(idx_target) {
                Ok(meta) if !meta.file_type().is_file() => {
                    return Err(StoreError::Custom(format!(
                        "CodeSlab index path {} exists and is not a regular file",
                        idx_target.display()
                    )));
                }
                Ok(meta) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if meta.nlink() != 1 {
                            return Err(StoreError::Custom(format!(
                                "CodeSlab index path {} is hard-linked (nlink={})",
                                idx_target.display(),
                                meta.nlink()
                            )));
                        }
                    }
                    if !explicit_disable_code_slab {
                        #[cfg(unix)]
                        if check_writable
                            && rustix::fs::access(idx_target, rustix::fs::Access::WRITE_OK).is_err()
                        {
                            return Err(StoreError::Custom(format!(
                                "CodeSlab temporary index path {} is not writable",
                                idx_target.display()
                            )));
                        }
                        #[cfg(not(unix))]
                        let _ = check_writable;
                        if meta.len() >= 8 {
                            use std::io::Read as _;
                            let (mut f, _) = open_regular_nofollow_lock_safe(
                                idx_target,
                                false,
                                true,
                                "CodeSlab index path",
                            )?;
                            let mut magic = [0u8; 8];
                            f.read_exact(&mut magic).map_err(|e| {
                                StoreError::Custom(format!(
                                    "failed reading header of CodeSlab index path {}: {e}",
                                    idx_target.display()
                                ))
                            })?;
                            if &magic == b"EDBCODE1" {
                                return Err(StoreError::Custom(format!(
                                    "CodeSlab index path {} contains primary EDBCODE1 slab data",
                                    idx_target.display()
                                )));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed to stat CodeSlab index path {}: {e}",
                        idx_target.display()
                    )));
                }
            }
        }

        match std::fs::metadata(slab_path) {
            Ok(meta) if !meta.is_file() => {
                return Err(StoreError::Custom(format!(
                    "ETHREXDB_CODE_SLAB_PATH {} exists and is not a regular file",
                    slab_path.display()
                )));
            }
            Ok(meta) => {
                if explicit_disable_code_slab && meta.len() > 0 {
                    return Err(StoreError::Custom(format!(
                        "refusing to disable EthrexDB CodeSlab while non-empty {} exists on disk (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                        slab_path.display()
                    )));
                }
                if !explicit_disable_code_slab {
                    #[cfg(unix)]
                    if rustix::fs::access(
                        slab_path,
                        rustix::fs::Access::READ_OK | rustix::fs::Access::WRITE_OK,
                    )
                    .is_err()
                    {
                        return Err(StoreError::Custom(format!(
                            "ETHREXDB_CODE_SLAB_PATH {} is not readable/writable by the current user",
                            slab_path.display()
                        )));
                    }
                    validate_code_slab_header_readonly(slab_path, meta.len())?;
                    if let Some(parent) = slab_path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        crate::store::validate_canonical_ancestors_readable_for_dir(parent)
                            .map_err(|pe| {
                                StoreError::Custom(format!(
                                    "ETHREXDB_CODE_SLAB_PATH {} parent directory {} failed ancestor readability check: {pe}",
                                    slab_path.display(),
                                    parent.display()
                                ))
                            })?;
                        let info = crate::probe_directory_readonly(parent)?;
                        if !info.writable {
                            return Err(StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} parent directory {} is not writable",
                                slab_path.display(),
                                parent.display()
                            )));
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Startup's `probe_ethrexdb_io_capabilities_with_config` validates a missing
                // external slab's parent directory unconditionally (even if `code_slab = false`).
                if let Some(parent) = slab_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let parent_meta = std::fs::metadata(parent).map_err(|pe| {
                        StoreError::Custom(format!(
                            "ETHREXDB_CODE_SLAB_PATH {} parent directory {} is inaccessible: {pe}",
                            slab_path.display(),
                            parent.display()
                        ))
                    })?;
                    if !parent_meta.is_dir() {
                        return Err(StoreError::Custom(format!(
                            "ETHREXDB_CODE_SLAB_PATH {} parent {} is not a directory",
                            slab_path.display(),
                            parent.display()
                        )));
                    }
                    crate::store::validate_canonical_ancestors_readable_for_dir(parent).map_err(
                        |pe| {
                            StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} parent directory {} failed ancestor readability check: {pe}",
                                slab_path.display(),
                                parent.display()
                            ))
                        },
                    )?;
                    let info = crate::probe_directory_readonly(parent)?;
                    if !info.writable {
                        return Err(StoreError::Custom(format!(
                            "ETHREXDB_CODE_SLAB_PATH {} parent directory {} is not writable",
                            slab_path.display(),
                            parent.display()
                        )));
                    }
                }
            }
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat ETHREXDB_CODE_SLAB_PATH {}: {e}",
                    slab_path.display()
                )));
            }
        }
    }

    // 4) Validate managed `<datadir>/ethrexdb.code`:
    //    - Unless a pre-open wipe will supersede persisted state (`ignore_persisted_metadata`),
    //      refuse disabling CodeSlab when no external slab is configured and a non-empty managed
    //      slab exists on disk (matching `probe_ethrexdb_io_capabilities_with_config_opts`).
    //    - On normal open (not a pre-open wipe), also verify the 64-byte CodeSlab header when
    //      the managed slab is the active slab.
    if !ignore_persisted_metadata
        && requested_external_slab.is_none()
        && explicit_disable_code_slab
        && let Ok(meta) = std::fs::metadata(&managed_code_path)
        && meta.is_file()
        && meta.len() > 0
    {
        return Err(StoreError::Custom(format!(
            "refusing to disable EthrexDB CodeSlab while non-empty {} exists on disk (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
            managed_code_path.display()
        )));
    }
    let managed_slab_active = parsed_code_slab == Some(true) || persisted_bound_managed;
    if check_managed_slab
        && !ignore_persisted_metadata
        && !explicit_disable_code_slab
        && let Ok(meta) = std::fs::metadata(&managed_code_path)
        && meta.is_file()
        && (meta.len() > 0 || managed_slab_active)
    {
        #[cfg(unix)]
        if rustix::fs::access(
            &managed_code_path,
            rustix::fs::Access::READ_OK | rustix::fs::Access::WRITE_OK,
        )
        .is_err()
        {
            return Err(StoreError::Custom(format!(
                "managed CodeSlab {} is not readable/writable by the current user",
                managed_code_path.display()
            )));
        }
        if meta.len() > 0 {
            validate_code_slab_header_readonly(&managed_code_path, meta.len())?;
        }
    }

    // 4) Enforce persisted CodeSlab durability floor (`CODE_SLAB_FLOOR_META_KEY`) strictly
    //    read-only (and verify all records on legacy non-empty slabs without floor metadata) so
    //    `ethrex doctor` rejects truncated, zero-length, or corrupt slabs consistently with
    //    `EthrexDbHybridBackend::new`.
    if !ignore_persisted_metadata && datadir.is_dir() {
        let active_slab = persisted_slab_path_for_floor
            .as_ref()
            .or(requested_external_slab.as_ref())
            .unwrap_or(&managed_code_path);
        if let Some(raw_floor) =
            read_history_metadata_value_readonly(datadir, MISC_VALUES, CODE_SLAB_FLOOR_META_KEY)?
        {
            let (floor_bytes, floor_codes, floor_digest) = decode_code_slab_floor(&raw_floor)?;
            if floor_bytes > 0 || floor_codes > 0 {
                if explicit_disable_code_slab {
                    return Err(StoreError::Custom(format!(
                        "refusing to disable EthrexDB CodeSlab while persisted durable floor requires {floor_bytes} bytes / {floor_codes} codes"
                    )));
                }
                let _ = verify_code_slab_durable_prefix_readonly(
                    active_slab,
                    floor_bytes,
                    floor_codes,
                    floor_digest,
                )?;
            }
        } else if !explicit_disable_code_slab
            && let Ok(meta) = std::fs::symlink_metadata(active_slab)
            && meta.file_type().is_file()
            && meta.len() > 0
        {
            let _ = verify_code_slab_durable_prefix_readonly(active_slab, meta.len(), 0, None)?;
        }
    }

    Ok(())
}

/// Probes effective EthrexDB target paths, CodeSlab configuration, and page-store I/O capabilities
/// (including BOTH explicit `uring-*` modes AND automatic `AutoUringBuffered` mode with
/// `EPERM`/`ENOSYS` fallback) on `datadir` using the EXACT production `queue_depth`, `workers`,
/// and shared `open_page_store_with_params` opener BEFORE any destructive datadir transition or
/// wipe occurs.
///
/// Rejects non-regular-file target paths (e.g. a directory named `ethrexdb.dat`), malformed
/// `ETHREXDB_CODE_SLAB` / `ETHREXDB_CODE_SLAB_PATH` settings, locked/unwritable/malformed external
/// CodeSlabs, blocked `.cidx`/`.cidx.tmp` paths, and non-fallback I/O errors (`ENOMEM`, `EACCES`,
/// `EROFS`, `ENOSPC`, or unavailable explicit `uring-*`) BEFORE any wipe.
pub(crate) fn probe_ethrexdb_io_capabilities_with_config_opts(
    datadir: &Path,
    cfg: &crate::store::EthrexDbConfig,
    skip_persisted: bool,
) -> Result<(), StoreError> {
    use std::io::Read as _;
    let mode = EthrexDbIoMode::from_env_and_config(cfg)?;

    // 1) Verify no EthrexDB target or pivot-recovery path is blocked by a directory or non-regular
    //    file (which would survive file-only wipes and break opening or pivot recovery after wipe).
    for filename in [
        ETHREXDB_STATE_FILENAME,
        "ethrexdb.dat.lidx",
        "ethrexdb.dat.sflt",
        "ethrexdb.dat.hotpages",
        ETHREXDB_CODE_FILENAME,
        "ethrexdb.code.cidx",
        "ethrexdb.code.cidx.tmp",
        ETHREXDB_PIVOT_MANIFEST_FILENAME,
        ETHREXDB_PREV_STATE_FILENAME,
    ] {
        let target = datadir.join(filename);
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(StoreError::Custom(format!(
                    "EthrexDB target path {} exists and is not a regular file",
                    target.display()
                )));
            }
            Ok(meta) => {
                if matches!(filename, "ethrexdb.code.cidx" | "ethrexdb.code.cidx.tmp") {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if meta.nlink() != 1 {
                            return Err(StoreError::Custom(format!(
                                "CodeSlab index path {} is hard-linked (nlink={})",
                                target.display(),
                                meta.nlink()
                            )));
                        }
                    }
                    let need_write = filename == "ethrexdb.code.cidx.tmp";
                    let (mut idx_f, idx_meta) = open_regular_nofollow_lock_safe(
                        &target,
                        need_write,
                        true,
                        "CodeSlab index path",
                    )?;
                    #[cfg(unix)]
                    {
                        use rustix::fs::{FlockOperation, flock};
                        flock(&idx_f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                            StoreError::Custom(format!(
                                "CodeSlab index path {} is already exclusively locked: {e}",
                                target.display()
                            ))
                        })?;
                        let _ = flock(&idx_f, FlockOperation::Unlock);
                    }
                    if idx_meta.len() >= 8 {
                        let mut magic = [0u8; 8];
                        idx_f.read_exact(&mut magic).map_err(|e| {
                            StoreError::Custom(format!(
                                "failed reading header of CodeSlab index path {}: {e}",
                                target.display()
                            ))
                        })?;
                        if &magic == b"EDBCODE1" {
                            return Err(StoreError::Custom(format!(
                                "CodeSlab index path {} contains primary EDBCODE1 slab data",
                                target.display()
                            )));
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat EthrexDB target path {}: {e}",
                    target.display()
                )));
            }
        }
    }

    // 2) Validate CodeSlab env configuration (shared strict boolean parser, UTF-8, regular-file
    //    check, disabled-nonempty-slab refusal, RW/flock/header/index-path checks for external
    //    slabs, and writable parent probe for missing external slabs). Self-contained checkpoints
    //    (`@checkpoint/code.slab`) ignore process-level `ETHREXDB_CODE_SLAB_PATH`.
    let code_slab_env = read_env_utf8_strict("ETHREXDB_CODE_SLAB")?;
    let parsed_code_slab = parse_code_slab_env(code_slab_env.as_deref())?.or(cfg.code_slab);
    let explicit_disable_code_slab = parsed_code_slab == Some(false);
    let is_checkpoint_managed_slab = !skip_persisted
        && datadir.is_dir()
        && read_history_metadata_value_readonly(datadir, MISC_VALUES, CODE_SLAB_PATH_META_KEY)?
            .as_deref()
            == Some(CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL.as_bytes());
    let mut external_slab_path = None;
    let effective_slab_raw = if is_checkpoint_managed_slab {
        None
    } else {
        match read_env_utf8_strict("ETHREXDB_CODE_SLAB_PATH")? {
            Some(raw) if !raw.trim().is_empty() => Some(raw),
            _ => match cfg.code_slab_path.as_deref() {
                Some(path) if !path.as_os_str().is_empty() => {
                    let s = path.to_str().ok_or_else(|| {
                        StoreError::Custom(format!(
                            "non-UTF-8 storage.ethrexdb.code_slab_path {}",
                            path.display()
                        ))
                    })?;
                    if s.trim().is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    }
                }
                _ => None,
            },
        }
    };
    if let Some(slab_raw) = effective_slab_raw {
        let slab_path = PathBuf::from(&slab_raw);
        let normalized = if slab_path.is_absolute() {
            slab_path
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&slab_path))
                .map_err(|err| {
                    StoreError::Custom(format!(
                        "failed to resolve relative ETHREXDB_CODE_SLAB_PATH {}: {err}",
                        slab_path.display()
                    ))
                })?
        };
        if normalized.to_str().is_none() {
            return Err(StoreError::Custom(format!(
                "non-UTF-8 ETHREXDB_CODE_SLAB_PATH {}",
                normalized.display()
            )));
        }
        // Validate file-form pathname (rejecting trailing `/`, `/.`, `/..`, `.`, `..`), reject
        // final-component symlinks, AND walk every intermediate component and symlink hop so
        // paths traversing inside `datadir` (including `<datadir>/snap1_trie_scratch/secrets/...`
        // where `secrets -> /external`) fail closed before any wipe.
        ensure_code_slab_path_outside_datadir_conflicts(datadir, &slab_raw, &normalized)?;
        // Check `.cidx` and `.cidx.tmp` sibling index paths are not blocked by directories or
        // non-regular files, and verify an existing `.cidx.tmp` is writable without truncating.
        let cidx_path = ethrexdb::CodeSlab::index_path_for(&normalized);
        let mut cidx_tmp_os = cidx_path.as_os_str().to_os_string();
        cidx_tmp_os.push(".tmp");
        let cidx_tmp_path = PathBuf::from(cidx_tmp_os);
        for (idx_target, require_writable) in [(&cidx_path, false), (&cidx_tmp_path, true)] {
            match std::fs::symlink_metadata(idx_target) {
                Ok(meta) if !meta.file_type().is_file() => {
                    return Err(StoreError::Custom(format!(
                        "CodeSlab index path {} exists and is not a regular file",
                        idx_target.display()
                    )));
                }
                Ok(meta) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if meta.nlink() != 1 {
                            return Err(StoreError::Custom(format!(
                                "CodeSlab index path {} is hard-linked (nlink={})",
                                idx_target.display(),
                                meta.nlink()
                            )));
                        }
                    }
                    #[cfg(not(unix))]
                    let _ = meta;
                    if !explicit_disable_code_slab {
                        let (mut idx_f, idx_meta) = open_regular_nofollow_lock_safe(
                            idx_target,
                            require_writable,
                            true,
                            "CodeSlab index path",
                        )?;
                        #[cfg(unix)]
                        {
                            use rustix::fs::{FlockOperation, flock};
                            flock(&idx_f, FlockOperation::NonBlockingLockExclusive).map_err(
                                |e| {
                                    StoreError::Custom(format!(
                                        "CodeSlab index path {} is already exclusively locked: {e}",
                                        idx_target.display()
                                    ))
                                },
                            )?;
                            let _ = flock(&idx_f, FlockOperation::Unlock);
                        }
                        if idx_meta.len() >= 8 {
                            use std::io::Read as _;
                            let mut magic = [0u8; 8];
                            idx_f.read_exact(&mut magic).map_err(|e| {
                                StoreError::Custom(format!(
                                    "failed reading header of CodeSlab index path {}: {e}",
                                    idx_target.display()
                                ))
                            })?;
                            if &magic == b"EDBCODE1" {
                                return Err(StoreError::Custom(format!(
                                    "CodeSlab index path {} contains primary EDBCODE1 slab data",
                                    idx_target.display()
                                )));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed to stat CodeSlab index path {}: {e}",
                        idx_target.display()
                    )));
                }
            }
        }
        match std::fs::metadata(&normalized) {
            Ok(meta) if !meta.is_file() => {
                return Err(StoreError::Custom(format!(
                    "ETHREXDB_CODE_SLAB_PATH {} exists and is not a regular file",
                    normalized.display()
                )));
            }
            Ok(meta) => {
                if explicit_disable_code_slab && meta.len() > 0 {
                    return Err(StoreError::Custom(format!(
                        "refusing to disable EthrexDB CodeSlab while non-empty {} exists on disk (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                        normalized.display()
                    )));
                }
                if !explicit_disable_code_slab {
                    // Non-destructively verify RW permissions, exclusive flock availability,
                    // 64-byte header magic/version/CRC32C, and parent directory writability for
                    // `.cidx.tmp` -> `.cidx` creation (matching `CodeSlab::open_or_create`).
                    let (mut slab_file, _) = open_regular_nofollow_lock_safe(
                        &normalized,
                        true,
                        true,
                        "ETHREXDB_CODE_SLAB_PATH",
                    )?;
                    #[cfg(unix)]
                    {
                        rustix::fs::flock(
                            &slab_file,
                            rustix::fs::FlockOperation::NonBlockingLockExclusive,
                        )
                        .map_err(|e| {
                            StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} is already exclusively locked by another process: {e}",
                                normalized.display()
                            ))
                        })?;
                        let _ = rustix::fs::flock(&slab_file, rustix::fs::FlockOperation::Unlock);
                    }
                    if meta.len() > 0 {
                        let mut hdr = [0u8; 64];
                        slab_file.read_exact(&mut hdr).map_err(|e| {
                            StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} is shorter than 64-byte CodeSlab header: {e}",
                                normalized.display()
                            ))
                        })?;
                        if &hdr[0..8] != b"EDBCODE1" {
                            return Err(StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} has invalid CodeSlab header magic",
                                normalized.display()
                            )));
                        }
                        let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                        if ver != 1 {
                            return Err(StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} has unsupported CodeSlab version {ver}",
                                normalized.display()
                            )));
                        }
                        let stored_crc = u32::from_le_bytes([hdr[60], hdr[61], hdr[62], hdr[63]]);
                        let computed_crc = crc32c_castagnoli(&hdr[0..60]);
                        if stored_crc != computed_crc {
                            return Err(StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} has invalid CodeSlab header CRC32C ({stored_crc:#010x} != {computed_crc:#010x})",
                                normalized.display()
                            )));
                        }
                    }
                    if let Some(parent) = normalized.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        probe_dir_writable(
                            parent,
                            &format!("ETHREXDB_CODE_SLAB_PATH {}", normalized.display()),
                        )?;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = normalized.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let parent_meta = std::fs::metadata(parent).map_err(|pe| {
                        StoreError::Custom(format!(
                            "ETHREXDB_CODE_SLAB_PATH {} parent directory {} is inaccessible: {pe}",
                            normalized.display(),
                            parent.display()
                        ))
                    })?;
                    if !parent_meta.is_dir() {
                        return Err(StoreError::Custom(format!(
                            "ETHREXDB_CODE_SLAB_PATH {} parent {} is not a directory",
                            normalized.display(),
                            parent.display()
                        )));
                    }
                    probe_dir_writable(
                        parent,
                        &format!("ETHREXDB_CODE_SLAB_PATH {}", normalized.display()),
                    )?;
                }
            }
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat ETHREXDB_CODE_SLAB_PATH {}: {e}",
                    normalized.display()
                )));
            }
        }
        external_slab_path = Some(normalized);
    }
    if !skip_persisted && external_slab_path.is_none() && explicit_disable_code_slab {
        let managed_code = datadir.join(ETHREXDB_CODE_FILENAME);
        if let Ok(meta) = std::fs::metadata(&managed_code)
            && meta.is_file()
            && meta.len() > 0
        {
            return Err(StoreError::Custom(format!(
                "refusing to disable EthrexDB CodeSlab while non-empty {} exists on disk (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                managed_code.display()
            )));
        }
    }

    // 3) Probe actual page-store creation with production queue_depth & workers.
    let (queue_depth, workers) = resolve_uring_params(cfg.workers);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe_path = datadir.join(format!(".ethrexdb_io_probe.{}.{nanos}", std::process::id()));
    let mut probe_guard = StagingFileGuard::new_disarmed(probe_path.clone());
    let (store, _effective_mode, probe_id) = create_exclusive_page_store_with_params(
        &probe_path,
        mode,
        queue_depth,
        workers,
    )
    .map_err(|err| {
        StoreError::Custom(format!(
            "EthrexDB I/O preflight probe failed for mode={} (queue_depth={queue_depth}, workers={workers}) on datadir {}: {err}",
            mode.as_str(),
            datadir.display()
        ))
    })?;
    #[cfg(unix)]
    if let Some(id) = probe_id {
        probe_guard.arm_with_id(id);
    }
    #[cfg(not(unix))]
    {
        let _ = probe_id;
        probe_guard.arm();
    }
    drop(store);
    Ok(())
}

/// Strictly read-only (ZERO writes, ZERO fsyncs) inspection of an existing `ethrexdb.dat` file's
/// winning root superblock (`genesis_hash`, `block_number`, `block_hash`, `state_root`).
///
/// Decodes root slots 0 and 1 directly in memory via `ethrexdb::page::RootPage::decode_with_major`:
/// - Propagates `PageError::UnsupportedVersion` and `PageError::UnsupportedFeatures` immediately
///   as `Err(...)` so state written by a newer EthrexDB version can NEVER be automatically erased.
/// - Propagates all OS/filesystem I/O errors immediately as `Err(...)`.
/// - Returns `Ok(None)` ONLY when `ethrexdb.dat` is absent or structurally truncated/corrupt (both
///   root slots unreadable or UUID mismatch), preserving separately authorized corruption recovery.
pub(crate) fn inspect_ethrexdb_head_read_only(
    datadir: &Path,
) -> Result<
    Option<(
        ethrex_common::H256,
        u64,
        ethrex_common::H256,
        ethrex_common::H256,
    )>,
    StoreError,
> {
    use ethrexdb::page::{AlignedPage, PAGE_SIZE, PageError, RootPage};
    use std::io::Read as _;

    let state_path = datadir.join(ETHREXDB_STATE_FILENAME);
    let meta = match std::fs::symlink_metadata(&state_path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(StoreError::Custom(format!(
                "EthrexDB state path {} exists and is not a regular file",
                state_path.display()
            )));
        }
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to stat {}: {e}",
                state_path.display()
            )));
        }
    };
    let file_len = meta.len();
    if file_len < PAGE_SIZE as u64 {
        return Ok(None);
    }
    let (mut file, _) = open_regular_nofollow_lock_safe(
        &state_path,
        false,
        false,
        "ethrexdb state file for root inspection",
    )?;
    // Decode every complete root slot available on disk BEFORE classifying a `< 2 * PAGE_SIZE`
    // file as recoverable truncation, so a truncated file containing a complete, CRC-valid
    // future-format slot 0 still propagates `UnsupportedVersion` / `UnsupportedFeatures`.
    let available_slots = if file_len >= (2 * PAGE_SIZE) as u64 {
        2
    } else {
        1
    };
    let mut decoded_slots: [Option<RootPage>; 2] = [None, None];
    for (slot, dst) in decoded_slots.iter_mut().take(available_slots).enumerate() {
        let mut page = AlignedPage::zeroed();
        file.read_exact(page.as_mut_slice()).map_err(|e| {
            StoreError::Custom(format!(
                "failed to read root slot {slot} from {}: {e}",
                state_path.display()
            ))
        })?;
        match RootPage::decode_with_major(&page, slot as u64) {
            Ok((root, _major)) => {
                // Retain readable identity evidence from EVERY CRC-valid root slot even when the
                // file is shorter than `root.next_id * PAGE_SIZE` or `< 2 * PAGE_SIZE`, so a
                // truncated foreign database can NEVER conceal contradictory genesis identity.
                *dst = Some(root);
            }
            Err(e @ (PageError::UnsupportedFeatures(_) | PageError::UnsupportedVersion { .. })) => {
                return Err(StoreError::Custom(format!(
                    "unsupported EthrexDB format in {}: {e}",
                    state_path.display()
                )));
            }
            Err(_) => {
                // Structurally corrupt/torn/zeroed slot -> try the other root slot.
            }
        }
    }
    let winner = match decoded_slots {
        [None, None] => return Ok(None),
        [Some(r0), None] => r0,
        [None, Some(r1)] => r1,
        [Some(r0), Some(r1)] => {
            if r0.db_uuid != r1.db_uuid {
                return Err(StoreError::Custom(format!(
                    "ethrexdb root slots in {} have conflicting database UUIDs ({:?} != {:?}); refusing unverified identity inspection",
                    state_path.display(),
                    r0.db_uuid,
                    r1.db_uuid
                )));
            }
            if r1.generation > r0.generation {
                r1
            } else {
                r0
            }
        }
    };
    Ok(Some((
        ethrex_common::H256::from(winner.genesis_hash.0),
        winner.block_number,
        ethrex_common::H256::from(winner.block_hash.0),
        ethrex_common::H256::from(winner.state_root.0),
    )))
}

fn is_pivot_manifest_committed_readonly(
    datadir: &Path,
    manifest: &PivotInstallManifest,
) -> Result<bool, StoreError> {
    let has_current = datadir.join("CURRENT").try_exists().map_err(|e| {
        StoreError::Custom(format!(
            "failed to stat {}/CURRENT during pivot manifest check: {e}",
            datadir.display()
        ))
    })?;
    if has_current {
        let rocks = RocksDbChainHistory::open_read_only(datadir)?;
        return is_pivot_manifest_committed(&rocks, manifest);
    }
    let pure_hist_dir = datadir.join(crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR);
    let has_pure_rust_history = pure_hist_dir.try_exists().map_err(|e| {
        StoreError::Custom(format!(
            "failed to stat {} during pivot manifest check: {e}",
            pure_hist_dir.display()
        ))
    })?;
    if has_pure_rust_history {
        return Ok(
            crate::backend::pure_rust_history::EthrexDbChainHistory::read_metadata_snapshot_readonly(
                datadir,
                |get| is_pivot_manifest_committed_with_get(manifest, get),
            )?
            .unwrap_or(false),
        );
    }
    Ok(false)
}

/// Strictly read-only file-integrity validation of a single EthrexDB state file (`ethrexdb.dat`
/// or `ethrexdb.dat.prev`), mirroring `ethrexdb::Database::open` lines 5303-5403 without taking
/// locks or rewriting/syncing the superblock:
/// - Absent file -> `Ok { head: None }`.
/// - Regular file + RW permissions + non-empty + `>= 2 * PAGE_SIZE` + page-aligned.
/// - Root slots 0 & 1 decoded (`UnsupportedVersion`/`UnsupportedFeatures` -> `HardError`),
///   EOF-filtered (`file_len >= next_id * PAGE_SIZE`) BEFORE UUID check & highest-generation
///   selection (matching pinned EthrexDB `src/db.rs:5314-5366`).
/// - Validates `winner.physical_root` (`FanOutPageView` v3+ / `KvPageView` v1-v2),
///   `winner.merkle_root` (`FanOutPageView` v4+), and the full free-list chain (`FreeListPage`,
///   cycle, bounds, extent ordering) strictly read-only.
fn validate_ethrexdb_file_readonly(
    state_path: &Path,
    companion_path: Option<&Path>,
) -> crate::EthrexDbStateIntegrity {
    use crate::EthrexDbStateIntegrity;
    use ethrexdb::page::{
        AlignedPage, FORMAT_MAJOR_V3, FORMAT_MAJOR_V4, FanOutPageView, FreeListPage, KvPageView,
        PAGE_SIZE, PageError, RootPage,
    };
    use std::io::{Read as _, Seek as _, SeekFrom};

    let meta = match std::fs::symlink_metadata(state_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return EthrexDbStateIntegrity::HardError {
                reason: format!(
                    "EthrexDB state path {} exists and is not a regular file",
                    state_path.display()
                ),
            };
        }
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return EthrexDbStateIntegrity::Ok { head: None };
        }
        Err(e) => {
            return EthrexDbStateIntegrity::HardError {
                reason: format!("failed to stat {}: {e}", state_path.display()),
            };
        }
    };

    #[cfg(unix)]
    if rustix::fs::access(
        state_path,
        rustix::fs::Access::READ_OK | rustix::fs::Access::WRITE_OK,
    )
    .is_err()
    {
        return EthrexDbStateIntegrity::HardError {
            reason: format!(
                "EthrexDB state file {} is not readable/writable by the current user",
                state_path.display()
            ),
        };
    }

    let (mut file, _) = match pin_and_validate_recovery_state_file(
        state_path,
        companion_path,
        "ethrexdb state file for state validation",
    ) {
        Ok(v) => v,
        Err(e) => {
            return EthrexDbStateIntegrity::HardError {
                reason: format!(
                    "failed to open {} read-only for state validation: {e}",
                    state_path.display()
                ),
            };
        }
    };

    let file_len = meta.len();
    let min_len = (2 * PAGE_SIZE) as u64;
    if file_len == 0 {
        return EthrexDbStateIntegrity::CorruptResettable {
            reason: format!(
                "ethrexdb: no valid root page found ({} is empty, 0 bytes)",
                state_path.display()
            ),
        };
    }

    let read_page_at = |file: &mut std::fs::File, page_id: u64| -> Result<AlignedPage, String> {
        let offset = page_id
            .checked_mul(PAGE_SIZE as u64)
            .ok_or_else(|| format!("page id {page_id} overflows byte offset"))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("seek to page {page_id} in {}: {e}", state_path.display()))?;
        let mut page = AlignedPage::zeroed();
        file.read_exact(page.as_mut_slice())
            .map_err(|e| format!("read page {page_id} from {}: {e}", state_path.display()))?;
        Ok(page)
    };

    // Decode every complete root slot available on disk first so `UnsupportedVersion` /
    // `UnsupportedFeatures` always surface as non-resettable `HardError`, and filter roots by
    // `file_len >= next_id * PAGE_SIZE` BEFORE UUID comparison / winner selection (matching pinned
    // EthrexDB `Database::open:5314-5366`).
    let available_slots = if file_len >= min_len {
        2
    } else if file_len >= PAGE_SIZE as u64 {
        1
    } else {
        0
    };
    let mut surviving_slots: [Option<(RootPage, u16)>; 2] = [None, None];
    let mut all_decoded_uuids: [Option<[u8; 16]>; 2] = [None, None];
    for slot in 0..available_slots {
        let page = match read_page_at(&mut file, slot as u64) {
            Ok(p) => p,
            Err(reason) => return EthrexDbStateIntegrity::HardError { reason },
        };
        match RootPage::decode_with_major(&page, slot as u64) {
            Ok((root, major)) => {
                all_decoded_uuids[slot] = Some(root.db_uuid);
                let req_bytes = root.next_id.saturating_mul(PAGE_SIZE as u64);
                if file_len >= req_bytes {
                    surviving_slots[slot] = Some((root, major));
                }
            }
            Err(e @ (PageError::UnsupportedFeatures(_) | PageError::UnsupportedVersion { .. })) => {
                return EthrexDbStateIntegrity::HardError {
                    reason: format!(
                        "unsupported EthrexDB format in {}: {e}",
                        state_path.display()
                    ),
                };
            }
            Err(_) => {}
        }
    }

    if file_len < min_len {
        return EthrexDbStateIntegrity::CorruptResettable {
            reason: format!(
                "ethrexdb: no valid root page found ({} is truncated: {file_len} bytes < {min_len} bytes minimum)",
                state_path.display()
            ),
        };
    }
    if !file_len.is_multiple_of(PAGE_SIZE as u64) {
        if let [Some(u0), Some(u1)] = all_decoded_uuids
            && u0 != u1
        {
            return EthrexDbStateIntegrity::HardError {
                reason: format!(
                    "ethrexdb root slots in {} have conflicting database UUIDs ({u0:?} != {u1:?})",
                    state_path.display()
                ),
            };
        }
        return EthrexDbStateIntegrity::CorruptResettable {
            reason: format!(
                "ethrexdb: file length {file_len} of {} is not a multiple of {PAGE_SIZE}",
                state_path.display()
            ),
        };
    }

    let (winner, format_major) = match surviving_slots {
        [None, None] => {
            return EthrexDbStateIntegrity::CorruptResettable {
                reason: format!(
                    "ethrexdb: no valid root page within file length ({file_len} bytes) in {}",
                    state_path.display()
                ),
            };
        }
        [Some(s0), None] => s0,
        [None, Some(s1)] => s1,
        [Some((r0, m0)), Some((r1, m1))] => {
            if r0.db_uuid != r1.db_uuid {
                return EthrexDbStateIntegrity::HardError {
                    reason: format!(
                        "ethrexdb root slots in {} have conflicting database UUIDs ({:?} != {:?})",
                        state_path.display(),
                        r0.db_uuid,
                        r1.db_uuid
                    ),
                };
            }
            if r1.generation > r0.generation {
                (r1, m1)
            } else {
                (r0, m0)
            }
        }
    };

    // Verify physical root page (matching `Database::open:5369-5386`).
    if winner.physical_root.id < 2 || winner.physical_root.id >= winner.next_id {
        return EthrexDbStateIntegrity::CorruptResettable {
            reason: format!(
                "ethrexdb: physical root page id {} out of range (next_id={}) in {}",
                winner.physical_root.id,
                winner.next_id,
                state_path.display()
            ),
        };
    }
    let root_tree_page = match read_page_at(&mut file, winner.physical_root.id) {
        Ok(p) => p,
        Err(reason) => return EthrexDbStateIntegrity::HardError { reason },
    };
    let root_decode_err = if format_major >= FORMAT_MAJOR_V3 {
        FanOutPageView::decode(
            &root_tree_page,
            Some(winner.physical_root),
            Some(winner.next_id),
        )
        .err()
    } else {
        KvPageView::decode(
            &root_tree_page,
            Some(winner.physical_root),
            None,
            Some(winner.next_id),
        )
        .err()
    };
    if let Some(err) = root_decode_err {
        return EthrexDbStateIntegrity::CorruptResettable {
            reason: format!(
                "ethrexdb: corrupt physical root page {} in {}: {err}",
                winner.physical_root.id,
                state_path.display()
            ),
        };
    }

    // Verify Format v4+ dedicated `merkle_root` page (matching `Database::open:5387-5396`).
    if format_major >= FORMAT_MAJOR_V4 {
        if winner.merkle_root.id < 2 || winner.merkle_root.id >= winner.next_id {
            return EthrexDbStateIntegrity::CorruptResettable {
                reason: format!(
                    "ethrexdb: merkle root page id {} out of range (next_id={}) in {}",
                    winner.merkle_root.id,
                    winner.next_id,
                    state_path.display()
                ),
            };
        }
        let merkle_page = match read_page_at(&mut file, winner.merkle_root.id) {
            Ok(p) => p,
            Err(reason) => return EthrexDbStateIntegrity::HardError { reason },
        };
        if let Err(err) =
            FanOutPageView::decode(&merkle_page, Some(winner.merkle_root), Some(winner.next_id))
        {
            return EthrexDbStateIntegrity::CorruptResettable {
                reason: format!(
                    "ethrexdb: corrupt merkle root page {} in {}: {err}",
                    winner.merkle_root.id,
                    state_path.display()
                ),
            };
        }
    }

    // Walk and verify durable free-list chain strictly read-only (matching `EpochAllocator::load`).
    let mut visited = std::collections::HashSet::new();
    let mut cur = winner.free_list_head;
    let mut prev_end = 0u64;
    let mut saw_extent = false;
    while !cur.is_null() {
        if !visited.insert(cur.id) {
            return EthrexDbStateIntegrity::CorruptResettable {
                reason: format!(
                    "ethrexdb: free-list cycle at page {} in {}",
                    cur.id,
                    state_path.display()
                ),
            };
        }
        if cur.id < 2 || cur.id >= winner.next_id {
            return EthrexDbStateIntegrity::CorruptResettable {
                reason: format!(
                    "ethrexdb: free-list page {} out of range (next_id={}) in {}",
                    cur.id,
                    winner.next_id,
                    state_path.display()
                ),
            };
        }
        let fl_page = match read_page_at(&mut file, cur.id) {
            Ok(p) => p,
            Err(reason) => return EthrexDbStateIntegrity::HardError { reason },
        };
        let decoded = match FreeListPage::decode(&fl_page, Some(cur), winner.next_id) {
            Ok(d) => d,
            Err(err) => {
                return EthrexDbStateIntegrity::CorruptResettable {
                    reason: format!(
                        "ethrexdb: corrupt free-list page {} in {}: {err}",
                        cur.id,
                        state_path.display()
                    ),
                };
            }
        };
        for ext in decoded.extents {
            if saw_extent && ext.first_id < prev_end {
                return EthrexDbStateIntegrity::CorruptResettable {
                    reason: format!(
                        "ethrexdb: free-list extents out of order at {} in {}",
                        ext.first_id,
                        state_path.display()
                    ),
                };
            }
            let Some(end_id) = ext.end_id() else {
                return EthrexDbStateIntegrity::CorruptResettable {
                    reason: format!(
                        "ethrexdb: free-list extent overflow at {} in {}",
                        ext.first_id,
                        state_path.display()
                    ),
                };
            };
            prev_end = end_id;
            saw_extent = true;
        }
        cur = decoded.next_page;
    }

    EthrexDbStateIntegrity::Ok {
        head: Some((
            ethrex_common::H256::from(winner.genesis_hash.0),
            winner.block_number,
            ethrex_common::H256::from(winner.block_hash.0),
            ethrex_common::H256::from(winner.state_root.0),
        )),
    }
}

/// Strictly read-only validation of `<datadir>/ethrexdb.pivot_manifest` (mirroring
/// `recover_incomplete_pivot_installation`) and the retained EthrexDB state file (`ethrexdb.dat`
/// or restored `ethrexdb.dat.prev`) for `ethrex doctor` (zero locks, zero writes).
pub(crate) fn validate_ethrexdb_state_file_readonly(
    datadir: &Path,
) -> crate::EthrexDbStateIntegrity {
    use crate::EthrexDbStateIntegrity;

    let live_path = datadir.join(ETHREXDB_STATE_FILENAME);
    let prev_path = datadir.join(ETHREXDB_PREV_STATE_FILENAME);
    let manifest_path = datadir.join(ETHREXDB_PIVOT_MANIFEST_FILENAME);

    let head_matches = |head: Option<(
        ethrex_common::H256,
        u64,
        ethrex_common::H256,
        ethrex_common::H256,
    )>,
                        expected_num: u64,
                        expected_hash: [u8; 32],
                        expected_root: [u8; 32]|
     -> bool {
        head.is_some_and(|(_, num, hash, root)| {
            num == expected_num
                && hash == ethrex_common::H256::from(expected_hash)
                && root == ethrex_common::H256::from(expected_root)
        })
    };

    // 1) Evaluate any pending `ethrexdb.pivot_manifest` strictly read-only, returning the
    //    integrity & surviving head of whichever generation startup will actually retain.
    match std::fs::symlink_metadata(&manifest_path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return EthrexDbStateIntegrity::HardError {
                reason: format!(
                    "EthrexDB pivot manifest path {} exists and is not a regular file",
                    manifest_path.display()
                ),
            };
        }
        Ok(_) => {
            let raw = match read_pivot_manifest_safe(&manifest_path, "pivot manifest") {
                Ok(b) => b,
                Err(e) => {
                    return EthrexDbStateIntegrity::HardError {
                        reason: format!(
                            "failed to read pivot manifest {}: {e}",
                            manifest_path.display()
                        ),
                    };
                }
            };
            let manifest: PivotInstallManifest = match serde_json::from_slice(&raw) {
                Ok(m) => m,
                Err(e) => {
                    return EthrexDbStateIntegrity::HardError {
                        reason: format!(
                            "malformed pivot manifest {}: {e}",
                            manifest_path.display()
                        ),
                    };
                }
            };
            let history_reached_target =
                match is_pivot_manifest_committed_readonly(datadir, &manifest) {
                    Ok(reached) => reached,
                    Err(e) => {
                        return EthrexDbStateIntegrity::HardError {
                            reason: format!(
                                "failed to evaluate pivot manifest commit state in {}: {e}",
                                datadir.display()
                            ),
                        };
                    }
                };

            let mut live_verdict_cache: Option<EthrexDbStateIntegrity> = None;
            let mut get_live_verdict = || -> EthrexDbStateIntegrity {
                live_verdict_cache
                    .get_or_insert_with(|| {
                        validate_ethrexdb_file_readonly(&live_path, Some(&prev_path))
                    })
                    .clone()
            };

            if history_reached_target {
                let live_exists = match live_path.try_exists() {
                    Ok(e) => e,
                    Err(e) => {
                        return EthrexDbStateIntegrity::HardError {
                            reason: format!(
                                "failed to stat live ethrexdb {} during completed pivot verification: {e}",
                                live_path.display()
                            ),
                        };
                    }
                };
                if live_exists {
                    let live_verdict = get_live_verdict();
                    match &live_verdict {
                        EthrexDbStateIntegrity::HardError { .. } => return live_verdict,
                        EthrexDbStateIntegrity::Ok { head }
                            if head_matches(
                                *head,
                                manifest.target_block_number,
                                manifest.target_block_hash,
                                manifest.target_state_root,
                            ) =>
                        {
                            // Completed pivot installation: startup keeps `ethrexdb.dat`.
                            return live_verdict;
                        }
                        _ => {}
                    }
                }
            }

            // Incomplete pivot recovery: mirrors `recover_incomplete_pivot_installation:660-737`.
            // Operational/hard errors propagate immediately; live-file corruption preserves its
            // resettable classification (matching lines 707 & 727).
            let prev_exists = match prev_path.try_exists() {
                Ok(e) => e,
                Err(e) => {
                    return EthrexDbStateIntegrity::HardError {
                        reason: format!(
                            "failed to stat previous state backup {}: {e}",
                            prev_path.display()
                        ),
                    };
                }
            };
            if prev_exists {
                let prev_verdict = validate_ethrexdb_file_readonly(&prev_path, Some(&live_path));
                match &prev_verdict {
                    EthrexDbStateIntegrity::HardError { .. } => return prev_verdict,
                    EthrexDbStateIntegrity::Ok { head }
                        if head_matches(
                            *head,
                            manifest.prev_block_number,
                            manifest.prev_block_hash,
                            manifest.prev_state_root,
                        ) =>
                    {
                        return prev_verdict;
                    }
                    _ => {}
                }
                let live_verdict = get_live_verdict();
                match &live_verdict {
                    EthrexDbStateIntegrity::HardError { .. }
                    | EthrexDbStateIntegrity::CorruptResettable { .. } => return live_verdict,
                    EthrexDbStateIntegrity::Ok { head }
                        if head_matches(
                            *head,
                            manifest.prev_block_number,
                            manifest.prev_block_hash,
                            manifest.prev_state_root,
                        ) =>
                    {
                        return live_verdict;
                    }
                    _ => {
                        return EthrexDbStateIntegrity::HardError {
                            reason: format!(
                                "incomplete pivot recovery failed in {}: backup {} does not match recorded previous generation block={}",
                                datadir.display(),
                                prev_path.display(),
                                manifest.prev_block_number
                            ),
                        };
                    }
                }
            } else {
                let live_verdict = get_live_verdict();
                match &live_verdict {
                    EthrexDbStateIntegrity::HardError { .. }
                    | EthrexDbStateIntegrity::CorruptResettable { .. } => return live_verdict,
                    EthrexDbStateIntegrity::Ok { head }
                        if head_matches(
                            *head,
                            manifest.prev_block_number,
                            manifest.prev_block_hash,
                            manifest.prev_state_root,
                        ) =>
                    {
                        return live_verdict;
                    }
                    _ => {
                        return EthrexDbStateIntegrity::HardError {
                            reason: format!(
                                "incomplete pivot recovery failed in {}: missing backup {} (has_prev={}) and live {} does not match recorded previous generation block={}",
                                datadir.display(),
                                prev_path.display(),
                                manifest.has_prev,
                                live_path.display(),
                                manifest.prev_block_number
                            ),
                        };
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return EthrexDbStateIntegrity::HardError {
                reason: format!(
                    "failed to stat pivot manifest {}: {e}",
                    manifest_path.display()
                ),
            };
        }
    }

    // 2) No pending pivot manifest: if a leftover `.prev` backup exists alongside a missing or
    //    empty live `ethrexdb.dat`, startup recovery refuses to discard `.prev` (HardError);
    //    otherwise validate live `<datadir>/ethrexdb.dat`, allowing the legitimate pre-manifest
    //    hard-linked `.prev` companion.
    let prev_exists = match prev_path.try_exists() {
        Ok(exists) => exists,
        Err(e) => {
            return EthrexDbStateIntegrity::HardError {
                reason: format!(
                    "failed to stat previous state backup {}: {e}",
                    prev_path.display()
                ),
            };
        }
    };
    if prev_exists {
        match std::fs::symlink_metadata(&live_path) {
            Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file() && m.len() > 0 => {}
            Ok(_) => {
                return EthrexDbStateIntegrity::HardError {
                    reason: format!(
                        "refusing to discard state backup {} while live state {} is empty or non-regular without a pivot manifest",
                        prev_path.display(),
                        live_path.display()
                    ),
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return EthrexDbStateIntegrity::HardError {
                    reason: format!(
                        "refusing to discard state backup {} while live state {} is absent without a pivot manifest",
                        prev_path.display(),
                        live_path.display()
                    ),
                };
            }
            Err(e) => {
                return EthrexDbStateIntegrity::HardError {
                    reason: format!(
                        "failed to stat live state {} while checking backup {}: {e}",
                        live_path.display(),
                        prev_path.display()
                    ),
                };
            }
        }
    }
    let companion = prev_exists.then_some(prev_path.as_path());
    validate_ethrexdb_file_readonly(&live_path, companion)
}

/// Process-wide latch set once when `io_uring_setup` is blocked by the container/kernel
/// (`EPERM` / `ENOSYS`), so subsequent reopens and Snap Sync bulk builds go directly to
/// `PosixFileStore` without repeating the failed probe or spamming warnings.
#[cfg(target_os = "linux")]
static IO_URING_FALLBACK_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Returns `true` ONLY when `err` indicates that `io_uring_setup` is unavailable in this
/// container/kernel (`EPERM` / `ENOSYS`, e.g. default Docker seccomp or
/// `kernel.io_uring_disabled=2`).
///
/// Real I/O errors (`ENOSPC`, `EACCES`, `ENOMEM`), lock contention (`FileLocked`), file-length
/// truncation/alignment corruption, and page corruption return `false` so they fail closed.
#[cfg(any(target_os = "linux", test))]
fn is_io_uring_unavailable_for_fallback(err: &IoError) -> bool {
    let IoError::DirectIoUnsupported(msg) = err else {
        return false;
    };
    let lower = msg.to_ascii_lowercase();
    if !lower.starts_with("io_uring setup failed:") {
        return false;
    }
    lower.contains("operation not permitted")
        || lower.contains("os error 1)")
        || lower.contains("eperm")
        || lower.contains("function not implemented")
        || lower.contains("os error 38)")
        || lower.contains("enosys")
}

#[cfg(target_os = "linux")]
fn note_io_uring_fallback_once(err: &IoError) {
    if !IO_URING_FALLBACK_ACTIVE.swap(true, Ordering::AcqRel) {
        warn!(
            error = %err,
            "io_uring unavailable in this container/kernel (EPERM/ENOSYS); falling back to PosixFileStore"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageStoreOpenMode {
    OpenExisting,
}

/// Exclusively creates a brand-new 0-byte file at `path` (`O_CREAT | O_EXCL | O_NOFOLLOW` on
/// Unix), captures its exact `(dev, ino)` directly from the creation descriptor (eliminating any
/// creation-to-stat pathname race), opens the requested `PageStore` directly against that inode
/// (falling back cleanly to `PosixFileStore` without deleting anything owned by another creator),
/// and positively proves on Unix that the returned `PageStore` holds the exclusive `flock` on that
/// exact creation descriptor.
#[allow(clippy::type_complexity)]
fn create_exclusive_page_store_with_params(
    path: &Path,
    mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
) -> Result<(Arc<dyn PageStore>, EthrexDbIoMode, Option<(u64, u64)>), StoreError> {
    let mut create_opts = std::fs::OpenOptions::new();
    create_opts.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create_opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC).bits() as i32,
        );
    }
    let created_file = create_opts.open(path).map_err(|e| {
        StoreError::Custom(format!(
            "failed exclusively creating ethrexdb state file {}: {e}",
            path.display()
        ))
    })?;
    let cmeta = created_file.metadata().map_err(|e| {
        StoreError::Custom(format!(
            "failed fstat newly created ethrexdb state file {}: {e}",
            path.display()
        ))
    })?;
    if !cmeta.file_type().is_file() || cmeta.len() != 0 {
        return Err(StoreError::Custom(format!(
            "newly created ethrexdb state file {} is non-regular or non-empty (len={})",
            path.display(),
            cmeta.len()
        )));
    }
    let mut cleanup_guard = StagingFileGuard::new_disarmed(path.to_path_buf());
    #[cfg(unix)]
    let created_id = {
        use std::os::unix::fs::MetadataExt;
        if cmeta.nlink() != 1 {
            return Err(StoreError::Custom(format!(
                "newly created ethrexdb state file {} has unexpected nlink={}",
                path.display(),
                cmeta.nlink()
            )));
        }
        let id = (cmeta.dev(), cmeta.ino());
        cleanup_guard.arm_with_id(id);
        Some(id)
    };
    #[cfg(not(unix))]
    let created_id: Option<(u64, u64)> = {
        cleanup_guard.arm();
        None
    };

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fsync_dir(parent)?;
    }

    let open_path = {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            let proc_p = PathBuf::from(format!("/proc/self/fd/{}", created_file.as_raw_fd()));
            if let (Some(exp_id), Ok(pm)) = (created_id, std::fs::metadata(&proc_p))
                && (pm.dev(), pm.ino()) == exp_id
            {
                proc_p
            } else {
                path.to_path_buf()
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            path.to_path_buf()
        }
    };

    let (store, effective_mode) = open_page_store_with_params(
        &open_path,
        PageStoreOpenMode::OpenExisting,
        mode,
        queue_depth,
        workers,
    )?;

    #[cfg(unix)]
    {
        use rustix::fs::{FlockOperation, flock};
        match flock(&created_file, FlockOperation::NonBlockingLockExclusive) {
            Err(e) if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN => {}
            Ok(()) => {
                let _ = flock(&created_file, FlockOperation::Unlock);
                drop(store);
                return Err(StoreError::Custom(format!(
                    "newly created ethrexdb page store {} does not hold exclusive flock on its creation descriptor",
                    path.display()
                )));
            }
            Err(e) => {
                drop(store);
                return Err(StoreError::Custom(format!(
                    "failed verifying exclusive flock on newly created ethrexdb {}: {e}",
                    path.display()
                )));
            }
        }
    }
    drop(created_file);
    cleanup_guard.disarm();
    Ok((store, effective_mode, created_id))
}

#[allow(clippy::type_complexity)]
fn create_exclusive_page_store(
    path: &Path,
    mode: EthrexDbIoMode,
    config_workers: Option<usize>,
) -> Result<(Arc<dyn PageStore>, EthrexDbIoMode, Option<(u64, u64)>), StoreError> {
    let (queue_depth, workers) = resolve_uring_params(config_workers);
    create_exclusive_page_store_with_params(path, mode, queue_depth, workers)
}

fn open_page_store_with_params(
    path: &Path,
    open_mode: PageStoreOpenMode,
    mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
) -> Result<(Arc<dyn PageStore>, EthrexDbIoMode), StoreError> {
    let PageStoreOpenMode::OpenExisting = open_mode;
    if !path_try_exists(path, "stat ethrexdb state file")? {
        return Err(StoreError::Custom(format!(
            "ethrexdb state file missing at {}",
            path.display()
        )));
    }

    #[cfg(target_os = "linux")]
    {
        let skip_uring =
            mode.allows_posix_fallback() && IO_URING_FALLBACK_ACTIVE.load(Ordering::Acquire);
        if !matches!(mode, EthrexDbIoMode::Posix) && !skip_uring {
            let attempt = retry_on_transient_flock(|| match mode {
                EthrexDbIoMode::AutoUringBuffered | EthrexDbIoMode::UringBufferedExplicit => {
                    IoUringDirectStore::open_buffered(path, queue_depth, workers)
                }
                EthrexDbIoMode::UringDirect => IoUringDirectStore::open(path, queue_depth, workers),
                EthrexDbIoMode::Posix => unreachable!(),
            });
            match attempt {
                Ok(store) => return Ok((Arc::new(store), mode)),
                Err(err)
                    if mode.allows_posix_fallback()
                        && is_io_uring_unavailable_for_fallback(&err) =>
                {
                    note_io_uring_fallback_once(&err);
                }
                Err(err) => {
                    return Err(StoreError::Custom(format!(
                        "IoUringDirectStore error: {err}"
                    )));
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    if matches!(
        mode,
        EthrexDbIoMode::UringBufferedExplicit | EthrexDbIoMode::UringDirect
    ) {
        return Err(StoreError::Custom(format!(
            "ETHREXDB_IO_BACKEND={} is only supported on Linux",
            mode.as_str()
        )));
    }

    let _ = (queue_depth, workers, mode);
    let store = retry_on_transient_flock(|| PosixFileStore::open(path))
        .map_err(|e| StoreError::Custom(format!("PosixFileStore error: {e}")))?;
    Ok((Arc::new(store), EthrexDbIoMode::Posix))
}

static STAGING_NONCE: AtomicU64 = AtomicU64::new(1);

struct StagingFileGuard {
    path: PathBuf,
    #[cfg(unix)]
    expected_id: Option<(u64, u64)>,
    #[cfg(unix)]
    parent_fd: Option<rustix::fd::OwnedFd>,
    armed: bool,
}

impl StagingFileGuard {
    #[cfg(not(unix))]
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn new_disarmed(path: PathBuf) -> Self {
        Self {
            path,
            #[cfg(unix)]
            expected_id: None,
            #[cfg(unix)]
            parent_fd: None,
            armed: false,
        }
    }

    #[cfg(unix)]
    fn new_with_id(path: PathBuf, id: (u64, u64)) -> Self {
        let mut g = Self::new_disarmed(path);
        g.arm_with_id(id);
        g
    }

    #[cfg(not(unix))]
    fn arm(&mut self) {
        self.armed = true;
    }

    #[cfg(unix)]
    fn arm_with_id(&mut self, id: (u64, u64)) {
        self.expected_id = Some(id);
        if self.parent_fd.is_none() {
            let parent_dir = match self.path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            self.parent_fd = rustix::fs::openat(
                rustix::fs::CWD,
                parent_dir,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .ok();
        }
        self.armed = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingFileGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        {
            // Never unlink an unbound pathname on Unix: without a verified `(dev, ino)` identity
            // we cannot prove the entry still refers to a regular file we exclusively created.
            let Some(expected_id) = self.expected_id else {
                return;
            };
            if crate::store::is_active_process_lock_inode(expected_id) {
                return;
            }
            use rustix::fs::{
                AtFlags, FileType, FlockOperation, Mode, OFlags, flock, fstat, openat, statat,
                unlinkat,
            };
            use std::os::unix::ffi::OsStrExt;
            let Some(leaf_os) = self.path.file_name() else {
                return;
            };
            let Ok(cleaf) = std::ffi::CString::new(leaf_os.as_bytes()) else {
                return;
            };
            let fallback_parent_fd;
            let parent_fd = match self.parent_fd.as_ref() {
                Some(fd) => fd,
                None => {
                    let parent_dir = match self.path.parent() {
                        Some(p) if !p.as_os_str().is_empty() => p,
                        _ => Path::new("."),
                    };
                    let Ok(fd) = openat(
                        rustix::fs::CWD,
                        parent_dir,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                        Mode::empty(),
                    ) else {
                        return;
                    };
                    fallback_parent_fd = fd;
                    &fallback_parent_fd
                }
            };
            if let Ok(pre_st) = statat(parent_fd, &cleaf, AtFlags::SYMLINK_NOFOLLOW) {
                let pre_id = crate::store::unix_file_id_from_stat(&pre_st);
                if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile
                    || pre_id != expected_id
                    || crate::store::is_active_process_lock_inode(pre_id)
                {
                    return;
                }
            }
            // Open with `O_NOFOLLOW | O_NONBLOCK`, protect same-process POSIX `LOCK` inodes,
            // verify exact `(dev, ino)` + `RegularFile` + `nlink == 1`, AND acquire/hold a
            // non-blocking exclusive `flock` across `unlinkat` so unwinding can NEVER unlink a
            // file attached/locked by another database!
            let Ok(target_fd) = openat(
                parent_fd,
                &cleaf,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            ) else {
                return;
            };
            let Ok(fst) = fstat(&target_fd) else {
                return;
            };
            let opened_id = crate::store::unix_file_id_from_stat(&fst);
            let Ok(target_file) =
                crate::store::park_fd_if_active_process_lock_inode(opened_id, target_fd.into())
            else {
                return;
            };
            #[allow(clippy::unnecessary_cast)]
            let fnlink = fst.st_nlink as u64;
            if FileType::from_raw_mode(fst.st_mode) != FileType::RegularFile
                || opened_id != expected_id
                || fnlink != 1
            {
                return;
            }
            if flock(&target_file, FlockOperation::NonBlockingLockExclusive).is_err() {
                return;
            }
            let Ok(st) = statat(parent_fd, &cleaf, AtFlags::SYMLINK_NOFOLLOW) else {
                return;
            };
            #[allow(clippy::unnecessary_cast)]
            let nlink = st.st_nlink as u64;
            if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                && crate::store::unix_file_id_from_stat(&st) == expected_id
                && nlink == 1
            {
                let _ = unlinkat(parent_fd, &cleaf, AtFlags::empty());
            }
            drop(target_file);
        }
        #[cfg(not(unix))]
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Unlinks `path` on Unix only if it is an unlocked, single-link (`nlink == 1`) regular file
/// (never an active same-process `LOCK` inode) opened with `O_NOFOLLOW | O_NONBLOCK` and held
/// under an exclusive `flock` across `unlinkat`.
fn safe_unlink_exclusive_regular_file(path: &Path) {
    #[cfg(unix)]
    {
        use rustix::fs::{
            AtFlags, FileType, FlockOperation, Mode, OFlags, flock, fstat, openat, statat, unlinkat,
        };
        use std::os::unix::ffi::OsStrExt;
        let parent_dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let Some(leaf_os) = path.file_name() else {
            return;
        };
        let Ok(cleaf) = std::ffi::CString::new(leaf_os.as_bytes()) else {
            return;
        };
        let Ok(parent_fd) = openat(
            rustix::fs::CWD,
            parent_dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return;
        };
        if let Ok(pre_st) = statat(&parent_fd, &cleaf, AtFlags::SYMLINK_NOFOLLOW) {
            let pre_id = crate::store::unix_file_id_from_stat(&pre_st);
            if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile
                || crate::store::is_active_process_lock_inode(pre_id)
            {
                return;
            }
        }
        let Ok(target_fd) = openat(
            &parent_fd,
            &cleaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return;
        };
        let Ok(fst) = fstat(&target_fd) else {
            return;
        };
        let target_id = crate::store::unix_file_id_from_stat(&fst);
        let Ok(mut target_file) =
            crate::store::park_fd_if_active_process_lock_inode(target_id, target_fd.into())
        else {
            return;
        };
        #[allow(clippy::unnecessary_cast)]
        let fnlink = fst.st_nlink as u64;
        if FileType::from_raw_mode(fst.st_mode) != FileType::RegularFile || fnlink != 1 {
            return;
        }
        if flock(&target_file, FlockOperation::NonBlockingLockExclusive).is_err() {
            return;
        }
        if fst.st_size >= 8 {
            use std::io::Read as _;
            let mut magic = [0u8; 8];
            if target_file.read_exact(&mut magic).is_err() || &magic == b"EDBCODE1" {
                return;
            }
        }
        let Ok(st) = statat(&parent_fd, &cleaf, AtFlags::SYMLINK_NOFOLLOW) else {
            return;
        };
        #[allow(clippy::unnecessary_cast)]
        let nlink = st.st_nlink as u64;
        if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
            && crate::store::unix_file_id_from_stat(&st) == target_id
            && nlink == 1
        {
            let _ = unlinkat(&parent_fd, &cleaf, AtFlags::empty());
        }
        drop(target_file);
    }
    #[cfg(not(unix))]
    let _ = std::fs::remove_file(path);
}

fn cleanup_stale_staging_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && (crate::is_ethrexdb_staging_or_sidecar_filename(s)
                || crate::is_ethrexdb_hotpages_temp_filename(s)
                || s == "ethrexdb.dat.sflt.tmp")
        {
            safe_unlink_exclusive_regular_file(&entry.path());
        }
    }
}

fn fsync_file_and_parent(file_path: &Path, parent_dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        let (f, _) = open_regular_nofollow_lock_safe(file_path, false, false, "file for fsync")?;
        f.sync_all()
            .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", file_path.display())))?;
        std::fs::File::open(parent_dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| StoreError::Custom(format!("fsync dir {}: {e}", parent_dir.display())))?;
    }
    #[cfg(not(unix))]
    {
        // Windows `FlushFileBuffers` requires `GENERIC_WRITE` on the file handle and does not
        // support `File::open(dir).sync_all()`.
        let _ = parent_dir;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(file_path)
            .and_then(|f| f.sync_all())
            .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", file_path.display())))?;
    }
    Ok(())
}

/// Safely compute the `io_uring` worker pool size for bulk load & post-verify (`4..=16`) without
/// ever panicking when `ETHREXDB_WORKERS` is configured outside `4..=16` (e.g., `0`, `1`, or `32`).
#[inline]
fn compute_bulk_io_workers(configured_workers: usize) -> usize {
    let min_workers = configured_workers.clamp(4, 16);
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(min_workers)
        .clamp(min_workers, 16)
}

fn open_existing_database_with_effective_mode(
    state_path: &Path,
    cfg: Config,
    io_mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
) -> Result<(Arc<Database>, EthrexDbIoMode), StoreError> {
    let (page_store, effective_mode) = open_page_store_with_params(
        state_path,
        PageStoreOpenMode::OpenExisting,
        io_mode,
        queue_depth,
        workers,
    )?;
    Ok((
        Arc::new(Database::open(page_store, cfg).map_err(map_db_err)?),
        effective_mode,
    ))
}

fn open_existing_database_with_mode(
    state_path: &Path,
    cfg: Config,
    io_mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
) -> Result<Arc<Database>, StoreError> {
    open_existing_database_with_effective_mode(state_path, cfg, io_mode, queue_depth, workers)
        .map(|(db, _)| db)
}

/// Retained pre-pivot live database handle and its conservative `sealed_rollback_floor` while
/// a staged pivot installation is pending RocksDB canonical publication.
///
/// Only populated when `.prev` was created by hard-linking `ethrexdb.dat` (so `store`'s open
/// file descriptor references the exact restored inode on rollback, never an unlinked file).
struct PendingPrevStore {
    store: Arc<EthrexStateStore>,
    sealed_rollback_floor: u64,
    state_inode: Option<(u64, u64)>,
}

/// Coordinates periodic background hot-page hint saves against authoritative shutdown publication
/// and database-generation swaps (pivot activation / rollback).
///
/// - `signal_shutdown()`, `begin_swap()`, and `end_swap()` are 100% lock-free (`SeqCst` atomics),
///   so neither `flush_for_shutdown()` Step 1 nor pivot/rollback `swap_lock` critical sections
///   ever block on background hot-page I/O or delay canonical database durability.
/// - `try_enter()` uses non-blocking `try_lock()` and checks `shutdown` + `swap_epoch` while
///   holding the lock (with a `SeqCst` fence before unlocking on entry), returning `None`
///   immediately without any blocking lock acquisition when busy, shutting down, or swapping.
/// - `swap_epoch` uses seqlock parity (even = steady, odd = swap in progress): periodic saves
///   verify an identical even `swap_epoch` before and after loading `state_store()` and on every
///   chunk yield so they can never capture a new epoch with an old database handle.
/// - `wait_until_quiescent()` runs strictly AFTER canonical database durability in
///   `flush_for_shutdown()` to enforce periodic-save quiescence before authoritative shutdown
///   hot-page publication.
struct HotPagesPeriodicGate {
    shutdown: AtomicBool,
    swap_epoch: AtomicU64,
    active: Mutex<usize>,
    idle: Condvar,
}

impl HotPagesPeriodicGate {
    fn new() -> Self {
        Self {
            shutdown: AtomicBool::new(false),
            swap_epoch: AtomicU64::new(0),
            active: Mutex::new(0),
            idle: Condvar::new(),
        }
    }

    #[inline]
    fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    #[inline]
    fn swap_epoch(&self) -> u64 {
        self.swap_epoch.load(Ordering::SeqCst)
    }

    /// Marks the start of a `state_store` swap (lock-free, odd epoch). Must be paired with
    /// [`Self::end_swap`] after the swap completes.
    #[inline]
    fn begin_swap(&self) -> HotPagesSwapGuard<'_> {
        let prev = self.swap_epoch.fetch_add(1, Ordering::SeqCst);
        debug_assert_eq!(prev & 1, 0, "nested state_store swaps must be serialized");
        HotPagesSwapGuard { gate: self }
    }

    fn try_enter(&self) -> Option<(HotPagesPeriodicGuard<'_>, u64)> {
        if self.shutdown.load(Ordering::SeqCst) {
            return None;
        }
        let epoch0 = self.swap_epoch.load(Ordering::SeqCst);
        if (epoch0 & 1) == 1 {
            return None;
        }
        let mut active = match self.active.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        if *active > 0 || self.shutdown.load(Ordering::SeqCst) {
            return None;
        }
        let epoch1 = self.swap_epoch.load(Ordering::SeqCst);
        if (epoch1 & 1) == 1 {
            return None;
        }
        *active = 1;
        // SeqCst fence while STILL holding `active` (strictly non-blocking even on raced shutdown):
        // paired with `signal_shutdown()` (`SeqCst` store) followed by `wait_until_quiescent()`
        // (`active.lock()`). If shutdown raced, reset `*active = 0` before dropping the lock.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.shutdown.load(Ordering::SeqCst) || self.swap_epoch.load(Ordering::SeqCst) != epoch1
        {
            *active = 0;
            return None;
        }
        drop(active);
        Some((HotPagesPeriodicGuard { gate: self }, epoch1))
    }

    #[inline]
    fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    fn wait_until_quiescent(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        while *active > 0 {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            if rem.is_zero() {
                return false;
            }
            let (next_active, wait_res) = self
                .idle
                .wait_timeout(active, rem)
                .unwrap_or_else(|e| e.into_inner());
            active = next_active;
            if wait_res.timed_out() && *active > 0 {
                return false;
            }
        }
        true
    }
}

struct HotPagesSwapGuard<'a> {
    gate: &'a HotPagesPeriodicGate,
}

impl Drop for HotPagesSwapGuard<'_> {
    fn drop(&mut self) {
        let prev = self.gate.swap_epoch.fetch_add(1, Ordering::SeqCst);
        debug_assert_eq!(
            prev & 1,
            1,
            "end_swap must transition from odd to even epoch"
        );
    }
}

struct HotPagesPeriodicGuard<'a> {
    gate: &'a HotPagesPeriodicGate,
}

impl Drop for HotPagesPeriodicGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.gate.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        if *active == 0 {
            self.gate.idle.notify_all();
        }
    }
}

static NEXT_HYBRID_BACKEND_ID: AtomicU64 = AtomicU64::new(1);

pub struct EthrexDbHybridBackend<H: ChainHistoryStore = RocksDbChainHistory> {
    backend_instance_id: u64,
    dir: PathBuf,
    /// Opaque per-instance ownership token verified before finalizing a [`EthrexDbShardedBulkSession`]
    /// or activating a [`StagedEthrexDbPivot`] so cross-backend handoffs fail closed.
    instance_token: Arc<()>,
    /// Pinned operational datadir path retained for the full backend lifetime (`/proc/self/fd/<fd>`
    /// on Linux when verified against `locked_dir_identity`, otherwise `dir` paired with
    /// `verified_op_dir()` identity re-checks).
    op_dir: PathBuf,
    #[cfg(unix)]
    locked_dir_identity: Option<(u64, u64)>,
    #[cfg(unix)]
    used_proc_fd: bool,
    /// Exact `(dev, ino)` of the active `ethrexdb.dat` backing `state_store`, updated atomically
    /// with `state_store` swaps and verified before pivot backup creation and rollback reuse.
    #[cfg(unix)]
    active_state_inode: Mutex<Option<(u64, u64)>>,
    /// Dropped strictly BEFORE `history` so EthrexDB state and `CodeSlab` finish closing while
    /// `history` still holds the exclusive datadir lock and pinned datadir descriptor.
    state_store: ArcSwap<EthrexStateStore>,
    history: Arc<H>,
    /// Strict global lock hierarchy (never acquire out of order):
    /// `fcu_lock` (async) -> `fcu_commit_lock` (async) -> `swap_lock` -> `ckpt_lock` ->
    /// `v2_branch_lock` -> `pub_fence` -> `code_slab_write_lock` -> `in_flight_ckpt_target` (leaf).
    swap_lock: Mutex<()>,
    pub_fence: Arc<PublicationFence>,
    base_cfg: Config,
    io_mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
    code_slab_enabled: bool,
    code_slab_path: Option<PathBuf>,
    /// Operational path of the attached `CodeSlab` (`op_dir/ethrexdb.code` when managed, else the
    /// configured external path), verified against `code_slab_ro_file` at every durability barrier.
    code_slab_op_path: Option<PathBuf>,
    /// Read-only descriptor pinned to the exact attached `CodeSlab` inode at open time so
    /// checkpoint copies verify source identity and read from the attached generation.
    code_slab_ro_file: Option<Arc<std::fs::File>>,
    /// Synchronizes `CodeSlab::put_batch` writers (shared read lock) against durability barriers
    /// (`flush_code_slab` + `slab.stats()` + floor persistence) and checkpoint copy/verification
    /// (exclusive write lock) so persisted floors NEVER advance ahead of flushed/copied bytes.
    code_slab_write_lock: Arc<std::sync::RwLock<()>>,
    /// Highest `(data_bytes, num_codes)` durability floor durably synced in `history`
    /// (`MISC_VALUES`) after `flush_code_slab()` + `history.sync_wal()`/`flush()`. Updated ONLY
    /// after history durability succeeds so failed syncs are always retried.
    persisted_code_slab_floor: Mutex<(u64, u64, [u8; 32])>,
    /// Highest `(data_bytes, num_codes, prefix_digest)` extent confirmed fsynced to `ethrexdb.code`
    /// via a completed `flush_code_slab()`. Updated ONLY after `flush_code_slab()` + identity/extent
    /// verification succeeds, so a failed slab flush after `put_batch()` can NEVER contaminate a
    /// subsequent history-only commit's persisted floor!
    confirmed_flushed_code_slab: Arc<Mutex<(u64, u64, [u8; 32])>>,
    commit_seq: Arc<AtomicU64>,
    /// Serializes explicit synchronous `checkpoint_through` calls so `in_flight_ckpt_floor`
    /// and `in_flight_ckpt_target` always reflect the single active checkpoint target and reset
    /// cleanly on error.
    ckpt_lock: Mutex<()>,
    /// Shared Format v2 branch-mutation and canonical-publication lock. Serializes execution,
    /// reconciliation, rollback, FCU canonical RocksDB commits, and checkpoint target selection.
    v2_branch_lock: Mutex<()>,
    /// Target block number of the currently in-flight `checkpoint_through` (0 when idle).
    /// Combined with `durable_head().block.number` and `sealed_rollback_floor`, this keeps
    /// `inline_merkle_v2_can_extend_block` and `inline_merkle_v2_rollback_floor` exact during
    /// and after failed checkpoints.
    in_flight_ckpt_floor: AtomicU64,
    /// Conservative monotonic floor latched whenever `checkpoint_through(target)` returns an
    /// error after EthrexDB's internal `seal_through` may have already sealed the ring prefix.
    /// Reset only when a new database is swapped in via bulk load.
    sealed_rollback_floor: AtomicU64,
    /// Exact `(block_number, block_hash)` target of the currently in-flight `checkpoint_through`.
    /// Leaf lock: never acquire any other lock while holding `in_flight_ckpt_target`.
    in_flight_ckpt_target: Mutex<Option<(u64, ethrex_common::H256)>>,
    /// Retained pre-pivot `Arc<EthrexStateStore>` + `sealed_rollback_floor` while a hard-linked
    /// staged pivot installation is pending RocksDB canonical publication.
    /// Leaf lock: never acquire any other lock while holding `pending_prev_store`.
    pending_prev_store: Mutex<Option<PendingPrevStore>>,
    ira_pins: Arc<IraPinMetrics>,
    ira_cold_recommended: Arc<std::sync::atomic::AtomicBool>,
    ira_prev_cache_misses: Arc<AtomicU64>,
    ira_buffered_slow_point_reads: Arc<AtomicU64>,
    ira_buffered_prep_us: Arc<AtomicU64>,
    /// Test-only runtime overrides (0 = default, 1 = force off, 2 = force on).
    ira_enabled_override: std::sync::atomic::AtomicU8,
    ira_recommended_override: std::sync::atomic::AtomicU8,
    auto_sflt: Arc<AutoSfltCoordinator>,
    lidx_enabled: bool,
    /// Immutable flag set strictly `true` by [`Self::open_read_only`] so every mutating,
    /// staging, bulk-load, pivot-activation, rollback, checkpoint, flush, and sidecar-save entry
    /// point fails closed unconditionally even if called directly outside `ReadOnlyBackend`.
    read_only: bool,
    /// Lock-free cached `S3FifoPageCache::capacity_frames` of the active `state_store`, updated
    /// on open and on every `state_store` swap so periodic and shutdown hot-page hint saves never
    /// acquire shard read locks via `db.cache_stats()`.
    page_cache_capacity_frames: AtomicUsize,
    hot_pages_periodic: HotPagesPeriodicGate,
    /// Optional datadir lock guard retained on both writable (`LOCK_EX`) and read-only (`LOCK_SH`)
    /// backends. Declared LAST so `history` and `state_store` close BEFORE the OS lock is
    /// released, and propagated to escaping read views, read-only handles, and staging sessions.
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl<H: ChainHistoryStore> Drop for EthrexDbHybridBackend<H> {
    fn drop(&mut self) {
        self.hot_pages_periodic.signal_shutdown();
        self.auto_sflt.join_after_shutdown();
    }
}

impl<H: ChainHistoryStore> fmt::Debug for EthrexDbHybridBackend<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let store = self.state_store();
        f.debug_struct("EthrexDbHybridBackend")
            .field("format_major", &store.database().format_major())
            .field("head", &store.database().head_block())
            .field("durable", &store.database().durable_head())
            .finish()
    }
}

/// Cgroup-aware default `ETHREXDB_CACHE_BYTES` budget for `EthrexDbHybridBackend`, reclaiming
/// `ethrexdb#22`'s exact-4 KiB 128 KiB page-frame slab savings (`-24.6%` jemalloc overhead vs
/// pre-slab `Arc<AlignedPage>` 5,120 B size class) on `> 32 GiB` hosts while keeping `<= 32 GiB`
/// `SIGMA` strictly locked at `4 GiB` for OOM safety (`<= 8 GiB` total RSS):
/// - `<= 32 GiB` (e.g. 32 GiB SIGMA): `(mem / 4).clamp(128 MiB, 4 GiB)` — locked at `4 GiB`
/// - `32 GiB < mem < 48 GiB`: `7 GiB`
/// - `48 GiB <= mem < 112 GiB` (e.g. 64 GiB UTILITY k3s pods & 96 GiB hosts): `20 GiB`
///   (reclaiming the ~3.8 GiB freed by exact-4 KiB slabs on 64 GiB pods)
/// - `>= 112 GiB` (nominal 128 GiB bare-metal hosts — accounts for Linux `MemTotal` ~117–126 GiB
///   after BIOS/kernel reservations as well as explicit 128 GiB cgroup limits): `30 GiB`
/// - Unknown (`None`, non-Linux): `4 GiB`
pub fn default_ethrexdb_cache_bytes_for(memory_limit: Option<usize>) -> usize {
    const MIB: usize = 1024 * 1024;
    const GIB: usize = 1024 * MIB;
    match memory_limit {
        Some(mem) if mem <= 32 * GIB => (mem / 4).clamp(128 * MIB, 4 * GIB),
        Some(mem) if mem < 48 * GIB => 7 * GIB,
        Some(mem) if mem < 112 * GIB => 20 * GIB,
        Some(_) => 30 * GIB,
        None => 4 * GIB,
    }
}

/// Default EthrexDB unsealed ring capacity (rollback window is `DEFAULT_RING_CAPACITY - 1` blocks).
const DEFAULT_RING_CAPACITY: usize = 256;
/// Default maximum pending sealed overlays queued for compaction/persistence.
const DEFAULT_MAX_PENDING_SEALED: usize = 64;
/// Default CodeSlab in-memory bytecode cache budget (64 MiB).
const DEFAULT_CODE_SLAB_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Default speculative per-contract storage-root submissions per block in v2 sessions.
const DEFAULT_V2_MAX_SPEC_SUBMITS: u32 = 4;
/// Default speculative per-account state-trie submissions per block in v2 sessions.
const DEFAULT_V2_MAX_ACCT_SUBMITS: u32 = 8;
/// Maximum fast-CPU count for which buffered `io_uring` (`AutoUringBuffered` /
/// `UringBufferedExplicit`) enables adaptive `ira_cold_recommended` admission. On constrained
/// hosts (e.g. 6-core SIGMA), Wave-1 has too few Rayon workers to saturate NVMe queue depth
/// without `ira-feeder`; on wider hosts (`> 8` CPUs, e.g. 16-core UTILITY), Wave-1 already
/// saturates buffered `io_uring` and `ira-feeder` adds lock/wave overhead. `Posix` has no
/// `io_uring` batching so it stays disabled.
const BUFFERED_URING_IRA_MAX_FAST_CPUS: usize = 8;
/// Minimum per-block EthrexDB `S3FifoPageCache` misses required for IRA cold admission.
const IRA_COLD_MIN_CACHE_MISSES: u64 = 128;
/// Thread-local 1-in-8 point-read sampling mask for constrained-CPU buffered `io_uring` views
/// (zero cross-core atomics on warm OS-page-cached blocks).
const BUFFERED_POINT_SAMPLE_MASK: u32 = 7;
const BUFFERED_POINT_SAMPLE_WEIGHT: u64 = (BUFFERED_POINT_SAMPLE_MASK as u64) + 1;
/// Single-key backing-store latency threshold (60 us) distinguishing physical NVMe reads
/// (60-250 us for 1-hop `.lidx` 4 KiB pages) from warm Linux OS page-cache hits (1-20 us).
const BUFFERED_NVME_POINT_READ_NANOS: u128 = 60_000;
/// Weighted slow point reads (`>= 60 us`) required to ENTER `ira_cold_recommended` under
/// buffered `io_uring` (8 sampled slow reads = ~64 cold NVMe point reads in one block).
const IRA_BUFFERED_ENTER_SLOW_POINT_READS: u64 = 64;
/// Hysteresis thresholds to STAY in `ira_cold_recommended` once active under buffered `io_uring`:
/// either `>= 32` weighted slow point reads OR `>= 8 ms` of cumulative IRA batch prep I/O time
/// (warm OS-cached blocks stay `< 4.5 ms`; cold NVMe blocks average `~19.6 ms`).
const IRA_BUFFERED_STAY_SLOW_POINT_READS: u64 = 32;
const IRA_BUFFERED_STAY_PREP_US: u64 = 8_000;

thread_local! {
    static BUFFERED_POINT_SAMPLE_CTR: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[inline]
fn ira_cold_admission_eligible_for(io_mode: EthrexDbIoMode, fast_cpus: usize) -> bool {
    match io_mode {
        EthrexDbIoMode::UringDirect => true,
        EthrexDbIoMode::AutoUringBuffered | EthrexDbIoMode::UringBufferedExplicit => {
            fast_cpus <= BUFFERED_URING_IRA_MAX_FAST_CPUS
        }
        EthrexDbIoMode::Posix => false,
    }
}

#[inline]
fn next_ira_cold_recommended(
    io_mode: EthrexDbIoMode,
    fast_cpus: usize,
    currently_recommended: bool,
    delta_misses: u64,
    buffered_slow_point_reads: u64,
    buffered_prep_us: u64,
) -> bool {
    if !ira_cold_admission_eligible_for(io_mode, fast_cpus)
        || delta_misses < IRA_COLD_MIN_CACHE_MISSES
    {
        return false;
    }
    if matches!(io_mode, EthrexDbIoMode::UringDirect) {
        return true;
    }
    if currently_recommended {
        buffered_slow_point_reads >= IRA_BUFFERED_STAY_SLOW_POINT_READS
            || buffered_prep_us >= IRA_BUFFERED_STAY_PREP_US
    } else {
        buffered_slow_point_reads >= IRA_BUFFERED_ENTER_SLOW_POINT_READS
    }
}

/// Opt-in 100% pure-Rust EthrexDB backend pairing EthrexDB v6 live state & `CodeSlab` with
/// [`crate::backend::pure_rust_history::EthrexDbChainHistory`] (zero RocksDB files or C++ calls).
///
/// The default [`EthrexDbHybridBackend`] continues to use `RocksDbChainHistory` in Stage 2b so
/// existing production/Labs datadirs keep the RocksDB sidecar layout until Stage 3 cutover (while
/// sharing the generic `CodeSlab` durability-floor metadata and validation hardening).
pub type EthrexDbPureRustBackend =
    EthrexDbHybridBackend<crate::backend::pure_rust_history::EthrexDbChainHistory>;

impl EthrexDbPureRustBackend {
    pub fn open_pure_rust(
        path: impl AsRef<Path>,
        block_cache_size: usize,
    ) -> Result<Self, StoreError> {
        Self::open_pure_rust_with_config(
            path,
            block_cache_size,
            &crate::store::EthrexDbConfig::default(),
        )
    }

    pub fn open_pure_rust_with_config(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        Self::open_with_history_and_config(path, block_cache_size, ethrexdb_cfg)
    }
}

impl EthrexDbHybridBackend<RocksDbChainHistory> {
    /// Opens an existing EthrexDB hybrid datadir strictly read-only (`O_RDONLY` +
    /// `flock(LOCK_SH | LOCK_NB)` on `ethrexdb.dat` and `ethrexdb.code`, plus
    /// `RocksDbChainHistory::open_read_only`).
    ///
    /// Multiple processes can mount the same datadir concurrently with zero copies while failing
    /// closed immediately if a live writer holds `LOCK_EX`. Zero bytes are ever written to disk.
    pub fn open_read_only(
        path: impl AsRef<Path>,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        let dir = path.as_ref().to_path_buf();
        let datadir_lock: Arc<dyn std::any::Any + Send + Sync> =
            Arc::new(crate::store::ReadOnlyDatadirLock::try_acquire_shared(&dir)?);
        let state_path = dir.join(ETHREXDB_STATE_FILENAME);
        if !path_try_exists(&state_path, "stat ethrexdb state file")? {
            return Err(StoreError::Custom(format!(
                "ethrexdb state file missing at {}",
                state_path.display()
            )));
        }
        let manifest_path = pivot_manifest_path(&dir);
        if path_try_exists(&manifest_path, "stat pivot installation manifest")? {
            return Err(StoreError::Custom(format!(
                "datadir {} has an unresolved snap-sync pivot installation manifest ({}); start and cleanly shut down the node to complete recovery before mounting read-only",
                dir.display(),
                manifest_path.display()
            )));
        }

        let history = Arc::new(RocksDbChainHistory::open_read_only(&dir)?);
        let requested_io_mode = EthrexDbIoMode::from_env_and_config(ethrexdb_cfg)?;
        let (queue_depth, workers) = resolve_uring_params(ethrexdb_cfg.workers);

        let state_cache_bytes = ethrexdb_cfg.cache_bytes.unwrap_or(512 * 1024 * 1024);
        let cfg = Config::default()
            .cache_bytes(state_cache_bytes)
            .pin_upper_branches(true)
            .ring_capacity(DEFAULT_RING_CAPACITY)
            .overlay_budget_bytes(1024 * 1024 * 1024)
            .checkpoint_lag(DEFAULT_RING_CAPACITY.saturating_sub(1))
            .max_pending_sealed(DEFAULT_MAX_PENDING_SEALED)
            .async_checkpoint(false)
            .auto_checkpoint(false)
            .disable_storage_row_cache()
            .preallocate_page_frames(false);

        let (page_store, io_mode): (Arc<dyn PageStore>, EthrexDbIoMode) = {
            #[cfg(target_os = "linux")]
            {
                if !matches!(requested_io_mode, EthrexDbIoMode::Posix) {
                    let direct_io = matches!(requested_io_mode, EthrexDbIoMode::UringDirect);
                    match retry_on_transient_flock(|| {
                        IoUringDirectStore::open_read_only_shared_lock(
                            &state_path,
                            queue_depth,
                            workers,
                            direct_io,
                        )
                    }) {
                        Ok(s) => (
                            Arc::new(s) as Arc<dyn PageStore>,
                            if direct_io {
                                EthrexDbIoMode::UringDirect
                            } else {
                                EthrexDbIoMode::AutoUringBuffered
                            },
                        ),
                        Err(IoError::FileLocked) => {
                            return Err(StoreError::Custom(format!(
                                "ethrexdb state file {} is exclusively locked by a live writer (LOCK_EX); stop the writer or fork via --fork-url",
                                state_path.display()
                            )));
                        }
                        Err(_) if requested_io_mode.allows_posix_fallback() => {
                            let s = retry_on_transient_flock(|| {
                                PosixFileStore::open_read_only_shared_lock(&state_path)
                            })
                            .map_err(|e| {
                                StoreError::Custom(format!(
                                    "open {} read-only with LOCK_SH: {e}",
                                    state_path.display()
                                ))
                            })?;
                            (Arc::new(s) as Arc<dyn PageStore>, EthrexDbIoMode::Posix)
                        }
                        Err(e) => {
                            return Err(StoreError::Custom(format!(
                                "open {} read-only io_uring with LOCK_SH: {e}",
                                state_path.display()
                            )));
                        }
                    }
                } else {
                    let s = retry_on_transient_flock(|| {
                        PosixFileStore::open_read_only_shared_lock(&state_path)
                    })
                    .map_err(|e| {
                        StoreError::Custom(format!(
                            "open {} read-only with LOCK_SH: {e}",
                            state_path.display()
                        ))
                    })?;
                    (Arc::new(s) as Arc<dyn PageStore>, EthrexDbIoMode::Posix)
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let s = retry_on_transient_flock(|| {
                    PosixFileStore::open_read_only_shared_lock(&state_path)
                })
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "open {} read-only with LOCK_SH: {e}",
                        state_path.display()
                    ))
                })?;
                (Arc::new(s) as Arc<dyn PageStore>, EthrexDbIoMode::Posix)
            }
        };

        let db = Arc::new(Database::open_read_only(page_store, cfg).map_err(map_db_err)?);
        let state_store = Arc::new(EthrexStateStore::new(db));

        let lidx_enabled = auto_lidx_enabled_with_config(ethrexdb_cfg.lidx);
        if !lidx_enabled {
            state_store.database().clear_leaf_directory();
        }

        let sflt_loaded = try_load_bound_storage_filter(
            state_store.database(),
            &state_path,
            ethrexdb_cfg.sflt_path.as_deref(),
        );

        let managed_code_path = dir.join(ETHREXDB_CODE_FILENAME);
        let normalize_slab_path = |p: PathBuf| -> Result<PathBuf, StoreError> {
            if p.is_absolute() {
                Ok(p)
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&p))
                    .map_err(|err| {
                        StoreError::Custom(format!(
                            "failed to resolve relative CodeSlab path {}: {err}",
                            p.display()
                        ))
                    })
            }
        };
        let persisted_code_slab: Option<(PathBuf, bool)> = history
            .begin_read()?
            .get(MISC_VALUES, CODE_SLAB_PATH_META_KEY)?
            .map(|raw| -> Result<(PathBuf, bool), StoreError> {
                let s = String::from_utf8(raw).map_err(|err| {
                    StoreError::Custom(format!("invalid UTF-8 in persisted CodeSlab path: {err}"))
                })?;
                if s == CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL {
                    Ok((managed_code_path.clone(), true))
                } else if s == MANAGED_CODE_SLAB_SENTINEL {
                    Ok((managed_code_path.clone(), false))
                } else if s.trim().is_empty() {
                    Err(StoreError::Custom(
                        "persisted CodeSlab path metadata is empty or whitespace-only".to_string(),
                    ))
                } else {
                    Ok((PathBuf::from(s), false))
                }
            })
            .transpose()?;
        let code_slab_env = std::env::var("ETHREXDB_CODE_SLAB")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ethrexdb_cfg
                    .code_slab
                    .map(|b| if b { "1" } else { "0" }.to_string())
            });
        let env_code_slab_path_raw = std::env::var("ETHREXDB_CODE_SLAB_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ethrexdb_cfg
                    .code_slab_path
                    .as_deref()
                    .and_then(|p| p.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            });
        let env_code_slab_path = env_code_slab_path_raw
            .filter(|v| !v.trim().is_empty())
            .map(|v| normalize_slab_path(PathBuf::from(v)))
            .transpose()?;
        let parsed_code_slab = parse_code_slab_env(code_slab_env.as_deref())?;
        let explicit_disable_code_slab = parsed_code_slab == Some(false);

        let is_persisted_code_slab = persisted_code_slab.is_some();
        let resolved_code_path = if let Some((ref persisted, is_checkpoint_managed)) =
            persisted_code_slab
        {
            if explicit_disable_code_slab {
                return Err(StoreError::Custom(format!(
                    "refusing to disable EthrexDB CodeSlab on read-only mount while datadir metadata binds persisted slab {} (would hide persisted bytecodes)",
                    persisted.display()
                )));
            }
            if !is_checkpoint_managed
                && let Some(ref requested) = env_code_slab_path
                && requested != persisted
            {
                return Err(StoreError::Custom(format!(
                    "refusing to switch ETHREXDB_CODE_SLAB_PATH on read-only mount from persisted {} to {} (would hide persisted bytecodes)",
                    persisted.display(),
                    requested.display()
                )));
            }
            let meta = std::fs::metadata(persisted).map_err(|err| {
                StoreError::Custom(format!(
                    "persisted EthrexDB CodeSlab {} is missing or unreadable on disk ({err}); refusing read-only mount with hidden bytecodes",
                    persisted.display()
                ))
            })?;
            if meta.len() == 0 {
                return Err(StoreError::Custom(format!(
                    "persisted EthrexDB CodeSlab {} is empty/truncated (0 bytes); refusing read-only mount with hidden bytecodes",
                    persisted.display()
                )));
            }
            Some(persisted.clone())
        } else {
            let candidate = env_code_slab_path.unwrap_or_else(|| managed_code_path.clone());
            let non_empty = match std::fs::metadata(&candidate) {
                Ok(meta) => meta.len() > 0,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(err) => {
                    return Err(StoreError::Custom(format!(
                        "failed to stat code slab {}: {err}",
                        candidate.display()
                    )));
                }
            };
            if explicit_disable_code_slab && non_empty {
                return Err(StoreError::Custom(format!(
                    "refusing to disable EthrexDB CodeSlab on read-only mount while non-empty {} exists on disk (would hide persisted bytecodes)",
                    candidate.display()
                )));
            }
            if non_empty { Some(candidate) } else { None }
        };

        let mut code_slab_enabled = false;
        let mut code_slab_path = None;
        if let Some(slab_path) = resolved_code_path {
            let stats = state_store
                .attach_code_slab_read_only(&slab_path, DEFAULT_CODE_SLAB_CACHE_BYTES)
                .map_err(map_db_err)?;
            if stats.truncated_tail_bytes > 0 {
                return Err(StoreError::Custom(format!(
                    "EthrexDB CodeSlab {} has {} truncated tail bytes (persisted={}); start and cleanly shut down the node to recover before mounting read-only",
                    slab_path.display(),
                    stats.truncated_tail_bytes,
                    is_persisted_code_slab
                )));
            }
            code_slab_enabled = true;
            code_slab_path = Some(slab_path);
        }

        let head = state_store.database().head_block();
        let page_cache_capacity_frames = state_store.database().cache_stats().capacity_frames;
        let pub_fence = Arc::new(PublicationFence::new());
        let auto_sflt = Arc::new(AutoSfltCoordinator::new(
            Arc::clone(&pub_fence),
            AutoSfltConfig {
                enabled: false,
                budget_bytes: 0,
                trigger_blocks: u64::MAX,
                max_workers: 0,
            },
            sflt_loaded,
        ));

        info!(
            path = %state_path.display(),
            format_major = state_store.database().format_major(),
            io_backend = io_mode.as_str(),
            code_slab_attached = code_slab_enabled,
            head_block = head.number,
            head_state_root = %head.state_root,
            "Opened EthrexDbHybridBackend strictly read-only (LOCK_SH)"
        );

        Ok(Self {
            backend_instance_id: NEXT_HYBRID_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            op_dir: dir.clone(),
            #[cfg(unix)]
            locked_dir_identity: None,
            #[cfg(unix)]
            used_proc_fd: false,
            #[cfg(unix)]
            active_state_inode: Mutex::new(None),
            dir,
            instance_token: Arc::new(()),
            history,
            state_store: ArcSwap::new(state_store),
            swap_lock: Mutex::new(()),
            pub_fence,
            base_cfg: cfg,
            io_mode,
            queue_depth,
            workers,
            code_slab_enabled,
            code_slab_op_path: code_slab_path.clone(),
            code_slab_ro_file: None,
            code_slab_write_lock: Arc::new(std::sync::RwLock::new(())),
            persisted_code_slab_floor: Mutex::new((0, 0, [0u8; 32])),
            confirmed_flushed_code_slab: Arc::new(Mutex::new((0, 0, [0u8; 32]))),
            code_slab_path,
            commit_seq: Arc::new(AtomicU64::new(head.number)),
            ckpt_lock: Mutex::new(()),
            v2_branch_lock: Mutex::new(()),
            in_flight_ckpt_floor: AtomicU64::new(0),
            sealed_rollback_floor: AtomicU64::new(0),
            in_flight_ckpt_target: Mutex::new(None),
            pending_prev_store: Mutex::new(None),
            ira_pins: Arc::new(IraPinMetrics::default()),
            ira_cold_recommended: Arc::new(std::sync::atomic::AtomicBool::new(matches!(
                io_mode,
                EthrexDbIoMode::UringDirect
            ))),
            ira_prev_cache_misses: Arc::new(AtomicU64::new(0)),
            ira_buffered_slow_point_reads: Arc::new(AtomicU64::new(0)),
            ira_buffered_prep_us: Arc::new(AtomicU64::new(0)),
            ira_enabled_override: std::sync::atomic::AtomicU8::new(0),
            ira_recommended_override: std::sync::atomic::AtomicU8::new(0),
            auto_sflt,
            lidx_enabled,
            read_only: true,
            page_cache_capacity_frames: AtomicUsize::new(page_cache_capacity_frames),
            hot_pages_periodic: HotPagesPeriodicGate::new(),
            _datadir_lock: Some(datadir_lock),
        })
    }

    pub fn open(path: impl AsRef<Path>, block_cache_size: usize) -> Result<Self, StoreError> {
        Self::open_with_config(
            path,
            block_cache_size,
            &crate::store::EthrexDbConfig::default(),
        )
    }

    pub fn open_with_config(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        Self::open_with_history_and_config(path, block_cache_size, ethrexdb_cfg)
    }

    #[cfg(test)]
    fn open_with_code_slab_env(
        path: &Path,
        block_cache_size: usize,
        code_slab_env: Option<String>,
        env_code_slab_path_raw: Option<String>,
    ) -> Result<Self, StoreError> {
        Self::open_with_history_and_code_slab_env(
            path,
            block_cache_size,
            code_slab_env,
            env_code_slab_path_raw,
            &crate::store::EthrexDbConfig::default(),
        )
    }
}

impl<H: ChainHistoryStore> EthrexDbHybridBackend<H> {
    /// Attaches a lifetime-scoped exclusive datadir lock guard to this writable backend and its
    /// underlying chain-history sidecar so `LOCK_EX` stays held until the backend, its sidecar,
    /// and all escaping handles have closed.
    pub(crate) fn set_exclusive_datadir_lock(
        &mut self,
        lock: Arc<dyn std::any::Any + Send + Sync>,
    ) {
        self.history.set_exclusive_datadir_lock(Arc::clone(&lock));
        self._datadir_lock = Some(lock);
    }

    #[inline]
    fn state_store(&self) -> Arc<EthrexStateStore> {
        self.state_store.load_full()
    }

    /// Accesses the plugged-in [`ChainHistoryStore`] archival sidecar (test-only to preserve
    /// hybrid routing encapsulation).
    #[cfg(test)]
    #[inline]
    pub(crate) fn history_store(&self) -> &H {
        &self.history
    }

    /// Snapshot of the currently attached 1-hop `.lidx` leaf directory (`None` if inactive).
    pub fn leaf_directory_stats(&self) -> Option<LeafDirStats> {
        self.state_store().database().leaf_directory_stats()
    }

    /// Snapshot of the currently attached `.sflt` storage slot filter (`None` if inactive).
    pub fn storage_filter_stats(&self) -> Option<StorageFilterStats> {
        self.state_store().database().storage_filter_stats()
    }

    /// Opens an `EthrexDbHybridBackend` paired with a [`ChainHistoryStore`] implementation
    /// opened exclusively against `path` via [`ChainHistoryStore::open_archival_sidecar`].
    ///
    /// Exclusive datadir ownership is enforced before any pivot crash recovery or staging
    /// cleanup runs on `path`.
    pub fn open_with_history(
        path: impl AsRef<Path>,
        block_cache_size: usize,
    ) -> Result<Self, StoreError> {
        Self::open_with_history_and_config(
            path,
            block_cache_size,
            &crate::store::EthrexDbConfig::default(),
        )
    }

    pub fn open_with_history_and_config(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        let code_slab_env = std::env::var("ETHREXDB_CODE_SLAB")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ethrexdb_cfg
                    .code_slab
                    .map(|b| if b { "1" } else { "0" }.to_string())
            });
        let env_code_slab_path_raw = std::env::var("ETHREXDB_CODE_SLAB_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ethrexdb_cfg
                    .code_slab_path
                    .as_deref()
                    .and_then(|p| p.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            });
        Self::open_with_history_and_code_slab_env(
            path.as_ref(),
            block_cache_size,
            code_slab_env,
            env_code_slab_path_raw,
            ethrexdb_cfg,
        )
    }

    fn open_with_history_and_code_slab_env(
        path: &Path,
        block_cache_size: usize,
        code_slab_env: Option<String>,
        env_code_slab_path_raw: Option<String>,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        let history_cold_cache = (block_cache_size / 8).clamp(8 * 1024 * 1024, 64 * 1024 * 1024);
        let history = Arc::new(H::open_archival_sidecar(path, history_cold_cache)?);
        Self::open_with_owned_history_and_code_slab_env(
            path,
            history,
            history_cold_cache,
            code_slab_env,
            env_code_slab_path_raw,
            ethrexdb_cfg,
        )
    }

    /// Internal constructor used once `history` already holds exclusive ownership of `path`
    /// (and by unit tests injecting an isolated temporary-dir test `ChainHistoryStore`).
    fn open_with_owned_history_and_code_slab_env(
        path: &Path,
        history: Arc<H>,
        history_cold_cache: usize,
        code_slab_env: Option<String>,
        env_code_slab_path_raw: Option<String>,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        let dir = path.to_path_buf();
        // Bind initialization I/O (pivot recovery, staging cleanup, `ethrexdb.dat`, and managed
        // `ethrexdb.code`) to the exact datadir inode locked by `history`:
        // - On Linux, use verified `/proc/self/fd/<dirfd>` when `history.pinned_datadir_fd()` is
        //   available (failing closed on identity mismatch).
        // - On non-Linux Unix (or `/proc`-less containers), verify `stat(dir) == fstat(dirfd)`
        //   before AND after initialization I/O.
        #[cfg(unix)]
        let (init_dir, locked_dir_identity, used_proc_fd): (
            PathBuf,
            Option<(u64, u64)>,
            bool,
        ) = if let Some(dir_fd) = history.pinned_datadir_fd() {
            let dstat = rustix::fs::fstat(dir_fd).map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat locked datadir {} during hybrid init: {e}",
                    dir.display()
                ))
            })?;
            let expected_id = crate::store::unix_file_id_from_stat(&dstat);
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                use std::os::unix::fs::MetadataExt;
                let proc_path = PathBuf::from(format!("/proc/self/fd/{}", dir_fd.as_raw_fd()));
                match std::fs::metadata(&proc_path) {
                    Ok(m) => {
                        if (m.dev(), m.ino()) != expected_id {
                            return Err(StoreError::Custom(format!(
                                "pinned datadir descriptor {} failed identity check during hybrid init",
                                proc_path.display()
                            )));
                        }
                        (proc_path, Some(expected_id), true)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let cur = std::fs::metadata(&dir).map_err(|se| {
                            StoreError::Custom(format!(
                                "failed stating datadir {} during hybrid init: {se}",
                                dir.display()
                            ))
                        })?;
                        if (cur.dev(), cur.ino()) != expected_id {
                            return Err(StoreError::Custom(format!(
                                "datadir {} changed identity after locking history sidecar",
                                dir.display()
                            )));
                        }
                        (dir.clone(), Some(expected_id), false)
                    }
                    Err(e) => {
                        return Err(StoreError::Custom(format!(
                            "failed verifying pinned datadir descriptor {} during hybrid init: {e}",
                            proc_path.display()
                        )));
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                use std::os::unix::fs::MetadataExt;
                let cur = std::fs::metadata(&dir).map_err(|se| {
                    StoreError::Custom(format!(
                        "failed stating datadir {} during hybrid init: {se}",
                        dir.display()
                    ))
                })?;
                if (cur.dev(), cur.ino()) != expected_id {
                    return Err(StoreError::Custom(format!(
                        "datadir {} changed identity after locking history sidecar",
                        dir.display()
                    )));
                }
                (dir.clone(), Some(expected_id), false)
            }
        } else {
            (dir.clone(), None, false)
        };
        #[cfg(not(unix))]
        let init_dir = dir.clone();

        history.drop_obsolete_cfs(&init_dir);
        // Safe to recover any incomplete pivot installation and remove leftover staging files
        // strictly inside the locked `init_dir`.
        recover_incomplete_pivot_installation(&init_dir, &*history)?;
        cleanup_stale_staging_files(&init_dir);

        // Cap default EthrexDB page cache from cgroup/host RAM so 32 GiB SIGMA nodes stay around
        // ~8-10 GiB total RSS instead of inheriting RocksDB's 8.5-12 GiB default block cache.
        let detected_mem = crate::store::detected_memory_limit_bytes();
        let default_cache_bytes = default_ethrexdb_cache_bytes_for(detected_mem);
        let state_cache_bytes = env_usize("ETHREXDB_CACHE_BYTES")
            .or(ethrexdb_cfg.cache_bytes)
            .unwrap_or(default_cache_bytes);
        let ring_capacity = DEFAULT_RING_CAPACITY;
        let max_pending_sealed = DEFAULT_MAX_PENDING_SEALED;
        // Always run explicit checkpoints synchronously on the hybrid backend (`checkpoint_through`
        // is already offloaded to `spawn_blocking` by FCU) so `durable_head` and the internal
        // rollback floor never drift apart with hidden pending-sealed overlays.
        let async_ckpt = false;
        // Always disable automatic speculative checkpointing in the hybrid backend so EthrexDB's
        // durable base can NEVER advance ahead of RocksDB's durable canonical metadata/code or
        // bypass explicit CodeSlab + RocksDB WAL fsync barriers.
        let auto_ckpt = false;
        // Keep the unsealed rollback window at the full ring capacity (`ring_capacity - 1`) so
        // speculative execution never seals overlays early and FCU's checkpoint lag always stays
        // strictly below the speculative rollback window.
        let checkpoint_lag = ring_capacity.saturating_sub(1);
        // Keep `preallocate_page_frames` disabled so RSS grows lazily on demand and never triggers
        // startup OOM-kills on 32 GiB cgroup-constrained containers.
        let prealloc_frames = false;

        // Milestone 17: Ethrex `FlatStateCache` sits above `ethrexdb`, so `row_stor` had 0.00-0.08%
        // hit rate while consuming ~11% RAM. Disable `row_stor` (`Some(0)`) to eliminate 0%-hit
        // probes and return +11% RAM directly to `S3FifoPageCache`.
        let cfg = Config::default()
            .cache_bytes(state_cache_bytes)
            .pin_upper_branches(true)
            .ring_capacity(ring_capacity)
            .overlay_budget_bytes(1024 * 1024 * 1024)
            .checkpoint_lag(checkpoint_lag)
            .max_pending_sealed(max_pending_sealed)
            .async_checkpoint(async_ckpt)
            .auto_checkpoint(auto_ckpt)
            .disable_storage_row_cache()
            .preallocate_page_frames(prealloc_frames);

        let storage_row_cache_bytes = cfg.storage_row_cache_bytes;
        let (eff_page_bytes, eff_row_bytes, eff_og_bytes) = cfg.effective_cache_budgets();

        let (queue_depth, workers) = resolve_uring_params(ethrexdb_cfg.workers);

        let state_path = init_dir.join(ETHREXDB_STATE_FILENAME);
        let existed = match std::fs::symlink_metadata(&state_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(StoreError::Custom(format!(
                        "refusing non-regular or symlinked ethrexdb state file {}",
                        state_path.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() != 1 {
                        return Err(StoreError::Custom(format!(
                            "refusing hard-linked ethrexdb state file {} (nlink={})",
                            state_path.display(),
                            meta.nlink()
                        )));
                    }
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed stating ethrexdb state file {}: {e}",
                    state_path.display()
                )));
            }
        };
        if !existed {
            let has_legacy_state = history.has_legacy_state_trie()?;
            if has_legacy_state {
                return Err(StoreError::Custom(format!(
                    "refusing to open existing RocksDB state datadir {} with EthrexDB hybrid backend ({} is absent); start with a fresh datadir",
                    dir.display(),
                    state_path.display()
                )));
            }
            if history.has_existing_chain_history()? {
                return Err(StoreError::Custom(format!(
                    "refusing to initialize fresh genesis EthrexDB state in {} alongside existing populated chain history ({} is missing)",
                    dir.display(),
                    state_path.display()
                )));
            }
        }
        // 0. Validate CodeSlab configuration and persisted metadata BEFORE creating any fresh
        //    `ethrexdb.dat` so an invalid env configuration fails cleanly without leaving behind
        //    an initialized state file that would suppress default CodeSlab activation on retry!
        let managed_code_path = init_dir.join(ETHREXDB_CODE_FILENAME);
        let normalize_slab_path = |p: PathBuf| -> Result<PathBuf, StoreError> {
            if p.is_absolute() {
                Ok(p)
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&p))
                    .map_err(|err| {
                        StoreError::Custom(format!(
                            "failed to resolve relative CodeSlab path {}: {err}",
                            p.display()
                        ))
                    })
            }
        };
        let dir_managed_code_path = normalize_slab_path(dir.join(ETHREXDB_CODE_FILENAME))?;
        let dir_canonical = std::fs::canonicalize(&dir).ok();
        let is_managed_code_slab_equivalent = |normalized: &Path| -> bool {
            if normalized.file_name() != Some(std::ffi::OsStr::new(ETHREXDB_CODE_FILENAME)) {
                return false;
            }
            if normalized == dir_managed_code_path || normalized == managed_code_path {
                return true;
            }
            if let Some(parent) = normalized.parent() {
                #[cfg(unix)]
                if let Some(expected_id) = locked_dir_identity
                    && let Ok(pmeta) = std::fs::metadata(parent)
                {
                    use std::os::unix::fs::MetadataExt;
                    if (pmeta.dev(), pmeta.ino()) == expected_id {
                        return true;
                    }
                }
                if let Some(ref dc) = dir_canonical
                    && let Ok(pc) = std::fs::canonicalize(parent)
                    && &pc == dc
                {
                    return true;
                }
            }
            false
        };
        let persisted_code_slab: Option<(PathBuf, bool, bool)> = history
            .begin_read()?
            .get(MISC_VALUES, CODE_SLAB_PATH_META_KEY)?
            .map(|raw| -> Result<(PathBuf, bool, bool), StoreError> {
                let s = String::from_utf8(raw).map_err(|err| {
                    StoreError::Custom(format!("invalid UTF-8 in persisted CodeSlab path: {err}"))
                })?;
                if s == CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL {
                    Ok((managed_code_path.clone(), true, false))
                } else if s == MANAGED_CODE_SLAB_SENTINEL {
                    Ok((managed_code_path.clone(), false, false))
                } else if s.trim().is_empty() {
                    Err(StoreError::Custom(
                        "persisted CodeSlab path metadata is empty or whitespace-only".to_string(),
                    ))
                } else {
                    let normalized = normalize_slab_path(PathBuf::from(&s))?;
                    ensure_code_slab_path_outside_datadir_conflicts(&dir, &s, &normalized)?;
                    if is_managed_code_slab_equivalent(&normalized) {
                        // Legacy absolute managed binding: pin via `managed_code_path` AND mark
                        // for migration to `MANAGED_CODE_SLAB_SENTINEL` so future datadir moves
                        // remain self-contained!
                        Ok((managed_code_path.clone(), false, true))
                    } else {
                        Ok((PathBuf::from(s), false, false))
                    }
                }
            })
            .transpose()?;
        let is_checkpoint_managed_slab = matches!(persisted_code_slab, Some((_, true, _)));
        // Self-contained checkpoints ignore process-level `ETHREXDB_CODE_SLAB_PATH`, so skip
        // resolving/validating the env var completely when the checkpoint sentinel is present!
        let env_code_slab_path = if is_checkpoint_managed_slab {
            None
        } else {
            env_code_slab_path_raw
                .filter(|v| !v.trim().is_empty())
                .map(|v| -> Result<PathBuf, StoreError> {
                    let normalized = normalize_slab_path(PathBuf::from(&v))?;
                    ensure_code_slab_path_outside_datadir_conflicts(&dir, &v, &normalized)?;
                    if is_managed_code_slab_equivalent(&normalized) {
                        Ok(managed_code_path.clone())
                    } else {
                        Ok(normalized)
                    }
                })
                .transpose()?
        };
        let parsed_code_slab = parse_code_slab_env(code_slab_env.as_deref())?;
        let explicit_disable_code_slab = parsed_code_slab == Some(false);
        let explicit_enable_code_slab = parsed_code_slab == Some(true);

        let code_path = if let Some((ref persisted, is_checkpoint_managed, _)) = persisted_code_slab
        {
            if explicit_disable_code_slab {
                return Err(StoreError::Custom(format!(
                    "refusing to disable EthrexDB CodeSlab while datadir metadata binds persisted slab {} (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                    persisted.display()
                )));
            }
            let requested_matches_persisted = env_code_slab_path.as_ref().is_none_or(|requested| {
                slab_paths_match(requested, persisted)
                    || (persisted == &managed_code_path
                        && slab_paths_match(requested, &dir_managed_code_path))
            });
            if !is_checkpoint_managed && !requested_matches_persisted {
                let requested = env_code_slab_path.as_ref().unwrap_or(persisted);
                return Err(StoreError::Custom(format!(
                    "refusing to switch ETHREXDB_CODE_SLAB_PATH from persisted {} to {} (would hide persisted bytecodes)",
                    persisted.display(),
                    requested.display()
                )));
            }
            let pmeta = std::fs::symlink_metadata(persisted).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    StoreError::Custom(format!(
                        "persisted EthrexDB CodeSlab {} is missing on disk; refusing to start with hidden bytecodes",
                        persisted.display()
                    ))
                } else {
                    StoreError::Custom(format!(
                        "failed to stat persisted EthrexDB CodeSlab {}: {e}",
                        persisted.display()
                    ))
                }
            })?;
            if pmeta.file_type().is_symlink() || !pmeta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "persisted EthrexDB CodeSlab {} is a symlink or non-regular file; refusing to open",
                    persisted.display()
                )));
            }
            if pmeta.len() < 64 {
                return Err(StoreError::Custom(format!(
                    "persisted EthrexDB CodeSlab {} is truncated ({} bytes < 64-byte header); refusing to reinitialize and hide persisted bytecodes",
                    persisted.display(),
                    pmeta.len()
                )));
            }
            persisted.clone()
        } else {
            env_code_slab_path.unwrap_or_else(|| managed_code_path.clone())
        };
        let persisted_code_slab_floor = history
            .begin_read()?
            .get(MISC_VALUES, CODE_SLAB_FLOOR_META_KEY)?
            .map(|raw| decode_code_slab_floor(&raw))
            .transpose()?;
        let persisted_code_slab_needs_migration = matches!(persisted_code_slab, Some((_, _, true)));
        let persisted_code_slab_path = persisted_code_slab.map(|(p, _, _)| p);
        let existing_code_slab_non_empty = match std::fs::metadata(&code_path) {
            Ok(meta) => meta.len() > 0,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat code slab {}: {err}",
                    code_path.display()
                )));
            }
        };
        let persisted_floor_nonzero =
            persisted_code_slab_floor.is_some_and(|(fb, fc, _)| fb > 0 || fc > 0);
        if explicit_disable_code_slab && (existing_code_slab_non_empty || persisted_floor_nonzero) {
            return Err(StoreError::Custom(format!(
                "refusing to disable EthrexDB CodeSlab while persisted bytecodes or durable floor exist for {} (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                code_path.display()
            )));
        }

        let enable_code_slab = persisted_code_slab_path.is_some()
            || persisted_floor_nonzero
            || explicit_enable_code_slab
            || existing_code_slab_non_empty
            || (!existed && !explicit_disable_code_slab && H::default_code_slab_enabled());
        #[cfg(unix)]
        let mut pre_attach_code_id: Option<(u64, u64)> = None;
        if enable_code_slab {
            // Validate CodeSlab parent directory, CodeSlab file, and derived `.cidx` / `.cidx.tmp`
            // filesystem entries BEFORE creating any fresh `ethrexdb.dat` so an invalid path (e.g.,
            // missing parent dir, existing directory, symlink, or hard-linked `.cidx`) fails
            // cleanly without leaving behind an initialized state file that would suppress default
            // CodeSlab activation on retry!
            if let Some(parent) = code_path.parent()
                && !parent.as_os_str().is_empty()
            {
                let pmeta = std::fs::metadata(parent).map_err(|e| {
                    StoreError::Custom(format!(
                        "CodeSlab parent directory {} is missing or inaccessible: {e}",
                        parent.display()
                    ))
                })?;
                if !pmeta.file_type().is_dir() {
                    return Err(StoreError::Custom(format!(
                        "CodeSlab parent {} is not a directory",
                        parent.display()
                    )));
                }
            }
            verify_code_slab_aux_paths_readonly(&code_path)?;
            match std::fs::symlink_metadata(&code_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                        return Err(StoreError::Custom(format!(
                            "refusing to attach non-regular or symlinked EthrexDB CodeSlab file {}",
                            code_path.display()
                        )));
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if meta.nlink() != 1 {
                            return Err(StoreError::Custom(format!(
                                "refusing to attach hard-linked mutable EthrexDB CodeSlab file {} (nlink={})",
                                code_path.display(),
                                meta.nlink()
                            )));
                        }
                        pre_attach_code_id = Some((meta.dev(), meta.ino()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed to stat CodeSlab path {}: {e}",
                        code_path.display()
                    )));
                }
            }
            if let Some((floor_bytes, floor_codes, floor_digest)) = persisted_code_slab_floor {
                // Strictly read-only cryptographic pre-scan of `0..floor_bytes` BEFORE
                // `attach_code_slab()` opens the file writable, so corrupt/unreadable durable
                // records (even when `.cidx` is missing) fail closed WITHOUT destructive tail
                // truncation!
                let _ = verify_code_slab_durable_prefix_readonly(
                    &code_path,
                    floor_bytes,
                    floor_codes,
                    floor_digest,
                )?;
            }
        }

        // Clean up freshly created `ethrexdb.dat` / `ethrexdb.code` automatically if any
        // subsequent initialization step fails (declared BEFORE `state_store` so `state_store`
        // drops and closes its handles before the guards unlink the files).
        let mut fresh_state_guard: Option<StagingFileGuard> = None;
        let mut fresh_code_guard: Option<StagingFileGuard> = None;
        let mut pending_fresh_state_publish: Option<(PathBuf, Option<(u64, u64)>)> = None;

        let requested_io_mode = EthrexDbIoMode::from_env_and_config(ethrexdb_cfg)?;
        #[cfg(unix)]
        let mut initial_state_inode: Option<(u64, u64)> = None;
        let (state_store, io_mode) = if existed {
            let (pinned_existing_state, existing_meta) = open_regular_nofollow_lock_safe(
                &state_path,
                false,
                true,
                "existing ethrexdb state file",
            )?;
            #[cfg(unix)]
            let existing_state_id = {
                use std::os::unix::fs::MetadataExt;
                let id = (existing_meta.dev(), existing_meta.ino());
                initial_state_inode = Some(id);
                id
            };
            #[cfg(not(unix))]
            let _ = existing_meta;
            let open_existing_path = {
                #[cfg(target_os = "linux")]
                {
                    use std::os::fd::AsRawFd;
                    use std::os::unix::fs::MetadataExt;
                    let proc_p = PathBuf::from(format!(
                        "/proc/self/fd/{}",
                        pinned_existing_state.as_raw_fd()
                    ));
                    if let Ok(pm) = std::fs::metadata(&proc_p)
                        && (pm.dev(), pm.ino()) == existing_state_id
                    {
                        proc_p
                    } else {
                        state_path.clone()
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    state_path.clone()
                }
            };
            let (db, effective_mode) = open_existing_database_with_effective_mode(
                &open_existing_path,
                cfg,
                requested_io_mode,
                queue_depth,
                workers,
            )?;
            #[cfg(unix)]
            {
                use rustix::fs::{FlockOperation, flock};
                match flock(
                    &pinned_existing_state,
                    FlockOperation::NonBlockingLockExclusive,
                ) {
                    Err(e)
                        if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN => {}
                    Ok(()) => {
                        let _ = flock(&pinned_existing_state, FlockOperation::Unlock);
                        let _ = db.shutdown();
                        return Err(StoreError::Custom(format!(
                            "opened ethrexdb state {} does not hold exclusive flock on validated single-link inode",
                            state_path.display()
                        )));
                    }
                    Err(e) => {
                        let _ = db.shutdown();
                        return Err(StoreError::Custom(format!(
                            "failed verifying exclusive flock on opened ethrexdb state {}: {e}",
                            state_path.display()
                        )));
                    }
                }
            }
            drop(pinned_existing_state);
            (Arc::new(EthrexStateStore::new(db)), effective_mode)
        } else {
            // Stage fresh v6 genesis creation in a temporary staging file and defer atomic rename
            // onto `ethrexdb.dat` until AFTER optional `CodeSlab` creation/attachment succeeds,
            // eliminating BOTH the 0-byte `ethrexdb.dat` crash window AND any crash window where
            // `ethrexdb.dat` existed without `ethrexdb.code` (which would skip default CodeSlab
            // activation on restart)!
            let init_nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
            let init_staging_path = init_dir.join(format!(
                "{ETHREXDB_STATE_FILENAME}.staging.{}.{init_nonce}",
                std::process::id()
            ));
            let (page_store, effective_mode, created_state_id) = create_exclusive_page_store(
                &init_staging_path,
                requested_io_mode,
                ethrexdb_cfg.workers,
            )?;
            #[cfg(unix)]
            if let Some(id) = created_state_id {
                initial_state_inode = Some(id);
                fresh_state_guard =
                    Some(StagingFileGuard::new_with_id(init_staging_path.clone(), id));
            }
            #[cfg(not(unix))]
            {
                fresh_state_guard = Some(StagingFileGuard::new(init_staging_path.clone()));
            }
            let genesis = BlockId {
                number: 0,
                hash: H256::ZERO,
                state_root: EMPTY_TRIE_HASH,
            };
            let db = Arc::new(Database::create_v6(page_store, cfg, genesis).map_err(map_db_err)?);
            pending_fresh_state_publish = Some((init_staging_path, created_state_id));
            (Arc::new(EthrexStateStore::new(db)), effective_mode)
        };

        let lidx_enabled = auto_lidx_enabled_with_config(ethrexdb_cfg.lidx);

        // Automatically load or build the 1-hop `.lidx` leaf directory for non-empty Format v2–v6
        // databases (~0.75 s from L1 branches, zero L0 leaf reads) so full M58 speed is active out
        // of the box without any manual CLI step. When explicitly disabled (`ETHREXDB_LIDX=0` or
        // `storage.ethrexdb.lidx = false`), detach any sidecar that `Database::open` auto-loaded.
        if !lidx_enabled {
            state_store.database().clear_leaf_directory();
        } else if existed {
            let lidx_path = default_lidx_path(&state_path);
            attach_or_build_leaf_directory(state_store.database(), &lidx_path, true, true, true);
        }

        // Automatically load any bound `.sflt` sidecar if present (zero startup delay if missing;
        // fail-closed on stale/corrupt/legacy-unkeyed sidecars). When absent, `AutoSfltCoordinator`
        // builds a non-blocking snapshot-based L3-hot 64 MiB Ribbon filter in the background after
        // live blocks train `EmptySloadTracker` (disable with `ETHREXDB_AUTO_SFLT=0`).
        let sflt_loaded = try_load_bound_storage_filter(
            state_store.database(),
            &state_path,
            ethrexdb_cfg.sflt_path.as_deref(),
        );

        let pin_base_snapshot = match std::env::var("ETHREXDB_PIN_BASE_SNAPSHOT").ok() {
            Some(v) => matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"),
            None => ethrexdb_cfg.pin_base_snapshot.unwrap_or(false),
        };
        if pin_base_snapshot {
            let snap = state_store
                .database()
                .begin_read(At::Head)
                .map_err(map_db_err)?;
            std::mem::forget(snap);
        }

        let mut code_slab_stats_opt = None;
        let mut code_slab_initial_digest = [0u8; 32];
        let mut code_slab_path = None;
        let mut code_slab_op_path = None;
        let mut code_slab_ro_file = None;
        if enable_code_slab {
            // For brand-new slabs, exclusively create the empty file (`O_CREAT|O_EXCL|O_NOFOLLOW`)
            // BEFORE calling `attach_code_slab` so newly created slabs have a verified identity on
            // Unix and exist for read-only pre-pinning on all platforms. Arm `fresh_code_guard`
            // ONLY for datadir-managed slabs (owned under the exclusive datadir `LOCK`), NEVER
            // for an external `ETHREXDB_CODE_SLAB_PATH` where another database could contend!
            #[cfg(unix)]
            if pre_attach_code_id.is_none() {
                use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
                let mut copts = std::fs::OpenOptions::new();
                copts
                    .create_new(true)
                    .read(true)
                    .write(true)
                    .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
                let cf = copts.open(&code_path).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed exclusively creating EthrexDB CodeSlab {}: {e}",
                        code_path.display()
                    ))
                })?;
                let cmeta = cf.metadata().map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fstat created CodeSlab {}: {e}",
                        code_path.display()
                    ))
                })?;
                if !cmeta.file_type().is_file() || cmeta.nlink() != 1 {
                    return Err(StoreError::Custom(format!(
                        "created CodeSlab {} is non-regular or hard-linked (nlink={})",
                        code_path.display(),
                        cmeta.nlink()
                    )));
                }
                let created_code_id = (cmeta.dev(), cmeta.ino());
                if code_path == managed_code_path {
                    fresh_code_guard = Some(StagingFileGuard::new_with_id(
                        code_path.clone(),
                        created_code_id,
                    ));
                }
                pre_attach_code_id = Some(created_code_id);
            }
            #[cfg(not(unix))]
            {
                let code_missing = match std::fs::symlink_metadata(&code_path) {
                    Ok(_) => false,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                    Err(e) => {
                        return Err(StoreError::Custom(format!(
                            "failed to stat CodeSlab {}: {e}",
                            code_path.display()
                        )));
                    }
                };
                if code_missing {
                    std::fs::OpenOptions::new()
                        .create_new(true)
                        .read(true)
                        .write(true)
                        .open(&code_path)
                        .map_err(|e| {
                            StoreError::Custom(format!(
                                "failed exclusively creating EthrexDB CodeSlab {}: {e}",
                                code_path.display()
                            ))
                        })?;
                    if code_path == managed_code_path {
                        fresh_code_guard = Some(StagingFileGuard::new(code_path.clone()));
                    }
                }
            }
            // Pin a read-only descriptor to `code_path` (`O_RDONLY | O_NOFOLLOW | O_NONBLOCK`)
            // BEFORE `attach_code_slab` and positively prove on Unix that it is NOT already
            // externally locked (`flock(LOCK_EX | LOCK_NB)` succeeds and immediately unlocks).
            // After `attach_code_slab` + `flush_code_slab`, we verify THAT EXACT pre-pinned
            // descriptor is now exclusively locked (`EWOULDBLOCK`), initialized (`EDBCODE1`,
            // `pre_len == 0 => post_len == 64`), and matches `st.data_bytes` and `code_path`!
            // Pre-verify & atomically prepare `.cidx` under exclusive `flock` BEFORE calling
            // `attach_code_slab` so `CodeSlab::open_or_create` hits the exact pre-built `.cidx`
            // directly instead of invoking its internal scan/truncate fallback (making `open_or_create`
            // itself fail-closed on `EIO` inside the pinned `ethrexdb` crate is tracked separately
            // in `ethrexdb`). Also retain `(pre_verified_bytes, pre_verified_codes)` so any
            // external append between unlock and `attach_code_slab` fails closed rather than
            // pairing a new extent with an old digest.
            let (
                mut pinned_code_file,
                pre_attach_len,
                pre_verified_extent,
                initial_code_slab_digest,
            ) = {
                let (mut f, fmeta) = open_regular_nofollow_lock_safe(
                    &code_path,
                    false,
                    true,
                    "pre-pinned CodeSlab",
                )?;
                #[cfg(unix)]
                {
                    use rustix::fs::{FlockOperation, flock};
                    use std::os::unix::fs::MetadataExt;
                    if let Some(pre_id) = pre_attach_code_id
                        && (fmeta.dev(), fmeta.ino()) != pre_id
                    {
                        return Err(StoreError::Custom(format!(
                            "CodeSlab {} changed inode before attachment",
                            code_path.display()
                        )));
                    }
                    if let Err(e) = flock(&f, FlockOperation::NonBlockingLockExclusive) {
                        // Another database already holds an exclusive lock on this file — disarm
                        // `fresh_code_guard` immediately so unwinding never unlinks a live slab.
                        if let Some(ref mut g) = fresh_code_guard {
                            g.disarm();
                        }
                        return Err(StoreError::Custom(format!(
                            "CodeSlab {} is already locked before attachment: {e}",
                            code_path.display()
                        )));
                    }
                }
                let pre_len = fmeta.len();
                let pre_scan_res = if pre_len > 0 {
                    prepare_verified_code_slab_index_before_attach(
                        &code_path,
                        &mut f,
                        pre_len,
                        persisted_code_slab_floor,
                    )
                    .map(|(b, c, d)| (Some((b, c)), d))
                } else {
                    Ok((None, [0u8; 32]))
                };
                #[cfg(unix)]
                {
                    use rustix::fs::{FlockOperation, flock};
                    let unlock_res = flock(&f, FlockOperation::Unlock).map_err(|e| {
                        StoreError::Custom(format!(
                            "failed releasing pre-attach flock probe on CodeSlab {}: {e}",
                            code_path.display()
                        ))
                    });
                    if let Err(err) = pre_scan_res {
                        return Err(err);
                    }
                    unlock_res?;
                }
                let (pre_extent, pre_digest) = pre_scan_res?;
                (f, pre_len, pre_extent, pre_digest)
            };
            let st = state_store
                .attach_code_slab(&code_path, DEFAULT_CODE_SLAB_CACHE_BYTES)
                .map_err(map_db_err)?;
            // Prove the attached slab matches the EXACT verified `(data_bytes, num_codes)` from
            // `prepare_verified_code_slab_index_before_attach` so an external append between unlock
            // and attach can NEVER pair a newer extent with an older digest!
            if let Some((exp_bytes, exp_codes)) = pre_verified_extent
                && (st.data_bytes != exp_bytes || st.num_codes != exp_codes)
            {
                return Err(StoreError::Custom(format!(
                    "EthrexDB CodeSlab {} changed during attachment (verified {} bytes / {} codes != attached {} bytes / {} codes); refusing to persist mismatched digest",
                    code_path.display(),
                    exp_bytes,
                    exp_codes,
                    st.data_bytes,
                    st.num_codes
                )));
            }
            // Enforce persisted durable CodeSlab boundary `(data_bytes, num_codes)` so truncation
            // to 0 bytes, to an intact 64-byte header, OR to an earlier complete record boundary
            // fails closed immediately instead of silently discarding committed bytecodes!
            if let Some((floor_bytes, floor_codes, _)) = persisted_code_slab_floor
                && (st.data_bytes < floor_bytes || st.num_codes < floor_codes)
            {
                return Err(StoreError::Custom(format!(
                    "persisted EthrexDB CodeSlab {} regressed below durable floor (recovered {} bytes / {} codes < durable floor {} bytes / {} codes); refusing to open with lost bytecodes",
                    code_path.display(),
                    st.data_bytes,
                    st.num_codes,
                    floor_bytes,
                    floor_codes
                )));
            }
            verify_code_slab_file_identity_and_extent(
                &code_path,
                &pinned_code_file,
                st.data_bytes,
            )?;
            verify_code_slab_aux_paths_safe(&code_path)?;
            // Cryptographically prove exact 1-to-1 `(code_hash, offset, len)` agreement between
            // the attached `.cidx` index and every primary record in `ethrexdb.code`, so a stale
            // or substituted `.cidx` with matching aggregate counts can never hide committed codes.
            if let Some(attached_slab) = state_store.code_slab() {
                attached_slab.scrub_all().map_err(map_db_err)?;
            }
            state_store.flush_code_slab().map_err(map_db_err)?;
            // Establish full parent + physical ancestor durability for the CodeSlab file's
            // directory (especially when located on an external filesystem!) BEFORE committing
            // `CODE_SLAB_PATH_META_KEY` / `CODE_SLAB_FLOOR_META_KEY` in history metadata.
            if let Some(code_parent) = code_path.parent()
                && !code_parent.as_os_str().is_empty()
            {
                crate::store::fsync_canonical_ancestors_for_dir(code_parent)?;
            }
            let st = state_store
                .code_slab()
                .map(|slab| slab.stats())
                .unwrap_or(st);
            let pinned_code_fd = {
                use std::io::{Read, Seek, SeekFrom};
                let fmeta = pinned_code_file.metadata().map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fstat attached CodeSlab {}: {e}",
                        code_path.display()
                    ))
                })?;
                if !fmeta.file_type().is_file() {
                    return Err(StoreError::Custom(format!(
                        "attached CodeSlab {} is not a regular file",
                        code_path.display()
                    )));
                }
                if fmeta.len() != st.data_bytes || fmeta.len() < 64 {
                    return Err(StoreError::Custom(format!(
                        "attached CodeSlab {} pinned descriptor length {} != attached slab data_bytes {}",
                        code_path.display(),
                        fmeta.len(),
                        st.data_bytes
                    )));
                }
                if pre_attach_len == 0 && fmeta.len() != 64 {
                    return Err(StoreError::Custom(format!(
                        "newly created CodeSlab {} expected 64-byte initialized header, found {} bytes",
                        code_path.display(),
                        fmeta.len()
                    )));
                }
                pinned_code_file.seek(SeekFrom::Start(0)).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed seeking attached CodeSlab {} to 0: {e}",
                        code_path.display()
                    ))
                })?;
                let mut magic = [0u8; 8];
                pinned_code_file.read_exact(&mut magic).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed reading attached CodeSlab {} header magic: {e}",
                        code_path.display()
                    ))
                })?;
                if &magic != b"EDBCODE1" {
                    return Err(StoreError::Custom(format!(
                        "attached CodeSlab {} pinned descriptor header magic mismatch",
                        code_path.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use rustix::fs::{FlockOperation, flock};
                    use std::os::unix::fs::MetadataExt;
                    if fmeta.nlink() != 1 {
                        return Err(StoreError::Custom(format!(
                            "attached CodeSlab {} has nlink={} != 1",
                            code_path.display(),
                            fmeta.nlink()
                        )));
                    }
                    if let Some(pre_id) = pre_attach_code_id
                        && (fmeta.dev(), fmeta.ino()) != pre_id
                    {
                        return Err(StoreError::Custom(format!(
                            "attached CodeSlab {} changed inode during attachment",
                            code_path.display()
                        )));
                    }
                    // Prove kernel-level writer-descriptor identity: this exact descriptor was
                    // unlocked immediately before `attach_code_slab`, and `CodeSlab::open_or_create`
                    // holds an exclusive `flock(LOCK_EX)` on its writer open file description, so
                    // `flock(LOCK_EX | LOCK_NB)` on `pinned_code_file` MUST now fail with EWOULDBLOCK!
                    match flock(&pinned_code_file, FlockOperation::NonBlockingLockExclusive) {
                        Err(e)
                            if e == rustix::io::Errno::WOULDBLOCK
                                || e == rustix::io::Errno::AGAIN => {}
                        Ok(()) => {
                            let _ = flock(&pinned_code_file, FlockOperation::Unlock);
                            return Err(StoreError::Custom(format!(
                                "attached CodeSlab {} pinned descriptor is NOT locked by the live CodeSlab writer (possible file substitution during attachment)",
                                code_path.display()
                            )));
                        }
                        Err(e) => {
                            return Err(StoreError::Custom(format!(
                                "failed verifying live writer flock on CodeSlab {}: {e}",
                                code_path.display()
                            )));
                        }
                    }
                    let lmeta = std::fs::symlink_metadata(&code_path).map_err(|e| {
                        StoreError::Custom(format!(
                            "failed verifying live CodeSlab {} after attachment: {e}",
                            code_path.display()
                        ))
                    })?;
                    if lmeta.file_type().is_symlink()
                        || !lmeta.file_type().is_file()
                        || (lmeta.dev(), lmeta.ino()) != (fmeta.dev(), fmeta.ino())
                        || lmeta.nlink() != 1
                        || lmeta.len() != st.data_bytes
                    {
                        return Err(StoreError::Custom(format!(
                            "attached CodeSlab {} identity or extent diverged immediately after attachment",
                            code_path.display()
                        )));
                    }
                }
                Arc::new(pinned_code_file)
            };
            let floor_needs_persist = persisted_code_slab_floor
                .is_none_or(|(fb, fc, fd)| st.data_bytes > fb || st.num_codes > fc || fd.is_none());
            let path_needs_persist =
                persisted_code_slab_path.is_none() || persisted_code_slab_needs_migration;
            if path_needs_persist || floor_needs_persist {
                // Verify datadir identity BEFORE committing any history metadata, and disarm
                // `fresh_state_guard` / `fresh_code_guard` STRICTLY BEFORE `tx.commit()` so a
                // partial sync failure (e.g., WAL fsync succeeded, `durable.bin` failed) NEVER
                // deletes `ethrexdb.dat` or `ethrexdb.code` behind populated history metadata!
                #[cfg(unix)]
                if !used_proc_fd && let Some(expected_id) = locked_dir_identity {
                    use std::os::unix::fs::MetadataExt;
                    let cur = std::fs::metadata(&dir).map_err(|e| {
                        StoreError::Custom(format!(
                            "failed re-stating datadir {} before metadata commit: {e}",
                            dir.display()
                        ))
                    })?;
                    if (cur.dev(), cur.ino()) != expected_id {
                        return Err(StoreError::Custom(format!(
                            "datadir {} changed identity before hybrid metadata commit",
                            dir.display()
                        )));
                    }
                }
                let mut tx = history.begin_write()?;
                if path_needs_persist {
                    let meta_value: String = if code_path == managed_code_path {
                        MANAGED_CODE_SLAB_SENTINEL.to_string()
                    } else {
                        // Persist the canonical physical path (preserving the verified leaf name)
                        // so the durable history binding never depends on an unsynced intermediate
                        // symlink!
                        let abs = normalize_slab_path(code_path.clone())?;
                        let canonical_leaf = normalize_path_preserving_leaf_for_slab(&abs);
                        canonical_leaf
                            .to_str()
                            .ok_or_else(|| {
                                StoreError::Custom(format!(
                                    "non-UTF-8 CodeSlab path {} cannot be recorded in datadir metadata",
                                    code_path.display()
                                ))
                            })?
                            .to_string()
                    };
                    tx.put(MISC_VALUES, CODE_SLAB_PATH_META_KEY, meta_value.as_bytes())?;
                }
                if floor_needs_persist {
                    let floor_bytes = encode_code_slab_floor(
                        st.data_bytes,
                        st.num_codes,
                        initial_code_slab_digest,
                    );
                    tx.put(MISC_VALUES, CODE_SLAB_FLOOR_META_KEY, &floor_bytes)?;
                }
                // Publish the staged fresh `ethrexdb.dat` BEFORE committing history metadata (and
                // disarm guards strictly BEFORE `tx.commit()`), so both `ethrexdb.code` and
                // `ethrexdb.dat` are durably published before history references the slab!
                if let Some((init_staging_path, created_state_id)) =
                    pending_fresh_state_publish.take()
                {
                    std::fs::rename(&init_staging_path, &state_path).map_err(|e| {
                        StoreError::Custom(format!(
                            "failed publishing initialized ethrexdb state {} -> {}: {e}",
                            init_staging_path.display(),
                            state_path.display()
                        ))
                    })?;
                    if let Some(ref mut g) = fresh_state_guard {
                        g.disarm();
                    }
                    #[cfg(unix)]
                    if let Some(id) = created_state_id {
                        fresh_state_guard =
                            Some(StagingFileGuard::new_with_id(state_path.clone(), id));
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = created_state_id;
                        fresh_state_guard = Some(StagingFileGuard::new(state_path.clone()));
                    }
                    fsync_dir(&init_dir)?;
                }
                if let Some(ref mut g) = fresh_state_guard {
                    g.disarm();
                }
                if let Some(ref mut g) = fresh_code_guard {
                    g.disarm();
                }
                tx.commit()?;
                history.sync_wal()?;
            }
            code_slab_stats_opt = Some(st);
            code_slab_initial_digest = initial_code_slab_digest;
            // Store the human-readable managed path (`dir/ethrexdb.code`) when managed (so
            // checkpoint forbidden-path checks compare real canonical paths), AND retain the
            // pinned operational path (`init_dir/ethrexdb.code`) + `code_slab_ro_file`!
            code_slab_path = Some(if code_path == managed_code_path {
                dir.join(ETHREXDB_CODE_FILENAME)
            } else {
                code_path.clone()
            });
            code_slab_op_path = Some(code_path);
            code_slab_ro_file = Some(pinned_code_fd);
        }

        // Publish any still-staged fresh `ethrexdb.dat` (e.g., when CodeSlab was explicitly
        // disabled or metadata did not require persistence).
        if let Some((init_staging_path, created_state_id)) = pending_fresh_state_publish.take() {
            std::fs::rename(&init_staging_path, &state_path).map_err(|e| {
                StoreError::Custom(format!(
                    "failed publishing initialized ethrexdb state {} -> {}: {e}",
                    init_staging_path.display(),
                    state_path.display()
                ))
            })?;
            if let Some(ref mut g) = fresh_state_guard {
                g.disarm();
            }
            #[cfg(unix)]
            if let Some(id) = created_state_id {
                fresh_state_guard = Some(StagingFileGuard::new_with_id(state_path.clone(), id));
            }
            #[cfg(not(unix))]
            {
                let _ = created_state_id;
                fresh_state_guard = Some(StagingFileGuard::new(state_path.clone()));
            }
            fsync_dir(&init_dir)?;
        }

        // When initialization ran via pathname (`!used_proc_fd`) alongside a locked datadir fd,
        // re-verify `dir` still matches `locked_dir_identity` after opening state & CodeSlab.
        #[cfg(unix)]
        if !used_proc_fd && let Some(expected_id) = locked_dir_identity {
            use std::os::unix::fs::MetadataExt;
            let cur = std::fs::metadata(&dir).map_err(|e| {
                StoreError::Custom(format!(
                    "failed re-stating datadir {} after hybrid init: {e}",
                    dir.display()
                ))
            })?;
            if (cur.dev(), cur.ino()) != expected_id {
                return Err(StoreError::Custom(format!(
                    "datadir {} changed identity during hybrid initialization",
                    dir.display()
                )));
            }
        }

        // Disarm fresh-file cleanup guards ONLY AFTER state creation, CodeSlab attachment +
        // verification, initial metadata persistence, and datadir identity check all succeeded!
        if let Some(ref mut g) = fresh_state_guard {
            g.disarm();
        }
        if let Some(ref mut g) = fresh_code_guard {
            g.disarm();
        }

        let head = state_store.database().head_block();
        info!(
            path = %state_path.display(),
            format_major = state_store.database().format_major(),
            inline_merkle_v2 = state_store.database().is_format_v2(),
            io_backend = io_mode.as_str(),
            queue_depth,
            workers,
            preallocate_page_frames = prealloc_frames,
            cache_bytes = state_cache_bytes,
            eff_page_bytes,
            eff_row_bytes,
            eff_og_bytes,
            storage_row_cache_bytes = ?storage_row_cache_bytes,
            rocks_cold_cache_bytes = history_cold_cache,
            async_ckpt,
            checkpoint_lag,
            pin_base_snapshot,
            code_slab_attached = code_slab_stats_opt.is_some(),
            code_slab_codes = code_slab_stats_opt.map_or(0, |st| st.num_codes),
            code_slab_bytes = code_slab_stats_opt.map_or(0, |st| st.data_bytes),
            v2_max_exec_spec_workers = state_store.database().v2_max_exec_spec_workers(),
            v2_relief_exec_spec_workers = state_store.database().v2_relief_exec_spec_workers(),
            head_block = head.number,
            head_state_root = %head.state_root,
            "Opened EthrexDbHybridBackend"
        );

        let pub_fence = Arc::new(PublicationFence::new());
        let auto_sflt = Arc::new(AutoSfltCoordinator::new(
            Arc::clone(&pub_fence),
            AutoSfltConfig::from_env_and_config(ethrexdb_cfg.auto_sflt),
            sflt_loaded,
        ));

        let page_cache_capacity_frames = state_store.database().cache_stats().capacity_frames;

        Ok(Self {
            backend_instance_id: NEXT_HYBRID_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            dir,
            instance_token: Arc::new(()),
            op_dir: init_dir,
            #[cfg(unix)]
            locked_dir_identity,
            #[cfg(unix)]
            used_proc_fd,
            #[cfg(unix)]
            active_state_inode: Mutex::new(initial_state_inode),
            history,
            state_store: ArcSwap::new(state_store),
            swap_lock: Mutex::new(()),
            pub_fence,
            base_cfg: cfg,
            io_mode,
            queue_depth,
            workers,
            code_slab_enabled: code_slab_stats_opt.is_some(),
            code_slab_path,
            code_slab_op_path,
            code_slab_ro_file,
            code_slab_write_lock: Arc::new(std::sync::RwLock::new(())),
            persisted_code_slab_floor: Mutex::new(
                code_slab_stats_opt
                    .map(|st| (st.data_bytes, st.num_codes, code_slab_initial_digest))
                    .or_else(|| {
                        persisted_code_slab_floor
                            .map(|(fb, fc, fd)| (fb, fc, fd.unwrap_or([0u8; 32])))
                    })
                    .unwrap_or((0, 0, [0u8; 32])),
            ),
            confirmed_flushed_code_slab: Arc::new(Mutex::new(
                code_slab_stats_opt
                    .map(|st| (st.data_bytes, st.num_codes, code_slab_initial_digest))
                    .unwrap_or((0, 0, [0u8; 32])),
            )),
            commit_seq: Arc::new(AtomicU64::new(head.number)),
            ckpt_lock: Mutex::new(()),
            v2_branch_lock: Mutex::new(()),
            in_flight_ckpt_floor: AtomicU64::new(0),
            sealed_rollback_floor: AtomicU64::new(0),
            in_flight_ckpt_target: Mutex::new(None),
            pending_prev_store: Mutex::new(None),
            ira_pins: Arc::new(IraPinMetrics::default()),
            ira_cold_recommended: Arc::new(std::sync::atomic::AtomicBool::new(matches!(
                io_mode,
                EthrexDbIoMode::UringDirect
            ))),
            ira_prev_cache_misses: Arc::new(AtomicU64::new(0)),
            ira_buffered_slow_point_reads: Arc::new(AtomicU64::new(0)),
            ira_buffered_prep_us: Arc::new(AtomicU64::new(0)),
            ira_enabled_override: std::sync::atomic::AtomicU8::new(0),
            ira_recommended_override: std::sync::atomic::AtomicU8::new(0),
            auto_sflt,
            lidx_enabled,
            read_only: false,
            page_cache_capacity_frames: AtomicUsize::new(page_cache_capacity_frames),
            hot_pages_periodic: HotPagesPeriodicGate::new(),
            _datadir_lock: None,
        })
    }

    /// Returns the pinned operational datadir path (`op_dir`), re-verifying pathname identity
    /// against `locked_dir_identity` on Unix platforms that fell back to pathname resolution.
    fn verified_op_dir(&self) -> Result<&Path, StoreError> {
        #[cfg(unix)]
        if !self.used_proc_fd
            && let Some(expected_id) = self.locked_dir_identity
        {
            use std::os::unix::fs::MetadataExt;
            let cur = std::fs::metadata(&self.op_dir).map_err(|e| {
                StoreError::Custom(format!(
                    "failed stating datadir {} before runtime operation: {e}",
                    self.op_dir.display()
                ))
            })?;
            if (cur.dev(), cur.ino()) != expected_id {
                return Err(StoreError::Custom(format!(
                    "datadir {} changed identity after locking sidecar",
                    self.op_dir.display()
                )));
            }
        }
        Ok(&self.op_dir)
    }

    /// Verifies that the live `CodeSlab` pathname (`code_slab_op_path`) still identifies the exact
    /// inode pinned at attachment (`code_slab_ro_file`), has `nlink == 1`, is a non-symlink
    /// regular file, and has physical length `>= expected_data_bytes` on both the live pathname
    /// and the pinned descriptor.
    fn verify_live_code_slab_identity_and_extent(
        &self,
        expected_data_bytes: u64,
    ) -> Result<(), StoreError> {
        let op_path = self.code_slab_op_path.as_ref().ok_or_else(|| {
            StoreError::Custom("CodeSlab enabled without operational path".to_string())
        })?;
        let pinned_fd = self.code_slab_ro_file.as_ref().ok_or_else(|| {
            StoreError::Custom("CodeSlab enabled without pinned descriptor".to_string())
        })?;
        let _ = self.verified_op_dir()?;
        verify_code_slab_file_identity_and_extent(op_path, pinned_fd, expected_data_bytes)
    }

    /// Atomically flushes `CodeSlab`, verifies the live slab's identity, link count, and physical
    /// extent against `slab.stats()`, writes `CODE_SLAB_FLOOR_META_KEY` to `history` if advanced,
    /// runs the required `history` durability barrier (`flush()` or `sync_wal()`), and advances
    /// the cached durable floor ONLY AFTER history synchronization succeeds!
    fn flush_code_slab_and_sync_history(
        &self,
        store: &EthrexStateStore,
        full_history_flush: bool,
        always_sync_history: bool,
    ) -> Result<(), StoreError> {
        let _slab_guard = self.code_slab_write_lock.write().map_err(|_| {
            StoreError::Custom(
                "code_slab_write_lock poisoned during durability barrier".to_string(),
            )
        })?;
        if let Some(slab) = store.code_slab() {
            let pre_st = slab.stats();
            self.verify_live_code_slab_identity_and_extent(pre_st.data_bytes)?;
            if let Some(ref op_path) = self.code_slab_op_path {
                verify_code_slab_aux_paths_safe(op_path)?;
            }
        }
        store.flush_code_slab().map_err(map_db_err)?;

        let mut pending_floor: Option<(u64, u64, [u8; 32])> = None;
        if let Some(slab) = store.code_slab() {
            let st = slab.stats();
            self.verify_live_code_slab_identity_and_extent(st.data_bytes)?;
            let next_digest = {
                let mut confirmed = self.confirmed_flushed_code_slab.lock().map_err(|_| {
                    StoreError::Custom("confirmed_flushed_code_slab mutex poisoned".to_string())
                })?;
                if st.data_bytes > confirmed.0 {
                    let op_path = self.code_slab_op_path.as_ref().ok_or_else(|| {
                        StoreError::Custom("CodeSlab enabled without operational path".to_string())
                    })?;
                    let pinned_fd = self.code_slab_ro_file.as_ref().ok_or_else(|| {
                        StoreError::Custom("CodeSlab enabled without pinned descriptor".to_string())
                    })?;
                    let updated_digest = advance_code_slab_digest_from_fd(
                        pinned_fd,
                        op_path,
                        confirmed.0,
                        confirmed.2,
                        st.data_bytes,
                    )?;
                    confirmed.0 = st.data_bytes;
                    confirmed.1 = confirmed.1.max(st.num_codes);
                    confirmed.2 = updated_digest;
                } else {
                    confirmed.1 = confirmed.1.max(st.num_codes);
                }
                confirmed.2
            };
            let (prev_bytes, prev_codes, _) =
                *self.persisted_code_slab_floor.lock().map_err(|_| {
                    StoreError::Custom("persisted_code_slab_floor mutex poisoned".to_string())
                })?;
            if st.data_bytes > prev_bytes || st.num_codes > prev_codes {
                let next_bytes = st.data_bytes.max(prev_bytes);
                let next_codes = st.num_codes.max(prev_codes);
                let mut tx = self.history.begin_write()?;
                tx.put(
                    MISC_VALUES,
                    CODE_SLAB_FLOOR_META_KEY,
                    &encode_code_slab_floor(next_bytes, next_codes, next_digest),
                )?;
                tx.commit()?;
                pending_floor = Some((next_bytes, next_codes, next_digest));
            }
        }

        if full_history_flush {
            self.history.flush()?;
        } else if always_sync_history || pending_floor.is_some() {
            self.history.sync_wal()?;
        }

        if let Some((next_bytes, next_codes, next_digest)) = pending_floor {
            let mut floor_guard = self.persisted_code_slab_floor.lock().map_err(|_| {
                StoreError::Custom("persisted_code_slab_floor mutex poisoned".to_string())
            })?;
            if next_bytes >= floor_guard.0 {
                floor_guard.0 = next_bytes;
                floor_guard.1 = floor_guard.1.max(next_codes);
                floor_guard.2 = next_digest;
            }
        }
        Ok(())
    }

    /// Ensure the active `ethrexdb` head matches `(parent_block_number, parent_block_hash,
    /// parent_state_root)`. If the requested parent is an earlier ancestor inside the unsealed
    /// reorg window (e.g. a 1-block or multi-block reorg), atomically rolls `ethrexdb` back to
    /// that common ancestor before extending. Fails closed if the parent is unknown or sealed.
    fn ensure_parent_head(
        &self,
        store: &EthrexStateStore,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
    ) -> Result<BlockId, StoreError> {
        let expected_parent = BlockId {
            number: parent_block_number,
            hash: H256(parent_block_hash.0),
            state_root: H256(parent_state_root.0),
        };
        let current_head = store.database().head_block();
        if current_head == expected_parent {
            return Ok(current_head);
        }
        // Freshly initialized empty block-0 DBs before genesis hash binding use `H256::ZERO`.
        if current_head.number == 0
            && parent_block_number == 0
            && current_head.hash == H256::ZERO
            && current_head.state_root == expected_parent.state_root
        {
            return Ok(current_head);
        }
        let rolled = store.rollback_to_block(expected_parent).map_err(|e| {
            StoreError::Custom(format!(
                "ethrexdb v2 parent mismatch (db head={} blk={} hash={}; requested={} blk={} hash={}): {e}",
                current_head.state_root,
                current_head.number,
                current_head.hash,
                expected_parent.state_root,
                expected_parent.number,
                expected_parent.hash,
            ))
        })?;
        info!(
            old_head_number = current_head.number,
            old_head_hash = %current_head.hash,
            new_head_number = rolled.number,
            new_head_hash = %rolled.hash,
            new_head_state_root = %rolled.state_root,
            "Rolled back ethrexdb v2 head to common ancestor for reorg"
        );
        Ok(rolled)
    }

    /// Reads the durable canonical target from RocksDB while the caller holds `v2_branch_lock`
    /// (preventing concurrent FCU canonical metadata writes), verifying that the target block's
    /// `HEADERS` row exists, is not an unexecuted ACCEPTED stash, and is materialized in EthrexDB
    /// above `durable_head`.
    fn select_canonical_checkpoint_target_under_branch_lock(
        &self,
        store: &EthrexStateStore,
        explicit_target: Option<ethrex_common::H256>,
    ) -> Result<Option<(u64, ethrex_common::H256)>, StoreError> {
        let Some((head_num, head_hash)) = read_history_durable_canonical_head(&*self.history)?
        else {
            return Ok(None);
        };
        let view = self.history.begin_read()?;
        let candidate = if let Some(thash) = explicit_target {
            let header_key = thash.encode_to_vec();
            let Some(header_bytes) = view.get(HEADERS, &header_key)? else {
                return Ok(None);
            };
            let hdr = ethrex_common::types::BlockHeader::decode(&header_bytes)?;
            if hdr.number > head_num {
                return Ok(None);
            }
            let canon_hash = view
                .get(CANONICAL_BLOCK_HASHES, &hdr.number.to_le_bytes())?
                .and_then(|bytes| ethrex_common::H256::decode(&bytes).ok());
            if canon_hash != Some(thash) {
                return Ok(None);
            }
            let not_stashed = view
                .get(MISC_VALUES, &crate::store::stashed_accepted_key(thash))?
                .is_none();
            not_stashed.then_some((hdr.number, thash))
        } else {
            let header_key = head_hash.encode_to_vec();
            let block_committed = view.get(HEADERS, &header_key)?.is_some()
                && view
                    .get(MISC_VALUES, &crate::store::stashed_accepted_key(head_hash))?
                    .is_none();
            block_committed.then_some((head_num, head_hash))
        };
        let Some((tnum, thash)) = candidate else {
            return Ok(None);
        };
        let target = H256(thash.0);
        if store.database().durable_head().block.hash == target {
            return Ok(None);
        }
        let Ok(snap) = store.database().begin_read(At::BlockHash(target)) else {
            return Ok(None);
        };
        let ok = snap.block().number == tnum && snap.block().hash == target;
        drop(snap);
        Ok(ok.then_some((tnum, thash)))
    }

    /// Unified canonical checkpoint advancement adhering strictly to
    /// `ckpt_lock -> v2_branch_lock -> pub_fence -> in_flight_ckpt_target`.
    ///
    /// Atomically selects and locks the canonical target under `v2_branch_lock` by publishing
    /// `in_flight_ckpt_floor` + `in_flight_ckpt_target` BEFORE releasing `v2_branch_lock`, so no
    /// concurrent FCU can rewind canonical metadata below or off the target's subtree while
    /// sealing runs.
    fn flush_or_checkpoint_canonical(
        &self,
        explicit_target: Option<ethrex_common::H256>,
        flush_rocks: bool,
    ) -> Result<(), StoreError> {
        struct InFlightCheckpointGuard<'a> {
            floor: &'a AtomicU64,
            target: &'a Mutex<Option<(u64, ethrex_common::H256)>>,
        }
        impl Drop for InFlightCheckpointGuard<'_> {
            fn drop(&mut self) {
                self.floor.store(0, Ordering::Release);
                if let Ok(mut guard) = self.target.lock() {
                    *guard = None;
                }
            }
        }

        let _ckpt_guard = self
            .ckpt_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb ckpt_lock poisoned".to_string()))?;

        let (selected, store) = {
            let _branch_guard = self
                .v2_branch_lock
                .lock()
                .map_err(|_| StoreError::LockError)?;
            let store = self.state_store();
            let op_dir = self.verified_op_dir()?;
            #[cfg(unix)]
            let active_live_inode = self.active_state_inode.lock().ok().and_then(|g| *g);
            #[cfg(not(unix))]
            let active_live_inode: Option<(u64, u64)> = None;
            let pending_prev_inode = self
                .pending_prev_store
                .lock()
                .ok()
                .and_then(|g| g.as_ref().and_then(|p| p.state_inode));
            let manifest_clear = try_reconcile_committed_pivot_manifest(
                op_dir,
                &*self.history,
                Some(&store),
                active_live_inode,
                pending_prev_inode,
            )?;
            if manifest_clear && let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                *prev_slot = None;
            }
            let selected = if manifest_clear && store.database().is_format_v2() {
                self.select_canonical_checkpoint_target_under_branch_lock(&store, explicit_target)?
            } else {
                None
            };
            if let Some((tnum, thash)) = selected {
                self.in_flight_ckpt_floor.store(tnum, Ordering::Release);
                let mut target_guard = self
                    .in_flight_ckpt_target
                    .lock()
                    .map_err(|_| StoreError::LockError)?;
                *target_guard = Some((tnum, thash));
            }
            (selected, store)
        };

        let _in_flight_guard = selected.map(|_| InFlightCheckpointGuard {
            floor: &self.in_flight_ckpt_floor,
            target: &self.in_flight_ckpt_target,
        });

        let _fence = self.pub_fence.acquire_shared()?;
        if flush_rocks {
            self.flush_code_slab_and_sync_history(&store, true, true)?;
        } else if selected.is_some() {
            // Ensure CodeSlab and sidecar WAL (canonical metadata + durable CodeSlab floor) are
            // fsynced BEFORE advancing EthrexDB's durable base so a power loss can never leave
            // EthrexDB ahead of canonical metadata or referencing truncated/missing bytecode.
            self.flush_code_slab_and_sync_history(&store, false, true)?;
        }

        if let Some((tnum, thash)) = selected {
            let target = H256(thash.0);
            if store.database().durable_head().block.hash != target
                && let Err(err) = store.database().checkpoint_through(target)
            {
                // EthrexDB's `checkpoint_through` advances its internal ring seal (`seal_through`)
                // before page write/fsync I/O. Latch `sealed_rollback_floor` monotonically on
                // failure so `inline_merkle_v2_rollback_floor()` and
                // `inline_merkle_v2_can_extend_block()` never report blocks below the sealed
                // boundary as rollbackable.
                self.sealed_rollback_floor.fetch_max(tnum, Ordering::AcqRel);
                return Err(map_db_err(err));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_inline_merkle_v2_inner(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        accounts: BulkAccountIter<'_>,
        slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<StagedEthrexDbPivot, StoreError> {
        self.stage_inline_merkle_v2_with_builder(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            |staging_store, staging_cfg, expected_db_root| {
                let source_err: RefCell<Option<StoreError>> = RefCell::new(None);
                let accounts_iter = accounts.map(|res| match res {
                    Ok((acct_hash, st)) => Ok::<_, BulkError>((
                        AccountHash(H256(acct_hash.0)),
                        AccountState {
                            nonce: st.nonce,
                            balance: convert_u256_to_db(st.balance),
                            code_hash: H256(st.code_hash.0),
                            storage_root: H256(st.storage_root.0),
                        },
                    )),
                    Err(e) => {
                        let msg = e.to_string();
                        let mut guard = source_err.borrow_mut();
                        if guard.is_none() {
                            *guard = Some(e);
                        }
                        Err(BulkError::Io(IoError::Injected(msg)))
                    }
                });

                let open_slots = |acct: AccountHash| {
                    let h = ethrex_common::H256::from(acct.0.0);
                    match slot_opener.open_slots(h) {
                        Ok(iter) => Ok::<_, BulkError>(iter.map(|res| match res {
                            Ok((slot_hash, val)) => Ok::<_, BulkError>((
                                SlotHash(H256(slot_hash.0)),
                                convert_u256_to_db(val),
                            )),
                            Err(e) => {
                                let msg = e.to_string();
                                let mut guard = source_err.borrow_mut();
                                if guard.is_none() {
                                    *guard = Some(e);
                                }
                                Err(BulkError::Io(IoError::Injected(msg)))
                            }
                        })),
                        Err(e) => {
                            let msg = e.to_string();
                            let mut guard = source_err.borrow_mut();
                            if guard.is_none() {
                                *guard = Some(e);
                            }
                            Err(BulkError::Io(IoError::Injected(msg)))
                        }
                    }
                };

                let build_res = Database::bulk_load_v6_streaming_bounded(
                    staging_store,
                    staging_cfg,
                    block_number,
                    H256(block_hash.0),
                    expected_db_root,
                    BulkConfig::default(),
                    accounts_iter,
                    open_slots,
                );
                if let Some(err) = source_err.into_inner() {
                    return Err(err);
                }
                build_res.map_err(map_db_err)
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn bulk_load_inline_merkle_v2_inner(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        accounts: BulkAccountIter<'_>,
        slot_opener: &dyn FlatStateSlotOpener,
        keep_manifest: bool,
    ) -> Result<ethrex_common::H256, StoreError> {
        let staged = self.stage_inline_merkle_v2_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            accounts,
            slot_opener,
        )?;
        self.activate_staged_ethrexdb_pivot(staged, keep_manifest)
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_inline_merkle_v2_sharded_inner(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        source: &dyn ShardedFlatStateSource,
    ) -> Result<StagedEthrexDbPivot, StoreError> {
        self.stage_inline_merkle_v2_with_builder(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            |staging_store, staging_cfg, expected_db_root| {
                let source_err: Mutex<Option<StoreError>> = Mutex::new(None);
                let source_err_ref = &source_err;
                fn record_source_err(slot: &Mutex<Option<StoreError>>, e: StoreError) -> BulkError {
                    let msg = e.to_string();
                    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.is_none() {
                        *guard = Some(e);
                    }
                    BulkError::Io(IoError::Injected(msg))
                }

                // Legacy `bulk_load_v6_sharded_parallel` uses EthrexDB's default per-category
                // scratch budgets (capped at 256 MiB each = 512 MiB aggregate across 16 workers),
                // so preserve the pre-Phase-6 16-worker cap here. The Phase 6
                // `V6ShardedBulkSession` path uses explicit 4+4 MiB/worker budgets up to 32
                // workers (<= 256 MiB total).
                let bulk_workers = compute_max_bulk_workers().min(16);
                let bulk_cfg = BulkConfig::default().with_workers(bulk_workers);
                let shard_ranges = source.shard_ranges();

                let build_res = Database::bulk_load_v6_sharded_parallel(
                    staging_store,
                    staging_cfg,
                    block_number,
                    H256(block_hash.0),
                    expected_db_root,
                    bulk_cfg,
                    shard_ranges,
                    |shard_idx, b_lo, b_hi| {
                        let (accounts, mut opener) = source
                            .open_shard(shard_idx, b_lo, b_hi)
                            .map_err(|e| record_source_err(source_err_ref, e))?;
                        let accounts_iter = accounts.map(move |res| match res {
                            Ok((acct_hash, st)) => Ok::<_, BulkError>((
                                AccountHash(H256(acct_hash.0)),
                                AccountState {
                                    nonce: st.nonce,
                                    balance: convert_u256_to_db(st.balance),
                                    code_hash: H256(st.code_hash.0),
                                    storage_root: H256(st.storage_root.0),
                                },
                            )),
                            Err(e) => Err(record_source_err(source_err_ref, e)),
                        });
                        let open_slots = move |acct: AccountHash| {
                            let h = ethrex_common::H256::from(acct.0.0);
                            match opener.open_slots(h) {
                                Ok(iter) => Ok::<_, BulkError>(iter.map(move |res| match res {
                                    Ok((slot_hash, val)) => Ok::<_, BulkError>((
                                        SlotHash(H256(slot_hash.0)),
                                        convert_u256_to_db(val),
                                    )),
                                    Err(e) => Err(record_source_err(source_err_ref, e)),
                                })),
                                Err(e) => Err(record_source_err(source_err_ref, e)),
                            }
                        };
                        Ok::<_, BulkError>((accounts_iter, open_slots))
                    },
                );
                if let Some(err) = source_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
                    return Err(err);
                }
                build_res.map_err(map_db_err)
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn bulk_load_inline_merkle_v2_sharded_inner(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        source: &dyn ShardedFlatStateSource,
        keep_manifest: bool,
    ) -> Result<ethrex_common::H256, StoreError> {
        let staged = self.stage_inline_merkle_v2_sharded_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            source,
        )?;
        self.activate_staged_ethrexdb_pivot(staged, keep_manifest)
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_inline_merkle_v2_with_builder<B>(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        build_db: B,
    ) -> Result<StagedEthrexDbPivot, StoreError>
    where
        B: FnOnce(
            Arc<dyn PageStore>,
            Config,
            Option<H256>,
        ) -> Result<(Database, ethrexdb::BulkLoadStats, H256), StoreError>,
    {
        // Pause any background `.sflt` scan while staging a bulk-load pivot so it cannot overlap
        // peak snap-sync RSS/I/O on memory-constrained nodes.
        let _sflt_pause = self.auto_sflt.pause_and_join();
        let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
        // Duplicate the originating pinned datadir descriptor into `StagedEthrexDbPivot` so
        // `/proc/self/fd/<fd>` staging paths and `StagingFileGuard` drop cleanup remain pinned and
        // immune to fd-number reuse even if the originating backend drops before the staged handle!
        #[cfg(unix)]
        let origin_dir_fd = match self.history.pinned_datadir_fd() {
            Some(fd) => Some(
                rustix::fs::openat(
                    fd,
                    ".",
                    rustix::fs::OFlags::RDONLY
                        | rustix::fs::OFlags::DIRECTORY
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                )
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "failed duplicating pinned datadir fd for staged pivot: {e}"
                    ))
                })?,
            ),
            None => None,
        };
        let staging_base: PathBuf = {
            #[cfg(target_os = "linux")]
            {
                if let Some(ref ofd) = origin_dir_fd {
                    use std::os::fd::AsRawFd;
                    use std::os::unix::fs::MetadataExt;
                    let proc_path = PathBuf::from(format!("/proc/self/fd/{}", ofd.as_raw_fd()));
                    if let (Ok(pm), Some(exp)) =
                        (std::fs::metadata(&proc_path), self.locked_dir_identity)
                        && (pm.dev(), pm.ino()) == exp
                    {
                        proc_path
                    } else {
                        self.verified_op_dir()?.to_path_buf()
                    }
                } else {
                    self.verified_op_dir()?.to_path_buf()
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                self.verified_op_dir()?.to_path_buf()
            }
        };
        let staging_path = staging_base.join(format!(
            "{ETHREXDB_STATE_FILENAME}.staging.{}.{nonce}",
            std::process::id()
        ));
        let bulk_io_workers = compute_bulk_io_workers(self.workers);
        let staging_io_mode = self.io_mode.staging_mode();
        let mut staging_guard = StagingFileGuard::new_disarmed(staging_path.clone());
        let (staging_store, _, initial_staging_id) = create_exclusive_page_store_with_params(
            &staging_path,
            staging_io_mode,
            self.queue_depth,
            bulk_io_workers,
        )
        .map_err(|e| StoreError::Custom(format!("staging create: {e}")))?;
        #[cfg(unix)]
        let initial_staging_id = initial_staging_id.ok_or_else(|| {
            StoreError::Custom(format!(
                "missing creation inode identity for newly created staging file {}",
                staging_path.display()
            ))
        })?;
        #[cfg(unix)]
        staging_guard.arm_with_id(initial_staging_id);
        #[cfg(not(unix))]
        {
            let _ = initial_staging_id;
            staging_guard.arm();
        }

        // Keep staging cache small so bulk ingestion does not double runtime page-cache RSS.
        let staging_cfg = Config::default()
            .cache_bytes(32 * 1024 * 1024)
            .pin_upper_branches(false)
            .preallocate_page_frames(false)
            .disable_storage_row_cache()
            .async_checkpoint(false)
            .auto_checkpoint(false);

        // Stitch all 256 per-shard hot-verified Merkle summaries into the top-level fanout,
        // verify the stitched fanout pages and exact expected state root fail-closed, and fsync
        // before runtime open (post-verification silent bitrot of previously verified leaf pages
        // before activation is outside the bulk-load verification boundary and is detected on
        // runtime page CRC32C reads).
        let expected_db_root = expected_state_root.map(|r| H256(r.0));
        let build_t0 = std::time::Instant::now();
        let (staging_db, stats, computed_root) =
            build_db(staging_store, staging_cfg, expected_db_root)?;
        let computed_h256 = ethrex_common::H256::from(computed_root.0);
        if let Some(expected) = expected_state_root
            && computed_h256 != expected
        {
            let _ = staging_db.shutdown();
            drop(staging_db);
            return Err(StoreError::StateRootMismatch(Box::new((
                expected,
                computed_h256,
            ))));
        }
        staging_db.shutdown().map_err(map_db_err)?;
        drop(staging_db);
        let build_ms = build_t0.elapsed().as_secs_f64() * 1000.0;

        let expected_head = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: computed_root,
        };

        // Stage the `.lidx` guard BEFORE verification so we can overlap `.lidx` build + save
        // concurrently with `verify_inline_merkle_v2()` on the same 16-worker buffered `verify_db`
        // (and auto-clean both staging files on any verification or open error).
        let staging_lidx_path = default_lidx_path(&staging_path);
        let mut staging_lidx_guard = StagingFileGuard::new_disarmed(staging_lidx_path.clone());
        let mut staged_lidx_saved = false;
        #[cfg(unix)]
        let mut staged_lidx_id: Option<(u64, u64)> = None;

        let verify_t0 = std::time::Instant::now();
        let mut lidx_ms = 0.0f64;
        let mut parallel_verify_lidx = false;
        if verify_merkle_after_load {
            let (verify_store, _) = open_page_store_with_params(
                &staging_path,
                PageStoreOpenMode::OpenExisting,
                staging_io_mode,
                self.queue_depth,
                bulk_io_workers,
            )
            .map_err(|e| StoreError::Custom(format!("reopen staging for verify: {e}")))?;
            let verify_db = Database::open(verify_store, staging_cfg).map_err(map_db_err)?;
            if verify_db.head_block() != expected_head {
                let actual = verify_db.head_block();
                let _ = verify_db.shutdown();
                return Err(StoreError::Custom(format!(
                    "staging head metadata mismatch: expected {expected_head:?}, got {actual:?}"
                )));
            }
            // Overlap read-only `verify_inline_merkle_v2()` and `.lidx` build+save on the same
            // pre-activation `verify_db` (16 io_uring workers, buffered hot OS page cache) when
            // `.lidx` is enabled: both take `&self` over the immutable on-disk snapshot with zero
            // lock contention.
            let (verify_res, built_lidx_ms, parallel_ok, saved_now) = if self.lidx_enabled {
                let lidx_enabled = self.lidx_enabled;
                std::thread::scope(|s| {
                    let lidx_spawn = std::thread::Builder::new()
                        .name("ethrexdb-lidx-stage".to_string())
                        .spawn_scoped(s, || {
                            let lidx_t0 = std::time::Instant::now();
                            let saved = attach_or_build_leaf_directory(
                                &verify_db,
                                &staging_lidx_path,
                                false,
                                true,
                                lidx_enabled,
                            );
                            (lidx_t0.elapsed().as_secs_f64() * 1000.0, saved)
                        });
                    match lidx_spawn {
                        Ok(lidx_handle) => {
                            let v_res = verify_db.verify_inline_merkle_v2().map_err(map_db_err);
                            match lidx_handle.join() {
                                Ok((l_ms, saved)) => (v_res, l_ms, true, saved),
                                Err(_) => {
                                    warn!(
                                        lidx_path = %staging_lidx_path.display(),
                                        "parallel staged .lidx builder panicked; falling back to sequential build on runtime open"
                                    );
                                    (v_res, 0.0, false, false)
                                }
                            }
                        }
                        Err(spawn_err) => {
                            warn!(
                                err = %spawn_err,
                                "failed to spawn parallel staged .lidx builder thread; falling back to sequential build on runtime open"
                            );
                            let v_res = verify_db.verify_inline_merkle_v2().map_err(map_db_err);
                            (v_res, 0.0, false, false)
                        }
                    }
                })
            } else {
                (
                    verify_db.verify_inline_merkle_v2().map_err(map_db_err),
                    0.0,
                    false,
                    false,
                )
            };
            parallel_verify_lidx = parallel_ok;
            lidx_ms = built_lidx_ms;
            if saved_now {
                #[cfg(unix)]
                if let Ok(lm) = std::fs::symlink_metadata(&staging_lidx_path)
                    && lm.file_type().is_file()
                {
                    use std::os::unix::fs::MetadataExt;
                    let id = (lm.dev(), lm.ino());
                    if lm.nlink() == 1 && !crate::store::is_active_process_lock_inode(id) {
                        staging_lidx_guard.arm_with_id(id);
                        staged_lidx_id = Some(id);
                        staged_lidx_saved = true;
                    }
                }
                #[cfg(not(unix))]
                {
                    staging_lidx_guard.arm();
                    staged_lidx_saved = true;
                }
            }
            let shutdown_res = verify_db.shutdown().map_err(map_db_err);
            drop(verify_db);
            let verified_root = verify_res?;
            shutdown_res?;
            if verified_root != computed_root {
                return Err(StoreError::Custom(format!(
                    "ethrexdb verify_inline_merkle_v2 mismatch: expected {computed_root}, got {verified_root}"
                )));
            }
        }
        let verify_ms = verify_t0.elapsed().as_secs_f64() * 1000.0;

        // Pin a descriptor to `staging_path` (`O_NOFOLLOW | O_NONBLOCK` on Unix; `read + write` on
        // Windows so `FlushFileBuffers` succeeds!), fsync it, capture its exact `(dev, ino)` and
        // physical length, bind `staging_guard` to that exact inode, and on Linux open the runtime
        // database DIRECTLY through `/proc/self/fd/<fd>` (with flock + identity verification) so
        // activation can NEVER bind to a different inode than `new_db`!
        let fsync_t0 = std::time::Instant::now();
        let (staged_state_file, staged_state_len, staged_state_id) = {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true);
            #[cfg(not(unix))]
            opts.write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(
                    (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
                );
            }
            let f = opts.open(&staging_path).map_err(|e| {
                StoreError::Custom(format!(
                    "pin staged ethrexdb state {}: {e}",
                    staging_path.display()
                ))
            })?;
            f.sync_all()
                .map_err(|e| StoreError::Custom(format!("fsync staging file: {e}")))?;
            let meta = f.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "fstat staged ethrexdb state {}: {e}",
                    staging_path.display()
                ))
            })?;
            if !meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "staged ethrexdb state {} is not a regular file",
                    staging_path.display()
                )));
            }
            #[cfg(unix)]
            let id = {
                use rustix::fs::{FlockOperation, flock};
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Err(StoreError::Custom(format!(
                        "staged ethrexdb state {} has unexpected nlink={}",
                        staging_path.display(),
                        meta.nlink()
                    )));
                }
                flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                    StoreError::Custom(format!(
                        "staged ethrexdb state {} is unexpectedly locked before runtime open: {e}",
                        staging_path.display()
                    ))
                })?;
                flock(&f, FlockOperation::Unlock).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed unlocking pre-open probe on staged ethrexdb state {}: {e}",
                        staging_path.display()
                    ))
                })?;
                (meta.dev(), meta.ino())
            };
            #[cfg(not(unix))]
            let id = (0u64, 0u64);
            (f, meta.len(), id)
        };
        #[cfg(unix)]
        {
            if staged_state_id != initial_staging_id {
                return Err(StoreError::Custom(format!(
                    "staged ethrexdb state {} changed inode between creation and fsync",
                    staging_path.display()
                )));
            }
            staging_guard.arm_with_id(staged_state_id);
        }
        #[cfg(not(unix))]
        let _ = staged_state_id;
        let fsync_ms = fsync_t0.elapsed().as_secs_f64() * 1000.0;

        // Open and validate the staged database in its intended runtime configuration BEFORE
        // touching the live destination file so runtime open failures can NEVER split disk
        // state from live in-memory state (POSIX preserves open inodes across atomic rename).
        // On Linux, open directly through `/proc/self/fd/<fd>` of `staged_state_file` (when
        // verified to match `staged_state_id`) so `new_db` binds to the EXACT pinned inode!
        let open_t0 = std::time::Instant::now();
        let existing_store = self.state_store();
        self.flush_code_slab_and_sync_history(&existing_store, false, false)?;
        let existing_code_slab = existing_store.code_slab();
        let runtime_open_path = {
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                use std::os::unix::fs::MetadataExt;
                let proc_p =
                    PathBuf::from(format!("/proc/self/fd/{}", staged_state_file.as_raw_fd()));
                if let Ok(pm) = std::fs::metadata(&proc_p)
                    && (pm.dev(), pm.ino()) == staged_state_id
                {
                    proc_p
                } else {
                    staging_path.clone()
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                staging_path.clone()
            }
        };
        let new_db = open_existing_database_with_mode(
            &runtime_open_path,
            self.base_cfg,
            self.io_mode,
            self.queue_depth,
            self.workers,
        )?;
        if new_db.head_block() != expected_head {
            let actual = new_db.head_block();
            let _ = new_db.shutdown();
            return Err(StoreError::Custom(format!(
                "runtime-opened staging head mismatch: expected {expected_head:?}, got {actual:?}"
            )));
        }
        // Prove `new_db` holds the exclusive `flock` on THAT EXACT pre-pinned `staged_state_file`
        // inode and that `staging_path` has not been substituted or resized!
        #[cfg(unix)]
        {
            use rustix::fs::{FlockOperation, flock};
            use std::os::unix::fs::MetadataExt;
            match flock(&staged_state_file, FlockOperation::NonBlockingLockExclusive) {
                Err(e) if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN => {}
                Ok(()) => {
                    let _ = flock(&staged_state_file, FlockOperation::Unlock);
                    let _ = new_db.shutdown();
                    return Err(StoreError::Custom(format!(
                        "runtime-opened staged ethrexdb {} does not hold lock on pre-pinned staging inode",
                        staging_path.display()
                    )));
                }
                Err(e) => {
                    let _ = new_db.shutdown();
                    return Err(StoreError::Custom(format!(
                        "failed verifying runtime lock on staged ethrexdb {}: {e}",
                        staging_path.display()
                    )));
                }
            }
            let post_meta = std::fs::symlink_metadata(&staging_path).map_err(|e| {
                let _ = new_db.shutdown();
                StoreError::Custom(format!(
                    "stat staged ethrexdb {} after runtime open: {e}",
                    staging_path.display()
                ))
            })?;
            if post_meta.file_type().is_symlink()
                || !post_meta.file_type().is_file()
                || (post_meta.dev(), post_meta.ino()) != staged_state_id
                || post_meta.nlink() != 1
                || post_meta.len() != staged_state_len
            {
                let _ = new_db.shutdown();
                return Err(StoreError::Custom(format!(
                    "staged ethrexdb {} changed identity or length during runtime open",
                    staging_path.display()
                )));
            }
        }
        // Load the already-built `.lidx` sidecar (with full identity verification) when built
        // concurrently during verification, or build & stage it now if verification was skipped
        // or the sidecar was not created.
        let lidx_attach_t0 = std::time::Instant::now();
        let saved_on_attach = attach_or_build_leaf_directory(
            &new_db,
            &staging_lidx_path,
            staged_lidx_saved,
            true,
            self.lidx_enabled,
        );
        let lidx_attach_ms = lidx_attach_t0.elapsed().as_secs_f64() * 1000.0;
        if saved_on_attach {
            #[cfg(unix)]
            if let Ok(lm) = std::fs::symlink_metadata(&staging_lidx_path)
                && lm.file_type().is_file()
            {
                use std::os::unix::fs::MetadataExt;
                let id = (lm.dev(), lm.ino());
                if lm.nlink() == 1 && !crate::store::is_active_process_lock_inode(id) {
                    staging_lidx_guard.arm_with_id(id);
                    staged_lidx_id = Some(id);
                    staged_lidx_saved = true;
                }
            }
            #[cfg(not(unix))]
            {
                staging_lidx_guard.arm();
                staged_lidx_saved = true;
            }
        }
        if !parallel_verify_lidx {
            lidx_ms = lidx_attach_ms;
        }
        let staged_lidx_ready = staged_lidx_saved;
        let open_ms = open_t0.elapsed().as_secs_f64() * 1000.0;
        info!(
            block_number,
            build_ms = format_args!("{build_ms:.1}"),
            verify_ms = format_args!("{verify_ms:.1}"),
            lidx_ms = format_args!("{lidx_ms:.1}"),
            lidx_attach_ms = format_args!("{lidx_attach_ms:.1}"),
            fsync_ms = format_args!("{fsync_ms:.1}"),
            open_ms = format_args!("{open_ms:.1}"),
            parallel_verify_lidx,
            staged_lidx_ready,
            "EthrexDB v6 bulk-load staging sub-phase timings"
        );
        let new_state_store = Arc::new(EthrexStateStore::with_shared_code_slab(
            new_db,
            existing_code_slab,
        ));

        Ok(StagedEthrexDbPivot {
            origin_backend_id: self.backend_instance_id,
            new_state_store,
            owner_token: Arc::clone(&self.instance_token),
            _staged_state_file: staged_state_file,
            #[cfg(unix)]
            staged_state_id,
            staged_state_len,
            staging_path,
            staging_lidx_path,
            staging_guard,
            staging_lidx_guard,
            #[cfg(unix)]
            staged_lidx_id,
            #[cfg(unix)]
            _origin_dir_fd: origin_dir_fd,
            staged_lidx_ready,
            block_number,
            block_hash,
            computed_h256,
            stats,
            verify_ms,
            fsync_ms,
            verify_merkle_after_load,
            _datadir_lock: self._datadir_lock.clone(),
        })
    }

    fn open_inline_merkle_v2_sharded_bulk_session_inner(
        &self,
        shard_ranges: &[(u8, u8)],
    ) -> Result<EthrexDbShardedBulkSession, StoreError> {
        let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
        let staging_path = self.dir.join(format!(
            "{ETHREXDB_STATE_FILENAME}.staging.{}.{nonce}",
            std::process::id()
        ));
        let bulk_io_workers = compute_bulk_io_workers(self.workers);
        let staging_io_mode = self.io_mode.staging_mode();
        let mut staging_guard = StagingFileGuard::new_disarmed(staging_path.clone());
        let (staging_store, _, initial_staging_id) = create_exclusive_page_store_with_params(
            &staging_path,
            staging_io_mode,
            self.queue_depth,
            bulk_io_workers,
        )
        .map_err(|e| StoreError::Custom(format!("sharded bulk session staging create: {e}")))?;
        #[cfg(unix)]
        let initial_staging_id = initial_staging_id.ok_or_else(|| {
            StoreError::Custom(format!(
                "missing creation inode identity for newly created sharded staging file {}",
                staging_path.display()
            ))
        })?;
        #[cfg(unix)]
        staging_guard.arm_with_id(initial_staging_id);
        #[cfg(not(unix))]
        {
            let _ = initial_staging_id;
            staging_guard.arm();
        }

        let staging_cfg = Config::default()
            .cache_bytes(32 * 1024 * 1024)
            .pin_upper_branches(false)
            .preallocate_page_frames(false)
            .disable_storage_row_cache()
            .async_checkpoint(false)
            .auto_checkpoint(false);

        let max_bulk_workers = compute_max_bulk_workers();
        let bulk_cfg = BulkConfig::default().with_workers(max_bulk_workers);
        let is_confirmed_utility = crate::store::detected_memory_limit_bytes()
            .is_some_and(|limit| limit > 40 * 1024 * 1024 * 1024);
        // Bound EthrexDB anchor + bucket-account scratch explicitly per worker regardless of host
        // core count so even a 32-worker final burst stays comfortably below the 5.0–5.2 GiB Snap
        // Sync VmHWM ceiling alongside staging readers & rewind caches:
        // - Confirmed > 40 GiB UTILITY with > 16 workers: 4 MiB + 4 MiB = 8 MiB/worker
        //   (<= 32 MiB for 4 bg workers, <= 256 MiB for 32 burst workers).
        // - Confirmed > 40 GiB UTILITY with <= 16 workers: 8 MiB + 8 MiB = 16 MiB/worker
        //   (<= 256 MiB for 16 burst workers).
        // - <= 40 GiB SIGMA or unknown memory limit: 16 MiB + 16 MiB = 32 MiB/worker
        //   (<= 64 MiB for 2 bg workers, <= 256 MiB for 8 burst workers).
        let per_worker_budget = if !is_confirmed_utility {
            16 * 1024 * 1024
        } else if max_bulk_workers > 16 {
            4 * 1024 * 1024
        } else {
            8 * 1024 * 1024
        };
        let session = V6ShardedBulkSession::create_with_budgets(
            staging_store,
            staging_cfg,
            bulk_cfg,
            shard_ranges,
            per_worker_budget,
            per_worker_budget,
        )
        .map_err(map_db_err)?;

        Ok(EthrexDbShardedBulkSession {
            session,
            owner_token: Arc::clone(&self.instance_token),
            owner_dir: self.dir.clone(),
            staging_path,
            staging_guard,
            max_bulk_workers,
            shard_ranges: shard_ranges.to_vec(),
            _datadir_lock: self._datadir_lock.clone(),
        })
    }

    fn finish_inline_merkle_v2_sharded_bulk_session_inner(
        &self,
        session_handle: EthrexDbShardedBulkSession,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
    ) -> Result<StagedEthrexDbPivot, StoreError> {
        // Validate instance ownership BEFORE destructuring `session_handle` so an early-return
        // drop still destroys `session` before `staging_guard` (preserving PageStore close order).
        if !Arc::ptr_eq(&session_handle.owner_token, &self.instance_token) {
            let owner_dir = session_handle.owner_dir.display().to_string();
            drop(session_handle);
            return Err(StoreError::Custom(format!(
                "sharded bulk session belongs to backend instance at {owner_dir} but finish was called on {}",
                self.dir.display()
            )));
        }
        let EthrexDbShardedBulkSession {
            session,
            staging_path,
            staging_guard,
            ..
        } = session_handle;

        // Pause any background `.sflt` scan across finalization & runtime open so it cannot
        // contend with peak snap-sync RSS/I/O.
        let _sflt_pause = self.auto_sflt.pause_and_join();

        // Stitch all 256 per-shard hot-verified Merkle summaries into the top-level fanout,
        // verify the stitched fanout pages and exact expected state root fail-closed, and fsync
        // before runtime open (post-verification silent bitrot of previously verified leaf pages
        // before activation is outside the bulk-load verification boundary and is detected on
        // runtime page CRC32C reads).
        let expected_db_root = expected_state_root.map(|r| H256(r.0));
        let finish_t0 = std::time::Instant::now();
        let completed_shards = session.completed_shards();
        let (staging_db, stats, computed_root) = session
            .finish(block_number, H256(block_hash.0), expected_db_root)
            .map_err(|e| match e {
                ethrexdb::DbError::Bulk(BulkError::StateRootMismatch { expected, actual }) => {
                    StoreError::StateRootMismatch(Box::new((
                        ethrex_common::H256::from(expected.0),
                        ethrex_common::H256::from(actual.0),
                    )))
                }
                other => map_db_err(other),
            })?;
        let computed_h256 = ethrex_common::H256::from(computed_root.0);
        if let Some(expected) = expected_state_root
            && computed_h256 != expected
        {
            let _ = staging_db.shutdown();
            drop(staging_db);
            return Err(StoreError::StateRootMismatch(Box::new((
                expected,
                computed_h256,
            ))));
        }
        staging_db.shutdown().map_err(map_db_err)?;
        drop(staging_db);
        let finish_ms = finish_t0.elapsed().as_secs_f64() * 1000.0;

        let expected_head = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: computed_root,
        };
        let staging_lidx_path = default_lidx_path(&staging_path);
        let mut staging_lidx_guard = StagingFileGuard::new_disarmed(staging_lidx_path.clone());

        // Flush staging file data durably before opening in runtime mode and pin its verified
        // descriptor + identity so activation can prove `staging_path` was not replaced.
        let fsync_t0 = std::time::Instant::now();
        let (staged_state_file, staged_state_meta) = open_regular_nofollow_lock_safe(
            &staging_path,
            false,
            true,
            "sharded staged ethrexdb state",
        )?;
        staged_state_file
            .sync_all()
            .map_err(|e| StoreError::Custom(format!("fsync sharded staging file: {e}")))?;
        #[cfg(unix)]
        let staged_state_id = {
            use std::os::unix::fs::MetadataExt;
            (staged_state_meta.dev(), staged_state_meta.ino())
        };
        let staged_state_len = staged_state_meta.len();
        let fsync_ms = fsync_t0.elapsed().as_secs_f64() * 1000.0;

        // Open and validate the staged database in its intended runtime configuration BEFORE
        // touching the live destination file.
        let open_t0 = std::time::Instant::now();
        let existing_store = self.state_store();
        existing_store.flush_code_slab().map_err(map_db_err)?;
        let existing_code_slab = existing_store.code_slab();
        let new_db = open_existing_database_with_mode(
            &staging_path,
            self.base_cfg,
            self.io_mode,
            self.queue_depth,
            self.workers,
        )?;
        if new_db.head_block() != expected_head {
            let actual = new_db.head_block();
            let _ = new_db.shutdown();
            return Err(StoreError::Custom(format!(
                "runtime-opened sharded staging head mismatch: expected {expected_head:?}, got {actual:?}"
            )));
        }
        let lidx_t0 = std::time::Instant::now();
        let saved_on_attach = attach_or_build_leaf_directory(
            &new_db,
            &staging_lidx_path,
            false,
            true,
            self.lidx_enabled,
        );
        let lidx_ms = lidx_t0.elapsed().as_secs_f64() * 1000.0;
        let mut staged_lidx_ready = false;
        #[cfg(unix)]
        let mut staged_lidx_id: Option<(u64, u64)> = None;
        if saved_on_attach {
            #[cfg(unix)]
            if let Ok(lm) = std::fs::symlink_metadata(&staging_lidx_path)
                && lm.file_type().is_file()
            {
                use std::os::unix::fs::MetadataExt;
                let id = (lm.dev(), lm.ino());
                if lm.nlink() == 1 && !crate::store::is_active_process_lock_inode(id) {
                    staging_lidx_guard.arm_with_id(id);
                    staged_lidx_id = Some(id);
                    staged_lidx_ready = true;
                }
            }
            #[cfg(not(unix))]
            {
                staging_lidx_guard.arm();
                staged_lidx_ready = true;
            }
        }
        let open_ms = open_t0.elapsed().as_secs_f64() * 1000.0;
        let physical_mb = (stats.total_pages.saturating_mul(4096)) / (1024 * 1024);
        info!(
            block_number,
            completed_shards,
            entries = stats.entries,
            total_pages = stats.total_pages,
            physical_mb,
            finish_ms = format_args!("{finish_ms:.1}"),
            fsync_ms = format_args!("{fsync_ms:.1}"),
            lidx_ms = format_args!("{lidx_ms:.1}"),
            open_ms = format_args!("{open_ms:.1}"),
            staged_lidx_ready,
            "EthrexDB v6 streaming sharded bulk-load finish timings"
        );
        let new_state_store = Arc::new(EthrexStateStore::with_shared_code_slab(
            new_db,
            existing_code_slab,
        ));

        Ok(StagedEthrexDbPivot {
            origin_backend_id: self.backend_instance_id,
            new_state_store,
            owner_token: Arc::clone(&self.instance_token),
            _staged_state_file: staged_state_file,
            #[cfg(unix)]
            staged_state_id,
            staged_state_len,
            staging_path,
            staging_lidx_path,
            staging_guard,
            staging_lidx_guard,
            #[cfg(unix)]
            staged_lidx_id,
            #[cfg(unix)]
            _origin_dir_fd: None,
            staged_lidx_ready,
            block_number,
            block_hash,
            computed_h256,
            stats,
            verify_ms: finish_ms,
            fsync_ms,
            verify_merkle_after_load: true,
            _datadir_lock: self._datadir_lock.clone(),
        })
    }

    fn activate_staged_ethrexdb_pivot(
        &self,
        mut staged: StagedEthrexDbPivot,
        keep_manifest: bool,
    ) -> Result<ethrex_common::H256, StoreError> {
        if !Arc::ptr_eq(&staged.owner_token, &self.instance_token)
            || staged.origin_backend_id != self.backend_instance_id
        {
            return Err(StoreError::Custom(format!(
                "staged ethrexdb pivot does not belong to backend instance at {}",
                self.dir.display()
            )));
        }
        let _swap_guard = self
            .swap_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb swap_lock poisoned".to_string()))?;
        // Cancel and join any background `.sflt` build BEFORE taking `ckpt_lock` / `pub_fence` so
        // the old generation cannot race its sidecar save against the pivot swap or deadlock.
        let mut sflt_pause = self.auto_sflt.pause_and_join();

        let op_dir = self.verified_op_dir()?.to_path_buf();
        let block_number = staged.block_number;
        let block_hash = staged.block_hash;
        let computed_h256 = staged.computed_h256;
        let live_path = op_dir.join(ETHREXDB_STATE_FILENAME);
        let lidx_path = default_lidx_path(&live_path);
        let prev_path = prev_state_path(&op_dir);
        let manifest_path = pivot_manifest_path(&op_dir);

        // Flush CodeSlab before taking the exclusive publication boundary.
        let cur_store = self.state_store();
        self.flush_code_slab_and_sync_history(&cur_store, false, false)?;
        drop(cur_store);

        // Exclusive publication boundary (strict lock order: swap_lock -> ckpt_lock ->
        // v2_branch_lock -> pub_fence): wait for all in-flight checkpoints, FCU commits, block
        // sessions, and rollbacks to finish before replacing the live database and bumping the
        // generation.
        let _ckpt_guard = self
            .ckpt_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb ckpt_lock poisoned".to_string()))?;
        let _branch_guard = self
            .v2_branch_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let mut excl_fence = self.pub_fence.acquire_exclusive()?;

        // If an earlier pivot installation failed after the live swap but before RocksDB
        // canonical finalization, preserve the original `.prev` backup and recorded `prev_*`
        // metadata so a retry can never overwrite the recoverable generation with an uncommitted
        // pivot. Require BOTH RocksDB AND the live EthrexDB state to match the prior manifest's
        // target before considering it committed (P0-1).
        let mut pending_manifest: Option<PivotInstallManifest> = None;
        if path_try_exists(
            &manifest_path,
            "stat pending pivot manifest before installation",
        )? {
            let raw = read_pivot_manifest_safe(&manifest_path, "pending pivot manifest")?;
            let existing: PivotInstallManifest = serde_json::from_slice(&raw)
                .map_err(|e| StoreError::Custom(format!("parse pending pivot manifest: {e}")))?;
            let live_store = self.state_store();
            let existing_committed = is_pivot_manifest_committed(&*self.history, &existing)?
                && live_state_matches_committed_manifest(&live_store, &*self.history, &existing)?;
            if existing_committed {
                #[cfg(unix)]
                let active_live_inode = self.active_state_inode.lock().ok().and_then(|g| *g);
                #[cfg(not(unix))]
                let active_live_inode: Option<(u64, u64)> = None;
                verify_live_state_file_attached(&op_dir, active_live_inode)?;
                self.history.sync_wal()?;
                // Revalidate `ethrexdb.dat` AFTER `sync_wal()` and retain `pending_prev_store`
                // until `safe_remove_prev_state_backup` succeeds so retries keep its verified inode.
                verify_live_state_file_attached(&op_dir, active_live_inode)?;
                let pending_prev_inode = self
                    .pending_prev_store
                    .lock()
                    .ok()
                    .and_then(|slot| slot.as_ref().and_then(|p| p.state_inode));
                safe_remove_prev_state_backup(&prev_path, pending_prev_inode)?;
                if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                    *prev_slot = None;
                }
                remove_file_if_exists(&manifest_path)?;
                fsync_dir(&op_dir)?;
            } else {
                if existing.has_prev
                    && !path_try_exists(
                        &prev_path,
                        "stat previous state backup for pending pivot manifest",
                    )?
                {
                    return Err(StoreError::Custom(format!(
                        "pending pivot manifest exists but backup {} is missing; refusing to overwrite",
                        prev_path.display()
                    )));
                }
                pending_manifest = Some(existing);
            }
        }
        let had_pending_manifest = pending_manifest.is_some();
        if !had_pending_manifest && let Ok(mut prev_slot) = self.pending_prev_store.lock() {
            // Clear any stale retained handle BEFORE creating `.prev` or writing the new staged
            // manifest so a failed fresh copy-fallback manifest write can never leave a stale
            // handle for a subsequent retry to reuse.
            *prev_slot = None;
        }

        let mut prev_is_hard_link = false;
        let mut prev_self_inode_opt: Option<(u64, u64)> = None;
        let mut manifest = if let Some(existing) = pending_manifest {
            PivotInstallManifest {
                phase: "staged".to_string(),
                target_block_number: block_number,
                target_block_hash: block_hash.0,
                target_state_root: computed_h256.0,
                prev_block_number: existing.prev_block_number,
                prev_block_hash: existing.prev_block_hash,
                prev_state_root: existing.prev_state_root,
                has_prev: existing.has_prev,
                pre_install_rocks_head: existing.pre_install_rocks_head,
            }
        } else {
            // Record the on-disk durable head (NOT in-memory speculative `head_block()`) because
            // `.prev` is a copy/hard-link of the on-disk `ethrexdb.dat` file, which always reopens
            // at `durable_head().block`.
            let prev_head = self.state_store().database().durable_head().block;
            let pre_install_rocks_head =
                read_history_durable_canonical_head(&*self.history)?.map(|(n, h)| (n, h.0));
            // On a fresh pivot installation (`!had_pending_manifest`), the live `ethrexdb.dat`
            // backing the active `state_store` MUST be present and match `active_state_inode` so
            // rollback can never lose its backup and leave an uncommitted pivot active.
            if !path_try_exists(&live_path, "stat live ethrexdb file before pivot backup")? {
                return Err(StoreError::Custom(format!(
                    "refusing pivot activation: active live state {} is missing before backup",
                    live_path.display()
                )));
            }
            let has_prev = true;
            // Positively prove `live_path` still refers to the EXACT active `state_store` inode
            // before creating `.prev` via hard-link OR copy fallback! Allow `nlink == 2` ONLY when
            // shared exclusively with a leftover `.prev` from an earlier aborted manifest write
            // (e.g. ENOSPC), so in-process retries cleanly replace `.prev` and proceed!
            #[cfg(unix)]
            let expected_active_inode = self
                .active_state_inode
                .lock()
                .map_err(|_| {
                    StoreError::Custom("ethrexdb active_state_inode lock poisoned".to_string())
                })?
                .ok_or_else(|| {
                    StoreError::Custom(
                        "missing active state inode identity before pivot backup".to_string(),
                    )
                })?;
            let (src_live_fd, live_id_opt) = pin_and_validate_recovery_state_file(
                &live_path,
                Some(&prev_path),
                "live ethrexdb state for pivot backup",
            )?;
            let src_live_meta = src_live_fd.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "fstat live ethrexdb state {} for pivot backup: {e}",
                    live_path.display()
                ))
            })?;
            #[cfg(unix)]
            {
                let live_id = live_id_opt.ok_or_else(|| {
                    StoreError::Custom(format!(
                        "missing inode identity for live state {}",
                        live_path.display()
                    ))
                })?;
                if live_id != expected_active_inode {
                    return Err(StoreError::Custom(format!(
                        "refusing pivot backup: live state {} inode {:?} != active state_store inode {:?}",
                        live_path.display(),
                        live_id,
                        expected_active_inode
                    )));
                }
            }
            #[cfg(not(unix))]
            let _ = live_id_opt;
            // Prepare `.prev` durably BEFORE publishing the manifest so a crash or ENOSPC during
            // copy fallback can never leave a truncated `.prev` alongside an active manifest.
            #[cfg(unix)]
            {
                prev_self_inode_opt = Some(expected_active_inode);
            }
            safe_remove_prev_state_backup(&prev_path, prev_self_inode_opt)?;
            if std::fs::hard_link(&live_path, &prev_path).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let pmeta = std::fs::symlink_metadata(&prev_path).map_err(|e| {
                        StoreError::Custom(format!(
                            "stat hard-linked pivot backup {}: {e}",
                            prev_path.display()
                        ))
                    })?;
                    if pmeta.file_type().is_symlink()
                        || !pmeta.file_type().is_file()
                        || (pmeta.dev(), pmeta.ino()) != expected_active_inode
                    {
                        let _ = safe_remove_prev_state_backup(&prev_path, prev_self_inode_opt);
                        return Err(StoreError::Custom(format!(
                            "hard-linked pivot backup {} inode does not match active state_store inode",
                            prev_path.display()
                        )));
                    }
                }
                prev_is_hard_link = true;
                fsync_dir(&op_dir)?;
            } else {
                let prev_tmp = op_dir.join(format!(
                    "{ETHREXDB_PREV_STATE_FILENAME}.tmp.{}",
                    std::process::id()
                ));
                safe_unlink_exclusive_regular_file(&prev_tmp);
                let mut prev_tmp_guard = StagingFileGuard::new_disarmed(prev_tmp.clone());
                {
                    use std::io::Write;
                    let mut copts = std::fs::OpenOptions::new();
                    copts.create_new(true).read(true).write(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        copts.custom_flags(
                            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC).bits()
                                as i32,
                        );
                    }
                    let mut dst_file = copts.open(&prev_tmp).map_err(|e| {
                        StoreError::Custom(format!(
                            "create previous ethrexdb backup {}: {e}",
                            prev_tmp.display()
                        ))
                    })?;
                    let dmeta = dst_file.metadata().map_err(|e| {
                        StoreError::Custom(format!(
                            "fstat previous ethrexdb backup {}: {e}",
                            prev_tmp.display()
                        ))
                    })?;
                    if !dmeta.file_type().is_file() {
                        return Err(StoreError::Custom(format!(
                            "previous ethrexdb backup {} is not a regular file",
                            prev_tmp.display()
                        )));
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if dmeta.nlink() != 1 {
                            return Err(StoreError::Custom(format!(
                                "previous ethrexdb backup {} has unexpected nlink={}",
                                prev_tmp.display(),
                                dmeta.nlink()
                            )));
                        }
                        prev_tmp_guard.arm_with_id((dmeta.dev(), dmeta.ino()));
                    }
                    #[cfg(not(unix))]
                    prev_tmp_guard.arm();

                    let total_len = src_live_meta.len();
                    let mut buf = vec![0u8; 256 * 1024];
                    let mut off = 0u64;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::FileExt;
                        while off < total_len {
                            let want = (total_len - off).min(buf.len() as u64) as usize;
                            let n = src_live_fd.read_at(&mut buf[..want], off).map_err(|e| {
                                StoreError::Custom(format!(
                                    "read_at {} offset {off} for pivot backup: {e}",
                                    live_path.display()
                                ))
                            })?;
                            if n == 0 {
                                return Err(StoreError::Custom(format!(
                                    "unexpected EOF reading {} at {off}/{total_len}",
                                    live_path.display()
                                )));
                            }
                            dst_file.write_all(&buf[..n]).map_err(|e| {
                                StoreError::Custom(format!(
                                    "write pivot backup {}: {e}",
                                    prev_tmp.display()
                                ))
                            })?;
                            off += n as u64;
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        use std::io::{Read, Seek, SeekFrom};
                        let mut reader = src_live_fd.try_clone().map_err(|e| {
                            StoreError::Custom(format!(
                                "clone {} descriptor for pivot backup: {e}",
                                live_path.display()
                            ))
                        })?;
                        reader.seek(SeekFrom::Start(0)).map_err(|e| {
                            StoreError::Custom(format!(
                                "seek {} to 0 for pivot backup: {e}",
                                live_path.display()
                            ))
                        })?;
                        while off < total_len {
                            let want = (total_len - off).min(buf.len() as u64) as usize;
                            let n = reader.read(&mut buf[..want]).map_err(|e| {
                                StoreError::Custom(format!(
                                    "read {} at {off} for pivot backup: {e}",
                                    live_path.display()
                                ))
                            })?;
                            if n == 0 {
                                return Err(StoreError::Custom(format!(
                                    "unexpected EOF reading {} at {off}/{total_len}",
                                    live_path.display()
                                )));
                            }
                            dst_file.write_all(&buf[..n]).map_err(|e| {
                                StoreError::Custom(format!(
                                    "write pivot backup {}: {e}",
                                    prev_tmp.display()
                                ))
                            })?;
                            off += n as u64;
                        }
                    }
                    dst_file.sync_all().map_err(|e| {
                        StoreError::Custom(format!(
                            "fsync pivot backup {}: {e}",
                            prev_tmp.display()
                        ))
                    })?;
                }
                std::fs::rename(&prev_tmp, &prev_path).map_err(|e| {
                    StoreError::Custom(format!(
                        "commit previous ethrexdb backup {} -> {}: {e}",
                        prev_tmp.display(),
                        prev_path.display()
                    ))
                })?;
                prev_tmp_guard.disarm();
                fsync_dir(&op_dir)?;
            }
            PivotInstallManifest {
                phase: "staged".to_string(),
                target_block_number: block_number,
                target_block_hash: block_hash.0,
                target_state_root: computed_h256.0,
                prev_block_number: prev_head.number,
                prev_block_hash: prev_head.hash.0,
                prev_state_root: prev_head.state_root.0,
                has_prev,
                pre_install_rocks_head,
            }
        };
        if let Err(err) = write_pivot_manifest_atomic(&op_dir, &manifest) {
            if !had_pending_manifest {
                // `write_pivot_manifest_atomic` may fail after `rename` if `fsync_dir` failed;
                // remove BOTH the newly published manifest and `.prev` so neither is stranded!
                let _ = remove_file_if_exists(&manifest_path);
                let _ = safe_remove_prev_state_backup(&prev_path, prev_self_inode_opt);
                let _ = fsync_dir(&op_dir);
            }
            return Err(err);
        }

        let stale_lidx = default_lidx_path(&live_path);
        if let Err(e) = remove_file_if_exists(&stale_lidx) {
            warn!(
                path = %stale_lidx.display(),
                error = %e,
                "Failed to remove stale .lidx before pivot swap; continuing"
            );
        }
        let stale_sflt = default_sflt_path(&live_path);
        if let Err(e) = remove_file_if_exists(&stale_sflt) {
            warn!(
                path = %stale_sflt.display(),
                error = %e,
                "Failed to remove stale .sflt before pivot swap; continuing"
            );
        }

        let verify_staged_file_matches = |path: &Path, label: &str| -> Result<(), StoreError> {
            let meta = std::fs::symlink_metadata(path).map_err(|e| {
                StoreError::Custom(format!(
                    "stat {label} {} during pivot activation: {e}",
                    path.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "{label} {} is not a regular file",
                    path.display()
                )));
            }
            if meta.len() != staged.staged_state_len {
                return Err(StoreError::Custom(format!(
                    "{label} {} length {} != verified staged length {}",
                    path.display(),
                    meta.len(),
                    staged.staged_state_len
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if (meta.dev(), meta.ino()) != staged.staged_state_id || meta.nlink() != 1 {
                    return Err(StoreError::Custom(format!(
                        "{label} {} inode or link count changed from verified staged state",
                        path.display()
                    )));
                }
            }
            Ok(())
        };
        if let Err(e) = verify_staged_file_matches(&staged.staging_path, "staged ethrexdb state") {
            // Immediately disarm `staging_guard` so unwinding NEVER unlinks a substituted file!
            staged.staging_guard.disarm();
            if !had_pending_manifest {
                let _ = safe_remove_prev_state_backup(&prev_path, prev_self_inode_opt);
                let _ = remove_file_if_exists(&manifest_path);
                let _ = fsync_dir(&op_dir);
            }
            return Err(e);
        }

        if let Err(e) = std::fs::rename(&staged.staging_path, &live_path) {
            if !had_pending_manifest {
                let _ = safe_remove_prev_state_backup(&prev_path, prev_self_inode_opt);
                let _ = remove_file_if_exists(&manifest_path);
                let _ = fsync_dir(&op_dir);
            }
            return Err(StoreError::Custom(format!(
                "atomic rename {} -> {}: {e}",
                staged.staging_path.display(),
                live_path.display()
            )));
        }
        staged.staging_guard.disarm();

        // If durability sync, identity verification, or manifest update fails after rename, attempt
        // inode-accurate restoration (`prev_is_hard_link` reuses live `self.state_store`'s inode;
        // copy-fallback opens the copied `.prev` inode and swaps `self.state_store` upon rename).
        // If any step fails (before or after rename) or we retried over an already-pending
        // manifest, return an indeterminate activation error so the FCU path fences further
        // publication fail-closed until restart recovery reconciles the live file (or `.prev` if
        // still present).
        let post_rename = (|| -> Result<(), StoreError> {
            verify_staged_file_matches(&live_path, "activated ethrexdb state")?;
            fsync_file_and_parent(&live_path, &op_dir)?;
            manifest.phase = "activated".to_string();
            write_pivot_manifest_atomic(&op_dir, &manifest)?;
            Ok(())
        })();
        if let Err(err) = post_rename {
            let reconciled = if !had_pending_manifest
                && path_try_exists(
                    &prev_path,
                    "stat previous state backup after post-rename durability error",
                )
                .unwrap_or(false)
            {
                if prev_is_hard_link {
                    (|| -> Result<(), StoreError> {
                        std::fs::rename(&prev_path, &live_path).map_err(|e| {
                            StoreError::Custom(format!(
                                "restore hard-linked prev {} -> {}: {e}",
                                prev_path.display(),
                                live_path.display()
                            ))
                        })?;
                        fsync_file_and_parent(&live_path, &op_dir)?;
                        remove_file_if_exists(&manifest_path)?;
                        fsync_dir(&op_dir)?;
                        Ok(())
                    })()
                    .is_ok()
                } else {
                    // Copy-fallback backup has a distinct inode: open the copied `.prev` and swap
                    // `self.state_store` immediately upon rename so live memory never writes to an
                    // unlinked inode.
                    (|| -> Result<(), StoreError> {
                        let (_pinned_prev, copied_prev_id) = pin_and_validate_recovery_state_file(
                            &prev_path,
                            Some(&live_path),
                            "copied pivot backup for post-rename restore",
                        )?;
                        let existing_code_slab = self.state_store().code_slab();
                        let restored_db = open_existing_database_with_mode(
                            &prev_path,
                            self.base_cfg,
                            self.io_mode,
                            self.queue_depth,
                            self.workers,
                        )?;
                        std::fs::rename(&prev_path, &live_path).map_err(|e| {
                            StoreError::Custom(format!(
                                "restore copied prev {} -> {}: {e}",
                                prev_path.display(),
                                live_path.display()
                            ))
                        })?;
                        let restored_store = Arc::new(EthrexStateStore::with_shared_code_slab(
                            restored_db,
                            existing_code_slab,
                        ));
                        #[cfg(unix)]
                        if let Ok(mut inode_slot) = self.active_state_inode.lock() {
                            *inode_slot = copied_prev_id;
                        }
                        #[cfg(not(unix))]
                        let _ = copied_prev_id;
                        let restored_cap = restored_store.database().cache_stats().capacity_frames;
                        let old = {
                            let _swap_epoch_guard = self.hot_pages_periodic.begin_swap();
                            let old = self.state_store.swap(restored_store);
                            self.page_cache_capacity_frames
                                .store(restored_cap, Ordering::Release);
                            old
                        };
                        let restored_gen = excl_fence.bump_generation()?;
                        sflt_pause.reset_for_new_generation(restored_gen);
                        drop(old);
                        fsync_file_and_parent(&live_path, &op_dir)?;
                        remove_file_if_exists(&manifest_path)?;
                        fsync_dir(&op_dir)?;
                        Ok(())
                    })()
                    .is_ok()
                }
            } else {
                false
            };
            if reconciled {
                return Err(err);
            }
            warn!(
                error = %err,
                had_pending_manifest,
                prev_is_hard_link,
                "Post-rename durability error could not cleanly reconcile disk and live EthrexDB state; fencing fail-closed until restart recovery"
            );
            return Err(StoreError::Custom(format!(
                "ethrexdb pivot activation indeterminate after post-rename error: {err}"
            )));
        }

        let prev_sealed_floor = self.sealed_rollback_floor.load(Ordering::Acquire);
        #[cfg(unix)]
        let prev_state_inode = self
            .active_state_inode
            .lock()
            .map_err(|_| {
                StoreError::Custom("ethrexdb active_state_inode lock poisoned".to_string())
            })?
            .replace(staged.staged_state_id);
        #[cfg(not(unix))]
        let prev_state_inode: Option<(u64, u64)> = None;
        let new_cap = staged
            .new_state_store
            .database()
            .cache_stats()
            .capacity_frames;
        let old_store = {
            let _swap_epoch_guard = self.hot_pages_periodic.begin_swap();
            let old_store = self.state_store.swap(staged.new_state_store.clone());
            self.page_cache_capacity_frames
                .store(new_cap, Ordering::Release);
            old_store
        };
        let new_gen = excl_fence.bump_generation()?;
        sflt_pause.reset_for_new_generation(new_gen);
        self.commit_seq.store(block_number, Ordering::SeqCst);
        self.in_flight_ckpt_floor.store(0, Ordering::Release);
        self.sealed_rollback_floor.store(0, Ordering::Release);
        if let Ok(mut target_guard) = self.in_flight_ckpt_target.lock() {
            *target_guard = None;
        }
        if keep_manifest {
            if !had_pending_manifest && let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                // Explicitly assign `pending_prev_store` on every fresh installation (clearing any
                // stale handle from an earlier failed cleanup when this installation uses copy
                // fallback); only retries of the same pending installation preserve the existing
                // slot.
                *prev_slot = if prev_is_hard_link {
                    Some(PendingPrevStore {
                        store: old_store,
                        sealed_rollback_floor: prev_sealed_floor,
                        state_inode: prev_state_inode,
                    })
                } else {
                    None
                };
            }
        } else {
            let prev_inode = if had_pending_manifest {
                self.pending_prev_store
                    .lock()
                    .ok()
                    .and_then(|slot| slot.as_ref().and_then(|p| p.state_inode))
                    .or(prev_state_inode)
            } else {
                prev_state_inode
            };
            drop(old_store);
            self.history.sync_wal()?;
            #[cfg(unix)]
            let new_live_inode = Some(staged.staged_state_id);
            #[cfg(not(unix))]
            let new_live_inode: Option<(u64, u64)> = None;
            verify_live_state_file_attached(&op_dir, new_live_inode)?;
            // `keep_manifest == false` is used when history has NOT committed `target_block` yet:
            // remove the pivot manifest FIRST and fsync the directory so power loss before `.prev`
            // removal leaves a valid live `ethrexdb.dat` with no manifest (startup recovery
            // validates live `ethrexdb.dat` and discards `.prev`), rather than leaving an
            // uncommitted manifest with no `.prev` backup.
            remove_file_if_exists(&pivot_manifest_path(&op_dir))?;
            fsync_dir(&op_dir)?;
            safe_remove_prev_state_backup(&prev_path, prev_inode)?;
            if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                *prev_slot = None;
            }
            fsync_dir(&op_dir)?;
        }
        // Release the exclusive publication fence before moving pre-staged sidecars into place
        // (pure rename under `_swap_guard`: zero `checkpoint_lock` contention with live FCU!).
        drop(excl_fence);
        if staged.staged_lidx_ready {
            #[cfg(unix)]
            let lidx_identity_ok = match staged.staged_lidx_id {
                Some(exp_id) => {
                    use std::os::unix::fs::MetadataExt;
                    match std::fs::symlink_metadata(&staged.staging_lidx_path) {
                        Ok(m) => {
                            m.file_type().is_file()
                                && m.nlink() == 1
                                && (m.dev(), m.ino()) == exp_id
                        }
                        Err(_) => false,
                    }
                }
                None => false,
            };
            #[cfg(not(unix))]
            let lidx_identity_ok = true;
            if lidx_identity_ok {
                match std::fs::rename(&staged.staging_lidx_path, &lidx_path) {
                    Ok(()) => {
                        staged.staging_lidx_guard.disarm();
                        let _ = fsync_dir(&op_dir);
                    }
                    Err(e) => {
                        warn!(
                            src = %staged.staging_lidx_path.display(),
                            dst = %lidx_path.display(),
                            error = %e,
                            "Failed to install staged .lidx sidecar; in-memory leaf directory remains active"
                        );
                    }
                }
            } else {
                warn!(
                    src = %staged.staging_lidx_path.display(),
                    "Refusing to install staged .lidx sidecar whose identity changed before activation"
                );
                staged.staging_lidx_guard.disarm();
            }
        }

        info!(
            block_number,
            block_hash = %block_hash,
            state_root = %computed_h256,
            generation = new_gen,
            keep_manifest,
            entries = staged.stats.entries,
            total_pages = staged.stats.total_pages,
            physical_mb = staged.stats.physical_bytes / (1024 * 1024),
            elapsed_ms = staged.stats.elapsed_ms,
            verify_ms = staged.verify_ms,
            fsync_ms = staged.fsync_ms,
            verified = staged.verify_merkle_after_load,
            "Atomically activated bulk-loaded ethrexdb Format v6 state"
        );
        Ok(computed_h256)
    }
}

/// Compute bounded Format v6 bulk-load worker concurrency: up to `32` when available memory is
/// positively confirmed `> 40 GiB` (UTILITY hosts), and conservatively capped at `8` on `<= 40 GiB`
/// SIGMA hosts or when memory detection is unavailable.
fn compute_max_bulk_workers() -> usize {
    let cap = match crate::store::detected_memory_limit_bytes() {
        Some(limit) if limit > 40 * 1024 * 1024 * 1024 => 32,
        _ => 8,
    };
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(1, cap)
}

struct EthrexDbShardedBulkSession {
    // Field drop order is load-bearing: `session` MUST drop BEFORE `staging_guard` so the
    // underlying `PageStore` and `StoreLease` are released before unlinking `staging_path`.
    session: V6ShardedBulkSession,
    owner_token: Arc<()>,
    owner_dir: PathBuf,
    staging_path: PathBuf,
    staging_guard: StagingFileGuard,
    max_bulk_workers: usize,
    shard_ranges: Vec<(u8, u8)>,
    // Declared LAST so `session` and `staging_guard` finish closing and unlinking BEFORE
    // releasing `.ethrex_datadir.lock` (`LOCK_EX`).
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl ShardedBulkLoadSession for EthrexDbShardedBulkSession {
    fn max_workers(&self) -> usize {
        self.max_bulk_workers
    }

    fn completed_shards(&self) -> usize {
        self.session.completed_shards()
    }

    fn is_shard_completed(&self, shard_idx: usize) -> bool {
        self.session.is_shard_completed(shard_idx)
    }

    fn staging_file_bytes(&self) -> Option<u64> {
        std::fs::metadata(&self.staging_path).ok().map(|m| m.len())
    }

    fn build_and_verify_shard(
        &self,
        shard_idx: usize,
        source: &dyn ShardedFlatStateSource,
    ) -> Result<(), StoreError> {
        let &(b_lo, b_hi) = self.shard_ranges.get(shard_idx).ok_or_else(|| {
            StoreError::Custom(format!(
                "shard_idx {shard_idx} out of bounds for {} shards",
                self.shard_ranges.len()
            ))
        })?;
        let source_err: Mutex<Option<StoreError>> = Mutex::new(None);
        let source_err_ref = &source_err;
        fn record_err(slot: &Mutex<Option<StoreError>>, e: StoreError) -> BulkError {
            let msg = e.to_string();
            let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
            if guard.is_none() {
                *guard = Some(e);
            }
            BulkError::Io(IoError::Injected(msg))
        }

        let (accounts, mut opener) = source.open_shard(shard_idx, b_lo, b_hi)?;
        let accounts_iter = accounts.map(move |res| match res {
            Ok((acct_hash, st)) => Ok::<_, BulkError>((
                AccountHash(H256(acct_hash.0)),
                AccountState {
                    nonce: st.nonce,
                    balance: convert_u256_to_db(st.balance),
                    code_hash: H256(st.code_hash.0),
                    storage_root: H256(st.storage_root.0),
                },
            )),
            Err(e) => Err(record_err(source_err_ref, e)),
        });
        let open_slots = move |acct: AccountHash| {
            let h = ethrex_common::H256::from(acct.0.0);
            match opener.open_slots(h) {
                Ok(iter) => Ok::<_, BulkError>(iter.map(move |res| match res {
                    Ok((slot_hash, val)) => {
                        Ok::<_, BulkError>((SlotHash(H256(slot_hash.0)), convert_u256_to_db(val)))
                    }
                    Err(e) => Err(record_err(source_err_ref, e)),
                })),
                Err(e) => Err(record_err(source_err_ref, e)),
            }
        };
        let build_res = self
            .session
            .build_and_verify_shard(shard_idx, accounts_iter, open_slots);
        if let Some(err) = source_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
        build_res.map_err(map_db_err)
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send + Sync> {
        self
    }
}

/// Private staged Format v6 database handle.
///
/// Field declaration order is significant: `new_state_store` MUST be declared before
/// `staging_*_guard` so dropping an unactivated handle shuts down/unlocks the staged file before
/// the guards unlink it.
struct StagedEthrexDbPivot {
    origin_backend_id: u64,
    new_state_store: Arc<EthrexStateStore>,
    owner_token: Arc<()>,
    _staged_state_file: std::fs::File,
    #[cfg(unix)]
    staged_state_id: (u64, u64),
    staged_state_len: u64,
    staging_path: PathBuf,
    staging_lidx_path: PathBuf,
    staging_guard: StagingFileGuard,
    staging_lidx_guard: StagingFileGuard,
    #[cfg(unix)]
    staged_lidx_id: Option<(u64, u64)>,
    /// Owned duplicate of the originating datadir descriptor (dropped strictly AFTER
    /// `staging_guard` and `staging_lidx_guard`!) so `/proc/self/fd/<fd>` staging paths remain
    /// valid for cleanup even if the originating backend drops first.
    #[cfg(unix)]
    _origin_dir_fd: Option<rustix::fd::OwnedFd>,
    staged_lidx_ready: bool,
    block_number: u64,
    block_hash: ethrex_common::H256,
    computed_h256: ethrex_common::H256,
    stats: ethrexdb::BulkLoadStats,
    verify_ms: f64,
    fsync_ms: f64,
    verify_merkle_after_load: bool,
    // Declared LAST so `new_state_store` and staging unlink guards finish BEFORE releasing
    // `.ethrex_datadir.lock` (`LOCK_EX`).
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl StagedInlineMerkleV2Pivot for StagedEthrexDbPivot {
    fn computed_root(&self) -> ethrex_common::H256 {
        self.computed_h256
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
        self
    }
}

struct EthrexDbHybridReadView {
    history_view: Arc<dyn StorageReadView>,
    state_snap: ReadSnapshot,
    code_slab: Option<Arc<CodeSlab>>,
    is_inline_merkle_v2: bool,
    ira_enabled: bool,
    ira_recommended: bool,
    track_buffered_cold_reads: bool,
    ira_buffered_slow_point_reads: Arc<AtomicU64>,
    ira_buffered_prep_us: Arc<AtomicU64>,
    ira_pins: Arc<IraPinMetrics>,
    arena_active: std::sync::atomic::AtomicBool,
    view_cancelled: std::sync::atomic::AtomicBool,
    view_lifecycle: Mutex<bool>,
    ira_arena: std::sync::OnceLock<Arc<IraReadArena>>,
    // Declared LAST so `history_view`, `state_snap`, `code_slab`, and `ira_arena` drop BEFORE
    // releasing `.ethrex_datadir.lock`.
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl EthrexDbHybridReadView {
    #[inline]
    fn begin_buffered_point_probe(&self) -> Option<std::time::Instant> {
        if !self.track_buffered_cold_reads {
            return None;
        }
        let sample = BUFFERED_POINT_SAMPLE_CTR.with(|c| {
            let n = c.get();
            c.set(n.wrapping_add(1));
            (n & BUFFERED_POINT_SAMPLE_MASK) == 0
        });
        sample.then(std::time::Instant::now)
    }

    #[inline]
    fn finish_buffered_point_probe(&self, probe: Option<std::time::Instant>) {
        if let Some(t0) = probe
            && t0.elapsed().as_nanos() >= BUFFERED_NVME_POINT_READ_NANOS
        {
            self.ira_buffered_slow_point_reads
                .fetch_add(BUFFERED_POINT_SAMPLE_WEIGHT, Ordering::Relaxed);
        }
    }

    #[inline]
    fn begin_buffered_prep_probe(&self) -> Option<std::time::Instant> {
        self.track_buffered_cold_reads.then(std::time::Instant::now)
    }

    #[inline]
    fn finish_buffered_prep_probe(&self, probe: Option<std::time::Instant>) {
        if let Some(t0) = probe {
            let us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
            if us > 0 {
                self.ira_buffered_prep_us.fetch_add(us, Ordering::Relaxed);
            }
        }
    }
    #[inline]
    fn active_arena(&self) -> Option<&Arc<IraReadArena>> {
        if self.arena_active.load(Ordering::Acquire) {
            self.ira_arena.get()
        } else {
            None
        }
    }

    #[inline]
    fn get_or_init_arena(&self) -> Option<&Arc<IraReadArena>> {
        if !self.ira_enabled || self.view_cancelled.load(Ordering::Acquire) {
            return None;
        }
        if let Some(arena) = self.ira_arena.get() {
            return if self.view_cancelled.load(Ordering::Acquire) {
                None
            } else {
                Some(arena)
            };
        }
        let guard = self
            .view_lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard || self.view_cancelled.load(Ordering::Acquire) {
            return None;
        }
        let arena = self.ira_arena.get_or_init(|| {
            let mut config = IraArenaConfig::default();
            // Never enable single-flight waiting on warm/non-recommended views (e.g., if a caller
            // explicitly initializes an arena on a warm DRAM store).
            if !self.ira_recommended {
                config.inflight_wait_timeout = std::time::Duration::ZERO;
            }
            Arc::new(IraReadArena::new(
                self.state_snap.clone(),
                self.code_slab.clone(),
                config,
                Arc::clone(&self.ira_pins),
            ))
        });
        self.arena_active.store(true, Ordering::Release);
        drop(guard);
        Some(arena)
    }
}

impl Drop for EthrexDbHybridReadView {
    fn drop(&mut self) {
        if ira_telemetry_enabled()
            && let Some(arena) = self.ira_arena.get()
        {
            let st = arena.stats().snapshot();
            if st.waves_prepared > 0 {
                let _ = std::io::Write::write_fmt(
                    &mut std::io::stderr(),
                    format_args!(
                        "[IRA_TELEM] waves={} accts={} slots={} codes={} dedup={} capped={} cancel={} phits={} dhits={} sfhits={} sfto={} prep_us={}\n",
                        st.waves_prepared,
                        st.accounts_prepared,
                        st.slots_prepared,
                        st.codes_prepared,
                        st.keys_deduped,
                        st.budget_capped_keys,
                        st.cancelled_waves,
                        st.primary_hits,
                        st.dynamic_hits,
                        st.singleflight_hits,
                        st.singleflight_timeouts,
                        st.prep_us,
                    ),
                );
            }
        }
    }
}

fn code_slab_metadata_bytes(slab: &CodeSlab, key: &[u8]) -> Option<[u8; 8]> {
    let Ok(h) = <[u8; 32]>::try_from(key) else {
        return None;
    };
    slab.get_len(H256(h))
        .map(|len| u64::from(len).to_be_bytes())
}

/// Read-only validation that derived `.cidx` and `.cidx.tmp` auxiliary files beside
/// `code_op_path` are not symlinks, non-regular files, or hard-linked (`nlink != 1`). Used
/// BEFORE exclusive `CodeSlab` ownership is acquired so losing contention can never mutate or
/// unlink another database's `.cidx.tmp` file.
fn verify_code_slab_aux_paths_readonly(code_op_path: &Path) -> Result<PathBuf, StoreError> {
    let cidx_path = ethrexdb::CodeSlab::index_path_for(code_op_path);
    let mut cidx_tmp_os = cidx_path.as_os_str().to_os_string();
    cidx_tmp_os.push(".tmp");
    let cidx_tmp_path = PathBuf::from(cidx_tmp_os);
    for p in [&cidx_path, &cidx_tmp_path] {
        match std::fs::symlink_metadata(p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(StoreError::Custom(format!(
                        "refusing non-regular or symlinked EthrexDB CodeSlab auxiliary file {}",
                        p.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() != 1 {
                        return Err(StoreError::Custom(format!(
                            "refusing hard-linked EthrexDB CodeSlab auxiliary file {} (nlink={})",
                            p.display(),
                            meta.nlink()
                        )));
                    }
                }
                let (mut aux_f, aux_meta) = open_regular_nofollow_lock_safe(
                    p,
                    false,
                    true,
                    "EthrexDB CodeSlab auxiliary file",
                )?;
                #[cfg(unix)]
                {
                    use rustix::fs::{FlockOperation, flock};
                    flock(&aux_f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                        StoreError::Custom(format!(
                            "refusing actively locked EthrexDB CodeSlab auxiliary file {}: {e}",
                            p.display()
                        ))
                    })?;
                    let _ = flock(&aux_f, FlockOperation::Unlock);
                }
                if aux_meta.len() >= 8 {
                    use std::io::Read as _;
                    let mut magic = [0u8; 8];
                    aux_f.read_exact(&mut magic).map_err(|e| {
                        StoreError::Custom(format!(
                            "failed reading header of EthrexDB CodeSlab auxiliary file {}: {e}",
                            p.display()
                        ))
                    })?;
                    if &magic == b"EDBCODE1" {
                        return Err(StoreError::Custom(format!(
                            "refusing EthrexDB CodeSlab auxiliary file {} containing primary EDBCODE1 slab data",
                            p.display()
                        )));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat CodeSlab auxiliary path {}: {e}",
                    p.display()
                )));
            }
        }
    }
    Ok(cidx_tmp_path)
}

/// Validates derived `.cidx` and `.cidx.tmp` auxiliary files AFTER exclusive `CodeSlab` ownership
/// and live primary slab identity are verified. On Unix, pins the parent directory, opens
/// `.cidx.tmp` via `openat(O_NOFOLLOW | O_NONBLOCK)`, acquires AND RETAINS exclusive
/// `flock(LOCK_EX | LOCK_NB)` through content inspection (`!= EDBCODE1`), `statat` identity
/// re-verification, and `unlinkat`, releasing the lock ONLY AFTER unlinking!
fn verify_code_slab_aux_paths_safe(code_op_path: &Path) -> Result<(), StoreError> {
    let cidx_tmp_path = verify_code_slab_aux_paths_readonly(code_op_path)?;
    #[cfg(unix)]
    {
        use rustix::fs::{
            AtFlags, FileType, FlockOperation, Mode, OFlags, flock, openat, statat, unlinkat,
        };
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        let parent_dir = match cidx_tmp_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let Some(tmp_os) = cidx_tmp_path.file_name() else {
            return Err(StoreError::Custom(format!(
                "invalid CodeSlab temp index path {}",
                cidx_tmp_path.display()
            )));
        };
        let ctmp = std::ffi::CString::new(tmp_os.as_bytes()).map_err(|e| {
            StoreError::Custom(format!(
                "invalid CodeSlab temp index filename {}: {e}",
                cidx_tmp_path.display()
            ))
        })?;
        let parent_fd = openat(
            rustix::fs::CWD,
            parent_dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed opening parent dir {} for CodeSlab aux cleanup: {e}",
                parent_dir.display()
            ))
        })?;
        let tmp_fd = match openat(
            &parent_fd,
            &ctmp,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(()),
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed opening CodeSlab temp index {} (O_NOFOLLOW): {e}",
                    cidx_tmp_path.display()
                )));
            }
        };
        let mut tmp_file: std::fs::File = tmp_fd.into();
        let meta = tmp_file.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat CodeSlab temp index {}: {e}",
                cidx_tmp_path.display()
            ))
        })?;
        if !meta.file_type().is_file() || meta.nlink() != 1 {
            return Err(StoreError::Custom(format!(
                "refusing non-regular or hard-linked CodeSlab temp index {} (nlink={})",
                cidx_tmp_path.display(),
                meta.nlink()
            )));
        }
        let tmp_id = (meta.dev(), meta.ino());
        let tmp_len = meta.len();
        // Acquire AND HOLD exclusive `flock` across header inspection, `statat` identity check,
        // and `unlinkat` — never drop or unlock before removing!
        flock(&tmp_file, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
            StoreError::Custom(format!(
                "refusing to remove actively locked file at CodeSlab temp index {}: {e}",
                cidx_tmp_path.display()
            ))
        })?;
        if tmp_len >= 8 {
            let mut magic = [0u8; 8];
            tmp_file.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of CodeSlab temp index {}: {e}",
                    cidx_tmp_path.display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "refusing to remove CodeSlab temp index {} containing primary EDBCODE1 slab data",
                    cidx_tmp_path.display()
                )));
            }
        }
        let check_st = statat(&parent_fd, &ctmp, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
            StoreError::Custom(format!(
                "failed verifying CodeSlab temp index {} before unlinkat: {e}",
                cidx_tmp_path.display()
            ))
        })?;
        #[allow(clippy::unnecessary_cast)]
        let check_nlink = check_st.st_nlink as u64;
        if FileType::from_raw_mode(check_st.st_mode) != FileType::RegularFile
            || crate::store::unix_file_id_from_stat(&check_st) != tmp_id
            || check_nlink != 1
        {
            return Err(StoreError::Custom(format!(
                "CodeSlab temp index {} changed identity before unlinkat",
                cidx_tmp_path.display()
            )));
        }
        match unlinkat(&parent_fd, &ctmp, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed unlinkat stale CodeSlab temp index {}: {e}",
                    cidx_tmp_path.display()
                )));
            }
        }
        drop(tmp_file);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let mut tmp_file = match std::fs::OpenOptions::new().read(true).open(&cidx_tmp_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed inspecting CodeSlab temp index {}: {e}",
                    cidx_tmp_path.display()
                )));
            }
        };
        let meta = tmp_file.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat CodeSlab temp index {}: {e}",
                cidx_tmp_path.display()
            ))
        })?;
        if !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing non-regular CodeSlab temp index {}",
                cidx_tmp_path.display()
            )));
        }
        if meta.len() >= 8 {
            use std::io::Read;
            let mut magic = [0u8; 8];
            tmp_file.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of CodeSlab temp index {}: {e}",
                    cidx_tmp_path.display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "refusing to remove CodeSlab temp index {} containing primary EDBCODE1 slab data",
                    cidx_tmp_path.display()
                )));
            }
        }
        drop(tmp_file);
        match std::fs::remove_file(&cidx_tmp_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed removing stale CodeSlab temp index {}: {e}",
                    cidx_tmp_path.display()
                )));
            }
        }
        Ok(())
    }
}

/// Verifies that the live `CodeSlab` pathname (`op_path`) still identifies the exact inode pinned
/// at attachment (`pinned_fd`), has `nlink == 1`, is a non-symlink regular file, and has exact
/// physical length `expected_data_bytes` on both `pinned_fd` and `op_path`.
fn verify_code_slab_file_identity_and_extent(
    op_path: &Path,
    pinned_fd: &std::fs::File,
    expected_data_bytes: u64,
) -> Result<(), StoreError> {
    let fd_meta = pinned_fd.metadata().map_err(|e| {
        StoreError::Custom(format!("fstat pinned CodeSlab {}: {e}", op_path.display()))
    })?;
    if !fd_meta.file_type().is_file() || fd_meta.len() != expected_data_bytes {
        return Err(StoreError::Custom(format!(
            "pinned CodeSlab {} length {} != expected extent {expected_data_bytes}",
            op_path.display(),
            fd_meta.len()
        )));
    }
    let lmeta = std::fs::symlink_metadata(op_path).map_err(|e| {
        StoreError::Custom(format!(
            "live CodeSlab {} missing or inaccessible: {e}",
            op_path.display()
        ))
    })?;
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
        return Err(StoreError::Custom(format!(
            "live CodeSlab {} became symlink or non-regular file",
            op_path.display()
        )));
    }
    if lmeta.len() != expected_data_bytes {
        return Err(StoreError::Custom(format!(
            "live CodeSlab {} length {} != expected extent {expected_data_bytes}",
            op_path.display(),
            lmeta.len()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (lmeta.dev(), lmeta.ino()) != (fd_meta.dev(), fd_meta.ino())
            || lmeta.nlink() != 1
            || fd_meta.nlink() != 1
        {
            return Err(StoreError::Custom(format!(
                "live CodeSlab {} inode or link count changed since attachment",
                op_path.display()
            )));
        }
    }
    Ok(())
}

/// Strictly read-only cryptographic pre-scan of `code_path`'s durable prefix `0..floor_bytes`
/// invoked BEFORE `attach_code_slab()` opens the file writable. Validates the 64-byte `EDBCODE1`
/// v1 header CRC32C, every record's CRC32C and `keccak256(payload) == code_hash` up to
/// `floor_bytes`, exact record boundary alignment at `floor_bytes`, and `distinct_codes >=
/// floor_codes`, propagating ALL I/O errors so corrupt durable records can NEVER be silently
/// truncated on open!
fn verify_code_slab_durable_prefix_readonly(
    code_path: &Path,
    floor_bytes: u64,
    floor_codes: u64,
    expected_digest: Option<[u8; 32]>,
) -> Result<[u8; 32], StoreError> {
    use std::io::{BufReader, Read};
    const CODE_MAGIC: &[u8; 8] = b"EDBCODE1";
    const CODE_VERSION: u32 = 1;
    const CODE_HEADER_LEN: usize = 64;
    const CODE_REC_HEADER_LEN: usize = 40;
    const MAX_CODE_LEN: usize = 16 * 1024 * 1024;

    if floor_bytes == 0 && floor_codes == 0 {
        return Ok([0u8; 32]);
    }
    if floor_bytes < CODE_HEADER_LEN as u64 {
        return Err(StoreError::Custom(format!(
            "corrupt persisted CodeSlab durable floor ({floor_bytes} bytes, {floor_codes} codes)"
        )));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = opts.open(code_path).map_err(|e| {
        StoreError::Custom(format!(
            "failed opening CodeSlab {} read-only for durable-floor verification: {e}",
            code_path.display()
        ))
    })?;
    let meta = file.metadata().map_err(|e| {
        StoreError::Custom(format!(
            "failed fstat CodeSlab {} for durable-floor verification: {e}",
            code_path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(StoreError::Custom(format!(
            "persisted EthrexDB CodeSlab {} is not a regular file",
            code_path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(StoreError::Custom(format!(
                "persisted EthrexDB CodeSlab {} has nlink={} != 1",
                code_path.display(),
                meta.nlink()
            )));
        }
    }
    if meta.len() < floor_bytes {
        return Err(StoreError::Custom(format!(
            "persisted EthrexDB CodeSlab {} is truncated ({} bytes < durable floor {floor_bytes} bytes); refusing to open with lost bytecodes",
            code_path.display(),
            meta.len()
        )));
    }

    let mut br = BufReader::with_capacity(256 * 1024, file);
    let mut hdr = [0u8; CODE_HEADER_LEN];
    br.read_exact(&mut hdr).map_err(|e| {
        StoreError::Custom(format!(
            "failed reading persisted CodeSlab {} header during durable-floor verification: {e}",
            code_path.display()
        ))
    })?;
    if &hdr[0..8] != CODE_MAGIC {
        return Err(StoreError::Custom(format!(
            "persisted CodeSlab {} bad header magic inside durable floor",
            code_path.display()
        )));
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if ver != CODE_VERSION {
        return Err(StoreError::Custom(format!(
            "persisted CodeSlab {} unsupported version {ver}",
            code_path.display()
        )));
    }
    let stored_hdr_crc = u32::from_le_bytes([hdr[60], hdr[61], hdr[62], hdr[63]]);
    let actual_hdr_crc = crate::backend::pure_rust_history::crc32c(&hdr[0..60]);
    if stored_hdr_crc != actual_hdr_crc {
        return Err(StoreError::Custom(format!(
            "persisted CodeSlab {} header CRC32C mismatch inside durable floor",
            code_path.display()
        )));
    }

    let mut offset = CODE_HEADER_LEN as u64;
    let mut rec_hdr = [0u8; CODE_REC_HEADER_LEN];
    let mut payload = Vec::new();
    let mut seen_hashes =
        std::collections::HashSet::with_capacity((floor_codes as usize).min(1 << 20));
    let mut digest = [0u8; 32];
    while offset < floor_bytes {
        let remaining = floor_bytes - offset;
        if remaining < CODE_REC_HEADER_LEN as u64 {
            return Err(StoreError::Custom(format!(
                "persisted CodeSlab {} corrupt/truncated record header inside durable floor at offset {offset}",
                code_path.display()
            )));
        }
        br.read_exact(&mut rec_hdr).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading persisted CodeSlab {} record header at {offset}: {e}",
                code_path.display()
            ))
        })?;
        let mut hash_bytes = [0u8; 32];
        hash_bytes.copy_from_slice(&rec_hdr[0..32]);
        let len = u32::from_le_bytes([rec_hdr[32], rec_hdr[33], rec_hdr[34], rec_hdr[35]]);
        let stored_crc = u32::from_le_bytes([rec_hdr[36], rec_hdr[37], rec_hdr[38], rec_hdr[39]]);
        let len_usize = len as usize;
        if len_usize == 0
            || len_usize > MAX_CODE_LEN
            || (CODE_REC_HEADER_LEN as u64 + len as u64) > remaining
        {
            return Err(StoreError::Custom(format!(
                "persisted CodeSlab {} corrupt record length (len={len}) inside durable floor at offset {offset}",
                code_path.display()
            )));
        }
        if hash_bytes == ethrex_common::constants::EMPTY_KECCAK_HASH.0 {
            return Err(StoreError::Custom(format!(
                "persisted CodeSlab {} unexpected EMPTY_KECCAK_HASH record inside durable floor at offset {offset}",
                code_path.display()
            )));
        }
        payload.resize(len_usize, 0);
        br.read_exact(&mut payload).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading persisted CodeSlab {} payload at {offset}: {e}",
                code_path.display()
            ))
        })?;
        let c1 = crate::backend::pure_rust_history::crc32c(&hash_bytes);
        let c2 = crate::backend::pure_rust_history::crc32c_update(c1, &len.to_le_bytes());
        let actual_crc = crate::backend::pure_rust_history::crc32c_update(c2, &payload);
        if actual_crc != stored_crc {
            return Err(StoreError::Custom(format!(
                "persisted CodeSlab {} corrupt record CRC32C inside durable floor at offset {offset}; refusing destructive open",
                code_path.display()
            )));
        }
        let actual_hash = ethrex_common::utils::keccak(&payload).0;
        if actual_hash != hash_bytes {
            return Err(StoreError::Custom(format!(
                "persisted CodeSlab {} corrupt record keccak256 inside durable floor at offset {offset}; refusing destructive open",
                code_path.display()
            )));
        }
        seen_hashes.insert(hash_bytes);
        digest = code_slab_digest_step(digest, offset, hash_bytes, len);
        offset += CODE_REC_HEADER_LEN as u64 + len as u64;
    }

    if (seen_hashes.len() as u64) < floor_codes {
        return Err(StoreError::Custom(format!(
            "persisted CodeSlab {} durable prefix contains only {} unique bytecodes < durable floor {floor_codes}",
            code_path.display(),
            seen_hashes.len()
        )));
    }
    if let Some(exp) = expected_digest
        && digest != exp
    {
        return Err(StoreError::Custom(format!(
            "persisted CodeSlab {} durable prefix digest mismatch (possible substituted slab)",
            code_path.display()
        )));
    }
    Ok(digest)
}

/// Cryptographically verifies `pinned_code_file` (`0..pre_len`) BEFORE `CodeSlab::open_or_create`,
/// propagating EVERY `io::Error` (zero truncation on transient `EIO`!), verifying the persisted
/// durable floor `(floor_bytes, floor_codes, expected_digest)`, truncating ONLY a proven torn tail
/// strictly beyond `floor_bytes`, and atomically writing an exact `EDBCIDX1` v1 `.cidx` file so
/// `CodeSlab::open_or_create` loads `.cidx` directly and NEVER enters its internal scan/truncate
/// fallback!
fn prepare_verified_code_slab_index_before_attach(
    code_path: &Path,
    pinned_code_file: &mut std::fs::File,
    pre_len: u64,
    floor: Option<(u64, u64, Option<[u8; 32]>)>,
) -> Result<(u64, u64, [u8; 32]), StoreError> {
    use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
    const CODE_MAGIC: &[u8; 8] = b"EDBCODE1";
    const CODE_VERSION: u32 = 1;
    const CODE_HEADER_LEN: usize = 64;
    const CODE_REC_HEADER_LEN: usize = 40;
    const MAX_CODE_LEN: usize = 16 * 1024 * 1024;
    const IDX_MAGIC: &[u8; 8] = b"EDBCIDX1";
    const IDX_VERSION: u32 = 1;
    const IDX_HEADER_LEN: usize = 32;
    const IDX_ENTRY_LEN: usize = 44;

    let (floor_bytes, floor_codes, expected_digest) = floor.unwrap_or((0, 0, None));
    if floor_bytes > 0 && floor_bytes < CODE_HEADER_LEN as u64 {
        return Err(StoreError::Custom(format!(
            "corrupt persisted CodeSlab durable floor ({floor_bytes} bytes, {floor_codes} codes)"
        )));
    }
    if pre_len < CODE_HEADER_LEN as u64 || pre_len < floor_bytes {
        return Err(StoreError::Custom(format!(
            "persisted EthrexDB CodeSlab {} is truncated ({pre_len} bytes < required {} bytes)",
            code_path.display(),
            floor_bytes.max(CODE_HEADER_LEN as u64)
        )));
    }

    pinned_code_file.seek(SeekFrom::Start(0)).map_err(|e| {
        StoreError::Custom(format!(
            "failed seeking CodeSlab {} to 0 before attach: {e}",
            code_path.display()
        ))
    })?;
    let mut br = BufReader::with_capacity(256 * 1024, &*pinned_code_file);
    let mut hdr = [0u8; CODE_HEADER_LEN];
    br.read_exact(&mut hdr).map_err(|e| {
        StoreError::Custom(format!(
            "failed reading CodeSlab {} header before attach: {e}",
            code_path.display()
        ))
    })?;
    if &hdr[0..8] != CODE_MAGIC {
        return Err(StoreError::Custom(format!(
            "CodeSlab {} bad header magic",
            code_path.display()
        )));
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if ver != CODE_VERSION {
        return Err(StoreError::Custom(format!(
            "CodeSlab {} unsupported version {ver}",
            code_path.display()
        )));
    }
    let stored_hdr_crc = u32::from_le_bytes([hdr[60], hdr[61], hdr[62], hdr[63]]);
    let actual_hdr_crc = crate::backend::pure_rust_history::crc32c(&hdr[0..60]);
    if stored_hdr_crc != actual_hdr_crc {
        return Err(StoreError::Custom(format!(
            "CodeSlab {} header CRC32C mismatch",
            code_path.display()
        )));
    }

    let mut offset = CODE_HEADER_LEN as u64;
    let mut rec_hdr = [0u8; CODE_REC_HEADER_LEN];
    let mut payload = Vec::new();
    let mut entries: FxHashMap<[u8; 32], (u64, u32)> = FxHashMap::with_capacity_and_hasher(
        (floor_codes as usize).min(1 << 20),
        Default::default(),
    );
    let mut digest = [0u8; 32];
    let mut floor_checked = floor_bytes == 0;
    if !floor_checked && offset == floor_bytes {
        if floor_codes > 0 {
            return Err(StoreError::Custom(format!(
                "persisted CodeSlab {} header-only floor requires {floor_codes} codes",
                code_path.display()
            )));
        }
        if let Some(exp) = expected_digest
            && digest != exp
        {
            return Err(StoreError::Custom(format!(
                "persisted CodeSlab {} header-only durable prefix digest mismatch",
                code_path.display()
            )));
        }
        floor_checked = true;
    }

    // Legacy slabs without persisted `CODE_SLAB_FLOOR_META_KEY` (`floor.is_none()`) have no
    // recorded durable boundary — treat the ENTIRE existing file `0..pre_len` as fail-closed so
    // upgrading a pre-existing RocksDB-backed CodeSlab can never silently truncate committed
    // bytecodes on mid-file corruption!
    let strict_prefix_end = if floor.is_none() {
        pre_len
    } else {
        floor_bytes
    };

    while offset < pre_len {
        let in_durable_prefix = offset < strict_prefix_end;
        let remaining = pre_len - offset;
        if remaining < CODE_REC_HEADER_LEN as u64 {
            if in_durable_prefix {
                return Err(StoreError::Custom(format!(
                    "persisted CodeSlab {} truncated record header inside durable prefix at offset {offset}",
                    code_path.display()
                )));
            }
            break;
        }
        if let Err(e) = br.read_exact(&mut rec_hdr) {
            // Propagate ALL I/O errors (including transient `EIO`) fail-closed without truncating!
            return Err(StoreError::Custom(format!(
                "failed reading CodeSlab {} record header at offset {offset}: {e}",
                code_path.display()
            )));
        }
        let mut hash_bytes = [0u8; 32];
        hash_bytes.copy_from_slice(&rec_hdr[0..32]);
        let len = u32::from_le_bytes([rec_hdr[32], rec_hdr[33], rec_hdr[34], rec_hdr[35]]);
        let stored_crc = u32::from_le_bytes([rec_hdr[36], rec_hdr[37], rec_hdr[38], rec_hdr[39]]);
        let len_usize = len as usize;
        let rec_total = CODE_REC_HEADER_LEN as u64 + len as u64;
        if len_usize == 0
            || len_usize > MAX_CODE_LEN
            || rec_total > remaining
            || (in_durable_prefix && offset + rec_total > strict_prefix_end)
            || hash_bytes == ethrex_common::constants::EMPTY_KECCAK_HASH.0
        {
            if in_durable_prefix {
                return Err(StoreError::Custom(format!(
                    "persisted CodeSlab {} corrupt record length/hash inside durable prefix at offset {offset}",
                    code_path.display()
                )));
            }
            break;
        }
        payload.resize(len_usize, 0);
        if let Err(e) = br.read_exact(&mut payload) {
            return Err(StoreError::Custom(format!(
                "failed reading CodeSlab {} payload at offset {offset}: {e}",
                code_path.display()
            )));
        }
        let c1 = crate::backend::pure_rust_history::crc32c(&hash_bytes);
        let c2 = crate::backend::pure_rust_history::crc32c_update(c1, &len.to_le_bytes());
        let actual_crc = crate::backend::pure_rust_history::crc32c_update(c2, &payload);
        let actual_hash = ethrex_common::utils::keccak(&payload).0;
        if actual_crc != stored_crc || actual_hash != hash_bytes {
            if in_durable_prefix {
                return Err(StoreError::Custom(format!(
                    "persisted CodeSlab {} corrupt record CRC/keccak inside durable prefix at offset {offset}",
                    code_path.display()
                )));
            }
            break;
        }
        entries.entry(hash_bytes).or_insert((offset, len));
        digest = code_slab_digest_step(digest, offset, hash_bytes, len);
        offset += rec_total;
        if !floor_checked && offset == floor_bytes {
            if (entries.len() as u64) < floor_codes {
                return Err(StoreError::Custom(format!(
                    "persisted CodeSlab {} durable prefix contains only {} unique bytecodes < durable floor {floor_codes}",
                    code_path.display(),
                    entries.len()
                )));
            }
            if let Some(exp) = expected_digest
                && digest != exp
            {
                return Err(StoreError::Custom(format!(
                    "persisted CodeSlab {} durable prefix digest mismatch (possible substituted slab)",
                    code_path.display()
                )));
            }
            floor_checked = true;
        }
    }
    drop(br);

    if !floor_checked {
        return Err(StoreError::Custom(format!(
            "persisted CodeSlab {} failed to reach durable floor boundary ({offset} != {floor_bytes})",
            code_path.display()
        )));
    }
    if (entries.len() as u64) < floor_codes {
        return Err(StoreError::Custom(format!(
            "persisted CodeSlab {} contains only {} unique bytecodes < durable floor {floor_codes}",
            code_path.display(),
            entries.len()
        )));
    }

    let valid_end = offset;
    if valid_end < pre_len {
        let mut wopts = std::fs::OpenOptions::new();
        wopts.write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            wopts.custom_flags(
                (rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC)
                    .bits() as i32,
            );
        }
        let wfile = wopts.open(code_path).map_err(|e| {
            StoreError::Custom(format!(
                "failed opening CodeSlab {} writable for torn-tail reclaim: {e}",
                code_path.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let pmeta = pinned_code_file.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat pinned CodeSlab {}: {e}",
                    code_path.display()
                ))
            })?;
            let wmeta = wfile.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat writable CodeSlab {}: {e}",
                    code_path.display()
                ))
            })?;
            if (wmeta.dev(), wmeta.ino()) != (pmeta.dev(), pmeta.ino()) {
                return Err(StoreError::Custom(format!(
                    "CodeSlab {} changed inode before torn-tail reclaim",
                    code_path.display()
                )));
            }
        }
        wfile.set_len(valid_end).map_err(|e| {
            StoreError::Custom(format!(
                "failed truncating verified torn tail on CodeSlab {} to {valid_end}: {e}",
                code_path.display()
            ))
        })?;
        wfile.sync_all().map_err(|e| {
            StoreError::Custom(format!(
                "failed fsyncing CodeSlab {} after torn-tail reclaim: {e}",
                code_path.display()
            ))
        })?;
    }

    // Atomically write the exact `EDBCIDX1` v1 index matching `valid_end` so `attach_code_slab`
    // loads `.cidx` directly without ever invoking `scan_and_recover_data_file_sharded` / `set_len`.
    verify_code_slab_aux_paths_safe(code_path)?;
    let index_path = ethrexdb::CodeSlab::index_path_for(code_path);
    let mut tmp_os = index_path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);
    let mut tmp_opts = std::fs::OpenOptions::new();
    tmp_opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        tmp_opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK
                | rustix::fs::OFlags::CLOEXEC)
                .bits() as i32,
        );
    }
    let tmp_file = tmp_opts.open(&tmp_path).map_err(|e| {
        StoreError::Custom(format!(
            "failed opening CodeSlab index staging {}: {e}",
            tmp_path.display()
        ))
    })?;
    let total_entries = entries.len() as u64;
    let mut idx_hdr = [0u8; IDX_HEADER_LEN];
    idx_hdr[0..8].copy_from_slice(IDX_MAGIC);
    idx_hdr[8..12].copy_from_slice(&IDX_VERSION.to_le_bytes());
    idx_hdr[16..24].copy_from_slice(&valid_end.to_le_bytes());
    idx_hdr[24..32].copy_from_slice(&total_entries.to_le_bytes());
    let mut idx_crc = crate::backend::pure_rust_history::crc32c(&idx_hdr);
    {
        let mut bw = BufWriter::with_capacity(256 * 1024, &tmp_file);
        bw.write_all(&idx_hdr).map_err(|e| {
            StoreError::Custom(format!(
                "failed writing CodeSlab index header {}: {e}",
                tmp_path.display()
            ))
        })?;
        let mut entry_buf = [0u8; IDX_ENTRY_LEN];
        for (h, &(rec_off, rec_len)) in &entries {
            entry_buf[0..32].copy_from_slice(h);
            entry_buf[32..40].copy_from_slice(&rec_off.to_le_bytes());
            entry_buf[40..44].copy_from_slice(&rec_len.to_le_bytes());
            idx_crc = crate::backend::pure_rust_history::crc32c_update(idx_crc, &entry_buf);
            bw.write_all(&entry_buf).map_err(|e| {
                StoreError::Custom(format!(
                    "failed writing CodeSlab index entry {}: {e}",
                    tmp_path.display()
                ))
            })?;
        }
        bw.write_all(&idx_crc.to_le_bytes()).map_err(|e| {
            StoreError::Custom(format!(
                "failed writing CodeSlab index CRC {}: {e}",
                tmp_path.display()
            ))
        })?;
        bw.flush().map_err(|e| {
            StoreError::Custom(format!(
                "failed flushing CodeSlab index {}: {e}",
                tmp_path.display()
            ))
        })?;
    }
    tmp_file.sync_all().map_err(|e| {
        StoreError::Custom(format!(
            "failed fsyncing CodeSlab index {}: {e}",
            tmp_path.display()
        ))
    })?;
    drop(tmp_file);
    std::fs::rename(&tmp_path, &index_path).map_err(|e| {
        StoreError::Custom(format!(
            "failed publishing CodeSlab index {} -> {}: {e}",
            tmp_path.display(),
            index_path.display()
        ))
    })?;
    if let Some(parent) = index_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fsync_dir(parent)?;
    }

    Ok((valid_end, total_entries, digest))
}

/// Cryptographically proves that a staged checkpoint `ethrexdb.code` file descriptor matches the
/// live attached `CodeSlab` 1-to-1: validates the 64-byte `EDBCODE1` v1 header CRC32C, exact file
/// length (`live_stats.data_bytes`), every record's CRC32C and `keccak256(payload) == code_hash`,
/// presence & matching length in `live_slab`, and exact `num_codes` count — strictly from the
/// already-open `file` descriptor without reopening any staging pathname.
fn verify_checkpoint_code_slab_matches_live_file(
    file: &mut std::fs::File,
    dst_code: &Path,
    live_slab: &CodeSlab,
) -> Result<(u64, u64, [u8; 32]), StoreError> {
    use std::io::{BufReader, Read, Seek, SeekFrom};
    const CODE_MAGIC: &[u8; 8] = b"EDBCODE1";
    const CODE_VERSION: u32 = 1;
    const CODE_HEADER_LEN: usize = 64;
    const CODE_REC_HEADER_LEN: usize = 40;
    const MAX_CODE_LEN: usize = 16 * 1024 * 1024;

    let live_stats = live_slab.stats();
    let meta = file.metadata().map_err(|e| {
        StoreError::Custom(format!(
            "failed fstat staged CodeSlab {}: {e}",
            dst_code.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(StoreError::Custom(format!(
            "staged CodeSlab {} is not a regular file",
            dst_code.display()
        )));
    }
    if meta.len() != live_stats.data_bytes || meta.len() < CODE_HEADER_LEN as u64 {
        return Err(StoreError::Custom(format!(
            "staged CodeSlab {} length {} != live attached CodeSlab data_bytes {}",
            dst_code.display(),
            meta.len(),
            live_stats.data_bytes
        )));
    }
    file.seek(SeekFrom::Start(0)).map_err(|e| {
        StoreError::Custom(format!(
            "failed seeking staged CodeSlab {} to 0 for verification: {e}",
            dst_code.display()
        ))
    })?;

    let mut br = BufReader::with_capacity(256 * 1024, file);
    let mut hdr = [0u8; CODE_HEADER_LEN];
    br.read_exact(&mut hdr).map_err(|e| {
        StoreError::Custom(format!(
            "failed reading staged CodeSlab {} header: {e}",
            dst_code.display()
        ))
    })?;
    if &hdr[0..8] != CODE_MAGIC {
        return Err(StoreError::Custom(format!(
            "staged CodeSlab {} bad header magic",
            dst_code.display()
        )));
    }
    let ver = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if ver != CODE_VERSION {
        return Err(StoreError::Custom(format!(
            "staged CodeSlab {} unsupported version {ver}",
            dst_code.display()
        )));
    }
    let stored_hdr_crc = u32::from_le_bytes([hdr[60], hdr[61], hdr[62], hdr[63]]);
    let actual_hdr_crc = crate::backend::pure_rust_history::crc32c(&hdr[0..60]);
    if stored_hdr_crc != actual_hdr_crc {
        return Err(StoreError::Custom(format!(
            "staged CodeSlab {} header CRC32C mismatch",
            dst_code.display()
        )));
    }

    let mut offset = CODE_HEADER_LEN as u64;
    let mut rec_hdr = [0u8; CODE_REC_HEADER_LEN];
    let mut payload = Vec::new();
    let mut seen_hashes = std::collections::HashSet::with_capacity(live_stats.num_codes as usize);
    let mut digest = [0u8; 32];

    while offset < live_stats.data_bytes {
        let remaining = live_stats.data_bytes - offset;
        if remaining < CODE_REC_HEADER_LEN as u64 {
            return Err(StoreError::Custom(format!(
                "staged CodeSlab {} truncated record header at offset {offset}",
                dst_code.display()
            )));
        }
        br.read_exact(&mut rec_hdr).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading staged CodeSlab {} record header at {offset}: {e}",
                dst_code.display()
            ))
        })?;
        let mut hash_bytes = [0u8; 32];
        hash_bytes.copy_from_slice(&rec_hdr[0..32]);
        let len = u32::from_le_bytes([rec_hdr[32], rec_hdr[33], rec_hdr[34], rec_hdr[35]]);
        let stored_crc = u32::from_le_bytes([rec_hdr[36], rec_hdr[37], rec_hdr[38], rec_hdr[39]]);
        let len_usize = len as usize;
        if len_usize == 0
            || len_usize > MAX_CODE_LEN
            || (CODE_REC_HEADER_LEN as u64 + len as u64) > remaining
        {
            return Err(StoreError::Custom(format!(
                "staged CodeSlab {} invalid or zero-length record (len={len}) at offset {offset}",
                dst_code.display()
            )));
        }
        if hash_bytes == ethrex_common::constants::EMPTY_KECCAK_HASH.0 {
            return Err(StoreError::Custom(format!(
                "staged CodeSlab {} contains unexpected physical EMPTY_KECCAK_HASH record at offset {offset}",
                dst_code.display()
            )));
        }
        payload.resize(len_usize, 0);
        br.read_exact(&mut payload).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading staged CodeSlab {} payload at {offset}: {e}",
                dst_code.display()
            ))
        })?;
        let c1 = crate::backend::pure_rust_history::crc32c(&hash_bytes);
        let c2 = crate::backend::pure_rust_history::crc32c_update(c1, &len.to_le_bytes());
        let actual_crc = crate::backend::pure_rust_history::crc32c_update(c2, &payload);
        if actual_crc != stored_crc {
            return Err(StoreError::Custom(format!(
                "staged CodeSlab {} record CRC32C mismatch at offset {offset}",
                dst_code.display()
            )));
        }
        let actual_hash = ethrex_common::utils::keccak(&payload).0;
        if actual_hash != hash_bytes {
            return Err(StoreError::Custom(format!(
                "staged CodeSlab {} keccak256 mismatch at offset {offset}",
                dst_code.display()
            )));
        }
        let h = H256(hash_bytes);
        if live_slab.get_len(h) != Some(len) {
            return Err(StoreError::Custom(format!(
                "staged CodeSlab {} contains record {h:?} not matching live attached CodeSlab",
                dst_code.display()
            )));
        }
        if !seen_hashes.insert(hash_bytes) {
            return Err(StoreError::Custom(format!(
                "staged CodeSlab {} contains duplicate record for {h:?} at offset {offset}",
                dst_code.display()
            )));
        }
        digest = code_slab_digest_step(digest, offset, hash_bytes, len);
        offset += CODE_REC_HEADER_LEN as u64 + len as u64;
    }

    if seen_hashes.len() as u64 != live_stats.num_codes {
        return Err(StoreError::Custom(format!(
            "staged CodeSlab {} unique record count {} != live attached CodeSlab num_codes {}",
            dst_code.display(),
            seen_hashes.len(),
            live_stats.num_codes
        )));
    }
    Ok((offset, seen_hashes.len() as u64, digest))
}

impl StorageReadView for EthrexDbHybridReadView {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if is_ethrexdb_state_table(table) {
            return self
                .state_snap
                .trie_db_get_with(key, |opt| opt.map(|slice| slice.to_vec()))
                .map_err(map_db_err);
        }
        if table == ACCOUNT_CODES
            && let Some(ref slab) = self.code_slab
            && let Ok(h) = <[u8; 32]>::try_from(key)
            && let Some(raw) = slab.get(H256(h)).map_err(map_db_err)?
        {
            return Ok(Some(encode_raw_code_for_legacy_read(h, &raw)));
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(ref slab) = self.code_slab
            && let Some(meta) = code_slab_metadata_bytes(slab, key)
        {
            return Ok(Some(meta.to_vec()));
        }
        self.history_view.get(table, key)
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        if is_ethrexdb_state_table(table) {
            return self
                .state_snap
                .trie_db_get_with(key, |opt| match opt {
                    Some(bytes) => {
                        f(bytes);
                        true
                    }
                    None => false,
                })
                .map_err(map_db_err);
        }
        if table == ACCOUNT_CODES
            && let Some(ref slab) = self.code_slab
            && let Ok(h) = <[u8; 32]>::try_from(key)
            && let Some(raw) = slab.get(H256(h)).map_err(map_db_err)?
        {
            let encoded = encode_raw_code_for_legacy_read(h, &raw);
            f(&encoded);
            return Ok(true);
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(ref slab) = self.code_slab
            && let Some(meta) = code_slab_metadata_bytes(slab, key)
        {
            f(&meta);
            return Ok(true);
        }
        self.history_view.get_pinned_with(table, key, f)
    }

    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        if is_ethrexdb_state_table(table) {
            return self.get_pinned_with(table, key, f);
        }
        if table == ACCOUNT_CODES && self.code_slab.is_some() {
            return self.get_pinned_with(table, key, f);
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(ref slab) = self.code_slab
            && let Ok(h) = <[u8; 32]>::try_from(key)
            && slab.contains(H256(h))
        {
            // CodeSlab is authoritative for this hash (every cached read synthesizes length
            // from CodeSlab, shadowing any legacy RocksDB metadata row). Return `Ok(false)`
            // without calling `slab.get` so no-cache probes neither pollute CodeSlab's LRU
            // nor observe dead shadowed legacy sidecar rows after bytecode repair.
            return Ok(false);
        }
        self.history_view.get_pinned_no_cache_with(table, key, f)
    }

    #[inline]
    fn supports_typed_flat_reads(&self) -> bool {
        true
    }

    #[inline]
    fn is_inline_merkle_v2(&self) -> bool {
        self.is_inline_merkle_v2
    }

    #[inline]
    fn get_flat_account_typed(
        &self,
        hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        if let Some(arena) = self.active_arena() {
            return Some(arena.get_account(hashed_address));
        }
        let probe = self.begin_buffered_point_probe();
        let res = self
            .state_snap
            .get_account_direct(AccountHash(H256(*hashed_address)))
            .map(|opt| opt.map(convert_account_state))
            .map_err(map_db_err);
        self.finish_buffered_point_probe(probe);
        Some(res)
    }

    #[inline]
    fn get_flat_storage_typed(
        &self,
        hashed_address: &[u8; 32],
        hashed_slot: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::U256>, StoreError>> {
        if let Some(arena) = self.active_arena() {
            return Some(arena.get_storage(hashed_address, hashed_slot));
        }
        let probe = self.begin_buffered_point_probe();
        let res = self
            .state_snap
            .get_storage_direct(
                AccountHash(H256(*hashed_address)),
                SlotHash(H256(*hashed_slot)),
            )
            .map(|opt| opt.map(|be| ethrex_common::U256::from_big_endian(&be)))
            .map_err(map_db_err);
        self.finish_buffered_point_probe(probe);
        Some(res)
    }

    fn multi_get_flat_accounts_typed(
        &self,
        hashed_addresses: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<ethrex_common::types::AccountState>, StoreError>>> {
        if hashed_addresses.is_empty() {
            return Some(Vec::new());
        }
        if let Some(arena) = self.active_arena()
            && arena.stats().waves_prepared.load(Ordering::Relaxed) > 0
        {
            return Some(
                match arena.prepare_mixed_batch(hashed_addresses, &[], None) {
                    Ok(Some((accts, _))) => accts.into_iter().map(Ok).collect(),
                    Ok(None) => hashed_addresses
                        .iter()
                        .map(|h| arena.get_account(h))
                        .collect(),
                    Err(e) => {
                        let msg = e.to_string();
                        (0..hashed_addresses.len())
                            .map(|_| Err(StoreError::Custom(msg.clone())))
                            .collect()
                    }
                },
            );
        }
        if hashed_addresses.len() == 1 {
            return Some(vec![
                self.state_snap
                    .get_account_direct(AccountHash(H256(hashed_addresses[0])))
                    .map(|opt| opt.map(convert_account_state))
                    .map_err(map_db_err),
            ]);
        }
        let accts: Vec<AccountHash> = hashed_addresses
            .iter()
            .map(|h| AccountHash(H256(*h)))
            .collect();
        Some(
            self.state_snap
                .multi_get_accounts(&accts)
                .into_iter()
                .map(|res| {
                    res.map(|opt| opt.map(convert_account_state))
                        .map_err(map_db_err)
                })
                .collect(),
        )
    }

    fn multi_get_flat_storage_typed(
        &self,
        pairs: &[([u8; 32], [u8; 32])],
    ) -> Option<Vec<Result<Option<ethrex_common::U256>, StoreError>>> {
        if pairs.is_empty() {
            return Some(Vec::new());
        }
        if let Some(arena) = self.active_arena()
            && arena.stats().waves_prepared.load(Ordering::Relaxed) > 0
        {
            return Some(match arena.prepare_mixed_batch(&[], pairs, None) {
                Ok(Some((_, slots))) => slots.into_iter().map(Ok).collect(),
                Ok(None) => pairs.iter().map(|(a, k)| arena.get_storage(a, k)).collect(),
                Err(e) => {
                    let msg = e.to_string();
                    (0..pairs.len())
                        .map(|_| Err(StoreError::Custom(msg.clone())))
                        .collect()
                }
            });
        }
        if pairs.len() == 1 {
            return Some(vec![
                self.state_snap
                    .get_storage_direct(AccountHash(H256(pairs[0].0)), SlotHash(H256(pairs[0].1)))
                    .map(|opt| opt.map(|be| ethrex_common::U256::from_big_endian(&be)))
                    .map_err(map_db_err),
            ]);
        }
        let slots: Vec<(AccountHash, SlotHash)> = pairs
            .iter()
            .map(|(a, s)| (AccountHash(H256(*a)), SlotHash(H256(*s))))
            .collect();
        Some(
            self.state_snap
                .multi_get_storage_direct(&slots)
                .into_iter()
                .map(|res| {
                    res.map(|opt| opt.map(|be| ethrex_common::U256::from_big_endian(&be)))
                        .map_err(map_db_err)
                })
                .collect(),
        )
    }

    #[inline]
    fn supports_raw_code_typed(&self) -> bool {
        self.code_slab.is_some()
    }

    #[inline]
    fn get_raw_code_typed(
        &self,
        code_hash: &[u8; 32],
    ) -> Option<Result<Option<Bytes>, StoreError>> {
        let slab_res = if let Some(arena) = self.active_arena() {
            arena.get_code(code_hash)?
        } else {
            let slab = self.code_slab.as_ref()?;
            slab.get(H256(*code_hash)).map_err(map_db_err)
        };
        match slab_res {
            Ok(Some(raw)) => Some(Ok(Some(raw))),
            Ok(None) => match self.history_view.get(ACCOUNT_CODES, code_hash) {
                Ok(Some(encoded)) => match ethrex_rlp::decode::decode_bytes(&encoded) {
                    Ok((raw, _)) => Some(Ok(Some(Bytes::copy_from_slice(raw)))),
                    Err(e) => Some(Err(StoreError::RLPDecode(e))),
                },
                Ok(None) => Some(Ok(None)),
                Err(e) => Some(Err(e)),
            },
            Err(e) => Some(Err(e)),
        }
    }

    fn get_raw_codes_batch_typed(
        &self,
        code_hashes: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<Bytes>, StoreError>>> {
        let mut results: Vec<Result<Option<Bytes>, StoreError>> =
            if let Some(arena) = self.active_arena() {
                arena.get_codes_batch(code_hashes)?
            } else {
                let slab = self.code_slab.as_ref()?;
                let hs: Vec<H256> = code_hashes.iter().map(|h| H256(*h)).collect();
                slab.get_batch(&hs)
                    .into_iter()
                    .map(|res| res.map_err(map_db_err))
                    .collect()
            };
        let missing_indices: Vec<usize> = results
            .iter()
            .enumerate()
            .filter_map(|(i, res)| matches!(res, Ok(None)).then_some(i))
            .collect();
        if !missing_indices.is_empty() {
            let missing_keys: Vec<&[u8]> = missing_indices
                .iter()
                .map(|&i| code_hashes[i].as_slice())
                .collect();
            let fallback_res = self.history_view.multi_get(ACCOUNT_CODES, &missing_keys);
            for (idx, res) in missing_indices.into_iter().zip(fallback_res) {
                results[idx] = match res {
                    Ok(Some(encoded)) => ethrex_rlp::decode::decode_bytes(&encoded)
                        .map(|(raw, _)| Some(Bytes::copy_from_slice(raw)))
                        .map_err(StoreError::RLPDecode),
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                };
            }
        }
        Some(results)
    }

    #[inline]
    fn supports_ira_read_arena(&self) -> bool {
        self.ira_enabled
    }

    #[inline]
    fn ira_arena_recommended(&self) -> bool {
        self.ira_enabled && self.ira_recommended
    }

    fn prepare_ira_primary(
        &self,
        hashed_accounts: &[[u8; 32]],
        hashed_slots: &[([u8; 32], [u8; 32])],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, StoreError> {
        let Some(arena) = self.get_or_init_arena() else {
            return Ok(false);
        };
        let probe = self.begin_buffered_prep_probe();
        let res = arena.prepare_primary(hashed_accounts, hashed_slots, &[], cancel);
        if matches!(res, Ok(true)) {
            self.finish_buffered_prep_probe(probe);
        }
        res
    }

    fn prepare_ira_from_bal(
        &self,
        bal: &ethrex_common::types::block_access_list::BlockAccessList,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, StoreError> {
        let Some(arena) = self.get_or_init_arena() else {
            return Ok(false);
        };
        let probe = self.begin_buffered_prep_probe();
        let res = arena.prepare_from_bal(bal, cancel);
        if matches!(res, Ok(true)) {
            self.finish_buffered_prep_probe(probe);
        }
        res
    }

    #[allow(clippy::type_complexity)]
    fn multi_get_flat_mixed_typed(
        &self,
        hashed_addresses: &[[u8; 32]],
        storage_pairs: &[([u8; 32], [u8; 32])],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<
        Result<
            (
                Vec<Option<ethrex_common::types::AccountState>>,
                Vec<Option<ethrex_common::U256>>,
            ),
            StoreError,
        >,
    > {
        let arena = self.get_or_init_arena()?;
        let probe = self.begin_buffered_prep_probe();
        match arena.prepare_mixed_batch(hashed_addresses, storage_pairs, cancel) {
            Ok(Some(res)) => {
                self.finish_buffered_prep_probe(probe);
                Some(Ok(res))
            }
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }

    fn cancel_ira_arena(&self) {
        self.view_cancelled.store(true, Ordering::Release);
        let mut guard = self
            .view_lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = true;
        self.arena_active.store(false, Ordering::Release);
        if let Some(arena) = self.ira_arena.get() {
            arena.cancel_and_release();
        }
    }

    #[inline]
    fn is_ira_arena_cancelled(&self) -> bool {
        self.view_cancelled.load(Ordering::Acquire)
            || self
                .ira_arena
                .get()
                .is_some_and(|arena| arena.is_cancelled_flag())
    }

    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        if is_ethrexdb_state_table(table) {
            if keys.is_empty() {
                return Vec::new();
            }
            if keys.len() == 1 {
                return vec![self.get(table, keys[0])];
            }
            return self
                .state_snap
                .multi_get_trie_db_keys(keys)
                .into_iter()
                .map(|res| res.map(|opt| opt.map(|b| b.to_vec())).map_err(map_db_err))
                .collect();
        }
        if table == ACCOUNT_CODES
            && let Some(ref slab) = self.code_slab
        {
            let mut results: Vec<Result<Option<Vec<u8>>, StoreError>> =
                Vec::with_capacity(keys.len());
            let mut missing_indices: Vec<usize> = Vec::new();
            for (idx, &k) in keys.iter().enumerate() {
                if let Ok(h) = <[u8; 32]>::try_from(k) {
                    match slab.get(H256(h)) {
                        Ok(Some(raw)) => {
                            results.push(Ok(Some(encode_raw_code_for_legacy_read(h, &raw))));
                        }
                        Ok(None) => {
                            results.push(Ok(None));
                            missing_indices.push(idx);
                        }
                        Err(e) => results.push(Err(map_db_err(e))),
                    }
                } else {
                    results.push(Ok(None));
                    missing_indices.push(idx);
                }
            }
            if !missing_indices.is_empty() {
                let missing_keys: Vec<&[u8]> = missing_indices.iter().map(|&i| keys[i]).collect();
                for (idx, res) in missing_indices
                    .into_iter()
                    .zip(self.history_view.multi_get(table, &missing_keys))
                {
                    results[idx] = res;
                }
            }
            return results;
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(ref slab) = self.code_slab
        {
            let mut results: Vec<Result<Option<Vec<u8>>, StoreError>> =
                Vec::with_capacity(keys.len());
            let mut missing_indices: Vec<usize> = Vec::new();
            for (idx, &k) in keys.iter().enumerate() {
                match code_slab_metadata_bytes(slab, k) {
                    Some(meta) => results.push(Ok(Some(meta.to_vec()))),
                    None => {
                        results.push(Ok(None));
                        missing_indices.push(idx);
                    }
                }
            }
            if !missing_indices.is_empty() {
                let missing_keys: Vec<&[u8]> = missing_indices.iter().map(|&i| keys[i]).collect();
                for (idx, res) in missing_indices
                    .into_iter()
                    .zip(self.history_view.multi_get(table, &missing_keys))
                {
                    results[idx] = res;
                }
            }
            return results;
        }
        self.history_view.multi_get(table, keys)
    }

    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    ) {
        if is_ethrexdb_state_table(table) {
            if keys.is_empty() {
                return;
            }
            if keys.len() == 1 {
                if let Err(e) = self.state_snap.trie_db_get_with(keys[0], |opt| {
                    f(0, Ok(opt));
                }) {
                    f(0, Err(map_db_err(e)));
                }
                return;
            }
            match table {
                ACCOUNT_FLATKEYVALUE => {
                    let mut accts = Vec::with_capacity(keys.len());
                    let mut all_translated = true;
                    for &k in keys {
                        match translate_ethrex_key(k) {
                            Ok(TranslatedEthrexKey::FlatAccount(acct)) => accts.push(acct),
                            _ => {
                                all_translated = false;
                                break;
                            }
                        }
                    }
                    if all_translated {
                        let mut buf = [0u8; 112];
                        for (idx, res) in self
                            .state_snap
                            .multi_get_accounts(&accts)
                            .into_iter()
                            .enumerate()
                        {
                            match res {
                                Ok(Some(acct)) => f(idx, Ok(Some(acct.encode_rlp_stack(&mut buf)))),
                                Ok(None) => f(idx, Ok(None)),
                                Err(e) => f(idx, Err(map_db_err(e))),
                            }
                        }
                        return;
                    }
                }
                STORAGE_FLATKEYVALUE => {
                    let mut slots: Vec<(AccountHash, SlotHash)> = Vec::with_capacity(keys.len());
                    let mut all_translated = true;
                    for &k in keys {
                        match translate_ethrex_key(k) {
                            Ok(TranslatedEthrexKey::FlatStorage { account, slot }) => {
                                slots.push((account, slot));
                            }
                            _ => {
                                all_translated = false;
                                break;
                            }
                        }
                    }
                    if all_translated {
                        let mut buf = [0u8; 33];
                        for (idx, res) in self
                            .state_snap
                            .multi_get_storage(&slots)
                            .into_iter()
                            .enumerate()
                        {
                            match res {
                                Ok(Some(val)) => {
                                    f(idx, Ok(Some(rlp_encode_u256_stack(&val, &mut buf))));
                                }
                                Ok(None) => f(idx, Ok(None)),
                                Err(e) => f(idx, Err(map_db_err(e))),
                            }
                        }
                        return;
                    }
                }
                _ => {}
            }
            for (idx, res) in self
                .state_snap
                .multi_get_trie_db_keys(keys)
                .into_iter()
                .enumerate()
            {
                match res {
                    Ok(Some(bytes)) => f(idx, Ok(Some(&bytes))),
                    Ok(None) => f(idx, Ok(None)),
                    Err(e) => f(idx, Err(map_db_err(e))),
                }
            }
            return;
        }
        if table == ACCOUNT_CODES
            && let Some(ref slab) = self.code_slab
        {
            let mut missing_indices: Vec<usize> = Vec::new();
            for (idx, &k) in keys.iter().enumerate() {
                if let Ok(h) = <[u8; 32]>::try_from(k) {
                    match slab.get(H256(h)) {
                        Ok(Some(raw)) => {
                            let encoded = encode_raw_code_for_legacy_read(h, &raw);
                            f(idx, Ok(Some(&encoded)));
                        }
                        Ok(None) => missing_indices.push(idx),
                        Err(e) => f(idx, Err(map_db_err(e))),
                    }
                } else {
                    missing_indices.push(idx);
                }
            }
            if !missing_indices.is_empty() {
                let missing_keys: Vec<&[u8]> = missing_indices.iter().map(|&i| keys[i]).collect();
                self.history_view.multi_get_pinned_with(
                    table,
                    &missing_keys,
                    &mut |sub_idx, res| {
                        f(missing_indices[sub_idx], res);
                    },
                );
            }
            return;
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(ref slab) = self.code_slab
        {
            let mut missing_indices: Vec<usize> = Vec::new();
            for (idx, &k) in keys.iter().enumerate() {
                match code_slab_metadata_bytes(slab, k) {
                    Some(meta) => f(idx, Ok(Some(&meta))),
                    None => missing_indices.push(idx),
                }
            }
            if !missing_indices.is_empty() {
                let missing_keys: Vec<&[u8]> = missing_indices.iter().map(|&i| keys[i]).collect();
                self.history_view.multi_get_pinned_with(
                    table,
                    &missing_keys,
                    &mut |sub_idx, res| {
                        f(missing_indices[sub_idx], res);
                    },
                );
            }
            return;
        }
        self.history_view.multi_get_pinned_with(table, keys, f)
    }

    fn warm_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
        attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> (usize, usize, bool) {
        if is_ethrexdb_state_table(table) {
            let mut hits = 0usize;
            let mut attempted = 0usize;
            let mut all_ok = true;
            let mut accts: Vec<AccountHash> = Vec::new();
            let mut slots: Vec<(AccountHash, SlotHash)> = Vec::new();
            let mut nodes: Vec<NodeKey> = Vec::new();
            for chunk in keys.chunks(256) {
                if should_stop() {
                    return (hits, attempted, false);
                }
                accts.clear();
                slots.clear();
                nodes.clear();
                for &k in chunk {
                    match translate_ethrex_key(k) {
                        Ok(TranslatedEthrexKey::FlatAccount(a)) => accts.push(a),
                        Ok(TranslatedEthrexKey::FlatStorage { account, slot }) => {
                            slots.push((account, slot));
                        }
                        Ok(TranslatedEthrexKey::StateNode(p)) => nodes.push(NodeKey::State(p)),
                        Ok(TranslatedEthrexKey::StorageNode { account, path }) => {
                            nodes.push(NodeKey::Storage { account, path });
                        }
                        Err(_) => {
                            all_ok = false;
                        }
                    }
                }
                let stats = self.state_snap.prefetch_mixed(&accts, &slots, &nodes);
                let n = chunk.len();
                attempted += n;
                hits += (stats.cache_hits + stats.pages_fetched) as usize;
                if let Some(c) = attempted_counter {
                    c.fetch_add(n, Ordering::Release);
                }
            }
            return (hits.min(attempted), attempted, all_ok && !should_stop());
        }
        self.history_view
            .warm_multi_get_until(table, keys, should_stop, attempted_counter)
    }

    fn speculative_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        fill_cache: bool,
        max_value_bytes: Option<usize>,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> SpeculativeBatchResult {
        if is_ethrexdb_state_table(table) {
            if should_stop() {
                return SpeculativeBatchResult::Cancelled;
            }
            let mut out = Vec::with_capacity(keys.len());
            for chunk in keys.chunks(256) {
                if should_stop() {
                    return SpeculativeBatchResult::Cancelled;
                }
                for res in self.state_snap.multi_get_trie_db_keys(chunk) {
                    match res {
                        Ok(Some(bytes)) => {
                            if max_value_bytes.is_some_and(|max| bytes.len() > max) {
                                out.push(Err(StoreError::Custom(format!(
                                    "speculative read value exceeds max size ({} bytes)",
                                    bytes.len()
                                ))));
                            } else {
                                out.push(Ok(Some(bytes.to_vec())));
                            }
                        }
                        Ok(None) => out.push(Ok(None)),
                        Err(e) => out.push(Err(map_db_err(e))),
                    }
                }
            }
            return SpeculativeBatchResult::Completed(out);
        }
        self.history_view.speculative_multi_get_until(
            table,
            keys,
            fill_cache,
            max_value_bytes,
            should_stop,
        )
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        if is_ethrexdb_state_table(table) {
            return Err(StoreError::Custom(format!(
                "prefix_iterator not supported on ethrexdb state table {table}"
            )));
        }
        self.history_view.prefix_iterator(table, prefix)
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        if is_ethrexdb_state_table(table) {
            return Ok(None);
        }
        self.history_view.first_key(table)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        if is_ethrexdb_state_table(table) {
            return Ok(None);
        }
        self.history_view.last_key(table)
    }
}

struct EthrexDbLockedView {
    state_snap: ReadSnapshot,
    // Declared LAST so `state_snap` drops BEFORE releasing `.ethrex_datadir.lock`.
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl StorageLockedView for EthrexDbLockedView {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.state_snap
            .trie_db_get_with(key, |opt| opt.map(|slice| slice.to_vec()))
            .map_err(map_db_err)
    }
}

struct EthrexDbHistoryLockedView {
    inner: Box<dyn StorageLockedView + 'static>,
    // Declared LAST so `inner` drops BEFORE releasing `.ethrex_datadir.lock`.
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl StorageLockedView for EthrexDbHistoryLockedView {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(key)
    }
}

struct EthrexDbHybridWriteBatch {
    history_tx: Box<dyn StorageWriteBatch + 'static>,
    history_tx_dirty: bool,
    failed: Option<String>,
    state_store: Arc<EthrexStateStore>,
    code_slab: Option<Arc<CodeSlab>>,
    code_slab_op_path: Option<PathBuf>,
    code_slab_ro_file: Option<Arc<std::fs::File>>,
    code_slab_write_lock: Arc<std::sync::RwLock<()>>,
    confirmed_flushed_code_slab: Arc<Mutex<(u64, u64, [u8; 32])>>,
    staged_codes: Vec<(H256, Vec<u8>)>,
    /// Deferred `ACCOUNT_CODE_METADATA` writes while `CodeSlab` is active. Flushed to
    /// `self.history_tx` on `commit()` only for hashes absent from `CodeSlab` (preserving
    /// legacy RocksDB metadata backfill for pre-`CodeSlab` upgraded datadirs while eliding
    /// redundant sidecar writes for `CodeSlab`-owned bytecodes regardless of put ordering).
    staged_code_metadata: Vec<(H256, Vec<u8>)>,
    commit_seq: Arc<AtomicU64>,
    has_state_writes: bool,
    new_state_root: Option<H256>,
    state_updates: Vec<PathUpdate>,
    storage_updates: HashMap<AccountHash, Vec<PathUpdate>>,
    storage_order: Vec<AccountHash>,
    wiped_storages: Vec<AccountHash>,
}

impl EthrexDbHybridWriteBatch {
    fn stage_state_kv(&mut self, key: &[u8], val: Option<&[u8]>) -> Result<(), StoreError> {
        if self.state_store.database().is_format_v2() {
            // Format v2 commits state atomically via `commit_flat_v2_block`; ignore stray trie writes.
            return Ok(());
        }
        self.has_state_writes = true;
        match translate_ethrex_key(key).map_err(map_diff_err)? {
            TranslatedEthrexKey::FlatAccount(account) => {
                let decoded = match val {
                    None | Some([]) => None,
                    Some(b) => Some(AccountState::decode_rlp(b).map_err(map_codec_err)?),
                };
                self.state_updates.push(PathUpdate::FlatAccount {
                    account,
                    state: decoded,
                });
            }
            TranslatedEthrexKey::FlatStorage { account, slot } => {
                let decoded = match val {
                    None | Some([]) => None,
                    Some(b) => {
                        let v = rlp_decode_u256(b).map_err(map_codec_err)?;
                        if v.is_zero() { None } else { Some(v) }
                    }
                };
                let entry = self.storage_updates.entry(account).or_insert_with(|| {
                    self.storage_order.push(account);
                    Vec::new()
                });
                entry.push(PathUpdate::FlatStorage {
                    slot,
                    value: decoded,
                });
            }
            TranslatedEthrexKey::StateNode(path) => {
                let bytes_opt = val.filter(|b| !b.is_empty()).map(Bytes::copy_from_slice);
                if path.is_empty() {
                    self.new_state_root = Some(match &bytes_opt {
                        Some(b) if b.as_ref() == [0x80] => EMPTY_TRIE_HASH,
                        Some(b) => keccak256(b),
                        None => EMPTY_TRIE_HASH,
                    });
                }
                self.state_updates.push(PathUpdate::Node {
                    path,
                    value: bytes_opt,
                });
            }
            TranslatedEthrexKey::StorageNode { account, path } => {
                let bytes_opt = val.filter(|b| !b.is_empty()).map(Bytes::copy_from_slice);
                let entry = self.storage_updates.entry(account).or_insert_with(|| {
                    self.storage_order.push(account);
                    Vec::new()
                });
                entry.push(PathUpdate::Node {
                    path,
                    value: bytes_opt,
                });
            }
        }
        Ok(())
    }

    fn stage_state_kv_owned(&mut self, key: &[u8], val: Option<Vec<u8>>) -> Result<(), StoreError> {
        if self.state_store.database().is_format_v2() {
            return Ok(());
        }
        self.has_state_writes = true;
        match translate_ethrex_key(key).map_err(map_diff_err)? {
            TranslatedEthrexKey::FlatAccount(account) => {
                let decoded = match val.as_deref() {
                    None | Some([]) => None,
                    Some(b) => Some(AccountState::decode_rlp(b).map_err(map_codec_err)?),
                };
                self.state_updates.push(PathUpdate::FlatAccount {
                    account,
                    state: decoded,
                });
            }
            TranslatedEthrexKey::FlatStorage { account, slot } => {
                let decoded = match val.as_deref() {
                    None | Some([]) => None,
                    Some(b) => {
                        let v = rlp_decode_u256(b).map_err(map_codec_err)?;
                        if v.is_zero() { None } else { Some(v) }
                    }
                };
                let entry = self.storage_updates.entry(account).or_insert_with(|| {
                    self.storage_order.push(account);
                    Vec::new()
                });
                entry.push(PathUpdate::FlatStorage {
                    slot,
                    value: decoded,
                });
            }
            TranslatedEthrexKey::StateNode(path) => {
                let bytes_opt = val.filter(|b| !b.is_empty()).map(Bytes::from);
                if path.is_empty() {
                    self.new_state_root = Some(match &bytes_opt {
                        Some(b) if b.as_ref() == [0x80] => EMPTY_TRIE_HASH,
                        Some(b) => keccak256(b),
                        None => EMPTY_TRIE_HASH,
                    });
                }
                self.state_updates.push(PathUpdate::Node {
                    path,
                    value: bytes_opt,
                });
            }
            TranslatedEthrexKey::StorageNode { account, path } => {
                let bytes_opt = val.filter(|b| !b.is_empty()).map(Bytes::from);
                let entry = self.storage_updates.entry(account).or_insert_with(|| {
                    self.storage_order.push(account);
                    Vec::new()
                });
                entry.push(PathUpdate::Node {
                    path,
                    value: bytes_opt,
                });
            }
        }
        Ok(())
    }
}

impl StorageWriteBatch for EthrexDbHybridWriteBatch {
    fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        if is_ethrexdb_state_table(table) {
            return self.stage_state_kv(key, Some(value));
        }
        if table == ACCOUNT_CODES
            && self.code_slab.is_some()
            && let Ok(h) = <[u8; 32]>::try_from(key)
        {
            let (raw_code, _) = ethrex_rlp::decode::decode_bytes(value)?;
            self.staged_codes.push((H256(h), raw_code.to_vec()));
            return Ok(());
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(ref slab) = self.code_slab
            && let Ok(h) = <[u8; 32]>::try_from(key)
        {
            let hash = H256(h);
            if !slab.contains(hash) {
                self.staged_code_metadata.push((hash, value.to_vec()));
            }
            return Ok(());
        }
        self.history_tx_dirty = true;
        self.history_tx.put(table, key, value)
    }

    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        if is_ethrexdb_state_table(table) {
            for (k, v) in batch {
                self.stage_state_kv_owned(&k, Some(v))?;
            }
            return Ok(());
        }
        if table == ACCOUNT_CODES && self.code_slab.is_some() {
            for (k, v) in batch {
                if let Ok(h) = <[u8; 32]>::try_from(k.as_slice()) {
                    let (raw_code, _) = ethrex_rlp::decode::decode_bytes(&v)?;
                    self.staged_codes.push((H256(h), raw_code.to_vec()));
                }
            }
            return Ok(());
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(ref slab) = self.code_slab
        {
            let mut passthrough = Vec::new();
            for (k, v) in batch {
                if let Ok(h) = <[u8; 32]>::try_from(k.as_slice()) {
                    let hash = H256(h);
                    if !slab.contains(hash) {
                        self.staged_code_metadata.push((hash, v));
                    }
                } else {
                    passthrough.push((k, v));
                }
            }
            if !passthrough.is_empty() {
                self.history_tx_dirty = true;
                self.history_tx.put_batch(table, passthrough)?;
            }
            return Ok(());
        }
        self.history_tx_dirty = true;
        self.history_tx.put_batch(table, batch)
    }

    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
        if is_ethrexdb_state_table(table) {
            return self.stage_state_kv(key, None);
        }
        if table == ACCOUNT_CODE_METADATA
            && self.code_slab.is_some()
            && let Ok(h) = <[u8; 32]>::try_from(key)
        {
            let hash = H256(h);
            self.staged_code_metadata
                .retain(|(staged_h, _)| *staged_h != hash);
        }
        self.history_tx_dirty = true;
        self.history_tx.delete(table, key)
    }

    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError> {
        if is_ethrexdb_state_table(table) {
            if !self.state_store.database().is_format_v2()
                && table == STORAGE_FLATKEYVALUE
                && start.len() == 66
                && start[64] == 16
                && start[65] == 17
                && let Ok(acct_path) = NibblePath::from_nibbles(&start[..64])
                && let Some(acct_h256) = acct_path.prefix_h256()
            {
                let owner = AccountHash(acct_h256);
                self.has_state_writes = true;
                self.wiped_storages.push(owner);
                if let Some(ups) = self.storage_updates.get_mut(&owner) {
                    ups.clear();
                }
            }
            return Ok(());
        }
        if table == ACCOUNT_CODE_METADATA && self.code_slab.is_some() {
            self.staged_code_metadata.retain(|(staged_h, _)| {
                let k = staged_h.as_bytes().as_slice();
                !(k >= start && k < end)
            });
        }
        self.history_tx_dirty = true;
        self.history_tx.delete_range(table, start, end)
    }

    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError> {
        self.history_tx_dirty = true;
        self.history_tx.merge(table, key, operand)
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        self.commit_with_optional_hook(None)
    }

    fn commit_with_pre_hook(
        &mut self,
        pre_commit: &mut dyn FnMut() -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.commit_with_optional_hook(Some(pre_commit))
    }
}

impl EthrexDbHybridWriteBatch {
    fn commit_with_optional_hook(
        &mut self,
        caller_pre_hook: Option<&mut dyn FnMut() -> Result<(), StoreError>>,
    ) -> Result<(), StoreError> {
        if let Some(ref reason) = self.failed {
            return Err(StoreError::Custom(format!(
                "EthrexDbHybridWriteBatch already failed: {reason}"
            )));
        }
        let res = self.commit_inner(caller_pre_hook);
        if let Err(ref err) = res {
            self.failed = Some(err.to_string());
        }
        res
    }

    fn commit_inner(
        &mut self,
        mut caller_pre_hook: Option<&mut dyn FnMut() -> Result<(), StoreError>>,
    ) -> Result<(), StoreError> {
        // Lock order matches `flush_code_slab_and_sync_history`: `code_slab_write_lock` ->
        // `history` writer lock.
        //
        // Protocol for mixed history + `CodeSlab` batches:
        // 1. Pre-validate `CodeSlab` identity/extent and bytecode keccak256 hashes, and compute
        //    exact post-append `(expected_floor_bytes, expected_floor_codes)` for all newly added
        //    non-empty bytecodes so `CODE_SLAB_FLOOR_META_KEY` is written atomically in the EXACT
        //    SAME history transaction as the dependent history records.
        // 2. Stage any legacy `ACCOUNT_CODE_METADATA` misses into `history_tx`.
        // 3. Call `history_tx.commit_with_pre_hook(&mut publish_codes)`:
        //    - Under `history`'s writer lock, ALL fallible history merge resolution, WAL/manifest
        //      capacity validation, and WAL rotation run FIRST -> malformed/oversized history
        //      batches fail BEFORE `CodeSlab::put_batch` or `caller_pre_hook` ever runs.
        //    - Then `caller_pre_hook` (if any), `CodeSlab::put_batch`, and `CodeSlab::flush` run
        //      strictly BEFORE writing any history WAL/segment bytes -> if `CodeSlab` fails (e.g.
        //      ENOSPC), ZERO history is committed; and if history auto-compacts immediately or on
        //      any subsequent batch, `ethrexdb.code` is ALREADY durably fsynced AND its matching
        //      `CODE_SLAB_FLOOR_META_KEY` is atomically committed alongside the history records!
        let _slab_write_guard = if self.code_slab.is_some() && !self.staged_codes.is_empty() {
            Some(self.code_slab_write_lock.write().map_err(|_| {
                StoreError::Custom("code_slab_write_lock poisoned during commit".to_string())
            })?)
        } else {
            None
        };
        let _slab_read_guard = if self.code_slab.is_some() && self.staged_codes.is_empty() {
            Some(self.code_slab_write_lock.read().map_err(|_| {
                StoreError::Custom("code_slab_write_lock poisoned during commit".to_string())
            })?)
        } else {
            None
        };
        let mut expected_post_slab_floor: Option<(u64, u64, [u8; 32])> = None;
        if let Some(ref slab) = self.code_slab {
            if !self.staged_codes.is_empty() {
                let pre_stats = slab.stats();
                if let (Some(op_path), Some(pinned_fd)) = (
                    self.code_slab_op_path.as_deref(),
                    self.code_slab_ro_file.as_deref(),
                ) {
                    verify_code_slab_file_identity_and_extent(
                        op_path,
                        pinned_fd,
                        pre_stats.data_bytes,
                    )?;
                }
                let pre_digest = {
                    let confirmed = *self.confirmed_flushed_code_slab.lock().map_err(|_| {
                        StoreError::Custom("confirmed_flushed_code_slab mutex poisoned".to_string())
                    })?;
                    if pre_stats.data_bytes > confirmed.0 {
                        if let (Some(op_path), Some(pinned_fd)) = (
                            self.code_slab_op_path.as_deref(),
                            self.code_slab_ro_file.as_deref(),
                        ) {
                            advance_code_slab_digest_from_fd(
                                pinned_fd,
                                op_path,
                                confirmed.0,
                                confirmed.2,
                                pre_stats.data_bytes,
                            )?
                        } else {
                            confirmed.2
                        }
                    } else {
                        confirmed.2
                    }
                };
                let mut seen_new: std::collections::HashSet<H256> =
                    std::collections::HashSet::with_capacity(self.staged_codes.len());
                let mut cur_offset = pre_stats.data_bytes;
                let mut next_digest = pre_digest;
                let mut added_bytes = 0u64;
                let mut added_codes = 0u64;
                for (expected_hash, raw_code) in &self.staged_codes {
                    let actual_hash = keccak256(raw_code);
                    if actual_hash != *expected_hash {
                        return Err(StoreError::Custom(format!(
                            "bytecode hash mismatch: expected {expected_hash}, got {actual_hash}"
                        )));
                    }
                    if !raw_code.is_empty()
                        && expected_hash.0 != ethrex_common::constants::EMPTY_KECCAK_HASH.0
                        && !slab.contains(*expected_hash)
                        && seen_new.insert(*expected_hash)
                    {
                        let rec_len = u32::try_from(raw_code.len()).map_err(|_| {
                            StoreError::Custom("CodeSlab bytecode length overflow".to_string())
                        })?;
                        next_digest = code_slab_digest_step(
                            next_digest,
                            cur_offset,
                            expected_hash.0,
                            rec_len,
                        );
                        let rec_bytes = 40u64.saturating_add(raw_code.len() as u64);
                        cur_offset = cur_offset.checked_add(rec_bytes).ok_or_else(|| {
                            StoreError::Custom("CodeSlab byte extent overflow".to_string())
                        })?;
                        added_bytes = added_bytes.checked_add(rec_bytes).ok_or_else(|| {
                            StoreError::Custom("CodeSlab byte extent overflow".to_string())
                        })?;
                        added_codes = added_codes.saturating_add(1);
                    }
                }
                if added_codes > 0 {
                    let next_bytes =
                        pre_stats
                            .data_bytes
                            .checked_add(added_bytes)
                            .ok_or_else(|| {
                                StoreError::Custom("CodeSlab byte extent overflow".to_string())
                            })?;
                    let next_codes = pre_stats.num_codes.saturating_add(added_codes);
                    expected_post_slab_floor = Some((next_bytes, next_codes, next_digest));
                }
            }
            if !self.staged_code_metadata.is_empty() {
                let staged_hashes: std::collections::HashSet<H256> =
                    self.staged_codes.iter().map(|(h, _)| *h).collect();
                for (h, val) in self.staged_code_metadata.drain(..) {
                    if !slab.contains(h) && !staged_hashes.contains(&h) {
                        self.history_tx_dirty = true;
                        self.history_tx
                            .put(ACCOUNT_CODE_METADATA, h.as_bytes(), &val)?;
                    }
                }
            }
            // Whenever this batch writes to `history_tx`, atomically include the exact post-batch
            // `CODE_SLAB_FLOOR_META_KEY` inside the SAME history transaction (keeping CodeSlab-only
            // batches at zero sidecar commits while guaranteeing that even automatic history
            // compaction can never advance durable history ahead of `CodeSlab`'s durable floor!).
            // For history-only batches, verify `slab.stats()` has NOT drifted ahead of
            // `confirmed_flushed_code_slab` (which happens if an earlier batch's `put_batch()`
            // succeeded and its `flush_code_slab()` failed!) so unconfirmed writes can NEVER
            // contaminate a durable history floor!
            if self.history_tx_dirty {
                let (floor_bytes, floor_codes, floor_digest) = match expected_post_slab_floor {
                    Some(exp) => exp,
                    None => {
                        let cur = slab.stats();
                        let confirmed = *self.confirmed_flushed_code_slab.lock().map_err(|_| {
                            StoreError::Custom(
                                "confirmed_flushed_code_slab mutex poisoned".to_string(),
                            )
                        })?;
                        if cur.data_bytes > confirmed.0 || cur.num_codes > confirmed.1 {
                            return Err(StoreError::Custom(format!(
                                "CodeSlab has unconfirmed unflushed writes ({} bytes / {} codes > confirmed {} bytes / {} codes); refusing history commit until flush() succeeds",
                                cur.data_bytes, cur.num_codes, confirmed.0, confirmed.1
                            )));
                        }
                        confirmed
                    }
                };
                if floor_bytes > 0 || floor_codes > 0 {
                    self.history_tx.put(
                        MISC_VALUES,
                        CODE_SLAB_FLOOR_META_KEY,
                        &encode_code_slab_floor(floor_bytes, floor_codes, floor_digest),
                    )?;
                }
            }
        }
        let state_store = &self.state_store;
        let slab_opt = self.code_slab.as_ref();
        let slab_op_path = self.code_slab_op_path.as_deref();
        let slab_ro_file = self.code_slab_ro_file.as_deref();
        let confirmed_flushed = &self.confirmed_flushed_code_slab;
        let staged_codes = &mut self.staged_codes;
        let mut publish_codes = || -> Result<(), StoreError> {
            if let Some(ref mut hook) = caller_pre_hook {
                hook()?;
            }
            if let Some(slab) = slab_opt
                && !staged_codes.is_empty()
            {
                if let Some(op_path) = slab_op_path {
                    verify_code_slab_aux_paths_safe(op_path)?;
                }
                let items: Vec<(H256, &[u8])> = staged_codes
                    .iter()
                    .map(|(h, b)| (*h, b.as_slice()))
                    .collect();
                slab.put_batch(&items).map_err(map_db_err)?;
                state_store.flush_code_slab().map_err(map_db_err)?;
                let post_stats = slab.stats();
                if let Some((exp_bytes, exp_codes, _)) = expected_post_slab_floor
                    && (post_stats.data_bytes < exp_bytes || post_stats.num_codes < exp_codes)
                {
                    return Err(StoreError::Custom(format!(
                        "CodeSlab stats after put_batch/flush ({} bytes, {} codes) fell below expected durable floor ({exp_bytes} bytes, {exp_codes} codes)",
                        post_stats.data_bytes, post_stats.num_codes
                    )));
                }
                if let (Some(op_path), Some(pinned_fd)) = (slab_op_path, slab_ro_file) {
                    verify_code_slab_file_identity_and_extent(
                        op_path,
                        pinned_fd,
                        post_stats.data_bytes,
                    )?;
                }
                {
                    let mut confirmed = confirmed_flushed.lock().map_err(|_| {
                        StoreError::Custom("confirmed_flushed_code_slab mutex poisoned".to_string())
                    })?;
                    if post_stats.data_bytes > confirmed.0 {
                        let new_digest = if let Some((exp_bytes, _, exp_digest)) =
                            expected_post_slab_floor
                            && post_stats.data_bytes == exp_bytes
                        {
                            exp_digest
                        } else if let (Some(op_path), Some(pinned_fd)) =
                            (slab_op_path, slab_ro_file)
                        {
                            advance_code_slab_digest_from_fd(
                                pinned_fd,
                                op_path,
                                confirmed.0,
                                confirmed.2,
                                post_stats.data_bytes,
                            )?
                        } else {
                            confirmed.2
                        };
                        confirmed.0 = post_stats.data_bytes;
                        confirmed.1 = confirmed.1.max(post_stats.num_codes);
                        confirmed.2 = new_digest;
                    } else {
                        confirmed.1 = confirmed.1.max(post_stats.num_codes);
                    }
                }
                staged_codes.clear();
            }
            Ok(())
        };
        if self.history_tx_dirty {
            self.history_tx.commit_with_pre_hook(&mut publish_codes)?;
            self.history_tx_dirty = false;
        } else {
            publish_codes()?;
        }
        drop(_slab_write_guard);
        if !self.has_state_writes || self.state_store.database().is_format_v2() {
            return Ok(());
        }

        let parent = self.state_store.database().head_block();
        let next_num = self.commit_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let state_root = self.new_state_root.unwrap_or(parent.state_root);
        let mut pre = [0u8; 40];
        pre[..8].copy_from_slice(&next_num.to_le_bytes());
        pre[8..40].copy_from_slice(state_root.as_bytes());
        let block = BlockId {
            number: next_num,
            hash: keccak256(&pre),
            state_root,
        };

        let mut storage_updates = Vec::with_capacity(self.storage_order.len());
        for owner in self.storage_order.drain(..) {
            if let Some(ups) = self.storage_updates.remove(&owner)
                && !ups.is_empty()
            {
                storage_updates.push((owner, ups));
            }
        }

        let diff = StateDiff {
            parent,
            block,
            state_updates: std::mem::take(&mut self.state_updates),
            storage_updates,
            wiped_storages: std::mem::take(&mut self.wiped_storages),
        };
        self.state_store
            .database()
            .commit_block_prevalidated(diff)
            .map_err(map_db_err)?;
        self.has_state_writes = false;
        self.new_state_root = None;
        Ok(())
    }
}

impl<H: ChainHistoryStore> EthrexDbHybridBackend<H> {
    #[inline]
    fn ensure_writable(&self, op: &str) -> Result<(), StoreError> {
        if self.read_only || self.state_store().database().is_read_only() {
            return Err(StoreError::Custom(format!(
                "cannot {op}: EthrexDbHybridBackend opened read-only"
            )));
        }
        Ok(())
    }
}

impl<H: ChainHistoryStore> StorageBackend for EthrexDbHybridBackend<H> {
    fn read_only_ethrexdb(&self) -> Option<crate::backend::read_only::ReadOnlyEthrexDb> {
        if !self.read_only {
            return None;
        }
        crate::backend::read_only::ReadOnlyEthrexDb::new(self.state_store().database_arc())
            .map(|handle| handle.with_lock_guard(self._datadir_lock.clone()))
    }

    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        self.ensure_writable("clear_table")?;
        if is_ethrexdb_state_table(table) {
            return Ok(());
        }
        self.history.clear_table(table)
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        let history_view = self.history.begin_read()?;
        let is_inline_merkle_v2 = store.database().is_format_v2();
        let state_snap = store.database().begin_read(At::Head).map_err(map_db_err)?;
        drop(_fence);
        Ok(Arc::new(EthrexDbHybridReadView {
            history_view,
            state_snap,
            code_slab: store.code_slab(),
            is_inline_merkle_v2,
            ira_enabled: false,
            ira_recommended: false,
            track_buffered_cold_reads: false,
            ira_buffered_slow_point_reads: Arc::clone(&self.ira_buffered_slow_point_reads),
            ira_buffered_prep_us: Arc::clone(&self.ira_buffered_prep_us),
            ira_pins: Arc::clone(&self.ira_pins),
            arena_active: std::sync::atomic::AtomicBool::new(false),
            view_cancelled: std::sync::atomic::AtomicBool::new(false),
            view_lifecycle: Mutex::new(false),
            ira_arena: std::sync::OnceLock::new(),
            _datadir_lock: self._datadir_lock.clone(),
        }))
    }

    fn has_read_cache(&self) -> bool {
        true
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        if is_ethrexdb_state_table(table) {
            let store = self.state_store();
            let snap = store.database().begin_read(At::Head).map_err(map_db_err)?;
            return snap
                .trie_db_get_with(key, |opt| match opt {
                    Some(bytes) => {
                        f(bytes);
                        true
                    }
                    None => false,
                })
                .map_err(map_db_err);
        }
        if table == ACCOUNT_CODES
            && let Some(slab) = self.state_store().code_slab()
            && let Ok(h) = <[u8; 32]>::try_from(key)
            && let Some(raw) = slab.get(H256(h)).map_err(map_db_err)?
        {
            let encoded = encode_raw_code_for_legacy_read(h, &raw);
            f(&encoded);
            return Ok(true);
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(slab) = self.state_store().code_slab()
            && let Some(meta) = code_slab_metadata_bytes(&slab, key)
        {
            f(&meta);
            return Ok(true);
        }
        self.history.get_pinned_with(table, key, f)
    }

    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        if is_ethrexdb_state_table(table) {
            return self.get_pinned_with(table, key, f);
        }
        if table == ACCOUNT_CODES && self.state_store().code_slab().is_some() {
            return self.get_pinned_with(table, key, f);
        }
        if table == ACCOUNT_CODE_METADATA
            && let Some(slab) = self.state_store().code_slab()
            && let Ok(h) = <[u8; 32]>::try_from(key)
            && slab.contains(H256(h))
        {
            // CodeSlab is authoritative for this hash (every normal read synthesizes length
            // from CodeSlab, shadowing any legacy RocksDB metadata row). Return `Ok(false)`
            // without populating CodeSlab's cache so `verify_account_code_integrity` neither
            // pollutes CodeSlab's LRU nor fails on a shadowed corrupt legacy sidecar row
            // after authenticated bytecode repair.
            return Ok(false);
        }
        self.history.get_pinned_no_cache_with(table, key, f)
    }

    #[inline]
    fn get_flat_account_typed(
        &self,
        hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        let store = self.state_store();
        let snap = match store.database().begin_read(At::Head) {
            Ok(s) => s,
            Err(e) => return Some(Err(map_db_err(e))),
        };
        Some(
            snap.get_account_direct(AccountHash(H256(*hashed_address)))
                .map(|opt| opt.map(convert_account_state))
                .map_err(map_db_err),
        )
    }

    #[inline]
    fn get_raw_code_typed(
        &self,
        code_hash: &[u8; 32],
    ) -> Option<Result<Option<Bytes>, StoreError>> {
        if !self.code_slab_enabled {
            return None;
        }
        match self.state_store().get_code(H256(*code_hash)) {
            Ok(Some(raw)) => Some(Ok(Some(raw))),
            Ok(None) => {
                // Fall back to sidecar `ACCOUNT_CODES` so enabling CodeSlab on an existing
                // hybrid database never hides previously persisted bytecodes.
                let view = match self.history.begin_read() {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                };
                match view.get(ACCOUNT_CODES, code_hash) {
                    Ok(Some(encoded)) => match ethrex_rlp::decode::decode_bytes(&encoded) {
                        Ok((raw, _)) => Some(Ok(Some(Bytes::copy_from_slice(raw)))),
                        Err(e) => Some(Err(StoreError::RLPDecode(e))),
                    },
                    Ok(None) => Some(Ok(None)),
                    Err(e) => Some(Err(e)),
                }
            }
            Err(e) => Some(Err(map_db_err(e))),
        }
    }

    #[inline]
    fn contains_raw_code_typed(&self, code_hash: &[u8; 32]) -> Option<bool> {
        if self.code_slab_enabled && self.state_store().contains_code(H256(*code_hash)) {
            return Some(true);
        }
        // Zero-copy sidecar existence check (no Vec<u8> allocation, no jumpdest scan, no
        // bytecode LRU thrash). Return `None` on sidecar read errors so the fallible general
        // lookup path propagates them.
        self.history
            .get_pinned_with(ACCOUNT_CODES, code_hash, &mut |_| ())
            .ok()
    }

    #[inline]
    fn is_inline_merkle_v2(&self) -> bool {
        self.state_store().database().is_format_v2()
    }

    #[inline]
    fn inline_merkle_v2_has_root(&self, state_root: ethrex_common::H256) -> bool {
        let store = self.state_store();
        store.database().is_format_v2() && store.has_state_root(H256(state_root.0))
    }

    #[inline]
    fn inline_merkle_v2_can_extend_root(&self, state_root: ethrex_common::H256) -> bool {
        if self.read_only {
            return false;
        }
        let store = self.state_store();
        store.database().is_format_v2() && store.can_extend_state_root(H256(state_root.0))
    }

    #[inline]
    fn inline_merkle_v2_has_block(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> bool {
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return false;
        }
        let expected = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: H256(state_root.0),
        };
        let head = db.head_block();
        if head == expected {
            return true;
        }
        if block_number == 0
            && head.number == 0
            && head.hash == H256::ZERO
            && head.state_root == expected.state_root
        {
            return true;
        }
        db.begin_read(At::BlockHash(expected.hash))
            .is_ok_and(|snap| snap.block() == expected)
    }

    #[inline]
    fn inline_merkle_v2_can_extend_block(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> bool {
        if self.read_only {
            return false;
        }
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return false;
        }
        let expected = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: H256(state_root.0),
        };
        let head = db.head_block();
        if head == expected {
            return true;
        }
        if block_number == 0
            && head.number == 0
            && head.hash == H256::ZERO
            && head.state_root == expected.state_root
        {
            return true;
        }
        // Acquire-Release coherent floor read:
        // Writer publishes `in_flight` (Release) before calling `checkpoint_through`, publishes
        // `sealed` (Release on error) or `durable` (on ok) BEFORE clearing `in_flight = 0`
        // (Release). Reading `in_flight` FIRST (Acquire), then `sealed` (Acquire), then `durable`
        // guarantees a reader can never observe `in_flight == 0` alongside stale `sealed`/`durable`.
        let in_flight = self.in_flight_ckpt_floor.load(Ordering::Acquire);
        let sealed = self.sealed_rollback_floor.load(Ordering::Acquire);
        let durable = db.durable_head().block;
        let floor = in_flight.max(sealed).max(durable.number);
        let lag = self.base_cfg.checkpoint_lag.unwrap_or(1) as u64;
        if block_number < floor || head.number.saturating_sub(block_number) > lag {
            return false;
        }
        db.begin_read(At::BlockHash(expected.hash))
            .is_ok_and(|snap| snap.block() == expected)
    }

    #[inline]
    fn inline_merkle_v2_rollback_window(&self) -> usize {
        if self.read_only {
            return 0;
        }
        self.base_cfg.checkpoint_lag.unwrap_or(1)
    }

    #[inline]
    fn inline_merkle_v2_rollback_floor(&self) -> Option<u64> {
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return None;
        }
        // Acquire-Release coherent read order (`in_flight` -> `sealed` -> `durable`).
        let in_flight = self.in_flight_ckpt_floor.load(Ordering::Acquire);
        let sealed = self.sealed_rollback_floor.load(Ordering::Acquire);
        let durable = db.durable_head().block.number;
        Some(in_flight.max(sealed).max(durable))
    }

    #[inline]
    fn inline_merkle_v2_unsealed_depth(&self) -> usize {
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return 0;
        }
        let head = db.head_block().number;
        let durable = db.durable_head().block.number;
        usize::try_from(head.saturating_sub(durable)).unwrap_or(usize::MAX)
    }

    #[inline]
    fn inline_merkle_v2_in_flight_checkpoint_target(&self) -> Option<(u64, ethrex_common::H256)> {
        self.in_flight_ckpt_target
            .lock()
            .ok()
            .and_then(|guard| *guard)
    }

    #[inline]
    fn lock_v2_branch_mutation(&self) -> Result<Option<std::sync::MutexGuard<'_, ()>>, StoreError> {
        self.ensure_writable("lock_v2_branch_mutation")?;
        self.v2_branch_lock
            .lock()
            .map(Some)
            .map_err(|_| StoreError::LockError)
    }

    #[inline]
    fn inline_merkle_v2_head_root(&self) -> Option<ethrex_common::H256> {
        let store = self.state_store();
        store
            .database()
            .is_format_v2()
            .then(|| ethrex_common::H256::from(store.database().head_block().state_root.0))
    }

    #[inline]
    fn inline_merkle_v2_head_block(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        let store = self.state_store();
        store.database().is_format_v2().then(|| {
            let h = store.database().head_block();
            (
                h.number,
                ethrex_common::H256::from(h.hash.0),
                ethrex_common::H256::from(h.state_root.0),
            )
        })
    }

    #[inline]
    fn inline_merkle_v2_durable_head_block(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        let store = self.state_store();
        store.database().is_format_v2().then(|| {
            let h = store.database().durable_head().block;
            (
                h.number,
                ethrex_common::H256::from(h.hash.0),
                ethrex_common::H256::from(h.state_root.0),
            )
        })
    }

    fn get_inline_merkle_v2_hashed_proof(
        &self,
        state_root: ethrex_common::H256,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<crate::api::InlineMerkleV2Proof>, StoreError> {
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return Ok(None);
        }
        if state_root == *ethrex_common::constants::EMPTY_TRIE_HASH {
            return Ok(Some(crate::api::InlineMerkleV2Proof {
                account: None,
                account_proof: Vec::new(),
                storage_proofs: slot_hashes
                    .iter()
                    .map(|&s| (s, ethrex_common::U256::zero(), Vec::new()))
                    .collect(),
            }));
        }
        let snap = match db.begin_read(At::StateRoot(H256(state_root.0))) {
            Ok(snap) => snap,
            Err(ethrexdb::DbError::StateUnavailable) => return Ok(None),
            Err(err) => return Err(map_db_err(err)),
        };
        let acct_hash = AccountHash(H256(account_hash.0));
        let db_slots: Vec<SlotHash> = slot_hashes.iter().map(|s| SlotHash(H256(s.0))).collect();
        let proof = snap
            .get_proof_v6(acct_hash, &db_slots)
            .map_err(map_db_err)?;
        Ok(Some(crate::api::InlineMerkleV2Proof {
            account: proof.state.map(convert_account_state),
            account_proof: proof.account_proof,
            storage_proofs: proof
                .storage_proofs
                .into_iter()
                .map(|sp| {
                    (
                        ethrex_common::H256::from(sp.slot.0.0),
                        ethrex_common::U256::from_big_endian(&sp.value.0),
                        sp.proof,
                    )
                })
                .collect(),
        }))
    }

    #[inline]
    fn inline_merkle_v2_generation(&self) -> u64 {
        self.pub_fence.current_generation()
    }

    fn rollback_inline_merkle_v2_if_head(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> Result<bool, StoreError> {
        self.ensure_writable("rollback_inline_merkle_v2_if_head")?;
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return Ok(false);
        }
        store
            .rollback_if_head(BlockId {
                number: block_number,
                hash: H256(block_hash.0),
                state_root: H256(state_root.0),
            })
            .map_err(map_db_err)
    }

    fn rollback_inline_merkle_v2_to_block(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        self.ensure_writable("rollback_inline_merkle_v2_to_block")?;
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return Ok(());
        }
        self.ensure_parent_head(&store, block_number, block_hash, state_root)?;
        Ok(())
    }

    fn checkpoint_inline_merkle_v2_through(
        &self,
        block_hash: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        self.ensure_writable("checkpoint_inline_merkle_v2_through")?;
        self.flush_or_checkpoint_canonical(Some(block_hash), false)
    }

    fn flush_code_slab(&self) -> Result<(), StoreError> {
        self.ensure_writable("flush_code_slab")?;
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        self.flush_code_slab_and_sync_history(&store, false, false)
    }

    fn bulk_load_inline_merkle_v2(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        accounts: BulkAccountIter<'_>,
        slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<ethrex_common::H256, StoreError> {
        self.ensure_writable("bulk_load_inline_merkle_v2")?;
        self.bulk_load_inline_merkle_v2_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            accounts,
            slot_opener,
            false,
        )
    }

    fn bulk_load_inline_merkle_v2_staged_pivot(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        accounts: BulkAccountIter<'_>,
        slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<ethrex_common::H256, StoreError> {
        self.ensure_writable("bulk_load_inline_merkle_v2_staged_pivot")?;
        self.bulk_load_inline_merkle_v2_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            accounts,
            slot_opener,
            true,
        )
    }

    fn bulk_load_inline_merkle_v2_sharded_staged_pivot(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        source: &dyn ShardedFlatStateSource,
    ) -> Result<ethrex_common::H256, StoreError> {
        self.ensure_writable("bulk_load_inline_merkle_v2_sharded_staged_pivot")?;
        self.bulk_load_inline_merkle_v2_sharded_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            source,
            true,
        )
    }

    fn stage_inline_merkle_v2_pivot(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        accounts: BulkAccountIter<'_>,
        slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        self.ensure_writable("stage_inline_merkle_v2_pivot")?;
        let staged = self.stage_inline_merkle_v2_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            accounts,
            slot_opener,
        )?;
        Ok(Box::new(staged))
    }

    fn stage_inline_merkle_v2_sharded_pivot(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        source: &dyn ShardedFlatStateSource,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        self.ensure_writable("stage_inline_merkle_v2_sharded_pivot")?;
        let staged = self.stage_inline_merkle_v2_sharded_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            source,
        )?;
        Ok(Box::new(staged))
    }

    fn open_inline_merkle_v2_sharded_bulk_session(
        &self,
        shard_ranges: &[(u8, u8)],
    ) -> Result<Box<dyn ShardedBulkLoadSession>, StoreError> {
        self.ensure_writable("open_inline_merkle_v2_sharded_bulk_session")?;
        let session = self.open_inline_merkle_v2_sharded_bulk_session_inner(shard_ranges)?;
        Ok(Box::new(session))
    }

    fn finish_inline_merkle_v2_sharded_bulk_session(
        &self,
        session: Box<dyn ShardedBulkLoadSession>,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        self.ensure_writable("finish_inline_merkle_v2_sharded_bulk_session")?;
        let session = session
            .into_any()
            .downcast::<EthrexDbShardedBulkSession>()
            .map_err(|_| {
                StoreError::Custom(
                    "invalid EthrexDB sharded bulk-load session handle type".to_string(),
                )
            })?;
        let staged = self.finish_inline_merkle_v2_sharded_bulk_session_inner(
            *session,
            block_number,
            block_hash,
            expected_state_root,
        )?;
        Ok(Box::new(staged))
    }

    fn activate_staged_inline_merkle_v2_pivot(
        &self,
        staged: Box<dyn StagedInlineMerkleV2Pivot>,
        keep_manifest: bool,
    ) -> Result<ethrex_common::H256, StoreError> {
        self.ensure_writable("activate_staged_inline_merkle_v2_pivot")?;
        let staged = staged
            .into_any()
            .downcast::<StagedEthrexDbPivot>()
            .map_err(|_| {
                StoreError::Custom("invalid staged EthrexDB pivot handle type".to_string())
            })?;
        self.activate_staged_ethrexdb_pivot(*staged, keep_manifest)
    }

    fn backend_instance_token(&self) -> Option<Arc<()>> {
        Some(Arc::clone(&self.instance_token))
    }

    fn scrub_code_slab_on_disk(&self) -> Result<(), StoreError> {
        let existing_store = self.state_store();
        if !self.read_only {
            existing_store.flush_code_slab().map_err(map_db_err)?;
        }
        if let Some(slab) = existing_store.code_slab() {
            slab.scrub_all().map_err(map_db_err)?;
        }
        Ok(())
    }

    fn rollback_pending_pivot_installation(&self) -> Result<(), StoreError> {
        self.ensure_writable("rollback_pending_pivot_installation")?;
        let _swap_guard = self
            .swap_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb swap_lock poisoned".to_string()))?;
        let mut sflt_pause = self.auto_sflt.pause_and_join();
        let _ckpt_guard = self
            .ckpt_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb ckpt_lock poisoned".to_string()))?;
        let _branch_guard = self
            .v2_branch_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let mut excl_fence = self.pub_fence.acquire_exclusive()?;

        let op_dir = self.verified_op_dir()?.to_path_buf();
        let manifest_path = pivot_manifest_path(&op_dir);
        let prev_path = prev_state_path(&op_dir);
        let live_path = op_dir.join(ETHREXDB_STATE_FILENAME);
        if !path_try_exists(&manifest_path, "stat pivot manifest for rollback")? {
            return Ok(());
        }
        let raw = read_pivot_manifest_safe(&manifest_path, "pivot manifest for rollback")?;
        let manifest: PivotInstallManifest = serde_json::from_slice(&raw)
            .map_err(|e| StoreError::Custom(format!("parse pivot manifest for rollback: {e}")))?;
        if !manifest.has_prev
            || !path_try_exists(&prev_path, "stat previous backup for pivot rollback")?
        {
            return Err(StoreError::Custom(format!(
                "pivot rollback failed: previous state backup {} is unavailable (has_prev={})",
                prev_path.display(),
                manifest.has_prev
            )));
        }
        let expected_prev = BlockId {
            number: manifest.prev_block_number,
            hash: H256(manifest.prev_block_hash),
            state_root: H256(manifest.prev_state_root),
        };
        // Peek (do NOT take!) the retained hard-linked store before fallible `rename` so a
        // rename failure never loses the retained handle, and swap live memory IMMEDIATELY after
        // `rename` succeeds (before `fsync`) so disk and memory can never split on an fsync error.
        let retained_prev = self.pending_prev_store.lock().ok().and_then(|slot| {
            slot.as_ref()
                .map(|p| (Arc::clone(&p.store), p.sealed_rollback_floor, p.state_inode))
        });
        #[cfg(unix)]
        let restored_state_inode: Option<(u64, u64)>;
        let (restored_store, restored_sealed_floor) = if let Some((
            prev_store,
            prev_floor,
            prev_inode,
        )) = retained_prev
        {
            #[cfg(not(unix))]
            let _ = prev_inode;
            // Fast, lock-free rollback path: verify `.prev` STILL identifies the EXACT retained
            // `prev_store` inode BEFORE renaming it onto `live_path` and reinstating `prev_store`!
            #[cfg(unix)]
            {
                let expected_prev_id = prev_inode.ok_or_else(|| {
                    StoreError::Custom(
                        "retained pending_prev_store missing verified inode identity for rollback"
                            .to_string(),
                    )
                })?;
                let (_pinned_prev, actual_prev_id) = pin_and_validate_recovery_state_file(
                    &prev_path,
                    Some(&live_path),
                    "retained pivot rollback backup",
                )?;
                if actual_prev_id != Some(expected_prev_id) {
                    return Err(StoreError::Custom(format!(
                        "refusing rollback reuse of retained state store: backup {} inode {:?} != retained inode {:?}",
                        prev_path.display(),
                        actual_prev_id,
                        expected_prev_id
                    )));
                }
                restored_state_inode = Some(expected_prev_id);
            }
            let _ = remove_file_if_exists(&default_lidx_path(&live_path));
            let _ = remove_file_if_exists(&default_sflt_path(&live_path));
            std::fs::rename(&prev_path, &live_path).map_err(|e| {
                StoreError::Custom(format!(
                    "rollback rename {} -> {}: {e}",
                    prev_path.display(),
                    live_path.display()
                ))
            })?;
            (prev_store, prev_floor)
        } else {
            let (pinned_prev, actual_prev_id) = pin_and_validate_recovery_state_file(
                &prev_path,
                Some(&live_path),
                "pivot rollback backup",
            )?;
            if !matches!(
                validate_ethrexdb_file_head_recovery(&prev_path, Some(&live_path), expected_prev)?,
                EthrexDbHeadCheck::Matches
            ) {
                return Err(StoreError::Custom(format!(
                    "pivot rollback failed: backup {} does not match recorded previous generation {:?}",
                    prev_path.display(),
                    expected_prev
                )));
            }
            let current_store = self.state_store();
            let existing_code_slab = current_store.code_slab();
            let open_prev_path = {
                #[cfg(target_os = "linux")]
                {
                    use std::os::fd::AsRawFd;
                    use std::os::unix::fs::MetadataExt;
                    let proc_p =
                        PathBuf::from(format!("/proc/self/fd/{}", pinned_prev.as_raw_fd()));
                    if let (Some(exp_id), Ok(pm)) = (actual_prev_id, std::fs::metadata(&proc_p))
                        && (pm.dev(), pm.ino()) == exp_id
                    {
                        proc_p
                    } else {
                        prev_path.clone()
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = actual_prev_id;
                    prev_path.clone()
                }
            };
            let restored_db = open_existing_database_with_mode(
                &open_prev_path,
                self.base_cfg,
                self.io_mode,
                self.queue_depth,
                self.workers,
            )?;
            #[cfg(unix)]
            {
                restored_state_inode = actual_prev_id;
            }
            drop(pinned_prev);
            let _ = remove_file_if_exists(&default_lidx_path(&live_path));
            let _ = remove_file_if_exists(&default_sflt_path(&live_path));
            std::fs::rename(&prev_path, &live_path).map_err(|e| {
                StoreError::Custom(format!(
                    "rollback rename {} -> {}: {e}",
                    prev_path.display(),
                    live_path.display()
                ))
            })?;
            (
                Arc::new(EthrexStateStore::with_shared_code_slab(
                    restored_db,
                    existing_code_slab,
                )),
                0,
            )
        };
        // Commit the in-memory swap immediately once `prev_path -> live_path` rename succeeded so
        // an `fsync` error below can never leave disk restored while memory holds the abandoned pivot.
        #[cfg(unix)]
        if let Ok(mut inode_slot) = self.active_state_inode.lock() {
            *inode_slot = restored_state_inode;
        }
        let restored_cap = restored_store.database().cache_stats().capacity_frames;
        let old_store = {
            let _swap_epoch_guard = self.hot_pages_periodic.begin_swap();
            let old_store = self.state_store.swap(restored_store);
            self.page_cache_capacity_frames
                .store(restored_cap, Ordering::Release);
            old_store
        };
        let restored_gen = excl_fence.bump_generation()?;
        sflt_pause.reset_for_new_generation(restored_gen);
        self.commit_seq
            .store(manifest.prev_block_number, Ordering::SeqCst);
        self.in_flight_ckpt_floor.store(0, Ordering::Release);
        self.sealed_rollback_floor
            .store(restored_sealed_floor, Ordering::Release);
        if let Ok(mut target_guard) = self.in_flight_ckpt_target.lock() {
            *target_guard = None;
        }
        if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
            *prev_slot = None;
        }
        drop(old_store);
        fsync_file_and_parent(&live_path, &op_dir)?;
        remove_file_if_exists(&manifest_path)?;
        fsync_dir(&op_dir)?;
        Ok(())
    }

    fn complete_pivot_installation(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        self.ensure_writable("complete_pivot_installation")?;
        let _swap_guard = self
            .swap_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb swap_lock poisoned".to_string()))?;
        let _ckpt_guard = self
            .ckpt_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb ckpt_lock poisoned".to_string()))?;
        let _branch_guard = self
            .v2_branch_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let op_dir = self.verified_op_dir()?.to_path_buf();
        let manifest_path = pivot_manifest_path(&op_dir);
        if !path_try_exists(&manifest_path, "stat pivot manifest for completion")? {
            if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                *prev_slot = None;
            }
            return Ok(());
        }
        let state_store = self.state_store();
        let head = state_store.database().head_block();
        let expected = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: H256(state_root.0),
        };
        let manifest_ok = if head == expected {
            true
        } else {
            let raw = read_pivot_manifest_safe(&manifest_path, "pivot manifest for completion")?;
            let manifest: PivotInstallManifest = serde_json::from_slice(&raw).map_err(|e| {
                StoreError::Custom(format!("parse pivot manifest for completion: {e}"))
            })?;
            manifest.target_block_number == block_number
                && manifest.target_block_hash == block_hash.0
                && manifest.target_state_root == state_root.0
                && is_pivot_manifest_committed(&*self.history, &manifest)?
                && live_state_matches_committed_manifest(&state_store, &*self.history, &manifest)?
        };
        if !manifest_ok {
            return Err(StoreError::Custom(format!(
                "complete_pivot_installation head mismatch: expected {expected:?}, got {head:?}"
            )));
        }
        // Verify live `ethrexdb.dat` is still attached at `active_state_inode` BEFORE and AFTER
        // `history.sync_wal()` so detaching the live state file during WAL sync can never destroy
        // the only recoverable generation.
        #[cfg(unix)]
        let active_live_inode = self.active_state_inode.lock().ok().and_then(|g| *g);
        #[cfg(not(unix))]
        let active_live_inode: Option<(u64, u64)> = None;
        verify_live_state_file_attached(&op_dir, active_live_inode)?;
        // Fsync the sidecar WAL containing the canonical FCU and `flushed_upto` marker BEFORE
        // unlinking either recovery file so power loss during this window can never lose the
        // canonical sidecar commit while removing the manifest and `.prev` backup.
        self.history.sync_wal()?;
        verify_live_state_file_attached(&op_dir, active_live_inode)?;
        // Read any retained `pending_prev_store` inode WITHOUT clearing yet so retries keep the
        // verified inode if `safe_remove_prev_state_backup` fails transiently!
        let pending_prev_inode = self
            .pending_prev_store
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(|p| p.state_inode));
        safe_remove_prev_state_backup(&prev_state_path(&op_dir), pending_prev_inode)?;
        if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
            *prev_slot = None;
        }
        remove_file_if_exists(&manifest_path)?;
        fsync_dir(&op_dir)?;
        Ok(())
    }

    fn visit_inline_merkle_v2_accounts(
        &self,
        visitor: &mut dyn FnMut(
            ethrex_common::H256,
            ethrex_common::types::AccountState,
        ) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        // Hold `Arc<EthrexStateStore>` directly without holding `pub_fence` across the user
        // callback (preventing reentrant deadlocks) and NEVER checkpoint speculative overlays.
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return Ok(false);
        }
        let is_v6 = store.database().is_format_v6();
        let mut visitor_err: Option<StoreError> = None;
        let res = store.database().visit_durable_entries_streaming(|k, v| {
            if k.tag == KeyTag::FlatAccount
                && let Some(acct_h256) = k.path.prefix_h256()
            {
                let (row, _) = FlatAccountRow::decode_for_format(v, is_v6)
                    .map_err(ethrexdb::DbError::Codec)?;
                if let Err(e) = visitor(
                    ethrex_common::H256::from(acct_h256.0),
                    convert_account_state(row.account),
                ) {
                    let msg = e.to_string();
                    visitor_err = Some(e);
                    return Err(ethrexdb::DbError::Io(IoError::Injected(msg)));
                }
            }
            Ok(())
        });
        if let Some(err) = visitor_err {
            return Err(err);
        }
        res.map_err(map_db_err)?;
        Ok(true)
    }

    fn commit_flat_v2_block(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_generation: Option<u64>,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<V2CommitOutput, StoreError> {
        self.ensure_writable("commit_flat_v2_block")?;
        let fence = self.pub_fence.acquire_shared_short_read()?;
        if let Some(exp) = expected_generation
            && fence.generation != exp
        {
            return Err(StoreError::Custom(format!(
                "ethrexdb generation changed before commit (expected {}, current {})",
                exp, fence.generation
            )));
        }
        let store = self.state_store();
        let durable_num = store.database().durable_head().block.number;
        let max_lag = self.base_cfg.checkpoint_lag.unwrap_or(1) as u64;
        if block_number.saturating_sub(durable_num) > max_lag {
            return Err(StoreError::Custom(format!(
                "ethrexdb unsealed rollback window full (block={block_number}, durable={durable_num}, lag={max_lag}); waiting for FCU checkpoint"
            )));
        }
        let parent = self.ensure_parent_head(
            &store,
            parent_block_number,
            parent_block_hash,
            parent_state_root,
        )?;
        fence.verify_current()?;

        let (accounts, storage, wiped_storages) = collapse_account_updates_to_flat(updates);

        let receipt = store
            .database()
            .commit_flat_v2(FlatBlockUpdate {
                parent,
                block_number,
                block_hash: H256(block_hash.0),
                accounts,
                storage,
                wiped_storages,
            })
            .map_err(map_db_err)?;

        let commit_gen = fence.generation;
        let state_root = ethrex_common::H256::from(receipt.state_root.0);
        let updated_storage_roots = receipt
            .updated_storage_roots
            .into_iter()
            .map(|(a, r)| {
                (
                    ethrex_common::H256::from(a.0.0),
                    ethrex_common::H256::from(r.0),
                )
            })
            .collect();
        drop(fence);
        self.auto_sflt.on_live_commit(&store, commit_gen);
        Ok((
            state_root,
            updated_storage_roots,
            receipt.dirty_state_buckets,
        ))
    }

    fn preview_flat_v2_state_root(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<Option<ethrex_common::H256>, StoreError> {
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return Ok(None);
        }
        let expected_parent = BlockId {
            number: parent_block_number,
            hash: H256(parent_block_hash.0),
            state_root: H256(parent_state_root.0),
        };
        let limits = BranchLimits {
            max_depth: 1,
            max_overlay_bytes: self.base_cfg.overlay_budget_bytes.max(512 * 1024 * 1024),
        };
        let branch = match db.begin_branch(At::BlockHash(expected_parent.hash), limits) {
            Ok(b) if b.block() == expected_parent => b,
            Ok(_) | Err(ethrexdb::DbError::StateUnavailable) => {
                // Freshly initialized empty block-0 DBs before genesis hash binding use
                // `H256::ZERO` as their initial block hash.
                let head = db.head_block();
                if parent_block_number == 0
                    && head.number == 0
                    && head.hash == H256::ZERO
                    && head.state_root == expected_parent.state_root
                {
                    match db.begin_branch(At::Head, limits) {
                        Ok(b) if b.block() == head => b,
                        Ok(_) | Err(ethrexdb::DbError::StateUnavailable) => return Ok(None),
                        Err(e) => return Err(map_db_err(e)),
                    }
                } else {
                    return Ok(None);
                }
            }
            Err(e) => return Err(map_db_err(e)),
        };

        let parent = branch.block();
        if updates.is_empty() {
            return Ok(Some(ethrex_common::H256::from(parent.state_root.0)));
        }
        let Some(next_number) = parent.number.checked_add(1) else {
            return Err(StoreError::Custom(
                "ethrexdb preview block number overflow".to_string(),
            ));
        };
        let (accounts, storage, wiped_storages) = collapse_account_updates_to_flat(updates);
        let child = branch
            .apply(&FlatBlockUpdate {
                parent,
                block_number: next_number,
                block_hash: H256::ZERO,
                accounts,
                storage,
                wiped_storages,
            })
            .map_err(|e| StoreError::Custom(format!("ethrexdb preview branch error: {e}")))?;
        Ok(Some(ethrex_common::H256::from(child.state_root().0)))
    }

    fn begin_inline_merkle_v2_session(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_generation: Option<u64>,
    ) -> Result<Box<dyn InlineMerkleV2Session + '_>, StoreError> {
        self.ensure_writable("begin_inline_merkle_v2_session")?;
        let fence_guard = self.pub_fence.acquire_shared()?;
        if let Some(exp) = expected_generation
            && fence_guard.generation != exp
        {
            return Err(StoreError::Custom(format!(
                "ethrexdb generation changed before session start (expected {}, current {})",
                exp, fence_guard.generation
            )));
        }
        let store = self.state_store();
        let durable_num = store.database().durable_head().block.number;
        let max_lag = self.base_cfg.checkpoint_lag.unwrap_or(1) as u64;
        if block_number.saturating_sub(durable_num) > max_lag {
            return Err(StoreError::Custom(format!(
                "ethrexdb unsealed rollback window full (block={block_number}, durable={durable_num}, lag={max_lag}); waiting for FCU checkpoint"
            )));
        }
        let parent = self.ensure_parent_head(
            &store,
            parent_block_number,
            parent_block_hash,
            parent_state_root,
        )?;
        let session = store
            .database_arc()
            .begin_v2_block_session_owned(parent, block_number, H256(block_hash.0))
            .map_err(map_db_err)?;
        Ok(Box::new(EthrexDbV2Session {
            fence_guard,
            state_store: store,
            session,
            parent,
            block_number,
            block_hash: H256(block_hash.0),
            per_acct: FxHashMap::with_capacity_and_hasher(512, Default::default()),
            addr_hash_cache: ethrex_common::seeded_hash::SeededHashMap::with_capacity_and_hasher(
                512,
                Default::default(),
            ),
            slot_hash_cache: ethrex_common::seeded_hash::SeededHashMap::with_capacity_and_hasher(
                1024,
                Default::default(),
            ),
            order: Vec::with_capacity(512),
            wave_dirty: Vec::with_capacity(64),
            batch_accts: Vec::with_capacity(64),
            batch_wave_slots: Vec::with_capacity(128),
            batch_acct_deltas: Vec::with_capacity(64),
            batch_spec_jobs: Vec::with_capacity(16),
            prepared_update: None,
            io_mode: self.io_mode,
            ira_cold_recommended: Arc::clone(&self.ira_cold_recommended),
            ira_prev_cache_misses: Arc::clone(&self.ira_prev_cache_misses),
            ira_buffered_slow_point_reads: Arc::clone(&self.ira_buffered_slow_point_reads),
            ira_buffered_prep_us: Arc::clone(&self.ira_buffered_prep_us),
            auto_sflt: Arc::clone(&self.auto_sflt),
        }))
    }

    fn ira_pin_counts(&self) -> (usize, usize) {
        self.ira_pins.counts()
    }

    fn ira_activity_counts(&self) -> (u64, u64) {
        self.ira_pins.activity_counts()
    }

    fn ira_detailed_activity_counts(&self) -> (u64, u64, u64, u64) {
        self.ira_pins.detailed_activity_counts()
    }

    fn set_ira_arena_override(&self, enabled: Option<bool>, recommended: Option<bool>) {
        let enc = |v: Option<bool>| match v {
            None => 0u8,
            Some(false) => 1u8,
            Some(true) => 2u8,
        };
        self.ira_enabled_override
            .store(enc(enabled), Ordering::Relaxed);
        self.ira_recommended_override
            .store(enc(recommended), Ordering::Relaxed);
    }

    fn prewarm_merkle_working_set(
        &self,
        accounts: &[[u8; 32]],
        slots: &[([u8; 32], [u8; 32])],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> (u64, bool) {
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return (0, true);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return (0, false);
        }
        let accts: Vec<AccountHash> = accounts.iter().map(|a| AccountHash(H256(*a))).collect();
        let slts: Vec<(AccountHash, SlotHash)> = slots
            .iter()
            .map(|(a, s)| (AccountHash(H256(*a)), SlotHash(H256(*s))))
            .collect();
        let stats = store.prewarm_merkle_working_set(&accts, &slts, cancel);
        let warmed = stats
            .io_pages
            .saturating_add(stats.auth_buckets_warmed as u64)
            .max((stats.accounts_warmed + stats.slots_warmed) as u64);
        (warmed, !stats.cancelled)
    }

    fn verify_inline_merkle_v2(&self) -> Result<Option<ethrex_common::H256>, StoreError> {
        // Purely read-only verification of the durable base: never checkpoint speculative overlays.
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return Ok(None);
        }
        let root = store
            .database()
            .verify_inline_merkle_v2()
            .map_err(map_db_err)?;
        Ok(Some(ethrex_common::H256::from(root.0)))
    }

    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        // Hold the shared publication fence across capturing BOTH the state snapshot AND the
        // history snapshot so an exclusive pivot swap cannot split them across generations!
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        let history_view = self.history.begin_snapshot_read()?;
        let is_inline_merkle_v2 = store.database().is_format_v2();
        let state_snap = store.database().begin_read(At::Head).map_err(map_db_err)?;
        drop(_fence);
        Ok(Arc::new(EthrexDbHybridReadView {
            history_view,
            state_snap,
            code_slab: store.code_slab(),
            is_inline_merkle_v2,
            ira_enabled: false,
            ira_recommended: false,
            track_buffered_cold_reads: false,
            ira_buffered_slow_point_reads: Arc::clone(&self.ira_buffered_slow_point_reads),
            ira_buffered_prep_us: Arc::clone(&self.ira_buffered_prep_us),
            ira_pins: Arc::clone(&self.ira_pins),
            arena_active: std::sync::atomic::AtomicBool::new(false),
            view_cancelled: std::sync::atomic::AtomicBool::new(false),
            view_lifecycle: Mutex::new(false),
            ira_arena: std::sync::OnceLock::new(),
            _datadir_lock: self._datadir_lock.clone(),
        }))
    }

    fn begin_snapshot_read_at_state_root(
        &self,
        state_root: ethrex_common::H256,
    ) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let _fence = self.pub_fence.acquire_shared_short_read()?;
        let store = self.state_store();
        let history_view = self.history.begin_snapshot_read()?;
        let state_snap = store
            .database()
            .begin_read(At::StateRoot(H256(state_root.0)))
            .map_err(map_db_err)?;
        drop(_fence);
        let code_slab = store.code_slab();
        let is_inline_merkle_v2 = store.database().is_format_v2();
        let ira_enabled = is_inline_merkle_v2
            && match self.ira_enabled_override.load(Ordering::Relaxed) {
                1 => false,
                2 => true,
                _ => ira_arena_enabled(),
            };
        let ira_recommended = ira_enabled
            && match self.ira_recommended_override.load(Ordering::Relaxed) {
                1 => false,
                2 => true,
                _ => self.ira_cold_recommended.load(Ordering::Relaxed),
            };
        let track_buffered_cold_reads = ira_enabled
            && !matches!(self.io_mode, EthrexDbIoMode::UringDirect)
            && ira_cold_admission_eligible_for(
                self.io_mode,
                ethrex_common::utils::effective_fast_cpus(),
            );
        Ok(Arc::new(EthrexDbHybridReadView {
            history_view,
            state_snap,
            code_slab,
            is_inline_merkle_v2,
            ira_enabled,
            ira_recommended,
            track_buffered_cold_reads,
            ira_buffered_slow_point_reads: Arc::clone(&self.ira_buffered_slow_point_reads),
            ira_buffered_prep_us: Arc::clone(&self.ira_buffered_prep_us),
            ira_pins: Arc::clone(&self.ira_pins),
            arena_active: std::sync::atomic::AtomicBool::new(false),
            view_cancelled: std::sync::atomic::AtomicBool::new(false),
            view_lifecycle: Mutex::new(false),
            ira_arena: std::sync::OnceLock::new(),
            _datadir_lock: self._datadir_lock.clone(),
        }))
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        self.ensure_writable("begin_write")?;
        let store = self.state_store();
        let history_tx = self.history.begin_write()?;
        Ok(Box::new(EthrexDbHybridWriteBatch {
            history_tx,
            history_tx_dirty: false,
            failed: None,
            code_slab: store.code_slab(),
            code_slab_op_path: self.code_slab_op_path.clone(),
            code_slab_ro_file: self.code_slab_ro_file.clone(),
            code_slab_write_lock: Arc::clone(&self.code_slab_write_lock),
            confirmed_flushed_code_slab: Arc::clone(&self.confirmed_flushed_code_slab),
            state_store: store,
            staged_codes: Vec::new(),
            staged_code_metadata: Vec::new(),
            commit_seq: Arc::clone(&self.commit_seq),
            has_state_writes: false,
            new_state_root: None,
            state_updates: Vec::new(),
            storage_updates: HashMap::new(),
            storage_order: Vec::new(),
            wiped_storages: Vec::new(),
        }))
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError> {
        if is_ethrexdb_state_table(table_name) {
            let store = self.state_store();
            let state_snap = store.database().begin_read(At::Head).map_err(map_db_err)?;
            return Ok(Box::new(EthrexDbLockedView {
                state_snap,
                _datadir_lock: self._datadir_lock.clone(),
            }));
        }
        let inner = self.history.begin_locked(table_name)?;
        if let Some(lock) = &self._datadir_lock {
            Ok(Box::new(EthrexDbHistoryLockedView {
                inner,
                _datadir_lock: Some(Arc::clone(lock)),
            }))
        } else {
            Ok(inner)
        }
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        self.ensure_writable("create_checkpoint")?;
        // Pause and join any background `.sflt` build BEFORE taking `ckpt_lock` / `pub_fence` so
        // its sidecar save cannot deadlock against `pub_fence(exclusive)`.
        let _sflt_pause = self.auto_sflt.pause_and_join();
        // Strict lock order: ckpt_lock -> v2_branch_lock -> pub_fence(exclusive).
        // Holding `v2_branch_lock` + `pub_fence(exclusive)` across the durable flush, RocksDB
        // checkpoint, and `ethrexdb.dat` copy guarantees that canonical RocksDB metadata and
        // EthrexDB's durable head are captured at the exact same atomic block boundary (no FCU
        // can interleave between sealing and RocksDB checkpointing).
        let _ckpt_guard = self
            .ckpt_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb ckpt_lock poisoned".to_string()))?;
        let _branch_guard = self
            .v2_branch_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let _fence = self.pub_fence.acquire_exclusive()?;
        let store = self.state_store();
        let op_dir = self.verified_op_dir()?.to_path_buf();
        #[cfg(unix)]
        let active_live_inode = self.active_state_inode.lock().ok().and_then(|g| *g);
        #[cfg(not(unix))]
        let active_live_inode: Option<(u64, u64)> = None;
        let pending_prev_inode = self
            .pending_prev_store
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|p| p.state_inode));
        if !try_reconcile_committed_pivot_manifest(
            &op_dir,
            &*self.history,
            Some(&store),
            active_live_inode,
            pending_prev_inode,
        )? {
            return Err(StoreError::Custom(
                "cannot create checkpoint while a snap-sync pivot installation is in progress"
                    .to_string(),
            ));
        }
        if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
            *prev_slot = None;
        }
        let selected = if store.database().is_format_v2() {
            self.select_canonical_checkpoint_target_under_branch_lock(&store, None)?
        } else {
            None
        };
        self.flush_code_slab_and_sync_history(&store, true, true)?;
        if let Some((tnum, thash)) = selected {
            let target = H256(thash.0);
            if store.database().durable_head().block.hash != target
                && let Err(err) = store.database().checkpoint_through(target)
            {
                // EthrexDB's `checkpoint_through` advances its internal ring seal (`seal_through`)
                // before page write/fsync I/O. Latch `sealed_rollback_floor` monotonically on
                // failure so `inline_merkle_v2_rollback_floor()` and
                // `inline_merkle_v2_can_extend_block()` never report blocks below the sealed
                // boundary as rollbackable.
                self.sealed_rollback_floor.fetch_max(tnum, Ordering::AcqRel);
                return Err(map_db_err(err));
            }
        }
        if H::requires_fresh_checkpoint_dir() {
            // Stage the ENTIRE pure-Rust hybrid checkpoint inside a private `0o700` dirfd-pinned
            // sibling staging directory (`ValidatedCheckpointTarget` + `PrivateStagingDir`),
            // validate the destination and pin its ancestor descriptor BEFORE creating any
            // directory on disk, capture history BEFORE copying CodeSlab, verify the copied
            // `ethrexdb.dat` durable head AND cryptographic 1-to-1 CodeSlab completeness directly
            // against the live attached `CodeSlab`, rebind checkpoint metadata inside staging,
            // and atomically publish `staging/ckpt -> path` via `renameat` + `fsync`!
            let mut owned_forbidden: Vec<PathBuf> = vec![self.dir.clone()];
            if let Some(ref slab_p) = self.code_slab_path {
                let cidx_p = ethrexdb::CodeSlab::index_path_for(slab_p);
                let mut cidx_tmp_os = cidx_p.as_os_str().to_os_string();
                cidx_tmp_os.push(".tmp");
                owned_forbidden.push(slab_p.clone());
                owned_forbidden.push(cidx_p);
                owned_forbidden.push(PathBuf::from(cidx_tmp_os));
            }
            let forbidden: Vec<&Path> = owned_forbidden.iter().map(PathBuf::as_path).collect();
            #[cfg(unix)]
            let forbidden_dir_ids: Vec<(u64, u64)> = {
                let mut ids = Vec::new();
                if let Some(id) = self.locked_dir_identity {
                    ids.push(id);
                }
                if let Some(live_dir_fd) = self.history.pinned_datadir_fd()
                    && let Ok(st) = rustix::fs::statat(
                        live_dir_fd,
                        crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR,
                        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                    )
                    && rustix::fs::FileType::from_raw_mode(st.st_mode)
                        == rustix::fs::FileType::Directory
                {
                    ids.push(crate::store::unix_file_id_from_stat(&st));
                }
                ids
            };
            let ckpt_target = crate::store::ValidatedCheckpointTarget::prepare(
                path,
                &forbidden,
                #[cfg(unix)]
                &forbidden_dir_ids,
            )?;
            let mut staging_outer = ckpt_target.create_staging_dir(".ethrex-checkpoint.staging")?;
            let staging_ckpt = staging_outer.path().join("ckpt");

            let copy_fd_into_file_synced = |src_fd: &std::fs::File,
                                            label: &str,
                                            mut writer: std::fs::File,
                                            dst_label: &Path|
             -> Result<std::fs::File, StoreError> {
                use std::io::Write;
                let total_len = src_fd
                    .metadata()
                    .map_err(|e| StoreError::Custom(format!("fstat {label}: {e}")))?
                    .len();
                let mut buf = vec![0u8; 256 * 1024];
                let mut off = 0u64;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileExt;
                    while off < total_len {
                        let want = (total_len - off).min(buf.len() as u64) as usize;
                        let n = src_fd.read_at(&mut buf[..want], off).map_err(|e| {
                            StoreError::Custom(format!(
                                "read_at {label} offset {off} for checkpoint copy: {e}"
                            ))
                        })?;
                        if n == 0 {
                            return Err(StoreError::Custom(format!(
                                "unexpected EOF reading {label} at {off}/{total_len}"
                            )));
                        }
                        writer.write_all(&buf[..n]).map_err(|e| {
                            StoreError::Custom(format!("write {}: {e}", dst_label.display()))
                        })?;
                        off += n as u64;
                    }
                }
                #[cfg(not(unix))]
                {
                    use std::io::{Read, Seek, SeekFrom};
                    let mut reader = src_fd.try_clone().map_err(|e| {
                        StoreError::Custom(format!("clone {label} descriptor: {e}"))
                    })?;
                    reader
                        .seek(SeekFrom::Start(0))
                        .map_err(|e| StoreError::Custom(format!("seek {label} to 0: {e}")))?;
                    while off < total_len {
                        let want = (total_len - off).min(buf.len() as u64) as usize;
                        let n = reader.read(&mut buf[..want]).map_err(|e| {
                            StoreError::Custom(format!("read {label} at {off}: {e}"))
                        })?;
                        if n == 0 {
                            return Err(StoreError::Custom(format!(
                                "unexpected EOF reading {label} at {off}/{total_len}"
                            )));
                        }
                        writer.write_all(&buf[..n]).map_err(|e| {
                            StoreError::Custom(format!("write {}: {e}", dst_label.display()))
                        })?;
                        off += n as u64;
                    }
                }
                writer.sync_all().map_err(|e| {
                    StoreError::Custom(format!("fsync {}: {e}", dst_label.display()))
                })?;
                Ok(writer)
            };

            #[cfg(unix)]
            let mut staged_history_hold: Option<
                crate::backend::chain_history::StagedHistoryCheckpoint,
            > = None;
            #[cfg(unix)]
            let mut verified_published_files: Vec<crate::store::VerifiedPublishedFile> = Vec::new();
            let stage_res: Result<(), StoreError> = (|| {
                // 1. Capture chain history FIRST directly inside `staging_outer` so empty verified
                //    `ckpt` and `ckpt/chain_history` directories are created & registered for
                //    rollback cleanup BEFORE population and locked exclusively until publication!
                #[cfg(unix)]
                let mut staged_history = {
                    let mut session = crate::backend::chain_history::CheckpointStagingSession {
                        outer: &mut staging_outer,
                    };
                    self.history
                        .create_staged_checkpoint(&mut session, "ckpt")?
                };
                #[cfg(not(unix))]
                self.history.create_checkpoint(&staging_ckpt)?;

                let create_new_in_ckpt =
                    |filename: &str, dst_path: &Path| -> Result<std::fs::File, StoreError> {
                        #[cfg(unix)]
                        {
                            use rustix::fs::{Mode, OFlags, openat};
                            let fd = openat(
                                &staged_history.ckpt_fd,
                                filename,
                                OFlags::CREATE
                                    | OFlags::EXCL
                                    | OFlags::RDWR
                                    | OFlags::NOFOLLOW
                                    | OFlags::CLOEXEC,
                                Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
                            )
                            .map_err(|e| {
                                StoreError::Custom(format!(
                                    "openat create_new {} for checkpoint copy: {e}",
                                    dst_path.display()
                                ))
                            })?;
                            Ok(fd.into())
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = filename;
                            std::fs::OpenOptions::new()
                                .create_new(true)
                                .read(true)
                                .write(true)
                                .open(dst_path)
                                .map_err(|e| {
                                    StoreError::Custom(format!(
                                        "create_new {} for checkpoint copy: {e}",
                                        dst_path.display()
                                    ))
                                })
                        }
                    };

                // 2. Open pinned `op_dir/ethrexdb.dat` with `O_NOFOLLOW | O_NONBLOCK`, verify
                //    regular file + `nlink == 1`, copy exclusively from that descriptor into
                //    `ckpt_fd`-created `O_RDWR` file, fsync, validate directly from that
                //    descriptor, and RETAIN the descriptor across atomic checkpoint publication!
                let src_state = op_dir.join(ETHREXDB_STATE_FILENAME);
                let dst_state = staging_ckpt.join(ETHREXDB_STATE_FILENAME);
                let prev_companion = prev_state_path(&op_dir);
                let (state_fd, state_id_opt) = pin_and_validate_recovery_state_file(
                    &src_state,
                    Some(&prev_companion),
                    "live state file for checkpoint copy",
                )?;
                #[cfg(unix)]
                if let Some(expected_active_id) = self
                    .active_state_inode
                    .lock()
                    .map_err(|_| {
                        StoreError::Custom("ethrexdb active_state_inode lock poisoned".to_string())
                    })?
                    .as_ref()
                    .copied()
                    && state_id_opt != Some(expected_active_id)
                {
                    return Err(StoreError::Custom(format!(
                        "refusing checkpoint copy: live state {} inode {:?} != active state_store inode {:?}",
                        src_state.display(),
                        state_id_opt,
                        expected_active_id
                    )));
                }
                #[cfg(not(unix))]
                let _ = state_id_opt;
                let dst_state_file = create_new_in_ckpt(ETHREXDB_STATE_FILENAME, &dst_state)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let m = dst_state_file.metadata().map_err(|e| {
                        StoreError::Custom(format!(
                            "fstat created checkpoint state {}: {e}",
                            dst_state.display()
                        ))
                    })?;
                    staging_outer.register_owned_file_id((m.dev(), m.ino()));
                }
                let dst_state_file = copy_fd_into_file_synced(
                    &state_fd,
                    &src_state.display().to_string(),
                    dst_state_file,
                    &dst_state,
                )?;
                let expected_durable = store.database().durable_head().block;
                #[cfg(unix)]
                let (state_validate_res, dst_state_id, dst_state_len) = {
                    use std::os::unix::fs::MetadataExt;
                    let dst_meta = dst_state_file.metadata().map_err(|e| {
                        StoreError::Custom(format!(
                            "fstat copied checkpoint state {}: {e}",
                            dst_state.display()
                        ))
                    })?;
                    let expected_state_id = (dst_meta.dev(), dst_meta.ino());
                    let expected_state_len = dst_meta.len();
                    #[cfg(target_os = "linux")]
                    let proc_state_path = {
                        use std::os::fd::AsRawFd;
                        let p =
                            PathBuf::from(format!("/proc/self/fd/{}", dst_state_file.as_raw_fd()));
                        match std::fs::metadata(&p) {
                            Ok(pm) if (pm.dev(), pm.ino()) == expected_state_id => Some(p),
                            _ => None,
                        }
                    };
                    #[cfg(not(target_os = "linux"))]
                    let proc_state_path: Option<PathBuf> = None;

                    let res = if let Some(ref p) = proc_state_path {
                        validate_ethrexdb_file_head(p, expected_durable)?
                    } else {
                        let pre = std::fs::symlink_metadata(&dst_state).map_err(|e| {
                            StoreError::Custom(format!(
                                "stat staged checkpoint state {} before validation: {e}",
                                dst_state.display()
                            ))
                        })?;
                        if !pre.file_type().is_file() || (pre.dev(), pre.ino()) != expected_state_id
                        {
                            return Err(StoreError::Custom(format!(
                                "staged checkpoint state {} changed identity before validation",
                                dst_state.display()
                            )));
                        }
                        let res = validate_ethrexdb_file_head(&dst_state, expected_durable)?;
                        let post = std::fs::symlink_metadata(&dst_state).map_err(|e| {
                            StoreError::Custom(format!(
                                "stat staged checkpoint state {} after validation: {e}",
                                dst_state.display()
                            ))
                        })?;
                        if !post.file_type().is_file()
                            || (post.dev(), post.ino()) != expected_state_id
                        {
                            return Err(StoreError::Custom(format!(
                                "staged checkpoint state {} changed identity during validation",
                                dst_state.display()
                            )));
                        }
                        res
                    };
                    (res, expected_state_id, expected_state_len)
                };
                #[cfg(not(unix))]
                let state_validate_res = validate_ethrexdb_file_head(&dst_state, expected_durable)?;
                match state_validate_res {
                    EthrexDbHeadCheck::Matches => {}
                    EthrexDbHeadCheck::Mismatch => {
                        return Err(StoreError::Custom(format!(
                            "checkpoint state copy {} head does not match active durable head {:?}",
                            dst_state.display(),
                            expected_durable
                        )));
                    }
                    EthrexDbHeadCheck::Corrupt(err) => {
                        return Err(StoreError::Custom(format!(
                            "checkpoint state copy {} failed validation: {err}",
                            dst_state.display()
                        )));
                    }
                }
                #[cfg(unix)]
                verified_published_files.push(crate::store::VerifiedPublishedFile {
                    name: ETHREXDB_STATE_FILENAME.to_string(),
                    _file: Some(dst_state_file),
                    id: dst_state_id,
                    len: dst_state_len,
                    require_exclusive_nlink: true,
                });

                // 3. Flush active `CodeSlab` (after history capture), verify the attached live slab
                //    identity & exact extent against `code_slab_ro_file`, copy directly from
                //    `code_slab_ro_file` into `ckpt_fd`-created `O_RDWR` `ethrexdb.code`,
                //    cryptographically verify 1-to-1 bytecode completeness DIRECTLY on that open
                //    descriptor (retaining it across atomic publication!), and rebind checkpoint
                //    metadata strictly through the exclusively locked pinned checkpoint descriptors!
                if self.code_slab_enabled {
                    let _slab_ckpt_guard = self.code_slab_write_lock.write().map_err(|_| {
                        StoreError::Custom(
                            "code_slab_write_lock poisoned during checkpoint".to_string(),
                        )
                    })?;
                    let live_slab = store.code_slab().ok_or_else(|| {
                        StoreError::Custom(
                            "CodeSlab enabled without attached live CodeSlab during checkpoint"
                                .to_string(),
                        )
                    })?;
                    self.verify_live_code_slab_identity_and_extent(live_slab.stats().data_bytes)?;
                    if let Some(ref op_path) = self.code_slab_op_path {
                        verify_code_slab_aux_paths_safe(op_path)?;
                    }
                    store.flush_code_slab().map_err(map_db_err)?;
                    let live_stats = live_slab.stats();
                    self.verify_live_code_slab_identity_and_extent(live_stats.data_bytes)?;
                    let src_code = self.code_slab_op_path.as_ref().ok_or_else(|| {
                        StoreError::Custom(
                            "CodeSlab enabled without operational path during checkpoint"
                                .to_string(),
                        )
                    })?;
                    let pinned_fd = self.code_slab_ro_file.as_ref().ok_or_else(|| {
                        StoreError::Custom(
                            "CodeSlab enabled without pinned source descriptor during checkpoint"
                                .to_string(),
                        )
                    })?;
                    let dst_code = staging_ckpt.join(ETHREXDB_CODE_FILENAME);
                    let dst_code_file = create_new_in_ckpt(ETHREXDB_CODE_FILENAME, &dst_code)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        let m = dst_code_file.metadata().map_err(|e| {
                            StoreError::Custom(format!(
                                "fstat created checkpoint CodeSlab {}: {e}",
                                dst_code.display()
                            ))
                        })?;
                        staging_outer.register_owned_file_id((m.dev(), m.ino()));
                    }
                    let mut dst_code_file = copy_fd_into_file_synced(
                        pinned_fd,
                        &src_code.display().to_string(),
                        dst_code_file,
                        &dst_code,
                    )?;
                    let (verified_bytes, verified_codes, verified_digest) =
                        verify_checkpoint_code_slab_matches_live_file(
                            &mut dst_code_file,
                            &dst_code,
                            &live_slab,
                        )?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        let cmeta = dst_code_file.metadata().map_err(|e| {
                            StoreError::Custom(format!(
                                "fstat verified checkpoint CodeSlab {}: {e}",
                                dst_code.display()
                            ))
                        })?;
                        verified_published_files.push(crate::store::VerifiedPublishedFile {
                            name: ETHREXDB_CODE_FILENAME.to_string(),
                            _file: Some(dst_code_file),
                            id: (cmeta.dev(), cmeta.ino()),
                            len: verified_bytes,
                            require_exclusive_nlink: true,
                        });
                    }
                    drop(_slab_ckpt_guard);
                    #[cfg(unix)]
                    {
                        H::rebind_checkpoint_metadata_pinned(
                            &mut staged_history,
                            &staging_ckpt,
                            MISC_VALUES,
                            CODE_SLAB_PATH_META_KEY,
                            CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL.as_bytes(),
                            &mut |id| staging_outer.register_owned_file_id(id),
                        )?;
                        for ef in &staged_history.nested_files {
                            staging_outer.register_owned_file_id(ef.id);
                        }
                        H::rebind_checkpoint_metadata_pinned(
                            &mut staged_history,
                            &staging_ckpt,
                            MISC_VALUES,
                            CODE_SLAB_FLOOR_META_KEY,
                            &encode_code_slab_floor(
                                verified_bytes,
                                verified_codes,
                                verified_digest,
                            ),
                            &mut |id| staging_outer.register_owned_file_id(id),
                        )?;
                        for ef in &staged_history.nested_files {
                            staging_outer.register_owned_file_id(ef.id);
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        H::rebind_checkpoint_metadata(
                            &staging_ckpt,
                            MISC_VALUES,
                            CODE_SLAB_PATH_META_KEY,
                            CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL.as_bytes(),
                        )?;
                        H::rebind_checkpoint_metadata(
                            &staging_ckpt,
                            MISC_VALUES,
                            CODE_SLAB_FLOOR_META_KEY,
                            &encode_code_slab_floor(
                                verified_bytes,
                                verified_codes,
                                verified_digest,
                            ),
                        )?;
                    }
                }

                #[cfg(unix)]
                {
                    rustix::fs::fsync(&staged_history.ckpt_fd).map_err(|e| {
                        StoreError::Custom(format!(
                            "fsync staged checkpoint dir {}: {e}",
                            staging_ckpt.display()
                        ))
                    })?;
                    staged_history_hold = Some(staged_history);
                }
                #[cfg(not(unix))]
                fsync_file_and_parent(&dst_state, &staging_ckpt)?;
                Ok(())
            })();

            if let Err(err) = stage_res {
                #[cfg(unix)]
                {
                    drop(verified_published_files);
                    drop(staged_history_hold);
                }
                let _ = staging_outer.cleanup();
                return Err(err);
            }

            // 4. Atomically publish `staging_ckpt -> path` via descriptor-pinned `renameat`,
            //    verifying `ckpt`, nested `ckpt/chain_history`, AND all validated checkpoint files
            //    (`ethrexdb.dat`, `ethrexdb.code`) immediately before AND after `renameat` while
            //    keeping `staged_history_hold`'s exclusive `flock` and all file descriptors alive!
            #[cfg(unix)]
            let staged_history = staged_history_hold.ok_or_else(|| {
                StoreError::Custom("missing verified staged history checkpoint handle".to_string())
            })?;
            #[cfg(unix)]
            let expected_nested_subdir = staged_history
                .nested_subdir
                .as_ref()
                .map(|(name, _, id)| (*name, *id));
            let pub_res = ckpt_target.publish_inner_and_cleanup(
                staging_outer,
                "ckpt",
                #[cfg(unix)]
                staged_history.ckpt_id,
                #[cfg(unix)]
                expected_nested_subdir,
                #[cfg(unix)]
                &verified_published_files,
                #[cfg(unix)]
                &staged_history.nested_files,
            );
            #[cfg(unix)]
            {
                drop(verified_published_files);
                drop(staged_history);
            }
            pub_res?;
            return Ok(());
        }

        self.history.create_checkpoint(path)?;

        // Copy EthrexDB state file and optional CodeSlab under the exclusive publication fence so
        // the checkpoint directory contains a generation-consistent snapshot of every store.
        let src_state = op_dir.join(ETHREXDB_STATE_FILENAME);
        let dst_state = path.join(ETHREXDB_STATE_FILENAME);
        std::fs::copy(&src_state, &dst_state).map_err(|e| {
            StoreError::Custom(format!(
                "copy {} -> {}: {e}",
                src_state.display(),
                dst_state.display()
            ))
        })?;
        fsync_file_and_parent(&dst_state, path)?;

        if self.code_slab_enabled {
            let _slab_ckpt_guard = self.code_slab_write_lock.write().map_err(|_| {
                StoreError::Custom("code_slab_write_lock poisoned during checkpoint".to_string())
            })?;
            let live_slab = store.code_slab().ok_or_else(|| {
                StoreError::Custom(
                    "CodeSlab enabled without attached live CodeSlab during checkpoint".to_string(),
                )
            })?;
            self.verify_live_code_slab_identity_and_extent(live_slab.stats().data_bytes)?;
            if let Some(ref op_path) = self.code_slab_op_path {
                verify_code_slab_aux_paths_safe(op_path)?;
            }
            store.flush_code_slab().map_err(map_db_err)?;
            let live_stats = live_slab.stats();
            self.verify_live_code_slab_identity_and_extent(live_stats.data_bytes)?;
            let src_code = self.code_slab_op_path.as_ref().ok_or_else(|| {
                StoreError::Custom(
                    "CodeSlab enabled without operational path during checkpoint".to_string(),
                )
            })?;
            let pinned_fd = self.code_slab_ro_file.as_ref().ok_or_else(|| {
                StoreError::Custom(
                    "CodeSlab enabled without pinned source descriptor during checkpoint"
                        .to_string(),
                )
            })?;
            let dst_code = path.join(ETHREXDB_CODE_FILENAME);
            let mut dst_code_file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&dst_code)
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "create {} for checkpoint CodeSlab copy: {e}",
                        dst_code.display()
                    ))
                })?;
            {
                use std::io::Write;
                let total_len = pinned_fd
                    .metadata()
                    .map_err(|e| StoreError::Custom(format!("fstat {}: {e}", src_code.display())))?
                    .len();
                let mut buf = vec![0u8; 256 * 1024];
                let mut off = 0u64;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileExt;
                    while off < total_len {
                        let want = (total_len - off).min(buf.len() as u64) as usize;
                        let n = pinned_fd.read_at(&mut buf[..want], off).map_err(|e| {
                            StoreError::Custom(format!(
                                "read_at {} offset {off} for checkpoint copy: {e}",
                                src_code.display()
                            ))
                        })?;
                        if n == 0 {
                            return Err(StoreError::Custom(format!(
                                "unexpected EOF reading {} at {off}/{total_len}",
                                src_code.display()
                            )));
                        }
                        dst_code_file.write_all(&buf[..n]).map_err(|e| {
                            StoreError::Custom(format!("write {}: {e}", dst_code.display()))
                        })?;
                        off += n as u64;
                    }
                }
                #[cfg(not(unix))]
                {
                    use std::io::{Read, Seek, SeekFrom};
                    let mut reader = pinned_fd.try_clone().map_err(|e| {
                        StoreError::Custom(format!("clone {} descriptor: {e}", src_code.display()))
                    })?;
                    reader.seek(SeekFrom::Start(0)).map_err(|e| {
                        StoreError::Custom(format!("seek {} to 0: {e}", src_code.display()))
                    })?;
                    while off < total_len {
                        let want = (total_len - off).min(buf.len() as u64) as usize;
                        let n = reader.read(&mut buf[..want]).map_err(|e| {
                            StoreError::Custom(format!("read {} at {off}: {e}", src_code.display()))
                        })?;
                        if n == 0 {
                            return Err(StoreError::Custom(format!(
                                "unexpected EOF reading {} at {off}/{total_len}",
                                src_code.display()
                            )));
                        }
                        dst_code_file.write_all(&buf[..n]).map_err(|e| {
                            StoreError::Custom(format!("write {}: {e}", dst_code.display()))
                        })?;
                        off += n as u64;
                    }
                }
                dst_code_file.sync_all().map_err(|e| {
                    StoreError::Custom(format!("fsync {}: {e}", dst_code.display()))
                })?;
            }
            let (verified_bytes, verified_codes, verified_digest) =
                verify_checkpoint_code_slab_matches_live_file(
                    &mut dst_code_file,
                    &dst_code,
                    &live_slab,
                )?;
            drop(dst_code_file);
            fsync_dir(path)?;
            drop(_slab_ckpt_guard);
            // Always bind the checkpoint's copied sidecar metadata to `@checkpoint/code.slab` and
            // exact verified floor so reopening the self-contained checkpoint inside the same
            // process honors the bundled slab even when `ETHREXDB_CODE_SLAB_PATH` points elsewhere.
            H::rebind_checkpoint_metadata(
                path,
                MISC_VALUES,
                CODE_SLAB_PATH_META_KEY,
                CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL.as_bytes(),
            )?;
            H::rebind_checkpoint_metadata(
                path,
                MISC_VALUES,
                CODE_SLAB_FLOOR_META_KEY,
                &encode_code_slab_floor(verified_bytes, verified_codes, verified_digest),
            )?;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), StoreError> {
        self.ensure_writable("flush")?;
        self.flush_or_checkpoint_canonical(None, true)
    }

    fn sync_wal(&self) -> Result<(), StoreError> {
        self.ensure_writable("sync_wal")?;
        let store = self.state_store();
        self.flush_code_slab_and_sync_history(&store, false, true)
    }

    fn flush_cancellable(&self, cancel: &std::sync::atomic::AtomicBool) -> Result<(), StoreError> {
        self.ensure_writable("flush_cancellable")?;
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        // Flush CodeSlab & persist its durability floor strictly BEFORE flushing sidecar
        // history so history durability never advances ahead of CodeSlab!
        if self.code_slab_enabled {
            let store = self.state_store();
            self.flush_code_slab_and_sync_history(&store, false, false)?;
            if cancel.load(Ordering::Acquire) {
                return Ok(());
            }
        }
        // Post-snap background maintenance only needs to flush sidecar CF memtables to SSTs:
        // `complete_pivot_installation` already fsynced EthrexDB + sidecar WAL at the pivot, so
        // avoiding `ckpt_lock` / `pub_fence` / `checkpoint_through` keeps live catchup blocks and
        // live checkpointing completely uncontended.
        self.history.flush_cancellable(cancel)
    }

    fn flush_for_shutdown(&self) -> Result<(), StoreError> {
        self.ensure_writable("flush_for_shutdown")?;
        // 1. Non-blocking shutdown signal FIRST: permanently close future auto-sflt spawns and
        //    periodic hot-page saves, and request cooperative cancellation of any in-flight
        //    background work WITHOUT delaying the authoritative canonical durability flush below.
        self.hot_pages_periodic.signal_shutdown();
        self.auto_sflt.signal_shutdown();
        // 2. Authoritative canonical durability flush runs FIRST so a container SIGKILL deadline
        //    can never lose canonical state while waiting on an optional `.sflt` or hot-page
        //    accelerator. On graceful SIGTERM/SIGINT shutdown, seal through the exact canonical
        //    tip so restarts resume with a 0-block gap (< 3s).
        let started = std::time::Instant::now();
        let res = self.flush_or_checkpoint_canonical(None, true);
        let store = self.state_store();
        let db = store.database();
        // 3. Reap any cancelled background builder AFTER canonical state is already durable.
        self.auto_sflt.join_after_shutdown();
        // 4. If an L3-hot `.sflt` filter is already attached in memory and the canonical flush
        //    succeeded, persist the sidecar bound to the exact final durable head so the next
        //    restart reloads it in ~15 ms with zero rebuild.
        if res.is_ok()
            && self.auto_sflt.is_enabled()
            && db.storage_filter_stats().is_some()
            && let Ok(op_dir) = self.verified_op_dir()
        {
            let live_sflt_path = default_sflt_path(&op_dir.join(ETHREXDB_STATE_FILENAME));
            save_sflt_best_effort(db, &live_sflt_path);
        }
        // 5. Best-effort persistence of hot `S3FifoPageCache` page hints so restarts rehydrate
        //    the hot working set at NVMe speed in seconds instead of a 1–2 hour cold ramp.
        //    Wait for periodic-save quiescence strictly AFTER canonical durability is persisted so
        //    an in-flight periodic save can never overlap authoritative shutdown publication.
        if res.is_ok() {
            if self
                .hot_pages_periodic
                .wait_until_quiescent(std::time::Duration::from_secs(5))
            {
                let cap_frames = self.page_cache_capacity_frames.load(Ordering::Acquire);
                let max_save_pages = (cap_frames / 2).min(2_097_152);
                if max_save_pages > 0 {
                    let hints_path =
                        ethrexdb::default_hot_pages_path(&self.dir.join(ETHREXDB_STATE_FILENAME));
                    match db.save_hot_page_hints(&hints_path, max_save_pages) {
                        Ok(saved) if saved > 0 => {
                            info!(
                                saved_pages = saved,
                                path = %hints_path.display(),
                                "Saved EthrexDB hot-page cache hints on graceful shutdown"
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(
                                error = %err,
                                path = %hints_path.display(),
                                "Failed to save EthrexDB hot-page cache hints on shutdown (non-fatal)"
                            );
                        }
                    }
                }
            } else {
                warn!(
                    "Periodic EthrexDB hot-page hint save did not quiesce within shutdown budget; skipping authoritative shutdown hint save (canonical state is already durable)"
                );
            }
        }
        let head = db.head_block();
        let durable = db.durable_head().block;
        info!(
            head_block = head.number,
            durable_block = durable.number,
            durable_hash = %durable.hash,
            lag_blocks = head.number.saturating_sub(durable.number),
            duration_ms = started.elapsed().as_millis() as u64,
            ok = res.is_ok(),
            "EthrexDB graceful shutdown checkpoint flush completed"
        );
        res
    }

    fn compact_all_cfs(&self) -> Result<(), StoreError> {
        self.ensure_writable("compact_all_cfs")?;
        self.flush()?;
        self.history.compact_all_cfs()
    }

    fn db_stats(&self) -> Option<RocksDbStats> {
        self.history.db_stats()
    }

    fn block_cache_usage_and_capacity(&self) -> Option<(u64, u64)> {
        self.history.block_cache_usage_and_capacity()
    }

    fn hot_sst_filter_probe_keys(
        &self,
        tables: &[&'static str],
        max_keys: usize,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<SstFilterProbe>, StoreError> {
        let cold_tables: Vec<&'static str> = tables
            .iter()
            .copied()
            .filter(|t| !is_ethrexdb_state_table(t))
            .collect();
        if cold_tables.is_empty() {
            return Ok(Vec::new());
        }
        self.history
            .hot_sst_filter_probe_keys(&cold_tables, max_keys, should_stop)
    }

    fn warm_hot_pages_cancellable(
        &self,
        max_bytes: usize,
        cancel: &std::sync::atomic::AtomicBool,
        on_batch_yield: &mut dyn FnMut() -> bool,
    ) -> Result<Option<(usize, usize, bool)>, StoreError> {
        // Check shutdown, foreground cancellation, and cooperative yield BEFORE loading
        // `state_store()` or acquiring `S3FifoPageCache` shard read locks in `db.cache_stats()`.
        if max_bytes < 4096
            || self.hot_pages_periodic.is_shutting_down()
            || cancel.load(Ordering::Acquire)
            || !on_batch_yield()
        {
            return Ok(Some((0, 0, true)));
        }
        let store = self.state_store();
        let db = store.database();
        // Never allow background warming to fill more than half of the live page cache,
        // preserving >= 50% headroom for incoming foreground blocks across every RAM tier.
        let cache_stats = db.cache_stats();
        let target_frames = cache_stats.capacity_frames / 2;
        let remaining_frames = target_frames.saturating_sub(cache_stats.resident_frames);
        if remaining_frames == 0 {
            // Cache already holds >= 50% resident hot pages (`>= max_save_pages` cap).
            return Ok(Some((0, 0, false)));
        }
        // Re-check cancellation/shutdown AFTER `cache_stats()` and BEFORE opening or reading a
        // large `.hotpages` file (up to 33.5 MiB on 20 GiB UTILITY pods).
        if self.hot_pages_periodic.is_shutting_down()
            || cancel.load(Ordering::Acquire)
            || !on_batch_yield()
        {
            return Ok(Some((0, 0, true)));
        }
        let effective_max_bytes = max_bytes.min(remaining_frames.saturating_mul(4096));
        let hints_path = ethrexdb::default_hot_pages_path(&self.dir.join(ETHREXDB_STATE_FILENAME));
        let stats = db
            .warm_cache_from_hints_with_yield(&hints_path, effective_max_bytes, cancel, &mut || {
                !self.hot_pages_periodic.is_shutting_down()
                    && !cancel.load(Ordering::Acquire)
                    && on_batch_yield()
            })
            .map_err(|e| StoreError::Custom(format!("ethrexdb warm_cache_from_hints: {e}")))?;
        Ok(Some((
            stats.pages_admitted,
            stats.pages_already_cached,
            stats.stopped_early,
        )))
    }

    fn save_hot_pages_cancellable(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
        on_chunk_yield: &mut dyn FnMut() -> bool,
    ) -> Result<SaveHotPagesOutcome, StoreError> {
        self.ensure_writable("save_hot_pages_cancellable")?;
        // Check shutdown, cancellation, and cooperative deadline BEFORE taking any lock or
        // touching `state_store()` / `S3FifoPageCache`.
        if self.hot_pages_periodic.is_shutting_down()
            || cancel.load(Ordering::Acquire)
            || !on_chunk_yield()
        {
            return Ok(SaveHotPagesOutcome::Cancelled);
        }
        let Some((_periodic_guard, start_epoch)) = self.hot_pages_periodic.try_enter() else {
            return Ok(SaveHotPagesOutcome::Cancelled);
        };
        if self.hot_pages_periodic.is_shutting_down()
            || self.hot_pages_periodic.swap_epoch() != start_epoch
            || cancel.load(Ordering::Acquire)
            || !on_chunk_yield()
        {
            return Ok(SaveHotPagesOutcome::Cancelled);
        }
        let store = self.state_store();
        let cap_frames = self.page_cache_capacity_frames.load(Ordering::Acquire);
        // Seqlock validation: `start_epoch` is even and unchanged after loading both `store` and
        // `cap_frames`, guaranteeing neither handle came from across a concurrent `state_store` swap.
        if self.hot_pages_periodic.swap_epoch() != start_epoch {
            return Ok(SaveHotPagesOutcome::Cancelled);
        }
        let max_save_pages = (cap_frames / 2).min(2_097_152);
        if max_save_pages == 0 {
            return Ok(SaveHotPagesOutcome::Saved(0));
        }
        let db = store.database();
        let hints_path = ethrexdb::default_hot_pages_path(&self.dir.join(ETHREXDB_STATE_FILENAME));
        match db
            .save_hot_page_hints_with_yield(&hints_path, max_save_pages, cancel, &mut || {
                !self.hot_pages_periodic.is_shutting_down()
                    && self.hot_pages_periodic.swap_epoch() == start_epoch
                    && !cancel.load(Ordering::Acquire)
                    && on_chunk_yield()
            })
            .map_err(|e| StoreError::Custom(format!("ethrexdb save_hot_page_hints: {e}")))?
        {
            ethrexdb::SaveHintsOutcome::Saved(saved) => Ok(SaveHotPagesOutcome::Saved(saved)),
            ethrexdb::SaveHintsOutcome::Cancelled => Ok(SaveHotPagesOutcome::Cancelled),
        }
    }
}

#[derive(Default)]
struct V2SessionDelta {
    removed: bool,
    was_removed_earlier: bool,
    wiped: bool,
    info: Option<AccountState>,
    slots: FxHashMap<SlotHash, Option<DbU256>>,
    pending_wiped: bool,
    pending_slots: Vec<(SlotHash, Option<DbU256>)>,
    in_wave: bool,
    prefetched_acct: bool,
    spec_submits: u32,
    acct_spec_submits: u32,
}

type V2ContractSpecJob = (
    AccountHash,
    Option<AccountState>,
    bool,
    Vec<(SlotHash, Option<DbU256>)>,
);

struct EthrexDbV2Session<'a> {
    fence_guard: FenceSharedGuard,
    state_store: Arc<EthrexStateStore>,
    session: V2BlockCommitSession<'a>,
    parent: BlockId,
    block_number: u64,
    block_hash: H256,
    per_acct: FxHashMap<AccountHash, V2SessionDelta>,
    /// Per-session Keccak caches avoiding redundant `hash_address` / `hash_slot` recomputation
    /// across hot contracts (Coinbase/USDT/USDC/WETH/pools) and common storage slots across
    /// ~100+ streamed batches per block.
    addr_hash_cache: ethrex_common::seeded_hash::SeededHashMap<ethrex_common::Address, AccountHash>,
    slot_hash_cache: ethrex_common::seeded_hash::SeededHashMap<ethrex_common::H256, SlotHash>,
    order: Vec<AccountHash>,
    wave_dirty: Vec<AccountHash>,
    batch_accts: Vec<AccountHash>,
    batch_wave_slots: Vec<(AccountHash, SlotHash)>,
    batch_acct_deltas: Vec<(AccountHash, Option<AccountState>)>,
    batch_spec_jobs: Vec<V2ContractSpecJob>,
    /// Pre-materialized [`FlatBlockUpdate`] built in pure memory by [`Self::prepare_finish`]
    /// while overlapping with Core-0 post-execution validation before `v2_commit_gate`.
    prepared_update: Option<FlatBlockUpdate>,
    io_mode: EthrexDbIoMode,
    ira_cold_recommended: Arc<std::sync::atomic::AtomicBool>,
    ira_prev_cache_misses: Arc<AtomicU64>,
    ira_buffered_slow_point_reads: Arc<AtomicU64>,
    ira_buffered_prep_us: Arc<AtomicU64>,
    auto_sflt: Arc<AutoSfltCoordinator>,
}

impl EthrexDbV2Session<'_> {
    fn ingest_compact_batch(&mut self, batch: &ethrex_common::types::CompactAccountUpdateBatch) {
        assert!(
            self.prepared_update.is_none(),
            "ingest_compact_batch called after prepare_finish"
        );
        if batch.is_empty() {
            return;
        }

        for upd in &batch.accounts {
            let acct_hash = *self
                .addr_hash_cache
                .entry(upd.address)
                .or_insert_with(|| hash_address(&upd.address.0));
            let delta = self.per_acct.entry(acct_hash).or_insert_with(|| {
                self.order.push(acct_hash);
                V2SessionDelta::default()
            });
            if !delta.in_wave {
                delta.in_wave = true;
                self.wave_dirty.push(acct_hash);
            }

            if upd.removed {
                delta.removed = true;
                delta.was_removed_earlier = true;
                delta.wiped = true;
                delta.info = None;
                delta.slots.clear();
                delta.pending_wiped = false;
                delta.pending_slots.clear();
                continue;
            }

            if delta.removed {
                delta.removed = false;
            }

            if upd.removed_storage {
                delta.wiped = true;
                delta.slots.clear();
                delta.pending_wiped = true;
                delta.pending_slots.clear();
            }

            if let Some(ref info) = upd.info {
                delta.info = Some(convert_info_to_db(info));
            } else if delta.was_removed_earlier && delta.info.is_none() {
                // Match `collapse_account_updates_to_flat` and `store.rs`: any non-removed update
                // following an earlier removal in the same block starts from default AccountState.
                delta.info = Some(AccountState::default());
            }

            for &(raw_slot, val) in batch.storage_slice(upd) {
                let slot_hash = *self
                    .slot_hash_cache
                    .entry(raw_slot)
                    .or_insert_with(|| hash_slot(&raw_slot.0));
                let opt = if val.is_zero() {
                    None
                } else {
                    Some(convert_u256_to_db(val))
                };
                delta.slots.insert(slot_hash, opt);
                delta.pending_slots.push((slot_hash, opt));
            }
        }
    }

    fn build_flat_block_update(&mut self) -> FlatBlockUpdate {
        let order = std::mem::take(&mut self.order);
        let mut accounts: Vec<(AccountHash, Option<AccountState>)> =
            Vec::with_capacity(order.len());
        let mut storage = Vec::new();
        let mut wiped_storages: Vec<AccountHash> = Vec::new();

        for acct_hash in order {
            let Some(delta) = self.per_acct.remove(&acct_hash) else {
                continue;
            };
            if delta.removed {
                accounts.push((acct_hash, None));
                wiped_storages.push(acct_hash);
                continue;
            }
            if delta.wiped {
                wiped_storages.push(acct_hash);
            }
            if let Some(st) = delta.info {
                accounts.push((acct_hash, Some(st)));
            }
            if !delta.slots.is_empty() {
                storage.push((acct_hash, delta.slots.into_iter().collect()));
            }
        }

        // Free ingestion-only scratch allocations before `session.finish()` so they do not hold
        // heap memory during post-gate merkleization.
        let _ = std::mem::take(&mut self.wave_dirty);
        let _ = std::mem::take(&mut self.addr_hash_cache);
        let _ = std::mem::take(&mut self.slot_hash_cache);

        FlatBlockUpdate {
            parent: self.parent,
            block_number: self.block_number,
            block_hash: self.block_hash,
            accounts,
            storage,
            wiped_storages,
        }
    }
    fn flush_wave(&mut self) {
        if self.wave_dirty.is_empty() {
            return;
        }
        self.batch_accts.clear();
        self.batch_wave_slots.clear();
        self.batch_acct_deltas.clear();
        self.batch_spec_jobs.clear();

        for i in 0..self.wave_dirty.len() {
            let acct_hash = self.wave_dirty[i];
            let Some(delta) = self.per_acct.get_mut(&acct_hash) else {
                continue;
            };
            delta.in_wave = false;
            if !delta.prefetched_acct {
                delta.prefetched_acct = true;
                self.batch_accts.push(acct_hash);
            }

            if delta.removed {
                delta.pending_slots.clear();
                delta.pending_wiped = false;
                if delta.acct_spec_submits < DEFAULT_V2_MAX_ACCT_SUBMITS {
                    self.batch_acct_deltas.push((acct_hash, None));
                    delta.acct_spec_submits += 1;
                }
                continue;
            }

            let storage_touched_wave = delta.pending_wiped || !delta.pending_slots.is_empty();
            if !delta.was_removed_earlier && !delta.pending_wiped {
                for &(slot_hash, _) in &delta.pending_slots {
                    self.batch_wave_slots.push((acct_hash, slot_hash));
                }
            }

            if storage_touched_wave {
                let can_spec =
                    !delta.was_removed_earlier && delta.spec_submits < DEFAULT_V2_MAX_SPEC_SUBMITS;
                let pending_wiped = std::mem::take(&mut delta.pending_wiped);
                let pending_slots = std::mem::take(&mut delta.pending_slots);

                if can_spec {
                    // Milestone 29: NEVER call synchronous `self.state_snap.account(acct_hash)` on Core 0!
                    // When `delta.info` is None, dispatch via `submit_contract_storage_overlap_owned`
                    // so `V2WorkerPool` resolves parent off Core 0.
                    self.batch_spec_jobs.push((
                        acct_hash,
                        delta.info,
                        pending_wiped,
                        pending_slots,
                    ));
                    delta.spec_submits += 1;
                }
            } else if delta.wiped || !delta.slots.is_empty() {
                // Account had storage mutated earlier in this block; re-submit via
                // `submit_contract_update_owned` (empty incremental slots) so its cumulative
                // `staged_slots` and updated account header stay synchronized.
                if !delta.was_removed_earlier
                    && delta.spec_submits < DEFAULT_V2_MAX_SPEC_SUBMITS
                    && let Some(st) = delta.info
                {
                    self.batch_spec_jobs
                        .push((acct_hash, Some(st), false, Vec::new()));
                    delta.spec_submits += 1;
                }
            } else if delta.acct_spec_submits < DEFAULT_V2_MAX_ACCT_SUBMITS
                && let Some(st) = delta.info
            {
                self.batch_acct_deltas.push((acct_hash, Some(st)));
                delta.acct_spec_submits += 1;
            }
        }
        self.wave_dirty.clear();

        // 1. M20 slot-guided unified `merkle_root` + `physical_root` warming on `V2PrefetchActor`
        //    (covers newly touched accounts AND all mutated `(acct, slot)` pairs in ONE wave!).
        if !self.batch_accts.is_empty() || !self.batch_wave_slots.is_empty() {
            let accts = std::mem::take(&mut self.batch_accts);
            let slots = std::mem::take(&mut self.batch_wave_slots);
            self.session.prefetch_touched_with_slots_owned(accts, slots);
        }
        // 2. Dispatch speculative D=4/D=3 state sub-bucket hashing across the 4 disjoint
        //    M17 `V2SessionActor` shards (coalesced wave hits M17's `>= 4` batch `io_uring` path!).
        if !self.batch_acct_deltas.is_empty() {
            let deltas = std::mem::take(&mut self.batch_acct_deltas);
            self.session.submit_account_deltas_owned(deltas);
        }
        // 3. Dispatch speculative per-contract storage_root (parallel D=1 nibble fanout + O(1)
        //    untouched nibble reuse!) + D=4/D=3 state sub-bucket continuation!
        for (acct_hash, acct_state_opt, wiped, slots) in self.batch_spec_jobs.drain(..) {
            if let Some(acct_state) = acct_state_opt {
                self.session.submit_contract_update_owned(
                    acct_hash,
                    Some(acct_state),
                    slots,
                    wiped,
                );
            } else {
                self.session
                    .submit_contract_storage_overlap_owned(acct_hash, slots, wiped);
            }
        }
    }
}

struct EthrexDbV2PrefetchHandle(EthrexSessionPrefetchHandle);

impl InlineMerkleV2PrefetchHandle for EthrexDbV2PrefetchHandle {
    #[inline]
    fn submit_wave1_hashed_hints(&self, accounts: Vec<[u8; 32]>, slots: Vec<([u8; 32], [u8; 32])>) {
        if self.0.is_cancelled() || (accounts.is_empty() && slots.is_empty()) {
            return;
        }
        let accts: Vec<AccountHash> = accounts.into_iter().map(|a| AccountHash(H256(a))).collect();
        let slts: Vec<(AccountHash, SlotHash)> = slots
            .into_iter()
            .map(|(a, s)| (AccountHash(H256(a)), SlotHash(H256(s))))
            .collect();
        self.0.submit_wave1_hashed_hints(accts, slts);
    }

    #[inline]
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

impl InlineMerkleV2Session for EthrexDbV2Session<'_> {
    fn prefetch_handle(&self) -> Option<Arc<dyn InlineMerkleV2PrefetchHandle>> {
        Some(Arc::new(EthrexDbV2PrefetchHandle(
            EthrexSessionPrefetchHandle::new(self.session.prefetch_handle()),
        )))
    }

    fn push_updates(&mut self, updates: &[ethrex_common::types::AccountUpdate]) {
        assert!(
            self.prepared_update.is_none(),
            "push_updates called after prepare_finish"
        );
        if updates.is_empty() {
            return;
        }

        for upd in updates {
            let acct_hash = *self
                .addr_hash_cache
                .entry(upd.address)
                .or_insert_with(|| hash_address(&upd.address.0));
            let delta = self.per_acct.entry(acct_hash).or_insert_with(|| {
                self.order.push(acct_hash);
                V2SessionDelta::default()
            });
            if !delta.in_wave {
                delta.in_wave = true;
                self.wave_dirty.push(acct_hash);
            }

            if upd.removed {
                delta.removed = true;
                delta.was_removed_earlier = true;
                delta.wiped = true;
                delta.info = None;
                delta.slots.clear();
                delta.pending_wiped = false;
                delta.pending_slots.clear();
                continue;
            }

            if delta.removed {
                delta.removed = false;
            }

            if upd.removed_storage {
                delta.wiped = true;
                delta.slots.clear();
                delta.pending_wiped = true;
                delta.pending_slots.clear();
            }

            if let Some(ref info) = upd.info {
                delta.info = Some(convert_info_to_db(info));
            } else if delta.was_removed_earlier && delta.info.is_none() {
                // Match `collapse_account_updates_to_flat` and `store.rs`: any non-removed update
                // following an earlier removal in the same block starts from default AccountState.
                delta.info = Some(AccountState::default());
            }

            for (&raw_slot, &val) in &upd.added_storage {
                let slot_hash = *self
                    .slot_hash_cache
                    .entry(raw_slot)
                    .or_insert_with(|| hash_slot(&raw_slot.0));
                let opt = if val.is_zero() {
                    None
                } else {
                    Some(convert_u256_to_db(val))
                };
                delta.slots.insert(slot_hash, opt);
                delta.pending_slots.push((slot_hash, opt));
            }
        }

        self.flush_wave();
    }

    fn push_compact_batch(&mut self, batch: &ethrex_common::types::CompactAccountUpdateBatch) {
        assert!(
            self.prepared_update.is_none(),
            "push_compact_batch called after prepare_finish"
        );
        if batch.is_empty() {
            return;
        }
        self.ingest_compact_batch(batch);
        self.flush_wave();
    }

    fn push_compact_batch_buffered(
        &mut self,
        batch: &ethrex_common::types::CompactAccountUpdateBatch,
    ) {
        self.ingest_compact_batch(batch);
    }

    fn flush_buffered_wave(&mut self) {
        assert!(
            self.prepared_update.is_none(),
            "flush_buffered_wave called after prepare_finish"
        );
        self.flush_wave();
    }

    fn prepare_finish(&mut self) {
        if self.prepared_update.is_none() {
            self.prepared_update = Some(self.build_flat_block_update());
        }
    }

    fn finish(mut self: Box<Self>) -> Result<V2CommitOutput, StoreError> {
        self.fence_guard.verify_current()?;
        let update = self
            .prepared_update
            .take()
            .unwrap_or_else(|| self.build_flat_block_update());

        let receipt = self.session.finish(update).map_err(map_db_err)?;

        let fast_cpus = ethrex_common::utils::effective_fast_cpus();
        let slow_points = self
            .ira_buffered_slow_point_reads
            .swap(0, Ordering::Relaxed);
        let prep_us = self.ira_buffered_prep_us.swap(0, Ordering::Relaxed);
        if ira_cold_admission_eligible_for(self.io_mode, fast_cpus) {
            let cur_misses = self.state_store.database().cache_stats().misses;
            let prev = self
                .ira_prev_cache_misses
                .swap(cur_misses, Ordering::Relaxed);
            let delta = cur_misses.saturating_sub(prev);
            let prev_rec = self.ira_cold_recommended.load(Ordering::Relaxed);
            let next_rec = next_ira_cold_recommended(
                self.io_mode,
                fast_cpus,
                prev_rec,
                delta,
                slow_points,
                prep_us,
            );
            self.ira_cold_recommended.store(next_rec, Ordering::Relaxed);
        }

        if std::env::var_os("ETHREXDB_M28_TELEMETRY").is_some() {
            let t = &receipt.session_telemetry;
            eprintln!(
                "[M28_TELEM] blk={} b={}/{} bp={} stor={}/{} sn={} stor_d2_hits={} stor_d3_splits={} prom={} drop={} sup={} cvar_us={} parent_us={} v4w_us={} v4p_us={} v4w_k={} coloc_us={} coloc_k={} stor_m_us={} stor_p_us={} state_m_us={} pub_us={}",
                self.block_number,
                t.b_ready,
                t.b_total,
                t.b_partial_hits,
                t.stor_ready,
                t.stor_total,
                t.stor_nibble_hits,
                t.stor_d2_hits,
                t.stor_d3_splits,
                t.spec_promoted,
                t.spec_dropped,
                t.spec_superseded,
                t.cvar_us,
                t.parent_us,
                t.v4_wave_us,
                t.v4_prep_us,
                t.v4_wave_keys,
                t.coloc_us,
                t.coloc_keys,
                t.stor_merkle_us,
                t.stor_pref_us,
                t.state_merkle_us,
                t.publish_us,
            );
        }

        let commit_gen = self.fence_guard.generation;
        let state_root = ethrex_common::H256::from(receipt.state_root.0);
        let updated_storage_roots = receipt
            .updated_storage_roots
            .into_iter()
            .map(|(a, r)| {
                (
                    ethrex_common::H256::from(a.0.0),
                    ethrex_common::H256::from(r.0),
                )
            })
            .collect();
        drop(self.fence_guard);
        self.auto_sflt.on_live_commit(&self.state_store, commit_gen);
        Ok((
            state_root,
            updated_storage_roots,
            receipt.dirty_state_buckets,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::BulkSlotIter;
    use ethrex_common::types::{AccountInfo, AccountUpdate};
    use ethrex_common::{Address, U256 as CommonU256};

    struct MapSlotOpener {
        slots: HashMap<ethrex_common::H256, Vec<(ethrex_common::H256, CommonU256)>>,
    }

    impl FlatStateSlotOpener for MapSlotOpener {
        fn open_slots<'a>(
            &'a self,
            account_hash: ethrex_common::H256,
        ) -> Result<BulkSlotIter<'a>, StoreError> {
            let list = self.slots.get(&account_hash).cloned().unwrap_or_default();
            Ok(Box::new(list.into_iter().map(Ok)))
        }
    }

    fn make_update(
        address: Address,
        info: Option<AccountInfo>,
        slots: &[(ethrex_common::H256, CommonU256)],
        removed_storage: bool,
    ) -> AccountUpdate {
        let mut upd = AccountUpdate::new(address);
        upd.info = info;
        upd.removed_storage = removed_storage;
        for &(k, v) in slots {
            upd.added_storage.insert(k, v);
        }
        upd
    }

    type SampleBulkEntry = (
        Address,
        ethrex_common::H256,
        ethrex_common::H256,
        CommonU256,
    );
    type SampleBulkAccounts = (
        Vec<(ethrex_common::H256, ethrex_common::types::AccountState)>,
        MapSlotOpener,
        Vec<SampleBulkEntry>,
    );

    fn sample_bulk_accounts() -> SampleBulkAccounts {
        let mut raw_accts = Vec::new();
        let mut slot_map: HashMap<ethrex_common::H256, Vec<(ethrex_common::H256, CommonU256)>> =
            HashMap::new();
        let mut samples = Vec::new();
        for i in 1u8..=8 {
            let addr = Address::from_slice(&[i; 20]);
            let acct_hash = ethrex_common::H256::from(hash_address(&addr.0).0.0);
            let mut acct_slots = Vec::new();
            for s in 1u8..=4 {
                let raw_slot = ethrex_common::H256::from([i.wrapping_mul(17) ^ s; 32]);
                let slot_hash = ethrex_common::H256::from(hash_slot(&raw_slot.0).0.0);
                let val = CommonU256::from((u64::from(i) << 8) + u64::from(s));
                acct_slots.push((slot_hash, val));
                samples.push((addr, acct_hash, raw_slot, val));
            }
            acct_slots.sort_by_key(|(k, _)| *k);
            slot_map.insert(acct_hash, acct_slots);
            raw_accts.push((
                acct_hash,
                ethrex_common::types::AccountState {
                    nonce: u64::from(i),
                    balance: CommonU256::from(u64::from(i) * 1_000_000),
                    storage_root: ethrex_common::H256::from(EMPTY_TRIE_HASH.0),
                    code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                },
            ));
        }
        raw_accts.sort_by_key(|(k, _)| *k);
        (raw_accts, MapSlotOpener { slots: slot_map }, samples)
    }

    #[test]
    fn bulk_activation_and_reopen_auto_attach_lidx_and_bound_sflt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open fresh hybrid");
        assert!(backend.is_inline_merkle_v2());
        assert!(
            backend.leaf_directory_stats().is_none(),
            "empty genesis DB should not build a 0-leaf .lidx"
        );

        let (accts, slot_opener, samples) = sample_bulk_accounts();
        let pivot_hash = ethrex_common::H256::from([0xAA; 32]);
        let pivot_root = backend
            .bulk_load_inline_merkle_v2(
                100,
                pivot_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("bulk load format v6");

        // 1. Immediately after Snap Sync pivot activation, `.lidx` is attached AND saved to disk!
        let lidx_stats = backend
            .leaf_directory_stats()
            .expect(".lidx must be automatically attached immediately after bulk activation");
        assert!(lidx_stats.leaf_count > 0);
        let state_path = dir.path().join(ETHREXDB_STATE_FILENAME);
        let lidx_path = default_lidx_path(&state_path);
        assert!(
            lidx_path.exists(),
            ".lidx sidecar should be persisted alongside ethrexdb.dat"
        );

        // 2. Verify reads, cryptographic MPT proofs, and Merkle verification with `.lidx` attached.
        assert_eq!(
            backend
                .verify_inline_merkle_v2()
                .expect("verify_inline_merkle_v2"),
            Some(pivot_root)
        );
        let snap = backend
            .state_store()
            .database()
            .begin_read(At::Head)
            .expect("begin_read");
        for &(addr, acct_hash, raw_slot, expected_val) in &samples {
            let db_acct = AccountHash(H256(acct_hash.0));
            let db_slot = hash_slot(&raw_slot.0);
            let got = snap
                .get_storage_direct(db_acct, db_slot)
                .expect("get_storage_direct");
            assert_eq!(got, Some(convert_u256_to_db(expected_val).0));
            let proof = snap
                .get_proof_v6(db_acct, &[db_slot])
                .expect("get_proof_v6 with .lidx active");
            assert!(proof.state.is_some(), "account {addr:?} must be proven");
            let verified = ethrexdb::verify_mpt_proof(
                H256(pivot_root.0),
                &NibblePath::from_h256(&db_acct.0),
                &proof.account_proof,
            )
            .expect("verify_mpt_proof");
            assert!(verified.is_some(), "MPT proof for {addr:?} must verify");
        }
        drop(snap);

        // 3. Build and save a bound `.sflt` sidecar at the default path so reopen auto-loads it.
        let sflt_path = default_sflt_path(&state_path);
        backend
            .state_store()
            .database()
            .build_storage_filter_ribbon(256 * 1024, 7)
            .expect("build ribbon sflt");
        assert!(
            backend
                .state_store()
                .database()
                .save_storage_filter(&sflt_path)
                .expect("save sflt")
        );
        drop(backend);

        // 4. Reopen with existing `.lidx` and `.sflt` -> BOTH load automatically!
        let backend2 =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("reopen hybrid");
        assert!(
            backend2.leaf_directory_stats().is_some(),
            "reopen must load existing bound .lidx"
        );
        let sflt_stats = backend2
            .storage_filter_stats()
            .expect("reopen must auto-load existing bound .sflt");
        assert!(sflt_stats.is_ribbon);
        assert_eq!(sflt_stats.covered_slots, samples.len() as u64);

        // Commit a block on top with both `.lidx` and `.sflt` active!
        let addr_new = Address::from_slice(&[0x99; 20]);
        let upd = make_update(
            addr_new,
            Some(AccountInfo {
                nonce: 1,
                balance: CommonU256::from(42_000u64),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[(
                ethrex_common::H256::from([0x55; 32]),
                CommonU256::from(777u64),
            )],
            false,
        );
        let b101_hash = ethrex_common::H256::from([0xBB; 32]);
        let (b101_root, _, _) = backend2
            .commit_flat_v2_block(100, pivot_hash, pivot_root, 101, b101_hash, None, &[upd])
            .expect("commit block 101 with lidx + sflt active");
        assert_ne!(b101_root, pivot_root);
        drop(backend2);

        // 5. Delete `.lidx` and corrupt `.sflt`, then reopen -> `.lidx` auto-rebuilds & attaches,
        //    corrupted `.sflt` fails closed cleanly with zero startup error!
        remove_file_if_exists(&lidx_path).expect("remove lidx");
        std::fs::write(&sflt_path, b"corrupt-sflt-bytes").expect("corrupt sflt");
        let backend3 =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("reopen without lidx");
        if auto_lidx_enabled() {
            assert!(
                backend3.leaf_directory_stats().is_some(),
                "reopen must auto-rebuild .lidx when missing on non-empty Format v6 DB"
            );
            assert!(lidx_path.exists(), "rebuilt .lidx must be persisted");
        }
        assert!(
            backend3.storage_filter_stats().is_none(),
            "corrupted .sflt must fail closed cleanly on open"
        );
    }

    #[test]
    fn preview_flat_v2_state_root_is_non_publishing_and_bit_identical_to_canonical_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
        let (accts, slot_opener, _) = sample_bulk_accounts();
        let parent_hash = ethrex_common::H256::from([0x10; 32]);
        let parent_root = backend
            .bulk_load_inline_merkle_v2(
                50,
                parent_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("bulk load parent P");

        let addr_a = Address::from_slice(&[0x01; 20]);
        let addr_b = Address::from_slice(&[0x02; 20]);
        let addr_c = Address::from_slice(&[0xCC; 20]);

        // Candidate #1 on parent P: modify existing account A + add storage slot + create C.
        let cand1_updates = vec![
            make_update(
                addr_a,
                Some(AccountInfo {
                    nonce: 10,
                    balance: CommonU256::from(9_999_999u64),
                    code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                }),
                &[(
                    ethrex_common::H256::from([0xA1; 32]),
                    CommonU256::from(1111u64),
                )],
                false,
            ),
            make_update(
                addr_c,
                Some(AccountInfo {
                    nonce: 1,
                    balance: CommonU256::from(500u64),
                    code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                }),
                &[],
                false,
            ),
        ];

        // Competing candidate #2 on the exact same parent P: wipe B's storage & write a different slot.
        let cand2_updates = vec![make_update(
            addr_b,
            Some(AccountInfo {
                nonce: 25,
                balance: CommonU256::from(7_777_777u64),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[(
                ethrex_common::H256::from([0xB2; 32]),
                CommonU256::from(2222u64),
            )],
            true,
        )];

        // (1) Preview candidate #1 on P (non-publishing)
        let preview_root_1 = backend
            .preview_flat_v2_state_root(50, parent_hash, parent_root, &cand1_updates)
            .expect("preview candidate 1")
            .expect("parent P must exist");
        assert_ne!(preview_root_1, parent_root);

        // (2) Preview competing candidate #2 on the SAME parent P (non-publishing)
        let preview_root_2 = backend
            .preview_flat_v2_state_root(50, parent_hash, parent_root, &cand2_updates)
            .expect("preview candidate 2")
            .expect("parent P must exist");
        assert_ne!(preview_root_2, parent_root);
        assert_ne!(preview_root_2, preview_root_1);

        // (3) Canonical DB MUST be 100% untouched at parent P!
        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((50, parent_hash, parent_root))
        );
        let acct_c_hash = hash_address(&addr_c.0);
        assert!(
            backend
                .get_flat_account_typed(&acct_c_hash.0.0)
                .expect("typed read supported")
                .expect("read ok")
                .is_none(),
            "rejected candidate account C must NEVER appear in canonical DB"
        );
        // Empty preview returns exact parent root without mutation.
        assert_eq!(
            backend
                .preview_flat_v2_state_root(50, parent_hash, parent_root, &[])
                .expect("empty preview"),
            Some(parent_root)
        );
        // Unknown parent returns Ok(None) cleanly.
        assert_eq!(
            backend
                .preview_flat_v2_state_root(
                    50,
                    ethrex_common::H256::from([0xFE; 32]),
                    parent_root,
                    &cand1_updates,
                )
                .expect("unknown parent preview"),
            None
        );

        // (4) Commit canonical block B (= candidate #2) on P -> bit-identical state_root!
        let block_b_hash = ethrex_common::H256::from([0x51; 32]);
        let (committed_root_b, _, _) = backend
            .commit_flat_v2_block(
                50,
                parent_hash,
                parent_root,
                51,
                block_b_hash,
                None,
                &cand2_updates,
            )
            .expect("commit canonical block B");
        assert_eq!(
            committed_root_b, preview_root_2,
            "canonical commit state_root MUST be 100% bit-identical to preview state_root"
        );

        // Even after B is head, previewing candidate #1 against ancestor P in the ring still
        // returns bit-identical preview_root_1 without moving canonical head away from B!
        assert_eq!(
            backend
                .preview_flat_v2_state_root(50, parent_hash, parent_root, &cand1_updates)
                .expect("preview on ancestor P"),
            Some(preview_root_1)
        );
        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((51, block_b_hash, committed_root_b))
        );

        // (5) Preview & commit follow-up block B+1 on B -> clean & bit-identical!
        let preview_root_b_plus_1 = backend
            .preview_flat_v2_state_root(51, block_b_hash, committed_root_b, &cand1_updates)
            .expect("preview B+1")
            .expect("parent B must exist");
        let block_b1_hash = ethrex_common::H256::from([0x52; 32]);
        let (committed_root_b1, _, _) = backend
            .commit_flat_v2_block(
                51,
                block_b_hash,
                committed_root_b,
                52,
                block_b1_hash,
                None,
                &cand1_updates,
            )
            .expect("commit B+1");
        assert_eq!(committed_root_b1, preview_root_b_plus_1);
        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((52, block_b1_hash, committed_root_b1))
        );
    }

    #[test]
    fn sigma_32g_ram_defaults_cap_ethrexdb_and_flat_caches() {
        const MIB: usize = 1024 * 1024;
        const GIB: usize = 1024 * MIB;

        assert_eq!(default_ethrexdb_cache_bytes_for(Some(8 * GIB)), 2 * GIB);
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(16 * GIB)), 4 * GIB);
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(32 * GIB)), 4 * GIB);
        assert_eq!(
            default_ethrexdb_cache_bytes_for(Some(32 * GIB + 1)),
            7 * GIB
        );
        assert_eq!(
            default_ethrexdb_cache_bytes_for(Some(48 * GIB - 1)),
            7 * GIB
        );
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(48 * GIB)), 20 * GIB);
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(64 * GIB)), 20 * GIB);
        assert_eq!(
            default_ethrexdb_cache_bytes_for(Some(64 * GIB + 1)),
            20 * GIB
        );
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(96 * GIB)), 20 * GIB);
        assert_eq!(
            default_ethrexdb_cache_bytes_for(Some(112 * GIB - 1)),
            20 * GIB
        );
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(112 * GIB)), 30 * GIB);
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(123 * GIB)), 30 * GIB);
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(128 * GIB)), 30 * GIB);
        assert_eq!(default_ethrexdb_cache_bytes_for(Some(256 * GIB)), 30 * GIB);
        assert_eq!(default_ethrexdb_cache_bytes_for(None), 4 * GIB);

        let small_16g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(16 * GIB));
        assert_eq!(small_16g.slot_bytes, 384 * MIB);
        assert_eq!(small_16g.account_bytes, 128 * MIB);
        let below_28g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(28 * GIB - 1));
        assert_eq!(below_28g.slot_bytes, 384 * MIB);
        assert_eq!(below_28g.account_bytes, 128 * MIB);
        let sigma_28g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(28 * GIB));
        assert_eq!(sigma_28g.slot_bytes, 768 * MIB);
        assert_eq!(sigma_28g.account_bytes, 256 * MIB);
        let sigma_32g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(32 * GIB));
        assert_eq!(sigma_32g.slot_bytes, 768 * MIB);
        assert_eq!(sigma_32g.account_bytes, 256 * MIB);
        let above_32g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(32 * GIB + 1));
        assert_eq!(above_32g.slot_bytes, 1536 * MIB);
        assert_eq!(above_32g.account_bytes, 512 * MIB);
        let below_48g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(48 * GIB - 1));
        assert_eq!(below_48g.slot_bytes, 1536 * MIB);
        assert_eq!(below_48g.account_bytes, 512 * MIB);
        let util_48g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(48 * GIB));
        assert_eq!(util_48g.slot_bytes, 6 * GIB);
        assert_eq!(util_48g.account_bytes, 2 * GIB);
        let util_64g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(64 * GIB));
        assert_eq!(util_64g.slot_bytes, 6 * GIB);
        assert_eq!(util_64g.account_bytes, 2 * GIB);
        let above_64g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(64 * GIB + 1));
        assert_eq!(above_64g.slot_bytes, 6 * GIB);
        assert_eq!(above_64g.account_bytes, 2 * GIB);
        let mid_96g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(96 * GIB));
        assert_eq!(mid_96g.slot_bytes, 6 * GIB);
        assert_eq!(mid_96g.account_bytes, 2 * GIB);
        let below_112g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(112 * GIB - 1));
        assert_eq!(below_112g.slot_bytes, 6 * GIB);
        assert_eq!(below_112g.account_bytes, 2 * GIB);
        let util_112g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(112 * GIB));
        assert_eq!(util_112g.slot_bytes, 6 * GIB);
        assert_eq!(util_112g.account_bytes, 2 * GIB);
        let util_128g = crate::store::ethrexdb_flat_state_cache_budget_for(Some(128 * GIB));
        assert_eq!(util_128g.slot_bytes, 6 * GIB);
        assert_eq!(util_128g.account_bytes, 2 * GIB);
        let unknown_flat = crate::store::ethrexdb_flat_state_cache_budget_for(None);
        assert_eq!(unknown_flat.slot_bytes, 384 * MIB);
        assert_eq!(unknown_flat.account_bytes, 128 * MIB);

        // Monotonicity across every memory tier.
        let ordered_mems = [
            8 * GIB,
            16 * GIB,
            28 * GIB - 1,
            28 * GIB,
            32 * GIB,
            32 * GIB + 1,
            48 * GIB - 1,
            48 * GIB,
            64 * GIB,
            64 * GIB + 1,
            96 * GIB,
            112 * GIB - 1,
            112 * GIB,
            128 * GIB,
            256 * GIB,
        ];
        for pair in ordered_mems.windows(2) {
            assert!(
                default_ethrexdb_cache_bytes_for(Some(pair[0]))
                    <= default_ethrexdb_cache_bytes_for(Some(pair[1])),
                "page cache must be monotonic: {} -> {}",
                pair[0],
                pair[1]
            );
            let a = crate::store::ethrexdb_flat_state_cache_budget_for(Some(pair[0]));
            let b = crate::store::ethrexdb_flat_state_cache_budget_for(Some(pair[1]));
            assert!(a.slot_bytes <= b.slot_bytes);
            assert!(a.account_bytes <= b.account_bytes);
        }
    }

    #[test]
    fn rocksdb_backend_refuses_existing_ethrexdb_hybrid_datadir() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let store =
                crate::Store::new(dir.path(), crate::EngineType::EthrexDbHybrid).expect("open v2");
            assert!(store.is_inline_merkle_v2());
        }
        assert!(dir.path().join(ETHREXDB_STATE_FILENAME).exists());
        let err = crate::Store::new(dir.path(), crate::EngineType::RocksDB)
            .expect_err("RocksDB must refuse opening an existing ethrexdb.dat datadir");
        assert!(
            err.to_string().contains("ethrexdb.dat"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn code_slab_serves_account_code_metadata_with_rocksdb_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = EthrexDbHybridBackend::open_with_code_slab_env(
            dir.path(),
            16 * 1024 * 1024,
            Some("1".to_string()),
            None,
        )
        .expect("open hybrid backend with code slab");

        // 1. Code written ONLY to CodeSlab (no ACCOUNT_CODE_METADATA row in RocksDB) must be
        //    served via `StorageBackend` pinned metadata lookups (the `Store::get_code_metadata` path).
        let slab_code =
            ethrex_common::Bytes::from_static(b"\x60\x2a\x60\x00\x52\x60\x20\x60\x00\xf3");
        let slab_hash = ethrex_common::utils::keccak(&slab_code);
        let mut tx = backend.begin_write().expect("begin_write");
        tx.put(
            ACCOUNT_CODES,
            slab_hash.as_bytes(),
            &slab_code.encode_to_vec(),
        )
        .expect("put slab code");
        tx.commit().expect("commit slab code");

        let expected_slab_len = (slab_code.len() as u64).to_be_bytes();
        let mut seen_backend = None;
        assert!(
            backend
                .get_pinned_with(ACCOUNT_CODE_METADATA, slab_hash.as_bytes(), &mut |b| {
                    seen_backend = Some(b.to_vec());
                })
                .expect("backend get_pinned_with")
        );
        assert_eq!(seen_backend.as_deref(), Some(expected_slab_len.as_slice()));

        // `get_pinned_no_cache_with` must not populate CodeSlab's cache on metadata lookups;
        // a slab-only code without a RocksDB metadata row returns `false` on the no-cache path.
        assert!(
            !backend
                .get_pinned_no_cache_with(ACCOUNT_CODE_METADATA, slab_hash.as_bytes(), &mut |_| {})
                .expect("backend get_pinned_no_cache_with")
        );

        // 1b. Empty code (len == 0) and EIP-7702 delegation indicator (0xef0100 || 20B addr, len == 23)
        //     must report exact raw lengths via `ACCOUNT_CODE_METADATA`.
        let empty_hash = *ethrex_common::constants::EMPTY_KECCAK_HASH;
        let mut seen_empty = None;
        assert!(
            backend
                .get_pinned_with(ACCOUNT_CODE_METADATA, empty_hash.as_bytes(), &mut |b| {
                    seen_empty = Some(b.to_vec());
                })
                .expect("backend empty code metadata")
        );
        assert_eq!(seen_empty.as_deref(), Some(0u64.to_be_bytes().as_slice()));

        let mut eip7702_bytes = Vec::with_capacity(23);
        eip7702_bytes.extend_from_slice(&[0xef, 0x01, 0x00]);
        eip7702_bytes.extend_from_slice(&[0x42u8; 20]);
        let eip7702_code = ethrex_common::Bytes::from(eip7702_bytes);
        let eip7702_hash = ethrex_common::utils::keccak(&eip7702_code);
        let mut tx_7702 = backend.begin_write().expect("begin_write 7702");
        tx_7702
            .put(
                ACCOUNT_CODES,
                eip7702_hash.as_bytes(),
                &eip7702_code.encode_to_vec(),
            )
            .expect("put 7702 code");
        tx_7702.commit().expect("commit 7702 code");
        let mut seen_7702 = None;
        assert!(
            backend
                .get_pinned_with(ACCOUNT_CODE_METADATA, eip7702_hash.as_bytes(), &mut |b| {
                    seen_7702 = Some(b.to_vec());
                })
                .expect("backend 7702 metadata")
        );
        assert_eq!(seen_7702.as_deref(), Some(23u64.to_be_bytes().as_slice()));

        // 2. Legacy metadata present ONLY in RocksDB (absent from CodeSlab) must still fall back.
        let legacy_hash = ethrex_common::H256::repeat_byte(0xab);
        let legacy_len = 1337u64.to_be_bytes();
        let mut tx2 = backend.begin_write().expect("begin_write legacy");
        tx2.put(ACCOUNT_CODE_METADATA, legacy_hash.as_bytes(), &legacy_len)
            .expect("put legacy metadata");
        tx2.commit().expect("commit legacy metadata");

        let mut seen_legacy = None;
        assert!(
            backend
                .get_pinned_with(ACCOUNT_CODE_METADATA, legacy_hash.as_bytes(), &mut |b| {
                    seen_legacy = Some(b.to_vec());
                })
                .expect("backend legacy fallback")
        );
        assert_eq!(seen_legacy.as_deref(), Some(legacy_len.as_slice()));

        let mut seen_legacy_nc = None;
        assert!(
            backend
                .get_pinned_no_cache_with(ACCOUNT_CODE_METADATA, legacy_hash.as_bytes(), &mut |b| {
                    seen_legacy_nc = Some(b.to_vec());
                })
                .expect("backend legacy no-cache fallback")
        );
        assert_eq!(seen_legacy_nc.as_deref(), Some(legacy_len.as_slice()));

        // 3. Read views & snapshots serve CodeSlab-owned metadata symmetrically (matching
        //    `ACCOUNT_CODES` content-addressed semantics) with zero redundant RocksDB writes,
        //    while legacy-only RocksDB metadata preserves RocksDB MVCC snapshot isolation.
        let view = backend.begin_read().expect("begin_read");
        assert_eq!(
            view.get(ACCOUNT_CODE_METADATA, slab_hash.as_bytes())
                .expect("view get slab metadata"),
            Some(expected_slab_len.to_vec())
        );
        let mut seen_view = None;
        assert!(
            view.get_pinned_with(ACCOUNT_CODE_METADATA, slab_hash.as_bytes(), &mut |b| {
                seen_view = Some(b.to_vec());
            })
            .expect("view get_pinned_with slab metadata")
        );
        assert_eq!(seen_view.as_deref(), Some(expected_slab_len.as_slice()));
        let multi = view.multi_get(
            ACCOUNT_CODE_METADATA,
            &[slab_hash.as_bytes(), legacy_hash.as_bytes()],
        );
        assert_eq!(
            multi[0].as_ref().expect("multi[0]"),
            &Some(expected_slab_len.to_vec())
        );
        assert_eq!(
            multi[1].as_ref().expect("multi[1]"),
            &Some(legacy_len.to_vec())
        );

        let snap = backend.begin_snapshot_read().expect("begin_snapshot_read");
        assert_eq!(
            snap.get(ACCOUNT_CODE_METADATA, legacy_hash.as_bytes())
                .expect("snapshot pre-existing legacy metadata"),
            Some(legacy_len.to_vec())
        );
        let post_snap_legacy_hash = ethrex_common::H256::repeat_byte(0xcd);
        let post_snap_legacy_len = 4242u64.to_be_bytes();
        let post_snap_code = ethrex_common::Bytes::from_static(b"\x60\x01\x60\x00\xf3");
        let post_snap_hash = ethrex_common::utils::keccak(&post_snap_code);
        let mut tx3 = backend.begin_write().expect("begin_write post snap");
        tx3.put(
            ACCOUNT_CODES,
            post_snap_hash.as_bytes(),
            &post_snap_code.encode_to_vec(),
        )
        .expect("put post snap code");
        tx3.put(
            ACCOUNT_CODE_METADATA,
            post_snap_hash.as_bytes(),
            &(post_snap_code.len() as u64).to_be_bytes(),
        )
        .expect("put post snap code metadata");
        tx3.put(
            ACCOUNT_CODE_METADATA,
            post_snap_legacy_hash.as_bytes(),
            &post_snap_legacy_len,
        )
        .expect("put post snap legacy metadata");
        tx3.commit().expect("commit post snap code");
        // CodeSlab-owned code must NOT have written a redundant metadata row to RocksDB.
        assert!(
            !backend
                .get_pinned_no_cache_with(
                    ACCOUNT_CODE_METADATA,
                    post_snap_hash.as_bytes(),
                    &mut |_| {}
                )
                .expect("no-cache check post_snap_hash")
        );
        // Content-addressed CodeSlab metadata is visible via read view (symmetric with ACCOUNT_CODES).
        assert_eq!(
            snap.get(ACCOUNT_CODE_METADATA, post_snap_hash.as_bytes())
                .expect("snapshot CodeSlab metadata lookup"),
            Some((post_snap_code.len() as u64).to_be_bytes().to_vec())
        );
        // Legacy-only RocksDB metadata written after `snap` remains MVCC-isolated.
        assert_eq!(
            snap.get(ACCOUNT_CODE_METADATA, post_snap_legacy_hash.as_bytes())
                .expect("snapshot post-snap legacy metadata lookup"),
            None
        );
    }

    #[test]
    fn custom_code_slab_checkpoint_reopens_under_live_env() {
        let dir = tempfile::tempdir().expect("live tempdir");
        let ext_dir = tempfile::tempdir().expect("ext slab tempdir");
        let ckpt_dir = tempfile::tempdir().expect("ckpt tempdir");
        let ext_slab = ext_dir.path().join("live_external.code");
        let ext_slab_str = ext_slab.to_string_lossy().into_owned();

        let code = ethrex_common::Bytes::from_static(b"\x60\x00\x60\x00\xf3");
        let code_hash = ethrex_common::utils::keccak(&code);

        let ckpt_path = ckpt_dir.path().join("ckpt_1");
        let live = EthrexDbHybridBackend::open_with_code_slab_env(
            dir.path(),
            16 * 1024 * 1024,
            Some("1".to_string()),
            Some(ext_slab_str.clone()),
        )
        .expect("open live with external code slab");
        let mut tx = live.begin_write().expect("begin_write");
        tx.put(ACCOUNT_CODES, code_hash.as_bytes(), &code.encode_to_vec())
            .expect("put code");
        tx.commit().expect("commit code");
        live.create_checkpoint(&ckpt_path)
            .expect("create checkpoint");

        // Reopen checkpoint while the live process's ETHREXDB_CODE_SLAB_PATH STILL points to
        // `ext_slab`! Self-contained `@checkpoint/code.slab` must honor the bundled slab cleanly.
        let ckpt = EthrexDbHybridBackend::open_with_code_slab_env(
            &ckpt_path,
            16 * 1024 * 1024,
            Some("1".to_string()),
            Some(ext_slab_str),
        )
        .expect("reopen checkpoint under live external ETHREXDB_CODE_SLAB_PATH");
        let got = ckpt
            .get_raw_code_typed(code_hash.as_fixed_bytes())
            .expect("typed read supported")
            .expect("read ok")
            .expect("code present in checkpoint slab");
        assert_eq!(got, code);
        assert!(ckpt_path.join(ETHREXDB_CODE_FILENAME).exists());
    }

    #[test]
    fn committed_descendant_reconciles_stranded_pivot_manifest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rocks = RocksDBBackend::open(dir.path(), 8 * 1024 * 1024).expect("open rocks");
        let pivot_hdr = ethrex_common::types::BlockHeader {
            number: 10,
            ..Default::default()
        };
        let pivot_hash = pivot_hdr.hash();
        let child_hdr = ethrex_common::types::BlockHeader {
            number: 11,
            parent_hash: pivot_hash,
            ..Default::default()
        };
        let child_hash = child_hdr.hash();

        let mut tx = rocks.begin_write().expect("begin_write");
        tx.put(
            HEADERS,
            &pivot_hash.encode_to_vec(),
            &pivot_hdr.encode_to_vec(),
        )
        .unwrap();
        tx.put(
            HEADERS,
            &child_hash.encode_to_vec(),
            &child_hdr.encode_to_vec(),
        )
        .unwrap();
        tx.put(
            CANONICAL_BLOCK_HASHES,
            &10u64.to_le_bytes(),
            &pivot_hash.encode_to_vec(),
        )
        .unwrap();
        tx.put(
            CANONICAL_BLOCK_HASHES,
            &11u64.to_le_bytes(),
            &child_hash.encode_to_vec(),
        )
        .unwrap();
        tx.put(
            CHAIN_DATA,
            &crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber),
            &11u64.to_le_bytes(),
        )
        .unwrap();
        tx.commit().unwrap();

        let manifest = PivotInstallManifest {
            phase: "swapped".to_string(),
            target_block_number: 10,
            target_block_hash: pivot_hash.0,
            target_state_root: pivot_hdr.state_root.0,
            prev_block_number: 0,
            prev_block_hash: [0u8; 32],
            prev_state_root: [0u8; 32],
            has_prev: true,
            pre_install_rocks_head: None,
        };
        std::fs::write(
            pivot_manifest_path(dir.path()),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(prev_state_path(dir.path()), b"old-prev").unwrap();

        assert!(is_pivot_manifest_committed(&rocks, &manifest).unwrap());
        assert!(
            try_reconcile_committed_pivot_manifest(dir.path(), &rocks, None, None, None).unwrap()
        );
        assert!(!pivot_manifest_path(dir.path()).exists());
        assert!(!prev_state_path(dir.path()).exists());
    }

    #[test]
    fn sealed_rollback_floor_blocks_extension_below_failed_checkpoint_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let backend = EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap();
        // Commit 3 unsealed blocks (durable stays at 0).
        let mut parent_root = backend.inline_merkle_v2_head_root().unwrap();
        let mut parent_hash = ethrex_common::H256::zero();
        let mut block_ids = Vec::new();
        for n in 1u64..=3 {
            let hash = ethrex_common::H256::from_low_u64_be(n + 100);
            let update = ethrex_common::types::AccountUpdate {
                address: ethrex_common::Address::from_low_u64_be(n + 1),
                removed: false,
                info: Some(ethrex_common::types::AccountInfo {
                    nonce: n,
                    balance: ethrex_common::U256::from(1000 * n),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                }),
                code: None,
                added_storage: Default::default(),
                removed_storage: false,
            };
            let (new_root, _, _) = backend
                .commit_flat_v2_block(n - 1, parent_hash, parent_root, n, hash, None, &[update])
                .unwrap();
            block_ids.push((n, hash, new_root));
            parent_hash = hash;
            parent_root = new_root;
        }
        assert_eq!(backend.inline_merkle_v2_rollback_floor(), Some(0));
        assert!(backend.inline_merkle_v2_can_extend_block(
            block_ids[0].0,
            block_ids[0].1,
            block_ids[0].2
        ));

        // Simulate a failed checkpoint whose `seal_through` already sealed through block 2 while
        // `durable_head` remained at 0.
        backend.sealed_rollback_floor.fetch_max(2, Ordering::AcqRel);
        assert_eq!(backend.inline_merkle_v2_rollback_floor(), Some(2));
        assert!(
            !backend.inline_merkle_v2_can_extend_block(
                block_ids[0].0,
                block_ids[0].1,
                block_ids[0].2
            ),
            "block 1 below sealed_rollback_floor=2 must not be reported as extendable"
        );
        assert!(
            backend.inline_merkle_v2_can_extend_block(
                block_ids[1].0,
                block_ids[1].1,
                block_ids[1].2
            ),
            "block 2 at sealed_rollback_floor=2 remains extendable"
        );
    }

    #[test]
    fn compute_bulk_io_workers_handles_all_worker_counts_without_panic() {
        for configured in [0usize, 1, 2, 4, 8, 16, 17, 32, 128] {
            let w = compute_bulk_io_workers(configured);
            assert!(
                (4..=16).contains(&w),
                "bulk_io_workers({configured}) = {w} must lie in 4..=16"
            );
        }
        assert_eq!(compute_bulk_io_workers(16), 16);
        assert_eq!(compute_bulk_io_workers(32), 16);
    }

    #[test]
    fn push_compact_batch_matches_push_updates_across_clears_and_recreates() {
        use ethrex_common::types::{
            AccountInfo, AccountUpdate, CompactAccountUpdate, CompactAccountUpdateBatch,
        };
        use ethrex_common::{Address, H256, U256};

        let dir_a = tempfile::TempDir::new().unwrap();
        let dir_b = tempfile::TempDir::new().unwrap();
        let backend_a = EthrexDbHybridBackend::open(dir_a.path(), 16 * 1024 * 1024).unwrap();
        let backend_b = EthrexDbHybridBackend::open(dir_b.path(), 16 * 1024 * 1024).unwrap();

        let acct_normal = Address::from_low_u64_be(0x10);
        let acct_clear = Address::from_low_u64_be(0x20);
        let acct_remove = Address::from_low_u64_be(0x30);
        let acct_recreate = Address::from_low_u64_be(0x40);
        let slot1 = H256::from_low_u64_be(1);
        let slot2 = H256::from_low_u64_be(2);

        // Seed block 1 identically on both backends.
        let mut seed_updates = Vec::new();
        for (addr, bal) in [
            (acct_normal, 100u64),
            (acct_clear, 200u64),
            (acct_remove, 300u64),
            (acct_recreate, 400u64),
        ] {
            let mut added_storage = ethrex_common::seeded_hash::SeededHashMap::default();
            added_storage.insert(slot1, U256::from(bal));
            added_storage.insert(slot2, U256::from(bal + 1));
            seed_updates.push(AccountUpdate {
                address: addr,
                removed: false,
                info: Some(AccountInfo {
                    nonce: 1,
                    balance: U256::from(bal),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                }),
                code: None,
                added_storage,
                removed_storage: false,
            });
        }
        let p_root_a = backend_a.inline_merkle_v2_head_root().unwrap();
        let p_root_b = backend_b.inline_merkle_v2_head_root().unwrap();
        let b1_hash = H256::from_low_u64_be(101);
        let (r1_a, _, _) = backend_a
            .commit_flat_v2_block(0, H256::zero(), p_root_a, 1, b1_hash, None, &seed_updates)
            .unwrap();
        let (r1_b, _, _) = backend_b
            .commit_flat_v2_block(0, H256::zero(), p_root_b, 1, b1_hash, None, &seed_updates)
            .unwrap();
        assert_eq!(r1_a, r1_b);

        // Build multi-batch updates covering normal writes, zeroing, storage clear + rewrite,
        // removal, destroy-then-recreate with info=None, and an empty batch.
        let batch0 = CompactAccountUpdateBatch::default();
        let batch1 = CompactAccountUpdateBatch {
            accounts: vec![
                CompactAccountUpdate {
                    address: acct_normal,
                    removed: false,
                    removed_storage: false,
                    info: Some(AccountInfo {
                        nonce: 2,
                        balance: U256::from(999u64),
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    }),
                    code: None,
                    storage_start: 0,
                    storage_len: 2,
                },
                CompactAccountUpdate {
                    address: acct_clear,
                    removed: false,
                    removed_storage: true,
                    info: None,
                    code: None,
                    storage_start: 2,
                    storage_len: 1,
                },
                CompactAccountUpdate {
                    address: acct_remove,
                    removed: true,
                    removed_storage: false,
                    info: None,
                    code: None,
                    storage_start: 3,
                    storage_len: 0,
                },
                CompactAccountUpdate {
                    address: acct_recreate,
                    removed: true,
                    removed_storage: false,
                    info: None,
                    code: None,
                    storage_start: 3,
                    storage_len: 0,
                },
            ],
            storage_slots: vec![
                (slot1, U256::zero()),
                (slot2, U256::from(777u64)),
                (slot2, U256::from(555u64)),
            ],
        };
        let batch2 = CompactAccountUpdateBatch {
            accounts: vec![CompactAccountUpdate {
                address: acct_recreate,
                removed: false,
                removed_storage: false,
                info: None,
                code: None,
                storage_start: 0,
                storage_len: 1,
            }],
            storage_slots: vec![(slot1, U256::from(888u64))],
        };

        let b2_hash = H256::from_low_u64_be(102);
        let mut sess_a = backend_a
            .begin_inline_merkle_v2_session(1, b1_hash, r1_a, 2, b2_hash, None)
            .unwrap();
        let mut sess_b = backend_b
            .begin_inline_merkle_v2_session(1, b1_hash, r1_b, 2, b2_hash, None)
            .unwrap();

        for batch in [&batch0, &batch1, &batch2] {
            let legacy = batch.to_account_updates();
            sess_a.push_updates(&legacy);
            sess_b.push_compact_batch(batch);
        }

        let (root_a, mut sroots_a, _) = sess_a.finish().unwrap();
        let (root_b, mut sroots_b, _) = sess_b.finish().unwrap();
        sroots_a.sort_by_key(|(h, _)| *h);
        sroots_b.sort_by_key(|(h, _)| *h);
        assert_eq!(root_a, root_b);
        assert_eq!(sroots_a, sroots_b);

        // Also verify buffered ingestion + prepare_finish() (including idempotent repeat call)
        // produces the exact same root/storage roots AND dropping a prepared session without
        // finish() leaves canonical head untouched!
        let dir_c = tempfile::TempDir::new().unwrap();
        let backend_c = EthrexDbHybridBackend::open(dir_c.path(), 16 * 1024 * 1024).unwrap();
        let p_root_c = backend_c.inline_merkle_v2_head_root().unwrap();
        let (r1_c, _, _) = backend_c
            .commit_flat_v2_block(0, H256::zero(), p_root_c, 1, b1_hash, None, &seed_updates)
            .unwrap();
        assert_eq!(r1_c, r1_a);

        // 1) Prepared but aborted session (after flushing a non-empty speculative wave +
        // buffering a trailing wave without flushing) must NOT advance canonical head.
        {
            let mut sess_abort = backend_c
                .begin_inline_merkle_v2_session(1, b1_hash, r1_c, 2, b2_hash, None)
                .unwrap();
            sess_abort.push_compact_batch_buffered(&batch0);
            sess_abort.push_compact_batch_buffered(&batch1);
            sess_abort.flush_buffered_wave();
            sess_abort.push_compact_batch_buffered(&batch2);
            sess_abort.prepare_finish();
            sess_abort.prepare_finish(); // idempotent
            drop(sess_abort);
        }
        assert_eq!(backend_c.inline_merkle_v2_head_root(), Some(r1_c));
        assert_eq!(
            backend_c.inline_merkle_v2_head_block(),
            Some((1, b1_hash, r1_c))
        );

        // 2) Prepared and committed session (with a real flushed speculative wave + skipped final
        // wave right before prepare_finish) matches push_updates / push_compact_batch bit-for-bit.
        let mut sess_c = backend_c
            .begin_inline_merkle_v2_session(1, b1_hash, r1_c, 2, b2_hash, None)
            .unwrap();
        sess_c.push_compact_batch_buffered(&batch0);
        sess_c.push_compact_batch_buffered(&batch1);
        sess_c.flush_buffered_wave();
        sess_c.push_compact_batch_buffered(&batch2);
        // Skip final flush_buffered_wave() right before prepare_finish() just like run_merkleization_v2.
        sess_c.prepare_finish();
        let (root_c, mut sroots_c, _) = sess_c.finish().unwrap();
        sroots_c.sort_by_key(|(h, _)| *h);
        assert_eq!(root_c, root_a);
        assert_eq!(sroots_c, sroots_a);
    }

    #[test]
    fn io_uring_fallback_classifier_matches_eperm_and_enosys_and_rejects_real_io_errors() {
        // Default Docker seccomp (`EPERM`) and disabled/old kernels (`ENOSYS`) MUST trigger fallback.
        for msg in [
            "io_uring setup failed: Operation not permitted (os error 1)",
            "io_uring setup failed: Function not implemented (os error 38)",
            "io_uring setup failed: EPERM",
            "io_uring setup failed: ENOSYS",
        ] {
            let err = IoError::DirectIoUnsupported(msg.to_string());
            assert!(
                is_io_uring_unavailable_for_fallback(&err),
                "expected fallback for: {msg}"
            );
        }

        // Real I/O errors, OOM, permissions, lock contention, and truncation/corruption MUST NOT
        // silently fall back.
        let non_fallback_errors = [
            IoError::NoSpace,
            IoError::FileLocked,
            IoError::UnexpectedEof {
                page_id: 0,
                got: 128,
            },
            IoError::Os(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            IoError::Os(std::io::Error::from_raw_os_error(1)),
            IoError::Os(std::io::Error::from_raw_os_error(28)),
            IoError::DirectIoUnsupported("file length 128 is not a multiple of 4096".to_string()),
            IoError::DirectIoUnsupported(
                "io_uring setup failed: Cannot allocate memory (os error 12)".to_string(),
            ),
            IoError::DirectIoUnsupported(
                "io_uring setup failed: Permission denied (os error 13)".to_string(),
            ),
        ];
        for err in non_fallback_errors {
            assert!(
                !is_io_uring_unavailable_for_fallback(&err),
                "must NOT silently fall back on: {err}"
            );
        }

        // Only default/auto `AutoUringBuffered` permits automatic Posix fallback; explicit
        // `ETHREXDB_IO_BACKEND=uring-direct` / `uring-buffered` fail closed — including in Snap
        // staging (`UringDirect.staging_mode() == UringBufferedExplicit`).
        assert!(EthrexDbIoMode::AutoUringBuffered.allows_posix_fallback());
        assert!(!EthrexDbIoMode::UringBufferedExplicit.allows_posix_fallback());
        assert!(!EthrexDbIoMode::UringDirect.allows_posix_fallback());
        assert!(!EthrexDbIoMode::Posix.allows_posix_fallback());
        assert_eq!(
            EthrexDbIoMode::UringDirect.staging_mode(),
            EthrexDbIoMode::UringBufferedExplicit
        );
        assert!(
            !EthrexDbIoMode::UringDirect
                .staging_mode()
                .allows_posix_fallback()
        );
        assert_eq!(
            EthrexDbIoMode::AutoUringBuffered.staging_mode(),
            EthrexDbIoMode::AutoUringBuffered
        );

        // Malformed ETHREXDB_IO_BACKEND / ETHREXDB_DIRECT_IO values fail closed (including when a
        // valid ETHREXDB_IO_BACKEND is paired with a malformed ETHREXDB_DIRECT_IO).
        assert!(EthrexDbIoMode::from_env_values(Some("uring-dirct"), None).is_err());
        assert!(EthrexDbIoMode::from_env_values(None, Some("maybe")).is_err());
        assert!(EthrexDbIoMode::from_env_values(Some("posix"), Some("maybe")).is_err());
        #[cfg(target_os = "linux")]
        assert_eq!(
            EthrexDbIoMode::from_env_values(Some("uring-direct"), None).unwrap(),
            EthrexDbIoMode::UringDirect
        );
        #[cfg(not(target_os = "linux"))]
        {
            assert!(EthrexDbIoMode::from_env_values(Some("uring-direct"), None).is_err());
            assert!(EthrexDbIoMode::from_env_values(Some("uring-buffered"), None).is_err());
        }
        assert_eq!(
            EthrexDbIoMode::from_env_values(None, None).unwrap(),
            EthrexDbIoMode::AutoUringBuffered
        );

        // `create_exclusive_page_store_with_params` MUST fail closed on any pre-existing file
        // (whether 0-byte or populated) without deleting it, while succeeding on a fresh path.
        let dir = tempfile::tempdir().unwrap();
        let empty_path = dir.path().join("empty.dat");
        std::fs::write(&empty_path, b"").unwrap();
        assert!(
            create_exclusive_page_store_with_params(&empty_path, EthrexDbIoMode::Posix, 64, 1)
                .is_err()
        );
        assert!(
            empty_path.exists(),
            "failed CreateExclusive must never unlink a pre-existing 0-byte file"
        );

        let populated_path = dir.path().join("populated.dat");
        std::fs::write(&populated_path, b"non-empty-db").unwrap();
        assert!(
            create_exclusive_page_store_with_params(&populated_path, EthrexDbIoMode::Posix, 64, 1)
                .is_err()
        );
        assert_eq!(std::fs::read(&populated_path).unwrap(), b"non-empty-db");

        let fresh_path = dir.path().join("fresh.dat");
        let (_store, _mode, created_id) =
            create_exclusive_page_store_with_params(&fresh_path, EthrexDbIoMode::Posix, 64, 1)
                .unwrap();
        #[cfg(unix)]
        assert!(created_id.is_some());
        #[cfg(not(unix))]
        let _ = created_id;

        // P1-5: External CodeSlab path preflight rejects directory-form paths (including trailing
        // `/` and `/.`) AND intermediate directory symlinks traversing wipeable datadir dirs.
        for bad_raw in ["/tmp/missing-slab/", "/tmp/missing-slab/.", ".", ".."] {
            let err = ensure_code_slab_path_outside_datadir_conflicts(
                dir.path(),
                bad_raw,
                Path::new(bad_raw),
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("must specify a file path, not a directory"),
                "expected directory-form rejection for '{bad_raw}', got: {err}"
            );
        }
        #[cfg(unix)]
        {
            let ext = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("snap1_trie_scratch")).unwrap();
            std::os::unix::fs::symlink(ext.path(), dir.path().join("snap1_trie_scratch/secrets"))
                .unwrap();
            let bad_slab = dir.path().join("snap1_trie_scratch/secrets/code.slab");
            let err = ensure_code_slab_path_outside_datadir_conflicts(
                dir.path(),
                bad_slab.to_str().unwrap(),
                &bad_slab,
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("collides with managed storage/identity paths"),
                "expected datadir-traversal rejection, got: {err}"
            );
        }
    }

    #[test]
    fn auto_sflt_config_parsing_worker_sizing_and_headroom_gate() {
        assert_eq!(default_auto_sflt_workers_for(1), 1);
        assert_eq!(default_auto_sflt_workers_for(4), 1);
        assert_eq!(default_auto_sflt_workers_for(6), 1);
        assert_eq!(default_auto_sflt_workers_for(7), 2);
        assert_eq!(default_auto_sflt_workers_for(8), 2);
        assert_eq!(default_auto_sflt_workers_for(16), 2);
        assert_eq!(default_auto_sflt_workers_for(32), 2);

        // Default ON, 64 MiB cap, 32-block warmup, 1 worker on 6c SIGMA, 2 workers on 16c UTILITY.
        let sigma = AutoSfltConfig::from_env_values(None, 6);
        assert!(sigma.enabled);
        assert_eq!(sigma.budget_bytes, 64 * 1024 * 1024);
        assert_eq!(sigma.trigger_blocks, 32);
        assert_eq!(sigma.max_workers, 1);

        let utility = AutoSfltConfig::from_env_values(None, 16);
        assert!(utility.enabled);
        assert_eq!(utility.budget_bytes, 64 * 1024 * 1024);
        assert_eq!(utility.trigger_blocks, 32);
        assert_eq!(utility.max_workers, 2);

        // Kill switch disables cleanly.
        let off = AutoSfltConfig::from_env_values(Some("0"), 16);
        assert!(!off.enabled);
        let off_false = AutoSfltConfig::from_env_values(Some("false"), 16);
        assert!(!off_false.enabled);

        // Memory headroom gate rejects < 1 GiB available host or cgroup headroom, including
        // nested parent-slice limits traversed up to the cgroup mount root.
        assert!(memory_headroom_sufficient(None, None));
        assert!(memory_headroom_sufficient(
            Some(2 * AUTO_SFLT_MIN_HEADROOM_BYTES),
            Some(AUTO_SFLT_MIN_HEADROOM_BYTES),
        ));
        assert!(!memory_headroom_sufficient(
            Some(AUTO_SFLT_MIN_HEADROOM_BYTES - 1),
            Some(4 * AUTO_SFLT_MIN_HEADROOM_BYTES),
        ));
        assert!(!memory_headroom_sufficient(
            Some(4 * AUTO_SFLT_MIN_HEADROOM_BYTES),
            Some(AUTO_SFLT_MIN_HEADROOM_BYTES - 1),
        ));

        let cg_root = tempfile::tempdir().expect("cg tempdir");
        let parent_slice = cg_root.path().join("system.slice");
        let leaf_service = parent_slice.join("ethrex.service");
        std::fs::create_dir_all(&leaf_service).expect("mkdir nested cgroup");
        // Leaf is unlimited (`max`), parent slice has only 512 MiB remaining -> must catch parent!
        std::fs::write(leaf_service.join("memory.max"), "max\n").expect("write leaf max");
        std::fs::write(leaf_service.join("memory.current"), "1048576\n").expect("write leaf cur");
        std::fs::write(
            parent_slice.join("memory.max"),
            format!("{}\n", 4usize * 1024 * 1024 * 1024),
        )
        .expect("write parent max");
        std::fs::write(
            parent_slice.join("memory.current"),
            format!("{}\n", 4usize * 1024 * 1024 * 1024 - 512 * 1024 * 1024),
        )
        .expect("write parent cur");
        let rem = cgroup_headroom_up_to_root(
            cg_root.path(),
            "/system.slice/ethrex.service",
            "memory.max",
            "memory.current",
        );
        assert_eq!(rem, Some(512 * 1024 * 1024));
        assert!(!memory_headroom_sufficient(
            Some(8 * AUTO_SFLT_MIN_HEADROOM_BYTES),
            rem,
        ));

        // Exact pinned ethrexdb 8d96299 overflow error string must classify as overflow and apply
        // 4x cooldown (128 blocks for default 32).
        assert!(is_snapshot_delta_overflow_error(
            "storage filter: snapshot delta capacity exceeded"
        ));
        assert!(is_snapshot_delta_overflow_error(
            "snapshot delta capacity exceeded"
        ));
        assert!(!is_snapshot_delta_overflow_error(
            "storage filter build already running"
        ));
        let fence = Arc::new(PublicationFence::new());
        let coord = AutoSfltCoordinator::new(
            fence,
            AutoSfltConfig {
                enabled: true,
                budget_bytes: 64 * 1024 * 1024,
                trigger_blocks: 32,
                max_workers: 1,
            },
            false,
        );
        {
            let mut st = coord.state.lock().unwrap_or_else(|e| e.into_inner());
            let cur_gen = st.generation;
            st.triggered = true;
            st.live_commits = 32;
            let _ = coord.apply_job_outcome(&mut st, cur_gen, AUTO_SFLT_OUTCOME_OVERFLOW, true);
            assert_eq!(st.failures, 1);
            assert!(!st.triggered);
            assert_eq!(st.live_commits, 0);
            assert_eq!(st.next_trigger_blocks, 128);
            // Second failure exhausts `MAX_AUTO_SFLT_ATTEMPTS = 2` and latches terminal.
            st.triggered = true;
            let _ = coord.apply_job_outcome(&mut st, cur_gen, AUTO_SFLT_OUTCOME_OVERFLOW, true);
            assert_eq!(st.failures, MAX_AUTO_SFLT_ATTEMPTS);
            assert!(st.triggered);
        }
    }

    #[test]
    fn auto_sflt_triggers_across_live_checkpoints_persists_on_shutdown_and_reloads_exact_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
        let (accts, slot_opener, _) = sample_bulk_accounts();
        let mut parent_hash = ethrex_common::H256::from([0x11; 32]);
        let mut parent_root = backend
            .bulk_load_inline_merkle_v2(
                100,
                parent_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("bulk load");

        backend.auto_sflt.configure_for_test(
            AutoSfltConfig {
                enabled: true,
                budget_bytes: 1024 * 1024,
                trigger_blocks: 3,
                max_workers: 1,
            },
            false,
        );

        let addr_a = Address::from_slice(&[0x01; 20]);
        let acct_hash_a = ethrexdb::keccak256(addr_a.as_bytes()).0;
        let view = backend.begin_read().expect("begin_read");
        for i in 0u8..8 {
            let slot_hash = ethrexdb::keccak256(&[0xD0 + i; 32]).0;
            let val = view
                .get_flat_storage_typed(&acct_hash_a, &slot_hash)
                .expect("flat storage supported")
                .expect("read missing slot");
            assert!(val.is_none());
        }
        drop(view);
        assert!(
            backend.state_store().database().empty_sload_total_misses() > 0,
            "expected empty SLOAD misses to be tracked"
        );

        let sflt_path = default_sflt_path(&dir.path().join(ETHREXDB_STATE_FILENAME));

        // Blocks 101 and 102 (below threshold=3): must NOT trigger auto-sflt yet.
        for step in 1u64..=2 {
            let blk_num = 100 + step;
            let blk_hash = ethrex_common::H256::from([0x20 + step as u8; 32]);
            let upd = make_update(
                addr_a,
                Some(AccountInfo {
                    nonce: 10 + step,
                    balance: CommonU256::from(1000 + step),
                    code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                }),
                &[(
                    ethrex_common::H256::from([0x30 + step as u8; 32]),
                    CommonU256::from(step * 11),
                )],
                false,
            );
            let (root, _, _) = backend
                .commit_flat_v2_block(
                    blk_num - 1,
                    parent_hash,
                    parent_root,
                    blk_num,
                    blk_hash,
                    None,
                    &[upd],
                )
                .expect("commit below threshold");
            parent_hash = blk_hash;
            parent_root = root;
        }
        backend.auto_sflt.wait_for_idle_for_test();
        assert!(backend.storage_filter_stats().is_none());

        // Block 103 via streaming `EthrexDbV2Session::finish()` reaches threshold=3: must attach
        // filter in-memory WITHOUT writing `.sflt` to disk during live execution.
        let b103_hash = ethrex_common::H256::from([0x23; 32]);
        let upd103 = make_update(
            addr_a,
            Some(AccountInfo {
                nonce: 13,
                balance: CommonU256::from(1003),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[(
                ethrex_common::H256::from([0x33; 32]),
                CommonU256::from(333u64),
            )],
            false,
        );
        let mut session = backend
            .begin_inline_merkle_v2_session(102, parent_hash, parent_root, 103, b103_hash, None)
            .expect("begin v2 session");
        session.push_updates(&[upd103]);
        let (b103_root, _, _) = session.finish().expect("finish v2 session");
        backend.auto_sflt.wait_for_idle_for_test();

        let st = backend
            .storage_filter_stats()
            .expect("auto-sflt must attach in-memory L3-hot Ribbon filter after trigger_blocks");
        assert!(st.is_ribbon);
        assert_eq!(st.fingerprint_bits, DEFAULT_AUTO_SFLT_FP_BITS);
        assert!(
            !sflt_path.exists(),
            "live background build must stay in-memory and never block FCU with live disk save"
        );

        // Commit block 104 and record canonical tip in RocksDB WITHOUT manually calling
        // `checkpoint_through` so `flush_for_shutdown()` ITSELF advances durability 100 -> 104
        // and binds `.sflt` to the new durable head!
        let b104_hash = ethrex_common::H256::from([0x24; 32]);
        let live_slot_key = ethrex_common::H256::from([0x34; 32]);
        let upd104 = make_update(
            addr_a,
            Some(AccountInfo {
                nonce: 14,
                balance: CommonU256::from(1004),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[(live_slot_key, CommonU256::from(4444u64))],
            false,
        );
        let _ = backend
            .commit_flat_v2_block(103, b103_hash, b103_root, 104, b104_hash, None, &[upd104])
            .expect("commit 104");
        {
            let mut rtx = backend.history.begin_write().expect("history tx");
            rtx.put(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
                &104u64.to_le_bytes(),
            )
            .expect("put latest");
            rtx.put(
                CANONICAL_BLOCK_HASHES,
                &104u64.to_le_bytes(),
                &b104_hash.encode_to_vec(),
            )
            .expect("put canon hash");
            rtx.put(HEADERS, &b104_hash.encode_to_vec(), &[1u8])
                .expect("put header marker");
            rtx.commit().expect("commit rocks canon 104");
        }
        assert_eq!(
            backend.state_store().database().durable_head().block.number,
            100,
            "durable head must still be at pivot 100 before flush_for_shutdown"
        );

        // Graceful shutdown advances durability to 104 and binds `.sflt` to durable block 104.
        backend.flush_for_shutdown().expect("flush_for_shutdown");
        assert_eq!(
            backend.state_store().database().durable_head().block.number,
            104,
            "flush_for_shutdown itself must advance durable head to canonical tip 104"
        );
        assert!(
            sflt_path.exists(),
            "flush_for_shutdown must persist bound .sflt for final durable head"
        );
        drop(backend);

        // Cold reopen against the advanced durable head must reload `.sflt` immediately AND serve
        // exact present + absent storage values through the attached filter.
        let backend2 =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("reopen with sflt");
        let st2 = backend2
            .storage_filter_stats()
            .expect("bound .sflt must reload immediately after durable head advancement");
        assert!(st2.is_ribbon);
        assert_eq!(st2.fingerprint_bits, DEFAULT_AUTO_SFLT_FP_BITS);
        let view2 = backend2.begin_read().expect("begin_read after reopen");
        let live_slot_hash = ethrexdb::keccak256(live_slot_key.as_bytes()).0;
        let present = view2
            .get_flat_storage_typed(&acct_hash_a, &live_slot_hash)
            .expect("flat storage supported")
            .expect("read present slot");
        assert_eq!(present, Some(CommonU256::from(4444u64)));
        let absent_hash = ethrexdb::keccak256(&[0xEE; 32]).0;
        let absent = view2
            .get_flat_storage_typed(&acct_hash_a, &absent_hash)
            .expect("flat storage supported")
            .expect("read absent slot");
        assert!(absent.is_none());
    }

    #[test]
    fn auto_sflt_kill_switch_disables_background_build() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
        let (accts, slot_opener, _) = sample_bulk_accounts();
        let mut parent_hash = ethrex_common::H256::from([0x12; 32]);
        let mut parent_root = backend
            .bulk_load_inline_merkle_v2(
                100,
                parent_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("bulk load");

        let mut cfg = AutoSfltConfig::from_env_values(Some("0"), 6);
        cfg.trigger_blocks = 1;
        assert!(!cfg.enabled);
        backend.auto_sflt.configure_for_test(cfg, false);

        let addr_a = Address::from_slice(&[0x01; 20]);
        let acct_hash_a = ethrexdb::keccak256(addr_a.as_bytes()).0;
        let view = backend.begin_read().expect("begin_read");
        let slot_hash = ethrexdb::keccak256(&[0xE1; 32]).0;
        assert!(
            view.get_flat_storage_typed(&acct_hash_a, &slot_hash)
                .expect("flat storage supported")
                .expect("read missing slot")
                .is_none()
        );
        drop(view);
        assert!(backend.state_store().database().empty_sload_total_misses() > 0);

        for step in 1u64..=3 {
            let blk_num = 100 + step;
            let blk_hash = ethrex_common::H256::from([0x40 + step as u8; 32]);
            let upd = make_update(
                addr_a,
                Some(AccountInfo {
                    nonce: 20 + step,
                    balance: CommonU256::from(2000 + step),
                    code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                }),
                &[],
                false,
            );
            let (root, _, _) = backend
                .commit_flat_v2_block(
                    blk_num - 1,
                    parent_hash,
                    parent_root,
                    blk_num,
                    blk_hash,
                    None,
                    &[upd],
                )
                .expect("commit");
            parent_hash = blk_hash;
            parent_root = root;
        }
        backend.auto_sflt.wait_for_idle_for_test();
        backend.flush_for_shutdown().expect("shutdown");
        assert!(backend.storage_filter_stats().is_none());
        let sflt_path = default_sflt_path(&dir.path().join(ETHREXDB_STATE_FILENAME));
        assert!(!sflt_path.exists());
    }

    #[test]
    fn auto_sflt_deterministic_in_flight_shutdown_and_concurrent_commits_progress() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid"),
        );
        let (accts, slot_opener, _) = sample_bulk_accounts();
        let mut parent_hash = ethrex_common::H256::from([0x13; 32]);
        let mut parent_root = backend
            .bulk_load_inline_merkle_v2(
                100,
                parent_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("bulk load");

        backend.auto_sflt.configure_for_test(
            AutoSfltConfig {
                enabled: true,
                budget_bytes: 1024 * 1024,
                trigger_blocks: 1,
                max_workers: 1,
            },
            false,
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        backend
            .auto_sflt
            .set_test_hook(Some(Arc::new(AutoSfltTestHook {
                entered_tx: Mutex::new(Some(entered_tx)),
                release_rx: Mutex::new(Some(release_rx)),
                ignore_cancel_until_release: true,
            })));

        let addr_a = Address::from_slice(&[0x01; 20]);
        let acct_hash_a = ethrexdb::keccak256(addr_a.as_bytes()).0;
        let view = backend.begin_read().expect("begin_read");
        let slot_hash = ethrexdb::keccak256(&[0xE2; 32]).0;
        let _ = view
            .get_flat_storage_typed(&acct_hash_a, &slot_hash)
            .expect("flat storage supported")
            .expect("read missing slot");
        drop(view);

        // Block 101 triggers background worker; wait deterministically until worker is IN-FLIGHT.
        let b101_hash = ethrex_common::H256::from([0x51; 32]);
        let upd = make_update(
            addr_a,
            Some(AccountInfo {
                nonce: 31,
                balance: CommonU256::from(3001),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[],
            false,
        );
        let (b101_root, _, _) = backend
            .commit_flat_v2_block(100, parent_hash, parent_root, 101, b101_hash, None, &[upd])
            .expect("commit 101");
        parent_hash = b101_hash;
        parent_root = b101_root;
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("background auto-sflt worker must deterministically enter");

        // While worker is parked in-flight, concurrent commits + hybrid `flush()` MUST progress
        // under a bounded watchdog without blocking!
        let (prog_tx, prog_rx) = std::sync::mpsc::channel();
        let b_clone = Arc::clone(&backend);
        let prog_handle = std::thread::spawn(move || {
            let b102_hash = ethrex_common::H256::from([0x52; 32]);
            let upd2 = make_update(
                addr_a,
                Some(AccountInfo {
                    nonce: 32,
                    balance: CommonU256::from(3002),
                    code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                }),
                &[(
                    ethrex_common::H256::from([0x72; 32]),
                    CommonU256::from(202u64),
                )],
                false,
            );
            let (b102_root, _, _) = b_clone
                .commit_flat_v2_block(101, parent_hash, parent_root, 102, b102_hash, None, &[upd2])
                .expect("concurrent commit 102");
            b_clone.flush().expect("concurrent hybrid flush");
            prog_tx.send((b102_hash, b102_root)).expect("send progress");
        });
        let (b102_hash, b102_root) = prog_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("concurrent commit + hybrid flush blocked by in-flight auto-sflt");
        prog_handle.join().expect("progress thread joined");

        // Record canonical tip 102 in RocksDB while durable head is still 100.
        {
            let mut rtx = backend.history.begin_write().expect("history tx");
            rtx.put(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
                &102u64.to_le_bytes(),
            )
            .expect("put latest");
            rtx.put(
                CANONICAL_BLOCK_HASHES,
                &102u64.to_le_bytes(),
                &b102_hash.encode_to_vec(),
            )
            .expect("put canon hash");
            rtx.put(HEADERS, &b102_hash.encode_to_vec(), &[1u8])
                .expect("put header marker");
            rtx.commit().expect("commit rocks canon 102");
        }
        assert_eq!(
            backend.state_store().database().durable_head().block.number,
            100
        );

        // Now invoke `flush_for_shutdown()` on a separate thread while the worker is parked on a
        // CANCELLATION-RESISTANT barrier (`ignore_cancel_until_release = true`). This proves
        // deterministically that:
        //   (a) lock-free `signal_shutdown()` sets `cancel` immediately, AND
        //   (b) `flush_or_checkpoint_canonical()` advances durable head to 102 BEFORE
        //       `join_after_shutdown()` waits for the stalled worker!
        let (shut_tx, shut_rx) = std::sync::mpsc::channel();
        let b_shut = Arc::clone(&backend);
        let shut_handle = std::thread::spawn(move || {
            b_shut.flush_for_shutdown().expect("flush_for_shutdown");
            shut_tx.send(()).expect("send shutdown done");
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while backend.state_store().database().durable_head().block.number < 102 {
            assert!(
                std::time::Instant::now() < deadline,
                "flush_for_shutdown failed to advance durable head to 102 while worker was parked"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Durable head reached 102 WHILE worker is still stalled (shutdown has not returned yet)!
        assert!(
            backend.auto_sflt.shutting_down.load(Ordering::Acquire),
            "signal_shutdown must have set shutting_down"
        );
        assert!(
            matches!(
                shut_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "worker barrier should still be parked before release_tx"
        );
        // Release the parked worker and confirm clean teardown under external watchdog.
        release_tx.send(()).expect("release parked worker");
        shut_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("flush_for_shutdown stalled after releasing parked worker");
        shut_handle.join().expect("shutdown thread joined");

        // Subsequent commits after shutdown must never spawn a new job.
        let b103_hash = ethrex_common::H256::from([0x53; 32]);
        let upd3 = make_update(
            addr_a,
            Some(AccountInfo {
                nonce: 33,
                balance: CommonU256::from(3003),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[],
            false,
        );
        let _ = backend
            .commit_flat_v2_block(102, b102_hash, b102_root, 103, b103_hash, None, &[upd3])
            .expect("commit 103");
        assert!(
            backend
                .auto_sflt
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .job
                .is_none(),
            "no auto-sflt job may spawn after flush_for_shutdown"
        );
    }

    #[test]
    fn auto_sflt_retired_generation_isolation_and_cancellation_retry_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
        let (accts, slot_opener, _) = sample_bulk_accounts();
        let mut parent_hash = ethrex_common::H256::from([0x15; 32]);
        let mut parent_root = backend
            .bulk_load_inline_merkle_v2(
                100,
                parent_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("bulk load");

        backend.auto_sflt.configure_for_test(
            AutoSfltConfig {
                enabled: true,
                budget_bytes: 1024 * 1024,
                trigger_blocks: 1,
                max_workers: 1,
            },
            false,
        );

        let addr_a = Address::from_slice(&[0x01; 20]);
        let acct_hash_a = ethrexdb::keccak256(addr_a.as_bytes()).0;
        let view = backend.begin_read().expect("begin_read");
        let slot_hash = ethrexdb::keccak256(&[0xE9; 32]).0;
        let _ = view
            .get_flat_storage_typed(&acct_hash_a, &slot_hash)
            .expect("flat storage supported")
            .expect("read missing slot");
        drop(view);

        // 1. Cancellation retry cap: cancel an in-flight job `MAX_AUTO_SFLT_CANCELLATIONS` times
        //    via `pause_and_join()`, and verify further commits no longer launch unbounded scans.
        for cancel_round in 0..MAX_AUTO_SFLT_CANCELLATIONS {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (_release_tx, release_rx) = std::sync::mpsc::channel();
            backend
                .auto_sflt
                .set_test_hook(Some(Arc::new(AutoSfltTestHook {
                    entered_tx: Mutex::new(Some(entered_tx)),
                    release_rx: Mutex::new(Some(release_rx)),
                    ignore_cancel_until_release: false,
                })));
            let blk_num = 101 + cancel_round as u64;
            let blk_hash = ethrex_common::H256::from([0x80 + cancel_round as u8; 32]);
            let upd = make_update(
                addr_a,
                Some(AccountInfo {
                    nonce: 50 + cancel_round as u64,
                    balance: CommonU256::from(5000 + cancel_round as u64),
                    code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                }),
                &[],
                false,
            );
            let (root, _, _) = backend
                .commit_flat_v2_block(
                    blk_num - 1,
                    parent_hash,
                    parent_root,
                    blk_num,
                    blk_hash,
                    None,
                    &[upd],
                )
                .expect("commit triggering cancellable build");
            parent_hash = blk_hash;
            parent_root = root;
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("worker must enter before pause_and_join");
            let pause = backend.auto_sflt.pause_and_join();
            drop(pause);
        }
        // After reaching `MAX_AUTO_SFLT_CANCELLATIONS`, subsequent commits must NOT spawn again.
        backend.auto_sflt.set_test_hook(None);
        let blk_num = 101 + MAX_AUTO_SFLT_CANCELLATIONS as u64;
        let blk_hash = ethrex_common::H256::from([0x8F; 32]);
        let upd = make_update(
            addr_a,
            Some(AccountInfo {
                nonce: 99,
                balance: CommonU256::from(9999),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[],
            false,
        );
        let _ = backend
            .commit_flat_v2_block(
                blk_num - 1,
                parent_hash,
                parent_root,
                blk_num,
                blk_hash,
                None,
                &[upd],
            )
            .expect("post-cap commit");
        assert!(
            backend
                .auto_sflt
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .job
                .is_none(),
            "cancellation retry cap must prevent unbounded rescan loops"
        );

        // 2. Retired-generation isolation: bump generation cleanly via a pivot swap, then invoke
        //    `on_live_commit` with the OLD store & OLD generation -> must NOT touch the new
        //    generation's counters or flags!
        let old_store = backend.state_store();
        let old_gen = backend.pub_fence.current_generation();
        let _ = old_store
            .database()
            .build_storage_filter_l3_hot_from_snapshot(
                1024 * 1024,
                DEFAULT_AUTO_SFLT_FP_BITS,
                1,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("attach filter on old_store");
        assert!(old_store.database().storage_filter_stats().is_some());

        let new_pivot_hash = ethrex_common::H256::from([0x99; 32]);
        let _ = backend
            .bulk_load_inline_merkle_v2(
                200,
                new_pivot_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("pivot to new generation");
        let new_gen = backend.pub_fence.current_generation();
        assert_ne!(old_gen, new_gen);

        // Late retired-generation callback with a filter-attached `old_store` must be ignored.
        backend.auto_sflt.on_live_commit(&old_store, old_gen);
        let st = backend
            .auto_sflt
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(st.generation, new_gen);
        assert_eq!(st.live_commits, 0);
        assert!(!st.completed);
        assert!(!st.triggered);
        assert_eq!(st.cancellations, 0);
    }

    #[test]
    fn ira_cold_admission_policy_matches_io_mode_and_cpu_tier() {
        // Direct io_uring always tracks cold cache misses regardless of CPU count.
        assert!(ira_cold_admission_eligible_for(
            EthrexDbIoMode::UringDirect,
            6
        ));
        assert!(ira_cold_admission_eligible_for(
            EthrexDbIoMode::UringDirect,
            16
        ));
        // Buffered io_uring enables adaptive cold admission on constrained-CPU nodes (<= 8 fast
        // CPUs, e.g. 6c SIGMA) and keeps it off on wide nodes (> 8 fast CPUs, e.g. 16c UTILITY).
        assert!(ira_cold_admission_eligible_for(
            EthrexDbIoMode::AutoUringBuffered,
            6
        ));
        assert!(ira_cold_admission_eligible_for(
            EthrexDbIoMode::UringBufferedExplicit,
            8
        ));
        assert!(!ira_cold_admission_eligible_for(
            EthrexDbIoMode::AutoUringBuffered,
            16
        ));
        assert!(!ira_cold_admission_eligible_for(
            EthrexDbIoMode::UringBufferedExplicit,
            12
        ));
        // POSIX lacks io_uring batching and never activates IRA cold admission.
        assert!(!ira_cold_admission_eligible_for(EthrexDbIoMode::Posix, 6));
        assert!(!ira_cold_admission_eligible_for(EthrexDbIoMode::Posix, 16));

        // Direct io_uring relies solely on S3-FIFO misses >= 128.
        assert!(!next_ira_cold_recommended(
            EthrexDbIoMode::UringDirect,
            16,
            false,
            127,
            0,
            0
        ));
        assert!(next_ira_cold_recommended(
            EthrexDbIoMode::UringDirect,
            16,
            false,
            128,
            0,
            0
        ));

        // Constrained-CPU buffered io_uring (SIGMA 6c): warm OS page cache never enters;
        // cold NVMe enters on >= 64 weighted slow point reads and stays on via hysteresis
        // (>= 32 slow point reads or >= 8 ms IRA prep I/O), turning back off when warm.
        assert!(!next_ira_cold_recommended(
            EthrexDbIoMode::AutoUringBuffered,
            6,
            false,
            2000,
            0,
            0
        ));
        assert!(!next_ira_cold_recommended(
            EthrexDbIoMode::AutoUringBuffered,
            6,
            false,
            2000,
            56,
            0
        ));
        assert!(next_ira_cold_recommended(
            EthrexDbIoMode::AutoUringBuffered,
            6,
            false,
            200,
            64,
            0
        ));
        assert!(next_ira_cold_recommended(
            EthrexDbIoMode::AutoUringBuffered,
            6,
            true,
            200,
            0,
            10_000
        ));
        assert!(!next_ira_cold_recommended(
            EthrexDbIoMode::AutoUringBuffered,
            6,
            true,
            200,
            16,
            4_400
        ));
    }

    /// Minimal pure-Rust non-RocksDB `ChainHistoryStore` wrapper around `InMemoryBackend`
    /// that records lifecycle hook invocations (`sync_wal`, `drop_obsolete_cfs`, `flush`)
    /// and supports injecting a `sync_wal` failure to verify barrier ordering.
    #[derive(Debug)]
    struct SidecarTableCounters {
        account_code_metadata_reads: AtomicU64,
        account_code_metadata_writes: AtomicU64,
        state_history_ops: AtomicU64,
        write_batch_commits: AtomicU64,
    }

    impl SidecarTableCounters {
        fn new() -> Self {
            Self {
                account_code_metadata_reads: AtomicU64::new(0),
                account_code_metadata_writes: AtomicU64::new(0),
                state_history_ops: AtomicU64::new(0),
                write_batch_commits: AtomicU64::new(0),
            }
        }

        fn record_read(&self, table: &'static str) {
            if table == ACCOUNT_CODE_METADATA {
                self.account_code_metadata_reads
                    .fetch_add(1, Ordering::SeqCst);
            } else if table == crate::api::tables::STATE_HISTORY {
                self.state_history_ops.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn record_write(&self, table: &'static str) {
            if table == ACCOUNT_CODE_METADATA {
                self.account_code_metadata_writes
                    .fetch_add(1, Ordering::SeqCst);
            } else if table == crate::api::tables::STATE_HISTORY {
                self.state_history_ops.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct CountingReadView {
        inner: Arc<dyn StorageReadView>,
        counters: Arc<SidecarTableCounters>,
    }

    impl StorageReadView for CountingReadView {
        fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            self.counters.record_read(table);
            self.inner.get(table, key)
        }

        fn get_pinned_with(
            &self,
            table: &'static str,
            key: &[u8],
            f: &mut dyn FnMut(&[u8]),
        ) -> Result<bool, StoreError> {
            self.counters.record_read(table);
            self.inner.get_pinned_with(table, key, f)
        }

        fn get_pinned_no_cache_with(
            &self,
            table: &'static str,
            key: &[u8],
            f: &mut dyn FnMut(&[u8]),
        ) -> Result<bool, StoreError> {
            self.counters.record_read(table);
            self.inner.get_pinned_no_cache_with(table, key, f)
        }

        fn multi_get(
            &self,
            table: &'static str,
            keys: &[&[u8]],
        ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
            self.counters.record_read(table);
            self.inner.multi_get(table, keys)
        }

        fn multi_get_pinned_with(
            &self,
            table: &'static str,
            keys: &[&[u8]],
            f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
        ) {
            self.counters.record_read(table);
            self.inner.multi_get_pinned_with(table, keys, f);
        }

        fn prefix_iterator(
            &self,
            table: &'static str,
            prefix: &[u8],
        ) -> Result<Box<dyn Iterator<Item = crate::api::PrefixResult> + '_>, StoreError> {
            self.counters.record_read(table);
            self.inner.prefix_iterator(table, prefix)
        }

        fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            self.counters.record_read(table);
            self.inner.first_key(table)
        }

        fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            self.counters.record_read(table);
            self.inner.last_key(table)
        }
    }

    struct CountingWriteBatch {
        inner: Box<dyn StorageWriteBatch + 'static>,
        counters: Arc<SidecarTableCounters>,
    }

    impl StorageWriteBatch for CountingWriteBatch {
        fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
            self.counters.record_write(table);
            self.inner.put(table, key, value)
        }

        fn put_batch(
            &mut self,
            table: &'static str,
            batch: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), StoreError> {
            self.counters.record_write(table);
            self.inner.put_batch(table, batch)
        }

        fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
            self.counters.record_write(table);
            self.inner.delete(table, key)
        }

        fn delete_range(
            &mut self,
            table: &'static str,
            start: &[u8],
            end: &[u8],
        ) -> Result<(), StoreError> {
            self.counters.record_write(table);
            self.inner.delete_range(table, start, end)
        }

        fn merge(
            &mut self,
            table: &'static str,
            key: &[u8],
            operand: &[u8],
        ) -> Result<(), StoreError> {
            self.counters.record_write(table);
            self.inner.merge(table, key, operand)
        }

        fn commit(&mut self) -> Result<(), StoreError> {
            self.counters
                .write_batch_commits
                .fetch_add(1, Ordering::SeqCst);
            self.inner.commit()
        }
    }

    #[derive(Debug)]
    struct RecordingInMemoryChainHistory {
        inner: crate::backend::in_memory::InMemoryBackend,
        sync_wal_calls: AtomicU64,
        fail_next_sync_wal: AtomicBool,
        drop_obsolete_cfs_calls: AtomicU64,
        flush_calls: AtomicU64,
        table_counters: Arc<SidecarTableCounters>,
    }

    impl RecordingInMemoryChainHistory {
        fn new() -> Self {
            Self {
                inner: crate::backend::in_memory::InMemoryBackend::open()
                    .expect("open in-memory backend"),
                sync_wal_calls: AtomicU64::new(0),
                fail_next_sync_wal: AtomicBool::new(false),
                drop_obsolete_cfs_calls: AtomicU64::new(0),
                flush_calls: AtomicU64::new(0),
                table_counters: Arc::new(SidecarTableCounters::new()),
            }
        }
    }

    impl StorageBackend for RecordingInMemoryChainHistory {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.table_counters.record_write(table);
            self.inner.clear_table(table)
        }

        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            Ok(Arc::new(CountingReadView {
                inner: self.inner.begin_read()?,
                counters: Arc::clone(&self.table_counters),
            }))
        }

        fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            Ok(Arc::new(CountingReadView {
                inner: self.inner.begin_snapshot_read()?,
                counters: Arc::clone(&self.table_counters),
            }))
        }

        fn get_pinned_with(
            &self,
            table: &'static str,
            key: &[u8],
            f: &mut dyn FnMut(&[u8]),
        ) -> Result<bool, StoreError> {
            self.table_counters.record_read(table);
            self.inner.get_pinned_with(table, key, f)
        }

        fn get_pinned_no_cache_with(
            &self,
            table: &'static str,
            key: &[u8],
            f: &mut dyn FnMut(&[u8]),
        ) -> Result<bool, StoreError> {
            self.table_counters.record_read(table);
            self.inner.get_pinned_no_cache_with(table, key, f)
        }

        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
            Ok(Box::new(CountingWriteBatch {
                inner: self.inner.begin_write()?,
                counters: Arc::clone(&self.table_counters),
            }))
        }

        fn begin_locked(
            &self,
            table_name: &'static str,
        ) -> Result<Box<dyn crate::api::StorageLockedView + 'static>, StoreError> {
            self.inner.begin_locked(table_name)
        }

        fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }

        fn flush(&self) -> Result<(), StoreError> {
            self.flush_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.flush()
        }

        fn sync_wal(&self) -> Result<(), StoreError> {
            self.sync_wal_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_next_sync_wal.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Custom("injected sync_wal failure".to_string()));
            }
            Ok(())
        }
    }

    impl ChainHistoryStore for RecordingInMemoryChainHistory {
        fn open_archival_sidecar(
            _dir: &Path,
            _block_cache_size: usize,
        ) -> Result<Self, StoreError> {
            Ok(Self::new())
        }

        fn drop_obsolete_cfs(&self, _dir: &Path) {
            self.drop_obsolete_cfs_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn rebind_checkpoint_metadata(
            _checkpoint_dir: &Path,
            _table: &'static str,
            _key: &[u8],
            _value: &[u8],
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn read_metadata_value_readonly(
            _datadir: &Path,
            _table: &'static str,
            _key: &[u8],
        ) -> Result<Option<Vec<u8>>, StoreError> {
            Ok(None)
        }
    }

    #[test]
    fn ethrexdb_hybrid_runs_end_to_end_with_pure_rust_non_rocksdb_chain_history_store() {
        use ethrex_common::types::{AccountInfo, AccountUpdate, BlockHeader};
        use ethrex_common::{Address, Bytes, H256 as CommonH256, U256 as CommonU256};

        // 1. Guard: if a sidecar contains legacy `ACCOUNT_TRIE_NODES` root data while
        //    `ethrexdb.dat` is absent, `has_legacy_state_trie` must refuse hybrid open.
        let legacy_dir = tempfile::tempdir().expect("legacy tempdir");
        let legacy_history = Arc::new(RecordingInMemoryChainHistory::new());
        {
            let mut tx = legacy_history.begin_write().expect("legacy begin_write");
            tx.put(ACCOUNT_TRIE_NODES, &[], b"legacy-root-node")
                .expect("seed legacy trie root");
            tx.commit().expect("commit legacy trie root");
        }
        let err = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
            legacy_dir.path(),
            Arc::clone(&legacy_history),
            0,
            Some("1".to_string()),
            None,
            &crate::store::EthrexDbConfig::default(),
        )
        .expect_err("unmigrated legacy state trie must fail closed on open");
        assert!(
            err.to_string()
                .contains("refusing to open existing RocksDB state datadir"),
            "unexpected error: {err}"
        );

        // 2. Fresh pure-Rust non-RocksDB hybrid startup (zero RocksDB files in datadir!).
        let dir = tempfile::tempdir().expect("pure-rust hybrid tempdir");
        let history = Arc::new(RecordingInMemoryChainHistory::new());
        let backend = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
            dir.path(),
            Arc::clone(&history),
            0,
            Some("1".to_string()),
            None,
            &crate::store::EthrexDbConfig::default(),
        )
        .expect("open pure-Rust hybrid backend");

        assert!(
            !dir.path().join("CURRENT").exists(),
            "pure-Rust ChainHistoryStore must not create RocksDB files"
        );
        assert_eq!(
            backend
                .history_store()
                .drop_obsolete_cfs_calls
                .load(Ordering::SeqCst),
            1,
            "open_with_history must invoke drop_obsolete_cfs once"
        );

        // 3. Commit two live EthrexDB v6 blocks + sidecar canonical headers & CodeSlab bytecode.
        let genesis_root = backend
            .inline_merkle_v2_head_root()
            .expect("genesis head root");
        let addr_a = Address::from_low_u64_be(0xA1);
        let slot_1 = CommonH256::from_low_u64_be(1);
        let code = Bytes::from_static(b"\x60\x42\x60\x00\x52\x60\x20\x60\x00\xf3");
        let code_hash = ethrex_common::utils::keccak(&code);

        let mut storage_b1 = ethrex_common::seeded_hash::SeededHashMap::default();
        storage_b1.insert(slot_1, CommonU256::from(77));
        let upd_b1 = AccountUpdate {
            address: addr_a,
            removed: false,
            info: Some(AccountInfo {
                nonce: 1,
                balance: CommonU256::from(1_000),
                code_hash,
            }),
            code: None,
            added_storage: storage_b1,
            removed_storage: false,
        };
        let b1_hash = CommonH256::from([0x11; 32]);
        let (b1_root, _, _) = backend
            .commit_flat_v2_block(
                0,
                CommonH256::zero(),
                genesis_root,
                1,
                b1_hash,
                None,
                &[upd_b1],
            )
            .expect("commit block 1");

        // Persist canonical header + latest pointer in ChainHistoryStore AND bytecode in CodeSlab.
        let hdr_b1 = BlockHeader {
            number: 1,
            state_root: b1_root,
            ..Default::default()
        };
        {
            let mut tx = backend.begin_write().expect("begin_write b1");
            tx.put(HEADERS, &b1_hash.encode_to_vec(), &hdr_b1.encode_to_vec())
                .expect("put header b1");
            tx.put(
                CANONICAL_BLOCK_HASHES,
                &1u64.to_le_bytes(),
                &b1_hash.encode_to_vec(),
            )
            .expect("put canonical b1");
            tx.put(
                CHAIN_DATA,
                &crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber),
                &1u64.to_le_bytes(),
            )
            .expect("put latest b1");
            tx.put(ACCOUNT_CODES, code_hash.as_bytes(), &code.encode_to_vec())
                .expect("put bytecode into CodeSlab");
            tx.commit().expect("commit b1 sidecar + code");
        }

        // Verify CodeSlab bytecode read AND sidecar header read round-trip cleanly.
        let got_code = backend
            .get_raw_code_typed(code_hash.as_fixed_bytes())
            .expect("typed code read supported")
            .expect("code read ok")
            .expect("code present in CodeSlab");
        assert_eq!(got_code, code);
        let got_hdr = backend
            .begin_read()
            .expect("begin_read")
            .get(HEADERS, &b1_hash.encode_to_vec())
            .expect("get header")
            .expect("header present in ChainHistoryStore");
        assert_eq!(got_hdr, hdr_b1.encode_to_vec());

        // 4. Commit block 2, then test reorg rollback back to block 1.
        let mut storage_b2 = ethrex_common::seeded_hash::SeededHashMap::default();
        storage_b2.insert(slot_1, CommonU256::from(99));
        let upd_b2 = AccountUpdate {
            address: addr_a,
            removed: false,
            info: Some(AccountInfo {
                nonce: 2,
                balance: CommonU256::from(2_000),
                code_hash,
            }),
            code: None,
            added_storage: storage_b2,
            removed_storage: false,
        };
        let b2_hash = CommonH256::from([0x22; 32]);
        let (b2_root, _, _) = backend
            .commit_flat_v2_block(1, b1_hash, b1_root, 2, b2_hash, None, &[upd_b2])
            .expect("commit block 2");
        assert_ne!(b2_root, b1_root);
        assert_eq!(
            backend
                .inline_merkle_v2_head_root()
                .expect("head root at b2"),
            b2_root
        );

        backend
            .rollback_inline_merkle_v2_to_block(1, b1_hash, b1_root)
            .expect("rollback to block 1");
        assert_eq!(
            backend
                .inline_merkle_v2_head_root()
                .expect("head root after rollback"),
            b1_root
        );

        // 5a. Explicit inline-Merkle checkpoint must invoke `sync_wal` STRICTLY BEFORE
        //     advancing EthrexDB's durable base: injecting a `sync_wal` failure must leave
        //     `durable_head` unchanged at genesis (block 0).
        let durable_before = backend.inline_merkle_v2_durable_head_block();
        assert_eq!(durable_before.map(|(n, _, _)| n), Some(0));
        history.fail_next_sync_wal.store(true, Ordering::SeqCst);
        let err = backend
            .checkpoint_inline_merkle_v2_through(b1_hash)
            .expect_err("sync_wal failure must abort checkpoint before advancing durable base");
        assert!(err.to_string().contains("injected sync_wal failure"));
        assert_eq!(
            backend.inline_merkle_v2_durable_head_block(),
            durable_before,
            "durable head must NOT advance when ChainHistoryStore::sync_wal fails"
        );

        // Retry with healthy `sync_wal`: must invoke `sync_wal` (not full `flush`) and
        // advance `durable_head` to block 1.
        let sync_before = history.sync_wal_calls.load(Ordering::SeqCst);
        let flush_before_ckpt = history.flush_calls.load(Ordering::SeqCst);
        backend
            .checkpoint_inline_merkle_v2_through(b1_hash)
            .expect("checkpoint_inline_merkle_v2_through b1");
        assert!(
            history.sync_wal_calls.load(Ordering::SeqCst) > sync_before,
            "checkpoint_inline_merkle_v2_through must invoke ChainHistoryStore::sync_wal before advancing durable base"
        );
        assert_eq!(
            history.flush_calls.load(Ordering::SeqCst),
            flush_before_ckpt,
            "checkpoint_inline_merkle_v2_through should use sync_wal barrier rather than full flush"
        );
        assert_eq!(
            backend.inline_merkle_v2_durable_head_block(),
            Some((1, b1_hash, b1_root)),
            "explicit checkpoint must advance EthrexDB durable head to block 1"
        );

        // 5b. Graceful shutdown flush must invoke full `flush` on `ChainHistoryStore`.
        let flush_before_shutdown = history.flush_calls.load(Ordering::SeqCst);
        backend.flush_for_shutdown().expect("flush_for_shutdown");
        assert!(
            history.flush_calls.load(Ordering::SeqCst) > flush_before_shutdown,
            "flush_for_shutdown must flush ChainHistoryStore"
        );

        // 6. Clean cold reopen reusing the same pure-Rust `ChainHistoryStore` instance.
        drop(backend);
        let reopened = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
            dir.path(),
            Arc::clone(&history),
            0,
            Some("1".to_string()),
            None,
            &crate::store::EthrexDbConfig::default(),
        )
        .expect("reopen pure-Rust hybrid backend");
        assert_eq!(
            reopened
                .inline_merkle_v2_head_root()
                .expect("reopened head root"),
            b1_root
        );
        let reopened_code = reopened
            .get_raw_code_typed(code_hash.as_fixed_bytes())
            .expect("typed code read supported")
            .expect("code read ok")
            .expect("code persists in CodeSlab across reopen");
        assert_eq!(reopened_code, code);
    }

    #[test]
    fn pure_rust_ethrexdb_backend_end_to_end_live_blocks_codeslab_reorg_checkpoint_and_reopen_without_rocksdb()
     {
        use crate::api::tables::{
            ACCOUNT_CODE_METADATA, BODIES, EXECUTION_WITNESSES, RECEIPTS_V2, TRANSACTION_LOCATIONS,
        };
        use crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR;
        use ethrex_common::types::{AccountInfo, AccountUpdate, BlockHeader};
        use ethrex_common::{Address, Bytes, H256 as CommonH256, U256 as CommonU256};

        fn assert_no_rocksdb_files(dir: &Path) {
            for entry in std::fs::read_dir(dir).expect("read_dir") {
                let name = entry.expect("entry").file_name();
                let name = name.to_string_lossy();
                assert!(
                    name != "CURRENT"
                        && !name.starts_with("MANIFEST-")
                        && !name.ends_with(".sst")
                        && !name.ends_with(".ldb"),
                    "unexpected RocksDB artifact '{name}' in pure-Rust datadir {}",
                    dir.display()
                );
            }
        }

        let dir = tempfile::tempdir().expect("pure-rust tempdir");
        let ckpt_dir = tempfile::tempdir().expect("pure-rust checkpoint tempdir");

        let backend = EthrexDbPureRustBackend::open_with_history_and_code_slab_env(
            dir.path(),
            8 * 1024 * 1024,
            None,
            None,
            &crate::store::EthrexDbConfig::default(),
        )
        .expect("open EthrexDbPureRustBackend");
        assert!(
            backend.code_slab_enabled,
            "EthrexDbPureRustBackend must default CodeSlab ON for genuinely fresh datadirs"
        );
        // Verify P1-09: an explicitly disabled pure-Rust datadir preserves disabled CodeSlab on
        // reopen when `ETHREXDB_CODE_SLAB` is unset.
        {
            let disabled_dir = tempfile::tempdir().expect("disabled tempdir");
            let disabled_backend = EthrexDbPureRustBackend::open_with_history_and_code_slab_env(
                disabled_dir.path(),
                8 * 1024 * 1024,
                Some("0".to_string()),
                None,
                &crate::store::EthrexDbConfig::default(),
            )
            .expect("open disabled pure-Rust backend");
            assert!(!disabled_backend.code_slab_enabled);
            drop(disabled_backend);

            let reopened_disabled = EthrexDbPureRustBackend::open_with_history_and_code_slab_env(
                disabled_dir.path(),
                8 * 1024 * 1024,
                None,
                None,
                &crate::store::EthrexDbConfig::default(),
            )
            .expect("reopen disabled pure-Rust backend");
            assert!(
                !reopened_disabled.code_slab_enabled,
                "reopening an existing CodeSlab-disabled datadir without env must keep CodeSlab disabled"
            );
        }
        assert!(dir.path().join(CHAIN_HISTORY_SUBDIR).is_dir());
        assert_no_rocksdb_files(dir.path());

        let genesis_root = backend
            .inline_merkle_v2_head_root()
            .expect("genesis head root");
        let addr = Address::from_low_u64_be(0xBEEF);
        let slot = CommonH256::from_low_u64_be(42);
        let code = Bytes::from_static(b"\x60\x80\x60\x40\x52\x60\x01\x60\x00\x55\x00");
        let code_hash = ethrex_common::utils::keccak(&code);
        let tx_hash = CommonH256::from([0xCC; 32]);

        // Block 1: deploy account + storage + bytecode + receipts + tx_location + witness.
        let mut s1 = ethrex_common::seeded_hash::SeededHashMap::default();
        s1.insert(slot, CommonU256::from(111));
        let u1 = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 1,
                balance: CommonU256::from(10_000),
                code_hash,
            }),
            code: None,
            added_storage: s1,
            removed_storage: false,
        };
        let b1_hash = CommonH256::from([0x11; 32]);
        let (b1_root, _, _) = backend
            .commit_flat_v2_block(0, CommonH256::zero(), genesis_root, 1, b1_hash, None, &[u1])
            .expect("commit block 1");
        let hdr_b1 = BlockHeader {
            number: 1,
            state_root: b1_root,
            ..Default::default()
        };
        {
            let mut tx = backend.begin_write().expect("b1 sidecar write");
            tx.put(HEADERS, &b1_hash.encode_to_vec(), &hdr_b1.encode_to_vec())
                .expect("put header b1");
            tx.put(BODIES, &b1_hash.encode_to_vec(), &vec![0xB1u8; 512])
                .expect("put body b1");
            let mut rkey = Vec::with_capacity(40);
            rkey.extend_from_slice(b1_hash.as_bytes());
            rkey.extend_from_slice(&0u64.to_be_bytes());
            tx.put(RECEIPTS_V2, &rkey, &vec![0xE1u8; 256])
                .expect("put receipt b1");
            tx.put(
                CANONICAL_BLOCK_HASHES,
                &1u64.to_le_bytes(),
                &b1_hash.encode_to_vec(),
            )
            .expect("put canonical b1");
            tx.put(
                CHAIN_DATA,
                &crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber),
                &1u64.to_le_bytes(),
            )
            .expect("put latest b1");
            tx.merge(
                TRANSACTION_LOCATIONS,
                tx_hash.as_bytes(),
                &vec![(1u64, b1_hash, 0u64)].encode_to_vec(),
            )
            .expect("merge tx_loc b1");
            let mut wkey = Vec::with_capacity(40);
            wkey.extend_from_slice(&1u64.to_be_bytes());
            wkey.extend_from_slice(b1_hash.as_bytes());
            tx.put(EXECUTION_WITNESSES, &wkey, &vec![0x71u8; 300])
                .expect("put witness b1");
            tx.put(ACCOUNT_CODES, code_hash.as_bytes(), &code.encode_to_vec())
                .expect("put bytecode");
            tx.put(
                ACCOUNT_CODE_METADATA,
                code_hash.as_bytes(),
                &(code.len() as u64).to_be_bytes(),
            )
            .expect("put code metadata");
            tx.commit().expect("commit b1");
        }

        // Verify CodeSlab serves bytecode & synthesized metadata WITHOUT writing metadata to sidecar.
        assert_eq!(
            backend
                .history_store()
                .begin_read()
                .expect("history read")
                .get(ACCOUNT_CODE_METADATA, code_hash.as_bytes())
                .expect("history meta"),
            None,
            "CodeSlab active path must not duplicate ACCOUNT_CODE_METADATA into sidecar"
        );
        let got_meta = backend
            .begin_read()
            .expect("hybrid read")
            .get(ACCOUNT_CODE_METADATA, code_hash.as_bytes())
            .expect("hybrid meta")
            .expect("synthesized meta present");
        assert_eq!(got_meta, (code.len() as u64).to_be_bytes().to_vec());

        // Block 2a (then reorged to Block 2b with same tx_hash merged across forks!).
        let mut s2a = ethrex_common::seeded_hash::SeededHashMap::default();
        s2a.insert(slot, CommonU256::from(222));
        let u2a = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 2,
                balance: CommonU256::from(20_000),
                code_hash,
            }),
            code: None,
            added_storage: s2a,
            removed_storage: false,
        };
        let b2a_hash = CommonH256::from([0x2A; 32]);
        let (b2a_root, _, _) = backend
            .commit_flat_v2_block(1, b1_hash, b1_root, 2, b2a_hash, None, &[u2a])
            .expect("commit block 2a");
        {
            let mut tx = backend.begin_write().expect("b2a merge");
            tx.merge(
                TRANSACTION_LOCATIONS,
                tx_hash.as_bytes(),
                &vec![(2u64, b2a_hash, 0u64)].encode_to_vec(),
            )
            .expect("merge tx_loc b2a");
            tx.commit().expect("commit b2a");
        }
        assert_ne!(b2a_root, b1_root);

        // Rollback 2a -> 1, commit alternate fork 2b.
        backend
            .rollback_inline_merkle_v2_to_block(1, b1_hash, b1_root)
            .expect("rollback to b1");
        let mut s2b = ethrex_common::seeded_hash::SeededHashMap::default();
        s2b.insert(slot, CommonU256::from(333));
        let u2b = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 2,
                balance: CommonU256::from(30_000),
                code_hash,
            }),
            code: None,
            added_storage: s2b,
            removed_storage: false,
        };
        let b2b_hash = CommonH256::from([0x2B; 32]);
        let (b2b_root, _, _) = backend
            .commit_flat_v2_block(1, b1_hash, b1_root, 2, b2b_hash, None, &[u2b])
            .expect("commit block 2b");
        assert_ne!(b2b_root, b2a_root);
        let hdr_b2b = BlockHeader {
            number: 2,
            state_root: b2b_root,
            ..Default::default()
        };
        {
            let mut tx = backend.begin_write().expect("b2b sidecar");
            tx.put(HEADERS, &b2b_hash.encode_to_vec(), &hdr_b2b.encode_to_vec())
                .expect("put hdr 2b");
            tx.put(
                CANONICAL_BLOCK_HASHES,
                &2u64.to_le_bytes(),
                &b2b_hash.encode_to_vec(),
            )
            .expect("put canonical 2b");
            tx.put(
                CHAIN_DATA,
                &crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber),
                &2u64.to_le_bytes(),
            )
            .expect("put latest 2b");
            tx.merge(
                TRANSACTION_LOCATIONS,
                tx_hash.as_bytes(),
                &vec![(2u64, b2b_hash, 1u64)].encode_to_vec(),
            )
            .expect("merge tx_loc 2b");
            tx.commit().expect("commit 2b");
        }

        // Advance durable head (`sync_wal` barrier + `checkpoint_through`) and create checkpoint.
        backend
            .checkpoint_inline_merkle_v2_through(b2b_hash)
            .expect("checkpoint_through b2b");
        assert_eq!(
            backend.inline_merkle_v2_durable_head_block(),
            Some((2, b2b_hash, b2b_root))
        );
        let ckpt_path = ckpt_dir.path().join("ckpt_e2e");
        backend
            .create_checkpoint(&ckpt_path)
            .expect("create_checkpoint");
        backend.flush_for_shutdown().expect("flush_for_shutdown");
        drop(backend);

        assert_no_rocksdb_files(dir.path());
        assert_no_rocksdb_files(&ckpt_path);

        // Cold reopen BOTH live datadir and self-contained checkpoint verifying full state + history!
        let expected_tx_locs = vec![
            (1u64, b1_hash, 0u64),
            (2u64, b2a_hash, 0u64),
            (2u64, b2b_hash, 1u64),
        ]
        .encode_to_vec();
        for reopen_path in [dir.path(), ckpt_path.as_path()] {
            let reopened = EthrexDbPureRustBackend::open_with_history_and_code_slab_env(
                reopen_path,
                8 * 1024 * 1024,
                None,
                None,
                &crate::store::EthrexDbConfig::default(),
            )
            .expect("cold reopen EthrexDbPureRustBackend");
            assert_eq!(
                reopened
                    .inline_merkle_v2_head_root()
                    .expect("reopened head root"),
                b2b_root
            );
            assert_eq!(
                reopened
                    .get_raw_code_typed(code_hash.as_fixed_bytes())
                    .expect("typed code")
                    .expect("ok"),
                Some(code.clone())
            );
            let view = reopened.begin_read().expect("reopened read");
            assert_eq!(
                view.get(HEADERS, &b2b_hash.encode_to_vec())
                    .expect("hdr 2b"),
                Some(hdr_b2b.encode_to_vec())
            );
            assert_eq!(
                view.get(BODIES, &b1_hash.encode_to_vec()).expect("body b1"),
                Some(vec![0xB1u8; 512])
            );
            assert_eq!(
                view.get(TRANSACTION_LOCATIONS, tx_hash.as_bytes())
                    .expect("tx locs"),
                Some(expected_tx_locs.clone())
            );
            let receipts: Vec<_> = view
                .prefix_iterator(RECEIPTS_V2, b1_hash.as_bytes())
                .expect("receipts iter")
                .map(|r| r.expect("row"))
                .take_while(|(k, _)| k.starts_with(b1_hash.as_bytes()))
                .collect();
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].1.as_ref(), vec![0xE1u8; 256].as_slice());
            assert_no_rocksdb_files(reopen_path);
        }
    }

    #[test]
    fn pure_rust_history_and_rocksdb_mutually_exclude_same_and_cross_process() {
        use crate::backend::pure_rust_history::{CHAIN_HISTORY_SUBDIR, EthrexDbChainHistory};

        // 1. Pure-Rust opened first: blocks same-process RocksDB, cross-process RocksDB, and
        //    mixed-format datadir opens, AND failed same-process attempts MUST NOT release the
        //    underlying POSIX fcntl(F_SETLK) lock for external processes!
        let dir = tempfile::tempdir().expect("lock tempdir");
        let pure_rust =
            EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open pure-rust");

        let same_proc_rocks_err =
            RocksDBBackend::open_archival_sidecar(dir.path(), 4 * 1024 * 1024)
                .expect_err("same-process RocksDB open must fail on pure-Rust datadir");
        assert!(
            matches!(same_proc_rocks_err, StoreError::LockError)
                || same_proc_rocks_err
                    .to_string()
                    .contains("refusing to open RocksDB on pure-Rust"),
            "unexpected same-process rocksdb error: {same_proc_rocks_err}"
        );

        let exe = std::env::current_exe().expect("current_exe");
        let blocked = std::process::Command::new(&exe)
            .args([
                "--exact",
                "backend::ethrexdb_hybrid::tests::pure_rust_history_rocksdb_lock_probe_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ETHREX_TEST_LOCK_PROBE_DIR", dir.path())
            .env("ETHREX_TEST_LOCK_PROBE_EXPECT", "blocked")
            .output()
            .expect("spawn child lock probe (blocked)");
        let blocked_stdout = String::from_utf8_lossy(&blocked.stdout);
        assert!(
            blocked.status.success() && blocked_stdout.contains("1 passed"),
            "child RocksDB open should have executed and been blocked by EthrexDbChainHistory LOCK:\nstdout={blocked_stdout}\nstderr={}",
            String::from_utf8_lossy(&blocked.stderr),
        );

        // Even after dropping pure_rust, opening RocksDB while chain_history/ exists MUST refuse!
        drop(pure_rust);
        let mixed_err = RocksDBBackend::open_archival_sidecar(dir.path(), 4 * 1024 * 1024)
            .expect_err("RocksDB must refuse existing pure-Rust chain_history/ datadir");
        assert!(
            mixed_err
                .to_string()
                .contains("refusing to open RocksDB on pure-Rust"),
            "unexpected mixed error: {mixed_err}"
        );

        // Remove chain_history/ so the released datadir is clean for RocksDB to open.
        std::fs::remove_dir_all(dir.path().join(CHAIN_HISTORY_SUBDIR)).expect("rm chain_history");
        let unblocked = std::process::Command::new(&exe)
            .args([
                "--exact",
                "backend::ethrexdb_hybrid::tests::pure_rust_history_rocksdb_lock_probe_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ETHREX_TEST_LOCK_PROBE_DIR", dir.path())
            .env("ETHREX_TEST_LOCK_PROBE_EXPECT", "ok")
            .output()
            .expect("spawn child lock probe (ok)");
        let unblocked_stdout = String::from_utf8_lossy(&unblocked.stdout);
        assert!(
            unblocked.status.success() && unblocked_stdout.contains("1 passed"),
            "child RocksDB open should execute and succeed after LOCK release:\nstdout={unblocked_stdout}\nstderr={}",
            String::from_utf8_lossy(&unblocked.stderr),
        );

        // 2. Reverse order: RocksDB opened first -> same-process EthrexDbChainHistory MUST fail
        //    with LockError BEFORE touching LOCK, keeping external process STILL blocked!
        let rev_dir = tempfile::tempdir().expect("reverse lock tempdir");
        let rocks =
            RocksDBBackend::open_archival_sidecar(rev_dir.path(), 4 * 1024 * 1024).expect("rocks");
        let rev_err = EthrexDbChainHistory::open(rev_dir.path(), 4 * 1024 * 1024)
            .expect_err("same-process pure-Rust open must fail while RocksDB holds datadir");
        assert!(
            matches!(rev_err, StoreError::LockError),
            "expected LockError before touching LOCK, got: {rev_err}"
        );
        // Verify RocksDB's external POSIX `fcntl(F_SETLK)` lock was NOT dropped by the failed
        // same-process open!
        let still_blocked = std::process::Command::new(&exe)
            .args([
                "--exact",
                "backend::ethrexdb_hybrid::tests::pure_rust_history_rocksdb_lock_probe_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ETHREX_TEST_LOCK_PROBE_DIR", rev_dir.path())
            .env("ETHREX_TEST_LOCK_PROBE_EXPECT", "blocked")
            .env("ETHREX_TEST_LOCK_PROBE_MODE", "fcntl")
            .output()
            .expect("spawn child lock probe (still_blocked)");
        let still_stdout = String::from_utf8_lossy(&still_blocked.stdout);
        assert!(
            still_blocked.status.success() && still_stdout.contains("1 passed"),
            "external POSIX fcntl(F_SETLK) lock must STILL be blocked after failed same-process pure-Rust open:\nstdout={still_stdout}\nstderr={}",
            String::from_utf8_lossy(&still_blocked.stderr),
        );
        drop(rocks);
    }

    #[test]
    #[ignore = "child process helper invoked by pure_rust_history_and_rocksdb_mutually_exclude_same_and_cross_process"]
    fn pure_rust_history_rocksdb_lock_probe_child() {
        let dir = PathBuf::from(
            std::env::var_os("ETHREX_TEST_LOCK_PROBE_DIR")
                .expect("ETHREX_TEST_LOCK_PROBE_DIR must be set"),
        );
        let expect = std::env::var("ETHREX_TEST_LOCK_PROBE_EXPECT")
            .expect("ETHREX_TEST_LOCK_PROBE_EXPECT must be set");
        let mode = std::env::var("ETHREX_TEST_LOCK_PROBE_MODE").unwrap_or_default();
        // In blocked mode (explicit `mode == "fcntl"` or against a pure-Rust parent), probe POSIX
        // `fcntl(F_SETLK)` ONLY (never `flock`) so BOTH forward and reverse directions strictly
        // verify RocksDB-compatible POSIX record-lock exclusion!
        let direct_fcntl_probe = expect == "blocked"
            && (mode == "fcntl"
                || dir
                    .join(crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR)
                    .exists());
        let res: Result<(), StoreError> = if direct_fcntl_probe {
            #[cfg(unix)]
            {
                use rustix::fs::{FlockOperation, fcntl_lock};
                let f = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(dir.join("LOCK"))
                    .expect("open parent LOCK");
                match fcntl_lock(&f, FlockOperation::NonBlockingLockExclusive) {
                    Ok(()) => Ok(()),
                    Err(e)
                        if e == rustix::io::Errno::AGAIN
                            || e == rustix::io::Errno::ACCESS
                            || e == rustix::io::Errno::WOULDBLOCK =>
                    {
                        Err(StoreError::LockError)
                    }
                    Err(e) => Err(StoreError::Custom(format!("unexpected fcntl errno: {e}"))),
                }
            }
            #[cfg(not(unix))]
            {
                crate::store::acquire_rocksdb_native_lock_guard(&dir).map(|_| ())
            }
        } else {
            RocksDBBackend::open_archival_sidecar(&dir, 4 * 1024 * 1024).map(|_| ())
        };
        match expect.as_str() {
            "blocked" => {
                let err = res.expect_err("child must be blocked by parent LOCK");
                if direct_fcntl_probe {
                    assert!(
                        matches!(err, StoreError::LockError),
                        "expected strict StoreError::LockError from direct POSIX fcntl probe, got: {err}"
                    );
                } else {
                    let msg = err.to_string().to_lowercase();
                    assert!(
                        matches!(err, StoreError::LockError)
                            || msg.contains("lock")
                            || msg.contains("resource temporarily unavailable"),
                        "unexpected lock error: {err}"
                    );
                }
            }
            "ok" => {
                res.expect("RocksDB open should succeed after LOCK release");
            }
            other => panic!("unexpected ETHREX_TEST_LOCK_PROBE_EXPECT={other}"),
        }
    }

    #[test]
    fn io_mode_precedence_env_overrides_toml_config() {
        use crate::store::EthrexDbIoBackend;

        // TOML config applies when env is absent:
        assert_eq!(
            EthrexDbIoMode::from_env_and_config_values(
                None,
                None,
                Some(EthrexDbIoBackend::Posix),
                None,
            )
            .unwrap(),
            EthrexDbIoMode::Posix
        );
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                EthrexDbIoMode::from_env_and_config_values(
                    None,
                    None,
                    Some(EthrexDbIoBackend::UringBuffered),
                    None,
                )
                .unwrap(),
                EthrexDbIoMode::UringBufferedExplicit
            );
            assert_eq!(
                EthrexDbIoMode::from_env_and_config_values(None, None, None, Some(true)).unwrap(),
                EthrexDbIoMode::UringDirect
            );
            // Env `ETHREXDB_IO_BACKEND` overrides TOML:
            assert_eq!(
                EthrexDbIoMode::from_env_and_config_values(
                    Some("posix"),
                    None,
                    Some(EthrexDbIoBackend::UringDirect),
                    Some(true),
                )
                .unwrap(),
                EthrexDbIoMode::Posix
            );
            // Env `ETHREXDB_DIRECT_IO=0` overrides TOML `direct_io = true`:
            assert_eq!(
                EthrexDbIoMode::from_env_and_config_values(None, Some("0"), None, Some(true))
                    .unwrap(),
                EthrexDbIoMode::AutoUringBuffered
            );
            // Env `ETHREXDB_DIRECT_IO=1` overrides TOML `io_backend = "posix"`:
            assert_eq!(
                EthrexDbIoMode::from_env_and_config_values(
                    None,
                    Some("1"),
                    Some(EthrexDbIoBackend::Posix),
                    None,
                )
                .unwrap(),
                EthrexDbIoMode::UringDirect
            );
        }
        // Malformed env still fails closed even when TOML is valid:
        assert!(
            EthrexDbIoMode::from_env_and_config_values(
                None,
                Some("bogus"),
                Some(EthrexDbIoBackend::Posix),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn code_slab_metadata_symmetry_elides_sidecar_traffic_and_preserves_legacy_fallback() {
        use ethrex_common::{Bytes, H256 as CommonH256};

        let dir = tempfile::tempdir().expect("tempdir");
        let history = Arc::new(RecordingInMemoryChainHistory::new());
        let backend = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
            dir.path(),
            Arc::clone(&history),
            0,
            Some("1".to_string()),
            None,
            &crate::store::EthrexDbConfig::default(),
        )
        .expect("open hybrid backend with CodeSlab");
        // Ignore the one-time startup `CODE_SLAB_PATH_META_KEY` persistence commit.
        history
            .table_counters
            .write_batch_commits
            .store(0, Ordering::SeqCst);

        let code_a = Bytes::from_static(b"\x60\x01\x60\x00\x52\x60\x20\x60\x00\xf3");
        let hash_a = ethrex_common::utils::keccak(&code_a);
        let meta_a = (code_a.len() as u64).to_be_bytes();

        let code_b = Bytes::from_static(b"\x60\x02\x60\x00\xf3");
        let hash_b = ethrex_common::utils::keccak(&code_b);
        let meta_b = (code_b.len() as u64).to_be_bytes();

        let code_c = Bytes::from_static(b"\x60\x03\x60\x00\x55\x00");
        let hash_c = ethrex_common::utils::keccak(&code_c);
        let meta_c = (code_c.len() as u64).to_be_bytes();

        // 1a. Same WriteBatch: ACCOUNT_CODES before ACCOUNT_CODE_METADATA.
        let mut tx = backend.begin_write().expect("begin_write a");
        tx.put(ACCOUNT_CODES, hash_a.as_bytes(), &code_a.encode_to_vec())
            .expect("put code_a");
        tx.put(ACCOUNT_CODE_METADATA, hash_a.as_bytes(), &meta_a)
            .expect("put meta_a");
        tx.commit().expect("commit a");

        // 1b. Same WriteBatch reversed: ACCOUNT_CODE_METADATA before ACCOUNT_CODES.
        let mut tx = backend.begin_write().expect("begin_write b");
        tx.put(ACCOUNT_CODE_METADATA, hash_b.as_bytes(), &meta_b)
            .expect("put meta_b");
        tx.put(ACCOUNT_CODES, hash_b.as_bytes(), &code_b.encode_to_vec())
            .expect("put code_b");
        tx.commit().expect("commit b");

        // 1c. Separate WriteBatches (matching `bal_healing::apply::store_code_sync`).
        let mut tx = backend.begin_write().expect("begin_write c1");
        tx.put(ACCOUNT_CODES, hash_c.as_bytes(), &code_c.encode_to_vec())
            .expect("put code_c");
        tx.commit().expect("commit c1");
        let mut tx = backend.begin_write().expect("begin_write c2");
        tx.put(ACCOUNT_CODE_METADATA, hash_c.as_bytes(), &meta_c)
            .expect("put meta_c");
        tx.commit().expect("commit c2");

        // 1d. `put_batch` with already-CodeSlab-owned hashes must also skip sidecar writes.
        let mut tx = backend.begin_write().expect("begin_write batch");
        tx.put_batch(
            ACCOUNT_CODE_METADATA,
            vec![
                (hash_a.as_bytes().to_vec(), meta_a.to_vec()),
                (hash_b.as_bytes().to_vec(), meta_b.to_vec()),
                (hash_c.as_bytes().to_vec(), meta_c.to_vec()),
            ],
        )
        .expect("put_batch slab metadata");
        tx.commit().expect("commit batch");

        assert_eq!(
            history
                .table_counters
                .account_code_metadata_writes
                .load(Ordering::SeqCst),
            0,
            "CodeSlab-owned ACCOUNT_CODE_METADATA writes must never touch sidecar"
        );
        assert_eq!(
            history
                .table_counters
                .write_batch_commits
                .load(Ordering::SeqCst),
            0,
            "CodeSlab-only / elided-metadata batches must skip empty sidecar commits"
        );

        // 2. All read paths (backend + read view single/pinned/multi) must serve CodeSlab-owned
        //    metadata with ZERO sidecar reads.
        let view = backend.begin_read().expect("begin_read");
        for (hash, expected) in [(hash_a, meta_a), (hash_b, meta_b), (hash_c, meta_c)] {
            let mut pinned = None;
            assert!(
                backend
                    .get_pinned_with(ACCOUNT_CODE_METADATA, hash.as_bytes(), &mut |b| {
                        pinned = Some(b.to_vec());
                    })
                    .expect("backend get_pinned_with")
            );
            assert_eq!(pinned.as_deref(), Some(expected.as_slice()));

            assert_eq!(
                view.get(ACCOUNT_CODE_METADATA, hash.as_bytes())
                    .expect("view get"),
                Some(expected.to_vec())
            );

            let mut view_pinned = None;
            assert!(
                view.get_pinned_with(ACCOUNT_CODE_METADATA, hash.as_bytes(), &mut |b| {
                    view_pinned = Some(b.to_vec());
                })
                .expect("view get_pinned_with")
            );
            assert_eq!(view_pinned.as_deref(), Some(expected.as_slice()));
        }

        let all_keys = [hash_a.as_bytes(), hash_b.as_bytes(), hash_c.as_bytes()];
        let multi = view.multi_get(ACCOUNT_CODE_METADATA, &all_keys);
        assert_eq!(
            multi[0].as_ref().unwrap().as_deref(),
            Some(meta_a.as_slice())
        );
        assert_eq!(
            multi[1].as_ref().unwrap().as_deref(),
            Some(meta_b.as_slice())
        );
        assert_eq!(
            multi[2].as_ref().unwrap().as_deref(),
            Some(meta_c.as_slice())
        );

        let mut pinned_multi = vec![None; 3];
        view.multi_get_pinned_with(ACCOUNT_CODE_METADATA, &all_keys, &mut |idx, res| {
            pinned_multi[idx] = res.expect("pinned multi ok").map(|s| s.to_vec());
        });
        assert_eq!(pinned_multi[0].as_deref(), Some(meta_a.as_slice()));
        assert_eq!(pinned_multi[1].as_deref(), Some(meta_b.as_slice()));
        assert_eq!(pinned_multi[2].as_deref(), Some(meta_c.as_slice()));

        assert_eq!(
            history
                .table_counters
                .account_code_metadata_reads
                .load(Ordering::SeqCst),
            0,
            "CodeSlab-owned ACCOUNT_CODE_METADATA reads must never touch sidecar"
        );

        // 3. Legacy-only metadata (absent from CodeSlab) still persists to sidecar, respects
        //    same-batch `put -> delete` and `put -> delete_range` ordering, and falls back on read.
        let legacy_kept = CommonH256::repeat_byte(0x11);
        let legacy_deleted = CommonH256::repeat_byte(0x22);
        let legacy_ranged = CommonH256::repeat_byte(0x33);
        let legacy_len = 777u64.to_be_bytes();

        let mut tx = backend.begin_write().expect("begin_write legacy");
        tx.put(ACCOUNT_CODE_METADATA, legacy_kept.as_bytes(), &legacy_len)
            .expect("put legacy_kept");
        tx.put(
            ACCOUNT_CODE_METADATA,
            legacy_deleted.as_bytes(),
            &legacy_len,
        )
        .expect("put legacy_deleted");
        tx.delete(ACCOUNT_CODE_METADATA, legacy_deleted.as_bytes())
            .expect("delete legacy_deleted");
        tx.put(ACCOUNT_CODE_METADATA, legacy_ranged.as_bytes(), &legacy_len)
            .expect("put legacy_ranged");
        tx.delete_range(
            ACCOUNT_CODE_METADATA,
            CommonH256::repeat_byte(0x30).as_bytes(),
            CommonH256::repeat_byte(0x40).as_bytes(),
        )
        .expect("delete_range legacy_ranged");
        tx.commit().expect("commit legacy");

        let view2 = backend.begin_read().expect("begin_read legacy");
        assert_eq!(
            view2
                .get(ACCOUNT_CODE_METADATA, legacy_kept.as_bytes())
                .expect("read legacy_kept"),
            Some(legacy_len.to_vec())
        );
        assert_eq!(
            view2
                .get(ACCOUNT_CODE_METADATA, legacy_deleted.as_bytes())
                .expect("read legacy_deleted"),
            None
        );
        assert_eq!(
            view2
                .get(ACCOUNT_CODE_METADATA, legacy_ranged.as_bytes())
                .expect("read legacy_ranged"),
            None
        );
    }

    #[tokio::test]
    async fn inline_merkle_v2_skips_all_state_history_sidecar_traffic() {
        use crate::Store;
        use crate::integrity::IntegrityOptions;
        use ethrex_common::types::{Block, BlockBody, BlockHeader, Genesis};

        let dir = tempfile::tempdir().expect("tempdir");
        let history = Arc::new(RecordingInMemoryChainHistory::new());
        let backend = Arc::new(
            EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                dir.path(),
                Arc::clone(&history),
                0,
                Some("1".to_string()),
                None,
                &crate::store::EthrexDbConfig::default(),
            )
            .expect("open v2 hybrid backend"),
        );
        assert!(backend.is_inline_merkle_v2());

        let mut store =
            Store::from_backend_for_test(backend.clone(), dir.path()).expect("Store from backend");
        let genesis = Genesis::default();
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("add_initial_state");

        // Commit a real empty block 1 on EthrexDB v6 + store header/body so FCU finality can advance.
        let genesis_header = genesis.get_block().header;
        let genesis_hash = genesis_header.hash();
        let genesis_root = backend
            .inline_merkle_v2_head_root()
            .expect("genesis v2 head root");
        let b1_header = BlockHeader {
            parent_hash: genesis_hash,
            number: 1,
            state_root: genesis_root,
            gas_limit: genesis_header.gas_limit,
            timestamp: genesis_header.timestamp + 12,
            ..Default::default()
        };
        let b1_hash = b1_header.hash();
        backend
            .commit_flat_v2_block(0, genesis_hash, genesis_root, 1, b1_hash, None, &[])
            .expect("commit block 1 v2");
        store
            .add_block(Block::new(b1_header, BlockBody::default()))
            .await
            .expect("add block 1");

        // Reset counter after initial setup and exercise every STATE_HISTORY touchpoint.
        history
            .table_counters
            .state_history_ops
            .store(0, Ordering::SeqCst);

        assert_eq!(
            store
                .highest_state_history_block_number()
                .expect("highest_state_history_block_number"),
            None
        );
        assert_eq!(
            store
                .lowest_state_history_block_number()
                .expect("lowest_state_history_block_number"),
            None
        );
        assert_eq!(
            store
                .get_state_history_block_hash(1)
                .expect("get_state_history_block_hash"),
            None
        );

        // Finality advancement (`finalized = 1 > prev_finalized = 0`) must skip STATE_HISTORY pruning.
        store
            .forkchoice_update(vec![], 1, b1_hash, Some(1), Some(1))
            .await
            .expect("forkchoice_update advancing finality");

        // Integrity check via BOTH `Store::check_integrity` and direct `check_view` on a v2
        // snapshot must skip STATE_HISTORY journal scans.
        let opts = IntegrityOptions {
            trie: false,
            flat: false,
            chain: false,
            ..Default::default()
        };
        let _report = store.check_integrity(&opts).expect("check_integrity");
        let snap_view = backend.begin_snapshot_read().expect("begin_snapshot_read");
        let _view_report =
            crate::integrity::check_view(snap_view.as_ref(), &opts).expect("check_view");

        // An unexpected legacy `DeepReorgMarker` on v2 must fail closed without touching
        // `STATE_HISTORY`.
        let mut marker_tx = backend.begin_write().expect("begin_write marker");
        let marker = crate::reorg_marker::DeepReorgMarker {
            old_tip_number: 1,
            old_tip_hash: b1_hash,
            pivot_number: 0,
            pivot_hash: genesis_hash,
        };
        marker_tx
            .put(
                MISC_VALUES,
                crate::reorg_marker::DEEP_REORG_MARKER_KEY,
                &marker.encode(),
            )
            .expect("put marker");
        marker_tx.commit().expect("commit marker");
        let marker_report = store
            .check_integrity(&opts)
            .expect("check_integrity with unexpected v2 marker");
        assert!(
            marker_report.problems.iter().any(|p| {
                p.kind == crate::integrity::ProblemKind::HeadStateUnavailable
                    && p.detail.contains("unexpected legacy deep-reorg marker")
            }),
            "expected fail-closed HeadStateUnavailable for unexpected legacy marker on v2, got: {:?}",
            marker_report.problems
        );

        // Snap recovery invalidation must skip STATE_HISTORY range/point deletes on v2.
        let fcu_guard = store.lock_fcu().await;
        store
            .invalidate_flatkeyvalue_for_snap_recovery_locked_with_callback(fcu_guard, None)
            .await
            .expect("invalidate_flatkeyvalue_for_snap_recovery");

        assert_eq!(
            history
                .table_counters
                .state_history_ops
                .load(Ordering::SeqCst),
            0,
            "is_inline_merkle_v2() must generate zero STATE_HISTORY sidecar traffic"
        );
    }

    #[tokio::test]
    async fn corrupt_legacy_code_metadata_repairs_via_code_slab_and_survives_reopen() {
        use crate::Store;
        use ethrex_common::Bytes;
        use ethrex_common::types::Code;

        let dir = tempfile::tempdir().expect("tempdir");
        let raw_code = Bytes::from_static(b"\x60\x42\x60\x00\x52\x60\x20\x60\x00\xf3");
        let code = Code::from_bytecode(raw_code.clone(), &ethrex_crypto::NativeCrypto);
        let code_hash = code.hash;
        let expected_len = raw_code.len() as u64;

        // 1. Seed a legacy RocksDB-only bytecode + CORRUPT `ACCOUNT_CODE_METADATA` row BEFORE
        //    enabling CodeSlab (simulating an upgraded datadir with corrupt metadata).
        {
            let legacy_backend = Arc::new(
                EthrexDbHybridBackend::open_with_code_slab_env(
                    dir.path(),
                    16 * 1024 * 1024,
                    Some("0".to_string()),
                    None,
                )
                .expect("open hybrid backend without CodeSlab"),
            );
            let mut tx = legacy_backend.begin_write().expect("begin_write legacy");
            let mut encoded_code = Vec::new();
            raw_code.encode(&mut encoded_code);
            code.jumpdests().encode(&mut encoded_code);
            tx.put(ACCOUNT_CODES, code_hash.as_bytes(), &encoded_code)
                .expect("put legacy code");
            tx.put(
                ACCOUNT_CODE_METADATA,
                code_hash.as_bytes(),
                &999_999u64.to_be_bytes(),
            )
            .expect("put corrupt legacy metadata");
            tx.commit().expect("commit legacy corrupt metadata");
            legacy_backend
                .flush_for_shutdown()
                .expect("flush legacy backend");
        }

        // 2. Reopen with CodeSlab enabled: corrupt legacy metadata MUST be detected by
        //    `verify_account_code_integrity`, repaired via `write_account_code_batch` (which
        //    persists authenticated code into CodeSlab), and pass verification immediately.
        {
            let backend = Arc::new(
                EthrexDbHybridBackend::open_with_code_slab_env(
                    dir.path(),
                    16 * 1024 * 1024,
                    Some("1".to_string()),
                    None,
                )
                .expect("reopen with CodeSlab"),
            );
            let store = Store::from_backend_for_test(backend.clone(), dir.path())
                .expect("Store from backend");
            assert!(
                !store
                    .verify_account_code_integrity(code_hash)
                    .expect("verify before repair"),
                "corrupt legacy RocksDB metadata must fail integrity verification before repair"
            );

            store
                .write_account_code_batch(vec![(code_hash, code.clone())])
                .await
                .expect("repair code via write_account_code_batch");

            assert!(
                store
                    .verify_account_code_integrity(code_hash)
                    .expect("verify after repair"),
                "verify_account_code_integrity must succeed after CodeSlab repair"
            );
            assert_eq!(
                store
                    .get_code_metadata(code_hash)
                    .expect("get_code_metadata after repair")
                    .map(|m| m.length),
                Some(expected_len)
            );
            backend.flush_for_shutdown().expect("flush repaired");
        }

        // 3. Cold reopen must preserve the repaired CodeSlab authority and integrity verdict.
        {
            let reopened = Arc::new(
                EthrexDbHybridBackend::open_with_code_slab_env(
                    dir.path(),
                    16 * 1024 * 1024,
                    Some("1".to_string()),
                    None,
                )
                .expect("cold reopen after repair"),
            );
            let store = Store::from_backend_for_test(reopened, dir.path())
                .expect("Store from reopened backend");
            assert!(
                store
                    .verify_account_code_integrity(code_hash)
                    .expect("verify after cold reopen"),
                "repaired CodeSlab integrity must survive cold reopen"
            );
            assert_eq!(
                store
                    .get_code_metadata(code_hash)
                    .expect("get_code_metadata after cold reopen")
                    .map(|m| m.length),
                Some(expected_len)
            );
        }
    }

    #[test]
    fn shutdown_saves_hot_pages_and_reopen_rehydrates_and_cleans_stale_tmp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join(ETHREXDB_STATE_FILENAME);
        let hints_path = ethrexdb::default_hot_pages_path(&state_path);
        let stale_tmp = dir
            .path()
            .join(".ethrexdb.dat.hotpages.tmp.01234567-89ab-cdef-0123-456789abcdef");

        assert!(crate::is_ethrexdb_hotpages_temp_filename(
            ".ethrexdb.dat.hotpages.tmp.01234567-89ab-cdef-0123-456789abcdef"
        ));
        assert!(crate::is_ethrexdb_artifact_filename(
            "ethrexdb.dat.hotpages"
        ));
        assert!(crate::is_ethrexdb_artifact_filename(
            ".ethrexdb.dat.hotpages.tmp.01234567-89ab-cdef-0123-456789abcdef"
        ));
        assert!(!crate::is_ethrexdb_hotpages_temp_filename(
            "ethrexdb.dat.hotpages"
        ));

        {
            let backend =
                EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
            let (accts, slot_opener, samples) = sample_bulk_accounts();
            backend
                .bulk_load_inline_merkle_v2(
                    100,
                    ethrex_common::H256::from([0xBB; 32]),
                    None,
                    true,
                    Box::new(accts.iter().cloned().map(Ok)),
                    &slot_opener,
                )
                .expect("bulk load format v6");

            // Read accounts & storage twice so S3-FIFO promotes hot pages into its main queue.
            let snap = backend
                .state_store()
                .database()
                .begin_read(At::Head)
                .expect("begin_read");
            for _ in 0..2 {
                for &(_addr, acct_hash, raw_slot, expected_val) in &samples {
                    let db_acct = AccountHash(H256(acct_hash.0));
                    let db_slot = hash_slot(&raw_slot.0);
                    let got = snap
                        .get_storage_direct(db_acct, db_slot)
                        .expect("get_storage_direct");
                    assert_eq!(got, Some(convert_u256_to_db(expected_val).0));
                }
            }
            drop(snap);

            backend
                .flush_for_shutdown()
                .expect("flush_for_shutdown persists hot-page hints");
            assert!(
                hints_path.exists(),
                "graceful shutdown must persist ethrexdb.dat.hotpages"
            );
        }

        // Plant a crash-orphaned hotpages temp file; reopen must clean it up while keeping the
        // committed `ethrexdb.dat.hotpages` file intact.
        std::fs::write(&stale_tmp, b"orphaned").expect("write stale tmp");
        assert!(stale_tmp.exists());

        {
            let reopened =
                EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("reopen hybrid");
            assert!(
                !stale_tmp.exists(),
                "startup cleanup must remove orphaned .ethrexdb.dat.hotpages.tmp.<uuid> files"
            );
            assert!(
                hints_path.exists(),
                "committed ethrexdb.dat.hotpages must survive reopen"
            );

            let cancel = std::sync::atomic::AtomicBool::new(false);
            let (admitted, _already, stopped_early) = reopened
                .warm_hot_pages_cancellable(16 * 1024 * 1024, &cancel, &mut || true)
                .expect("warm_hot_pages_cancellable")
                .expect("EthrexDB backend returns Some");
            assert!(!stopped_early);
            assert!(
                admitted > 0,
                "reopen must rehydrate > 0 hot pages from ethrexdb.dat.hotpages"
            );

            // Second call immediately sees all hints already cached (0 new admissions).
            let (admitted2, already2, stopped_early2) = reopened
                .warm_hot_pages_cancellable(16 * 1024 * 1024, &cancel, &mut || true)
                .expect("second warm_hot_pages_cancellable")
                .expect("EthrexDB backend returns Some");
            assert!(!stopped_early2);
            assert_eq!(admitted2, 0);
            assert!(already2 >= admitted);
        }
    }

    #[test]
    fn sharded_bulk_session_builds_rebuilds_dirty_shard_and_activates_exact_state() {
        use std::collections::BTreeMap;

        struct MemShardedSource {
            ranges: Vec<(u8, u8)>,
            accounts: BTreeMap<ethrex_common::H256, ethrex_common::types::AccountState>,
            slots: BTreeMap<ethrex_common::H256, Vec<(ethrex_common::H256, ethrex_common::U256)>>,
        }

        struct MemSlotOpener<'a> {
            slots:
                &'a BTreeMap<ethrex_common::H256, Vec<(ethrex_common::H256, ethrex_common::U256)>>,
        }

        impl<'a> crate::api::ShardedFlatStateSlotOpener<'a> for MemSlotOpener<'a> {
            fn open_slots(
                &mut self,
                account_hash: ethrex_common::H256,
            ) -> Result<crate::api::BulkSlotIter<'a>, StoreError> {
                let iter = self
                    .slots
                    .get(&account_hash)
                    .map(|v| v.iter().copied())
                    .into_iter()
                    .flatten()
                    .map(Ok);
                Ok(Box::new(iter))
            }
        }

        impl crate::api::ShardedFlatStateSource for MemShardedSource {
            fn shard_ranges(&self) -> &[(u8, u8)] {
                &self.ranges
            }

            fn open_shard<'a>(
                &'a self,
                _shard_idx: usize,
                bucket_lo: u8,
                bucket_hi: u8,
            ) -> Result<
                (
                    crate::api::BulkAccountIter<'a>,
                    Box<dyn crate::api::ShardedFlatStateSlotOpener<'a> + 'a>,
                ),
                StoreError,
            > {
                let mut lo = [0u8; 32];
                lo[0] = bucket_lo;
                let mut hi = [0xffu8; 32];
                hi[0] = bucket_hi;
                let accounts = Box::new(
                    self.accounts
                        .range(ethrex_common::H256(lo)..=ethrex_common::H256(hi))
                        .map(|(&k, &v)| Ok((k, v))),
                );
                let opener = Box::new(MemSlotOpener { slots: &self.slots });
                Ok((accounts, opener))
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(
            EthrexDbHybridBackend::open_with_code_slab_env(
                dir.path(),
                16 * 1024 * 1024,
                Some("1".to_string()),
                None,
            )
            .expect("open hybrid backend"),
        );
        let store = crate::Store::from_backend_for_test(backend.clone(), dir.path())
            .expect("Store from backend");

        let ranges: Vec<(u8, u8)> = (0u8..=255).map(|b| (b, b)).collect();
        let mut initial_accounts = BTreeMap::new();
        let mut initial_slots = BTreeMap::new();
        let mut dirty_acct = ethrex_common::H256::zero();
        for b in [0x00u8, 0x12, 0x7f, 0xff] {
            let mut key = [0u8; 32];
            key[0] = b;
            key[31] = 1;
            let acct_hash = ethrex_common::H256(key);
            if b == 0x12 {
                dirty_acct = acct_hash;
            }
            let slot_key = ethrex_common::H256([b.wrapping_add(1); 32]);
            let slot_val = ethrex_common::U256::from(u64::from(b) + 100);
            let mut st_trie = ethrex_trie::Trie::new_temp();
            st_trie
                .insert(
                    slot_key.as_bytes().to_vec(),
                    ethrex_rlp::encode::RLPEncode::encode_to_vec(&slot_val),
                )
                .expect("insert slot");
            let storage_root = st_trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
            initial_accounts.insert(
                acct_hash,
                ethrex_common::types::AccountState {
                    nonce: u64::from(b) + 1,
                    balance: ethrex_common::U256::from(1000u64 + u64::from(b)),
                    storage_root,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                },
            );
            initial_slots.insert(acct_hash, vec![(slot_key, slot_val)]);
        }

        let initial_source = MemShardedSource {
            ranges: ranges.clone(),
            accounts: initial_accounts.clone(),
            slots: initial_slots.clone(),
        };

        let session = store
            .open_inline_merkle_v2_sharded_bulk_session(&ranges)
            .expect("open sharded bulk session");
        for shard_idx in 0..256 {
            session
                .build_and_verify_shard(shard_idx, &initial_source)
                .expect("build initial shard");
            assert!(session.is_shard_completed(shard_idx));
        }

        // Mutate shard 0x12 and rebuild ONLY shard 0x12 in-place!
        let mut updated_accounts = initial_accounts;
        let mut updated_slots = initial_slots;
        let new_slot_key = ethrex_common::H256([0x42; 32]);
        let new_slot_val = ethrex_common::U256::from(999_999u64);
        let mut st_trie = ethrex_trie::Trie::new_temp();
        st_trie
            .insert(
                new_slot_key.as_bytes().to_vec(),
                ethrex_rlp::encode::RLPEncode::encode_to_vec(&new_slot_val),
            )
            .expect("insert updated slot");
        let new_storage_root = st_trie.hash_no_commit(&ethrex_crypto::NativeCrypto);
        updated_accounts.insert(
            dirty_acct,
            ethrex_common::types::AccountState {
                nonce: 77,
                balance: ethrex_common::U256::from(777_777u64),
                storage_root: new_storage_root,
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            },
        );
        updated_slots.insert(dirty_acct, vec![(new_slot_key, new_slot_val)]);

        let mut acct_trie = ethrex_trie::Trie::new_temp();
        for (&k, acct) in &updated_accounts {
            acct_trie
                .insert(
                    k.as_bytes().to_vec(),
                    ethrex_rlp::encode::RLPEncode::encode_to_vec(acct),
                )
                .expect("insert account");
        }
        let expected_root = acct_trie.hash_no_commit(&ethrex_crypto::NativeCrypto);

        let updated_source = MemShardedSource {
            ranges: ranges.clone(),
            accounts: updated_accounts.clone(),
            slots: updated_slots.clone(),
        };
        session
            .build_and_verify_shard(0x12, &updated_source)
            .expect("rebuild dirty shard 0x12");

        let block_hash = ethrex_common::H256([0xab; 32]);
        let staged = store
            .finish_inline_merkle_v2_sharded_bulk_session(
                session,
                42,
                block_hash,
                Some(expected_root),
            )
            .expect("finish sharded session");
        assert_eq!(staged.computed_root(), expected_root);
        let activated_root = store
            .activate_staged_inline_merkle_v2_pivot(staged)
            .expect("activate staged pivot");
        assert_eq!(activated_root, expected_root);

        let view = backend.begin_read().expect("begin_read");
        for (&acct_hash, expected_acct) in &updated_accounts {
            let got = view
                .get_flat_account_typed(&acct_hash.0)
                .expect("typed reads supported")
                .expect("read account");
            assert_eq!(got, Some(*expected_acct));
        }
        let got_slot = view
            .get_flat_storage_typed(&dirty_acct.0, &new_slot_key.0)
            .expect("typed reads supported")
            .expect("read updated slot");
        assert_eq!(got_slot, Some(new_slot_val));
    }

    #[test]
    fn sharded_bulk_session_drop_unlinks_staging_and_mismatch_fails_closed() {
        struct EmptySource(Vec<(u8, u8)>);
        struct EmptySlots;
        impl<'a> crate::api::ShardedFlatStateSlotOpener<'a> for EmptySlots {
            fn open_slots(
                &mut self,
                _account_hash: ethrex_common::H256,
            ) -> Result<crate::api::BulkSlotIter<'a>, StoreError> {
                Ok(Box::new(std::iter::empty()))
            }
        }
        impl crate::api::ShardedFlatStateSource for EmptySource {
            fn shard_ranges(&self) -> &[(u8, u8)] {
                &self.0
            }
            fn open_shard<'a>(
                &'a self,
                _shard_idx: usize,
                _bucket_lo: u8,
                _bucket_hi: u8,
            ) -> Result<
                (
                    crate::api::BulkAccountIter<'a>,
                    Box<dyn crate::api::ShardedFlatStateSlotOpener<'a> + 'a>,
                ),
                StoreError,
            > {
                Ok((Box::new(std::iter::empty()), Box::new(EmptySlots)))
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(
            EthrexDbHybridBackend::open_with_code_slab_env(
                dir.path(),
                16 * 1024 * 1024,
                Some("1".to_string()),
                None,
            )
            .expect("open hybrid backend"),
        );
        let store =
            crate::Store::from_backend_for_test(backend, dir.path()).expect("Store from backend");
        let ranges: Vec<(u8, u8)> = (0u8..=255).map(|b| (b, b)).collect();
        let count_staging_files = || -> usize {
            std::fs::read_dir(dir.path())
                .expect("read_dir")
                .filter_map(Result::ok)
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("ethrexdb.dat.staging.")
                })
                .count()
        };

        // 1. Dropping an unfinished session MUST unlink its staging file immediately.
        {
            let session = store
                .open_inline_merkle_v2_sharded_bulk_session(&ranges)
                .expect("open session");
            assert!(count_staging_files() >= 1);
            drop(session);
        }
        assert_eq!(count_staging_files(), 0);

        // 2. Finishing with a wrong expected_state_root MUST fail closed with StateRootMismatch
        //    and unlink its staging file.
        let source = EmptySource(ranges.clone());
        let session = store
            .open_inline_merkle_v2_sharded_bulk_session(&ranges)
            .expect("open session 2");
        for shard_idx in 0..256 {
            session
                .build_and_verify_shard(shard_idx, &source)
                .expect("build empty shard");
        }
        let wrong_root = ethrex_common::H256([0xde; 32]);
        let res = store.finish_inline_merkle_v2_sharded_bulk_session(
            session,
            7,
            ethrex_common::H256([0x11; 32]),
            Some(wrong_root),
        );
        assert!(
            matches!(res, Err(StoreError::StateRootMismatch(_))),
            "expected StateRootMismatch, got {:?}",
            res.err()
        );
        assert_eq!(count_staging_files(), 0);
    }

    #[test]
    fn sharded_bulk_session_and_staged_pivot_reject_wrong_owner_backend() {
        struct EmptySource(Vec<(u8, u8)>);
        struct EmptySlots;
        impl<'a> crate::api::ShardedFlatStateSlotOpener<'a> for EmptySlots {
            fn open_slots(
                &mut self,
                _account_hash: ethrex_common::H256,
            ) -> Result<crate::api::BulkSlotIter<'a>, StoreError> {
                Ok(Box::new(std::iter::empty()))
            }
        }
        impl crate::api::ShardedFlatStateSource for EmptySource {
            fn shard_ranges(&self) -> &[(u8, u8)] {
                &self.0
            }
            fn open_shard<'a>(
                &'a self,
                _shard_idx: usize,
                _bucket_lo: u8,
                _bucket_hi: u8,
            ) -> Result<
                (
                    crate::api::BulkAccountIter<'a>,
                    Box<dyn crate::api::ShardedFlatStateSlotOpener<'a> + 'a>,
                ),
                StoreError,
            > {
                Ok((Box::new(std::iter::empty()), Box::new(EmptySlots)))
            }
        }

        let dir_a = tempfile::tempdir().expect("tempdir a");
        let dir_b = tempfile::tempdir().expect("tempdir b");
        let backend_a = Arc::new(
            EthrexDbHybridBackend::open_with_code_slab_env(
                dir_a.path(),
                16 * 1024 * 1024,
                Some("1".to_string()),
                None,
            )
            .expect("open backend a"),
        );
        let backend_b = Arc::new(
            EthrexDbHybridBackend::open_with_code_slab_env(
                dir_b.path(),
                16 * 1024 * 1024,
                Some("1".to_string()),
                None,
            )
            .expect("open backend b"),
        );
        let head_a_before = backend_a.state_store().database().head_block();
        let head_b_before = backend_b.state_store().database().head_block();
        let store_a =
            crate::Store::from_backend_for_test(backend_a.clone(), dir_a.path()).expect("store a");
        let store_b =
            crate::Store::from_backend_for_test(backend_b.clone(), dir_b.path()).expect("store b");

        let ranges: Vec<(u8, u8)> = (0u8..=255).map(|b| (b, b)).collect();
        let source = EmptySource(ranges.clone());

        // 1. Fully built session opened on store_a MUST be rejected by store_b::finish with the
        //    explicit ownership error (NOT incomplete-shards!), unlink cleanly, and preserve heads.
        let session_a = store_a
            .open_inline_merkle_v2_sharded_bulk_session(&ranges)
            .expect("open session a");
        for shard_idx in 0..256 {
            session_a
                .build_and_verify_shard(shard_idx, &source)
                .expect("build empty shard for wrong-owner finish");
        }
        let finish_wrong = store_b.finish_inline_merkle_v2_sharded_bulk_session(
            session_a,
            1,
            ethrex_common::H256([0x11; 32]),
            Some(*ethrex_common::constants::EMPTY_TRIE_HASH),
        );
        let finish_err = match finish_wrong {
            Ok(_) => panic!("wrong-owner finish must fail"),
            Err(err) => err.to_string(),
        };
        assert!(
            finish_err.contains("belongs to backend instance"),
            "expected explicit ownership error, got: {finish_err}"
        );
        assert_eq!(
            backend_a.state_store().database().head_block(),
            head_a_before
        );
        assert_eq!(
            backend_b.state_store().database().head_block(),
            head_b_before
        );
        let left_a = std::fs::read_dir(dir_a.path())
            .expect("read_dir a")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("ethrexdb.dat.staging.")
            })
            .count();
        assert_eq!(
            left_a, 0,
            "wrong-owner finish must unlink session staging file"
        );

        // 2. Staged pivot finished on store_a MUST be rejected by store_b::activate AND unlink cleanly.
        let session_a2 = store_a
            .open_inline_merkle_v2_sharded_bulk_session(&ranges)
            .expect("open session a2");
        for shard_idx in 0..256 {
            session_a2
                .build_and_verify_shard(shard_idx, &source)
                .expect("build empty shard");
        }
        let staged_a = store_a
            .finish_inline_merkle_v2_sharded_bulk_session(
                session_a2,
                1,
                ethrex_common::H256([0x22; 32]),
                Some(*ethrex_common::constants::EMPTY_TRIE_HASH),
            )
            .expect("finish on store_a");
        let activate_wrong = store_b.activate_staged_inline_merkle_v2_pivot(staged_a);
        let activate_err = activate_wrong
            .expect_err("wrong-owner activate must fail")
            .to_string();
        assert!(
            activate_err.contains("does not belong to backend instance"),
            "expected explicit activation ownership error, got: {activate_err}"
        );
        assert_eq!(
            backend_a.state_store().database().head_block(),
            head_a_before
        );
        assert_eq!(
            backend_b.state_store().database().head_block(),
            head_b_before
        );
        let left_a2 = std::fs::read_dir(dir_a.path())
            .expect("read_dir a2")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("ethrexdb.dat.staging.")
            })
            .count();
        assert_eq!(
            left_a2, 0,
            "wrong-owner activation must unlink staged pivot file"
        );
    }

    #[tokio::test]
    async fn scrub_code_slab_on_disk_detects_corrupt_backing_record_despite_valid_ram_cache() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(
            EthrexDbHybridBackend::open_with_code_slab_env(
                dir.path(),
                16 * 1024 * 1024,
                Some("1".to_string()),
                None,
            )
            .expect("open hybrid backend with CodeSlab"),
        );
        let store =
            crate::Store::from_backend_for_test(backend.clone(), dir.path()).expect("store");
        let raw_code = ethrex_common::Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x52, 0x00]);
        let code =
            ethrex_common::types::Code::from_bytecode(raw_code, &ethrex_crypto::NativeCrypto);
        let code_hash = code.hash;
        store
            .write_account_code_batch(vec![(code_hash, code)])
            .await
            .expect("write code");
        store.scrub_code_slab_on_disk().expect("clean scrub passes");

        // Corrupt the final byte of the persisted bytecode record in `ethrexdb.code` WHILE the
        // valid bytecode remains cached in CodeSlab's SIEVE RAM cache!
        let code_path = dir.path().join("ethrexdb.code");
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&code_path)
            .expect("open ethrexdb.code");
        let len = f.metadata().expect("meta").len();
        assert!(len > 64);
        f.seek(SeekFrom::Start(len - 1)).expect("seek last byte");
        f.write_all(&[0xff]).expect("corrupt last byte");
        f.sync_all().expect("sync corrupt file");
        drop(f);

        // Cached read still succeeds, proving the corruption is hidden behind SIEVE cache!
        assert!(
            store
                .verify_account_code_integrity(code_hash)
                .expect("cached verify"),
            "SIEVE RAM cache masks on-disk corruption"
        );
        // Uncached on-disk scrub MUST detect the corrupted backing record fail-closed!
        let scrub_err = store
            .scrub_code_slab_on_disk()
            .expect_err("scrub_code_slab_on_disk MUST catch corrupt backing record");
        assert!(
            scrub_err.to_string().contains("CRC32C")
                || scrub_err.to_string().contains("keccak256")
                || scrub_err.to_string().contains("mismatch"),
            "unexpected scrub error: {scrub_err}"
        );
    }

    #[test]
    fn periodic_save_hot_pages_cancellable_persists_cancels_and_survives_sigkill_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join(ETHREXDB_STATE_FILENAME);
        let hints_path = ethrexdb::default_hot_pages_path(&state_path);

        let persisted_bytes = {
            let backend =
                EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
            let (accts, slot_opener, samples) = sample_bulk_accounts();
            backend
                .bulk_load_inline_merkle_v2(
                    100,
                    ethrex_common::H256::from([0xCC; 32]),
                    None,
                    true,
                    Box::new(accts.iter().cloned().map(Ok)),
                    &slot_opener,
                )
                .expect("bulk load format v6");

            // Touch accounts & storage twice so S3-FIFO promotes hot pages into main queue.
            let snap = backend
                .state_store()
                .database()
                .begin_read(At::Head)
                .expect("begin_read");
            for _ in 0..2 {
                for &(_addr, acct_hash, raw_slot, expected_val) in &samples {
                    let db_acct = AccountHash(H256(acct_hash.0));
                    let db_slot = hash_slot(&raw_slot.0);
                    let got = snap
                        .get_storage_direct(db_acct, db_slot)
                        .expect("get_storage_direct");
                    assert_eq!(got, Some(convert_u256_to_db(expected_val).0));
                }
            }
            drop(snap);

            // 1. Pre-cancelled save must return Cancelled and create no file or temp artifact.
            let cancel = std::sync::atomic::AtomicBool::new(true);
            assert_eq!(
                backend
                    .save_hot_pages_cancellable(&cancel, &mut || true)
                    .expect("pre-cancelled save"),
                SaveHotPagesOutcome::Cancelled
            );
            assert!(!hints_path.exists());

            // 2. Periodic cancellable save succeeds and writes valid ethrexdb.dat.hotpages.
            //    Count total yield callbacks so step 3 can cancel strictly AFTER temp-file creation
            //    (right before `sync_data` / atomic rename).
            cancel.store(false, Ordering::Release);
            let mut total_yields = 0usize;
            let saved = match backend
                .save_hot_pages_cancellable(&cancel, &mut || {
                    total_yields += 1;
                    true
                })
                .expect("periodic save")
            {
                SaveHotPagesOutcome::Saved(n) => n,
                other => panic!("expected Saved, got {other:?}"),
            };
            assert!(saved > 0, "periodic save must persist > 0 hot pages");
            assert!(
                total_yields >= 5,
                "expected multiple cooperative yield points across scan/CRC/write, got {total_yields}"
            );
            let committed = std::fs::read(&hints_path).expect("read committed hotpages");
            assert!(!committed.is_empty());

            // 3a. Mid-write / pre-`sync_data` cancellation (yield `total_yields - 1`, after
            //     temp-file creation and payload write, strictly before `sync_data`) AND
            // 3b. Pre-publication cancellation (yield `total_yields`, after `sync_data`, strictly
            //     before `hot_pages_save.try_lock()` / atomic rename).
            //     Both must return Cancelled, preserve the committed hints verbatim, and clean up
            //     every temp file.
            for cancel_at in [total_yields - 1, total_yields] {
                let mut calls = 0usize;
                assert_eq!(
                    backend
                        .save_hot_pages_cancellable(&cancel, &mut || {
                            calls += 1;
                            calls < cancel_at
                        })
                        .expect("late-yield cancelled save"),
                    SaveHotPagesOutcome::Cancelled
                );
                assert_eq!(calls, cancel_at);
                assert_eq!(
                    std::fs::read(&hints_path).expect("read hotpages after late cancel"),
                    committed,
                    "cancelled periodic save at yield {cancel_at} must never alter committed hints"
                );
                for entry in std::fs::read_dir(dir.path()).expect("read_dir") {
                    let name = entry.expect("entry").file_name();
                    let name = name.to_string_lossy();
                    assert!(
                        !crate::is_ethrexdb_hotpages_temp_filename(&name),
                        "cancelled periodic save at yield {cancel_at} leaked temp file {name}"
                    );
                }
            }

            // 4. Simulate SIGKILL mid-temp-write (orphaned truncated temp file left beside valid
            //    committed hints) and drop WITHOUT calling `flush_for_shutdown()`.
            let sigkill_tmp = dir
                .path()
                .join(".ethrexdb.dat.hotpages.tmp.12345678-1234-1234-1234-123456789abc");
            std::fs::write(&sigkill_tmp, b"TRUNCATED_SIGKILL_PAYLOAD").expect("write stale tmp");
            committed
        };

        assert_eq!(
            std::fs::read(&hints_path).expect("hints persist after drop"),
            persisted_bytes
        );

        let reopened =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("reopen after drop");
        for entry in std::fs::read_dir(dir.path()).expect("read_dir after reopen") {
            let name = entry.expect("entry").file_name();
            let name = name.to_string_lossy();
            assert!(
                !crate::is_ethrexdb_hotpages_temp_filename(&name),
                "reopen must clean orphaned SIGKILL temp file {name}"
            );
        }
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let (admitted, _already, stopped_early) = reopened
            .warm_hot_pages_cancellable(16 * 1024 * 1024, &cancel, &mut || true)
            .expect("warm after periodic save")
            .expect("EthrexDB backend returns Some");
        assert!(!stopped_early);
        assert!(
            admitted > 0,
            "reopen after SIGKILL-style drop must rehydrate > 0 pages from periodic hints"
        );
    }

    #[test]
    fn periodic_save_hot_pages_quiesces_after_canonical_durability_on_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join(ETHREXDB_STATE_FILENAME);
        let hints_path = ethrexdb::default_hot_pages_path(&state_path);
        let backend = Arc::new(
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid"),
        );
        let (accts, slot_opener, samples) = sample_bulk_accounts();
        let parent_hash = ethrex_common::H256::from([0xDD; 32]);
        let parent_root = backend
            .bulk_load_inline_merkle_v2(
                100,
                parent_hash,
                None,
                true,
                Box::new(accts.iter().cloned().map(Ok)),
                &slot_opener,
            )
            .expect("bulk load format v6");

        // Commit an uncheckpointed canonical block 101 (durable_head stays at 100) so we can
        // deterministically verify canonical durability advances to 101 WHILE the periodic save
        // is still blocked in-flight!
        let addr_a = Address::from_slice(&[0x01; 20]);
        let b101_hash = ethrex_common::H256::from([0xDE; 32]);
        let upd = make_update(
            addr_a,
            Some(AccountInfo {
                nonce: 41,
                balance: CommonU256::from(4001),
                code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
            }),
            &[],
            false,
        );
        let _ = backend
            .commit_flat_v2_block(100, parent_hash, parent_root, 101, b101_hash, None, &[upd])
            .expect("commit 101");
        {
            let mut rtx = backend.history.begin_write().expect("history tx");
            rtx.put(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
                &101u64.to_le_bytes(),
            )
            .expect("put latest");
            rtx.put(
                CANONICAL_BLOCK_HASHES,
                &101u64.to_le_bytes(),
                &b101_hash.encode_to_vec(),
            )
            .expect("put canon hash");
            rtx.put(HEADERS, &b101_hash.encode_to_vec(), &[1u8])
                .expect("put header marker");
            rtx.commit().expect("commit rocks canon 101");
        }
        assert_eq!(
            backend.state_store().database().durable_head().block.number,
            100
        );

        let snap = backend
            .state_store()
            .database()
            .begin_read(At::Head)
            .expect("begin_read");
        for _ in 0..2 {
            for &(_addr, acct_hash, raw_slot, expected_val) in &samples {
                let db_acct = AccountHash(H256(acct_hash.0));
                let db_slot = hash_slot(&raw_slot.0);
                let got = snap
                    .get_storage_direct(db_acct, db_slot)
                    .expect("get_storage_direct");
                assert_eq!(got, Some(convert_u256_to_db(expected_val).0));
            }
        }
        drop(snap);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let periodic_exited = Arc::new(AtomicBool::new(false));
        let bg_backend = Arc::clone(&backend);
        let bg_exited = Arc::clone(&periodic_exited);
        let handle = std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let mut call_idx = 0usize;
            let res = bg_backend.save_hot_pages_cancellable(&cancel, &mut || {
                call_idx += 1;
                if call_idx == 2 {
                    // 2nd call runs strictly inside `HotPagesPeriodicGate`.
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                true
            });
            bg_exited.store(true, Ordering::Release);
            res
        });

        // Wait until the periodic save is actively inside `HotPagesPeriodicGate`.
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("periodic save entered gate");

        // Concurrent second periodic save must reject immediately without blocking.
        let cancel2 = AtomicBool::new(false);
        assert_eq!(
            backend
                .save_hot_pages_cancellable(&cancel2, &mut || true)
                .expect("concurrent periodic save"),
            SaveHotPagesOutcome::Cancelled
        );

        // Start `flush_for_shutdown()` on another thread.
        let shutdown_backend = Arc::clone(&backend);
        let shutdown_done = Arc::new(AtomicBool::new(false));
        let shutdown_done_bg = Arc::clone(&shutdown_done);
        let shutdown_handle = std::thread::spawn(move || {
            let res = shutdown_backend.flush_for_shutdown();
            shutdown_done_bg.store(true, Ordering::Release);
            res
        });

        // Deterministically wait until canonical durability advances to 101 WHILE the periodic
        // save is STILL blocked — proving canonical durability NEVER waits on periodic hot-page
        // I/O, and proving shutdown is parked at Step 5 quiescence before authoritative save!
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while backend.state_store().database().durable_head().block.number < 101 {
            assert!(
                std::time::Instant::now() < deadline,
                "canonical durability must advance to 101 while periodic save is blocked"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(backend.hot_pages_periodic.is_shutting_down());
        assert!(
            !shutdown_done.load(Ordering::Acquire),
            "flush_for_shutdown must wait for in-flight periodic save quiescence before authoritative hint save"
        );
        assert!(
            !hints_path.exists(),
            "authoritative shutdown hint save must not publish before periodic save quiesces"
        );

        // Release the blocked periodic yield; it observes shutdown and returns Cancelled,
        // unblocking Step 5 to persist authoritative shutdown hints.
        release_tx.send(()).expect("release periodic yield");
        let periodic_res = handle
            .join()
            .expect("periodic thread")
            .expect("periodic result");
        assert_eq!(periodic_res, SaveHotPagesOutcome::Cancelled);
        assert!(periodic_exited.load(Ordering::Acquire));

        shutdown_handle
            .join()
            .expect("shutdown thread")
            .expect("flush_for_shutdown");
        assert!(
            hints_path.exists(),
            "authoritative shutdown save persisted hints"
        );

        // Post-shutdown periodic saves must always return Cancelled immediately.
        assert_eq!(
            backend
                .save_hot_pages_cancellable(&cancel2, &mut || true)
                .expect("post-shutdown periodic save"),
            SaveHotPagesOutcome::Cancelled
        );
    }

    #[test]
    fn hot_pages_periodic_gate_timeout_and_swap_epoch_fencing() {
        let gate = HotPagesPeriodicGate::new();
        assert_eq!(gate.swap_epoch(), 0);
        let (guard, epoch0) = gate.try_enter().expect("first entry succeeds");
        assert_eq!(epoch0, 0);
        // Non-blocking re-entry rejects while active.
        assert!(gate.try_enter().is_none());
        // Quiescence wait times out cleanly while guard is held.
        assert!(!gate.wait_until_quiescent(std::time::Duration::from_millis(20)));
        // Swap begins lock-free even while a periodic save is active (odd epoch invalidates it).
        let swap_guard = gate.begin_swap();
        assert_eq!(gate.swap_epoch(), 1);
        assert_ne!(gate.swap_epoch(), epoch0);
        drop(guard);
        // While swap is in progress (odd epoch), new entries MUST be rejected so they can never
        // observe the old database with the new epoch.
        assert!(gate.try_enter().is_none());
        // Ending swap transitions to next even epoch (2) and re-allows fresh entries.
        drop(swap_guard);
        assert_eq!(gate.swap_epoch(), 2);
        let (guard2, epoch2) = gate.try_enter().expect("entry succeeds after swap");
        assert_eq!(epoch2, 2);
        drop(guard2);
        assert!(gate.wait_until_quiescent(std::time::Duration::from_millis(20)));
        // Lock-free shutdown permanently prevents new entries.
        gate.signal_shutdown();
        assert!(gate.is_shutting_down());
        assert!(gate.try_enter().is_none());
    }

    #[test]
    fn warm_hot_pages_cancellable_preempts_immediately_on_foreground_cancel_and_shutdown() {
        const HOT_PAGES_HEADER_LEN: usize = 72;
        const HOT_PAGES_ENTRY_LEN: usize = 16;

        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join(ETHREXDB_STATE_FILENAME);
        let hints_path = ethrexdb::default_hot_pages_path(&state_path);

        // Populate enough storage slots across 16 accounts (16 × 600 = 9,600 slots) so the
        // persisted `.hotpages` file genuinely spans > 128 pages (> 1 `WARM_BATCH_PAGES` batch).
        let saved_hints = {
            let backend =
                EthrexDbHybridBackend::open(dir.path(), 64 * 1024 * 1024).expect("open hybrid");
            let mut raw_accts = Vec::new();
            let mut slot_map: HashMap<ethrex_common::H256, Vec<(ethrex_common::H256, CommonU256)>> =
                HashMap::new();
            let mut read_targets = Vec::new();
            for i in 1u8..=16 {
                let addr = Address::from_slice(&[i; 20]);
                let acct_hash = ethrex_common::H256::from(hash_address(&addr.0).0.0);
                let mut acct_slots = Vec::with_capacity(600);
                for s in 0u32..600 {
                    let mut raw = [0u8; 32];
                    raw[0] = i;
                    raw[28..32].copy_from_slice(&s.to_be_bytes());
                    let raw_slot = ethrex_common::H256::from(raw);
                    let slot_hash = ethrex_common::H256::from(hash_slot(&raw_slot.0).0.0);
                    let val = CommonU256::from((u64::from(i) << 16) + u64::from(s) + 1);
                    acct_slots.push((slot_hash, val));
                    read_targets.push((acct_hash, raw_slot));
                }
                acct_slots.sort_by_key(|(k, _)| *k);
                slot_map.insert(acct_hash, acct_slots);
                raw_accts.push((
                    acct_hash,
                    ethrex_common::types::AccountState {
                        nonce: u64::from(i),
                        balance: CommonU256::from(u64::from(i) * 1_000_000),
                        storage_root: ethrex_common::H256::from(EMPTY_TRIE_HASH.0),
                        code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                    },
                ));
            }
            raw_accts.sort_by_key(|(k, _)| *k);
            let slot_opener = MapSlotOpener { slots: slot_map };
            backend
                .bulk_load_inline_merkle_v2(
                    100,
                    ethrex_common::H256::from([0xCD; 32]),
                    None,
                    true,
                    Box::new(raw_accts.iter().cloned().map(Ok)),
                    &slot_opener,
                )
                .expect("bulk load format v6");
            let snap = backend
                .state_store()
                .database()
                .begin_read(At::Head)
                .expect("begin_read");
            for _ in 0..2 {
                for &(acct_hash, raw_slot) in &read_targets {
                    let db_acct = AccountHash(H256(acct_hash.0));
                    let db_slot = hash_slot(&raw_slot.0);
                    let _ = snap.get_storage_direct(db_acct, db_slot).expect("read");
                }
            }
            drop(snap);
            backend.flush_for_shutdown().expect("flush_for_shutdown");
            let file_len = std::fs::metadata(&hints_path).expect("meta").len() as usize;
            assert!(file_len > HOT_PAGES_HEADER_LEN);
            assert_eq!((file_len - HOT_PAGES_HEADER_LEN) % HOT_PAGES_ENTRY_LEN, 0);
            (file_len - HOT_PAGES_HEADER_LEN) / HOT_PAGES_ENTRY_LEN
        };
        assert!(
            saved_hints > 128,
            "fixture must persist > 128 hint pages to exercise multi-batch preemption, got {saved_hints}"
        );

        let reopened =
            EthrexDbHybridBackend::open(dir.path(), 64 * 1024 * 1024).expect("reopen hybrid");

        // 1. Pre-cancelled call must return immediately without admitting any pages or even
        //    invoking the yield callback.
        let pre_cancel = std::sync::atomic::AtomicBool::new(true);
        let mut yield_calls = 0usize;
        let (admitted, already, stopped_early) = reopened
            .warm_hot_pages_cancellable(32 * 1024 * 1024, &pre_cancel, &mut || {
                yield_calls += 1;
                true
            })
            .expect("pre-cancelled warm")
            .expect("EthrexDB returns Some");
        assert_eq!((admitted, already, stopped_early), (0, 0, true));
        assert_eq!(yield_calls, 0);

        // 2. Yield returning `false` on the very first check (before opening the `.hotpages` file)
        //    must short-circuit immediately with 0 admissions and `stopped_early = true`.
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut early_calls = 0usize;
        let (admitted, already, stopped_early) = reopened
            .warm_hot_pages_cancellable(32 * 1024 * 1024, &cancel, &mut || {
                early_calls += 1;
                false
            })
            .expect("yield-cancelled warm")
            .expect("EthrexDB returns Some");
        assert_eq!((admitted, already, stopped_early), (0, 0, true));
        assert_eq!(early_calls, 1);

        // 3. Real mid-stream foreground cancellation AFTER the first batch actually admits pages
        //    into `S3FifoPageCache` (detected deterministically via `resident_frames` growth) must
        //    preempt immediately at the next batch boundary with partial admissions.
        let initial_resident = reopened
            .state_store()
            .database()
            .cache_stats()
            .resident_frames;
        let (admitted, _already, stopped_early) = reopened
            .warm_hot_pages_cancellable(32 * 1024 * 1024, &cancel, &mut || {
                let cur_resident = reopened
                    .state_store()
                    .database()
                    .cache_stats()
                    .resident_frames;
                if cur_resident > initial_resident {
                    // Flip `cancel` while returning `true` to verify atomic cancel preemption
                    // independently of the yield-callback boolean return path tested in (2).
                    cancel.store(true, Ordering::Release);
                }
                true
            })
            .expect("mid-cancelled warm")
            .expect("EthrexDB returns Some");
        assert!(stopped_early, "mid-stream cancel must report stopped_early");
        assert!(
            admitted > 0 && admitted < saved_hints,
            "mid-stream cancel after first admitted batch must admit a strict prefix of {saved_hints} hints, got {admitted}"
        );

        // 4. Shutdown signal must permanently preempt warm_hot_pages_cancellable with 0 admissions.
        cancel.store(false, Ordering::Release);
        reopened.hot_pages_periodic.signal_shutdown();
        let mut shutdown_calls = 0usize;
        let (admitted, already, stopped_early) = reopened
            .warm_hot_pages_cancellable(32 * 1024 * 1024, &cancel, &mut || {
                shutdown_calls += 1;
                true
            })
            .expect("post-shutdown warm")
            .expect("EthrexDB returns Some");
        assert_eq!((admitted, already, stopped_early), (0, 0, true));
        assert_eq!(shutdown_calls, 0);
    }

    #[test]
    fn missing_live_state_with_prev_backup_and_populated_history_preserves_prev_backup() {
        let dir = tempfile::tempdir().expect("missing-state-prev");
        // 1. Initialize pure-Rust hybrid backend and commit canonical history.
        {
            let backend = EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024)
                .expect("open pure-rust");
            let mut tx = backend.begin_write().expect("tx");
            tx.put(MISC_VALUES, b"sentinel", b"populated").expect("put");
            tx.commit().expect("commit");
            backend.flush_for_shutdown().expect("flush");
        }
        let live_path = dir.path().join(ETHREXDB_STATE_FILENAME);
        let prev_path = prev_state_path(dir.path());
        std::fs::rename(&live_path, &prev_path).expect("move ethrexdb.dat -> ethrexdb.dat.prev");
        let prev_bytes = std::fs::read(&prev_path).expect("read prev bytes");
        assert!(!prev_bytes.is_empty());

        let assert_refused_and_prev_intact = |case: &str| {
            assert!(
                EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024).is_err(),
                "{case}: invalid live ethrexdb.dat with .prev backup must fail closed"
            );
            assert!(
                prev_path.exists(),
                "{case}: refused open must NEVER delete sole remaining ethrexdb.dat.prev backup"
            );
            assert_eq!(
                std::fs::read(&prev_path).expect("read prev after"),
                prev_bytes,
                "{case}: ethrexdb.dat.prev bytes must remain bit-identical"
            );
        };

        // Case A: Absent `ethrexdb.dat`.
        assert!(!live_path.exists());
        assert_refused_and_prev_intact("absent live ethrexdb.dat");

        // Case B: Empty (0-byte) `ethrexdb.dat`.
        std::fs::write(&live_path, b"").expect("write empty live");
        assert_refused_and_prev_intact("empty live ethrexdb.dat");
        std::fs::remove_file(&live_path).expect("remove empty live");

        // Case C: Non-empty corrupt `ethrexdb.dat`.
        std::fs::write(&live_path, vec![0xDE; 16384]).expect("write corrupt live");
        assert_refused_and_prev_intact("corrupt non-empty live ethrexdb.dat");
        std::fs::remove_file(&live_path).expect("remove corrupt live");

        // Case D (Unix): Symlinked `ethrexdb.dat` pointing to `.prev`.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&prev_path, &live_path).expect("symlink live -> prev");
            assert_refused_and_prev_intact("symlinked live ethrexdb.dat");
            std::fs::remove_file(&live_path).expect("remove symlink live");
        }
    }

    #[test]
    fn persisted_zero_length_code_slab_fails_closed_instead_of_reinitializing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw_code_1 = ethrex_common::Bytes::from_static(&[0x60, 0x01, 0x60, 0x02, 0x01, 0x00]);
        let code_1 = ethrex_common::types::Code::from_bytecode(
            raw_code_1.clone(),
            &ethrex_crypto::NativeCrypto,
        );
        let mut encoded_1 = Vec::new();
        raw_code_1.encode(&mut encoded_1);
        code_1.jumpdests().encode(&mut encoded_1);

        let raw_code_2 =
            ethrex_common::Bytes::from_static(&[0x60, 0x0a, 0x60, 0x0b, 0x02, 0x60, 0x00, 0xf3]);
        let code_2 = ethrex_common::types::Code::from_bytecode(
            raw_code_2.clone(),
            &ethrex_crypto::NativeCrypto,
        );
        let mut encoded_2 = Vec::new();
        raw_code_2.encode(&mut encoded_2);
        code_2.jumpdests().encode(&mut encoded_2);

        let slab_path = dir.path().join(ETHREXDB_CODE_FILENAME);
        let cidx_path = ethrexdb::CodeSlab::index_path_for(&slab_path);

        // Commit contract #1 and capture the exact complete-record boundary after contract #1.
        let after_first_len = {
            let backend = EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024)
                .expect("open pure rust");
            let mut tx = backend.begin_write().expect("tx1");
            tx.put(ACCOUNT_CODES, code_1.hash.as_bytes(), &encoded_1)
                .expect("put code 1");
            tx.commit().expect("commit 1");
            backend.flush_for_shutdown().expect("flush 1");
            std::fs::metadata(&slab_path).expect("stat after 1").len()
        };
        assert!(
            after_first_len > 64,
            "after_first_len must exceed 64B header"
        );

        // Reopen, commit contract #2, and durably flush (advancing persisted CodeSlab floor).
        let full_slab_bytes = {
            let backend = EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024)
                .expect("reopen pure rust");
            let mut tx = backend.begin_write().expect("tx2");
            tx.put(ACCOUNT_CODES, code_2.hash.as_bytes(), &encoded_2)
                .expect("put code 2");
            tx.commit().expect("commit 2");
            backend.flush_for_shutdown().expect("flush 2");
            std::fs::read(&slab_path).expect("read full slab")
        };
        assert!(
            (full_slab_bytes.len() as u64) > after_first_len,
            "second contract must extend slab"
        );

        // Case 1: Truncation to 0 bytes must fail closed without reinitializing!
        let _ = std::fs::remove_file(&cidx_path);
        std::fs::write(&slab_path, b"").expect("truncate slab to 0 bytes");
        assert!(
            EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024).is_err(),
            "zero-length truncated persisted CodeSlab must fail closed on reopen"
        );
        assert_eq!(
            std::fs::metadata(&slab_path).expect("stat after 0B").len(),
            0,
            "failed reopen must not overwrite or reinitialize truncated CodeSlab"
        );

        // Case 2: Truncation to intact 64-byte header only must fail closed!
        let _ = std::fs::remove_file(&cidx_path);
        std::fs::write(&slab_path, &full_slab_bytes[..64]).expect("truncate slab to 64B header");
        assert!(
            EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024).is_err(),
            "64-byte header-only truncated persisted CodeSlab must fail closed on reopen"
        );

        // Case 3: Truncation back to earlier complete record boundary (contract #1 intact,
        // contract #2 silently dropped) must fail closed!
        let _ = std::fs::remove_file(&cidx_path);
        std::fs::write(&slab_path, &full_slab_bytes[..after_first_len as usize])
            .expect("truncate slab to first complete record");
        assert!(
            EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024).is_err(),
            "persisted CodeSlab truncated to earlier complete record boundary must fail closed"
        );

        // Restoring the complete slab succeeds and returns both contracts intact.
        let _ = std::fs::remove_file(&cidx_path);
        std::fs::write(&slab_path, &full_slab_bytes).expect("restore full slab");
        let reopened = EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024)
            .expect("restored full slab must reopen cleanly");
        let view = reopened.begin_read().expect("read");
        assert!(
            view.get(ACCOUNT_CODES, code_1.hash.as_bytes())
                .expect("get 1")
                .is_some()
        );
        assert!(
            view.get(ACCOUNT_CODES, code_2.hash.as_bytes())
                .expect("get 2")
                .is_some()
        );
    }

    #[test]
    fn explicit_managed_code_slab_path_persists_sentinel_and_survives_datadir_move() {
        use ethrex_common::Bytes;
        use ethrex_common::types::Code;

        let outer = tempfile::tempdir().expect("tempdir");
        let dir_a = outer.path().join("datadir_a");
        std::fs::create_dir_all(&dir_a).expect("mkdir dir_a");
        let explicit_managed = dir_a.join(ETHREXDB_CODE_FILENAME);

        let raw_code = Bytes::from_static(b"\x60\x42\x60\x00\x52\x60\x20\x60\x00\xf3");
        let code = Code::from_bytecode(raw_code.clone(), &ethrex_crypto::NativeCrypto);
        let mut encoded = Vec::new();
        raw_code.encode(&mut encoded);
        code.jumpdests().encode(&mut encoded);

        {
            let history = Arc::new(
                crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                    &dir_a,
                    4 * 1024 * 1024,
                )
                .expect("open pure rust history"),
            );
            let backend = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                &dir_a,
                history,
                4 * 1024 * 1024,
                Some("1".to_string()),
                Some(explicit_managed.to_string_lossy().into_owned()),
                &crate::store::EthrexDbConfig::default(),
            )
            .expect("open with explicit managed path");
            let persisted = backend
                .begin_read()
                .expect("read")
                .get(MISC_VALUES, CODE_SLAB_PATH_META_KEY)
                .expect("get code slab meta")
                .expect("code slab meta must be persisted");
            assert_eq!(
                std::str::from_utf8(&persisted).expect("utf8"),
                MANAGED_CODE_SLAB_SENTINEL,
                "explicit <datadir>/ethrexdb.code must normalize to managed sentinel"
            );
            let mut tx = backend.begin_write().expect("write");
            tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &encoded)
                .expect("put code");
            tx.commit().expect("commit");
            backend.flush_for_shutdown().expect("flush");
        }

        // Moving the datadir must still reopen cleanly without relying on the old absolute path!
        let dir_b = outer.path().join("datadir_b");
        std::fs::rename(&dir_a, &dir_b).expect("rename datadir");
        let reopened = EthrexDbPureRustBackend::open_pure_rust(&dir_b, 4 * 1024 * 1024)
            .expect("moved datadir with sentinel-bound slab must reopen");
        assert!(
            reopened
                .begin_read()
                .expect("read moved")
                .get(ACCOUNT_CODES, code.hash.as_bytes())
                .expect("get code moved")
                .is_some()
        );
    }

    #[test]
    fn constructor_syncs_history_before_caching_code_slab_floor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let history = Arc::new(RecordingInMemoryChainHistory::new());
        // If `sync_wal` fails while persisting the initial CodeSlab floor in the constructor,
        // opening must fail closed rather than caching an unsynchronized floor!
        history.fail_next_sync_wal.store(true, Ordering::SeqCst);
        let err = match EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
            dir.path(),
            Arc::clone(&history),
            0,
            Some("1".to_string()),
            None,
            &crate::store::EthrexDbConfig::default(),
        ) {
            Ok(_) => {
                panic!("constructor must fail closed if initial CodeSlab floor sync_wal fails")
            }
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("injected sync_wal failure"),
            "unexpected error: {err}"
        );
        assert!(
            history.sync_wal_calls.load(Ordering::SeqCst) >= 1,
            "constructor must invoke history.sync_wal() when persisting CodeSlab floor metadata"
        );
    }

    #[test]
    fn legacy_absolute_managed_code_slab_migrates_to_sentinel_and_survives_move() {
        use ethrex_common::Bytes;
        use ethrex_common::types::Code;

        let outer = tempfile::tempdir().expect("tempdir");
        let dir_a = outer.path().join("legacy_a");
        std::fs::create_dir_all(&dir_a).expect("mkdir legacy_a");
        let raw_code = Bytes::from_static(b"\x60\x99\x60\x00\x52\x60\x20\x60\x00\xf3");
        let code = Code::from_bytecode(raw_code.clone(), &ethrex_crypto::NativeCrypto);
        let mut encoded = Vec::new();
        raw_code.encode(&mut encoded);
        code.jumpdests().encode(&mut encoded);

        // Create datadir and simulate a legacy pre-Pass-9 absolute managed binding `<dir_a>/ethrexdb.code`.
        {
            let backend = EthrexDbPureRustBackend::open_pure_rust(&dir_a, 4 * 1024 * 1024)
                .expect("open pure rust");
            let mut tx = backend.begin_write().expect("write");
            tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &encoded)
                .expect("put code");
            tx.put(
                MISC_VALUES,
                CODE_SLAB_PATH_META_KEY,
                dir_a
                    .join(ETHREXDB_CODE_FILENAME)
                    .to_string_lossy()
                    .as_bytes(),
            )
            .expect("write legacy absolute binding");
            tx.commit().expect("commit");
            backend.flush_for_shutdown().expect("flush");
        }

        // Reopen: must migrate the legacy absolute binding to `MANAGED_CODE_SLAB_SENTINEL` durably!
        {
            let reopened = EthrexDbPureRustBackend::open_pure_rust(&dir_a, 4 * 1024 * 1024)
                .expect("reopen legacy");
            let persisted = reopened
                .begin_read()
                .expect("read")
                .get(MISC_VALUES, CODE_SLAB_PATH_META_KEY)
                .expect("get meta")
                .expect("meta present");
            assert_eq!(
                std::str::from_utf8(&persisted).expect("utf8"),
                MANAGED_CODE_SLAB_SENTINEL,
                "legacy absolute managed CodeSlab binding must migrate to managed sentinel"
            );
        }

        // Moving `legacy_a -> legacy_b` must now reopen cleanly!
        let dir_b = outer.path().join("legacy_b");
        std::fs::rename(&dir_a, &dir_b).expect("rename datadir");
        let moved = EthrexDbPureRustBackend::open_pure_rust(&dir_b, 4 * 1024 * 1024)
            .expect("moved migrated datadir must reopen");
        assert!(
            moved
                .begin_read()
                .expect("read moved")
                .get(ACCOUNT_CODES, code.hash.as_bytes())
                .expect("get moved")
                .is_some()
        );
    }

    #[test]
    fn checkpoint_ignores_invalid_live_env_code_slab_path_and_failed_open_leaves_no_state() {
        let outer = tempfile::tempdir().expect("tempdir");

        // 1. P2-5: Invalid CodeSlab config on fresh open must fail BEFORE creating `ethrexdb.dat`,
        //    so a subsequent clean open still activates pure-Rust default `CodeSlab`!
        let fresh_dir = outer.path().join("fresh");
        std::fs::create_dir_all(&fresh_dir).expect("mkdir fresh");
        {
            let history = Arc::new(
                crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                    &fresh_dir,
                    4 * 1024 * 1024,
                )
                .expect("open history"),
            );
            let res = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                &fresh_dir,
                history,
                4 * 1024 * 1024,
                Some("invalid_bool".to_string()),
                None,
                &crate::store::EthrexDbConfig::default(),
            );
            assert!(res.is_err(), "invalid ETHREXDB_CODE_SLAB must fail");
        }
        assert!(
            !fresh_dir.join(ETHREXDB_STATE_FILENAME).exists(),
            "failed initial open must not leave newly created ethrexdb.dat behind"
        );
        let ok_fresh = EthrexDbPureRustBackend::open_pure_rust(&fresh_dir, 4 * 1024 * 1024)
            .expect("clean retry must succeed");
        assert!(
            ok_fresh.code_slab_enabled,
            "clean retry after failed initial open must still enable default CodeSlab"
        );

        // 2. P2-4: Checkpoint-managed slab must reopen cleanly even when `ETHREXDB_CODE_SLAB_PATH`
        //    points to an invalid path inside the datadir!
        let ckpt_dir = outer.path().join("ckpt");
        ok_fresh.create_checkpoint(&ckpt_dir).expect("checkpoint");
        drop(ok_fresh);
        let bad_env = ckpt_dir
            .join("chain_history/forbidden.code")
            .to_string_lossy()
            .into_owned();
        let ckpt_hist = Arc::new(
            crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                &ckpt_dir,
                4 * 1024 * 1024,
            )
            .expect("open ckpt history"),
        );
        let ckpt_backend = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
            &ckpt_dir,
            ckpt_hist,
            4 * 1024 * 1024,
            None,
            Some(bad_env),
            &crate::store::EthrexDbConfig::default(),
        )
        .expect("checkpoint with @checkpoint/code.slab must ignore invalid live env path");
        assert!(ckpt_backend.code_slab_enabled);
    }

    #[test]
    fn detached_or_truncated_live_code_slab_fails_closed_at_durability_barrier() {
        use ethrex_common::Bytes;
        use ethrex_common::types::Code;

        let dir = tempfile::tempdir().expect("tempdir");
        let backend = EthrexDbPureRustBackend::open_pure_rust(dir.path(), 4 * 1024 * 1024)
            .expect("open pure rust");
        let raw_code = Bytes::from_static(b"\x60\xaa\x60\x00\x52\x60\x20\x60\x00\xf3");
        let code = Code::from_bytecode(raw_code.clone(), &ethrex_crypto::NativeCrypto);
        let mut encoded = Vec::new();
        raw_code.encode(&mut encoded);
        code.jumpdests().encode(&mut encoded);
        let mut tx = backend.begin_write().expect("write");
        tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &encoded)
            .expect("put code");
        tx.commit().expect("commit");

        // Truncate the live `ethrexdb.code` in place before durability barrier: must fail closed!
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(dir.path().join(ETHREXDB_CODE_FILENAME))
            .expect("truncate live code slab");
        assert!(
            backend.flush_for_shutdown().is_err(),
            "durability barrier must fail closed when live CodeSlab was truncated in place"
        );
        drop(backend);

        // Unexpected external growth of live `ethrexdb.code` must ALSO fail closed at durability barrier!
        let dir_grow = tempfile::tempdir().expect("tempdir grow");
        let b_grow = EthrexDbPureRustBackend::open_pure_rust(dir_grow.path(), 4 * 1024 * 1024)
            .expect("open grow");
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(dir_grow.path().join(ETHREXDB_CODE_FILENAME))
                .expect("open append");
            std::io::Write::write_all(&mut f, b"EXTRA_BYTES").expect("append");
        }
        assert!(
            b_grow.flush_for_shutdown().is_err(),
            "durability barrier must fail closed when live CodeSlab grew unexpectedly outside writer"
        );
        drop(b_grow);

        // Unlinking/detaching live `ethrexdb.code` must ALSO fail closed at durability barrier!
        let dir_unlink = tempfile::tempdir().expect("tempdir unlink");
        let b_unlink = EthrexDbPureRustBackend::open_pure_rust(dir_unlink.path(), 4 * 1024 * 1024)
            .expect("open unlink");
        std::fs::remove_file(dir_unlink.path().join(ETHREXDB_CODE_FILENAME))
            .expect("unlink live code slab");
        assert!(
            b_unlink.flush_for_shutdown().is_err(),
            "durability barrier must fail closed when live CodeSlab was detached/unlinked"
        );
        drop(b_unlink);

        // P2-2: Invalid external CodeSlab path (existing directory OR hard-linked `.cidx`) must
        // fail BEFORE creating fresh `ethrexdb.dat`!
        let outer_bad = tempfile::tempdir().expect("tempdir bad");
        let bad_dir_target = outer_bad.path().join("slab_is_dir");
        std::fs::create_dir_all(&bad_dir_target).expect("mkdir slab_is_dir");
        let fresh_d1 = outer_bad.path().join("fresh_d1");
        std::fs::create_dir_all(&fresh_d1).expect("mkdir fresh_d1");
        {
            let h = Arc::new(
                crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                    &fresh_d1,
                    4 * 1024 * 1024,
                )
                .expect("open h1"),
            );
            let res = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                &fresh_d1,
                h,
                4 * 1024 * 1024,
                Some("1".to_string()),
                Some(bad_dir_target.to_string_lossy().into_owned()),
                &crate::store::EthrexDbConfig::default(),
            );
            assert!(res.is_err(), "directory as CodeSlab path must fail");
        }
        assert!(
            !fresh_d1.join(ETHREXDB_STATE_FILENAME).exists(),
            "directory CodeSlab failure must not create ethrexdb.dat"
        );

        #[cfg(unix)]
        {
            let fresh_d2 = outer_bad.path().join("fresh_d2");
            std::fs::create_dir_all(&fresh_d2).expect("mkdir fresh_d2");
            let cidx = ethrexdb::CodeSlab::index_path_for(&fresh_d2.join(ETHREXDB_CODE_FILENAME));
            let cidx_link = outer_bad.path().join("cidx_hardlink");
            std::fs::write(&cidx, b"dummy").expect("write cidx");
            std::fs::hard_link(&cidx, &cidx_link).expect("hardlink cidx");
            {
                let h = Arc::new(
                    crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                        &fresh_d2,
                        4 * 1024 * 1024,
                    )
                    .expect("open h2"),
                );
                let res = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                    &fresh_d2,
                    h,
                    4 * 1024 * 1024,
                    None,
                    None,
                    &crate::store::EthrexDbConfig::default(),
                );
                assert!(res.is_err(), "hard-linked .cidx must fail");
            }
            assert!(
                !fresh_d2.join(ETHREXDB_STATE_FILENAME).exists(),
                "hard-linked .cidx failure must not create ethrexdb.dat"
            );

            // P1-7: Live datadir renamed `A -> B` and empty `A` recreated: checkpointing into
            // `B/CURRENT/checkpoint` must fail closed via `forbidden_dir_ids` BEFORE creating
            // `B/CURRENT`!
            let rename_outer = tempfile::tempdir().expect("tempdir rename");
            let dir_a = rename_outer.path().join("A");
            let dir_b = rename_outer.path().join("B");
            let b_live =
                EthrexDbPureRustBackend::open_pure_rust(&dir_a, 4 * 1024 * 1024).expect("open A");
            std::fs::rename(&dir_a, &dir_b).expect("rename A -> B");
            std::fs::create_dir_all(&dir_a).expect("recreate empty A");
            assert!(
                b_live
                    .create_checkpoint(&dir_b.join("CURRENT/checkpoint"))
                    .is_err(),
                "checkpoint aimed inside renamed live datadir B must fail closed"
            );
            assert!(
                !dir_b.join("CURRENT").exists(),
                "rejected checkpoint inside renamed live datadir must not create CURRENT"
            );

            // P2-11: Trailing slash on symlink destination (`/out/link/`) must be rejected without
            // following the symlink!
            let real_dir = rename_outer.path().join("real_target_dir");
            std::fs::create_dir_all(&real_dir).expect("mkdir real_target_dir");
            let sym_dir = rename_outer.path().join("sym_target_link");
            std::os::unix::fs::symlink(&real_dir, &sym_dir).expect("symlink dir");
            let trailing_sym = PathBuf::from(format!("{}/", sym_dir.display()));
            assert!(
                b_live.create_checkpoint(&trailing_sym).is_err(),
                "checkpoint path with trailing slash pointing to symlink must fail closed"
            );
        }

        // P2-10: Missing parent dir for external `ETHREXDB_CODE_SLAB_PATH` must fail cleanly
        // without creating `ethrexdb.dat`!
        let fresh_d3 = outer_bad.path().join("fresh_d3");
        std::fs::create_dir_all(&fresh_d3).expect("mkdir fresh_d3");
        let missing_parent_slab = outer_bad.path().join("no_such_parent/ext.code");
        {
            let h = Arc::new(
                crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                    &fresh_d3,
                    4 * 1024 * 1024,
                )
                .expect("open h3"),
            );
            let res = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                &fresh_d3,
                h,
                4 * 1024 * 1024,
                Some("1".to_string()),
                Some(missing_parent_slab.to_string_lossy().into_owned()),
                &crate::store::EthrexDbConfig::default(),
            );
            assert!(res.is_err(), "missing parent dir for CodeSlab must fail");
        }
        assert!(
            !fresh_d3.join(ETHREXDB_STATE_FILENAME).exists(),
            "missing parent dir CodeSlab failure must not leave stray ethrexdb.dat"
        );

        let encode_code = |raw: &'static [u8]| {
            let raw_bytes = Bytes::from_static(raw);
            let code = Code::from_bytecode(raw_bytes.clone(), &ethrex_crypto::NativeCrypto);
            let mut enc = Vec::new();
            raw_bytes.encode(&mut enc);
            code.jumpdests().encode(&mut enc);
            (code.hash, enc)
        };

        // P1-2: In-place truncation of `ethrexdb.code` to 64-byte header followed by a new bytecode
        // commit MUST fail closed BEFORE `put_batch` seeks past EOF and zero-fills a sparse hole!
        let trunc_dir = tempfile::tempdir().expect("tempdir code slab append after truncate");
        let b_trunc = EthrexDbPureRustBackend::open_pure_rust(trunc_dir.path(), 4 * 1024 * 1024)
            .expect("open pure rust");
        let (h1, c1_enc) = encode_code(b"\x60\x01\x60\x02\x01\x00");
        {
            let mut tx = b_trunc.begin_write().expect("tx1");
            tx.put(ACCOUNT_CODES, h1.as_bytes(), &c1_enc)
                .expect("put c1");
            tx.commit().expect("commit c1");
        }
        b_trunc.flush().expect("flush c1");
        let slab_file = trunc_dir.path().join(ETHREXDB_CODE_FILENAME);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&slab_file)
            .expect("open slab")
            .set_len(64)
            .expect("truncate slab to 64B header");
        let (h2, c2_enc) = encode_code(b"\x60\x03\x60\x04\x01\x00");
        {
            let mut tx = b_trunc.begin_write().expect("tx2");
            tx.put(ACCOUNT_CODES, h2.as_bytes(), &c2_enc)
                .expect("put c2");
            assert!(
                tx.commit().is_err(),
                "committing bytecode after in-place CodeSlab truncation must fail closed before put_batch"
            );
        }
        assert_eq!(
            std::fs::metadata(&slab_file).expect("stat slab").len(),
            64,
            "failed CodeSlab commit after truncation must not seek past EOF and zero-fill"
        );
        drop(b_trunc);

        // P1-3: Corrupting a committed record inside `0..floor_bytes` AND deleting `.cidx` MUST
        // fail closed during read-only pre-scan WITHOUT truncating `ethrexdb.code`!
        let corrupt_dir = tempfile::tempdir().expect("tempdir corrupt durable code slab");
        let slab_c = corrupt_dir.path().join(ETHREXDB_CODE_FILENAME);
        let original_bytes = {
            let b_corrupt =
                EthrexDbPureRustBackend::open_pure_rust(corrupt_dir.path(), 4 * 1024 * 1024)
                    .expect("open corrupt test");
            let (hash_a, enc_a) = encode_code(b"\x60\xaa\x60\xbb\x01\x00");
            let mut tx = b_corrupt.begin_write().expect("tx");
            tx.put(ACCOUNT_CODES, hash_a.as_bytes(), &enc_a)
                .expect("put code_a");
            tx.commit().expect("commit code_a");
            b_corrupt.flush().expect("flush code_a");
            drop(b_corrupt);
            let mut bytes = std::fs::read(&slab_c).expect("read slab");
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
            std::fs::write(&slab_c, &bytes).expect("write corrupted slab");
            let cidx = ethrexdb::CodeSlab::index_path_for(&slab_c);
            let _ = std::fs::remove_file(&cidx);
            bytes
        };
        let reopen_err =
            EthrexDbPureRustBackend::open_pure_rust(corrupt_dir.path(), 4 * 1024 * 1024);
        assert!(
            reopen_err.is_err(),
            "reopening with corrupt record inside durable CodeSlab floor must fail closed"
        );
        assert_eq!(
            std::fs::read(&slab_c).expect("read slab after failed reopen"),
            original_bytes,
            "failed reopen on corrupt durable CodeSlab record must NOT destructively truncate ethrexdb.code"
        );

        // Pass 13 P1-6: Mixed batch containing BOTH valid bytecode (`ACCOUNT_CODES`) AND a
        // malformed `TRANSACTION_LOCATIONS` merge MUST fail closed WITHOUT publishing the bytecode
        // into `CodeSlab` (nor leaving it visible after flush/reopen)!
        let mixed_dir = tempfile::tempdir().expect("tempdir mixed batch rejection");
        {
            let b_mix = EthrexDbPureRustBackend::open_pure_rust(mixed_dir.path(), 4 * 1024 * 1024)
                .expect("open mixed test");
            let (hash_m, enc_m) = encode_code(b"\x60\x11\x60\x22\x01\x00");
            let mut tx = b_mix.begin_write().expect("mixed tx");
            tx.put(ACCOUNT_CODES, hash_m.as_bytes(), &enc_m)
                .expect("stage valid bytecode");
            // Malformed RLP operand for TRANSACTION_LOCATIONS merge fails during history commit!
            tx.merge(
                crate::api::tables::TRANSACTION_LOCATIONS,
                &[0x99; 32],
                &[0xff, 0xff, 0xff],
            )
            .expect("stage malformed merge");
            assert!(
                tx.commit().is_err(),
                "mixed batch with malformed TRANSACTION_LOCATIONS merge must fail commit"
            );
            // Pass 14 P1-1: Retrying `commit()` on the exact same failed batch MUST ALSO fail
            // closed instead of silently committing only bytecode!
            assert!(
                tx.commit().is_err(),
                "retrying commit() on a failed mixed batch must fail closed without committing bytecode"
            );
            assert!(
                b_mix
                    .begin_read()
                    .expect("read")
                    .get(ACCOUNT_CODES, hash_m.as_bytes())
                    .expect("get code")
                    .is_none(),
                "failed mixed batch must NOT publish bytecode into live CodeSlab"
            );
            assert!(
                b_mix
                    .begin_read()
                    .expect("read")
                    .get(ACCOUNT_CODE_METADATA, hash_m.as_bytes())
                    .expect("get meta")
                    .is_none(),
                "failed mixed batch must NOT publish bytecode metadata"
            );
            b_mix.flush().expect("flush after failed mixed batch");
        }
        {
            let b_mix_reopen =
                EthrexDbPureRustBackend::open_pure_rust(mixed_dir.path(), 4 * 1024 * 1024)
                    .expect("reopen mixed test");
            let (hash_m, _) = encode_code(b"\x60\x11\x60\x22\x01\x00");
            assert!(
                b_mix_reopen
                    .begin_read()
                    .expect("read reopen")
                    .get(ACCOUNT_CODES, hash_m.as_bytes())
                    .expect("get code reopen")
                    .is_none(),
                "rejected mixed-batch bytecode must remain absent after flush & reopen"
            );
        }

        // Pass 14 P0-1: Mixed batch with VALID history writes + failing CodeSlab preflight/append
        // MUST fail closed WITHOUT committing the history writes (nor succeeding on retry)!
        let slab_fail_dir = tempfile::tempdir().expect("tempdir mixed slab failure");
        {
            let b_sf =
                EthrexDbPureRustBackend::open_pure_rust(slab_fail_dir.path(), 4 * 1024 * 1024)
                    .expect("open slab fail test");
            let (hash_s1, enc_s1) = encode_code(b"\x60\x33\x60\x44\x01\x00");
            {
                let mut tx = b_sf.begin_write().expect("seed tx");
                tx.put(ACCOUNT_CODES, hash_s1.as_bytes(), &enc_s1)
                    .expect("put seed code");
                tx.commit().expect("commit seed");
            }
            b_sf.flush().expect("flush seed");
            // Truncate `ethrexdb.code` so the mixed batch's CodeSlab phase fails!
            std::fs::OpenOptions::new()
                .write(true)
                .open(slab_fail_dir.path().join(ETHREXDB_CODE_FILENAME))
                .expect("open slab")
                .set_len(64)
                .expect("truncate slab");
            let (hash_s2, enc_s2) = encode_code(b"\x60\x55\x60\x66\x01\x00");
            let mut tx = b_sf.begin_write().expect("mixed slab-fail tx");
            tx.put(
                MISC_VALUES,
                b"canonical_marker_must_not_commit",
                b"block_99",
            )
            .expect("stage valid history write");
            tx.put(ACCOUNT_CODES, hash_s2.as_bytes(), &enc_s2)
                .expect("stage valid bytecode");
            assert!(
                tx.commit().is_err(),
                "mixed batch must fail when CodeSlab fails"
            );
            assert!(
                tx.commit().is_err(),
                "retrying mixed batch after CodeSlab failure must stay failed"
            );
            assert!(
                b_sf.begin_read()
                    .expect("read")
                    .get(MISC_VALUES, b"canonical_marker_must_not_commit")
                    .expect("get marker")
                    .is_none(),
                "valid history writes MUST NOT commit when CodeSlab fails in a mixed batch"
            );
        }

        // Pass 14 P0-3: External CodeSlab paths ending in `.cidx` / `.cidx.tmp` MUST be rejected,
        // and a pre-existing `EDBCODE1` file at `.cidx.tmp` MUST fail closed and NEVER be deleted!
        let aux_outer = tempfile::tempdir().expect("tempdir aux collision");
        let aux_bad_dir = aux_outer.path().join("bad_ext_suffix");
        std::fs::create_dir_all(&aux_bad_dir).expect("mkdir bad_ext_suffix");
        for bad_name in ["ext.cidx", "ext.cidx.tmp"] {
            let h = Arc::new(
                crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                    &aux_bad_dir,
                    4 * 1024 * 1024,
                )
                .expect("open history"),
            );
            let bad_slab = aux_outer.path().join(bad_name);
            let res = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                &aux_bad_dir,
                h,
                4 * 1024 * 1024,
                Some("1".to_string()),
                Some(bad_slab.to_string_lossy().into_owned()),
                &crate::store::EthrexDbConfig::default(),
            );
            assert!(
                res.is_err(),
                "external CodeSlab path ending in reserved suffix '{bad_name}' must be rejected"
            );
        }
        let aux_live_dir = aux_outer.path().join("live_aux_guard");
        std::fs::create_dir_all(&aux_live_dir).expect("mkdir live_aux_guard");
        let aux_b = EthrexDbPureRustBackend::open_pure_rust(&aux_live_dir, 4 * 1024 * 1024)
            .expect("open aux_b");
        let cidx_p = ethrexdb::CodeSlab::index_path_for(&aux_live_dir.join(ETHREXDB_CODE_FILENAME));
        let mut cidx_tmp_os = cidx_p.as_os_str().to_os_string();
        cidx_tmp_os.push(".tmp");
        let cidx_tmp_p = PathBuf::from(cidx_tmp_os);
        std::fs::write(&cidx_tmp_p, b"EDBCODE1_PRIMARY_SLAB_SENTINEL").expect("write fake slab");
        assert!(
            aux_b.flush().is_err(),
            "flush must fail closed when .cidx.tmp contains EDBCODE1 header"
        );
        assert!(
            cidx_tmp_p.exists(),
            "flush must NEVER delete an EDBCODE1 file at .cidx.tmp"
        );
        drop(aux_b);

        // Pass 13 P1-3: If initial metadata `sync_wal()` fails AFTER `tx.commit()` on a fresh
        // datadir (e.g., `durable.bin` or WAL sync failure), `ethrexdb.dat` and `ethrexdb.code`
        // MUST remain intact so reopening the same datadir succeeds cleanly!
        let retry_dir = tempfile::tempdir().expect("tempdir retry after initial sync error");
        {
            let h = Arc::new(
                crate::backend::pure_rust_history::EthrexDbChainHistory::open(
                    retry_dir.path(),
                    4 * 1024 * 1024,
                )
                .expect("open history"),
            );
            // Remove `format.id` right before hybrid open so `tx.commit()` writes the metadata
            // WAL frame and `history.sync_wal()` fails closed on missing `format.id`!
            let fmt_path = retry_dir
                .path()
                .join(crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR)
                .join("format.id");
            let saved_fmt = std::fs::read(&fmt_path).expect("read format.id");
            std::fs::remove_file(&fmt_path).expect("remove format.id");
            let err = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                retry_dir.path(),
                h,
                4 * 1024 * 1024,
                None,
                None,
                &crate::store::EthrexDbConfig::default(),
            );
            assert!(
                err.is_err(),
                "initial hybrid open must fail when history.sync_wal fails"
            );
            assert!(
                retry_dir.path().join(ETHREXDB_STATE_FILENAME).exists(),
                "ethrexdb.dat must be preserved once metadata commit started"
            );
            assert!(
                retry_dir.path().join(ETHREXDB_CODE_FILENAME).exists(),
                "ethrexdb.code must be preserved once metadata commit started"
            );
            // Restore `format.id` and verify reopening the same datadir succeeds cleanly!
            std::fs::write(&fmt_path, &saved_fmt).expect("restore format.id");
        }
        let b_retry = EthrexDbPureRustBackend::open_pure_rust(retry_dir.path(), 4 * 1024 * 1024)
            .expect("reopening datadir after initial metadata sync failure must succeed");
        drop(b_retry);
    }
}
