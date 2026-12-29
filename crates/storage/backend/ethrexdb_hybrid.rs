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
use std::collections::hash_map::Entry;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};
use bytes::Bytes;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES,
    CANONICAL_BLOCK_HASHES, CHAIN_DATA, FULLSYNC_REPLAY, HEADERS, MISC_VALUES,
    STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
};
use crate::api::{
    BulkAccountIter, CanonicalCheckpointAdvance, CanonicalCheckpointOutcome,
    CanonicalCheckpointRequest, CheckpointArchiveHook, CheckpointSeal, ExtendedBlocksSource,
    ExtendedBlocksVisitor, FlatStateSlotOpener, InlineMerkleV2PrefetchHandle,
    InlineMerkleV2PreviewBranch, InlineMerkleV2Session, NativeMptChildRef, NativeSubtreeSummary,
    PinnedSliceResult, PrefixResult, PreviewChainBlock, RocksDbStats, SaveHotPagesOutcome,
    ShardedBulkLoadSession, ShardedFlatStateSource, SpeculativeBatchResult, SstFilterProbe,
    StagedInlineMerkleV2Pivot, StorageBackend, StorageLockedView, StorageReadView,
    StorageWriteBatch, V2BranchGuard, V2BranchLock, V2CommitOutput, V2PreviewBlockRoots,
};
use crate::backend::chain_history::{CHAIN_HISTORY_TABLES, ChainHistoryStore, RocksDbChainHistory};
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
use ethrexdb::merkle_v2::{MptChildRef as DbMptChildRef, SubtreeSummary as DbSubtreeSummary};
use ethrexdb::{
    AccountHash, AccountState, At, BlockId, BranchError, BranchLimits, BulkConfig, BulkError,
    CodeSlab, Config, Database, EMPTY_TRIE_HASH, EthrexSessionPrefetchHandle, EthrexStateStore,
    FlatBlockUpdate, H256, IoError, KeyTag, LeafDirStats, NibblePath, NodeKey, PageStore,
    PathUpdate, PosixFileStore, ReadSnapshot, RingError, SimArenaLimits, SimChainError,
    SimChainStep, SimStepRoots, SimulationMerkleArena, SlotHash, StateBranch, StateDiff,
    StorageFilterStats, TranslatedEthrexKey, U256 as DbU256, V2BlockCommitSession,
    V6ShardedBulkSession, default_lidx_path, hash_address, hash_slot, keccak256,
    translate_ethrex_key,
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
}

struct FenceSharedGuard {
    fence: Arc<PublicationFence>,
    generation: u64,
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
            }),
            cvar: Condvar::new(),
        }
    }

    fn current_generation(&self) -> u64 {
        self.state.lock().map(|g| g.generation).unwrap_or(0)
    }

    fn acquire_shared(self: &Arc<Self>) -> Result<FenceSharedGuard, StoreError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb publication fence poisoned".to_string()))?;
        while guard.exclusive || guard.exclusive_waiting > 0 {
            guard = self.cvar.wait(guard).map_err(|_| {
                StoreError::Custom("ethrexdb publication fence poisoned".to_string())
            })?;
        }
        guard.active_shared += 1;
        let generation = guard.generation;
        Ok(FenceSharedGuard {
            fence: Arc::clone(self),
            generation,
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
    /// True when the pivot installation was initiated with an attached archive store that must
    /// finish anchoring its pivot checkpoint before this manifest may be retired.
    #[serde(default)]
    requires_archive: bool,
}

fn pivot_manifest_path(dir: &Path) -> PathBuf {
    dir.join(ETHREXDB_PIVOT_MANIFEST_FILENAME)
}

fn prev_state_path(dir: &Path) -> PathBuf {
    dir.join(ETHREXDB_PREV_STATE_FILENAME)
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
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path).map_err(|e| {
            StoreError::Custom(format!(
                "create pivot manifest tmp {}: {e}",
                tmp_path.display()
            ))
        })?;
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
        let _ = std::fs::remove_file(&tmp_path);
        StoreError::Custom(format!(
            "rename pivot manifest {} -> {}: {e}",
            tmp_path.display(),
            final_path.display()
        ))
    })?;
    fsync_dir(dir)?;
    Ok(())
}

fn fsync_dir(dir: &Path) -> Result<(), StoreError> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| StoreError::Custom(format!("fsync dir {}: {e}", dir.display())))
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

fn read_history_durable_canonical_head<H: ChainHistoryStore>(
    history: &H,
) -> Result<Option<(u64, ethrex_common::H256)>, StoreError> {
    let view = history.begin_read()?;
    let Some(latest_bytes) = view.get(
        CHAIN_DATA,
        &chain_data_key(ChainDataIndex::LatestBlockNumber),
    )?
    else {
        return Ok(None);
    };
    let latest = decode_block_number(latest_bytes)?;
    let durable_num = match view.get(MISC_VALUES, FLUSHED_UPTO_KEY)? {
        Some(bytes) => decode_block_number(bytes)?.min(latest),
        None => latest,
    };
    let Some(hash_bytes) = view.get(CANONICAL_BLOCK_HASHES, &durable_num.to_le_bytes())? else {
        return Ok(None);
    };
    let hash = ethrex_common::H256::decode(&hash_bytes)?;
    Ok(Some((durable_num, hash)))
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
/// The target's state snapshot is opened through `begin_snapshot`.
fn live_state_matches_committed_manifest<H: ChainHistoryStore>(
    state_store: &EthrexStateStore,
    history: &H,
    manifest: &PivotInstallManifest,
    begin_snapshot: impl FnOnce(&Database, At) -> ethrexdb::Result<ReadSnapshot>,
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
    if begin_snapshot(db, At::BlockHash(target.hash)).is_ok_and(|snap| snap.block() == target) {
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
fn is_pivot_manifest_committed<H: ChainHistoryStore>(
    history: &H,
    manifest: &PivotInstallManifest,
) -> Result<bool, StoreError> {
    let view = history.begin_read()?;
    // Snap canonical publication atomically deletes `SNAP_RECOVERY_IN_PROGRESS_KEY` in the same
    // sidecar write batch. While that marker is still present on disk, this pivot installation
    // has NOT committed — even if `target_block_number` was already a canonical ancestor.
    if view
        .get(MISC_VALUES, crate::store::SNAP_RECOVERY_IN_PROGRESS_KEY)?
        .is_some()
    {
        return Ok(false);
    }
    let history_head = read_history_durable_canonical_head(history)?;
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
            let canon_at_target = view
                .get(
                    CANONICAL_BLOCK_HASHES,
                    &manifest.target_block_number.to_le_bytes(),
                )?
                .and_then(|bytes| ethrex_common::H256::decode(&bytes).ok());
            let header_present = view.get(HEADERS, &target_hash.encode_to_vec())?.is_some();
            let not_stashed = view
                .get(
                    MISC_VALUES,
                    &crate::store::stashed_accepted_key(target_hash),
                )?
                .is_none();
            Ok(canon_at_target == Some(target_hash) && header_present && not_stashed)
        }
        _ => Ok(false),
    }
}

/// Inspects any on-disk pivot installation manifest. Returns `Ok(true)` when no uncommitted pivot
/// installation is active (cleaning up a stranded manifest + `.prev` backup if RocksDB already
/// committed the pivot or a canonical descendant), or `Ok(false)` when an uncommitted pivot
/// installation is genuinely still in progress.
fn path_try_exists(path: &Path, context: &str) -> Result<bool, StoreError> {
    path.try_exists()
        .map_err(|e| StoreError::Custom(format!("{context} {}: {e}", path.display())))
}

fn try_reconcile_committed_pivot_manifest<H: ChainHistoryStore>(
    dir: &Path,
    history: &H,
    live_state: Option<&EthrexStateStore>,
) -> Result<bool, StoreError> {
    let manifest_path = pivot_manifest_path(dir);
    if !path_try_exists(&manifest_path, "stat pivot manifest")? {
        return Ok(true);
    }
    let raw = match std::fs::read(&manifest_path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "read pivot manifest {}: {e}",
                manifest_path.display()
            )));
        }
    };
    let manifest: PivotInstallManifest = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::Custom(format!("parse pivot manifest: {e}")))?;
    if manifest.requires_archive {
        return Err(StoreError::Custom(format!(
            "cannot retire archive-bound pivot installation manifest for block {} without archive \
             attached; restart with --archive to complete pivot recovery",
            manifest.target_block_number
        )));
    }
    if !is_pivot_manifest_committed(history, &manifest)? {
        return Ok(false);
    }
    if let Some(state_store) = live_state
        // Before any backend is open, so nothing counts this snapshot.
        && !live_state_matches_committed_manifest(state_store, history, &manifest, |db, at| {
            db.begin_read(at)
        })?
    {
        return Ok(false);
    }
    let prev_path = prev_state_path(dir);
    // Fsync the sidecar WAL containing the canonical FCU and `flushed_upto` marker BEFORE removing
    // either recovery file so power loss can never lose canonical commit metadata while leaving
    // neither manifest nor `.prev` available.
    StorageBackend::sync_wal(history)?;
    info!(
        target_block = manifest.target_block_number,
        target_hash = %ethrex_common::H256::from(manifest.target_block_hash),
        "Reconciling stranded completed pivot installation manifest before checkpointing"
    );
    remove_file_if_exists(&prev_path)?;
    remove_file_if_exists(&manifest_path)?;
    fsync_dir(dir)?;
    Ok(true)
}

fn recover_incomplete_pivot_installation<H: ChainHistoryStore>(
    dir: &Path,
    history: &H,
    defer_committed_cleanup: bool,
) -> Result<Option<(u64, ethrex_common::H256, ethrex_common::H256)>, StoreError> {
    // Clean up any leftover temporary manifest or backup copy files from a crash mid-write using
    // the exact shared numeric predicate so unrelated operator files are NEVER deleted.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && crate::is_ethrexdb_pivot_temp_filename(name)
            {
                let _ = remove_file_if_exists(&entry.path());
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
        // No pending installation; remove any leftover `.prev` backup from a crash right after
        // manifest deletion.
        let prev_exists = prev_path.try_exists().map_err(|e| {
            StoreError::Custom(format!(
                "stat previous state backup {}: {e}",
                prev_path.display()
            ))
        })?;
        if prev_exists {
            remove_file_if_exists(&prev_path)?;
            fsync_dir(dir)?;
        }
        return Ok(None);
    }

    let raw = std::fs::read(&manifest_path).map_err(|e| {
        StoreError::Custom(format!(
            "read pivot manifest {}: {e}",
            manifest_path.display()
        ))
    })?;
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
    // Never accept a manifest as committed solely because the sidecar already names the
    // target block (e.g., after an abandoned competing pivot A left a pending manifest and a retry
    // staged already-canonical target B and crashed before rename). Positively verify that the live
    // `ethrexdb.dat` file itself actually holds `target_block`.
    let live_matches_target = if history_reached_target
        && path_try_exists(
            &live_path,
            "stat live ethrexdb during completed pivot verification",
        )? {
        matches!(
            validate_ethrexdb_file_head(&live_path, target_block)?,
            EthrexDbHeadCheck::Matches
        )
    } else {
        false
    };

    if history_reached_target && live_matches_target {
        if manifest.requires_archive && !defer_committed_cleanup {
            return Err(StoreError::Custom(format!(
                "database has a pending archive-bound SnapSync pivot installation at block {} \
                 ({target_hash:#x}); refusing to open without --archive (restart with --archive \
                 so archive pivot initialization can finish before retiring the manifest)",
                manifest.target_block_number
            )));
        }
        StorageBackend::sync_wal(history)?;
        info!(
            target_block = manifest.target_block_number,
            target_hash = %target_hash,
            phase = %manifest.phase,
            defer_committed_cleanup,
            "Recovering completed pivot installation: RocksDB and live ethrexdb.dat reached target; keeping new ethrexdb.dat"
        );
        if !defer_committed_cleanup {
            remove_file_if_exists(&prev_path)?;
            remove_file_if_exists(&manifest_path)?;
            fsync_dir(dir)?;
        }
        return Ok(Some((
            manifest.target_block_number,
            target_hash,
            ethrex_common::H256::from(manifest.target_state_root),
        )));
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
        match validate_ethrexdb_file_head(&prev_path, expected_prev)? {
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
                ethrexdb::remove_delta_run_sidecars(&live_path).map_err(map_db_err)?;
                std::fs::rename(&prev_path, &live_path).map_err(|e| {
                    StoreError::Custom(format!(
                        "restore previous ethrexdb {} -> {}: {e}",
                        prev_path.display(),
                        live_path.display()
                    ))
                })?;
                fsync_file_and_parent(&live_path, dir)?;
            }
            EthrexDbHeadCheck::Mismatch | EthrexDbHeadCheck::Corrupt(_) => {
                // Never overwrite an intact live database with an invalid or truncated backup.
                let live_status =
                    if path_try_exists(&live_path, "stat live ethrexdb during pivot recovery")? {
                        Some(validate_ethrexdb_file_head(&live_path, expected_prev)?)
                    } else {
                        None
                    };
                match live_status {
                    Some(EthrexDbHeadCheck::Matches) => {
                        warn!(
                            prev_path = %prev_path.display(),
                            "Discarding invalid/truncated backup; live ethrexdb.dat already matches previous generation"
                        );
                        remove_file_if_exists(&prev_path)?;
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
    } else if manifest.has_prev {
        let live_status =
            if path_try_exists(&live_path, "stat live ethrexdb during pivot recovery")? {
                Some(validate_ethrexdb_file_head(&live_path, expected_prev)?)
            } else {
                None
            };
        match live_status {
            Some(EthrexDbHeadCheck::Matches) => {}
            Some(EthrexDbHeadCheck::Corrupt(live_err)) => return Err(live_err),
            Some(EthrexDbHeadCheck::Mismatch) | None => {
                return Err(StoreError::Custom(format!(
                    "incomplete pivot recovery failed: missing backup {} and live {} does not match recorded previous generation {:?}",
                    prev_path.display(),
                    live_path.display(),
                    expected_prev
                )));
            }
        }
    }
    remove_file_if_exists(&manifest_path)?;
    fsync_dir(dir)?;
    Ok(None)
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
        ethrexdb::DbError::Ring(RingError::OverlayBudgetExceeded { used, budget }) => {
            StoreError::OverlayBudgetExceeded { used, budget }
        }
        other => StoreError::Custom(format!("ethrexdb: {other}")),
    }
}

/// [`map_db_err`] for opening the CodeSlab `slab`, which says what to do about one that may be
/// missing writes: only the operator can tell when the disk can be trusted again.
fn map_code_slab_err(slab: &Path, err: ethrexdb::DbError) -> StoreError {
    match err {
        ethrexdb::DbError::WriterTainted => tainted_code_slab_error(slab),
        other => map_db_err(other),
    }
}

fn tainted_code_slab_error(slab: &Path) -> StoreError {
    StoreError::Custom(format!(
        "refusing to open the EthrexDB CodeSlab {}: a write to it may not have reached the disk, as {} records. Reboot, or unmount the file system, check the storage, and then run `{}` with the options of the node",
        slab.display(),
        code_slab_marker(slab).display(),
        crate::ACK_CODE_SLAB_WRITEBACK_COMMAND
    ))
}

/// Where a failed write to the CodeSlab `slab` is recorded: next to the file itself, which `slab`
/// may be a link to.
fn code_slab_marker(slab: &Path) -> PathBuf {
    let file = std::fs::canonicalize(slab).unwrap_or_else(|_| slab.to_path_buf());
    ethrexdb::CodeSlab::taint_path_for(&file)
}

/// Whether a failed write to the CodeSlab `slab` is recorded. Anything at that path counts, as it
/// does when the CodeSlab is opened.
fn is_code_slab_tainted(slab: &Path) -> Result<bool, StoreError> {
    let marker = code_slab_marker(slab);
    match std::fs::symlink_metadata(&marker) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StoreError::Custom(format!(
            "failed to stat {}: {err}",
            marker.display()
        ))),
    }
}

/// See [`crate::acknowledge_code_slab_writeback`].
pub(crate) fn acknowledge_code_slab_writeback(
    datadir: &Path,
    cfg: &crate::store::EthrexDbConfig,
) -> Result<Vec<PathBuf>, StoreError> {
    let mut slabs = vec![
        datadir.join(ETHREXDB_CODE_FILENAME),
        datadir.join("code.slab"),
    ];
    slabs.extend(external_code_slabs_for::<RocksDbChainHistory>(
        datadir,
        cfg.code_slab_path.as_deref(),
    )?);
    let mut acknowledged = Vec::new();
    for slab in slabs {
        if !is_code_slab_tainted(&slab)? {
            continue;
        }
        ethrexdb::CodeSlab::acknowledge_writeback_recovery(&slab).map_err(|err| {
            StoreError::Custom(format!(
                "failed to acknowledge the recovery of the CodeSlab {}: {err}",
                slab.display()
            ))
        })?;
        acknowledged.push(slab);
    }
    Ok(acknowledged)
}

fn map_diff_err(err: ethrexdb::DiffError) -> StoreError {
    StoreError::Custom(format!("ethrexdb key/diff error: {err}"))
}

fn map_codec_err(err: ethrexdb::CodecError) -> StoreError {
    StoreError::Custom(format!("ethrexdb codec error: {err}"))
}

fn default_sflt_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".sflt");
    PathBuf::from(os)
}

fn auto_lidx_enabled_with_config(config_lidx: Option<bool>) -> Result<bool, StoreError> {
    // Respect the underlying `ethrexdb` disable switch (`ETHREXDB_LIDX`), then `ethrex.toml`.
    Ok(read_env_bool_strict("ETHREXDB_LIDX")?
        .or(config_lidx)
        .unwrap_or(true))
}

#[cfg(test)]
fn auto_lidx_enabled() -> bool {
    auto_lidx_enabled_with_config(None).expect("ETHREXDB_LIDX")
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
fn attach_or_build_leaf_directory(
    db: &Database,
    default_lidx: &Path,
    load_existing: bool,
    save_after_build: bool,
    lidx_enabled: bool,
) {
    if !lidx_enabled || !db.is_format_v2() || db.durable_head().block.state_root == EMPTY_TRIE_HASH
    {
        return;
    }

    // `Database::open` already auto-loads a valid `.lidx` sidecar; avoid loading a duplicate copy.
    if db.leaf_directory_stats().is_some() {
        return;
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
                return;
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
                save_leaf_directory_best_effort(db, default_lidx);
            }
        }
        Err(e) => {
            warn!(
                error = %e,
                "Failed to build ethrexdb .lidx leaf directory; continuing with tree traversal"
            );
        }
    }
}

fn save_leaf_directory_best_effort(db: &Database, default_lidx: &Path) {
    match db.save_leaf_directory(default_lidx) {
        Ok(true) => {
            info!(
                path = %default_lidx.display(),
                "Persisted ethrexdb .lidx leaf directory sidecar"
            );
        }
        Ok(false) => {}
        Err(e) => {
            warn!(
                path = %default_lidx.display(),
                error = %e,
                "Failed to persist ethrexdb .lidx sidecar; in-memory leaf directory remains active"
            );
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

#[cfg(any(target_os = "linux", test))]
fn cgroup_v2_headroom_up_to_root(mount: &Path, relative: &str) -> Option<usize> {
    ["memory.max", "memory.high"]
        .into_iter()
        .filter_map(|limit_file| {
            cgroup_headroom_up_to_root(mount, relative, limit_file, "memory.current")
        })
        .min()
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
                            cgroup_v2_headroom_up_to_root(Path::new("/sys/fs/cgroup"), relative)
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
        let enabled = parse_bool_setting("ETHREXDB_AUTO_SFLT", enabled_raw.map(str::to_string))
            .expect("a flag")
            .unwrap_or(true);
        Self {
            enabled,
            budget_bytes: DEFAULT_AUTO_SFLT_BUDGET_MIB * 1024 * 1024,
            trigger_blocks: DEFAULT_AUTO_SFLT_TRIGGER_BLOCKS,
            max_workers: default_auto_sflt_workers_for(cpus),
        }
    }

    fn from_env_and_config(config_enabled: Option<bool>) -> Result<Self, StoreError> {
        let cpus = ethrex_common::utils::effective_fast_cpus();
        let enabled = read_env_bool_strict("ETHREXDB_AUTO_SFLT")?
            .or(config_enabled)
            .unwrap_or(true);
        Ok(Self {
            enabled,
            budget_bytes: DEFAULT_AUTO_SFLT_BUDGET_MIB * 1024 * 1024,
            trigger_blocks: DEFAULT_AUTO_SFLT_TRIGGER_BLOCKS,
            max_workers: default_auto_sflt_workers_for(cpus),
        })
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

#[derive(Default, Clone)]
struct FoldedFlatUpdates {
    accounts: HashMap<AccountHash, Option<AccountState>>,
    storage: HashMap<AccountHash, HashMap<SlotHash, Option<DbU256>>>,
    wiped_storages: std::collections::HashSet<AccountHash>,
    /// Accounts that received a storage-only write without an explicit account update; if a
    /// subsequent storage wipe clears all staged slots while the account was absent in the base
    /// snapshot, incremental EthrexDB preserves the implicitly created `AccountState::default()`.
    storage_touched_without_info: std::collections::HashSet<AccountHash>,
}

impl FoldedFlatUpdates {
    #[allow(clippy::type_complexity)]
    fn fold(
        &mut self,
        accounts: &[(AccountHash, Option<AccountState>)],
        storage: &[(AccountHash, Vec<(SlotHash, Option<DbU256>)>)],
        wiped_storages: &[AccountHash],
    ) {
        for &acct in wiped_storages {
            self.wiped_storages.insert(acct);
            self.storage.remove(&acct);
        }
        for (acct, state_opt) in accounts {
            if state_opt.is_none() {
                self.wiped_storages.insert(*acct);
                self.storage.remove(acct);
            }
            self.storage_touched_without_info.remove(acct);
            self.accounts.insert(*acct, *state_opt);
        }
        for (acct, slots) in storage {
            if !slots.is_empty() {
                if matches!(self.accounts.get(acct), Some(None)) {
                    // Writing storage to an account deleted in an earlier `apply` recreates it as
                    // `AccountState::default()`, matching `ethrexdb`'s incremental branch semantics.
                    self.accounts.insert(*acct, Some(AccountState::default()));
                } else if !self.accounts.contains_key(acct) {
                    self.storage_touched_without_info.insert(*acct);
                }
            }
            let entry = self.storage.entry(*acct).or_default();
            for &(slot, val_opt) in slots {
                entry.insert(slot, val_opt);
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn to_flat_vecs(
        &self,
        base_branch: &ethrexdb::StateBranch,
    ) -> Result<
        (
            Vec<(AccountHash, Option<AccountState>)>,
            Vec<(AccountHash, Vec<(SlotHash, Option<DbU256>)>)>,
            Vec<AccountHash>,
        ),
        StoreError,
    > {
        let mut accounts: Vec<(AccountHash, Option<AccountState>)> =
            self.accounts.iter().map(|(&a, &s)| (a, s)).collect();
        for &acct in &self.storage_touched_without_info {
            if !self.accounts.contains_key(&acct)
                && self.storage.get(&acct).is_none_or(|slots| slots.is_empty())
            {
                let base_exists = base_branch
                    .snapshot()
                    .account(acct)
                    .map_err(map_db_err)?
                    .is_some();
                if !base_exists {
                    accounts.push((acct, Some(AccountState::default())));
                }
            }
        }
        let storage: Vec<(AccountHash, Vec<(SlotHash, Option<DbU256>)>)> = self
            .storage
            .iter()
            .filter(|(_, slots)| !slots.is_empty())
            .map(|(&a, slots)| (a, slots.iter().map(|(&k, &v)| (k, v)).collect()))
            .collect();
        let wiped_storages: Vec<AccountHash> = self.wiped_storages.iter().copied().collect();
        Ok((accounts, storage, wiped_storages))
    }
}

struct EthrexDbIntermediateRootSession {
    /// Pinned original parent branch (O(1) fork); guarantees cumulative fallback never loses
    /// its parent anchor even if concurrent checkpoints or reorgs advance the canonical ring.
    base_branch: ethrexdb::StateBranch,
    /// Active incremental continuation cursor holding persistent L3 bucket overrides so
    /// per-transaction intermediate roots stay O(|delta|) instead of re-collecting the full
    /// overlay chain. Reset to a fresh cursor after cumulative fallback on depth/overlay limits.
    cursor: Option<ethrexdb::StateBranchCursor>,
    /// Shared isolated worker pool for parallel state-bucket Merkleization on wide deltas.
    branch_executor: ethrexdb::BranchExecutor,
    /// Chronologically folded flat deltas from all committed `apply` calls so fallback against
    /// `base_branch` matches incremental `cursor` across arbitrary `apply` boundaries.
    /// Only updated after an `apply` succeeds, keeping failed calls atomic.
    folded_flat: FoldedFlatUpdates,
    /// Block-local address -> keccak256(address) cache avoiding repeated hashing of hot senders,
    /// contracts, and coinbase across transactions within the same pre-Byzantium block.
    addr_hashes: FxHashMap<ethrex_common::Address, AccountHash>,
    /// Block-local storage slot -> keccak256(slot) cache within the same pre-Byzantium block.
    slot_hashes: FxHashMap<ethrex_common::H256, SlotHash>,
    candidate_number: u64,
    current_root: ethrex_common::H256,
}

impl crate::api::IntermediateRootSession for EthrexDbIntermediateRootSession {
    fn apply(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<ethrex_common::H256, StoreError> {
        if updates.is_empty() {
            return Ok(self.current_root);
        }
        let (delta_accounts, delta_storage, delta_wiped) = collapse_account_updates_to_flat_with(
            updates,
            |address| {
                let hash = self.addr_hashes.entry(*address);
                *hash.or_insert_with(|| hash_address(&address.0))
            },
            |slot| {
                let hash = self.slot_hashes.entry(*slot);
                *hash.or_insert_with(|| hash_slot(&slot.0))
            },
        );
        if delta_accounts.is_empty() && delta_storage.is_empty() && delta_wiped.is_empty() {
            return Ok(self.current_root);
        }
        let mut delta = FlatBlockUpdate {
            parent: self.base_branch.block(),
            block_number: self.candidate_number,
            block_hash: H256::ZERO,
            accounts: delta_accounts,
            storage: delta_storage,
            wiped_storages: delta_wiped,
        };
        if let Some(cursor) = self.cursor.as_mut() {
            delta.parent = cursor.block();
            match cursor.apply_with_executor(&delta, Some(&self.branch_executor)) {
                Ok(state_root) => {
                    let root = ethrex_common::H256::from(state_root.0);
                    self.current_root = root;
                    self.folded_flat
                        .fold(&delta.accounts, &delta.storage, &delta.wiped_storages);
                    return Ok(root);
                }
                Err(
                    ethrexdb::BranchError::DepthLimit { .. }
                    | ethrexdb::BranchError::OverlayLimit { .. },
                ) => {
                    // Fall through to cumulative evaluation against the pinned `base_branch`
                    // using the exact same folded flat deltas.
                }
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "ethrexdb preview branch error: {e}"
                    )));
                }
            }
        }

        let mut candidate_flat = self.folded_flat.clone();
        candidate_flat.fold(&delta.accounts, &delta.storage, &delta.wiped_storages);
        let (accounts, storage, wiped_storages) = candidate_flat.to_flat_vecs(&self.base_branch)?;
        let mut fallback_cursor = self
            .base_branch
            .fork()
            .into_cursor()
            .map_err(|e| StoreError::Custom(format!("ethrexdb preview cursor error: {e}")))?;
        let parent = fallback_cursor.block();
        let state_root = fallback_cursor
            .apply_with_executor(
                &FlatBlockUpdate {
                    parent,
                    block_number: self.candidate_number,
                    block_hash: H256::ZERO,
                    accounts,
                    storage,
                    wiped_storages,
                },
                Some(&self.branch_executor),
            )
            .map_err(|e| StoreError::Custom(format!("ethrexdb preview branch error: {e}")))?;
        let root = ethrex_common::H256::from(state_root.0);
        self.cursor = Some(fallback_cursor);
        self.current_root = root;
        self.folded_flat = candidate_flat;
        Ok(root)
    }
}

/// Collapse ordered Ethereum `AccountUpdate`s into canonical `ethrexdb` flat-update vectors,
/// faithfully preserving producer-order `removed`, `removed_storage`, post-wipe storage writes,
/// and zero-value slot deletions. Shared by canonical commits (`commit_flat_v2_block`) and
/// non-publishing isolated previews (`preview_flat_v2_state_root`, `EthrexDbPreviewBranch`).
#[allow(clippy::type_complexity)]
fn collapse_account_updates_to_flat(
    updates: &[ethrex_common::types::AccountUpdate],
) -> (
    Vec<(AccountHash, Option<AccountState>)>,
    Vec<(AccountHash, Vec<(SlotHash, Option<DbU256>)>)>,
    Vec<AccountHash>,
) {
    collapse_account_updates_to_flat_with(
        updates,
        |address| hash_address(&address.0),
        |slot| hash_slot(&slot.0),
    )
}

/// [`collapse_account_updates_to_flat`], hashing the address of each update, once and in their
/// order, with `hash_account`, and its slots with `hash_storage_slot`, so a caller that needs the
/// hashes too can keep them.
#[allow(clippy::type_complexity)]
fn collapse_account_updates_to_flat_with(
    updates: &[ethrex_common::types::AccountUpdate],
    mut hash_account: impl FnMut(&ethrex_common::Address) -> AccountHash,
    mut hash_storage_slot: impl FnMut(&ethrex_common::H256) -> SlotHash,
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
        let acct_hash = hash_account(&upd.address);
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
            let slot_hash = hash_storage_slot(raw_slot);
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

/// Opens a private branch on the held block `(parent_block_number, parent_block_hash,
/// parent_state_root)`, or `None` when that exact block is not in the readable window.
fn begin_held_block_branch(
    db: &Database,
    parent_block_number: u64,
    parent_block_hash: ethrex_common::H256,
    parent_state_root: ethrex_common::H256,
    limits: BranchLimits,
) -> Result<Option<StateBranch>, StoreError> {
    let expected_parent = BlockId {
        number: parent_block_number,
        hash: H256(parent_block_hash.0),
        state_root: H256(parent_state_root.0),
    };
    match db.begin_branch(At::BlockHash(expected_parent.hash), limits) {
        Ok(b) if b.block() == expected_parent => Ok(Some(b)),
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
                    Ok(b) if b.block() == head => Ok(Some(b)),
                    Ok(_) | Err(ethrexdb::DbError::StateUnavailable) => Ok(None),
                    Err(e) => Err(map_db_err(e)),
                }
            } else {
                Ok(None)
            }
        }
        Err(e) => Err(map_db_err(e)),
    }
}

/// Opens a private simulation arena on the held block `(parent_block_number, parent_block_hash,
/// parent_state_root)`, or `None` when that exact block is not in the readable window.
fn begin_held_block_sim_arena(
    db: &Database,
    parent_block_number: u64,
    parent_block_hash: ethrex_common::H256,
    parent_state_root: ethrex_common::H256,
    limits: SimArenaLimits,
) -> Result<Option<SimulationMerkleArena>, StoreError> {
    let expected_parent = BlockId {
        number: parent_block_number,
        hash: H256(parent_block_hash.0),
        state_root: H256(parent_state_root.0),
    };
    match db.begin_sim_arena(At::BlockHash(expected_parent.hash), limits) {
        Ok(a) if a.block() == expected_parent => Ok(Some(a)),
        Ok(_) | Err(ethrexdb::DbError::StateUnavailable) => {
            // Freshly initialized empty block-0 DBs before genesis hash binding use
            // `H256::ZERO` as their initial block hash.
            let head = db.head_block();
            if parent_block_number == 0
                && head.number == 0
                && head.hash == H256::ZERO
                && head.state_root == expected_parent.state_root
            {
                match db.begin_sim_arena(At::Head, limits) {
                    Ok(a) if a.block() == head => Ok(Some(a)),
                    Ok(_) | Err(ethrexdb::DbError::StateUnavailable) => Ok(None),
                    Err(e) => Err(map_db_err(e)),
                }
            } else {
                Ok(None)
            }
        }
        Err(e) => Err(map_db_err(e)),
    }
}

/// The least a [`SimulationMerkleArena`] charges for an account new to it, and for a storage row
/// it holds. What it really charges, twice the size of its table entry and of its row, is private
/// to `ethrexdb` and larger. Neither is charged again when a later block changes the same account
/// or slot, and an applied block has no fixed cost of its own.
const PREVIEW_MIN_ACCOUNT_BYTES: usize = 128;
const PREVIEW_MIN_SLOT_BYTES: usize = 160;

/// [`InlineMerkleV2PreviewBranch`] over an owned [`SimulationMerkleArena`]. Every block with
/// state changes becomes the next private height after the tip, whatever number the caller's
/// block has: the arena only takes consecutive heights, and the numbers of the caller's blocks
/// may skip the ones that changed nothing.
struct EthrexDbPreviewBranch {
    arena: SimulationMerkleArena,
    /// The arena's own limit, which it checks its estimate against.
    max_arena_bytes: usize,
    /// Whether the arena refused a block it may have applied in part. Its tip is still the last
    /// whole block, but nothing can be applied to it any more.
    poisoned: bool,
    // Declared LAST so `arena` drops BEFORE releasing `.ethrex_datadir.lock`.
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// The least bytes an arena charges for `accounts` accounts and `slots` storage rows it does not
/// hold yet.
fn preview_least_rows_bytes(accounts: usize, slots: usize) -> usize {
    accounts
        .saturating_mul(PREVIEW_MIN_ACCOUNT_BYTES)
        .saturating_add(slots.saturating_mul(PREVIEW_MIN_SLOT_BYTES))
}

/// Whether `update` changes its account at all, as [`collapse_account_updates_to_flat`] sees it.
fn preview_changes_account(update: &ethrex_common::types::AccountUpdate) -> bool {
    update.removed
        || update.removed_storage
        || update.info.is_some()
        || !update.added_storage.is_empty()
}

/// A lower bound on the estimate of any arena that holds a block with `updates`, one per
/// address, whatever it held before: the accounts they change and the storage rows they leave. A
/// slot set to zero leaves none, and neither does a removed account, since
/// [`collapse_account_updates_to_flat`] drops the slots its update carries.
fn preview_least_overlay_bytes(updates: &[ethrex_common::types::AccountUpdate]) -> usize {
    let changed = updates.iter().filter(|u| preview_changes_account(u));
    let (accounts, slots) = changed.fold((0usize, 0usize), |(accounts, slots), update| {
        let written = if update.removed {
            0
        } else {
            let values = update.added_storage.values();
            values.filter(|value| !value.is_zero()).count()
        };
        (accounts.saturating_add(1), slots.saturating_add(written))
    });
    preview_least_rows_bytes(accounts, slots)
}

/// Where `block` stores its parent's hash, or `None` if it does not, or if one of its own updates
/// prevails over that write, which comes first: see [`PreviewChainBlock::into_updates`].
fn preview_parent_hash_write(
    block: &PreviewChainBlock,
) -> Option<(ethrex_common::Address, ethrex_common::H256)> {
    block.parent_hash_slot.filter(|(address, slot)| {
        !block.updates.iter().any(|update| {
            update.address == *address
                && (update.removed
                    || update.removed_storage
                    || update.added_storage.contains_key(slot))
        })
    })
}

/// A storage root an arena gave for an account, the empty-trie root for one that does not exist.
fn preview_storage_root(storage_root: Option<H256>) -> ethrex_common::H256 {
    storage_root.map_or(*ethrex_common::constants::EMPTY_TRIE_HASH, |root| {
        ethrex_common::H256::from(root.0)
    })
}

/// The storage root of `account` in what an arena returns for a step, or `None` if the step did
/// not touch it.
fn preview_touched_root(
    touched: &[(AccountHash, Option<H256>)],
    account: &AccountHash,
) -> Option<Option<H256>> {
    let index = touched
        .binary_search_by_key(account, |(hash, _)| *hash)
        .ok()?;
    touched.get(index).map(|(_, storage_root)| *storage_root)
}

/// `error` of an arena whose estimate may be at most `limit` bytes.
fn map_preview_error(error: BranchError, limit: usize) -> StoreError {
    match error {
        BranchError::OverlayLimit { .. } => StoreError::PreviewOverlayBudgetExceeded { limit },
        other => StoreError::Custom(format!("ethrexdb preview branch error: {other}")),
    }
}

impl EthrexDbPreviewBranch {
    /// Refuses everything once the arena is poisoned, also what would not have reached it.
    fn ensure_usable(&self) -> Result<(), StoreError> {
        if self.poisoned {
            return Err(StoreError::Custom(
                "ethrexdb preview branch error: an earlier block failed part way".to_string(),
            ));
        }
        Ok(())
    }

    /// Refuses a block with `updates` whose rows alone overflow the budget, before the work the
    /// budget is there to bound. Rows the arena already holds cost nothing more, so what it holds
    /// is not added: only the arena can tell whether a smaller block fits.
    fn ensure_block_fits(
        &self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<(), StoreError> {
        let limit = self.max_arena_bytes;
        if preview_least_overlay_bytes(updates) > limit {
            return Err(StoreError::PreviewOverlayBudgetExceeded { limit });
        }
        Ok(())
    }

    /// The error for a block the arena refused, which ends the branch unless it was for its
    /// depth, checked before anything changes.
    fn refused(&mut self, error: BranchError) -> StoreError {
        self.poisoned |= !matches!(error, BranchError::DepthLimit { .. });
        map_preview_error(error, self.max_arena_bytes)
    }

    /// Applies one block of `updates`, not empty, on top of the tip, and also returns the hash of
    /// each update's address, in their order.
    fn apply_updates(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<(SimStepRoots, Vec<AccountHash>), StoreError> {
        self.ensure_block_fits(updates)?;
        let parent = self.arena.block();
        let block_number = next_preview_number(parent.number)?;
        let mut account_hashes = Vec::with_capacity(updates.len());
        let (accounts, storage, wiped_storages) = collapse_account_updates_to_flat_with(
            updates,
            |address| {
                let account_hash = hash_address(&address.0);
                account_hashes.push(account_hash);
                account_hash
            },
            |slot| hash_slot(&slot.0),
        );
        let applied = self.arena.apply_step(&FlatBlockUpdate {
            parent,
            block_number,
            block_hash: H256::ZERO,
            accounts,
            storage,
            wiped_storages,
        });
        let roots = applied.map_err(|e| self.refused(e))?;
        Ok((roots, account_hashes))
    }

    /// [`InlineMerkleV2PreviewBranch::apply_block_chain`] for `blocks` that all change something,
    /// as one chain of the arena.
    fn apply_run(
        &mut self,
        parent_hash: ethrex_common::H256,
        blocks: &[PreviewChainBlock],
        mut block_hash: impl FnMut(
            usize,
            ethrex_common::H256,
        ) -> Result<ethrex_common::H256, StoreError>,
    ) -> Result<Vec<V2PreviewBlockRoots>, StoreError> {
        let mut number = self.arena.block().number;
        let mut steps = Vec::with_capacity(blocks.len());
        // The accounts whose storage roots each block gives.
        let mut named = Vec::with_capacity(blocks.len());
        // The storage roots, before the block being looked at, of the accounts some update names
        // without changing them. The arena leaves those out of what it returns, and once the
        // chain is applied it only knows their last roots.
        let mut unchanged: FxHashMap<AccountHash, Option<H256>> = FxHashMap::default();
        for block in blocks {
            number = next_preview_number(number)?;
            let mut accounts_of_block = Vec::with_capacity(block.updates.len() + 1);
            let (accounts, storage, wiped_storages) = collapse_account_updates_to_flat_with(
                &block.updates,
                |address| {
                    let account_hash = hash_address(&address.0);
                    accounts_of_block.push((*address, account_hash));
                    account_hash
                },
                |slot| hash_slot(&slot.0),
            );
            for (update, (_, account_hash)) in block.updates.iter().zip(&accounts_of_block) {
                if !preview_changes_account(update)
                    && let Entry::Vacant(entry) = unchanged.entry(*account_hash)
                {
                    let storage_root = self.arena.account_storage_root(*account_hash);
                    entry.insert(storage_root.map_err(map_db_err)?);
                }
            }
            let parent_hash_slot = preview_parent_hash_write(block).map(|(address, slot)| {
                let account_hash = hash_address(&address.0);
                if !accounts_of_block.contains(&(address, account_hash)) {
                    accounts_of_block.push((address, account_hash));
                }
                (account_hash, hash_slot(&slot.0))
            });
            named.push(accounts_of_block);
            steps.push(SimChainStep {
                block_number: number,
                block_hash: H256::ZERO,
                accounts,
                storage,
                wiped_storages,
                parent_hash_slot,
            });
        }

        let applied = self
            .arena
            .apply_chain(H256(parent_hash.0), steps, |index, state_root| {
                let hash = block_hash(index, ethrex_common::H256::from(state_root.0))?;
                Ok(H256(hash.0))
            })
            .map_err(|e| match e {
                SimChainError::Branch(e) => self.refused(e),
                SimChainError::Callback(e) => e,
            })?;

        let mut roots = Vec::with_capacity(applied.len());
        for (accounts_of_block, (state_root, touched)) in named.into_iter().zip(applied) {
            if !unchanged.is_empty() {
                for (account_hash, storage_root) in &touched {
                    if let Some(known) = unchanged.get_mut(account_hash) {
                        *known = *storage_root;
                    }
                }
            }
            let storage_roots = accounts_of_block
                .into_iter()
                .map(|(address, account_hash)| {
                    let storage_root = preview_touched_root(&touched, &account_hash)
                        .or_else(|| unchanged.get(&account_hash).copied())
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "ethrexdb preview branch gave no storage root for {address:?}"
                            ))
                        })?;
                    Ok((address, preview_storage_root(storage_root)))
                })
                .collect::<Result<_, StoreError>>()?;
            roots.push((ethrex_common::H256::from(state_root.0), storage_roots));
        }
        Ok(roots)
    }
}

/// The private height after `number`.
fn next_preview_number(number: u64) -> Result<u64, StoreError> {
    number
        .checked_add(1)
        .ok_or_else(|| StoreError::Custom("ethrexdb preview block number overflow".to_string()))
}

impl InlineMerkleV2PreviewBranch for EthrexDbPreviewBranch {
    fn state_root(&self) -> ethrex_common::H256 {
        ethrex_common::H256::from(self.arena.state_root().0)
    }

    fn apply_block(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<ethrex_common::H256, StoreError> {
        self.ensure_usable()?;
        if !updates.is_empty() {
            self.apply_updates(updates)?;
        }
        Ok(self.state_root())
    }

    fn apply_block_with_storage_roots(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<V2PreviewBlockRoots, StoreError> {
        self.ensure_usable()?;
        if updates.is_empty() {
            return Ok((self.state_root(), Vec::new()));
        }
        let ((state_root, touched), account_hashes) = self.apply_updates(updates)?;
        let storage_roots = updates
            .iter()
            .zip(account_hashes)
            .map(|(update, account_hash)| {
                let storage_root = match preview_touched_root(&touched, &account_hash) {
                    Some(storage_root) => storage_root,
                    // An update that changes nothing.
                    None => self
                        .arena
                        .account_storage_root(account_hash)
                        .map_err(map_db_err)?,
                };
                Ok((update.address, preview_storage_root(storage_root)))
            })
            .collect::<Result<_, StoreError>>()?;
        Ok((ethrex_common::H256::from(state_root.0), storage_roots))
    }

    /// Each run of blocks that change something is one chain of the arena, which takes the hash
    /// each block stores from `block_hash` as it goes. The others only have a hash.
    fn apply_block_chain(
        &mut self,
        mut parent_hash: ethrex_common::H256,
        blocks: Vec<PreviewChainBlock>,
        block_hash: &mut dyn FnMut(
            usize,
            ethrex_common::H256,
        ) -> Result<ethrex_common::H256, StoreError>,
    ) -> Result<Vec<V2PreviewBlockRoots>, StoreError> {
        self.ensure_usable()?;
        for block in &blocks {
            self.ensure_block_fits(&block.updates)?;
        }
        let is_empty = |block: &PreviewChainBlock| {
            block.updates.is_empty() && block.parent_hash_slot.is_none()
        };
        let mut roots = Vec::with_capacity(blocks.len());
        for run in blocks.chunk_by(|a, b| is_empty(a) == is_empty(b)) {
            let first = roots.len();
            if run.first().is_some_and(is_empty) {
                let state_root = self.state_root();
                for index in first..first + run.len() {
                    parent_hash = block_hash(index, state_root)?;
                    roots.push((state_root, Vec::new()));
                }
                continue;
            }
            // A run of blocks without changes comes before the next one, and gives its parent hash.
            let applied = self.apply_run(parent_hash, run, |index, state_root| {
                block_hash(first + index, state_root)
            })?;
            roots.extend(applied);
        }
        Ok(roots)
    }

    fn account_storage_root(
        &self,
        address: ethrex_common::Address,
    ) -> Result<Option<ethrex_common::H256>, StoreError> {
        let storage_root = self
            .arena
            .account_storage_root(hash_address(&address.0))
            .map_err(map_db_err)?;
        Ok(storage_root.map(|root| ethrex_common::H256::from(root.0)))
    }

    fn estimated_overlay_bytes(&self) -> usize {
        self.arena.estimated_bytes()
    }

    fn ensure_rows_fit(&self, accounts: usize, slots: usize) -> Result<(), StoreError> {
        self.ensure_usable()?;
        let limit = self.max_arena_bytes;
        let least_bytes = self
            .arena
            .estimated_bytes()
            .saturating_add(preview_least_rows_bytes(accounts, slots));
        if least_bytes > limit {
            return Err(StoreError::PreviewOverlayBudgetExceeded { limit });
        }
        Ok(())
    }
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

fn nibble_path_from_unpacked(nibbles: &[u8]) -> Result<NibblePath, StoreError> {
    if nibbles.len() > 64 {
        return Err(StoreError::Custom(format!(
            "nibble prefix length {} exceeds 64",
            nibbles.len()
        )));
    }
    let mut packed = [0u8; 32];
    for (i, &nib) in nibbles.iter().enumerate() {
        if nib > 0x0f {
            return Err(StoreError::Custom(format!(
                "invalid nibble {nib:#x} at position {i}"
            )));
        }
        if (i & 1) == 0 {
            packed[i >> 1] = nib << 4;
        } else {
            packed[i >> 1] |= nib;
        }
    }
    NibblePath::from_packed_checked(&packed[..nibbles.len().div_ceil(2)], nibbles.len())
        .map_err(|e| StoreError::Custom(format!("invalid nibble path: {e}")))
}

fn convert_mpt_child_ref(r: DbMptChildRef) -> NativeMptChildRef {
    match r {
        DbMptChildRef::Empty => NativeMptChildRef::Empty,
        DbMptChildRef::Hash(h) => NativeMptChildRef::Hash(ethrex_common::H256::from(h.0)),
        DbMptChildRef::Inline { len, bytes } => {
            NativeMptChildRef::Inline(bytes[..usize::from(len)].to_vec())
        }
    }
}

fn compact_path_to_nibbles(p: &ethrexdb::CompactPath) -> Vec<u8> {
    let np = p.to_nibble_path();
    (0..np.len()).map(|i| np.get(i)).collect()
}

fn convert_subtree_summary(summary: &DbSubtreeSummary) -> NativeSubtreeSummary {
    match summary {
        DbSubtreeSummary::Empty => NativeSubtreeSummary::Empty,
        DbSubtreeSummary::SingleLeaf { key, value_rlp } => {
            let np = key.to_nibble_path();
            let h = np
                .prefix_h256()
                .map(|x| ethrex_common::H256::from(x.0))
                .unwrap_or_default();
            NativeSubtreeSummary::SingleLeaf {
                key: h,
                value_rlp: value_rlp.as_slice().to_vec(),
            }
        }
        DbSubtreeSummary::HashedSingleLeaf {
            key,
            leaf_hash,
            child_depth,
        } => {
            let np = key.to_nibble_path();
            let h = np
                .prefix_h256()
                .map(|x| ethrex_common::H256::from(x.0))
                .unwrap_or_default();
            NativeSubtreeSummary::HashedSingleLeaf {
                key: h,
                leaf_hash: ethrex_common::H256::from(leaf_hash.0),
                child_depth: *child_depth,
            }
        }
        DbSubtreeSummary::BranchAt {
            branch_path,
            branch_ref,
        } => NativeSubtreeSummary::BranchAt {
            branch_path: compact_path_to_nibbles(branch_path),
            branch_ref: convert_mpt_child_ref(*branch_ref),
            is_split: false,
            is_colocated_split: false,
            inline_children: None,
        },
        DbSubtreeSummary::SplitBranchAt {
            branch_path,
            branch_ref,
        } => NativeSubtreeSummary::BranchAt {
            branch_path: compact_path_to_nibbles(branch_path),
            branch_ref: convert_mpt_child_ref(*branch_ref),
            is_split: true,
            is_colocated_split: false,
            inline_children: None,
        },
        DbSubtreeSummary::CoLocatedSplitBranchAt {
            branch_path,
            branch_ref,
        } => NativeSubtreeSummary::BranchAt {
            branch_path: compact_path_to_nibbles(branch_path),
            branch_ref: convert_mpt_child_ref(*branch_ref),
            is_split: true,
            is_colocated_split: true,
            inline_children: None,
        },
        DbSubtreeSummary::SplitBranch16 {
            branch_path,
            branch_ref,
            children,
            ..
        } => {
            let converted: [NativeSubtreeSummary; 16] =
                std::array::from_fn(|i| convert_subtree_summary(&children.get_summary(i)));
            NativeSubtreeSummary::BranchAt {
                branch_path: compact_path_to_nibbles(branch_path),
                branch_ref: convert_mpt_child_ref(*branch_ref),
                is_split: true,
                is_colocated_split: false,
                inline_children: Some(Box::new(converted)),
            }
        }
    }
}

/// Shallow depth-3 summary projection: omits recursive `SplitBranch16::children` heap copies
/// because depth-3 checkpoint shards only need each bucket's root commitment.
fn convert_subtree_summary_shallow(s: &DbSubtreeSummary) -> NativeSubtreeSummary {
    match s {
        DbSubtreeSummary::SplitBranch16 {
            branch_path,
            branch_ref,
            ..
        } => NativeSubtreeSummary::BranchAt {
            branch_path: compact_path_to_nibbles(branch_path),
            branch_ref: convert_mpt_child_ref(*branch_ref),
            is_split: true,
            is_colocated_split: false,
            inline_children: None,
        },
        other => convert_subtree_summary(other),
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

/// Where `ETHREXDB_CODE_SLAB_PATH`, or else `config_path`, has databases keep their bytecode.
fn requested_code_slab_path(config_path: Option<&Path>) -> Result<Option<String>, StoreError> {
    if let Some(raw) =
        read_env_utf8_strict("ETHREXDB_CODE_SLAB_PATH")?.filter(|raw| !raw.trim().is_empty())
    {
        return Ok(Some(raw));
    }
    let Some(path) = config_path else {
        return Ok(None);
    };
    let raw = path.to_str().ok_or_else(|| {
        StoreError::Custom(format!(
            "non-UTF-8 storage.ethrexdb.code_slab_path {}",
            path.display()
        ))
    })?;
    Ok((!raw.trim().is_empty()).then(|| raw.to_string()))
}

/// The number in the environment variable `var`, or `None` if it is unset or blank. Anything else
/// is an error, as a default in its place would go unnoticed.
fn read_env_usize_strict(var: &str) -> Result<Option<usize>, StoreError> {
    parse_usize_setting(var, read_env_utf8_strict(var)?)
}

fn parse_usize_setting(var: &str, raw: Option<String>) -> Result<Option<usize>, StoreError> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(None);
    };
    raw.trim()
        .parse()
        .map(Some)
        .map_err(|err| StoreError::Custom(format!("invalid {var} value '{}': {err}", raw.trim())))
}

/// As [`read_env_usize_strict`], for a flag.
fn read_env_bool_strict(var: &str) -> Result<Option<bool>, StoreError> {
    parse_bool_setting(var, read_env_utf8_strict(var)?)
}

fn parse_bool_setting(var: &str, raw: Option<String>) -> Result<Option<bool>, StoreError> {
    match raw.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON") => Ok(Some(true)),
        Some("0" | "false" | "FALSE" | "no" | "NO" | "off" | "OFF") => Ok(Some(false)),
        Some(other) => Err(StoreError::Custom(format!(
            "invalid {var} value '{other}': expected 0/1/true/false/yes/no/on/off"
        ))),
    }
}

/// `ETHREXDB_FLAT_CACHE_MIB`, or else `config`.
pub(crate) fn flat_cache_mib(config: Option<usize>) -> Result<Option<usize>, StoreError> {
    Ok(read_env_usize_strict("ETHREXDB_FLAT_CACHE_MIB")?.or(config))
}

/// `ETHREXDB_MAX_DELTA_RUNS` and `ETHREXDB_MAX_DELTA_BYTES`.
fn env_delta_limits() -> Result<(Option<usize>, Option<usize>), StoreError> {
    Ok((
        read_env_usize_strict("ETHREXDB_MAX_DELTA_RUNS")?,
        read_env_usize_strict("ETHREXDB_MAX_DELTA_BYTES")?,
    ))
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

fn resolve_uring_params(config_workers: Option<usize>) -> Result<(usize, usize), StoreError> {
    #[cfg(target_os = "linux")]
    let queue_depth = RECOMMENDED_ETHREX_BATCH_QUEUE_DEPTH;
    #[cfg(not(target_os = "linux"))]
    let queue_depth = 256;
    #[cfg(target_os = "linux")]
    let default_workers = RECOMMENDED_ETHREX_WORKERS;
    #[cfg(not(target_os = "linux"))]
    let default_workers = 4;
    let workers = read_env_usize_strict("ETHREXDB_WORKERS")?
        .or(config_workers)
        .unwrap_or(default_workers);
    Ok((queue_depth, workers))
}

/// Fails if a setting of the environment, or how `cfg` completes it, cannot be used as it was given.
pub(crate) fn validate_ethrexdb_io_config(
    cfg: &crate::store::EthrexDbConfig,
) -> Result<(), StoreError> {
    let _ = EthrexDbIoMode::from_env_and_config(cfg)?;
    let _ = env_delta_limits()?;
    for number in [
        "ETHREXDB_CACHE_BYTES",
        "ETHREXDB_WORKERS",
        "ETHREXDB_FLAT_CACHE_MIB",
    ] {
        let _ = read_env_usize_strict(number)?;
    }
    for flag in [
        "ETHREXDB_LIDX",
        "ETHREXDB_AUTO_SFLT",
        "ETHREXDB_LIDX_SYNC_REFRESH",
        "ETHREXDB_PIN_BASE_SNAPSHOT",
    ] {
        let _ = read_env_bool_strict(flag)?;
    }
    Ok(())
}

fn probe_dir_writable(dir: &Path, label: &str) -> Result<(), StoreError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe_path = dir.join(format!(
        ".ethrexdb_slab_probe.{}.{nanos}",
        std::process::id()
    ));
    struct SlabProbeCleanup(PathBuf);
    impl Drop for SlabProbeCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _slab_cleanup = SlabProbeCleanup(probe_path.clone());
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
        .map_err(|pe| {
            StoreError::Custom(format!(
                "{label} parent directory {} is not writable: {pe}",
                dir.display()
            ))
        })?;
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
const MANAGED_CODE_SLAB_SENTINEL: &str = "@datadir/code.slab";
const CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL: &str = "@checkpoint/code.slab";

/// `--authrpc.jwtsecret`, `node.key`, or `--ipcpath` before any destructive transition.
pub(crate) fn configured_external_code_slab_paths_with_config(
    datadir: &Path,
    cfg: &crate::store::EthrexDbConfig,
) -> Result<Vec<PathBuf>, StoreError> {
    configured_external_code_slab_paths_for::<RocksDbChainHistory>(
        datadir,
        cfg.code_slab_path.as_deref(),
    )
}

pub(crate) fn configured_external_code_slab_paths_for<H: ChainHistoryStore>(
    datadir: &Path,
    config_code_slab_path: Option<&Path>,
) -> Result<Vec<PathBuf>, StoreError> {
    let slabs = external_code_slabs_for::<H>(datadir, config_code_slab_path)?;
    let mut out = Vec::with_capacity(slabs.len() * 4);
    for normalized in slabs {
        let cidx_path = ethrexdb::CodeSlab::index_path_for(&normalized);
        let mut cidx_tmp_os = cidx_path.as_os_str().to_os_string();
        cidx_tmp_os.push(".tmp");
        let cidx_tmp_path = PathBuf::from(cidx_tmp_os);
        let taint_path = ethrexdb::CodeSlab::taint_path_for(&normalized);
        out.push(normalized);
        out.push(cidx_path);
        out.push(cidx_tmp_path);
        out.push(taint_path);
    }
    Ok(out)
}

/// The CodeSlabs outside `datadir` that the environment, `config_code_slab_path` or the database
/// itself name.
fn external_code_slabs_for<H: ChainHistoryStore>(
    datadir: &Path,
    config_code_slab_path: Option<&Path>,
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

    let effective_slab_raw = requested_code_slab_path(config_code_slab_path)?;
    if let Some(slab_raw) = effective_slab_raw {
        let normalized = normalize(&slab_raw)?;
        ensure_code_slab_path_outside_datadir_conflicts(datadir, &slab_raw, &normalized)?;
        slab_bases.push(normalized);
    }

    // Also inspect any persisted external CodeSlab path in sidecar metadata so restarts without
    // `ETHREXDB_CODE_SLAB_PATH` set still cross-check persisted external slab/index collisions.
    // Operational filesystem/I/O and UTF-8 decode errors fail closed; structural remnant errors
    // return `Ok(None)` so separately authorized corruption/interrupted-wipe recovery stays reachable.
    if let Some(raw) =
        H::read_metadata_value_readonly(datadir, MISC_VALUES, CODE_SLAB_PATH_META_KEY)?
    {
        let s = String::from_utf8(raw).map_err(|err| {
            StoreError::Custom(format!("invalid UTF-8 in persisted CodeSlab path: {err}"))
        })?;
        if s != MANAGED_CODE_SLAB_SENTINEL && s != CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL {
            if s.trim().is_empty() {
                return Err(StoreError::Custom(
                    "persisted CodeSlab path metadata is empty or whitespace-only".to_string(),
                ));
            }
            let normalized = normalize(&s)?;
            ensure_code_slab_path_outside_datadir_conflicts(datadir, &s, &normalized)?;
            slab_bases.push(normalized);
        }
    }

    Ok(slab_bases)
}

/// Refuses to bind a database to the CodeSlab `external` when it is bound to none yet and its
/// managed one, `managed`, holds bytecode: the database would lose the contracts that are there.
fn refuse_to_hide_managed_code_slab(managed: &Path, external: &Path) -> Result<(), StoreError> {
    if external == managed || !path_has_content(managed)? {
        return Ok(());
    }
    Err(StoreError::Custom(format!(
        "refusing to use ETHREXDB_CODE_SLAB_PATH {} while {} holds the bytecode of this database (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB_PATH and storage.ethrexdb.code_slab_path, or move that file there first",
        external.display(),
        managed.display()
    )))
}

fn path_has_content(path: &Path) -> Result<bool, StoreError> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len() > 0),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(StoreError::Custom(format!(
            "failed to stat code slab {}: {err}",
            path.display()
        ))),
    }
}

/// Fails if the environment or `cfg` has databases keep their bytecode elsewhere than in
/// `<datadir>/ethrexdb.code`, or in no CodeSlab. A restored snapshot has it there.
pub(crate) fn require_managed_code_slab(
    cfg: &crate::store::EthrexDbConfig,
) -> Result<(), StoreError> {
    let external = read_env_utf8_strict("ETHREXDB_CODE_SLAB_PATH")?
        .filter(|raw| !raw.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| cfg.code_slab_path.clone());
    if let Some(external) = external {
        return Err(StoreError::Custom(format!(
            "the bytecode goes to <datadir>/{ETHREXDB_CODE_FILENAME}, not to {}: unset ETHREXDB_CODE_SLAB_PATH and storage.ethrexdb.code_slab_path, for the node that will run on the datadir too",
            external.display()
        )));
    }
    let enabled = read_env_utf8_strict("ETHREXDB_CODE_SLAB")?;
    if parse_code_slab_env(enabled.as_deref())?.or(cfg.code_slab) == Some(false) {
        return Err(StoreError::Custom(format!(
            "the bytecode goes to <datadir>/{ETHREXDB_CODE_FILENAME}, which ETHREXDB_CODE_SLAB=0 or storage.ethrexdb.code_slab = false would hide: unset them, for the node that will run on the datadir too"
        )));
    }
    Ok(())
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
    if is_code_slab_tainted(slab_path)? {
        return Err(tainted_code_slab_error(slab_path));
    }
    if len == 0 {
        return Ok(());
    }
    let mut slab_file = std::fs::File::open(slab_path).map_err(|e| {
        StoreError::Custom(format!(
            "CodeSlab {} cannot be opened for reading: {e}",
            slab_path.display()
        ))
    })?;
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
    let computed_crc = crate::utils::crc32c(&hdr[0..60]);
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
                Ok(_) => {}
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

    let effective_slab_raw = requested_code_slab_path(cfg.code_slab_path.as_deref())?;

    let requested_external_slab = match effective_slab_raw {
        Some(raw) => {
            let normalized = normalize(&raw)?;
            ensure_code_slab_path_outside_datadir_conflicts(datadir, &raw, &normalized)?;
            Some(normalized)
        }
        None => None,
    };

    // 2) Inspect persisted CodeSlab binding in sidecar RocksDB metadata (strictly read-only)
    //    unless an authorized pending datadir reset will wipe existing metadata before open.
    let managed_code_path = datadir.join(ETHREXDB_CODE_FILENAME);
    let mut external_bases: Vec<PathBuf> = Vec::new();
    let mut check_managed_slab = requested_external_slab.is_none();
    let mut persisted_bound_managed = false;
    let mut bound = false;
    if let Some(ref req) = requested_external_slab {
        external_bases.push(req.clone());
    }
    if !ignore_persisted_metadata
        && datadir.is_dir()
        && let Some(raw) = RocksDbChainHistory::read_metadata_value_readonly(
            datadir,
            MISC_VALUES,
            CODE_SLAB_PATH_META_KEY,
        )?
    {
        let s = String::from_utf8(raw).map_err(|err| {
            StoreError::Custom(format!("invalid UTF-8 in persisted CodeSlab path: {err}"))
        })?;
        let (persisted_path, is_checkpoint_managed, is_external) =
            if s == CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL {
                (managed_code_path.clone(), true, false)
            } else if s == MANAGED_CODE_SLAB_SENTINEL {
                (managed_code_path.clone(), false, false)
            } else if s.trim().is_empty() {
                return Err(StoreError::Custom(
                    "persisted CodeSlab path metadata is empty or whitespace-only".to_string(),
                ));
            } else {
                let normalized = normalize(&s)?;
                ensure_code_slab_path_outside_datadir_conflicts(datadir, &s, &normalized)?;
                (normalized, false, true)
            };

        if explicit_disable_code_slab {
            return Err(StoreError::Custom(format!(
                "refusing to disable EthrexDB CodeSlab while datadir metadata binds persisted slab {} (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                persisted_path.display()
            )));
        }
        if !is_checkpoint_managed
            && let Some(ref requested) = requested_external_slab
            && requested != &persisted_path
        {
            return Err(StoreError::Custom(format!(
                "refusing to switch ETHREXDB_CODE_SLAB_PATH from persisted {} to {} (would hide persisted bytecodes)",
                persisted_path.display(),
                requested.display()
            )));
        }
        if !persisted_path.exists() {
            return Err(StoreError::Custom(format!(
                "persisted EthrexDB CodeSlab {} is missing on disk; refusing to start with hidden bytecodes",
                persisted_path.display()
            )));
        }
        bound = true;
        if is_external {
            if !external_bases.contains(&persisted_path) {
                external_bases.push(persisted_path);
            }
            // Persisted external binding takes precedence over any unrelated managed slab on disk.
            check_managed_slab = false;
        } else {
            check_managed_slab = true;
            persisted_bound_managed = true;
        }
    }

    if !bound
        && !ignore_persisted_metadata
        && let Some(requested) = &requested_external_slab
    {
        refuse_to_hide_managed_code_slab(&managed_code_path, requested)?;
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
                Ok(_) => {
                    #[cfg(unix)]
                    if check_writable
                        && !explicit_disable_code_slab
                        && rustix::fs::access(idx_target, rustix::fs::Access::WRITE_OK).is_err()
                    {
                        return Err(StoreError::Custom(format!(
                            "CodeSlab temporary index path {} is not writable",
                            idx_target.display()
                        )));
                    }
                    #[cfg(not(unix))]
                    let _ = check_writable;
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
    //    - Startup's pre-wipe `probe_ethrexdb_io_capabilities_with_config` unconditionally refuses
    //      disabling CodeSlab when no external slab is configured and a non-empty managed slab
    //      exists on disk (even before an authorized backend/epoch wipe).
    //    - On normal open (not a pre-open wipe), also verify the 64-byte CodeSlab header when
    //      the managed slab is the active slab.
    if requested_external_slab.is_none()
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
pub(crate) fn probe_ethrexdb_io_capabilities_with_config(
    datadir: &Path,
    cfg: &crate::store::EthrexDbConfig,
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
            Ok(_) => {}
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
    //    slabs, and writable parent probe for missing external slabs).
    let code_slab_env = read_env_utf8_strict("ETHREXDB_CODE_SLAB")?;
    let parsed_code_slab = parse_code_slab_env(code_slab_env.as_deref())?.or(cfg.code_slab);
    let explicit_disable_code_slab = parsed_code_slab == Some(false);
    let mut external_slab_path = None;
    let effective_slab_raw = requested_code_slab_path(cfg.code_slab_path.as_deref())?;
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
                Ok(_) => {
                    if require_writable && !explicit_disable_code_slab {
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(idx_target)
                            .map_err(|e| {
                                StoreError::Custom(format!(
                                    "CodeSlab temporary index path {} is not writable: {e}",
                                    idx_target.display()
                                ))
                            })?;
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
                    let mut slab_file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&normalized)
                        .map_err(|e| {
                            StoreError::Custom(format!(
                                "ETHREXDB_CODE_SLAB_PATH {} cannot be opened read-write: {e}",
                                normalized.display()
                            ))
                        })?;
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
                        let computed_crc = crate::utils::crc32c(&hdr[0..60]);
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
    if external_slab_path.is_none() && explicit_disable_code_slab {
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
    let (queue_depth, workers) = resolve_uring_params(cfg.workers)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe_path = datadir.join(format!(".ethrexdb_io_probe.{}.{nanos}", std::process::id()));
    struct ProbeCleanup(PathBuf);
    impl Drop for ProbeCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = ProbeCleanup(probe_path.clone());
    let (store, _effective_mode) = open_page_store_with_params(
        &probe_path,
        PageStoreOpenMode::CreateExclusive,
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
    let mut file = std::fs::File::open(&state_path).map_err(|e| {
        StoreError::Custom(format!(
            "failed to open {} read-only for root inspection: {e}",
            state_path.display()
        ))
    })?;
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
    if !has_current {
        return Ok(false);
    }
    let rocks = RocksDbChainHistory::open_read_only(datadir)?;
    is_pivot_manifest_committed(&rocks, manifest)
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
fn validate_ethrexdb_file_readonly(state_path: &Path) -> crate::EthrexDbStateIntegrity {
    use crate::EthrexDbStateIntegrity;
    use ethrexdb::page::{
        AlignedPage, FORMAT_MAJOR_V3, FORMAT_MAJOR_V4, FanOutPageView, FreeListPage, KvPageView,
        PAGE_SIZE, PageError, RootPage,
    };
    use std::io::{Read as _, Seek as _, SeekFrom};

    let meta = match std::fs::symlink_metadata(state_path) {
        Ok(meta) if !meta.file_type().is_file() => {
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

    let mut file = match std::fs::File::open(state_path) {
        Ok(f) => f,
        Err(e) => {
            return EthrexDbStateIntegrity::HardError {
                reason: format!(
                    "failed to open {} read-only for state validation: {e}",
                    state_path.display()
                ),
            };
        }
    };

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
    let mut surviving_slots: [Option<(RootPage, u16, u32)>; 2] = [None, None];
    let mut all_decoded_uuids: [Option<[u8; 16]>; 2] = [None, None];
    for slot in 0..available_slots {
        let page = match read_page_at(&mut file, slot as u64) {
            Ok(p) => p,
            Err(reason) => return EthrexDbStateIntegrity::HardError { reason },
        };
        match RootPage::decode_with_major_and_features(&page, slot as u64) {
            Ok((root, major, features)) => {
                all_decoded_uuids[slot] = Some(root.db_uuid);
                let req_bytes = root.next_id.saturating_mul(PAGE_SIZE as u64);
                if file_len >= req_bytes {
                    surviving_slots[slot] = Some((root, major, features));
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

    let (winner, format_major, winner_features) = match surviving_slots {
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
        [Some((r0, m0, f0)), Some((r1, m1, f1))] => {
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
                (r1, m1, f1)
            } else {
                (r0, m0, f0)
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

    // If active delta-run sidecars are required by the root feature bit or a `.drun.manifest`
    // exists beside `state_path`, validate the full logical durable head strictly read-only via
    // `Database::open_read_only` (zero locks, zero writes) using the exact same recovery validator
    // as normal startup so `ethrex doctor` never reports healthy on a missing/corrupt segment.
    let delta_sidecar_exists = {
        let mut found = false;
        for suffix in [".drun.manifest", ".drun.manifest.pending"] {
            let mut os = std::ffi::OsString::from(state_path.as_os_str());
            os.push(suffix);
            match Path::new(&os).try_exists() {
                Ok(true) => found = true,
                Ok(false) => {}
                Err(err) => {
                    return EthrexDbStateIntegrity::HardError {
                        reason: format!(
                            "ethrexdb: failed probing delta-run sidecar {}: {err}",
                            Path::new(&os).display()
                        ),
                    };
                }
            }
        }
        found
    };
    let delta_runs_required =
        (winner_features & ethrexdb::page::ROOT_FEATURE_V6_DELTA_RUNS_ACTIVE) != 0;
    if delta_runs_required || delta_sidecar_exists {
        drop(file);
        let ro_store = match ethrexdb::PosixFileStore::open_read_only(state_path) {
            Ok(s) => Arc::new(s),
            Err(err) => {
                return EthrexDbStateIntegrity::HardError {
                    reason: format!(
                        "ethrexdb: failed read-only open of {} during delta-run check: {err}",
                        state_path.display()
                    ),
                };
            }
        };
        let ro_cfg = ethrexdb::Config::default()
            .cache_bytes(4 * 1024 * 1024)
            .async_checkpoint(false)
            .auto_checkpoint(false);
        let ro_db = match ethrexdb::Database::open_read_only(ro_store, ro_cfg) {
            Ok(db) => db,
            Err(err) => {
                let is_corruption = match &err {
                    ethrexdb::DbError::NoValidRoot
                    | ethrexdb::DbError::UuidMismatch
                    | ethrexdb::DbError::Page(_) => true,
                    ethrexdb::DbError::Io(ethrexdb::IoError::CorruptPage(_)) => true,
                    ethrexdb::DbError::Io(ethrexdb::IoError::Os(io_err)) => matches!(
                        io_err.kind(),
                        std::io::ErrorKind::InvalidData
                            | std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::NotFound
                    ),
                    _ => false,
                };
                if is_corruption {
                    return EthrexDbStateIntegrity::CorruptResettable {
                        reason: format!(
                            "ethrexdb: delta-run sidecar validation failed for {}: {err}",
                            state_path.display()
                        ),
                    };
                }
                return EthrexDbStateIntegrity::HardError {
                    reason: format!(
                        "ethrexdb: operational I/O error validating delta-run sidecars for {}: {err}",
                        state_path.display()
                    ),
                };
            }
        };
        let logical = ro_db.durable_head().block;
        return EthrexDbStateIntegrity::Ok {
            head: Some((
                ethrex_common::H256::from(winner.genesis_hash.0),
                logical.number,
                ethrex_common::H256::from(logical.hash.0),
                ethrex_common::H256::from(logical.state_root.0),
            )),
        };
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
            let raw = match std::fs::read(&manifest_path) {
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
                    .get_or_insert_with(|| validate_ethrexdb_file_readonly(&live_path))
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
                let prev_verdict = validate_ethrexdb_file_readonly(&prev_path);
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
            } else if manifest.has_prev {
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
                                "incomplete pivot recovery failed in {}: missing backup {} and live {} does not match recorded previous generation block={}",
                                datadir.display(),
                                prev_path.display(),
                                live_path.display(),
                                manifest.prev_block_number
                            ),
                        };
                    }
                }
            }
            return get_live_verdict();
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

    // 2) No pending pivot manifest: validate live `<datadir>/ethrexdb.dat`.
    validate_ethrexdb_file_readonly(&live_path)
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
    CreateExclusive,
}

/// Removes an empty 0-byte file left behind by a failed `IoUringDirectStore::create_new*` or
/// `PosixFileStore::create_new` call (which creates the file before locking/ring-setup/fsync can
/// fail), strictly only when the file is 0 bytes so an existing populated database can never be
/// unlinked. Propagates removal errors other than `NotFound` so callers fail closed on filesystem
/// errors.
fn cleanup_zero_byte_aborted_create(path: &Path) -> Result<(), StoreError> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() == 0 => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StoreError::Custom(format!(
                "failed to clean up 0-byte aborted io_uring create {}: {e}",
                path.display()
            ))),
        },
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StoreError::Custom(format!(
            "failed to stat aborted io_uring create {}: {e}",
            path.display()
        ))),
    }
}

fn open_page_store_with_params(
    path: &Path,
    open_mode: PageStoreOpenMode,
    mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
) -> Result<(Arc<dyn PageStore>, EthrexDbIoMode), StoreError> {
    if open_mode == PageStoreOpenMode::OpenExisting
        && !path_try_exists(path, "stat ethrexdb state file")?
    {
        return Err(StoreError::Custom(format!(
            "ethrexdb state file missing at {}",
            path.display()
        )));
    }
    let existed_before = if open_mode == PageStoreOpenMode::CreateExclusive {
        path_try_exists(path, "stat ethrexdb state file before create")?
    } else {
        true
    };

    #[cfg(target_os = "linux")]
    {
        let skip_uring =
            mode.allows_posix_fallback() && IO_URING_FALLBACK_ACTIVE.load(Ordering::Acquire);
        if !matches!(mode, EthrexDbIoMode::Posix) && !skip_uring {
            let attempt = retry_on_transient_flock(|| match (open_mode, mode) {
                (
                    PageStoreOpenMode::OpenExisting,
                    EthrexDbIoMode::AutoUringBuffered | EthrexDbIoMode::UringBufferedExplicit,
                ) => IoUringDirectStore::open_buffered(path, queue_depth, workers),
                (
                    PageStoreOpenMode::CreateExclusive,
                    EthrexDbIoMode::AutoUringBuffered | EthrexDbIoMode::UringBufferedExplicit,
                ) => IoUringDirectStore::create_new_buffered(path, queue_depth, workers),
                (PageStoreOpenMode::OpenExisting, EthrexDbIoMode::UringDirect) => {
                    IoUringDirectStore::open(path, queue_depth, workers)
                }
                (PageStoreOpenMode::CreateExclusive, EthrexDbIoMode::UringDirect) => {
                    IoUringDirectStore::create_new(path, queue_depth, workers)
                }
                (_, EthrexDbIoMode::Posix) => unreachable!(),
            });
            match attempt {
                Ok(store) => return Ok((Arc::new(store), mode)),
                Err(err)
                    if mode.allows_posix_fallback()
                        && is_io_uring_unavailable_for_fallback(&err) =>
                {
                    note_io_uring_fallback_once(&err);
                    if open_mode == PageStoreOpenMode::CreateExclusive && !existed_before {
                        cleanup_zero_byte_aborted_create(path)?;
                    }
                }
                Err(err) => {
                    if open_mode == PageStoreOpenMode::CreateExclusive && !existed_before {
                        let _ = cleanup_zero_byte_aborted_create(path);
                    }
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
    let store = match retry_on_transient_flock(|| match open_mode {
        PageStoreOpenMode::OpenExisting => PosixFileStore::open(path),
        PageStoreOpenMode::CreateExclusive => PosixFileStore::create_new(path),
    }) {
        Ok(store) => store,
        Err(e) => {
            if open_mode == PageStoreOpenMode::CreateExclusive && !existed_before {
                let _ = cleanup_zero_byte_aborted_create(path);
            }
            return Err(StoreError::Custom(format!("PosixFileStore error: {e}")));
        }
    };
    Ok((Arc::new(store), EthrexDbIoMode::Posix))
}

fn open_page_store(
    path: &Path,
    open_mode: PageStoreOpenMode,
    mode: EthrexDbIoMode,
    config_workers: Option<usize>,
) -> Result<(Arc<dyn PageStore>, EthrexDbIoMode), StoreError> {
    let (queue_depth, workers) = resolve_uring_params(config_workers)?;
    open_page_store_with_params(path, open_mode, mode, queue_depth, workers)
}

static STAGING_NONCE: AtomicU64 = AtomicU64::new(1);

struct StagingFileGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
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
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn fsync_file_and_parent(file_path: &Path, parent_dir: &Path) -> Result<(), StoreError> {
    std::fs::File::open(file_path)
        .and_then(|f| f.sync_all())
        .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", file_path.display())))?;
    std::fs::File::open(parent_dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| StoreError::Custom(format!("fsync dir {}: {e}", parent_dir.display())))?;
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

/// How much state EthrexDB may hold above its durable checkpoint.
#[derive(Clone, Copy)]
struct UnsealedLimits {
    ring_capacity: usize,
    overlay_budget_bytes: usize,
}

/// Host memory from which a bulk ingest gets a larger ring and overlay budget.
const BULK_MIN_HOST_RAM_BYTES: usize = 48 * 1024 * 1024 * 1024;
/// Host memory from which a bulk ingest folds checkpoints into durable delta runs.
const BULK_DELTA_MID_HOST_RAM_BYTES: usize = 32 * 1024 * 1024 * 1024;
const BULK_MAX_DURABLE_DELTA_RUNS: usize = 16;
const BULK_MAX_DURABLE_DELTA_BYTES: usize = 1536 * 1024 * 1024;
const BULK_MID_MAX_DURABLE_DELTA_RUNS: usize = 8;
const BULK_MID_MAX_DURABLE_DELTA_BYTES: usize = 1024 * 1024 * 1024;

/// Block cache of the chain history while blocks are ingested in bulk, which reads little of it.
fn bulk_sidecar_block_cache_bytes(block_cache_size: usize) -> usize {
    const MIB: usize = 1024 * 1024;
    (block_cache_size / 8).clamp(8 * MIB, 64 * MIB)
}

/// What a node on EthrexDB holds in memory by default, each part of it: opening the database
/// takes its defaults from here, so that their sum is what a host has to have room for. An
/// attached archive adds its own RocksDB database to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthrexDbMemoryBudget {
    /// `ETHREXDB_CACHE_BYTES`, or `cache_bytes` of `[storage.ethrexdb]`.
    pub page_cache_bytes: usize,
    /// `ETHREXDB_FLAT_CACHE_MIB`, or `flat_cache_mib` of `[storage.ethrexdb]`.
    pub flat_state: crate::store::FlatStateCacheBudget,
    /// `--code-cache-size`.
    pub code_cache_bytes: u64,
    pub code_slab_cache_bytes: usize,
    pub ring_capacity: usize,
    pub overlay_bytes: usize,
    /// `ETHREXDB_MAX_DELTA_RUNS`.
    pub delta_runs: usize,
    /// `ETHREXDB_MAX_DELTA_BYTES`.
    pub delta_bytes: usize,
    /// [`crate::v6_archive::ARCHIVE_BUFFER_BYTES_ENV`]. None without an archive.
    pub archive_buffer_bytes: usize,
    /// Block caches and write buffers of the RocksDB database that holds the chain history.
    pub chain_history_bytes: usize,
    /// [`crate::history_file::HISTORY_FRAME_CACHE_BYTES_ENV`].
    pub history_frame_cache_bytes: usize,
}

impl EthrexDbMemoryBudget {
    /// The defaults of a host that lets this process use `memory_limit` bytes.
    ///
    /// An archive brings a second database and the reverse diffs that wait for it, beside a
    /// consensus client on the same host, so with `archive_attached` the caches give up more than
    /// that takes: a 64 GiB host keeps 8 GiB of pages, 2 GiB of flat state and 1 GiB of bytecode,
    /// and one with less than 48 GiB half of each cache it would have without an archive. From
    /// 112 GiB on there is room for both.
    pub fn for_host(
        memory_limit: Option<usize>,
        archive_attached: bool,
        bulk_ingest: bool,
    ) -> Self {
        use crate::{backend::rocksdb, store};
        const MIB: usize = 1024 * 1024;
        const GIB: usize = 1024 * MIB;

        let mut page_cache_bytes = default_ethrexdb_cache_bytes_for(memory_limit);
        let mut flat_state = store::ethrexdb_flat_state_cache_budget_for(memory_limit);
        // EthrexDB reads bytecode from its CodeSlab through a cache of its own
        // (`code_slab_cache_bytes`), so a constrained host caches less of it here.
        let mut code_cache_bytes =
            if memory_limit.is_none_or(|limit| limit <= store::CONSTRAINED_MEMORY_MAX_BYTES) {
                512 * MIB as u64
            } else {
                store::code_cache_size_for(memory_limit)
            };
        match memory_limit {
            _ if !archive_attached => {}
            Some(limit) if limit >= 112 * GIB => {}
            Some(limit) if limit >= 48 * GIB => {
                page_cache_bytes = 8 * GIB;
                flat_state = store::FlatStateCacheBudget {
                    slot_bytes: 1536 * MIB,
                    account_bytes: 512 * MIB,
                };
                code_cache_bytes = GIB as u64;
            }
            _ => {
                page_cache_bytes /= 2;
                flat_state.slot_bytes /= 2;
                flat_state.account_bytes /= 2;
                code_cache_bytes /= 2;
            }
        }

        let large_bulk =
            bulk_ingest && memory_limit.is_some_and(|limit| limit >= BULK_MIN_HOST_RAM_BYTES);
        let (ring_capacity, overlay_bytes) = if large_bulk {
            (2048, 4 * GIB)
        } else {
            (DEFAULT_RING_CAPACITY, DEFAULT_OVERLAY_BUDGET_BYTES)
        };
        let (delta_runs, delta_bytes) = match memory_limit {
            _ if large_bulk => (BULK_MAX_DURABLE_DELTA_RUNS, BULK_MAX_DURABLE_DELTA_BYTES),
            Some(limit) if bulk_ingest && limit >= BULK_DELTA_MID_HOST_RAM_BYTES => (
                BULK_MID_MAX_DURABLE_DELTA_RUNS,
                BULK_MID_MAX_DURABLE_DELTA_BYTES,
            ),
            _ => (0, 0),
        };

        let block_cache_size = store::rocksdb_block_cache_size_beside_flat_state_for(memory_limit);
        let block_caches = if bulk_ingest {
            bulk_sidecar_block_cache_bytes(block_cache_size)
        } else {
            let (hot, cold) =
                rocksdb::archival_sidecar_block_cache_bytes(block_cache_size, memory_limit);
            hot + cold
        };
        Self {
            page_cache_bytes,
            flat_state,
            code_cache_bytes,
            code_slab_cache_bytes: DEFAULT_CODE_SLAB_CACHE_BYTES,
            ring_capacity,
            overlay_bytes,
            delta_runs,
            delta_bytes,
            archive_buffer_bytes: if archive_attached {
                crate::v6_archive::default_archive_buffer_bytes(memory_limit, bulk_ingest)
            } else {
                0
            },
            chain_history_bytes: block_caches + rocksdb::db_write_buffer_size_for(memory_limit),
            history_frame_cache_bytes: crate::history_file::DEFAULT_HISTORY_FRAME_CACHE_BYTES,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        [
            self.page_cache_bytes,
            self.flat_state.slot_bytes,
            self.flat_state.account_bytes,
            self.code_slab_cache_bytes,
            self.overlay_bytes,
            self.delta_bytes,
            self.archive_buffer_bytes,
            self.chain_history_bytes,
            self.history_frame_cache_bytes,
        ]
        .into_iter()
        .map(|bytes| bytes as u64)
        .fold(self.code_cache_bytes, u64::saturating_add)
    }
}

/// What [`EthrexDbHybridBackend::flush_or_checkpoint_canonical`] seals.
enum CheckpointTarget<'a> {
    /// The newest canonical block whose data is on disk, or the newest canonical ancestor of
    /// the blocks being extended that the store gave, when that is older.
    CanonicalTip,
    /// This block, if it is canonical, unless it is past the newest canonical ancestor of a
    /// block being extended that the store gave.
    Block(ethrex_common::H256),
    /// A block below the canonical tip, picked as the request says.
    BelowCanonicalTip(&'a CanonicalCheckpointRequest<'a>),
}

#[derive(Clone, Copy)]
struct SelectedCheckpoint {
    number: u64,
    hash: ethrex_common::H256,
    canonical_head: u64,
}

/// How many times a [`CanonicalCheckpointRequest`] picks its target again because a block was
/// registered as being extended while it picked one, before it gives up.
const MAX_CHECKPOINT_SELECTIONS: usize = 8;

enum CheckpointReservation<'a> {
    Reserved(SelectedCheckpoint, InFlightCheckpointGuard<'a>),
    NothingEligible,
    NotAdmitted,
    /// See [`CanonicalCheckpointOutcome::DeferredByContention`].
    Contended,
}

/// Withdraws the reservation of a checkpoint's target when it drops, which is after the target
/// was sealed, or after `sealed_rollback_floor` covers it, unless nothing was sealed. Armed as
/// the target is published (see [`EthrexDbHybridBackend::publish_checkpoint_target`]), so a
/// panic at any point after that withdraws it too.
struct InFlightCheckpointGuard<'a> {
    floor: &'a AtomicU64,
    target: &'a Mutex<Option<(u64, ethrex_common::H256)>>,
}

impl Drop for InFlightCheckpointGuard<'_> {
    fn drop(&mut self) {
        self.floor.store(0, Ordering::Release);
        // A panic while the target was being published poisons its lock, and must not leave the
        // target reserved.
        *self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Number of the newest canonical block above `durable` that is `(number, hash)` or one of its
/// ancestors, following stored headers; `None` when the walk reaches `durable` or a header it
/// needs is missing.
fn canonical_ancestor_above(
    view: &dyn StorageReadView,
    mut number: u64,
    mut hash: ethrex_common::H256,
    durable: u64,
) -> Result<Option<u64>, StoreError> {
    while number > durable {
        let canonical = view
            .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
            .map(|bytes| ethrex_common::H256::decode(&bytes))
            .transpose()?;
        if canonical == Some(hash) {
            return Ok(Some(number));
        }
        let Some(header_bytes) = view.get(HEADERS, &hash.encode_to_vec())? else {
            return Ok(None);
        };
        let header = ethrex_common::types::BlockHeader::decode(&header_bytes)?;
        if header.number != number {
            return Ok(None);
        }
        hash = header.parent_hash;
        number -= 1;
    }
    Ok(None)
}

/// The newest block a checkpoint may seal while children are being committed on `extended`:
/// the oldest of their newest canonical ancestors above `durable`, or `durable` for one whose
/// ancestry does not reach the canonical chain above it, as there is no telling where it
/// forked. `None` without such blocks.
fn extended_blocks_bound(
    view: &dyn StorageReadView,
    durable: u64,
    extended: &[(u64, ethrex_common::H256)],
) -> Result<Option<u64>, StoreError> {
    let mut bound: Option<u64> = None;
    for &(number, hash) in extended {
        let fork_point = canonical_ancestor_above(view, number, hash, durable)?.unwrap_or(durable);
        bound = Some(bound.map_or(fork_point, |bound| bound.min(fork_point)));
    }
    Ok(bound)
}

/// Records in `overlay_budget_exhausted` whether the last commit was refused for exceeding the
/// overlay budget.
fn note_commit_result<T>(overlay_budget_exhausted: &AtomicBool, result: &Result<T, StoreError>) {
    match result {
        Ok(_) => overlay_budget_exhausted.store(false, Ordering::Release),
        Err(StoreError::OverlayBudgetExceeded { .. }) => {
            overlay_budget_exhausted.store(true, Ordering::Release)
        }
        Err(_) => {}
    }
}

/// Where a test makes a seal fail.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Copy)]
enum FailingSeal {
    BeforeRootWrite,
    AfterRootWrite,
}

#[cfg(test)]
pub(crate) type CheckpointReservedHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(any(test, feature = "testing"))]
pub type SnapshotOpenHook = Arc<dyn Fn(ethrex_common::H256) + Send + Sync>;

pub struct EthrexDbHybridBackend<H: ChainHistoryStore = RocksDbChainHistory> {
    dir: PathBuf,
    /// Opaque per-instance ownership token verified before finalizing a [`EthrexDbShardedBulkSession`]
    /// or activating a [`StagedEthrexDbPivot`] so cross-backend handoffs fail closed.
    instance_token: Arc<()>,
    history: Arc<H>,
    state_store: ArcSwap<EthrexStateStore>,
    /// Strict global lock hierarchy (never acquire out of order):
    /// `fcu_lock` (async) -> `fcu_commit_lock` (async) -> the guard of
    /// [`CheckpointArchiveHook::enter`] -> `swap_lock` -> `ckpt_lock` -> `v2_branch_lock` ->
    /// `pub_fence` -> `in_flight_ckpt_target` -> the list of blocks being extended that a
    /// [`CanonicalCheckpointRequest`] reads (leaf).
    swap_lock: Mutex<()>,
    pub_fence: Arc<PublicationFence>,
    base_cfg: Config,
    io_mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
    code_slab_enabled: bool,
    code_slab_path: Option<PathBuf>,
    commit_seq: Arc<AtomicU64>,
    /// Serializes explicit synchronous `checkpoint_through` calls so `in_flight_ckpt_floor`
    /// and `in_flight_ckpt_target` always reflect the single active checkpoint target and reset
    /// cleanly on error.
    ckpt_lock: Mutex<()>,
    /// Shared Format v2 branch-mutation and canonical-publication lock. Serializes execution,
    /// reconciliation, rollback, FCU canonical RocksDB commits, and checkpoint target selection.
    v2_branch_lock: V2BranchLock,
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
    /// While holding it, take no lock but the list of blocks being extended, which a canonical
    /// checkpoint reads to reserve its target.
    in_flight_ckpt_target: Mutex<Option<(u64, ethrex_common::H256)>>,
    /// Reads the blocks being extended that the store gave (see
    /// [`StorageBackend::set_inline_merkle_v2_extended_blocks`]), which every checkpoint naming
    /// none of its own reads. Locked only to clone the reader, never while calling it.
    extended_blocks: Mutex<Option<ExtendedBlocksSource>>,
    /// Set when a commit is refused for exceeding the overlay budget, cleared by the next commit
    /// or checkpoint that succeeds.
    overlay_budget_exhausted: Arc<AtomicBool>,
    /// Runs with a checkpoint target reserved, before anything is flushed or sealed, so tests can
    /// hold a checkpoint in flight. No branch lock is held then, except by a copy of the
    /// database, which holds it and the publication fence throughout.
    #[cfg(test)]
    checkpoint_reserved_hook: Mutex<Option<CheckpointReservedHook>>,
    /// Runs with the state root each time a snapshot of a given state is about to open, so
    /// tests can seal that state away in between.
    #[cfg(any(test, feature = "testing"))]
    snapshot_open_hook: Mutex<Option<SnapshotOpenHook>>,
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
    /// The attached archive, which every checkpoint commits to before it seals (see
    /// [`StorageBackend::set_checkpoint_archive_hook`]). Locked only to clone the hook.
    checkpoint_archive: Mutex<Option<Arc<dyn CheckpointArchiveHook>>>,
    /// What the next seal fails with (see [`StorageBackend::fail_next_checkpoint_for_test`]).
    #[cfg(any(test, feature = "testing"))]
    failing_seal: Mutex<Option<FailingSeal>>,
    /// Set during `open` if `recover_incomplete_pivot_installation` confirmed an already-committed
    /// SnapSync pivot whose post-FCU `complete_pivot_installation` was interrupted by a crash.
    recovered_pivot: Option<(u64, ethrex_common::H256, ethrex_common::H256)>,
    /// Lazily initialized isolated worker pool for parallel state-bucket Merkleization inside
    /// `EthrexDbIntermediateRootSession` (zero threads spawned unless pre-Byzantium intermediate
    /// root sessions are used).
    branch_executor: std::sync::OnceLock<ethrexdb::BranchExecutor>,
    /// Microseconds spent in `(code_slab_flush, rocks_wal_sync)` during the most recent canonical
    /// checkpoint preparation.
    last_ckpt_prep_us: Mutex<(u64, u64)>,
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
    lidx_sync_refresh: bool,
    lookahead_in_flight: Arc<std::sync::atomic::AtomicBool>,
    /// EthrexDB state snapshots opened after the backend is open, counted so tests, here and
    /// in the crates above, can check that history-only reads open none.
    #[cfg(any(test, feature = "testing"))]
    state_snapshots_opened: AtomicU64,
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
const DEFAULT_RING_CAPACITY: usize = 512;
/// Default memory budget for the overlays above the durable checkpoint. Heavy blocks can spend
/// it before the ring is full.
const DEFAULT_OVERLAY_BUDGET_BYTES: usize = 1024 * 1024 * 1024;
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
        let (queue_depth, workers) = resolve_uring_params(ethrexdb_cfg.workers)?;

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

        let lidx_enabled = auto_lidx_enabled_with_config(ethrexdb_cfg.lidx)?;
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
        let code_slab_env = read_env_utf8_strict("ETHREXDB_CODE_SLAB")?
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ethrexdb_cfg
                    .code_slab
                    .map(|b| if b { "1" } else { "0" }.to_string())
            });
        let env_code_slab_path_raw =
            requested_code_slab_path(ethrexdb_cfg.code_slab_path.as_deref())?;
        let (code_slab_env, env_code_slab_path_raw) = if ethrexdb_cfg.own_code_slab {
            (None, None)
        } else {
            (code_slab_env, env_code_slab_path_raw)
        };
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
            if let Some(requested) = &env_code_slab_path {
                refuse_to_hide_managed_code_slab(&managed_code_path, requested)?;
            }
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
                .map_err(|err| map_code_slab_err(&slab_path, err))?;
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
            code_slab_path,
            commit_seq: Arc::new(AtomicU64::new(head.number)),
            ckpt_lock: Mutex::new(()),
            v2_branch_lock: V2BranchLock::default(),
            in_flight_ckpt_floor: AtomicU64::new(0),
            sealed_rollback_floor: AtomicU64::new(0),
            in_flight_ckpt_target: Mutex::new(None),
            extended_blocks: Mutex::new(None),
            overlay_budget_exhausted: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            checkpoint_reserved_hook: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            snapshot_open_hook: Mutex::new(None),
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
            checkpoint_archive: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            failing_seal: Mutex::new(None),
            recovered_pivot: None,
            branch_executor: std::sync::OnceLock::new(),
            last_ckpt_prep_us: Mutex::new((0, 0)),
            lidx_enabled,
            read_only: true,
            page_cache_capacity_frames: AtomicUsize::new(page_cache_capacity_frames),
            hot_pages_periodic: HotPagesPeriodicGate::new(),
            lidx_sync_refresh: false,
            lookahead_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(any(test, feature = "testing"))]
            state_snapshots_opened: AtomicU64::new(0),
            _datadir_lock: Some(datadir_lock),
        })
    }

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
        Self::open_with_options_and_config(
            path,
            block_cache_size,
            false,
            crate::MissingArchive::Refuse,
            false,
            ethrexdb_cfg,
        )
    }

    /// Opens the hybrid backend. When `archive_attached` is `true` (an archive will be attached
    /// immediately after open), the default memory budgets leave room for it (see
    /// [`EthrexDbMemoryBudget::for_host`]), and a committed `ethrexdb.pivot_manifest` is left on
    /// disk until the caller finishes initializing the archive and invokes
    /// [`StorageBackend::complete_pivot_installation`], surviving repeated crashes mid-recovery.
    /// When `bulk_ingest` is `true` (`--archive.bulk-ingest`), the metadata RocksDB sidecar is
    /// opened unthrottled so cold FullSync header downloads and high-throughput historical syncs
    /// do not hit L0 write stalls behind the live-tip rate limiter.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        archive_attached: bool,
        bulk_ingest: bool,
    ) -> Result<Self, StoreError> {
        Self::open_with_options_and_config(
            path,
            block_cache_size,
            archive_attached,
            crate::MissingArchive::Refuse,
            bulk_ingest,
            &crate::store::EthrexDbConfig::default(),
        )
    }

    /// [`Self::open_with_options`]. Without `archive_attached`, `missing_archive` says what to do
    /// with a database that has an archive.
    pub fn open_with_options_and_config(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        archive_attached: bool,
        missing_archive: crate::MissingArchive,
        bulk_ingest: bool,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        let code_slab_env = read_env_utf8_strict("ETHREXDB_CODE_SLAB")?
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ethrexdb_cfg
                    .code_slab
                    .map(|b| if b { "1" } else { "0" }.to_string())
            });
        let env_code_slab_path_raw =
            requested_code_slab_path(ethrexdb_cfg.code_slab_path.as_deref())?;
        let (history, history_block_cache_size) = if bulk_ingest {
            let cache = bulk_sidecar_block_cache_bytes(block_cache_size);
            (RocksDbChainHistory::open(path.as_ref(), cache)?, cache)
        } else {
            let history =
                RocksDbChainHistory::open_archival_sidecar(path.as_ref(), block_cache_size)?;
            (history, block_cache_size)
        };
        // Ahead of the recovery of a pivot installation, which deletes the files that an archive
        // that is not there yet needs to start at the pivot.
        let archive_attached =
            archive_attached || missing_archive.check(history.begin_read()?.as_ref())?;
        Self::open_with_owned_history_and_code_slab_env(
            path.as_ref(),
            Arc::new(history),
            history_block_cache_size,
            code_slab_env,
            env_code_slab_path_raw,
            archive_attached,
            bulk_ingest,
            ethrexdb_cfg,
        )
    }

    /// Opens a backend whose unsealed window and overlay budget are small enough for a test to
    /// exhaust.
    #[cfg(any(test, feature = "testing"))]
    pub fn open_with_unsealed_limits_for_test(
        path: impl AsRef<Path>,
        ring_capacity: usize,
        overlay_budget_bytes: usize,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref();
        let history_block_cache_size = 8 * 1024 * 1024;
        let history = Arc::new(RocksDbChainHistory::open_archival_sidecar(
            path,
            history_block_cache_size,
        )?);
        Self::open_with_unsealed_limits(
            path,
            history,
            history_block_cache_size,
            None,
            None,
            false,
            false,
            &crate::store::EthrexDbConfig::default(),
            Some(UnsealedLimits {
                ring_capacity,
                overlay_budget_bytes,
            }),
        )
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
            false,
            &crate::store::EthrexDbConfig::default(),
        )
    }
}

impl<H: ChainHistoryStore> EthrexDbHybridBackend<H> {
    #[inline]
    fn state_store(&self) -> Arc<EthrexStateStore> {
        self.state_store.load_full()
    }

    /// Opens an EthrexDB state snapshot of `db` at `at`. Every snapshot the open backend
    /// opens goes through here, so tests can count them.
    #[inline]
    fn begin_state_snapshot(&self, db: &Database, at: At) -> ethrexdb::Result<ReadSnapshot> {
        #[cfg(any(test, feature = "testing"))]
        self.state_snapshots_opened.fetch_add(1, Ordering::Relaxed);
        db.begin_read(at)
    }

    /// EthrexDB state snapshots opened since the backend was opened. For testing only.
    #[cfg(any(test, feature = "testing"))]
    pub fn state_snapshots_opened(&self) -> u64 {
        self.state_snapshots_opened.load(Ordering::SeqCst)
    }

    /// Accesses the plugged-in [`ChainHistoryStore`] archival sidecar (test-only to preserve
    /// hybrid routing encapsulation).
    #[cfg(test)]
    #[inline]
    pub(crate) fn history_store(&self) -> &H {
        &self.history
    }

    fn begin_snapshot_read_at(&self, at: At) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let store = self.state_store();
        let history_view = self.history.begin_snapshot_read()?;
        let state_snap = match self.begin_state_snapshot(store.database(), at) {
            Ok(snapshot) => snapshot,
            // Never held, or sealed away by a checkpoint since the caller looked.
            Err(ethrexdb::DbError::StateUnavailable) => {
                return Err(match at {
                    At::StateRoot(root) => StoreError::state_unavailable(
                        ethrex_common::H256::from(root.0),
                        "EthrexDB holds no state with this root",
                    ),
                    _ => map_db_err(ethrexdb::DbError::StateUnavailable),
                });
            }
            Err(err) => return Err(map_db_err(err)),
        };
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
            prepared_proofs: LazyPreparedProofs::default(),
            _datadir_lock: self._datadir_lock.clone(),
        }))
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

    pub fn open_with_history_options(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        archive_attached: bool,
    ) -> Result<Self, StoreError> {
        Self::open_with_history_options_and_config(
            path,
            block_cache_size,
            archive_attached,
            &crate::store::EthrexDbConfig::default(),
        )
    }

    pub fn open_with_history_and_config(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        Self::open_with_history_options_and_config(path, block_cache_size, false, ethrexdb_cfg)
    }

    pub fn open_with_history_options_and_config(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        archive_attached: bool,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        let code_slab_env = read_env_utf8_strict("ETHREXDB_CODE_SLAB")?
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ethrexdb_cfg
                    .code_slab
                    .map(|b| if b { "1" } else { "0" }.to_string())
            });
        let env_code_slab_path_raw =
            requested_code_slab_path(ethrexdb_cfg.code_slab_path.as_deref())?;
        Self::open_with_history_and_code_slab_env(
            path.as_ref(),
            block_cache_size,
            code_slab_env,
            env_code_slab_path_raw,
            archive_attached,
            ethrexdb_cfg,
        )
    }

    fn open_with_history_and_code_slab_env(
        path: &Path,
        block_cache_size: usize,
        code_slab_env: Option<String>,
        env_code_slab_path_raw: Option<String>,
        archive_attached: bool,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        // The sidecar sizes its own block caches within `block_cache_size` (see
        // `archival_sidecar_block_cache_bytes`).
        let history = Arc::new(H::open_archival_sidecar(path, block_cache_size)?);
        Self::open_with_owned_history_and_code_slab_env(
            path,
            history,
            block_cache_size,
            code_slab_env,
            env_code_slab_path_raw,
            archive_attached,
            false,
            ethrexdb_cfg,
        )
    }

    /// Internal constructor used once `history` already holds exclusive ownership of `path`
    /// (and by unit tests injecting an isolated temporary-dir test `ChainHistoryStore`).
    #[allow(clippy::too_many_arguments)]
    fn open_with_owned_history_and_code_slab_env(
        path: &Path,
        history: Arc<H>,
        history_block_cache_size: usize,
        code_slab_env: Option<String>,
        env_code_slab_path_raw: Option<String>,
        archive_attached: bool,
        bulk_ingest: bool,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
    ) -> Result<Self, StoreError> {
        Self::open_with_unsealed_limits(
            path,
            history,
            history_block_cache_size,
            code_slab_env,
            env_code_slab_path_raw,
            archive_attached,
            bulk_ingest,
            ethrexdb_cfg,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_with_unsealed_limits(
        path: &Path,
        history: Arc<H>,
        history_block_cache_size: usize,
        code_slab_env: Option<String>,
        env_code_slab_path_raw: Option<String>,
        archive_attached: bool,
        bulk_ingest: bool,
        ethrexdb_cfg: &crate::store::EthrexDbConfig,
        unsealed_limits: Option<UnsealedLimits>,
    ) -> Result<Self, StoreError> {
        // Before anything is created or recovered.
        validate_ethrexdb_io_config(ethrexdb_cfg)?;
        let dir = path.to_path_buf();
        // Safe to recover any incomplete pivot installation and remove leftover staging files
        // once the archival sidecar holds any exclusive datadir lock.
        let recovered_pivot =
            recover_incomplete_pivot_installation(&dir, &*history, archive_attached)?;
        cleanup_stale_staging_files(&dir);

        // Cap default EthrexDB page cache from cgroup/host RAM so 32 GiB SIGMA nodes stay around
        // ~8-10 GiB total RSS instead of inheriting RocksDB's 8.5-12 GiB default block cache.
        let budget = EthrexDbMemoryBudget::for_host(
            crate::store::detected_memory_limit_bytes(),
            archive_attached,
            bulk_ingest,
        );
        let state_cache_bytes = read_env_usize_strict("ETHREXDB_CACHE_BYTES")?
            .or(ethrexdb_cfg.cache_bytes)
            .unwrap_or(budget.page_cache_bytes);
        let UnsealedLimits {
            ring_capacity,
            overlay_budget_bytes,
        } = unsealed_limits.unwrap_or(UnsealedLimits {
            ring_capacity: budget.ring_capacity,
            overlay_budget_bytes: budget.overlay_bytes,
        });
        let (default_delta_runs, default_delta_bytes) = (budget.delta_runs, budget.delta_bytes);
        let (env_delta_runs, env_delta_bytes) = env_delta_limits()?;
        let max_durable_delta_runs = env_delta_runs
            .unwrap_or(default_delta_runs)
            .min(ethrexdb::MAX_DURABLE_DELTA_RUNS);
        let max_durable_delta_bytes = env_delta_bytes.unwrap_or(if max_durable_delta_runs > 0 {
            default_delta_bytes.max(BULK_MID_MAX_DURABLE_DELTA_BYTES)
        } else {
            0
        });
        let max_pending_sealed = DEFAULT_MAX_PENDING_SEALED;
        // Always run explicit checkpoints synchronously on the hybrid backend (`Store` already
        // runs the ones that follow a forkchoice update on its own thread) so `durable_head` and
        // the internal rollback floor never drift apart with hidden pending-sealed overlays.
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
            .overlay_budget_bytes(overlay_budget_bytes)
            .checkpoint_lag(checkpoint_lag)
            .max_pending_sealed(max_pending_sealed)
            .max_durable_delta_runs(max_durable_delta_runs)
            .max_durable_delta_bytes(max_durable_delta_bytes)
            .async_checkpoint(async_ckpt)
            .auto_checkpoint(auto_ckpt)
            .disable_storage_row_cache()
            .preallocate_page_frames(prealloc_frames);

        let storage_row_cache_bytes = cfg.storage_row_cache_bytes;
        let (eff_page_bytes, eff_row_bytes, eff_og_bytes) = cfg.effective_cache_budgets();

        let (queue_depth, workers) = resolve_uring_params(ethrexdb_cfg.workers)?;

        let state_path = dir.join(ETHREXDB_STATE_FILENAME);
        let existed = state_path.exists();
        if !existed {
            let has_legacy_state = history.has_legacy_state_trie()?;
            if has_legacy_state {
                return Err(StoreError::Custom(format!(
                    "refusing to open existing RocksDB state datadir {} with EthrexDB hybrid backend ({} is absent); start with a fresh datadir",
                    dir.display(),
                    state_path.display()
                )));
            }
        }
        // After the check above, so that a RocksDB datadir it refuses keeps all of its tables.
        history.drop_obsolete_cfs(&dir);
        let requested_io_mode = EthrexDbIoMode::from_env_and_config(ethrexdb_cfg)?;
        let (state_store, io_mode) = if existed {
            let (db, effective_mode) = open_existing_database_with_effective_mode(
                &state_path,
                cfg,
                requested_io_mode,
                queue_depth,
                workers,
            )?;
            (Arc::new(EthrexStateStore::new(db)), effective_mode)
        } else {
            let (page_store, effective_mode) = open_page_store(
                &state_path,
                PageStoreOpenMode::CreateExclusive,
                requested_io_mode,
                ethrexdb_cfg.workers,
            )?;
            let genesis = BlockId {
                number: 0,
                hash: H256::ZERO,
                state_root: EMPTY_TRIE_HASH,
            };
            (
                Arc::new(EthrexStateStore::new(Arc::new(
                    Database::create_v6(page_store, cfg, genesis).map_err(map_db_err)?,
                ))),
                effective_mode,
            )
        };

        let lidx_enabled = auto_lidx_enabled_with_config(ethrexdb_cfg.lidx)?;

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

        let pin_base_snapshot = read_env_bool_strict("ETHREXDB_PIN_BASE_SNAPSHOT")?
            .or(ethrexdb_cfg.pin_base_snapshot)
            .unwrap_or(false);
        if pin_base_snapshot {
            // Opened before the backend exists, so nothing counts this snapshot.
            let snap = state_store
                .database()
                .begin_read(At::Head)
                .map_err(map_db_err)?;
            std::mem::forget(snap);
        }

        // Whatever the settings of another database say, one that exists keeps its bytecode where
        // it has it, and a new one never shares the other's file.
        let (code_slab_env, env_code_slab_path_raw) = if ethrexdb_cfg.own_code_slab {
            (code_slab_env.filter(|_| !existed), None)
        } else {
            (code_slab_env, env_code_slab_path_raw)
        };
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
        let env_code_slab_path = env_code_slab_path_raw
            .filter(|v| !v.trim().is_empty())
            .map(|v| normalize_slab_path(PathBuf::from(v)))
            .transpose()?;
        let parsed_code_slab = parse_code_slab_env(code_slab_env.as_deref())?;
        let explicit_disable_code_slab = parsed_code_slab == Some(false);
        let explicit_enable_code_slab = parsed_code_slab == Some(true);

        let code_path = if let Some((ref persisted, is_checkpoint_managed)) = persisted_code_slab {
            if explicit_disable_code_slab {
                return Err(StoreError::Custom(format!(
                    "refusing to disable EthrexDB CodeSlab while datadir metadata binds persisted slab {} (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                    persisted.display()
                )));
            }
            // Self-contained checkpoints bind `@checkpoint/code.slab` to their own copied
            // `code.slab` so reopening a checkpoint in the same live process succeeds even when
            // `ETHREXDB_CODE_SLAB_PATH` points at the live node's external slab. Live datadirs
            // retain strict mismatch protection.
            if !is_checkpoint_managed
                && let Some(ref requested) = env_code_slab_path
                && requested != persisted
            {
                return Err(StoreError::Custom(format!(
                    "refusing to switch ETHREXDB_CODE_SLAB_PATH from persisted {} to {} (would hide persisted bytecodes)",
                    persisted.display(),
                    requested.display()
                )));
            }
            if !persisted.exists() {
                return Err(StoreError::Custom(format!(
                    "persisted EthrexDB CodeSlab {} is missing on disk; refusing to start with hidden bytecodes",
                    persisted.display()
                )));
            }
            persisted.clone()
        } else {
            if let Some(requested) = &env_code_slab_path {
                refuse_to_hide_managed_code_slab(&managed_code_path, requested)?;
            }
            env_code_slab_path.unwrap_or_else(|| managed_code_path.clone())
        };
        let persisted_code_slab_path = persisted_code_slab.map(|(p, _)| p);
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
        if explicit_disable_code_slab && existing_code_slab_non_empty {
            return Err(StoreError::Custom(format!(
                "refusing to disable EthrexDB CodeSlab while non-empty {} exists on disk (would hide persisted bytecodes); unset ETHREXDB_CODE_SLAB or set ETHREXDB_CODE_SLAB=1",
                code_path.display()
            )));
        }
        let enable_code_slab = persisted_code_slab_path.is_some()
            || explicit_enable_code_slab
            || existing_code_slab_non_empty;
        let mut code_slab_stats_opt = None;
        let mut code_slab_path = None;
        if enable_code_slab {
            let st = state_store
                .attach_code_slab(&code_path, DEFAULT_CODE_SLAB_CACHE_BYTES)
                .map_err(|err| map_code_slab_err(&code_path, err))?;
            if persisted_code_slab_path.is_none() {
                let meta_value: String = if code_path == managed_code_path {
                    MANAGED_CODE_SLAB_SENTINEL.to_string()
                } else {
                    normalize_slab_path(code_path.clone())?
                        .to_str()
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "non-UTF-8 CodeSlab path {} cannot be recorded in datadir metadata",
                                code_path.display()
                            ))
                        })?
                        .to_string()
                };
                let mut tx = history.begin_write()?;
                tx.put(MISC_VALUES, CODE_SLAB_PATH_META_KEY, meta_value.as_bytes())?;
                tx.commit()?;
            }
            code_slab_stats_opt = Some(st);
            code_slab_path = Some(code_path);
        }

        let head = state_store.database().head_block();
        let (rocks_hot_cache_bytes, rocks_cold_cache_bytes) =
            crate::backend::rocksdb::archival_sidecar_block_cache_bytes(
                history_block_cache_size,
                crate::store::detected_memory_limit_bytes(),
            );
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
            rocks_hot_cache_bytes,
            rocks_cold_cache_bytes,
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
            AutoSfltConfig::from_env_and_config(
                ethrexdb_cfg.auto_sflt.or(bulk_ingest.then_some(false)),
            )?,
            sflt_loaded,
        ));

        let page_cache_capacity_frames = state_store.database().cache_stats().capacity_frames;

        Ok(Self {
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
            code_slab_enabled: code_slab_stats_opt.is_some(),
            code_slab_path,
            commit_seq: Arc::new(AtomicU64::new(head.number)),
            ckpt_lock: Mutex::new(()),
            v2_branch_lock: V2BranchLock::default(),
            in_flight_ckpt_floor: AtomicU64::new(0),
            sealed_rollback_floor: AtomicU64::new(0),
            in_flight_ckpt_target: Mutex::new(None),
            extended_blocks: Mutex::new(None),
            overlay_budget_exhausted: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            checkpoint_reserved_hook: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            snapshot_open_hook: Mutex::new(None),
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
            checkpoint_archive: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            failing_seal: Mutex::new(None),
            recovered_pivot,
            branch_executor: std::sync::OnceLock::new(),
            last_ckpt_prep_us: Mutex::new((0, 0)),
            lidx_enabled,
            read_only: false,
            page_cache_capacity_frames: AtomicUsize::new(page_cache_capacity_frames),
            hot_pages_periodic: HotPagesPeriodicGate::new(),
            // During bulk historical ingest on hosts with >= 4 GiB total configured EthrexDB
            // cache, skip synchronous `.lidx` rebuilds on every checkpoint unless explicitly
            // forced via `ETHREXDB_LIDX_SYNC_REFRESH=1`.
            lidx_sync_refresh: read_env_bool_strict("ETHREXDB_LIDX_SYNC_REFRESH")?
                .unwrap_or(!(bulk_ingest && state_cache_bytes >= 4 * 1024 * 1024 * 1024)),
            lookahead_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(any(test, feature = "testing"))]
            state_snapshots_opened: AtomicU64::new(0),
            _datadir_lock: None,
        })
    }

    fn get_or_init_branch_executor(&self) -> ethrexdb::BranchExecutor {
        self.branch_executor
            .get_or_init(|| {
                let workers = (ethrex_common::utils::effective_fast_cpus() / 2).clamp(2, 8);
                ethrexdb::BranchExecutor::new(workers, 16)
            })
            .clone()
    }

    /// Acquire-Release coherent read of the effective monotonic rollback floor:
    /// `max(in_flight_ckpt_floor, sealed_rollback_floor, durable_head.number)`.
    #[inline]
    fn effective_rollback_floor(&self, store: &EthrexStateStore) -> u64 {
        let in_flight = self.in_flight_ckpt_floor.load(Ordering::Acquire);
        let sealed = self.sealed_rollback_floor.load(Ordering::Acquire);
        let durable = store.database().durable_head().block.number;
        in_flight.max(sealed).max(durable)
    }

    /// Ensure the active `ethrexdb` head matches `(parent_block_number, parent_block_hash,
    /// parent_state_root)`. If the requested parent is an earlier ancestor inside the unsealed
    /// reorg window (e.g. a 1-block or multi-block reorg), atomically rolls `ethrexdb` back to
    /// that common ancestor before extending. Fails closed if the parent is unknown or sealed,
    /// and, unless `may_roll_back`, if it is not the head.
    fn ensure_parent_head(
        &self,
        store: &EthrexStateStore,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        may_roll_back: bool,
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
        if !may_roll_back {
            return Err(StoreError::Custom(format!(
                "ethrexdb v2 head moved to block {} ({}) before a child of block {parent_block_number} ({parent_block_hash:#x}) could extend it",
                current_head.number, current_head.hash,
            )));
        }
        // Checkpoints reserve their target under the branch lock, so the check below holds
        // through the rollback only under it too.
        if !self.v2_branch_lock.is_held_by_current_thread() {
            return Err(StoreError::Custom(format!(
                "ethrexdb v2 head moved to block {} ({}) while making block {parent_block_number} ({parent_block_hash:#x}) the head without the branch lock",
                current_head.number, current_head.hash,
            )));
        }
        self.check_rollback_keeps_checkpoint_target(parent_block_number, parent_block_hash)?;
        let floor = self.effective_rollback_floor(store);
        if parent_block_number < floor {
            return Err(StoreError::Custom(format!(
                "ethrexdb v2 rollback rejected: target parent {} ({}) is below effective rollback floor {floor} (head={} {})",
                parent_block_number, expected_parent.hash, current_head.number, current_head.hash,
            )));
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

    /// Takes the branch lock, unless this thread holds it, when making the parent the head
    /// rolls EthrexDB back, which must not race a checkpoint reserving its target. Extending the
    /// head takes no lock: the block pipeline begins its session on its merkleization thread
    /// while the pipeline's own thread holds the lock. Taken before `pub_fence`, as the lock
    /// order requires.
    fn lock_branch_unless_extending_head(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
    ) -> Result<Option<V2BranchGuard<'_>>, StoreError> {
        let head = self.state_store().database().head_block();
        let extends_head =
            head == BlockId {
                number: parent_block_number,
                hash: H256(parent_block_hash.0),
                state_root: H256(parent_state_root.0),
            } || (head.number == 0
                && parent_block_number == 0
                && head.hash == H256::ZERO
                && head.state_root == H256(parent_state_root.0));
        if extends_head {
            return Ok(None);
        }
        self.v2_branch_lock.lock_unless_held()
    }

    /// Opens a session committing a child of `(parent_block_number, parent_block_hash,
    /// parent_state_root)`. Unless `may_roll_back`, fails when the parent is not the head rather
    /// than roll back to it, and so never takes the branch lock.
    #[allow(clippy::too_many_arguments)]
    fn begin_v2_session(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_generation: Option<u64>,
        may_roll_back: bool,
    ) -> Result<Box<dyn InlineMerkleV2Session + '_>, StoreError> {
        // Released on return: the session holds no branch lock, so it may finish on any thread.
        let _branch_guard = if may_roll_back {
            self.lock_branch_unless_extending_head(
                parent_block_number,
                parent_block_hash,
                parent_state_root,
            )?
        } else {
            None
        };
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
        self.check_rollback_window(&store, block_number)?;
        let parent = self.ensure_parent_head(
            &store,
            parent_block_number,
            parent_block_hash,
            parent_state_root,
            may_roll_back,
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
            overlay_budget_exhausted: Arc::clone(&self.overlay_budget_exhausted),
        }))
    }

    /// Runs `hook` each time a checkpoint has reserved its target, before it flushes or seals.
    #[cfg(test)]
    pub(crate) fn set_checkpoint_reserved_hook(&self, hook: Option<CheckpointReservedHook>) {
        *self
            .checkpoint_reserved_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Runs `hook` with the state root each time a snapshot of a given state is about to open.
    #[cfg(any(test, feature = "testing"))]
    pub fn set_snapshot_open_hook(&self, hook: Option<SnapshotOpenHook>) {
        *self
            .snapshot_open_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Refuses to make `(number, hash)` the head while a checkpoint has reserved a block that
    /// rolling back to it would discard.
    ///
    /// EthrexDB itself only refuses once the checkpoint has sealed its target, which happens
    /// after the CodeSlab and WAL flushes. A rollback in between would pull the target out from
    /// under the checkpoint. Reservations and rollbacks both run under `v2_branch_lock`, so a
    /// rollback this lets through cannot race a new reservation.
    fn check_rollback_keeps_checkpoint_target(
        &self,
        number: u64,
        hash: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        let Some((target_number, target_hash)) =
            self.inline_merkle_v2_in_flight_checkpoint_target()
        else {
            return Ok(());
        };
        if number > target_number || (number == target_number && hash == target_hash) {
            return Ok(());
        }
        Err(StoreError::Custom(format!(
            "ethrexdb v2 rollback to block {number} ({hash:#x}) conflicts with in-flight EthrexDB checkpoint at block {target_number} ({target_hash:#x})"
        )))
    }

    /// Refuses `block_number` when it would not fit in the unsealed rollback window.
    fn check_rollback_window(
        &self,
        store: &EthrexStateStore,
        block_number: u64,
    ) -> Result<(), StoreError> {
        let durable_number = store.database().durable_head().block.number;
        let window = self.base_cfg.checkpoint_lag.unwrap_or(1) as u64;
        if block_number.saturating_sub(durable_number) > window {
            return Err(StoreError::RollbackWindowFull {
                block_number,
                durable_number,
                window,
            });
        }
        Ok(())
    }

    /// Picks the block a [`CanonicalCheckpointRequest`] seals and reserves it, with canonical
    /// updates locked out by the caller.
    ///
    /// The blocks being extended are read once to pick the target, with their list unlocked
    /// while headers are walked, and again, locked, to reserve it. A block registered in between
    /// would otherwise be sealed past, so when one was, the target is picked again.
    fn reserve_checkpoint_below_canonical_tip(
        &self,
        store: &EthrexStateStore,
        request: &CanonicalCheckpointRequest<'_>,
    ) -> Result<CheckpointReservation<'_>, StoreError> {
        let Some((canonical_head, _)) = read_history_durable_canonical_head(&*self.history)? else {
            return Ok(CheckpointReservation::NothingEligible);
        };
        for _ in 0..MAX_CHECKPOINT_SELECTIONS {
            let mut extended = Vec::new();
            (request.extended_blocks)(&mut |blocks| extended = blocks.to_vec());
            let Some(selected) = self.select_checkpoint_below_canonical_tip(
                store,
                canonical_head,
                request,
                &extended,
            )?
            else {
                // Blocks held by other callers may be all that leave nothing to seal, which
                // lasts only until their children are committed.
                let contended = match request.caller_block {
                    Some(own) if extended.iter().any(|&block| block != own) => self
                        .select_checkpoint_below_canonical_tip(
                            store,
                            canonical_head,
                            request,
                            &[own],
                        )?
                        .is_some(),
                    _ => false,
                };
                return Ok(if contended {
                    CheckpointReservation::Contended
                } else {
                    CheckpointReservation::NothingEligible
                });
            };
            if !(request.admit)()? {
                return Ok(CheckpointReservation::NotAdmitted);
            }
            if let Some(guard) =
                self.publish_checkpoint_target(selected, &extended, request.extended_blocks)?
            {
                return Ok(CheckpointReservation::Reserved(selected, guard));
            }
        }
        Ok(CheckpointReservation::Contended)
    }

    /// Calls `f` with the blocks being extended that the store gave, their list locked
    /// meanwhile, or with none before it gave any.
    fn visit_extended_blocks(&self, f: &mut ExtendedBlocksVisitor<'_>) {
        let source = self
            .extended_blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match source {
            Some(source) => source(f),
            None => f(&[]),
        }
    }

    /// Picks and reserves the canonical tip as the block a checkpoint seals, with canonical
    /// updates locked out by the caller, as [`CheckpointTarget::CanonicalTip`] picks it. While
    /// children are being committed on blocks the store gave (see
    /// [`StorageBackend::set_inline_merkle_v2_extended_blocks`]), it picks the newest canonical
    /// ancestor of all of them instead when that is older, or nothing when that is not above
    /// the durable head. The blocks are read as [`Self::reserve_checkpoint_below_canonical_tip`]
    /// reads them, so a block registered while the target is picked is not missed; when they
    /// keep being registered, nothing is sealed.
    fn reserve_canonical_tip_checkpoint(
        &self,
        store: &EthrexStateStore,
    ) -> Result<Option<(SelectedCheckpoint, InFlightCheckpointGuard<'_>)>, StoreError> {
        for _ in 0..MAX_CHECKPOINT_SELECTIONS {
            let mut extended = Vec::new();
            self.visit_extended_blocks(&mut |blocks| extended = blocks.to_vec());
            let Some(tip) = self.select_canonical_checkpoint_target_under_branch_lock(
                store,
                &CheckpointTarget::CanonicalTip,
            )?
            else {
                return Ok(None);
            };
            let selected = if extended.is_empty() {
                tip
            } else {
                let durable = store.database().durable_head().block.number;
                let view = self.history.begin_read()?;
                match extended_blocks_bound(view.as_ref(), durable, &extended)? {
                    Some(bound) if bound < tip.number => {
                        let Some(hash) = (bound > durable)
                            .then(|| self.sealable_canonical_block(store, view.as_ref(), bound))
                            .transpose()?
                            .flatten()
                        else {
                            return Ok(None);
                        };
                        SelectedCheckpoint {
                            number: bound,
                            hash,
                            canonical_head: tip.canonical_head,
                        }
                    }
                    _ => tip,
                }
            };
            if let Some(guard) = self.publish_checkpoint_target(selected, &extended, &|f| {
                self.visit_extended_blocks(f)
            })? {
                return Ok(Some((selected, guard)));
            }
        }
        Ok(None)
    }

    /// Reserves `selected`, the block a checkpoint through a given block or a copy of the
    /// database seals, with canonical updates locked out by the caller, unless sealing it would
    /// seal past the newest canonical ancestor of a block that a child is being committed on
    /// (see [`StorageBackend::set_inline_merkle_v2_extended_blocks`]): it then fails with
    /// [`StoreError::CheckpointConflictsWithHeldBlock`], as it does when such blocks keep being
    /// registered while it is checked. The blocks are read as
    /// [`Self::reserve_checkpoint_below_canonical_tip`] reads them, so a block registered while
    /// the ancestors are looked up is not missed.
    fn reserve_checkpoint_through_block(
        &self,
        store: &EthrexStateStore,
        selected: SelectedCheckpoint,
    ) -> Result<InFlightCheckpointGuard<'_>, StoreError> {
        let conflict = || StoreError::CheckpointConflictsWithHeldBlock {
            block_number: selected.number,
        };
        let durable = store.database().durable_head().block.number;
        let view = self.history.begin_read()?;
        for _ in 0..MAX_CHECKPOINT_SELECTIONS {
            let mut extended = Vec::new();
            self.visit_extended_blocks(&mut |blocks| extended = blocks.to_vec());
            if extended_blocks_bound(view.as_ref(), durable, &extended)?
                .is_some_and(|bound| bound < selected.number)
            {
                return Err(conflict());
            }
            if let Some(guard) = self.publish_checkpoint_target(selected, &extended, &|f| {
                self.visit_extended_blocks(f)
            })? {
                return Ok(guard);
            }
        }
        Err(conflict())
    }

    /// Reserves `selected` as the target of the checkpoint in flight until the returned guard
    /// drops, or gives `None`, with nothing reserved, when `visit` calls its visitor with a block
    /// that is not among `extended`, the blocks being extended that `selected` was picked by.
    fn publish_checkpoint_target(
        &self,
        selected: SelectedCheckpoint,
        extended: &[(u64, ethrex_common::H256)],
        visit: &dyn Fn(&mut ExtendedBlocksVisitor<'_>),
    ) -> Result<Option<InFlightCheckpointGuard<'_>>, StoreError> {
        // Declared before the lock on the target is taken, so that a panic in `visit` releases
        // the lock before the guard takes it to withdraw the reservation.
        let mut reservation = None;
        let mut target_guard = self
            .in_flight_ckpt_target
            .lock()
            .map_err(|_| StoreError::LockError)?;
        visit(&mut |blocks| {
            if blocks.iter().all(|block| extended.contains(block)) {
                reservation.get_or_insert_with(|| InFlightCheckpointGuard {
                    floor: &self.in_flight_ckpt_floor,
                    target: &self.in_flight_ckpt_target,
                });
                self.in_flight_ckpt_floor
                    .store(selected.number, Ordering::Release);
                *target_guard = Some((selected.number, selected.hash));
            }
        });
        drop(target_guard);
        Ok(reservation)
    }

    /// Runs the hook of [`Self::set_checkpoint_reserved_hook`], if one is set.
    #[cfg(test)]
    fn run_checkpoint_reserved_hook(&self) {
        let hook = self
            .checkpoint_reserved_hook
            .lock()
            .ok()
            .and_then(|hook| hook.clone());
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Picks the block a [`CanonicalCheckpointRequest`] seals, with canonical updates locked out
    /// by the caller. `canonical_head` is the newest canonical block whose data is on disk, and
    /// `extended` the blocks that children are being committed on.
    fn select_checkpoint_below_canonical_tip(
        &self,
        store: &EthrexStateStore,
        canonical_head: u64,
        request: &CanonicalCheckpointRequest<'_>,
        extended: &[(u64, ethrex_common::H256)],
    ) -> Result<Option<SelectedCheckpoint>, StoreError> {
        let durable = store.database().durable_head().block.number;
        let view = self.history.begin_read()?;
        let newest = extended_blocks_bound(view.as_ref(), durable, extended)?
            .map_or(canonical_head, |bound| bound.min(canonical_head));
        if newest <= durable {
            return Ok(None);
        }
        let retaining = canonical_head.saturating_sub(request.retain).min(newest);
        let mut number = if request.relieve_capacity {
            retaining.max(durable + (newest - durable).div_ceil(2))
        } else {
            retaining
        };
        while number > durable {
            if let Some(hash) = self.sealable_canonical_block(store, view.as_ref(), number)? {
                return Ok(Some(SelectedCheckpoint {
                    number,
                    hash,
                    canonical_head,
                }));
            }
            if !request.relieve_capacity {
                break;
            }
            // EthrexDB may be on a branch that left the canonical chain below `number`.
            number = durable + (number - durable) / 2;
        }
        Ok(None)
    }

    /// Hash of the canonical block `number` if its header is stored and matches it, it was
    /// executed here, and EthrexDB holds exactly its state.
    fn sealable_canonical_block(
        &self,
        store: &EthrexStateStore,
        view: &dyn StorageReadView,
        number: u64,
    ) -> Result<Option<ethrex_common::H256>, StoreError> {
        let Some(hash_bytes) = view.get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())? else {
            return Ok(None);
        };
        let hash = ethrex_common::H256::decode(&hash_bytes)?;
        let Some(header_bytes) = view.get(HEADERS, &hash.encode_to_vec())? else {
            return Ok(None);
        };
        let header = ethrex_common::types::BlockHeader::decode(&header_bytes)?;
        if header.number != number
            || header.compute_block_hash(&ethrex_crypto::NativeCrypto) != hash
            || view
                .get(MISC_VALUES, &crate::store::stashed_accepted_key(hash))?
                .is_some()
        {
            return Ok(None);
        }
        let expected = BlockId {
            number,
            hash: H256(hash.0),
            state_root: H256(header.state_root.0),
        };
        let held = store
            .database()
            .begin_read(At::BlockHash(expected.hash))
            .is_ok_and(|snapshot| snapshot.block() == expected);
        Ok(held.then_some(hash))
    }

    /// Reads the durable canonical target from RocksDB while the caller holds `v2_branch_lock`
    /// (preventing concurrent FCU canonical metadata writes), verifying that the target block's
    /// `HEADERS` row exists, is not an unexecuted ACCEPTED stash, and is materialized in EthrexDB
    /// above `durable_head`.
    fn select_canonical_checkpoint_target_under_branch_lock(
        &self,
        store: &EthrexStateStore,
        target: &CheckpointTarget<'_>,
    ) -> Result<Option<SelectedCheckpoint>, StoreError> {
        // Picked and reserved by `reserve_checkpoint_below_canonical_tip` instead.
        if let CheckpointTarget::BelowCanonicalTip(_) = target {
            return Ok(None);
        }
        let Some((head_num, head_hash)) = read_history_durable_canonical_head(&*self.history)?
        else {
            return Ok(None);
        };
        let view = self.history.begin_read()?;
        let candidate = if let &CheckpointTarget::Block(thash) = target {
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
        let Ok(snap) = self.begin_state_snapshot(store.database(), At::BlockHash(target)) else {
            return Ok(None);
        };
        let ok = snap.block().number == tnum && snap.block().hash == target;
        drop(snap);
        Ok(ok.then_some(SelectedCheckpoint {
            number: tnum,
            hash: thash,
            canonical_head: head_num,
        }))
    }

    /// The attached archive's hook, if any.
    fn checkpoint_archive(&self) -> Option<Arc<dyn CheckpointArchiveHook>> {
        self.checkpoint_archive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Flushes everything to disk for a graceful shutdown, sealing `target`, then saves the
    /// accelerators that make the next start fast.
    fn shut_down_through(&self, target: CheckpointTarget<'_>) -> Result<(), StoreError> {
        // 1. Non-blocking shutdown signal FIRST: permanently close future auto-sflt spawns and
        //    periodic hot-page saves, and request cooperative cancellation of any in-flight
        //    background work WITHOUT delaying the authoritative canonical durability flush below.
        self.hot_pages_periodic.signal_shutdown();
        self.auto_sflt.signal_shutdown();
        // 2. Authoritative canonical durability flush runs FIRST so a container SIGKILL deadline
        //    can never lose canonical state while waiting on an optional `.sflt` or hot-page
        //    accelerator. Sealing through the exact canonical tip lets restarts resume with a
        //    0-block gap (< 3s).
        let started = std::time::Instant::now();
        let res = self.flush_or_checkpoint_canonical(target, true).map(|_| ());
        let store = self.state_store();
        let db = store.database();
        // 3. Reap any cancelled background builder AFTER canonical state is already durable.
        self.auto_sflt.join_after_shutdown();
        // 4. If an L3-hot `.sflt` filter is already attached in memory and the canonical flush
        //    succeeded, persist the sidecar bound to the exact final durable head so the next
        //    restart reloads it in ~15 ms with zero rebuild.
        if res.is_ok() && self.auto_sflt.is_enabled() && db.storage_filter_stats().is_some() {
            let live_sflt_path = default_sflt_path(&self.dir.join(ETHREXDB_STATE_FILENAME));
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

    /// Whether no pivot installation is pending, retiring first the recovery files of one whose
    /// canonical metadata landed. An attached archive must be brought to the pivot before they go
    /// (see [`crate::Store::complete_pivot_installation`]), so with one they are only looked for.
    fn pivot_installation_settled(
        &self,
        store: &Arc<EthrexStateStore>,
        archive_attached: bool,
    ) -> Result<bool, StoreError> {
        if archive_attached {
            return Ok(!path_try_exists(
                &pivot_manifest_path(&self.dir),
                "stat pivot manifest before a checkpoint of an archived database",
            )?);
        }
        try_reconcile_committed_pivot_manifest(&self.dir, &*self.history, Some(store))
    }

    /// Seals `selected`, returning the durable head's number before it and the time the seal
    /// took. This is the only code that advances EthrexDB's durable superblock, so that an
    /// attached archive always commits the blocks up to `selected` first: when it cannot, nothing
    /// is sealed.
    ///
    /// Called with `ckpt_lock` and `pub_fence` held, shared or exclusively, `selected` reserved,
    /// and the chain history synced to disk.
    fn seal_durable_head(
        &self,
        store: &EthrexStateStore,
        archive: Option<&dyn CheckpointArchiveHook>,
        selected: SelectedCheckpoint,
    ) -> Result<(u64, Duration), StoreError> {
        let target = H256(selected.hash.0);
        let durable = store.database().durable_head().block;
        if durable.hash == target {
            return Ok((durable.number, Duration::ZERO));
        }
        // The snapshots are opened without `pub_fence`: this thread holds it, exclusively when
        // it copies the database, and it is not reentrant.
        let state_of = |hash: ethrex_common::H256, state_root: ethrex_common::H256| {
            self.begin_snapshot_read_at(if hash.is_zero() {
                At::StateRoot(H256(state_root.0))
            } else {
                At::BlockHash(H256(hash.0))
            })
        };
        let seal = CheckpointSeal {
            durable: (
                durable.number,
                ethrex_common::H256::from(durable.hash.0),
                ethrex_common::H256::from(durable.state_root.0),
            ),
            target: (selected.number, selected.hash),
            history: &*self.history,
            state_of: &state_of,
        };
        let started = Instant::now();
        let token = archive
            .map(|hook| hook.before_superblock_seal(&seal))
            .transpose()?;
        let archive_commit = started.elapsed();

        let started = Instant::now();
        let sealed = self.advance_superblock(store, target);
        let seal_time = started.elapsed();
        if sealed.is_err() {
            // EthrexDB's `checkpoint_through` advances its internal ring seal (`seal_through`)
            // before page write/fsync I/O. Latch `sealed_rollback_floor` monotonically on
            // failure so `inline_merkle_v2_rollback_floor()` and
            // `inline_merkle_v2_can_extend_block()` never report blocks below the sealed
            // boundary as rollbackable.
            self.sealed_rollback_floor
                .fetch_max(selected.number, Ordering::AcqRel);
        }
        if let Some((hook, token)) = archive.zip(token) {
            let started = Instant::now();
            // The durable head is where the seal left it, whatever the archive did not finish: it
            // goes on with that at its next write. A checkpoint that advanced must not be reported
            // as failed, nor a failed one with the error of the archive.
            if let Err(error) = hook.after_superblock_seal(&seal, token, &sealed) {
                warn!(
                    target_number = selected.number,
                    target_hash = %selected.hash,
                    sealed = sealed.is_ok(),
                    %error,
                    "The archive did not settle after a checkpoint of EthrexDB"
                );
            }
            if sealed.is_ok() {
                self.log_archived_checkpoint(
                    durable.number,
                    selected.number,
                    archive_commit,
                    seal_time,
                    started.elapsed(),
                );
            }
        }
        sealed?;
        Ok((durable.number, seal_time))
    }

    /// Logs where the time of a checkpoint of an archived database went, since the archive and
    /// EthrexDB both write to disk for it.
    fn log_archived_checkpoint(
        &self,
        previous_durable: u64,
        target_block: u64,
        archive_commit: Duration,
        seal: Duration,
        archive_settle: Duration,
    ) {
        let Some(t) = self.inline_merkle_v2_last_checkpoint_timings() else {
            return;
        };
        let p = self.inline_merkle_v2_overlay_pressure().unwrap_or_default();
        let store = self.state_store();
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let db_wall_ms = ms(seal);
        let prep_us = t.code_slab_us + t.wal_sync_us;
        let sum_phases_us = t.fold_us
            + t.prefetch_us
            + t.flat_mutate_us
            + t.merkle_mutate_us
            + t.fl_finalize_us
            + t.write_pages_us
            + t.sync1_us
            + t.root_write_us
            + t.sync2_us
            + t.cache_admit_us
            + t.row_cache_us
            + t.anchor_cache_us
            + t.rebase_us;
        let inner_gap_ms = (t.db_total_us as i64 - sum_phases_us as i64) as f64 / 1000.0;
        let outer_gap_ms = db_wall_ms - t.db_total_us as f64 / 1000.0;
        info!(
            "[CKPT_XRAY] target=#{} blks={} druns={} total={:.1}ms | arch_pre={:.1}ms cs={:.1}ms wal={:.1}ms db_wall={:.1}ms db_in={:.1}ms(fold={:.1} pre={:.1} flat={:.1}({:.1}+{:.1}+{:.1}) mkl={:.1} fl={:.1} wr={:.1}(wb={}@{:.1}) s1={:.1} root={:.1} s2={:.1} cadm={:.1}({}p/{}r) row={:.1} anc={:.1} reb={:.1} igap={:.1} ogap={:.1}) arch_post={:.1}ms | pages={}+{} ops={}+{} | ring={}(pk={})/{} bytes={:.0}(pk={:.0})/{:.0}MB chk={}/{}({:.0}MB) cov={}f+{}r recl={:.0}MB",
            target_block,
            target_block.saturating_sub(previous_durable),
            store.database().durable_delta_run_count(),
            ms(archive_commit) + prep_us as f64 / 1000.0 + db_wall_ms + ms(archive_settle),
            ms(archive_commit),
            t.code_slab_us as f64 / 1000.0,
            t.wal_sync_us as f64 / 1000.0,
            db_wall_ms,
            t.db_total_us as f64 / 1000.0,
            t.fold_us as f64 / 1000.0,
            t.prefetch_us as f64 / 1000.0,
            t.flat_mutate_us as f64 / 1000.0,
            t.flat_mutate_only_us as f64 / 1000.0,
            t.flat_encode_us as f64 / 1000.0,
            t.flat_drop_us as f64 / 1000.0,
            t.merkle_mutate_us as f64 / 1000.0,
            t.fl_finalize_us as f64 / 1000.0,
            t.write_pages_us as f64 / 1000.0,
            t.wb_kicks,
            t.wb_us as f64 / 1000.0,
            t.sync1_us as f64 / 1000.0,
            t.root_write_us as f64 / 1000.0,
            t.sync2_us as f64 / 1000.0,
            t.cache_admit_us as f64 / 1000.0,
            t.cadm_admitted,
            t.cadm_snap_rebuilds,
            t.row_cache_us as f64 / 1000.0,
            t.anchor_cache_us as f64 / 1000.0,
            t.rebase_us as f64 / 1000.0,
            inner_gap_ms,
            outer_gap_ms,
            ms(archive_settle),
            t.dirty_pages,
            t.fl_pages,
            t.flat_ops,
            t.merkle_ops,
            p.active_layers,
            t.ring_peak_layers,
            p.max_window,
            p.active_bytes as f64 / (1024.0 * 1024.0),
            t.ring_peak_bytes as f64 / (1024.0 * 1024.0),
            p.budget_bytes as f64 / (1024.0 * 1024.0),
            p.chunks_ready,
            p.chunks_total,
            p.chunk_bytes as f64 / (1024.0 * 1024.0),
            t.cover_folded,
            t.cover_raw,
            p.reclaim_pending_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    /// Advances the durable superblock to `target`. Called by [`Self::seal_durable_head`] alone.
    fn advance_superblock(&self, store: &EthrexStateStore, target: H256) -> Result<(), StoreError> {
        #[cfg(any(test, feature = "testing"))]
        let failing = self
            .failing_seal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        #[cfg(any(test, feature = "testing"))]
        if let Some(FailingSeal::BeforeRootWrite) = failing {
            return Err(StoreError::Custom(
                "injected indeterminate checkpoint error (old root on disk)".to_string(),
            ));
        }
        store
            .database()
            .checkpoint_through(target)
            .map_err(map_db_err)?;
        #[cfg(any(test, feature = "testing"))]
        if let Some(FailingSeal::AfterRootWrite) = failing {
            return Err(StoreError::Custom(
                "injected indeterminate checkpoint error after root write (final sync_data)"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Keeps the 1-hop `.lidx` leaf directory live across long syncs on constrained caches,
    /// without blocking bulk-ingest checkpoints when the page cache already pins all upper
    /// branches (`>= 4 GiB`).
    fn refresh_leaf_directory(&self, store: &EthrexStateStore, block_number: u64) {
        const LIDX_REFRESH_RETIRED_THRESHOLD: usize = 1_500_000;
        if !self.lidx_enabled || !self.lidx_sync_refresh || block_number == 0 {
            return;
        }
        let fresh = store
            .database()
            .leaf_directory_stats()
            .is_some_and(|stats| stats.retired_leaves < LIDX_REFRESH_RETIRED_THRESHOLD);
        if fresh {
            return;
        }
        let started = Instant::now();
        match store.database().build_leaf_directory() {
            Ok(stats) => info!(
                block_number,
                leaves = stats.leaf_count,
                ram_mib = stats.memory_bytes / (1024 * 1024),
                build_ms = started.elapsed().as_millis() as u64,
                "Refreshed in-memory ethrexdb .lidx 1-hop leaf directory"
            ),
            Err(err) => warn!(
                block_number,
                error = %err,
                "Failed to refresh in-memory ethrexdb .lidx leaf directory"
            ),
        }
    }

    /// Unified canonical checkpoint advancement adhering strictly to
    /// `ckpt_lock -> v2_branch_lock -> pub_fence -> in_flight_ckpt_target`, with the attached
    /// archive entered before all of them.
    ///
    /// Atomically selects and locks the canonical target under `v2_branch_lock` by publishing
    /// `in_flight_ckpt_floor` + `in_flight_ckpt_target` BEFORE releasing `v2_branch_lock`, so no
    /// concurrent FCU can rewind canonical metadata below or off the target's subtree while
    /// sealing runs.
    fn flush_or_checkpoint_canonical(
        &self,
        target: CheckpointTarget<'_>,
        flush_rocks: bool,
    ) -> Result<CanonicalCheckpointOutcome, StoreError> {
        // Reconciling the recovery files a pivot installation left behind syncs the history WAL
        // and the directory with canonical updates locked out, so a checkpoint that may wait
        // leaves it to one that may not.
        if let CheckpointTarget::BelowCanonicalTip(request) = &target
            && request.defer_pivot_recovery
            && path_try_exists(&pivot_manifest_path(&self.dir), "stat pivot manifest")?
        {
            return Ok(CanonicalCheckpointOutcome::NothingEligible);
        }

        let archive = self.checkpoint_archive();
        let _archive_guard = archive.as_deref().map(|hook| hook.enter()).transpose()?;
        let _ckpt_guard = self
            .ckpt_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb ckpt_lock poisoned".to_string()))?;

        let (reserved, store) = {
            let _branch_guard = self
                .v2_branch_lock
                .lock()
                .map_err(|_| StoreError::LockError)?;
            let store = self.state_store();
            let manifest_clear = self.pivot_installation_settled(&store, archive.is_some())?;
            if manifest_clear && let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                *prev_slot = None;
            }
            let reserved = if !manifest_clear || !store.database().is_format_v2() {
                None
            } else {
                match &target {
                    CheckpointTarget::BelowCanonicalTip(request) => {
                        match self.reserve_checkpoint_below_canonical_tip(&store, request)? {
                            CheckpointReservation::Reserved(selected, guard) => {
                                Some((selected, guard))
                            }
                            CheckpointReservation::NothingEligible => None,
                            CheckpointReservation::NotAdmitted => {
                                return Ok(CanonicalCheckpointOutcome::NotAdmitted);
                            }
                            CheckpointReservation::Contended => {
                                return Ok(CanonicalCheckpointOutcome::DeferredByContention);
                            }
                        }
                    }
                    CheckpointTarget::CanonicalTip => {
                        self.reserve_canonical_tip_checkpoint(&store)?
                    }
                    CheckpointTarget::Block(_) => self
                        .select_canonical_checkpoint_target_under_branch_lock(&store, &target)?
                        .map(|selected| {
                            self.reserve_checkpoint_through_block(&store, selected)
                                .map(|guard| (selected, guard))
                        })
                        .transpose()?,
                }
            };
            // A request given up while it waited for canonical updates to be locked out says
            // so, rather than that nothing was left to seal, which its caller may take for a
            // chain beyond recovery.
            if reserved.is_none()
                && let CheckpointTarget::BelowCanonicalTip(request) = &target
                && !(request.admit)()?
            {
                return Ok(CanonicalCheckpointOutcome::NotAdmitted);
            }
            (reserved, store)
        };
        let (selected, _in_flight_guard) = reserved.unzip();

        #[cfg(test)]
        if selected.is_some() {
            self.run_checkpoint_reserved_hook();
        }

        let _fence = self.pub_fence.acquire_shared()?;
        let mut code_slab_flush = Duration::ZERO;
        let mut wal_sync = Duration::ZERO;
        if flush_rocks || selected.is_some() {
            // Ensure CodeSlab and sidecar WAL (canonical metadata + ACCOUNT_CODES) are fsynced
            // BEFORE advancing EthrexDB's durable base so a power loss can never leave EthrexDB
            // ahead of canonical metadata or referencing missing bytecode.
            let started = Instant::now();
            store.flush_code_slab().map_err(map_db_err)?;
            code_slab_flush = started.elapsed();
            let started = Instant::now();
            if flush_rocks {
                self.history.flush()?;
            } else {
                StorageBackend::sync_wal(&*self.history)?;
            }
            wal_sync = started.elapsed();
            if let Ok(mut prep) = self.last_ckpt_prep_us.lock() {
                *prep = (
                    code_slab_flush.as_micros() as u64,
                    wal_sync.as_micros() as u64,
                );
            }
        }

        let outcome = match selected {
            Some(selected) => {
                let (previous_durable, seal) =
                    self.seal_durable_head(&store, archive.as_deref(), selected)?;
                self.overlay_budget_exhausted
                    .store(false, Ordering::Release);
                if previous_durable != selected.number {
                    self.refresh_leaf_directory(&store, selected.number);
                }
                CanonicalCheckpointOutcome::Advanced(CanonicalCheckpointAdvance {
                    block_number: selected.number,
                    block_hash: selected.hash,
                    previous_durable,
                    canonical_head: selected.canonical_head,
                    code_slab_flush,
                    wal_sync,
                    seal,
                })
            }
            None => CanonicalCheckpointOutcome::NothingEligible,
        };
        if flush_rocks && store.database().durable_delta_run_count() > 0 {
            store
                .database()
                .flush_durable_delta_runs()
                .map_err(map_db_err)?;
        }
        Ok(outcome)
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
        let staging_path = self.dir.join(format!(
            "{ETHREXDB_STATE_FILENAME}.staging.{}.{nonce}",
            std::process::id()
        ));
        let bulk_io_workers = compute_bulk_io_workers(self.workers);
        let staging_io_mode = self.io_mode.staging_mode();
        let (staging_store, _) = open_page_store_with_params(
            &staging_path,
            PageStoreOpenMode::CreateExclusive,
            staging_io_mode,
            self.queue_depth,
            bulk_io_workers,
        )
        .map_err(|e| StoreError::Custom(format!("staging create: {e}")))?;
        let staging_guard = StagingFileGuard::new(staging_path.clone());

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
        let staging_lidx_guard = StagingFileGuard::new(staging_lidx_path.clone());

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
            let (verify_res, built_lidx_ms, parallel_ok) = if self.lidx_enabled {
                let lidx_enabled = self.lidx_enabled;
                std::thread::scope(|s| {
                    let lidx_spawn = std::thread::Builder::new()
                        .name("ethrexdb-lidx-stage".to_string())
                        .spawn_scoped(s, || {
                            let lidx_t0 = std::time::Instant::now();
                            attach_or_build_leaf_directory(
                                &verify_db,
                                &staging_lidx_path,
                                false,
                                true,
                                lidx_enabled,
                            );
                            lidx_t0.elapsed().as_secs_f64() * 1000.0
                        });
                    match lidx_spawn {
                        Ok(lidx_handle) => {
                            let v_res = verify_db.verify_inline_merkle_v2().map_err(map_db_err);
                            match lidx_handle.join() {
                                Ok(l_ms) => (v_res, l_ms, true),
                                Err(_) => {
                                    warn!(
                                        lidx_path = %staging_lidx_path.display(),
                                        "parallel staged .lidx builder panicked; falling back to sequential build on runtime open"
                                    );
                                    let _ = std::fs::remove_file(&staging_lidx_path);
                                    (v_res, 0.0, false)
                                }
                            }
                        }
                        Err(spawn_err) => {
                            warn!(
                                err = %spawn_err,
                                "failed to spawn parallel staged .lidx builder thread; falling back to sequential build on runtime open"
                            );
                            let v_res = verify_db.verify_inline_merkle_v2().map_err(map_db_err);
                            (v_res, 0.0, false)
                        }
                    }
                })
            } else {
                (
                    verify_db.verify_inline_merkle_v2().map_err(map_db_err),
                    0.0,
                    false,
                )
            };
            parallel_verify_lidx = parallel_ok;
            lidx_ms = built_lidx_ms;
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

        // Flush staging file data before opening in runtime mode.
        let fsync_t0 = std::time::Instant::now();
        std::fs::File::open(&staging_path)
            .and_then(|f| f.sync_all())
            .map_err(|e| StoreError::Custom(format!("fsync staging file: {e}")))?;
        let fsync_ms = fsync_t0.elapsed().as_secs_f64() * 1000.0;

        // Open and validate the staged database in its intended runtime configuration BEFORE
        // touching the live destination file so runtime open failures can NEVER split disk
        // state from live in-memory state (POSIX preserves open inodes across atomic rename).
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
                "runtime-opened staging head mismatch: expected {expected_head:?}, got {actual:?}"
            )));
        }
        // Load the already-built `.lidx` sidecar (with full identity verification) when built
        // concurrently during verification, or build & stage it now if verification was skipped
        // or the sidecar was not created.
        let lidx_attach_t0 = std::time::Instant::now();
        attach_or_build_leaf_directory(&new_db, &staging_lidx_path, true, true, self.lidx_enabled);
        let lidx_attach_ms = lidx_attach_t0.elapsed().as_secs_f64() * 1000.0;
        if !parallel_verify_lidx {
            lidx_ms = lidx_attach_ms;
        }
        let staged_lidx_ready = staging_lidx_path.exists();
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
            new_state_store,
            owner_token: Arc::clone(&self.instance_token),
            staging_path,
            staging_lidx_path,
            staging_guard,
            staging_lidx_guard,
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
        let (staging_store, _) = open_page_store_with_params(
            &staging_path,
            PageStoreOpenMode::CreateExclusive,
            staging_io_mode,
            self.queue_depth,
            bulk_io_workers,
        )
        .map_err(|e| StoreError::Custom(format!("sharded bulk session staging create: {e}")))?;
        let staging_guard = StagingFileGuard::new(staging_path.clone());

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
        let staging_lidx_guard = StagingFileGuard::new(staging_lidx_path.clone());

        // Flush staging file data durably before opening in runtime mode.
        let fsync_t0 = std::time::Instant::now();
        std::fs::File::open(&staging_path)
            .and_then(|f| f.sync_all())
            .map_err(|e| StoreError::Custom(format!("fsync sharded staging file: {e}")))?;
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
        attach_or_build_leaf_directory(&new_db, &staging_lidx_path, false, true, self.lidx_enabled);
        let lidx_ms = lidx_t0.elapsed().as_secs_f64() * 1000.0;
        let staged_lidx_ready = staging_lidx_path.exists();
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
            new_state_store,
            owner_token: Arc::clone(&self.instance_token),
            staging_path,
            staging_lidx_path,
            staging_guard,
            staging_lidx_guard,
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
        if !Arc::ptr_eq(&staged.owner_token, &self.instance_token) {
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

        let block_number = staged.block_number;
        let block_hash = staged.block_hash;
        let computed_h256 = staged.computed_h256;
        let live_path = self.dir.join(ETHREXDB_STATE_FILENAME);
        let lidx_path = default_lidx_path(&live_path);
        let prev_path = prev_state_path(&self.dir);
        let manifest_path = pivot_manifest_path(&self.dir);

        // Flush CodeSlab before taking the exclusive publication boundary.
        self.state_store().flush_code_slab().map_err(map_db_err)?;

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
            let raw = std::fs::read(&manifest_path).map_err(|e| {
                StoreError::Custom(format!(
                    "read pending pivot manifest {}: {e}",
                    manifest_path.display()
                ))
            })?;
            let existing: PivotInstallManifest = serde_json::from_slice(&raw)
                .map_err(|e| StoreError::Custom(format!("parse pending pivot manifest: {e}")))?;
            let live_store = self.state_store();
            let existing_committed = is_pivot_manifest_committed(&*self.history, &existing)?
                && live_state_matches_committed_manifest(
                    &live_store,
                    &*self.history,
                    &existing,
                    |db, at| self.begin_state_snapshot(db, at),
                )?;
            if existing_committed {
                StorageBackend::sync_wal(&*self.history)?;
                remove_file_if_exists(&manifest_path)?;
                // Clear any retained handle immediately once the prior manifest is removed so a
                // subsequent `.prev` unlink or `fsync_dir` failure can never strand a stale handle.
                if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                    *prev_slot = None;
                }
                remove_file_if_exists(&prev_path)?;
                fsync_dir(&self.dir)?;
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
        let requires_archive = self.checkpoint_archive().is_some();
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
                requires_archive: existing.requires_archive || requires_archive,
            }
        } else {
            // Record the on-disk durable head (NOT in-memory speculative `head_block()`) because
            // `.prev` is a copy/hard-link of the on-disk `ethrexdb.dat` file, which always reopens
            // at `durable_head().block`.
            let prev_head = self.state_store().database().durable_head().block;
            let pre_install_rocks_head =
                read_history_durable_canonical_head(&*self.history)?.map(|(n, h)| (n, h.0));
            let has_prev =
                path_try_exists(&live_path, "stat live ethrexdb file before pivot backup")?;
            if has_prev {
                // Prepare `.prev` durably BEFORE publishing the manifest so a crash or ENOSPC
                // during copy fallback can never leave a truncated `.prev` alongside an active
                // manifest.
                // Materialize any stacked durable delta runs before backing up `ethrexdb.dat`
                // so `.prev` is a self-contained physical CoW file on rollback.
                let cur_state_store = self.state_store();
                if cur_state_store.database().durable_delta_run_count() > 0 {
                    cur_state_store
                        .database()
                        .flush_durable_delta_runs()
                        .map_err(map_db_err)?;
                }
                remove_file_if_exists(&prev_path)?;
                if std::fs::hard_link(&live_path, &prev_path).is_ok() {
                    prev_is_hard_link = true;
                    fsync_dir(&self.dir)?;
                } else {
                    let prev_tmp = self.dir.join(format!(
                        "{ETHREXDB_PREV_STATE_FILENAME}.tmp.{}",
                        std::process::id()
                    ));
                    let _ = remove_file_if_exists(&prev_tmp);
                    if let Err(e) = std::fs::copy(&live_path, &prev_tmp) {
                        let _ = remove_file_if_exists(&prev_tmp);
                        return Err(StoreError::Custom(format!(
                            "backup previous ethrexdb {} -> {}: {e}",
                            live_path.display(),
                            prev_tmp.display()
                        )));
                    }
                    if let Err(e) = fsync_file_and_parent(&prev_tmp, &self.dir) {
                        let _ = remove_file_if_exists(&prev_tmp);
                        return Err(e);
                    }
                    if let Err(e) = std::fs::rename(&prev_tmp, &prev_path) {
                        let _ = remove_file_if_exists(&prev_tmp);
                        return Err(StoreError::Custom(format!(
                            "commit previous ethrexdb backup {} -> {}: {e}",
                            prev_tmp.display(),
                            prev_path.display()
                        )));
                    }
                    fsync_dir(&self.dir)?;
                }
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
                requires_archive,
            }
        };
        write_pivot_manifest_atomic(&self.dir, &manifest)?;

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
        ethrexdb::remove_delta_run_sidecars(&live_path).map_err(map_db_err)?;

        if let Err(e) = std::fs::rename(&staged.staging_path, &live_path) {
            if !had_pending_manifest {
                let _ = remove_file_if_exists(&prev_path);
                let _ = remove_file_if_exists(&manifest_path);
                let _ = fsync_dir(&self.dir);
            }
            return Err(StoreError::Custom(format!(
                "atomic rename {} -> {}: {e}",
                staged.staging_path.display(),
                live_path.display()
            )));
        }
        staged.staging_guard.disarm();

        // If sidecar rebinding, durability sync, or manifest update fails after rename, attempt
        // inode-accurate restoration (`prev_is_hard_link` reuses live `self.state_store`'s inode;
        // copy-fallback opens the copied `.prev` inode and swaps `self.state_store` upon rename).
        // If any step fails or we retried over an already-pending manifest, return an
        // indeterminate activation error so the FCU path fences further publication fail-closed
        // until restart recovery reconciles the live file (or `.prev` if still present).
        let post_rename = (|| -> Result<(), StoreError> {
            staged
                .new_state_store
                .database()
                .set_sidecar_base_path(live_path.clone())
                .map_err(map_db_err)?;
            fsync_file_and_parent(&live_path, &self.dir)?;
            manifest.phase = "activated".to_string();
            write_pivot_manifest_atomic(&self.dir, &manifest)?;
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
                        fsync_file_and_parent(&live_path, &self.dir)?;
                        remove_file_if_exists(&manifest_path)?;
                        fsync_dir(&self.dir)?;
                        Ok(())
                    })()
                    .is_ok()
                } else {
                    // Copy-fallback backup has a distinct inode: open the copied `.prev` and swap
                    // `self.state_store` immediately upon rename so live memory never writes to an
                    // unlinked inode.
                    (|| -> Result<(), StoreError> {
                        let existing_code_slab = self.state_store().code_slab();
                        let restored_db = open_existing_database_with_mode(
                            &prev_path,
                            self.base_cfg,
                            self.io_mode,
                            self.queue_depth,
                            self.workers,
                        )?;
                        ethrexdb::remove_delta_run_sidecars(&live_path).map_err(map_db_err)?;
                        std::fs::rename(&prev_path, &live_path).map_err(|e| {
                            StoreError::Custom(format!(
                                "restore copied prev {} -> {}: {e}",
                                prev_path.display(),
                                live_path.display()
                            ))
                        })?;
                        restored_db
                            .set_sidecar_base_path(live_path.clone())
                            .map_err(map_db_err)?;
                        let restored_store = Arc::new(EthrexStateStore::with_shared_code_slab(
                            restored_db,
                            existing_code_slab,
                        ));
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
                        fsync_file_and_parent(&live_path, &self.dir)?;
                        remove_file_if_exists(&manifest_path)?;
                        fsync_dir(&self.dir)?;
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
        self.overlay_budget_exhausted
            .store(false, Ordering::Release);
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
                    })
                } else {
                    None
                };
            }
        } else {
            if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                *prev_slot = None;
            }
            drop(old_store);
            StorageBackend::sync_wal(&*self.history)?;
            remove_file_if_exists(&pivot_manifest_path(&self.dir))?;
            remove_file_if_exists(&prev_path)?;
            fsync_dir(&self.dir)?;
        }
        // Release the exclusive publication fence before moving pre-staged sidecars into place
        // (pure rename under `_swap_guard`: zero `checkpoint_lock` contention with live FCU!).
        drop(excl_fence);
        if staged.staged_lidx_ready {
            match std::fs::rename(&staged.staging_lidx_path, &lidx_path) {
                Ok(()) => {
                    staged.staging_lidx_guard.disarm();
                    let _ = fsync_dir(&self.dir);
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
    new_state_store: Arc<EthrexStateStore>,
    owner_token: Arc<()>,
    staging_path: PathBuf,
    staging_lidx_path: PathBuf,
    staging_guard: StagingFileGuard,
    staging_lidx_guard: StagingFileGuard,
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

/// The ethrexdb form of hashed slot keys.
fn db_slot_hashes(slot_hashes: &[ethrex_common::H256]) -> Vec<SlotHash> {
    slot_hashes.iter().map(|s| SlotHash(H256(s.0))).collect()
}

/// An ethrexdb proof in the storage API's form.
fn convert_account_proof(proof: ethrexdb::AccountProofV2) -> crate::api::InlineMerkleV2Proof {
    crate::api::InlineMerkleV2Proof {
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
    }
}

/// The proof of any account against the empty state: no account, no nodes, and every slot zero.
fn empty_state_proof(slot_hashes: &[ethrex_common::H256]) -> crate::api::InlineMerkleV2Proof {
    crate::api::InlineMerkleV2Proof {
        account: None,
        account_proof: Vec::new(),
        storage_proofs: slot_hashes
            .iter()
            .map(|&s| (s, ethrex_common::U256::zero(), Vec::new()))
            .collect(),
    }
}

/// The part of a snapshot's state trie every proof against it shares (the 4,096 depth-three
/// anchors and the branches above them), built by the first proof asked for, not before, and
/// kept for every later one.
#[derive(Default)]
struct LazyPreparedProofs {
    prepared: std::sync::OnceLock<ethrexdb::PreparedProofsV2>,
    /// Held by the proof that builds `prepared`, so proofs starting together build it once.
    preparing: Mutex<()>,
}

impl LazyPreparedProofs {
    /// The prepared proofs of `snapshot`, which every call must give the same.
    fn get(&self, snapshot: &ReadSnapshot) -> Result<&ethrexdb::PreparedProofsV2, StoreError> {
        if let Some(prepared) = self.prepared.get() {
            return Ok(prepared);
        }
        let _preparing = self
            .preparing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(prepared) = self.prepared.get() {
            return Ok(prepared);
        }
        let prepared = snapshot.prepare_proofs_v2().map_err(map_db_err)?;
        Ok(self.prepared.get_or_init(|| prepared))
    }
}

/// [`crate::api::InlineMerkleV2ProofReader`] over one pinned snapshot.
///
/// The part of the state trie every proof shares is built by the first proof, not when the
/// reader opens, so pinning a block's parent state for a witness built later adds nothing to
/// the block's import but taking the snapshot.
struct EthrexDbProofReader {
    state_root: ethrex_common::H256,
    /// `None` for the empty state, which needs no snapshot.
    snapshot: Option<ReadSnapshot>,
    prepared: LazyPreparedProofs,
    // Declared LAST so `snapshot` and `prepared` drop BEFORE releasing `.ethrex_datadir.lock`.
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl EthrexDbProofReader {
    fn new(
        state_root: ethrex_common::H256,
        snapshot: Option<ReadSnapshot>,
        datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        Self {
            state_root,
            snapshot,
            prepared: LazyPreparedProofs::default(),
            _datadir_lock: datadir_lock,
        }
    }
}

impl crate::api::InlineMerkleV2ProofReader for EthrexDbProofReader {
    fn state_root(&self) -> ethrex_common::H256 {
        self.state_root
    }

    fn prove_hashed(
        &self,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<crate::api::InlineMerkleV2Proof, StoreError> {
        let Some(snapshot) = &self.snapshot else {
            return Ok(empty_state_proof(slot_hashes));
        };
        let proof = self
            .prepared
            .get(snapshot)?
            .prove_account(
                AccountHash(H256(account_hash.0)),
                &db_slot_hashes(slot_hashes),
            )
            .map_err(map_db_err)?;
        Ok(convert_account_proof(proof))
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
    /// Built by the first proof read through this view: a view shared by the requests reading
    /// one state, such as the head's, proves every later account without building it again.
    prepared_proofs: LazyPreparedProofs,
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

impl StorageReadView for EthrexDbHybridReadView {
    fn inline_merkle_v2_hashed_proof(
        &self,
        state_root: ethrex_common::H256,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<crate::api::InlineMerkleV2Proof>, StoreError> {
        // A view may be bound to another state than the one asked about (a view of the empty
        // state reads no snapshot of it), so only a snapshot of exactly that root answers.
        if !self.is_inline_merkle_v2 || self.state_snap.state_root() != H256(state_root.0) {
            return Ok(None);
        }
        if self.state_snap.state_root() == EMPTY_TRIE_HASH {
            return Ok(Some(empty_state_proof(slot_hashes)));
        }
        let proof = self
            .prepared_proofs
            .get(&self.state_snap)?
            .prove_account(
                AccountHash(H256(account_hash.0)),
                &db_slot_hashes(slot_hashes),
            )
            .map_err(map_db_err)?;
        Ok(Some(convert_account_proof(proof)))
    }

    #[inline]
    fn is_pinned_snapshot(&self) -> bool {
        self.history_view.is_pinned_snapshot()
    }

    #[inline]
    fn mounted_history(&self) -> Option<Arc<dyn crate::history_router::MountedHistory>> {
        self.history_view.mounted_history()
    }

    #[inline]
    fn state_root(&self) -> Option<ethrex_common::H256> {
        Some(ethrex_common::H256::from(self.state_snap.state_root().0))
    }

    fn visit_flat_accounts_prefix(
        &self,
        prefix_nibbles: &[u8],
        visitor: &mut dyn FnMut(
            ethrex_common::H256,
            ethrex_common::types::AccountState,
        ) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        let prefix = nibble_path_from_unpacked(prefix_nibbles)?;
        let mut user_err: Option<StoreError> = None;
        self.state_snap
            .visit_accounts_prefix(prefix, |acct, st| {
                if user_err.is_some() {
                    return Ok(());
                }
                if let Err(err) = visitor(
                    ethrex_common::H256::from(acct.0.0),
                    convert_account_state(st),
                ) {
                    user_err = Some(err);
                }
                Ok(())
            })
            .map_err(map_db_err)?;
        if let Some(err) = user_err {
            return Err(err);
        }
        Ok(true)
    }

    fn visit_flat_storage_prefix(
        &self,
        hashed_address: ethrex_common::H256,
        prefix_nibbles: &[u8],
        visitor: &mut dyn FnMut(ethrex_common::H256, ethrex_common::U256) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        let prefix = nibble_path_from_unpacked(prefix_nibbles)?;
        let mut user_err: Option<StoreError> = None;
        self.state_snap
            .visit_storage_prefix(AccountHash(H256(hashed_address.0)), prefix, |slot, val| {
                if user_err.is_some() {
                    return Ok(());
                }
                if let Err(err) = visitor(
                    ethrex_common::H256::from(slot.0.0),
                    ethrex_common::U256::from_big_endian(&val.0),
                ) {
                    user_err = Some(err);
                }
                Ok(())
            })
            .map_err(map_db_err)?;
        if let Some(err) = user_err {
            return Err(err);
        }
        Ok(true)
    }

    fn extract_v6_state_level1_anchors(
        &self,
    ) -> Result<Option<[NativeSubtreeSummary; 16]>, StoreError> {
        let anchors = self
            .state_snap
            .state_level1_anchors_v6()
            .map_err(map_db_err)?;
        Ok(Some(std::array::from_fn(|i| {
            convert_subtree_summary(&anchors[i])
        })))
    }

    fn extract_v6_state_level3_anchors(
        &self,
    ) -> Result<Option<Vec<NativeSubtreeSummary>>, StoreError> {
        let anchors = self
            .state_snap
            .state_level3_anchors_v6()
            .map_err(map_db_err)?;
        Ok(Some(
            anchors
                .iter()
                .map(convert_subtree_summary_shallow)
                .collect(),
        ))
    }

    fn extract_v6_state_anchor_routed(
        &self,
        prefix_nibbles: &[u8],
        colocated: bool,
    ) -> Result<Option<NativeSubtreeSummary>, StoreError> {
        let prefix = nibble_path_from_unpacked(prefix_nibbles)?;
        let anchor = self
            .state_snap
            .state_anchor_at_prefix_routed_v6(prefix, colocated)
            .map_err(map_db_err)?;
        Ok(anchor.as_ref().map(convert_subtree_summary))
    }

    fn extract_v6_storage_root_anchor(
        &self,
        hashed_address: ethrex_common::H256,
    ) -> Result<Option<NativeSubtreeSummary>, StoreError> {
        let anchor = self
            .state_snap
            .storage_root_anchor_v6(AccountHash(H256(hashed_address.0)))
            .map_err(map_db_err)?;
        Ok(anchor.as_ref().map(convert_subtree_summary))
    }

    fn extract_v6_storage_anchor_routed(
        &self,
        hashed_address: ethrex_common::H256,
        prefix_nibbles: &[u8],
        colocated: bool,
    ) -> Result<Option<NativeSubtreeSummary>, StoreError> {
        let prefix = nibble_path_from_unpacked(prefix_nibbles)?;
        let anchor = self
            .state_snap
            .storage_anchor_at_prefix_routed_v6(
                AccountHash(H256(hashed_address.0)),
                prefix,
                colocated,
            )
            .map_err(map_db_err)?;
        Ok(anchor.as_ref().map(convert_subtree_summary))
    }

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

    fn visit_code_slab_codes(
        &self,
        visitor: &mut dyn FnMut(ethrex_common::H256, &[u8]) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        let Some(ref slab) = self.code_slab else {
            return Ok(false);
        };
        slab.visit_all(&mut |h, raw| visitor(ethrex_common::H256::from(h.0), raw))
            .map_err(|err| match err {
                ethrexdb::VisitCodeSlabError::Db(e) => map_db_err(e),
                ethrexdb::VisitCodeSlabError::Callback(e) => e,
            })?;
        Ok(true)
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

/// The archival sidecar's read view as [`EthrexDbHybridBackend::begin_history_read`] hands
/// it out: it answers only the tables the sidecar holds authoritatively, the chain history,
/// `CHAIN_DATA` and `FULLSYNC_REPLAY`, whose rows stand in for bodies not kept elsewhere. The sidecar keeps column families for other tables too, whose state
/// and code [`EthrexDbHybridReadView`] reads from EthrexDB and the CodeSlab instead, so a
/// read of any other table, or of typed state or code, fails here rather than answering
/// from rows that are not the live ones.
struct HistoryOnlyReadView {
    inner: Arc<dyn StorageReadView>,
    // Declared LAST so `inner` drops BEFORE releasing `.ethrex_datadir.lock`.
    _datadir_lock: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl HistoryOnlyReadView {
    /// `Ok` for a table this view answers, the error a read of any other table fails with
    /// otherwise.
    fn check(table: &'static str) -> Result<(), StoreError> {
        if table == CHAIN_DATA || table == FULLSYNC_REPLAY || CHAIN_HISTORY_TABLES.contains(&table)
        {
            Ok(())
        } else {
            Err(Self::refused(table))
        }
    }

    fn refused(what: &str) -> StoreError {
        StoreError::Custom(format!(
            "{what} is not readable through a chain history read view"
        ))
    }
}

impl StorageReadView for HistoryOnlyReadView {
    fn is_pinned_snapshot(&self) -> bool {
        self.inner.is_pinned_snapshot()
    }

    fn mounted_history(&self) -> Option<Arc<dyn crate::history_router::MountedHistory>> {
        self.inner.mounted_history()
    }

    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Self::check(table)?;
        self.inner.get(table, key)
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        Self::check(table)?;
        self.inner.get_pinned_with(table, key, f)
    }

    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        Self::check(table)?;
        self.inner.get_pinned_no_cache_with(table, key, f)
    }

    fn get_flat_account_typed(
        &self,
        _hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        Some(Err(Self::refused("account state")))
    }

    fn get_flat_storage_typed(
        &self,
        _hashed_address: &[u8; 32],
        _hashed_slot: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::U256>, StoreError>> {
        Some(Err(Self::refused("storage state")))
    }

    fn multi_get_flat_accounts_typed(
        &self,
        hashed_addresses: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<ethrex_common::types::AccountState>, StoreError>>> {
        Some(
            hashed_addresses
                .iter()
                .map(|_| Err(Self::refused("account state")))
                .collect(),
        )
    }

    fn multi_get_flat_storage_typed(
        &self,
        pairs: &[([u8; 32], [u8; 32])],
    ) -> Option<Vec<Result<Option<ethrex_common::U256>, StoreError>>> {
        Some(
            pairs
                .iter()
                .map(|_| Err(Self::refused("storage state")))
                .collect(),
        )
    }

    fn get_raw_code_typed(
        &self,
        _code_hash: &[u8; 32],
    ) -> Option<Result<Option<Bytes>, StoreError>> {
        Some(Err(Self::refused("contract code")))
    }

    fn get_raw_codes_batch_typed(
        &self,
        code_hashes: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<Bytes>, StoreError>>> {
        Some(
            code_hashes
                .iter()
                .map(|_| Err(Self::refused("contract code")))
                .collect(),
        )
    }

    fn multi_get_flat_mixed_typed(
        &self,
        _hashed_addresses: &[[u8; 32]],
        _storage_pairs: &[([u8; 32], [u8; 32])],
        _cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<
        Result<
            (
                Vec<Option<ethrex_common::types::AccountState>>,
                Vec<Option<ethrex_common::U256>>,
            ),
            StoreError,
        >,
    > {
        Some(Err(Self::refused("account and storage state")))
    }

    fn inline_merkle_v2_hashed_proof(
        &self,
        _state_root: ethrex_common::H256,
        _account_hash: ethrex_common::H256,
        _slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<crate::api::InlineMerkleV2Proof>, StoreError> {
        Err(Self::refused("state proof"))
    }

    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    ) {
        if Self::check(table).is_err() {
            for index in 0..keys.len() {
                f(index, Err(Self::refused(table)));
            }
            return;
        }
        self.inner.multi_get_pinned_with(table, keys, f)
    }

    fn warm_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
        attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> (usize, usize, bool) {
        if Self::check(table).is_err() {
            return (0, 0, false);
        }
        self.inner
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
        if Self::check(table).is_err() {
            return SpeculativeBatchResult::Completed(
                keys.iter().map(|_| Err(Self::refused(table))).collect(),
            );
        }
        self.inner.speculative_multi_get_until(
            table,
            keys,
            fill_cache,
            max_value_bytes,
            should_stop,
        )
    }

    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        if Self::check(table).is_err() {
            return keys.iter().map(|_| Err(Self::refused(table))).collect();
        }
        self.inner.multi_get(table, keys)
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        Self::check(table)?;
        self.inner.prefix_iterator(table, prefix)
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        Self::check(table)?;
        self.inner.first_key(table)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        Self::check(table)?;
        self.inner.last_key(table)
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
    state_store: Arc<EthrexStateStore>,
    code_slab: Option<Arc<CodeSlab>>,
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
        if let Some(ref slab) = self.code_slab {
            if !self.staged_codes.is_empty() {
                let items: Vec<(H256, &[u8])> = self
                    .staged_codes
                    .iter()
                    .map(|(h, b)| (*h, b.as_slice()))
                    .collect();
                slab.put_batch(&items).map_err(map_db_err)?;
                self.staged_codes.clear();
            }
            if !self.staged_code_metadata.is_empty() {
                for (h, val) in self.staged_code_metadata.drain(..) {
                    if !slab.contains(h) {
                        self.history_tx_dirty = true;
                        self.history_tx
                            .put(ACCOUNT_CODE_METADATA, h.as_bytes(), &val)?;
                    }
                }
            }
        }
        if self.history_tx_dirty {
            self.history_tx.commit()?;
            self.history_tx_dirty = false;
        }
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
        let store = self.state_store();
        let history_view = self.history.begin_read()?;
        let is_inline_merkle_v2 = store.database().is_format_v2();
        let state_snap = self
            .begin_state_snapshot(store.database(), At::Head)
            .map_err(map_db_err)?;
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
            prepared_proofs: LazyPreparedProofs::default(),
            _datadir_lock: self._datadir_lock.clone(),
        }))
    }

    /// The sidecar's own view: every chain-history table and `CHAIN_DATA` live there, so no
    /// EthrexDB state snapshot is opened, and [`Self::begin_read`] reads those tables from
    /// the same view. Reads of any other table through it fail (see
    /// [`HistoryOnlyReadView`]).
    fn begin_history_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(Arc::new(HistoryOnlyReadView {
            inner: self.history.begin_read()?,
            _datadir_lock: self._datadir_lock.clone(),
        }))
    }

    fn has_read_cache(&self) -> bool {
        true
    }

    fn mounted_history(&self) -> Option<Arc<dyn crate::history_router::MountedHistory>> {
        self.history.mounted_history()
    }

    fn set_mounted_history(
        &self,
        mounted: Option<Arc<dyn crate::history_router::MountedHistory>>,
    ) -> Result<(), StoreError> {
        self.ensure_writable("set_mounted_history")?;
        self.history.set_mounted_history(mounted)
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        if is_ethrexdb_state_table(table) {
            let store = self.state_store();
            let snap = self
                .begin_state_snapshot(store.database(), At::Head)
                .map_err(map_db_err)?;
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
        let snap = match self.begin_state_snapshot(store.database(), At::Head) {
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
        self.begin_state_snapshot(db, At::BlockHash(expected.hash))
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
        self.begin_state_snapshot(db, At::BlockHash(expected.hash))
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
    fn inline_merkle_v2_overlay_pressure(
        &self,
    ) -> Option<crate::api::InlineMerkleV2OverlayPressure> {
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return None;
        }
        let p = db.overlay_pressure();
        Some(crate::api::InlineMerkleV2OverlayPressure {
            active_layers: p.active_layers,
            sealed_layers: p.sealed_layers,
            max_window: p.max_window,
            active_bytes: p.active_bytes,
            budget_bytes: p.budget_bytes,
            durable_block_number: p.durable_block_number,
            head_block_number: p.head_block_number,
            chunks_ready: p.chunks_ready,
            chunks_total: p.chunks_total,
            chunk_bytes: p.chunk_bytes,
            reclaim_pending_bytes: p.reclaim_pending_bytes,
        })
    }

    #[inline]
    fn inline_merkle_v2_last_checkpoint_timings(
        &self,
    ) -> Option<crate::api::InlineMerkleV2CheckpointTimings> {
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return None;
        }
        let t = db.last_checkpoint_timings();
        let (code_slab_us, wal_sync_us) =
            self.last_ckpt_prep_us.lock().map(|g| *g).unwrap_or((0, 0));
        Some(crate::api::InlineMerkleV2CheckpointTimings {
            target_block: t.target_block,
            blocks: t.blocks,
            flat_ops: t.flat_ops,
            merkle_ops: t.merkle_ops,
            dirty_pages: t.dirty_pages,
            fl_pages: t.fl_pages,
            code_slab_us,
            wal_sync_us,
            fold_us: t.fold_us,
            prefetch_us: t.prefetch_us,
            flat_mutate_us: t.flat_mutate_us,
            merkle_mutate_us: t.merkle_mutate_us,
            fl_finalize_us: t.fl_finalize_us,
            write_pages_us: t.write_pages_us,
            sync1_us: t.sync1_us,
            root_write_us: t.root_write_us,
            sync2_us: t.sync2_us,
            cache_admit_us: t.cache_admit_us,
            row_cache_us: t.row_cache_us,
            anchor_cache_us: t.anchor_cache_us,
            rebase_us: t.rebase_us,
            db_total_us: t.total_us,
            cover_folded: t.cover_folded,
            cover_raw: t.cover_raw,
            flat_mutate_only_us: t.flat_mutate_only_us,
            flat_encode_us: t.flat_encode_us,
            flat_drop_us: t.flat_drop_us,
            wb_kicks: t.wb_kicks,
            wb_us: t.wb_us,
            cadm_admitted: t.cadm_admitted,
            cadm_snap_rebuilds: t.cadm_snap_rebuilds,
            ring_peak_layers: t.ring_peak_layers,
            ring_peak_bytes: t.ring_peak_bytes,
        })
    }

    #[inline]
    fn inline_merkle_v2_in_flight_checkpoint_target(&self) -> Option<(u64, ethrex_common::H256)> {
        self.in_flight_ckpt_target
            .lock()
            .ok()
            .and_then(|guard| *guard)
    }

    #[inline]
    fn lock_v2_branch_mutation(&self) -> Result<Option<V2BranchGuard<'_>>, StoreError> {
        self.ensure_writable("lock_v2_branch_mutation")?;
        self.v2_branch_lock.lock().map(Some)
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

    #[inline]
    fn inline_merkle_v2_durable_delta_run_count(&self) -> usize {
        self.state_store().database().durable_delta_run_count()
    }

    fn try_acquire_lookahead_permit(&self) -> Option<crate::api::LookaheadPermit> {
        crate::api::LookaheadPermit::try_acquire(&self.lookahead_in_flight)
    }

    fn prefetch_flat_state_hints(
        &self,
        accounts: &[ethrex_common::Address],
        storage: &[(ethrex_common::H256, ethrex_common::H256)],
        cancel: &std::sync::atomic::AtomicBool,
    ) {
        const SUB_BATCH_KEYS: usize = 256;
        if (accounts.is_empty() && storage.is_empty()) || cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut acc_off = 0usize;
        let mut stor_off = 0usize;
        let mut addrs = Vec::with_capacity(SUB_BATCH_KEYS);
        let mut slots = Vec::with_capacity(SUB_BATCH_KEYS);
        while acc_off < accounts.len() || stor_off < storage.len() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            addrs.clear();
            slots.clear();
            // Charge BOTH account and storage keys against one combined `SUB_BATCH_KEYS` budget
            // per short-lived `ReadSnapshot`.
            let acc_take = (accounts.len() - acc_off).min(SUB_BATCH_KEYS);
            let acc_end = acc_off + acc_take;
            for a in &accounts[acc_off..acc_end] {
                addrs.push(hash_address(&a.0));
            }
            acc_off = acc_end;
            let remaining = SUB_BATCH_KEYS.saturating_sub(acc_take);
            if remaining > 0 && stor_off < storage.len() {
                let stor_end = (stor_off + remaining).min(storage.len());
                for &(a, s) in &storage[stor_off..stor_end] {
                    slots.push((AccountHash(H256(a.0)), SlotHash(H256(s.0))));
                }
                stor_off = stor_end;
            }
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let store = self.state_store();
            let Ok(snap) = store.database().begin_read(At::Head) else {
                break;
            };
            let _ = snap.prefetch_mixed(&addrs, &slots, &[]);
            drop(snap);
        }
    }

    fn get_inline_merkle_v2_hashed_proof(
        &self,
        state_root: ethrex_common::H256,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<crate::api::InlineMerkleV2Proof>, StoreError> {
        let _fence = self.pub_fence.acquire_shared()?;
        let store = self.state_store();
        let db = store.database();
        if !db.is_format_v2() {
            return Ok(None);
        }
        if state_root == *ethrex_common::constants::EMPTY_TRIE_HASH {
            return Ok(Some(empty_state_proof(slot_hashes)));
        }
        let snap = match self.begin_state_snapshot(db, At::StateRoot(H256(state_root.0))) {
            Ok(snap) => snap,
            Err(ethrexdb::DbError::StateUnavailable) => return Ok(None),
            Err(err) => return Err(map_db_err(err)),
        };
        let proof = snap
            .get_proof_v6(
                AccountHash(H256(account_hash.0)),
                &db_slot_hashes(slot_hashes),
            )
            .map_err(map_db_err)?;
        Ok(Some(convert_account_proof(proof)))
    }

    fn open_inline_merkle_v2_proof_reader(
        &self,
        state_root: ethrex_common::H256,
    ) -> Result<Option<Arc<dyn crate::api::InlineMerkleV2ProofReader>>, StoreError> {
        if state_root == *ethrex_common::constants::EMPTY_TRIE_HASH {
            if !self.state_store().database().is_format_v2() {
                return Ok(None);
            }
            return Ok(Some(Arc::new(EthrexDbProofReader::new(
                state_root,
                None,
                self._datadir_lock.clone(),
            ))));
        }
        // The fence is held only while the snapshot is taken: the reader owns the snapshot
        // afterwards, so a reader kept for a witness built later never delays an exclusive
        // publication.
        let snapshot = {
            let _fence = self.pub_fence.acquire_shared()?;
            let store = self.state_store();
            let db = store.database();
            if !db.is_format_v2() {
                return Ok(None);
            }
            match db.begin_read(At::StateRoot(H256(state_root.0))) {
                Ok(snapshot) => snapshot,
                Err(ethrexdb::DbError::StateUnavailable) => return Ok(None),
                Err(err) => return Err(map_db_err(err)),
            }
        };
        if snapshot.state_root() != H256(state_root.0) {
            return Ok(None);
        }
        Ok(Some(Arc::new(EthrexDbProofReader::new(
            state_root,
            Some(snapshot),
            self._datadir_lock.clone(),
        ))))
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
        // Checkpoints reserve their target under the branch lock, so the check below holds only
        // under it too. Taken before `pub_fence`, as the lock order requires.
        let _branch_guard = self.v2_branch_lock.lock_unless_held()?;
        let _fence = self.pub_fence.acquire_shared()?;
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return Ok(false);
        }
        // Rolling the head back one block discards it, so it must sit above a reserved target.
        if let Some((target_number, target_hash)) =
            self.inline_merkle_v2_in_flight_checkpoint_target()
            && block_number <= target_number
            && store.database().head_block().hash == H256(block_hash.0)
        {
            return Err(StoreError::Custom(format!(
                "ethrexdb v2 rollback of block {block_number} ({block_hash:#x}) conflicts with in-flight EthrexDB checkpoint at block {target_number} ({target_hash:#x})"
            )));
        }
        let expected = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: H256(state_root.0),
        };
        if store.database().head_block() != expected {
            return Ok(false);
        }
        let floor = self.effective_rollback_floor(&store);
        if block_number == 0 || block_number - 1 < floor {
            return Err(StoreError::Custom(format!(
                "ethrexdb v2 rollback_if_head rejected: rolling back block {block_number} ({block_hash:#x}) would drop head below effective rollback floor {floor}"
            )));
        }
        store.rollback_if_head(expected).map_err(map_db_err)
    }

    fn rollback_inline_merkle_v2_to_block(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        self.ensure_writable("rollback_inline_merkle_v2_to_block")?;
        // See `rollback_inline_merkle_v2_if_head`.
        let _branch_guard = self.v2_branch_lock.lock_unless_held()?;
        let _fence = self.pub_fence.acquire_shared()?;
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return Ok(());
        }
        self.ensure_parent_head(&store, block_number, block_hash, state_root, true)?;
        Ok(())
    }

    fn checkpoint_inline_merkle_v2_through(
        &self,
        block_hash: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        self.ensure_writable("checkpoint_inline_merkle_v2_through")?;
        self.flush_or_checkpoint_canonical(CheckpointTarget::Block(block_hash), false)
            .map(|_| ())
    }

    fn checkpoint_inline_merkle_v2_canonical(
        &self,
        request: &CanonicalCheckpointRequest<'_>,
    ) -> Result<CanonicalCheckpointOutcome, StoreError> {
        self.ensure_writable("checkpoint_inline_merkle_v2_canonical")?;
        self.flush_or_checkpoint_canonical(CheckpointTarget::BelowCanonicalTip(request), false)
    }

    fn set_inline_merkle_v2_extended_blocks(&self, blocks: ExtendedBlocksSource) {
        *self
            .extended_blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(blocks);
    }

    fn inline_merkle_v2_overlay_budget_exhausted(&self) -> bool {
        self.overlay_budget_exhausted.load(Ordering::Acquire)
            || self
                .checkpoint_archive()
                .is_some_and(|archive| archive.wants_checkpoint())
    }

    fn set_checkpoint_archive_hook(&self, hook: Arc<dyn CheckpointArchiveHook>) {
        *self
            .checkpoint_archive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    #[cfg(any(test, feature = "testing"))]
    fn fail_next_checkpoint_for_test(&self, sealed: bool) {
        *self
            .failing_seal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(if sealed {
            FailingSeal::AfterRootWrite
        } else {
            FailingSeal::BeforeRootWrite
        });
    }

    fn flush_code_slab(&self) -> Result<(), StoreError> {
        self.ensure_writable("flush_code_slab")?;
        let _fence = self.pub_fence.acquire_shared()?;
        self.state_store().flush_code_slab().map_err(map_db_err)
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

        let manifest_path = pivot_manifest_path(&self.dir);
        let prev_path = prev_state_path(&self.dir);
        let live_path = self.dir.join(ETHREXDB_STATE_FILENAME);
        if !path_try_exists(&manifest_path, "stat pivot manifest for rollback")? {
            return Ok(());
        }
        let raw = std::fs::read(&manifest_path).map_err(|e| {
            StoreError::Custom(format!(
                "read pivot manifest {} for rollback: {e}",
                manifest_path.display()
            ))
        })?;
        let manifest: PivotInstallManifest = serde_json::from_slice(&raw)
            .map_err(|e| StoreError::Custom(format!("parse pivot manifest for rollback: {e}")))?;
        if !manifest.has_prev
            || !path_try_exists(&prev_path, "stat previous backup for pivot rollback")?
        {
            if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
                *prev_slot = None;
            }
            return Ok(());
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
                .map(|p| (Arc::clone(&p.store), p.sealed_rollback_floor))
        });
        let (restored_store, restored_sealed_floor) = if let Some((prev_store, prev_floor)) =
            retained_prev
        {
            // Fast, lock-free rollback path: reuse the already-open `Arc<EthrexStateStore>`
            // referencing the exact hard-linked `.prev` inode so pinned `ReadSnapshot`s (up to
            // 30s) can never block rollback with `FileLocked`.
            let _ = remove_file_if_exists(&default_lidx_path(&live_path));
            let _ = remove_file_if_exists(&default_sflt_path(&live_path));
            ethrexdb::remove_delta_run_sidecars(&live_path).map_err(map_db_err)?;
            std::fs::rename(&prev_path, &live_path).map_err(|e| {
                StoreError::Custom(format!(
                    "rollback rename {} -> {}: {e}",
                    prev_path.display(),
                    live_path.display()
                ))
            })?;
            prev_store
                .database()
                .set_sidecar_base_path(live_path.clone())
                .map_err(map_db_err)?;
            (prev_store, prev_floor)
        } else {
            if !matches!(
                validate_ethrexdb_file_head(&prev_path, expected_prev)?,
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
            let restored_db = open_existing_database_with_mode(
                &prev_path,
                self.base_cfg,
                self.io_mode,
                self.queue_depth,
                self.workers,
            )?;
            let _ = remove_file_if_exists(&default_lidx_path(&live_path));
            let _ = remove_file_if_exists(&default_sflt_path(&live_path));
            ethrexdb::remove_delta_run_sidecars(&live_path).map_err(map_db_err)?;
            std::fs::rename(&prev_path, &live_path).map_err(|e| {
                StoreError::Custom(format!(
                    "rollback rename {} -> {}: {e}",
                    prev_path.display(),
                    live_path.display()
                ))
            })?;
            restored_db
                .set_sidecar_base_path(live_path.clone())
                .map_err(map_db_err)?;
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
        self.overlay_budget_exhausted
            .store(false, Ordering::Release);
        self.sealed_rollback_floor
            .store(restored_sealed_floor, Ordering::Release);
        if let Ok(mut target_guard) = self.in_flight_ckpt_target.lock() {
            *target_guard = None;
        }
        if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
            *prev_slot = None;
        }
        drop(old_store);
        fsync_file_and_parent(&live_path, &self.dir)?;
        remove_file_if_exists(&manifest_path)?;
        fsync_dir(&self.dir)?;
        Ok(())
    }

    fn sync_committed_pivot_wal(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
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
        let _fence = self.pub_fence.acquire_shared()?;
        let manifest_path = pivot_manifest_path(&self.dir);
        let state_store = self.state_store();
        let head = state_store.database().head_block();
        let expected = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: H256(state_root.0),
        };
        if path_try_exists(&manifest_path, "stat pivot manifest before wal sync")? {
            let manifest_ok = if head == expected {
                true
            } else {
                let raw = std::fs::read(&manifest_path).map_err(|e| {
                    StoreError::Custom(format!(
                        "read pivot manifest {} before wal sync: {e}",
                        manifest_path.display()
                    ))
                })?;
                let manifest: PivotInstallManifest = serde_json::from_slice(&raw).map_err(|e| {
                    StoreError::Custom(format!("parse pivot manifest before wal sync: {e}"))
                })?;
                manifest.target_block_number == block_number
                    && manifest.target_block_hash == block_hash.0
                    && manifest.target_state_root == state_root.0
                    && is_pivot_manifest_committed(&*self.history, &manifest)?
                    && live_state_matches_committed_manifest(
                        &state_store,
                        &*self.history,
                        &manifest,
                        |db, at| self.begin_state_snapshot(db, at),
                    )?
            };
            if !manifest_ok {
                return Err(StoreError::Custom(format!(
                    "sync_committed_pivot_wal head mismatch: expected {expected:?}, got {head:?}"
                )));
            }
        }
        StorageBackend::sync_wal(&*self.history)?;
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
        let _fence = self.pub_fence.acquire_shared()?;
        let manifest_path = pivot_manifest_path(&self.dir);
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
            let raw = std::fs::read(&manifest_path).map_err(|e| {
                StoreError::Custom(format!(
                    "read pivot manifest {} for completion: {e}",
                    manifest_path.display()
                ))
            })?;
            let manifest: PivotInstallManifest = serde_json::from_slice(&raw).map_err(|e| {
                StoreError::Custom(format!("parse pivot manifest for completion: {e}"))
            })?;
            manifest.target_block_number == block_number
                && manifest.target_block_hash == block_hash.0
                && manifest.target_state_root == state_root.0
                && is_pivot_manifest_committed(&*self.history, &manifest)?
                && live_state_matches_committed_manifest(
                    &state_store,
                    &*self.history,
                    &manifest,
                    |db, at| self.begin_state_snapshot(db, at),
                )?
        };
        if !manifest_ok {
            return Err(StoreError::Custom(format!(
                "complete_pivot_installation head mismatch: expected {expected:?}, got {head:?}"
            )));
        }
        // Fsync the sidecar WAL containing the canonical FCU and `flushed_upto` marker BEFORE
        // unlinking either recovery file so power loss during this window can never lose the
        // canonical sidecar commit while removing the manifest and `.prev` backup.
        StorageBackend::sync_wal(&*self.history)?;
        remove_file_if_exists(&manifest_path)?;
        // Clear `pending_prev_store` immediately once the manifest is removed so a subsequent
        // `.prev` unlink or `fsync_dir` error can never strand a stale retained handle.
        if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
            *prev_slot = None;
        }
        remove_file_if_exists(&prev_state_path(&self.dir))?;
        fsync_dir(&self.dir)?;
        Ok(())
    }

    fn recovered_pivot_installation(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        self.recovered_pivot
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
        let _branch_guard = self.lock_branch_unless_extending_head(
            parent_block_number,
            parent_block_hash,
            parent_state_root,
        )?;
        let fence = self.pub_fence.acquire_shared()?;
        if let Some(exp) = expected_generation
            && fence.generation != exp
        {
            return Err(StoreError::Custom(format!(
                "ethrexdb generation changed before commit (expected {}, current {})",
                exp, fence.generation
            )));
        }
        let store = self.state_store();
        self.check_rollback_window(&store, block_number)?;
        let parent = self.ensure_parent_head(
            &store,
            parent_block_number,
            parent_block_hash,
            parent_state_root,
            true,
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
            .map_err(map_db_err);
        note_commit_result(&self.overlay_budget_exhausted, &receipt);
        let receipt = receipt?;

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
        let Some(mut session) = self.begin_intermediate_root_session(
            parent_block_number,
            parent_block_hash,
            parent_state_root,
            1,
        )?
        else {
            return Ok(None);
        };
        session.apply(updates).map(Some)
    }

    fn begin_intermediate_root_session(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        max_depth: usize,
    ) -> Result<Option<Box<dyn crate::api::IntermediateRootSession>>, StoreError> {
        // The fence is held only while the parent's branch is opened: the branch pins the
        // parent's snapshot, so applying updates to it, which hashes every bucket they touch,
        // never delays an exclusive publication.
        let branch = {
            let _fence = self.pub_fence.acquire_shared()?;
            let store = self.state_store();
            let db = store.database();
            if !db.is_format_v2() {
                return Ok(None);
            }
            let limits = BranchLimits {
                max_depth: max_depth.max(1),
                max_overlay_bytes: self
                    .base_cfg
                    .overlay_budget_bytes
                    .clamp(512 * 1024 * 1024, 1024 * 1024 * 1024),
            };
            let Some(branch) = begin_held_block_branch(
                db,
                parent_block_number,
                parent_block_hash,
                parent_state_root,
                limits,
            )?
            else {
                return Ok(None);
            };
            branch
        };
        let Some(candidate_number) = branch.block().number.checked_add(1) else {
            return Err(StoreError::Custom(
                "ethrexdb preview block number overflow".to_string(),
            ));
        };
        let current_root = ethrex_common::H256::from(branch.state_root().0);
        let base_branch = branch.fork();
        let cursor = branch
            .into_cursor()
            .map_err(|e| StoreError::Custom(format!("ethrexdb preview cursor init error: {e}")))?;
        let branch_executor = self.get_or_init_branch_executor();
        Ok(Some(Box::new(EthrexDbIntermediateRootSession {
            base_branch,
            cursor: Some(cursor),
            branch_executor,
            folded_flat: FoldedFlatUpdates::default(),
            addr_hashes: FxHashMap::default(),
            slot_hashes: FxHashMap::default(),
            candidate_number,
            current_root,
        })))
    }

    fn begin_flat_v2_preview_branch(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        max_depth: usize,
        max_overlay_bytes: usize,
    ) -> Result<Option<Box<dyn InlineMerkleV2PreviewBranch>>, StoreError> {
        // A zero canonical budget means "unbounded" to ethrexdb, so it never lowers the cap.
        let canonical_budget = self.base_cfg.overlay_budget_bytes;
        let limits = SimArenaLimits {
            max_depth,
            max_arena_bytes: if canonical_budget == 0 {
                max_overlay_bytes
            } else {
                max_overlay_bytes.min(canonical_budget)
            },
        };
        // The fence is held only while the arena pins its snapshot: the arena owns that
        // snapshot afterwards, so a long-lived branch never delays an exclusive publication.
        let arena = {
            let _fence = self.pub_fence.acquire_shared()?;
            let store = self.state_store();
            let db = store.database();
            if !db.is_format_v2() {
                return Ok(None);
            }
            begin_held_block_sim_arena(
                db,
                parent_block_number,
                parent_block_hash,
                parent_state_root,
                limits,
            )?
        };
        Ok(arena.map(|arena| {
            Box::new(EthrexDbPreviewBranch {
                arena,
                max_arena_bytes: limits.max_arena_bytes,
                poisoned: false,
                _datadir_lock: self._datadir_lock.clone(),
            }) as Box<dyn InlineMerkleV2PreviewBranch>
        }))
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
        self.begin_v2_session(
            parent_block_number,
            parent_block_hash,
            parent_state_root,
            block_number,
            block_hash,
            expected_generation,
            true,
        )
    }

    fn begin_inline_merkle_v2_session_extending_head(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_generation: Option<u64>,
    ) -> Result<Box<dyn InlineMerkleV2Session + '_>, StoreError> {
        self.ensure_writable("begin_inline_merkle_v2_session_extending_head")?;
        self.begin_v2_session(
            parent_block_number,
            parent_block_hash,
            parent_state_root,
            block_number,
            block_hash,
            expected_generation,
            false,
        )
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
        let store = self.state_store();
        let history_view = self.history.begin_snapshot_read()?;
        let is_inline_merkle_v2 = store.database().is_format_v2();
        let state_snap = self
            .begin_state_snapshot(store.database(), At::Head)
            .map_err(map_db_err)?;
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
            prepared_proofs: LazyPreparedProofs::default(),
            _datadir_lock: self._datadir_lock.clone(),
        }))
    }

    fn begin_snapshot_read_at_state_root(
        &self,
        state_root: ethrex_common::H256,
    ) -> Result<Arc<dyn StorageReadView>, StoreError> {
        #[cfg(any(test, feature = "testing"))]
        {
            let hook = self
                .snapshot_open_hook
                .lock()
                .ok()
                .and_then(|hook| hook.clone());
            if let Some(hook) = hook {
                hook(state_root);
            }
        }
        self.begin_snapshot_read_at(At::StateRoot(H256(state_root.0)))
    }

    fn begin_snapshot_read_at_block_hash(
        &self,
        block_hash: ethrex_common::types::BlockHash,
    ) -> Result<Arc<dyn StorageReadView>, StoreError> {
        self.begin_snapshot_read_at(At::BlockHash(H256(block_hash.0)))
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        self.ensure_writable("begin_write")?;
        let store = self.state_store();
        let history_tx = self.history.begin_write()?;
        Ok(Box::new(EthrexDbHybridWriteBatch {
            history_tx,
            history_tx_dirty: false,
            code_slab: store.code_slab(),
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
            let state_snap = self
                .begin_state_snapshot(store.database(), At::Head)
                .map_err(map_db_err)?;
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
        // Strict lock order: the archive's guard -> ckpt_lock -> v2_branch_lock ->
        // pub_fence(exclusive).
        // Holding `v2_branch_lock` + `pub_fence(exclusive)` across the durable flush, RocksDB
        // checkpoint, and `ethrexdb.dat` copy guarantees that canonical RocksDB metadata and
        // EthrexDB's durable head are captured at the exact same atomic block boundary (no FCU
        // can interleave between sealing and RocksDB checkpointing).
        let archive = self.checkpoint_archive();
        let _archive_guard = archive.as_deref().map(|hook| hook.enter()).transpose()?;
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
        if !self.pivot_installation_settled(&store, archive.is_some())? {
            return Err(StoreError::Custom(
                "cannot create checkpoint while a snap-sync pivot installation is in progress"
                    .to_string(),
            ));
        }
        if let Ok(mut prev_slot) = self.pending_prev_store.lock() {
            *prev_slot = None;
        }
        let selected = if store.database().is_format_v2() {
            self.select_canonical_checkpoint_target_under_branch_lock(
                &store,
                &CheckpointTarget::CanonicalTip,
            )?
        } else {
            None
        };
        // The copy holds canonical metadata and state at one block, the tip, so it is refused
        // rather than sealed short of the tip while a block being extended keeps it there. The
        // tip stays reserved until it is sealed: a block registered meanwhile finds the rollback
        // floor at the tip already, instead of losing its rollback point later while it is held.
        let _in_flight_guard = selected
            .map(|selected| self.reserve_checkpoint_through_block(&store, selected))
            .transpose()?;

        #[cfg(test)]
        if selected.is_some() {
            self.run_checkpoint_reserved_hook();
        }

        store.flush_code_slab().map_err(map_db_err)?;
        self.history.flush()?;
        if let Some(selected) = selected {
            self.seal_durable_head(&store, archive.as_deref(), selected)?;
        }
        if store.database().durable_delta_run_count() > 0 {
            store
                .database()
                .flush_durable_delta_runs()
                .map_err(map_db_err)?;
        }
        self.history.create_checkpoint(path)?;

        // Copy EthrexDB state file and optional CodeSlab under the exclusive publication fence so
        // the checkpoint directory contains a generation-consistent snapshot of every store.
        let src_state = self.dir.join(ETHREXDB_STATE_FILENAME);
        let dst_state = path.join(ETHREXDB_STATE_FILENAME);
        std::fs::copy(&src_state, &dst_state).map_err(|e| {
            StoreError::Custom(format!(
                "copy {} -> {}: {e}",
                src_state.display(),
                dst_state.display()
            ))
        })?;
        fsync_file_and_parent(&dst_state, path)?;

        if self.code_slab_enabled
            && let Some(ref src_code) = self.code_slab_path
            && src_code.exists()
        {
            let dst_code = path.join(ETHREXDB_CODE_FILENAME);
            std::fs::copy(src_code, &dst_code).map_err(|e| {
                StoreError::Custom(format!(
                    "copy {} -> {}: {e}",
                    src_code.display(),
                    dst_code.display()
                ))
            })?;
            fsync_file_and_parent(&dst_code, path)?;
            // Always bind the checkpoint's copied sidecar metadata to `@checkpoint/code.slab` so
            // reopening the self-contained checkpoint inside the same process honors the bundled
            // slab even when the live process has `ETHREXDB_CODE_SLAB_PATH` pointing elsewhere.
            H::rebind_checkpoint_metadata(
                path,
                MISC_VALUES,
                CODE_SLAB_PATH_META_KEY,
                CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL.as_bytes(),
            )?;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), StoreError> {
        self.ensure_writable("flush")?;
        self.flush_or_checkpoint_canonical(CheckpointTarget::CanonicalTip, true)
            .map(|_| ())
    }

    fn sync_wal(&self) -> Result<(), StoreError> {
        self.ensure_writable("sync_wal")?;
        self.history.sync_wal()
    }

    fn put_raw_codes_to_code_slab(
        &self,
        codes: &[(ethrex_common::H256, &[u8])],
    ) -> Result<bool, StoreError> {
        self.ensure_writable("put_raw_codes_to_code_slab")?;
        let store = self.state_store();
        let Some(slab) = store.code_slab() else {
            return Ok(false);
        };
        if !codes.is_empty() {
            let items: Vec<(H256, &[u8])> =
                codes.iter().map(|&(h, raw)| (H256(h.0), raw)).collect();
            slab.put_batch(&items).map_err(map_db_err)?;
        }
        Ok(true)
    }

    fn flush_cancellable(&self, cancel: &std::sync::atomic::AtomicBool) -> Result<(), StoreError> {
        self.ensure_writable("flush_cancellable")?;
        // Post-snap background maintenance only needs to flush sidecar CF memtables to SSTs:
        // `complete_pivot_installation` already fsynced EthrexDB + sidecar WAL at the pivot, so
        // avoiding `ckpt_lock` / `pub_fence` / `checkpoint_through` keeps live catchup blocks and
        // live checkpointing completely uncontended.
        self.history.flush_cancellable(cancel)
    }

    fn flush_for_shutdown(&self) -> Result<(), StoreError> {
        self.ensure_writable("flush_for_shutdown")?;
        self.shut_down_through(CheckpointTarget::CanonicalTip)
    }

    fn flush_for_shutdown_retaining(&self, retain: u64) -> Result<(), StoreError> {
        self.ensure_writable("flush_for_shutdown_retaining")?;
        self.shut_down_through(CheckpointTarget::BelowCanonicalTip(
            &CanonicalCheckpointRequest {
                retain,
                relieve_capacity: false,
                extended_blocks: &|f| self.visit_extended_blocks(f),
                caller_block: None,
                admit: &|| Ok(true),
                defer_pivot_recovery: false,
            },
        ))
    }

    fn compact_all_cfs(&self) -> Result<(), StoreError> {
        self.ensure_writable("compact_all_cfs")?;
        self.flush()?;
        self.history.compact_all_cfs()
    }

    fn compact_table(&self, table: &'static str) -> Result<(), StoreError> {
        if is_ethrexdb_state_table(table) {
            return Ok(());
        }
        StorageBackend::compact_table(&*self.history, table)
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
    overlay_budget_exhausted: Arc<AtomicBool>,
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

        // Batch-hash uncached addresses and storage slots via SIMD Keccak (`keccak256_batch`)
        // before per-account ingestion so `merkle-coord` avoids scalar `hash_single_v4` stalls.
        if batch.accounts.len() >= 4 {
            let mut missing_addrs: Vec<ethrex_common::Address> = Vec::new();
            for upd in &batch.accounts {
                if !self.addr_hash_cache.contains_key(&upd.address) {
                    missing_addrs.push(upd.address);
                }
            }
            if missing_addrs.len() >= 4 {
                missing_addrs.sort_unstable();
                missing_addrs.dedup();
                if missing_addrs.len() >= 4 {
                    let inputs: Vec<&[u8]> = missing_addrs.iter().map(|a| a.0.as_slice()).collect();
                    let mut out = vec![H256::ZERO; missing_addrs.len()];
                    ethrexdb::keccak256_batch(&inputs, &mut out);
                    for (addr, h) in missing_addrs.into_iter().zip(out) {
                        self.addr_hash_cache.insert(addr, AccountHash(h));
                    }
                }
            }
        }
        if batch.storage_slots.len() >= 4 {
            let mut missing_slots: Vec<ethrex_common::H256> = Vec::new();
            for &(raw_slot, _) in &batch.storage_slots {
                if !self.slot_hash_cache.contains_key(&raw_slot) {
                    missing_slots.push(raw_slot);
                }
            }
            if missing_slots.len() >= 4 {
                missing_slots.sort_unstable();
                missing_slots.dedup();
                if missing_slots.len() >= 4 {
                    let inputs: Vec<&[u8]> = missing_slots.iter().map(|s| s.0.as_slice()).collect();
                    let mut out = vec![H256::ZERO; missing_slots.len()];
                    ethrexdb::keccak256_batch(&inputs, &mut out);
                    for (raw_slot, h) in missing_slots.into_iter().zip(out) {
                        self.slot_hash_cache.insert(raw_slot, SlotHash(h));
                    }
                }
            }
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

        let receipt = self.session.finish(update).map_err(map_db_err);
        note_commit_result(&self.overlay_budget_exhausted, &receipt);
        let receipt = receipt?;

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

    type ProofParts = (
        Option<ethrex_common::types::AccountState>,
        Vec<Vec<u8>>,
        Vec<(ethrex_common::H256, CommonU256, Vec<Vec<u8>>)>,
    );

    fn proof_parts(proof: crate::api::InlineMerkleV2Proof) -> ProofParts {
        (proof.account, proof.account_proof, proof.storage_proofs)
    }

    /// A snapshot of a state root the database does not hold, never or no longer, SHALL fail
    /// as unavailable state, which callers tell apart from a failure to read the database.
    #[test]
    fn a_snapshot_of_a_state_not_held_fails_as_unavailable_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
        let (accts, slot_opener, samples) = sample_bulk_accounts();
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
            .expect("bulk load parent");
        let (child_root, _, _) = backend
            .commit_flat_v2_block(
                50,
                parent_hash,
                parent_root,
                51,
                ethrex_common::H256::from([0x11; 32]),
                None,
                &[make_update(
                    samples[0].0,
                    Some(AccountInfo {
                        nonce: 2,
                        balance: CommonU256::from(5u64),
                        code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                    }),
                    &[],
                    false,
                )],
            )
            .expect("commit child");
        assert!(
            backend
                .begin_snapshot_read_at_state_root(child_root)
                .is_ok()
        );
        backend
            .rollback_inline_merkle_v2_to_block(50, parent_hash, parent_root)
            .expect("roll the child back");
        assert!(
            backend
                .begin_snapshot_read_at_state_root(parent_root)
                .is_ok()
        );
        for root in [child_root, ethrex_common::H256::repeat_byte(0x77)] {
            match backend.begin_snapshot_read_at_state_root(root) {
                Err(StoreError::StateUnavailable(unavailable)) => {
                    assert_eq!(unavailable.state_root, root);
                }
                Err(other) => panic!("{root:#x}: expected unavailable state, got {other}"),
                Ok(_) => panic!("{root:#x}: the database does not hold this state"),
            }
        }
    }

    /// A proof reader SHALL give, for every account and list of slots, the proof the one-shot
    /// call gives at its root, from several threads at once; the read view of that root SHALL
    /// give it too; and the reader SHALL keep proving its root after that state leaves the
    /// database.
    #[test]
    fn proof_reader_matches_one_shot_proofs_and_outlives_its_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend =
            EthrexDbHybridBackend::open(dir.path(), 32 * 1024 * 1024).expect("open hybrid");
        let (accts, slot_opener, samples) = sample_bulk_accounts();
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
            .expect("bulk load parent");
        // The child rewrites and adds slots of account 1 and creates an account.
        let (addr_1, _, raw_slot_1, _) = samples[0];
        let created = Address::from_slice(&[0xCC; 20]);
        let child_hash = ethrex_common::H256::from([0x11; 32]);
        let (child_root, _, _) = backend
            .commit_flat_v2_block(
                50,
                parent_hash,
                parent_root,
                51,
                child_hash,
                None,
                &[
                    make_update(
                        addr_1,
                        Some(AccountInfo {
                            nonce: 2,
                            balance: CommonU256::from(5u64),
                            code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                        }),
                        &[
                            (raw_slot_1, CommonU256::from(77u64)),
                            (
                                ethrex_common::H256::from([0xA1; 32]),
                                CommonU256::from(1u64),
                            ),
                        ],
                        false,
                    ),
                    make_update(
                        created,
                        Some(AccountInfo {
                            nonce: 1,
                            balance: CommonU256::from(9u64),
                            code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
                        }),
                        &[],
                        false,
                    ),
                ],
            )
            .expect("commit child");
        assert_ne!(child_root, parent_root);

        let slot_hash = |raw: ethrex_common::H256| ethrex_common::H256::from(hash_slot(&raw.0).0.0);
        let account_hash =
            |address: Address| ethrex_common::H256::from(hash_address(&address.0).0.0);
        // Each sample account with its slots, one of them repeated, and a slot it lacks; an
        // account without slots asked; the created account; and an absent account.
        let mut requests: Vec<(ethrex_common::H256, Vec<ethrex_common::H256>)> = samples
            .chunks(4)
            .map(|chunk| {
                let mut slots: Vec<_> = chunk.iter().map(|sample| slot_hash(sample.2)).collect();
                slots.push(slots[0]);
                slots.push(slot_hash(ethrex_common::H256::from([0xEE; 32])));
                (chunk[0].1, slots)
            })
            .collect();
        requests.push((samples[4].1, Vec::new()));
        requests.push((account_hash(created), vec![slot_hash(raw_slot_1)]));
        requests.push((
            account_hash(Address::from_slice(&[0xAB; 20])),
            vec![slot_hash(raw_slot_1)],
        ));

        let one_shot: Vec<ProofParts> = requests
            .iter()
            .map(|(account, slots)| {
                proof_parts(
                    backend
                        .get_inline_merkle_v2_hashed_proof(child_root, *account, slots)
                        .expect("one-shot proof")
                        .expect("child state held"),
                )
            })
            .collect();
        assert!(one_shot.iter().all(|proof| !proof.1.is_empty()));

        let view = backend
            .begin_snapshot_read_at_state_root(child_root)
            .expect("view of the child");
        for ((account, slots), expected) in requests.iter().zip(&one_shot) {
            let proof = view
                .inline_merkle_v2_hashed_proof(child_root, *account, slots)
                .expect("view proof")
                .expect("the view reads inline-Merkle state");
            assert_eq!(&proof_parts(proof), expected);
            assert!(
                view.inline_merkle_v2_hashed_proof(parent_root, *account, slots)
                    .expect("view proof")
                    .is_none(),
                "a view proves only the root it reads"
            );
        }

        let reader = backend
            .open_inline_merkle_v2_proof_reader(child_root)
            .expect("open reader")
            .expect("child state held");
        assert_eq!(reader.state_root(), child_root);
        let reader = reader.as_ref();
        let prove_all = || {
            for ((account, slots), expected) in requests.iter().zip(&one_shot) {
                let proof = reader.prove_hashed(*account, slots).expect("reader proof");
                assert_eq!(&proof_parts(proof), expected);
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(prove_all);
            }
        });

        // Rolling the child back takes its state out of the database; the reader keeps it.
        backend
            .rollback_inline_merkle_v2_to_block(50, parent_hash, parent_root)
            .expect("roll the child back");
        assert!(
            backend
                .get_inline_merkle_v2_hashed_proof(child_root, requests[0].0, &requests[0].1)
                .expect("one-shot proof")
                .is_none(),
            "the rolled-back state is gone"
        );
        assert!(
            backend
                .open_inline_merkle_v2_proof_reader(child_root)
                .expect("open reader")
                .is_none()
        );
        prove_all();

        // The empty state proves every account absent and every slot zero, with no nodes.
        let empty = backend
            .open_inline_merkle_v2_proof_reader(ethrex_common::H256::from(EMPTY_TRIE_HASH.0))
            .expect("open reader")
            .expect("the empty state is always held");
        let slots = [slot_hash(raw_slot_1), slot_hash(raw_slot_1)];
        assert_eq!(
            proof_parts(
                empty
                    .prove_hashed(requests[0].0, &slots)
                    .expect("empty proof")
            ),
            proof_parts(
                backend
                    .get_inline_merkle_v2_hashed_proof(
                        ethrex_common::H256::from(EMPTY_TRIE_HASH.0),
                        requests[0].0,
                        &slots,
                    )
                    .expect("one-shot empty proof")
                    .expect("the empty state is always held")
            )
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

    fn preview_info(balance: u64, nonce: u64) -> Option<AccountInfo> {
        Some(AccountInfo {
            nonce,
            balance: CommonU256::from(balance),
            code_hash: ethrex_common::H256::from(ethrexdb::EMPTY_KECCAK_HASH.0),
        })
    }

    fn preview_slot(byte: u8) -> ethrex_common::H256 {
        ethrex_common::H256::from([byte; 32])
    }

    /// The bulk-loaded slot `s` (1..=4) of sample account `i` (1..=8).
    fn sample_slot(i: u8, s: u8) -> ethrex_common::H256 {
        ethrex_common::H256::from([i.wrapping_mul(17) ^ s; 32])
    }

    /// One block's changes per entry, chained on the bulk-loaded sample state: repeated
    /// writes to one slot, zero-value deletions, a storage reset followed by writes in the next
    /// blocks, a destruction and a later re-creation, a new account, and a block that changes
    /// nothing.
    fn preview_branch_blocks() -> Vec<Vec<AccountUpdate>> {
        let a = Address::from_slice(&[0x01; 20]);
        let b = Address::from_slice(&[0x02; 20]);
        let c = Address::from_slice(&[0x03; 20]);
        let new = Address::from_slice(&[0xC1; 20]);
        vec![
            vec![
                make_update(
                    a,
                    preview_info(10, 1),
                    &[(sample_slot(1, 1), CommonU256::from(7u64))],
                    false,
                ),
                make_update(
                    b,
                    preview_info(20, 2),
                    &[(sample_slot(2, 2), CommonU256::from(0u64))],
                    false,
                ),
            ],
            vec![make_update(
                a,
                None,
                &[
                    (sample_slot(1, 1), CommonU256::from(8u64)),
                    (preview_slot(0xA0), CommonU256::from(1u64)),
                ],
                false,
            )],
            // Storage reset: every slot `b` held before is gone, only these remain.
            vec![make_update(
                b,
                preview_info(21, 2),
                &[(preview_slot(0xB0), CommonU256::from(3u64))],
                true,
            )],
            vec![],
            vec![make_update(
                b,
                None,
                &[(preview_slot(0xB1), CommonU256::from(4u64))],
                false,
            )],
            vec![
                make_update(
                    b,
                    None,
                    &[(preview_slot(0xB0), CommonU256::from(0u64))],
                    false,
                ),
                AccountUpdate::removed(c),
            ],
            vec![make_update(
                new,
                preview_info(1, 0),
                &[(preview_slot(0xC0), CommonU256::from(9u64))],
                false,
            )],
            // Re-created over the destroyed account: none of its old storage comes back.
            vec![make_update(
                c,
                preview_info(5, 0),
                &[(sample_slot(3, 4), CommonU256::from(2u64))],
                true,
            )],
            vec![make_update(
                a,
                preview_info(11, 2),
                &[(sample_slot(1, 1), CommonU256::from(9u64))],
                false,
            )],
        ]
    }

    fn bulk_loaded_preview_parent() -> (
        tempfile::TempDir,
        EthrexDbHybridBackend,
        ethrex_common::H256,
        ethrex_common::H256,
    ) {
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
            .expect("bulk load parent");
        (dir, backend, parent_hash, parent_root)
    }

    /// Runs [`preview_branch_blocks`] on a branch of the held block `(number, hash, root)` and
    /// checks the root after every block against the one-shot preview of all the changes so far
    /// applied to that block at once; returns the branch's overlay estimate.
    fn assert_branch_chain_matches_the_one_shot_preview(
        backend: &dyn StorageBackend,
        number: u64,
        hash: ethrex_common::H256,
        root: ethrex_common::H256,
    ) -> usize {
        let blocks = preview_branch_blocks();
        let changing_blocks = blocks.iter().filter(|block| !block.is_empty()).count();
        let mut branch = backend
            .begin_flat_v2_preview_branch(number, hash, root, changing_blocks, 64 * 1024 * 1024)
            .expect("open branch")
            .expect("parent is held");
        assert_eq!(branch.state_root(), root);

        let mut cumulative: Vec<AccountUpdate> = Vec::new();
        let mut previous_root = root;
        for (index, block) in blocks.into_iter().enumerate() {
            let tip = branch.apply_block(&block).expect("apply block");
            cumulative.extend(block.iter().cloned());
            let expected = backend
                .preview_flat_v2_state_root(number, hash, root, &cumulative)
                .expect("one-shot preview")
                .expect("parent is held");
            assert_eq!(tip, expected, "block {index} on {number}");
            assert_eq!(branch.state_root(), tip, "block {index} on {number}");
            if block.is_empty() {
                assert_eq!(
                    tip, previous_root,
                    "block {index} on {number} changes nothing"
                );
            }
            previous_root = tip;
        }
        assert_ne!(previous_root, root, "the chain on {number} changes state");
        branch.estimated_overlay_bytes()
    }

    /// A branch taking one block's changes at a time SHALL give, after every block, the root
    /// the one-shot preview gives for all the changes so far applied to the parent at once;
    /// a block without changes SHALL keep the root without using up depth; and nothing SHALL
    /// reach the canonical head or state.
    #[test]
    fn preview_branch_chained_roots_match_the_one_shot_preview_of_every_prefix() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let overlay_bytes = assert_branch_chain_matches_the_one_shot_preview(
            &backend,
            50,
            parent_hash,
            parent_root,
        );
        assert!(overlay_bytes > 0);

        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((50, parent_hash, parent_root))
        );
        let new_account = hash_address(&[0xC1; 20]);
        assert!(
            backend
                .get_flat_account_typed(&new_account.0.0)
                .expect("typed read supported")
                .expect("read ok")
                .is_none(),
            "an account created on the branch must never reach the canonical state"
        );
    }

    /// A preview branch that keeps the trait's own [`V2PreviewBlockRoots`] read-back.
    struct DefaultRootsBranch(Box<dyn InlineMerkleV2PreviewBranch>);

    impl InlineMerkleV2PreviewBranch for DefaultRootsBranch {
        fn state_root(&self) -> ethrex_common::H256 {
            self.0.state_root()
        }

        fn apply_block(
            &mut self,
            updates: &[AccountUpdate],
        ) -> Result<ethrex_common::H256, StoreError> {
            self.0.apply_block(updates)
        }

        fn account_storage_root(
            &self,
            address: Address,
        ) -> Result<Option<ethrex_common::H256>, StoreError> {
            self.0.account_storage_root(address)
        }

        fn estimated_overlay_bytes(&self) -> usize {
            self.0.estimated_overlay_bytes()
        }

        fn ensure_rows_fit(&self, accounts: usize, slots: usize) -> Result<(), StoreError> {
            self.0.ensure_rows_fit(accounts, slots)
        }
    }

    /// Applying a block and asking for its storage roots at once SHALL give what applying it
    /// and then reading each updated account's root gives, in the updates' order, with the
    /// empty root for an account destroyed, absent or left without slots; a refused block
    /// SHALL leave the tip where it was.
    #[test]
    fn preview_branch_block_storage_roots_match_the_ones_read_back() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let a = Address::from_slice(&[0x01; 20]);
        let absent = Address::from_slice(&[0xD1; 20]);
        let mut blocks = preview_branch_blocks();
        blocks.extend([
            // Every slot replaced by one set to zero, and a reset of an account not there.
            vec![
                make_update(absent, None, &[], true),
                make_update(
                    a,
                    preview_info(12, 2),
                    &[(preview_slot(0xA1), CommonU256::from(0u64))],
                    true,
                ),
            ],
            vec![AccountUpdate::removed(absent), AccountUpdate::removed(a)],
        ]);
        let depth = blocks.iter().filter(|block| !block.is_empty()).count();
        let open = || {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, depth, 64 << 20)
                .expect("open branch")
                .expect("parent is held")
        };
        let (mut read_back, mut returned) = (open(), open());
        let mut default_roots = DefaultRootsBranch(open());
        let empty = *ethrex_common::constants::EMPTY_TRIE_HASH;
        let (mut empties, mut non_empties) = (0, 0);
        let mut one_by_one = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            let state_root = read_back.apply_block(block).expect("apply block");
            let expected: Vec<_> = block
                .iter()
                .map(|update| {
                    let storage_root = read_back
                        .account_storage_root(update.address)
                        .expect("read storage root")
                        .unwrap_or(empty);
                    (update.address, storage_root)
                })
                .collect();
            for (_, storage_root) in &expected {
                *(if *storage_root == empty {
                    &mut empties
                } else {
                    &mut non_empties
                }) += 1;
            }
            let expected = (state_root, expected);
            for branch in [&mut *returned, &mut default_roots] {
                assert_eq!(
                    branch
                        .apply_block_with_storage_roots(block)
                        .expect("apply block"),
                    expected,
                    "block {index}"
                );
            }
            assert_eq!(returned.state_root(), state_root, "block {index}");
            one_by_one.push(expected);
        }
        let last = &blocks[blocks.len() - 2];
        assert_eq!(
            (
                last[0].address,
                last[1].address,
                empties >= 5,
                non_empties >= 5
            ),
            (absent, a, true, true)
        );

        // The same blocks handed over as one chain, with no parent hash to store.
        let mut chained = open();
        let chain = blocks.iter().map(|block| PreviewChainBlock {
            updates: block.clone(),
            parent_hash_slot: None,
        });
        let mut roots = Vec::new();
        let applied = chained
            .apply_block_chain(parent_hash, chain.collect(), &mut |index, root| {
                assert_eq!(index, roots.len());
                roots.push(root);
                Ok(ethrex_common::H256::zero())
            })
            .expect("apply chain");
        assert_eq!(applied, one_by_one);
        assert!(applied.iter().map(|(root, _)| root).eq(&roots));
        assert_eq!(chained.state_root(), returned.state_root());

        let tip = returned.state_root();
        let err = returned
            .apply_block_with_storage_roots(&blocks[0])
            .expect_err("the block is past the depth");
        assert!(err.to_string().contains("depth"), "{err}");
        assert_eq!(returned.state_root(), tip);
    }

    /// A chain of blocks that store their parents' hashes SHALL give what applying them one by
    /// one with those hashes written gives, each hash being the one the caller makes of the
    /// state root before; and SHALL stop at the block whose hash the caller refuses.
    #[test]
    fn preview_branch_chain_stores_the_hashes_made_of_its_own_roots() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let history = Address::from_slice(&[0x29; 20]);
        let blocks = preview_branch_blocks();
        let hash_of = |index: usize, root: ethrex_common::H256| {
            ethrex_common::utils::keccak([&[index as u8], root.as_bytes()].concat())
        };
        let open = || {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, 32, 64 << 20)
                .expect("open branch")
                .expect("parent is held")
        };
        let chain = || {
            let blocks = blocks.iter().enumerate();
            let blocks = blocks.map(|(index, updates)| PreviewChainBlock {
                updates: updates.clone(),
                parent_hash_slot: Some((history, preview_slot(index as u8))),
            });
            blocks.collect::<Vec<_>>()
        };

        let mut one_by_one = open();
        let mut expected = Vec::new();
        let mut hash = parent_hash;
        for (index, block) in blocks.iter().enumerate() {
            let mut updates = block.clone();
            let value = CommonU256::from_big_endian(hash.as_bytes());
            updates.push(make_update(
                history,
                None,
                &[(preview_slot(index as u8), value)],
                false,
            ));
            let applied = one_by_one
                .apply_block_with_storage_roots(&updates)
                .expect("apply block");
            hash = hash_of(index, applied.0);
            expected.push(applied);
        }
        let mut chained = open();
        assert_eq!(
            chained
                .apply_block_chain(parent_hash, chain(), &mut |index, root| {
                    Ok(hash_of(index, root))
                })
                .expect("apply chain"),
            expected
        );
        assert_eq!(chained.state_root(), one_by_one.state_root());

        let mut stopped = open();
        let err = stopped
            .apply_block_chain(parent_hash, chain(), &mut |index, root| match index {
                2 => Err(StoreError::Custom("stop".to_string())),
                _ => Ok(hash_of(index, root)),
            })
            .expect_err("the caller refused a hash");
        assert!(err.to_string().contains("stop"), "{err}");
        assert_eq!(stopped.state_root(), expected[2].0);
    }

    /// The updates of a block and the slot it stores its parent's hash in.
    type ChainBlock = (Vec<AccountUpdate>, Option<(Address, ethrex_common::H256)>);

    fn chain_of(blocks: &[ChainBlock]) -> Vec<PreviewChainBlock> {
        let blocks = blocks.iter().cloned();
        let blocks = blocks.map(|(updates, parent_hash_slot)| PreviewChainBlock {
            updates,
            parent_hash_slot,
        });
        blocks.collect()
    }

    /// The hash a test gives block `index` with `state_root`.
    fn chain_hash(index: usize, state_root: ethrex_common::H256) -> ethrex_common::H256 {
        ethrex_common::utils::keccak([&[index as u8], state_root.as_bytes()].concat())
    }

    /// How many of `blocks` change something, which is the depth they need.
    fn chain_depth(blocks: &[ChainBlock]) -> usize {
        let changing = blocks
            .iter()
            .filter(|(updates, slot)| !updates.is_empty() || slot.is_some());
        changing.count()
    }

    /// Applies `blocks` as one chain to a branch with exactly the depth they need, and checks
    /// the state root and every storage root of each block, in order, against applying what
    /// [`PreviewChainBlock::into_updates`] gives one block at a time, with the storage roots
    /// read back, and against committing that to the canonical state.
    fn assert_chain_matches_the_commits(blocks: &[ChainBlock]) -> Vec<V2PreviewBlockRoots> {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let open = |depth| {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, depth, 64 << 20)
                .expect("open branch")
                .expect("parent is held")
        };
        let mut chained = open(chain_depth(blocks));
        let mut hashed = 0;
        let applied = chained
            .apply_block_chain(parent_hash, chain_of(blocks), &mut |index, root| {
                assert_eq!(index, hashed, "one call per block, in order");
                hashed += 1;
                Ok(chain_hash(index, root))
            })
            .expect("apply chain");
        assert_eq!((applied.len(), hashed), (blocks.len(), blocks.len()));

        let mut one_by_one = DefaultRootsBranch(open(blocks.len()));
        let mut head = (50, parent_hash, parent_root);
        for (index, block) in chain_of(blocks).into_iter().enumerate() {
            let updates = block.into_updates(head.1);
            let expected = one_by_one
                .apply_block_with_storage_roots(&updates)
                .expect("apply block");
            assert_eq!(applied[index], expected, "block {index}");

            let hash = chain_hash(index, expected.0);
            let number = head.0 + 1;
            let (root, _, _) = backend
                .commit_flat_v2_block(head.0, head.1, head.2, number, hash, None, &updates)
                .expect("commit block");
            head = (number, hash, root);
            assert_eq!(applied[index].0, root, "block {index}");
            assert!(
                applied[index]
                    .1
                    .iter()
                    .map(|(address, _)| *address)
                    .eq(updates.iter().map(|update| update.address)),
                "block {index}"
            );
            for (address, storage_root) in &applied[index].1 {
                let committed = backend
                    .get_flat_account_typed(&hash_address(&address.0).0.0)
                    .expect("typed read supported")
                    .expect("read ok")
                    .map_or(*ethrex_common::constants::EMPTY_TRIE_HASH, |account| {
                        account.storage_root
                    });
                assert_eq!(*storage_root, committed, "block {index}, {address:?}");
            }
        }
        assert_eq!(chained.state_root(), head.2);
        applied
    }

    /// A chain of blocks that store their parents' hashes SHALL give the state root and the
    /// storage roots that applying and committing its blocks one by one gives, those of the
    /// account holding the hashes included, whether or not the block changes it otherwise.
    #[test]
    fn preview_branch_chain_matches_blocks_applied_and_committed_one_by_one() {
        let history = Address::from_slice(&[0x29; 20]);
        let mut blocks: Vec<ChainBlock> = preview_branch_blocks()
            .into_iter()
            .enumerate()
            .map(|(index, updates)| (updates, Some((history, preview_slot(index as u8)))))
            .collect();
        // The account also changed by the block itself, ahead of its other updates.
        blocks[4].0.insert(
            0,
            make_update(
                history,
                preview_info(3, 1),
                &[(preview_slot(0xE0), CommonU256::from(5u64))],
                false,
            ),
        );
        let applied = assert_chain_matches_the_commits(&blocks);
        let position = |index: usize| {
            let (_, storage_roots) = &applied[index];
            storage_roots.iter().position(|(a, _)| *a == history)
        };
        assert_eq!(position(3), Some(0), "the only account of block 3");
        assert_eq!(position(4), Some(0));
        assert_eq!(position(5), Some(2), "after the block's own updates");
    }

    /// The block's own updates SHALL prevail over the write of its parent's hash exactly when
    /// they remove the account, reset its storage or write the same slot, also to zero, and in
    /// any of several updates of the account: the block then gives the roots it gives without
    /// that write, and other roots in every other case.
    #[test]
    fn preview_branch_chain_lets_the_updates_of_a_block_prevail_over_its_parent_hash() {
        // An account with slots in the parent state, which a reset or removal drops.
        let history = Address::from_slice(&[0x01; 20]);
        let (at, other) = (preview_slot(1), preview_slot(2));
        let seven = CommonU256::from(7u64);
        let change = |slots: &[_], reset| make_update(history, preview_info(1, 1), slots, reset);
        let removed = AccountUpdate::removed(history);
        let mut removed_with_slots = change(&[(at, seven)], false);
        removed_with_slots.removed = true;
        let cases = [
            ("nothing else", vec![], false),
            (
                "an update without changes",
                vec![AccountUpdate::new(history)],
                false,
            ),
            ("a new balance", vec![change(&[], false)], false),
            (
                "another slot",
                vec![change(&[(other, seven)], false)],
                false,
            ),
            ("the same slot", vec![change(&[(at, seven)], false)], true),
            (
                "the same slot zeroed",
                vec![change(&[(at, CommonU256::zero())], false)],
                true,
            ),
            ("a reset", vec![change(&[], true)], true),
            (
                "a reset and another slot",
                vec![change(&[(other, seven)], true)],
                true,
            ),
            ("a removal", vec![removed.clone()], true),
            ("a removal with slots", vec![removed_with_slots], true),
            (
                "a later reset",
                vec![change(&[], false), change(&[(other, seven)], true)],
                true,
            ),
            (
                "a later removal",
                vec![change(&[], false), removed.clone()],
                true,
            ),
            (
                "a removal undone",
                vec![removed, change(&[(other, seven)], false)],
                true,
            ),
            (
                "a later write to the slot",
                vec![
                    change(&[(other, seven)], false),
                    change(&[(at, seven)], false),
                ],
                true,
            ),
        ];
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        for (case, updates, prevails) in cases {
            // The blocks around it store their parents' hashes too, so the block starts from a
            // slot already written, and the next one from whatever it left.
            let chain = |slot: Option<(Address, ethrex_common::H256)>| {
                let around = (vec![], Some((history, at)));
                [around.clone(), (updates.clone(), slot), around]
            };
            let applied = assert_chain_matches_the_commits(&chain(Some((history, at))));
            let without = backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, 3, 64 << 20)
                .expect("open branch")
                .expect("parent is held")
                .apply_block_chain(parent_hash, chain_of(&chain(None)), &mut |index, root| {
                    Ok(chain_hash(index, root))
                })
                .expect("apply chain");
            assert_eq!(applied[0], without[0], "{case}");
            assert_eq!(applied[1] == without[1], prevails, "{case}");
        }
    }

    /// Blocks that change nothing SHALL not use up depth, SHALL give the root before them and no
    /// storage roots, and SHALL still have a hash, the one the next block stores; a chain past
    /// the depth SHALL be refused without ending the branch.
    #[test]
    fn preview_branch_chain_takes_blocks_without_changes_for_free() {
        let history = Address::from_slice(&[0x29; 20]);
        let stores = |byte: u8| Some((history, preview_slot(byte)));
        let changes = preview_branch_blocks();
        let empty: ChainBlock = (vec![], None);
        let blocks = [
            empty.clone(),
            (vec![], stores(1)),
            empty.clone(),
            empty.clone(),
            (changes[0].clone(), stores(2)),
            (changes[1].clone(), None),
            empty.clone(),
            (vec![], stores(3)),
            empty,
        ];
        assert_eq!(chain_depth(&blocks), 4);
        let applied = assert_chain_matches_the_commits(&blocks);
        for index in [2, 3, 6, 8] {
            assert_eq!(applied[index], (applied[index - 1].0, vec![]));
        }

        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        assert_eq!(applied[0], (parent_root, vec![]));
        let open = |depth| {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, depth, 64 << 20)
                .expect("open branch")
                .expect("parent is held")
        };
        // What the second block stores is the hash given for the first, which changes nothing.
        let first_hash = CommonU256::from_big_endian(chain_hash(0, parent_root).as_bytes());
        let stored = make_update(history, None, &[(preview_slot(1), first_hash)], false);
        assert_eq!(
            open(1).apply_block(&[stored]).expect("apply block"),
            applied[1].0
        );

        let mut shallow = open(3);
        let err = shallow
            .apply_block_chain(parent_hash, chain_of(&blocks), &mut |index, root| {
                Ok(chain_hash(index, root))
            })
            .expect_err("the last change is past the depth");
        assert!(err.to_string().contains("depth"), "{err}");
        assert_eq!(shallow.state_root(), applied[6].0);
        assert_eq!(shallow.apply_block(&[]).expect("no depth"), applied[6].0);
    }

    /// Each block of a chain SHALL give the storage root an account it names without changing
    /// has at that block, not the one it has once the whole chain is applied.
    #[test]
    fn preview_branch_chain_gives_unchanged_accounts_their_roots_at_each_block() {
        let a = Address::from_slice(&[0x01; 20]);
        let absent = Address::from_slice(&[0xD1; 20]);
        let named = || vec![AccountUpdate::new(a), AccountUpdate::new(absent)];
        let writes = |address, value: u64| {
            let slots = [(preview_slot(1), CommonU256::from(value))];
            vec![make_update(address, None, &slots, false)]
        };
        let blocks = [
            named(),
            writes(a, 1),
            named(),
            writes(absent, 1),
            named(),
            vec![AccountUpdate::removed(a)],
            named(),
            writes(a, 2),
        ]
        .map(|updates| (updates, None));
        let applied = assert_chain_matches_the_commits(&blocks);
        let roots_of = |index: usize| {
            let (_, storage_roots): &V2PreviewBlockRoots = &applied[index];
            (storage_roots[0].1, storage_roots[1].1)
        };
        let empty = *ethrex_common::constants::EMPTY_TRIE_HASH;
        let (base, _) = roots_of(0);
        let (written, created) = (applied[1].1[0].1, applied[3].1[0].1);
        assert!(base != written && ![base, written, created].contains(&empty));
        assert_eq!(roots_of(0), (base, empty));
        assert_eq!(roots_of(2), (written, empty));
        assert_eq!(roots_of(4), (written, created));
        assert_eq!(roots_of(6), (empty, created));
    }

    /// A caller that refuses a block's hash SHALL get its own error back, with the branch at that
    /// block and able to go on from there to the roots of the uninterrupted chain.
    #[test]
    fn preview_branch_chain_goes_on_after_the_caller_stopped_it() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let history = Address::from_slice(&[0x29; 20]);
        let blocks: Vec<ChainBlock> = preview_branch_blocks()
            .into_iter()
            .enumerate()
            .map(|(index, updates)| {
                let stores = (!updates.is_empty()).then_some((history, preview_slot(index as u8)));
                (updates, stores)
            })
            .collect();
        let empty = blocks
            .iter()
            .position(|(updates, _)| updates.is_empty())
            .expect("a block without changes");
        let open = || {
            backend
                .begin_flat_v2_preview_branch(
                    50,
                    parent_hash,
                    parent_root,
                    chain_depth(&blocks),
                    64 << 20,
                )
                .expect("open branch")
                .expect("parent is held")
        };
        let expected = open()
            .apply_block_chain(parent_hash, chain_of(&blocks), &mut |index, root| {
                Ok(chain_hash(index, root))
            })
            .expect("apply chain");
        for stop in [0, 2, empty, blocks.len() - 1] {
            let mut branch = open();
            let err = branch
                .apply_block_chain(parent_hash, chain_of(&blocks), &mut |index, root| {
                    if index == stop {
                        return Err(StoreError::Custom("the caller stopped".to_string()));
                    }
                    Ok(chain_hash(index, root))
                })
                .expect_err("the caller refused a hash");
            assert!(
                matches!(&err, StoreError::Custom(message) if message == "the caller stopped"),
                "{err}"
            );
            assert_eq!(branch.state_root(), expected[stop].0, "stopped at {stop}");
            let rest = branch
                .apply_block_chain(
                    chain_hash(stop, expected[stop].0),
                    chain_of(&blocks[stop + 1..]),
                    &mut |index, root| Ok(chain_hash(stop + 1 + index, root)),
                )
                .expect("the rest of the chain");
            assert_eq!(rest, expected[stop + 1..], "stopped at {stop}");
        }
    }

    /// A chain past the budget SHALL be refused with `PreviewOverlayBudgetExceeded`: before any
    /// of it is applied when the rows of one block alone overflow the budget, and otherwise at
    /// the block that does not fit, the tip staying at the one before. The branch SHALL then
    /// refuse everything, blocks without changes and empty chains included.
    #[test]
    fn preview_branch_chain_past_the_budget_is_refused_and_ends_the_branch() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let open = |budget: usize| {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, 8, budget)
                .expect("open branch")
                .expect("parent is held")
        };
        let history = Address::from_slice(&[0x29; 20]);
        let small = preview_branch_blocks().swap_remove(6);
        let wide = wide_block(400, |n| n);
        let blocks = [
            (small.clone(), Some((history, preview_slot(1)))),
            (wide.clone(), Some((history, preview_slot(2)))),
        ];
        let assert_over_budget = |err: StoreError, budget: usize| {
            assert!(
                matches!(err, StoreError::PreviewOverlayBudgetExceeded { limit } if limit == budget),
                "{err}"
            );
        };

        let mut roomy = open(64 << 20);
        let mut charged = Vec::new();
        let mut hash = parent_hash;
        let mut roots = Vec::new();
        for (index, block) in chain_of(&blocks).into_iter().enumerate() {
            let root = roomy.apply_block(&block.into_updates(hash)).expect("fits");
            hash = chain_hash(index, root);
            roots.push(root);
            charged.push(roomy.estimated_overlay_bytes());
        }

        let budget = preview_least_overlay_bytes(&wide) - 1;
        assert!(budget > charged[0], "the first block would fit");
        let mut untouched = open(budget);
        let err = untouched
            .apply_block_chain(parent_hash, chain_of(&blocks), &mut |_, _| {
                panic!("refused before any block is applied")
            })
            .expect_err("the second block cannot fit");
        assert_over_budget(err, budget);
        assert_eq!(untouched.state_root(), parent_root);
        assert_eq!(untouched.estimated_overlay_bytes(), 0);
        untouched.apply_block(&small).expect("still usable");

        // From no room at all for the second block to one byte short of it.
        let mut half_applied = 0;
        for budget in [budget + 1, (budget + charged[1]) / 2, charged[1] - 1] {
            let mut branch = open(budget);
            let mut hashed = Vec::new();
            let err = branch
                .apply_block_chain(parent_hash, chain_of(&blocks), &mut |index, root| {
                    hashed.push(root);
                    Ok(chain_hash(index, root))
                })
                .expect_err("the second block does not fit");
            assert_over_budget(err, budget);
            assert_eq!(hashed, roots[..1]);
            assert_eq!(branch.state_root(), roots[0]);
            assert!(branch.estimated_overlay_bytes() <= budget);
            // Only an arena that applied a block in part refuses this.
            half_applied += usize::from(branch.account_storage_root(history).is_err());

            let refusals = [
                branch.apply_block(&[]).err(),
                branch.apply_block(&small).err(),
                branch.apply_block_with_storage_roots(&[]).err(),
                branch.apply_block_with_storage_roots(&small).err(),
                branch
                    .apply_block_chain(parent_hash, vec![], &mut |_, _| panic!("no blocks"))
                    .err(),
                branch
                    .apply_block_chain(
                        parent_hash,
                        chain_of(&[(vec![], None), blocks[0].clone()]),
                        &mut |_, _| panic!("no block of it is applied"),
                    )
                    .err(),
                branch.ensure_rows_fit(0, 0).err(),
            ];
            for (call, refusal) in refusals.into_iter().enumerate() {
                let refusal = refusal.unwrap_or_else(|| panic!("call {call} went through"));
                assert!(
                    refusal.to_string().contains("part way"),
                    "{call}: {refusal}"
                );
            }
            assert_eq!(branch.state_root(), roots[0]);
        }
        assert!(half_applied > 0);
        assert_eq!(
            open(charged[1])
                .apply_block_chain(parent_hash, chain_of(&blocks), &mut |index, root| {
                    Ok(chain_hash(index, root))
                })
                .expect("fits exactly")
                .last()
                .map(|(root, _)| *root),
            Some(roots[1])
        );
        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((50, parent_hash, parent_root))
        );
    }

    /// The write of a parent's hash SHALL come before the block's own: a later write to the slot
    /// or a storage reset prevails, and other changes of the account stay with it.
    #[test]
    fn preview_chain_block_stores_its_parent_hash_first() {
        let history = Address::from_slice(&[0x29; 20]);
        let hash = ethrex_common::H256::repeat_byte(0x11);
        let value = CommonU256::from_big_endian(hash.as_bytes());
        let seven = CommonU256::from(7u64);
        let (at, other) = (preview_slot(1), preview_slot(2));
        let change = |slots: &[_], reset| make_update(history, preview_info(1, 1), slots, reset);
        for (update, expected) in [
            (None, make_update(history, None, &[(at, value)], false)),
            (Some(change(&[], false)), change(&[(at, value)], false)),
            (
                Some(change(&[(other, seven)], false)),
                change(&[(other, seven), (at, value)], false),
            ),
            (
                Some(change(&[(at, seven)], false)),
                change(&[(at, seven)], false),
            ),
            (Some(change(&[], true)), change(&[], true)),
            (
                Some(AccountUpdate::removed(history)),
                AccountUpdate::removed(history),
            ),
        ] {
            let block = PreviewChainBlock {
                updates: update.into_iter().collect(),
                parent_hash_slot: Some((history, at)),
            };
            assert_eq!(block.into_updates(hash), [expected]);
        }
        let updates = vec![AccountUpdate::removed(history)];
        let without = PreviewChainBlock {
            updates: updates.clone(),
            parent_hash_slot: None,
        };
        assert_eq!(without.into_updates(hash), updates);
    }

    /// A branch opened on a canonical block that is itself an unsealed overlay, the head or
    /// an ancestor below it, SHALL give the one-shot preview's roots on that block too, and
    /// leave the canonical head where it was.
    #[test]
    fn preview_branch_on_unsealed_canonical_blocks_matches_the_one_shot_preview() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let blocks = preview_branch_blocks();
        let hash_51 = ethrex_common::H256::from([0x51; 32]);
        let hash_52 = ethrex_common::H256::from([0x52; 32]);
        let (root_51, _, _) = backend
            .commit_flat_v2_block(50, parent_hash, parent_root, 51, hash_51, None, &blocks[2])
            .expect("commit block 51, resetting storage");
        let (root_52, _, _) = backend
            .commit_flat_v2_block(51, hash_51, root_51, 52, hash_52, None, &blocks[5])
            .expect("commit block 52, destroying an account");
        let head = Some((52, hash_52, root_52));
        assert_eq!(backend.inline_merkle_v2_head_block(), head);

        assert_branch_chain_matches_the_one_shot_preview(&backend, 52, hash_52, root_52);
        assert_branch_chain_matches_the_one_shot_preview(&backend, 51, hash_51, root_51);
        let base_held = backend
            .preview_flat_v2_state_root(50, parent_hash, parent_root, &[])
            .expect("one-shot preview on block 50")
            .is_some();
        if base_held {
            assert_branch_chain_matches_the_one_shot_preview(
                &backend,
                50,
                parent_hash,
                parent_root,
            );
        } else {
            assert!(
                backend
                    .begin_flat_v2_preview_branch(50, parent_hash, parent_root, 1, 1 << 20)
                    .expect("open on block 50")
                    .is_none()
            );
        }
        assert_eq!(backend.inline_merkle_v2_head_block(), head);
    }

    /// A branch SHALL refuse a block past its depth or its overlay budget with an error and
    /// keep its tip, so the caller can report the refusal without a half-applied block.
    #[test]
    fn preview_branch_refuses_past_its_depth_and_budget_and_keeps_its_tip() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let blocks = preview_branch_blocks();

        let mut shallow = backend
            .begin_flat_v2_preview_branch(50, parent_hash, parent_root, 1, 64 * 1024 * 1024)
            .expect("open branch")
            .expect("parent is held");
        let first = shallow.apply_block(&blocks[0]).expect("first block fits");
        let err = shallow
            .apply_block(&blocks[1])
            .expect_err("second block is past the depth");
        assert!(err.to_string().contains("depth"), "{err}");
        assert_eq!(shallow.state_root(), first);

        let mut starved = backend
            .begin_flat_v2_preview_branch(50, parent_hash, parent_root, blocks.len(), 1)
            .expect("open branch")
            .expect("parent is held");
        let err = starved
            .apply_block(&blocks[0])
            .expect_err("no block fits a one-byte budget");
        assert!(
            matches!(err, StoreError::PreviewOverlayBudgetExceeded { limit: 1 }),
            "{err}"
        );
        assert_eq!(starved.state_root(), parent_root);
        assert_eq!(starved.estimated_overlay_bytes(), 0);
        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((50, parent_hash, parent_root))
        );
    }

    /// Writes slots `1..=count` of sample account 1, each set to `value` of its number.
    fn wide_block(count: u64, value: impl Fn(u64) -> u64) -> Vec<AccountUpdate> {
        let slots: Vec<_> = (1..=count)
            .map(|n| {
                (
                    ethrex_common::H256::from_low_u64_be(n),
                    CommonU256::from(value(n)),
                )
            })
            .collect();
        let address = Address::from_slice(&[0x01; 20]);
        vec![make_update(address, preview_info(1, 1), &slots, false)]
    }

    /// A branch SHALL charge a block at least its rows and SHALL refuse one past its budget with
    /// `PreviewOverlayBudgetExceeded`, its tip unchanged: ahead of any work when the rows alone
    /// overflow the budget, holding nothing of the block then. Rows it already holds SHALL cost
    /// nothing more, and slots set to zero SHALL not count as rows, so neither is refused.
    #[test]
    fn preview_branch_charges_the_rows_it_holds_and_refuses_with_a_typed_error() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let blocks = preview_branch_blocks();
        let open_with_depth = |max_depth: usize, budget: usize| {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, max_depth, budget)
                .expect("open branch")
                .expect("parent is held")
        };
        let open = |budget: usize| open_with_depth(4, budget);
        let assert_over_budget = |err: StoreError, budget: usize| {
            assert!(
                matches!(err, StoreError::PreviewOverlayBudgetExceeded { limit } if limit == budget),
                "{err}"
            );
        };
        // Returns what the branch still holds of the block.
        let refused =
            |mut branch: Box<dyn InlineMerkleV2PreviewBranch>, block: &[AccountUpdate], budget| {
                let err = branch.apply_block(block).expect_err("past the budget");
                assert_over_budget(err, budget);
                assert_eq!(branch.state_root(), parent_root);
                assert!(branch.estimated_overlay_bytes() <= budget);
                branch.estimated_overlay_bytes()
            };

        let mut roomy = open(64 * 1024 * 1024);
        let root = roomy.apply_block(&blocks[0]).expect("fits");
        let charged = roomy.estimated_overlay_bytes();
        assert!(
            charged >= preview_least_overlay_bytes(&blocks[0]),
            "{charged}"
        );
        assert_eq!(
            open(charged).apply_block(&blocks[0]).expect("fits exactly"),
            root
        );
        assert!(refused(open(charged - 1), &blocks[0], charged - 1) > 0);

        let wide = wide_block(4_000, |n| n);
        let least = preview_least_overlay_bytes(&wide);
        assert_eq!(least, preview_least_rows_bytes(1, 4_000));
        // A branch without depth left would refuse any block it applies, so only a refusal
        // ahead of applying it reports the budget.
        assert_eq!(refused(open_with_depth(0, least - 1), &wide, least - 1), 0);
        assert!(refused(open(least), &wide, least) > 0);

        // Other values for the slots the branch holds: it has no room left for any new row, and
        // needs none.
        let mut full = open(64 * 1024 * 1024);
        full.apply_block(&wide).expect("fits");
        let wide_charge = full.estimated_overlay_bytes();
        assert!(wide_charge > least);
        let mut full = open(wide_charge);
        full.apply_block(&wide).expect("fits exactly");
        let rewrite = wide_block(4_000, |n| n + 1);
        assert_eq!(preview_least_overlay_bytes(&rewrite), least);
        let rewritten = full.apply_block(&rewrite).expect("no new rows");
        assert_eq!(
            open(64 * 1024 * 1024).apply_block(&rewrite).expect("fits"),
            rewritten
        );
        assert_eq!(full.estimated_overlay_bytes(), wide_charge);
        // Zeros for slots that were never set, which leave no rows.
        let zeros = wide_block(4_000, |_| 0);
        let mut small = open(least / 2);
        assert_eq!(
            small.apply_block(&zeros).expect("no rows"),
            open(64 * 1024 * 1024)
                .apply_block(&wide_block(0, |_| 0))
                .expect("the account alone")
        );

        // The bound for a caller that only has the row counts takes them all as new, on top of
        // what the branch already holds.
        let (accounts, slots) = (1, 4_000);
        let rows_refused = |branch: &dyn InlineMerkleV2PreviewBranch, budget| {
            let err = branch
                .ensure_rows_fit(accounts, slots)
                .expect_err("rows past the budget");
            assert_over_budget(err, budget);
        };
        rows_refused(&*open(least - 1), least - 1);
        open(least)
            .ensure_rows_fit(accounts, slots)
            .expect("rows that fit an empty branch");
        let mut layered = open(charged + least);
        layered.apply_block(&blocks[0]).expect("fits");
        assert_eq!(layered.estimated_overlay_bytes(), charged);
        layered
            .ensure_rows_fit(accounts, slots)
            .expect("rows that fit after the first block");
        let mut layered = open(charged + least - 1);
        layered.apply_block(&blocks[0]).expect("fits");
        rows_refused(&*layered, charged + least - 1);
    }

    /// A removed account's update SHALL be charged its tombstone alone, the slots it carries
    /// being dropped with it: the least budget that fits the bare removal SHALL also be the
    /// least that fits the removal carrying slots, at the same root.
    #[test]
    fn preview_branch_charges_a_removal_only_its_tombstone() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let open = |budget: usize| {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, 1, budget)
                .expect("open branch")
                .expect("parent is held")
        };
        let address = Address::from_slice(&[0x01; 20]);
        let bare = vec![AccountUpdate::removed(address)];
        let carried_slots: Vec<(ethrex_common::H256, CommonU256)> = (1..=4_000u64)
            .map(|n| (ethrex_common::H256::from_low_u64_be(n), CommonU256::from(n)))
            .collect();
        let mut carrying = make_update(address, preview_info(1, 1), &carried_slots, false);
        carrying.removed = true;
        let carrying = vec![carrying];
        assert_eq!(
            preview_least_overlay_bytes(&carrying),
            preview_least_overlay_bytes(&bare)
        );

        let mut reference = open(64 * 1024 * 1024);
        let root = reference.apply_block(&bare).expect("bare removal");
        assert_ne!(root, parent_root);
        // More than the branch holds in the end: the row of the account is loaded to be removed.
        let (mut refused, mut needed) = (0usize, 64 * 1024 * 1024);
        while refused + 1 < needed {
            let budget = refused.midpoint(needed);
            match open(budget).apply_block(&bare) {
                Ok(_) => needed = budget,
                Err(_) => refused = budget,
            }
        }
        assert!(needed >= reference.estimated_overlay_bytes());
        assert!(needed < preview_least_rows_bytes(1, carried_slots.len()));
        assert_eq!(
            open(needed)
                .apply_block(&carrying)
                .expect("the carried slots are dropped"),
            root
        );
        let err = open(needed - 1)
            .apply_block(&carrying)
            .expect_err("no room for the removal itself");
        assert!(
            matches!(err, StoreError::PreviewOverlayBudgetExceeded { limit } if limit == needed - 1),
            "{err}"
        );
    }

    /// A branch SHALL keep giving the roots of the parent it pinned while canonical blocks land
    /// past that parent and a checkpoint writes them out, moving the durable base beyond it:
    /// the roots it computes before and after equal those of a branch that ran with the
    /// canonical state left alone.
    #[test]
    fn preview_branch_keeps_its_roots_after_checkpoints_beyond_its_parent() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let blocks = preview_branch_blocks();
        let open = || {
            backend
                .begin_flat_v2_preview_branch(50, parent_hash, parent_root, blocks.len(), 1 << 26)
                .expect("open branch")
                .expect("parent is held")
        };
        let mut reference = open();
        let expected: Vec<ethrex_common::H256> = blocks
            .iter()
            .map(|block| reference.apply_block(block).expect("reference block"))
            .collect();

        let mut branch = open();
        let (before, after) = blocks.split_at(blocks.len() / 2);
        let mut roots: Vec<ethrex_common::H256> = before
            .iter()
            .map(|block| branch.apply_block(block).expect("block before the advance"))
            .collect();
        let mut head = (50, parent_hash, parent_root);
        for (number, block) in [(51u64, &blocks[2]), (52, &blocks[5]), (53, &blocks[0])] {
            let hash = ethrex_common::H256::from([number as u8; 32]);
            let (root, _, _) = backend
                .commit_flat_v2_block(head.0, head.1, head.2, number, hash, None, block)
                .expect("canonical block");
            head = (number, hash, root);
        }
        // Straight to the database: the backend's own checkpoint also wants the blocks in
        // the chain history, which this backend-only test does not write.
        let store = backend.state_store();
        store
            .database()
            .checkpoint_through(H256(head.1.0))
            .expect("checkpoint past the parent");
        assert!(
            backend
                .inline_merkle_v2_durable_head_block()
                .is_some_and(|(number, _, _)| number > 50),
            "the durable base must move past the parent"
        );
        roots.extend(
            after
                .iter()
                .map(|block| branch.apply_block(block).expect("block after the advance")),
        );
        assert_eq!(roots, expected);
        assert_eq!(backend.inline_merkle_v2_head_block(), Some(head));
    }

    /// A parent the backend does not hold SHALL open no branch, while a fresh database's
    /// empty block 0, still under the zero hash, SHALL open one under any hash the caller
    /// gives it.
    #[test]
    fn preview_branch_opens_only_on_a_held_parent() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        assert!(
            backend
                .begin_flat_v2_preview_branch(
                    50,
                    ethrex_common::H256::from([0xFE; 32]),
                    parent_root,
                    1,
                    1 << 20
                )
                .expect("unknown hash")
                .is_none()
        );
        assert!(
            backend
                .begin_flat_v2_preview_branch(
                    50,
                    parent_hash,
                    ethrex_common::H256::from([0xFE; 32]),
                    1,
                    1 << 20
                )
                .expect("unknown root")
                .is_none()
        );

        let fresh_dir = tempfile::tempdir().expect("tempdir");
        let fresh =
            EthrexDbHybridBackend::open(fresh_dir.path(), 32 * 1024 * 1024).expect("open fresh");
        let (number, hash, empty_root) = fresh.inline_merkle_v2_head_block().expect("format v2");
        assert_eq!((number, hash), (0, ethrex_common::H256::zero()));
        let genesis_hash = ethrex_common::H256::from([0x42; 32]);
        let mut branch = fresh
            .begin_flat_v2_preview_branch(0, genesis_hash, empty_root, 1, 1 << 20)
            .expect("open on the fresh block 0")
            .expect("block 0 is held under the zero hash");
        let block = preview_branch_blocks().swap_remove(6);
        let expected = fresh
            .preview_flat_v2_state_root(0, genesis_hash, empty_root, &block)
            .expect("one-shot preview")
            .expect("block 0 is held");
        assert_eq!(branch.apply_block(&block).expect("apply"), expected);
    }

    /// An open branch SHALL hold no share of the publication fence, and SHALL keep computing
    /// from the state it pinned after a canonical block lands on its parent.
    #[test]
    fn preview_branch_holds_no_fence_and_keeps_its_pinned_parent() {
        let (_dir, backend, parent_hash, parent_root) = bulk_loaded_preview_parent();
        let blocks = preview_branch_blocks();
        let mut branch = backend
            .begin_flat_v2_preview_branch(50, parent_hash, parent_root, blocks.len(), 1 << 26)
            .expect("open branch")
            .expect("parent is held");
        assert_eq!(
            backend
                .pub_fence
                .state
                .lock()
                .expect("fence state")
                .active_shared,
            0,
            "the branch must not keep the publication fence shared"
        );

        let canonical_hash = ethrex_common::H256::from([0x51; 32]);
        let (canonical_root, _, _) = backend
            .commit_flat_v2_block(
                50,
                parent_hash,
                parent_root,
                51,
                canonical_hash,
                None,
                &blocks[2],
            )
            .expect("commit a canonical block on the parent");
        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((51, canonical_hash, canonical_root))
        );

        let root = branch
            .apply_block(&blocks[0])
            .expect("apply on the pinned parent");
        let expected = backend
            .preview_flat_v2_state_root(50, parent_hash, parent_root, &blocks[0])
            .expect("one-shot preview on the parent")
            .expect("parent is still held");
        assert_eq!(root, expected);
        assert_eq!(
            backend.inline_merkle_v2_head_block(),
            Some((51, canonical_hash, canonical_root))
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

    /// The page cache of an archive node SHALL be the smaller default, unless it is configured.
    #[test]
    fn an_archive_node_takes_the_page_cache_of_its_tier_or_the_configured_one() {
        let frames = |archive_attached: bool, cache_bytes: Option<usize>| {
            let dir = tempfile::tempdir().expect("tempdir");
            let config = crate::store::EthrexDbConfig {
                cache_bytes,
                ..Default::default()
            };
            EthrexDbHybridBackend::<RocksDbChainHistory>::open_with_options_and_config(
                dir.path(),
                8 * 1024 * 1024,
                archive_attached,
                crate::MissingArchive::Refuse,
                false,
                &config,
            )
            .expect("open")
            .page_cache_capacity_frames
            .load(Ordering::Relaxed)
        };
        let configured = Some(64 * 1024 * 1024);
        assert_eq!(frames(true, configured), frames(false, configured));
        let default = EthrexDbMemoryBudget::for_host(
            crate::store::detected_memory_limit_bytes(),
            true,
            false,
        );
        let default = Some(default.page_cache_bytes);
        assert_eq!(frames(true, None), frames(false, default));
        assert_ne!(frames(true, None), frames(true, configured));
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
        assert!(matches!(
            crate::Store::new(dir.path(), crate::EngineType::RocksDB),
            Err(StoreError::IncompatibleDBVersion {
                found: crate::ETHREXDB_STORE_SCHEMA_VERSION,
                expected: crate::STORE_SCHEMA_VERSION,
            })
        ));

        // RocksDB migrates the versions of earlier EthrexDB datadirs, 4 of the v35.0.0 release
        // candidates and 5 of v35: their files give them away.
        for earlier in crate::ETHREXDB_UPGRADABLE_SCHEMA_VERSIONS {
            std::fs::write(
                dir.path().join(crate::STORE_METADATA_FILENAME),
                format!("{{\"schema_version\":{earlier}}}"),
            )
            .expect("write schema version");
            let err = crate::Store::new(dir.path(), crate::EngineType::RocksDB)
                .expect_err("RocksDB must refuse opening an existing ethrexdb.dat datadir");
            assert!(
                err.to_string().contains("ethrexdb.dat"),
                "unexpected error: {err}"
            );
        }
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

    fn put_code(backend: &EthrexDbHybridBackend, code: &'static [u8]) -> ethrex_common::H256 {
        let code = ethrex_common::Bytes::from_static(code);
        let hash = ethrex_common::utils::keccak(&code);
        let mut tx = backend.begin_write().expect("begin_write");
        tx.put(ACCOUNT_CODES, hash.as_bytes(), &code.encode_to_vec())
            .expect("put code");
        tx.commit().expect("commit code");
        hash
    }

    fn has_code(backend: &EthrexDbHybridBackend, hash: ethrex_common::H256) -> bool {
        let code = backend.get_raw_code_typed(hash.as_fixed_bytes());
        code.expect("typed read supported").expect("read").is_some()
    }

    fn open_with(
        dir: &Path,
        cfg: &crate::store::EthrexDbConfig,
    ) -> Result<EthrexDbHybridBackend, String> {
        EthrexDbHybridBackend::open_with_config(dir, 16 * 1024 * 1024, cfg)
            .map_err(|err| err.to_string())
    }

    /// A setting that cannot be read as it was given SHALL be an error, never a default.
    #[test]
    fn malformed_settings_in_the_environment_are_refused() {
        const VAR: &str = "ETHREXDB_MAX_DELTA_RUNS";
        let parse = |raw: Option<&str>| {
            parse_usize_setting(VAR, raw.map(str::to_string)).map_err(|err| err.to_string())
        };
        assert_eq!(parse(None), Ok(None));
        assert_eq!(parse(Some("  ")), Ok(None));
        assert_eq!(parse(Some("0")), Ok(Some(0)));
        assert_eq!(parse(Some(" 8 ")), Ok(Some(8)));
        for malformed in ["8k", "-1", "1.5", "0x10", "99999999999999999999999"] {
            let error = parse(Some(malformed)).expect_err(malformed);
            assert!(
                error.contains(&format!("invalid {VAR} value '{malformed}'")),
                "{error}"
            );
        }
        let flag = |raw: Option<&str>| {
            parse_bool_setting(VAR, raw.map(str::to_string)).map_err(|err| err.to_string())
        };
        for unset in [None, Some("  ")] {
            assert_eq!(flag(unset), Ok(None));
        }
        for (raw, on) in [
            ("1", true),
            ("TRUE", true),
            (" yes ", true),
            ("on", true),
            ("0", false),
            ("false", false),
            ("NO", false),
            ("off", false),
        ] {
            assert_eq!(flag(Some(raw)), Ok(Some(on)), "{raw}");
        }
        for malformed in ["maybe", "True", "2", "-1", "yes please"] {
            let error = flag(Some(malformed)).expect_err(malformed);
            assert!(
                error.contains(&format!("invalid {VAR} value '{malformed}'")),
                "{error}"
            );
        }
        let bad_path = Path::new(std::ffi::OsStr::new("  "));
        assert_eq!(requested_code_slab_path(Some(bad_path)).unwrap(), None);
    }

    /// A database not bound to a CodeSlab yet whose managed one holds bytecode, as a restored
    /// snapshot is, SHALL not be opened with another one, for writing, reading or checking, nor
    /// bound to it.
    #[test]
    fn an_external_code_slab_does_not_hide_the_managed_one() {
        let parent = tempfile::tempdir().expect("tempdir");
        let dir = parent.path().join("db");
        let external = parent.path().join("external.code");
        let managed_cfg = crate::store::EthrexDbConfig {
            code_slab: Some(true),
            ..Default::default()
        };
        let external_cfg = crate::store::EthrexDbConfig {
            code_slab_path: Some(external.clone()),
            ..managed_cfg.clone()
        };
        let disabled_cfg = crate::store::EthrexDbConfig {
            code_slab: Some(false),
            ..external_cfg.clone()
        };
        let backend = open_with(&dir, &managed_cfg).expect("create");
        let hash = put_code(&backend, b"\x60\x00\x60\x00\xf3");
        // As the bootstrap of a snapshot, which says nothing of a CodeSlab.
        let mut tx = backend.begin_write().expect("begin_write");
        tx.delete(MISC_VALUES, CODE_SLAB_PATH_META_KEY)
            .expect("delete");
        tx.commit().expect("commit");
        drop(tx);
        backend.flush_for_shutdown().expect("shutdown");
        drop(backend);

        for cfg in [&external_cfg, &disabled_cfg] {
            let read_only = EthrexDbHybridBackend::open_read_only(&dir, cfg);
            let checked = validate_ethrexdb_code_slab_config_readonly(&dir, cfg, false);
            for error in [
                open_with(&dir, cfg).map(|_| ()).expect_err("open"),
                read_only.map(|_| ()).expect_err("open").to_string(),
                checked.expect_err("check").to_string(),
            ] {
                assert!(error.contains("would hide persisted bytecodes"), "{error}");
            }
            assert!(!external.exists());
        }
        // It is about to be wiped, and its bytecode with it.
        validate_ethrexdb_code_slab_config_readonly(&dir, &external_cfg, true).expect("a reset");

        let backend = open_with(&dir, &managed_cfg).expect("its own");
        assert!(has_code(&backend, hash));
        drop(backend);
        let error = open_with(&dir, &external_cfg).map(|_| ());
        assert!(error.expect_err("bound").contains("refusing to switch"));
    }

    /// A CodeSlab that may be missing writes SHALL not be opened until the operator says that the
    /// disk can be trusted, and the error SHALL say how. Neither it nor its marker is anything
    /// that a reset could take for damage, or leave behind.
    #[test]
    fn a_tainted_code_slab_stays_closed_until_acknowledged() {
        let parent = tempfile::tempdir().expect("tempdir");
        let external = parent.path().join("its.code");
        for slab in [None, Some(external)] {
            let dir = parent.path().join(format!("external-{}", slab.is_some()));
            let cfg = crate::store::EthrexDbConfig {
                code_slab: Some(true),
                code_slab_path: slab.clone(),
                ..Default::default()
            };
            let file = slab.unwrap_or_else(|| dir.join(ETHREXDB_CODE_FILENAME));
            let marker = ethrexdb::CodeSlab::taint_path_for(&file);
            let backend = open_with(&dir, &cfg).expect("create");
            let hash = put_code(&backend, b"\x60\x01");
            drop(backend);
            assert_eq!(
                crate::acknowledge_code_slab_writeback(&dir, &cfg).expect("nothing to do"),
                Vec::<PathBuf>::new()
            );

            std::fs::write(&marker, b"").expect("mark");
            let read_only = EthrexDbHybridBackend::open_read_only(&dir, &cfg);
            for error in [
                open_with(&dir, &cfg).map(|_| ()).expect_err("tainted"),
                read_only.map(|_| ()).expect_err("tainted").to_string(),
                validate_ethrexdb_code_slab_config_readonly(&dir, &cfg, false)
                    .expect_err("tainted")
                    .to_string(),
            ] {
                assert!(
                    error.contains("ethrex doctor --ack-code-slab-writeback"),
                    "{error}"
                );
                assert!(error.contains(&*marker.to_string_lossy()), "{error}");
            }

            let acknowledged = crate::acknowledge_code_slab_writeback(&dir, &cfg).expect("ack");
            assert_eq!(acknowledged, [file]);
            assert!(!marker.exists());
            let backend = open_with(&dir, &cfg).expect("acknowledged");
            assert!(has_code(&backend, hash));
        }
        for name in ["ethrexdb.code.taint", "code.slab.taint"] {
            assert!(crate::is_ethrexdb_artifact_filename(name), "{name}");
        }
        assert!(!crate::is_ethrexdb_artifact_filename(
            "ethrexdb.code.taint.backup"
        ));
        let paths = configured_external_code_slab_paths_for::<RocksDbChainHistory>(
            &parent.path().join("external-true"),
            None,
        )
        .expect("bound to it");
        assert!(
            paths.contains(&parent.path().join("its.code.taint")),
            "{paths:?}"
        );
    }

    /// A database opened with the settings of another one SHALL keep its bytecode where it has it,
    /// whatever they say of a CodeSlab, and a new one SHALL get a CodeSlab of its own, if any.
    #[test]
    fn a_database_opened_with_the_settings_of_another_keeps_its_own_code_slab() {
        let parent = tempfile::tempdir().expect("tempdir");
        let file = |name: &str| parent.path().join(name);
        let with = |code_slab: bool, path: &str| crate::store::EthrexDbConfig {
            code_slab: Some(code_slab),
            code_slab_path: Some(file(path)),
            ..Default::default()
        };
        let as_another = |cfg: crate::store::EthrexDbConfig| crate::store::EthrexDbConfig {
            own_code_slab: true,
            ..cfg
        };

        // One bound to a file of its own elsewhere, one to its managed file, and one to none.
        let backend = open_with(&file("external"), &with(true, "its.code")).expect("create");
        let in_external = put_code(&backend, b"\x60\x01");
        drop(backend);
        let managed = crate::store::EthrexDbConfig {
            code_slab: Some(true),
            ..Default::default()
        };
        let backend = open_with(&file("managed"), &managed).expect("create");
        let in_managed = put_code(&backend, b"\x60\x02");
        drop(backend);
        let backend = open_with(&file("none"), &Default::default()).expect("create");
        assert!(!backend.code_slab_enabled);
        backend.flush_for_shutdown().expect("shutdown");
        drop(backend);

        for code_slab in [true, false] {
            let cfg = as_another(with(code_slab, "the_node.code"));
            let backend = open_with(&file("external"), &cfg).expect("open");
            assert!(has_code(&backend, in_external));
            assert_eq!(backend.code_slab_path, Some(file("its.code")));
            drop(backend);
            let backend = open_with(&file("managed"), &cfg).expect("open");
            assert!(has_code(&backend, in_managed));
            drop(backend);
            EthrexDbHybridBackend::open_read_only(file("managed"), &cfg).expect("open");
            let backend = open_with(&file("none"), &cfg).expect("open");
            assert!(!backend.code_slab_enabled, "nothing asked it to have one");
            drop(backend);

            let new = file(&format!("new-{code_slab}"));
            let backend = open_with(&new, &cfg).expect("create");
            assert_eq!(backend.code_slab_enabled, code_slab);
            assert_eq!(new.join(ETHREXDB_CODE_FILENAME).exists(), code_slab);
        }
        assert!(!file("the_node.code").exists());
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
            requires_archive: false,
        };
        std::fs::write(
            pivot_manifest_path(dir.path()),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(prev_state_path(dir.path()), b"old-prev").unwrap();

        assert!(is_pivot_manifest_committed(&rocks, &manifest).unwrap());
        assert!(try_reconcile_committed_pivot_manifest(dir.path(), &rocks, None).unwrap());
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

        // 1b) Production ordering on abort: flush the final non-empty wave on disconnect before
        // prepare_finish(), then drop without finish() — canonical head must remain untouched.
        {
            let mut sess_abort_flushed = backend_c
                .begin_inline_merkle_v2_session(1, b1_hash, r1_c, 2, b2_hash, None)
                .unwrap();
            sess_abort_flushed.push_compact_batch_buffered(&batch0);
            sess_abort_flushed.push_compact_batch_buffered(&batch1);
            sess_abort_flushed.flush_buffered_wave();
            sess_abort_flushed.push_compact_batch_buffered(&batch2);
            sess_abort_flushed.flush_buffered_wave();
            sess_abort_flushed.prepare_finish();
            drop(sess_abort_flushed);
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
        sess_c.prepare_finish();
        let (root_c, mut sroots_c, _) = sess_c.finish().unwrap();
        sroots_c.sort_by_key(|(h, _)| *h);
        assert_eq!(root_c, root_a);
        assert_eq!(sroots_c, sroots_a);

        // 3) Production ordering on commit: flush the trailing non-empty wave before
        // prepare_finish() and commit — must match push_updates / push_compact_batch bit-for-bit.
        let dir_d = tempfile::TempDir::new().unwrap();
        let backend_d = EthrexDbHybridBackend::open(dir_d.path(), 16 * 1024 * 1024).unwrap();
        let p_root_d = backend_d.inline_merkle_v2_head_root().unwrap();
        let (r1_d, _, _) = backend_d
            .commit_flat_v2_block(0, H256::zero(), p_root_d, 1, b1_hash, None, &seed_updates)
            .unwrap();
        assert_eq!(r1_d, r1_a);
        let mut sess_d = backend_d
            .begin_inline_merkle_v2_session(1, b1_hash, r1_d, 2, b2_hash, None)
            .unwrap();
        sess_d.push_compact_batch_buffered(&batch0);
        sess_d.push_compact_batch_buffered(&batch1);
        sess_d.flush_buffered_wave();
        sess_d.push_compact_batch_buffered(&batch2);
        sess_d.flush_buffered_wave();
        sess_d.prepare_finish();
        let (root_d, mut sroots_d, _) = sess_d.finish().unwrap();
        sroots_d.sort_by_key(|(h, _)| *h);
        assert_eq!(root_d, root_a);
        assert_eq!(sroots_d, sroots_a);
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

        // `cleanup_zero_byte_aborted_create` removes a 0-byte aborted create file so
        // `PosixFileStore::create_new` succeeds, while NEVER deleting a non-empty file.
        let dir = tempfile::tempdir().unwrap();
        let empty_path = dir.path().join("empty.dat");
        std::fs::write(&empty_path, b"").unwrap();
        cleanup_zero_byte_aborted_create(&empty_path).unwrap();
        assert!(!empty_path.exists());
        let _store = PosixFileStore::create_new(&empty_path).unwrap();

        let populated_path = dir.path().join("populated.dat");
        std::fs::write(&populated_path, b"non-empty-db").unwrap();
        cleanup_zero_byte_aborted_create(&populated_path).unwrap();
        assert_eq!(std::fs::read(&populated_path).unwrap(), b"non-empty-db");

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
        let rem = cgroup_v2_headroom_up_to_root(cg_root.path(), "/system.slice/ethrex.service");
        assert_eq!(rem, Some(512 * 1024 * 1024));
        assert!(!memory_headroom_sufficient(
            Some(8 * AUTO_SFLT_MIN_HEADROOM_BYTES),
            rem,
        ));
        // Tighter `memory.high` on the leaf cgroup must win over `memory.max` headroom!
        std::fs::write(
            leaf_service.join("memory.high"),
            format!("{}\n", 257 * 1024 * 1024),
        )
        .expect("write leaf high");
        let rem_high =
            cgroup_v2_headroom_up_to_root(cg_root.path(), "/system.slice/ethrex.service");
        assert_eq!(rem_high, Some(256 * 1024 * 1024));
        assert!(!memory_headroom_sufficient(
            Some(8 * AUTO_SFLT_MIN_HEADROOM_BYTES),
            rem_high,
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
        /// Reads of the chain history tables, such as headers, bodies and receipts.
        chain_history_reads: AtomicU64,
        account_code_metadata_reads: AtomicU64,
        account_code_metadata_writes: AtomicU64,
        state_history_ops: AtomicU64,
        write_batch_commits: AtomicU64,
    }

    impl SidecarTableCounters {
        fn new() -> Self {
            Self {
                chain_history_reads: AtomicU64::new(0),
                account_code_metadata_reads: AtomicU64::new(0),
                account_code_metadata_writes: AtomicU64::new(0),
                state_history_ops: AtomicU64::new(0),
                write_batch_commits: AtomicU64::new(0),
            }
        }

        fn record_read(&self, table: &'static str) {
            if crate::backend::chain_history::CHAIN_HISTORY_TABLES.contains(&table) {
                self.chain_history_reads.fetch_add(1, Ordering::SeqCst);
            }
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
        fail_next_sync_wal: std::sync::atomic::AtomicBool,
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
                fail_next_sync_wal: std::sync::atomic::AtomicBool::new(false),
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
            false,
            false,
            &crate::store::EthrexDbConfig::default(),
        )
        .expect_err("unmigrated legacy state trie must fail closed on open");
        assert!(
            err.to_string()
                .contains("refusing to open existing RocksDB state datadir"),
            "unexpected error: {err}"
        );
        assert_eq!(
            legacy_history
                .drop_obsolete_cfs_calls
                .load(Ordering::SeqCst),
            0,
            "a refused open must not drop tables"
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
            false,
            false,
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
            false,
            false,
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
            false,
            false,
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
                false,
                false,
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

    /// The store's reads of headers, canonical hashes, bodies, receipts, logs, block numbers
    /// and transaction locations SHALL be served by the chain history sidecar without opening
    /// a single EthrexDB state snapshot, and answer what the store holds.
    #[tokio::test]
    async fn history_only_store_reads_open_no_state_snapshot() {
        use crate::Store;
        use ethrex_common::types::{
            Block, BlockBody, BlockHeader, Genesis, LegacyTransaction, Log, Receipt, Transaction,
            TxType,
        };
        use ethrex_common::{Address, H256 as CommonH256};
        use ethrex_crypto::NativeCrypto;

        let dir = tempfile::tempdir().expect("tempdir");
        let history = Arc::new(RecordingInMemoryChainHistory::new());
        let backend = Arc::new(
            EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
                dir.path(),
                Arc::clone(&history),
                0,
                Some("1".to_string()),
                None,
                false,
                false,
                &crate::store::EthrexDbConfig::default(),
            )
            .expect("open v2 hybrid backend"),
        );
        let mut store =
            Store::from_backend_for_test(backend.clone(), dir.path()).expect("Store from backend");
        let genesis = Genesis::default();
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("add_initial_state");

        // Block 1: one transaction whose receipt logs once, its state committed on EthrexDB.
        let genesis_header = genesis.get_block().header;
        let genesis_hash = genesis_header.hash();
        let genesis_root = backend
            .inline_merkle_v2_head_root()
            .expect("genesis v2 head root");
        let transaction = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 7,
            ..Default::default()
        });
        let tx_hash = transaction.hash(&NativeCrypto);
        let log = Log {
            address: Address::from_low_u64_be(0xA1),
            topics: vec![CommonH256::from_low_u64_be(0xB2)],
            data: Default::default(),
        };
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
            .add_block(Block::new(
                b1_header,
                BlockBody {
                    transactions: vec![transaction],
                    ommers: Default::default(),
                    withdrawals: Default::default(),
                },
            ))
            .await
            .expect("add block 1");
        store
            .add_receipts(
                b1_hash,
                vec![Receipt::new(
                    TxType::Legacy,
                    true,
                    21_000,
                    vec![log.clone()],
                )],
            )
            .await
            .expect("add receipts");
        store
            .forkchoice_update(vec![(1, b1_hash)], 1, b1_hash, None, None)
            .await
            .expect("forkchoice_update to block 1");

        let opened_before = backend.state_snapshots_opened();
        let history_reads_before = history
            .table_counters
            .chain_history_reads
            .load(Ordering::SeqCst);

        let (headers, missing) = store
            .get_block_headers_sync(0, 1, |_| true)
            .expect("headers");
        assert_eq!(missing, None);
        assert_eq!(
            headers.iter().map(BlockHeader::hash).collect::<Vec<_>>(),
            vec![genesis_hash, b1_hash]
        );
        let bodies = store.get_block_bodies(0, 1).await.expect("bodies");
        assert_eq!(bodies.len(), 2);
        assert_eq!(
            bodies[1].as_ref().map(|body| body.transactions.len()),
            Some(1)
        );
        let by_hash = store
            .get_block_bodies_by_hash(vec![b1_hash])
            .await
            .expect("bodies by hash");
        assert_eq!(by_hash[0].transactions.len(), 1);
        let body = store
            .get_block_body_by_hash_sync(b1_hash)
            .expect("body sync")
            .expect("body sync present");
        assert_eq!(body.transactions.len(), 1);
        let body = store
            .get_block_body_by_hash(b1_hash)
            .await
            .expect("body async")
            .expect("body async present");
        assert_eq!(body.transactions.len(), 1);
        let (tx_count, at) = store
            .get_block_transactions_at_sync(b1_hash, &[0])
            .expect("transactions at sync")
            .expect("transactions at sync present");
        assert_eq!(
            (tx_count, at[0].as_ref().map(|tx| tx.hash(&NativeCrypto))),
            (1, Some(tx_hash))
        );
        let (tx_count, _) = store
            .get_block_transactions_at(b1_hash, vec![0])
            .await
            .expect("transactions at")
            .expect("transactions at present");
        assert_eq!(tx_count, 1);
        let receipts = store
            .get_receipts_for_block_sync(&b1_hash)
            .expect("receipts sync");
        assert_eq!(receipts.len(), 1);
        let receipts = store
            .get_receipts_for_block_from_index(&b1_hash, 0, Some(1))
            .await
            .expect("receipts async");
        assert_eq!(receipts.len(), 1);
        let receipt = store.get_receipt(1, 0).await.expect("receipt");
        assert_eq!(receipt.map(|receipt| receipt.logs), Some(vec![log.clone()]));
        let (receipt_count, matched) = store
            .scan_block_logs_sync(&b1_hash, |_, _| true)
            .expect("scan logs");
        assert_eq!(receipt_count, 1);
        assert_eq!(matched, vec![(0, 0, log)]);
        assert_eq!(
            store.get_block_number_sync(b1_hash).expect("block number"),
            Some(1)
        );
        assert_eq!(
            store
                .get_block_number(b1_hash)
                .await
                .expect("block number async"),
            Some(1)
        );
        assert_eq!(
            store
                .get_transaction_by_location_sync(b1_hash, 0)
                .expect("transaction sync")
                .map(|tx| tx.hash(&NativeCrypto)),
            Some(tx_hash)
        );
        assert_eq!(
            store
                .get_transaction_by_location(b1_hash, 0)
                .await
                .expect("transaction")
                .map(|tx| tx.hash(&NativeCrypto)),
            Some(tx_hash)
        );
        assert_eq!(
            store.get_block_access_list(b1_hash).expect("access list"),
            None
        );
        assert_eq!(
            store
                .read_persisted_witness_json(1, b1_hash)
                .expect("witness"),
            None
        );
        assert!(
            store
                .is_transaction_indexed_in(tx_hash, b1_hash)
                .await
                .expect("tx indexed")
        );
        assert_eq!(
            store
                .get_transaction_location_sync(tx_hash)
                .expect("tx location sync"),
            Some((1, b1_hash, 0))
        );
        assert_eq!(
            store
                .get_transaction_location(tx_hash)
                .await
                .expect("tx location"),
            Some((1, b1_hash, 0))
        );
        // The chain's metadata, read from the database: the forkchoice update above named
        // no safe or finalized block.
        store.get_earliest_block_number().await.expect("earliest");
        store.get_safe_block_number().await.expect("safe");
        store.get_finalized_block_number().await.expect("finalized");
        store.get_pending_block_number().await.expect("pending");
        store.get_tx_index_floor().await.expect("tx index floor");
        store
            .history_bounds_reconciled()
            .await
            .expect("history bounds");

        assert_eq!(
            backend.state_snapshots_opened(),
            opened_before,
            "history-only reads must not open an EthrexDB state snapshot"
        );
        assert!(
            history
                .table_counters
                .chain_history_reads
                .load(Ordering::SeqCst)
                > history_reads_before + 10,
            "the reads above must have been served by the chain history sidecar"
        );
        // The counter does count the views that pin the state.
        let _view = backend.begin_read().expect("begin_read");
        assert_eq!(backend.state_snapshots_opened(), opened_before + 1);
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

    /// The block a test block builds on.
    #[derive(Clone, Copy)]
    struct ParentId {
        number: u64,
        hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
        timestamp: u64,
    }

    impl ParentId {
        /// The genesis EthrexDB starts from: block 0 with a zero hash and the empty root.
        fn empty_genesis() -> Self {
            Self {
                number: 0,
                hash: ethrex_common::H256::zero(),
                state_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                timestamp: 0,
            }
        }
    }

    impl From<&ethrex_common::types::BlockHeader> for ParentId {
        fn from(header: &ethrex_common::types::BlockHeader) -> Self {
            Self {
                number: header.number,
                hash: header.hash(),
                state_root: header.state_root,
                timestamp: header.timestamp,
            }
        }
    }

    /// Commits a child of `parent` to EthrexDB and records it as the canonical head in the
    /// history store, as block import followed by a forkchoice update does.
    fn commit_canonical_block<H: ChainHistoryStore>(
        backend: &EthrexDbHybridBackend<H>,
        parent: ParentId,
        accounts: u64,
    ) -> Result<ethrex_common::types::BlockHeader, StoreError> {
        let number = parent.number + 1;
        let updates: Vec<AccountUpdate> = (0..accounts.max(1))
            .map(|i| {
                let mut update = AccountUpdate::new(Address::from_low_u64_be(1 + i));
                update.info = Some(AccountInfo {
                    balance: CommonU256::from(number * 1_000 + i),
                    ..Default::default()
                });
                update
            })
            .collect();
        let root = backend
            .preview_flat_v2_state_root(parent.number, parent.hash, parent.state_root, &updates)?
            .expect("parent state is held");
        let header = ethrex_common::types::BlockHeader {
            parent_hash: parent.hash,
            number,
            state_root: root,
            timestamp: parent.timestamp + 12,
            ..Default::default()
        };
        backend.commit_flat_v2_block(
            parent.number,
            parent.hash,
            parent.state_root,
            number,
            header.hash(),
            None,
            &updates,
        )?;
        let mut tx = backend.begin_write()?;
        tx.put(
            HEADERS,
            &header.hash().encode_to_vec(),
            &header.encode_to_vec(),
        )?;
        tx.put(
            CANONICAL_BLOCK_HASHES,
            &number.to_le_bytes(),
            &header.hash().encode_to_vec(),
        )?;
        tx.put(
            CHAIN_DATA,
            &chain_data_key(ChainDataIndex::LatestBlockNumber),
            &number.to_le_bytes(),
        )?;
        tx.commit()?;
        Ok(header)
    }

    fn canonical_chain<H: ChainHistoryStore>(
        backend: &EthrexDbHybridBackend<H>,
        blocks: u64,
    ) -> Vec<ethrex_common::types::BlockHeader> {
        // Index 0 stands for EthrexDB's genesis, whose id has a zero hash.
        let mut headers = vec![ethrex_common::types::BlockHeader::default()];
        let mut parent = ParentId::empty_genesis();
        for _ in 0..blocks {
            let header = commit_canonical_block(backend, parent, 1).expect("commit block");
            parent = ParentId::from(&header);
            headers.push(header);
        }
        headers
    }

    fn below_canonical_tip(retain: u64) -> CanonicalCheckpointRequest<'static> {
        CanonicalCheckpointRequest {
            retain,
            relieve_capacity: false,
            extended_blocks: &|blocks| blocks(&[]),
            caller_block: None,
            admit: &|| Ok(true),
            defer_pivot_recovery: false,
        }
    }

    fn durable_number<H: ChainHistoryStore>(backend: &EthrexDbHybridBackend<H>) -> u64 {
        backend.inline_merkle_v2_durable_head_block().unwrap().0
    }

    /// An archive that fails to settle after every seal, as when its next write does not land.
    #[derive(Debug, Default)]
    struct UnsettledArchive {
        gate: std::sync::Mutex<()>,
        /// Whether each seal that ended had gone through.
        sealed: std::sync::Mutex<Vec<bool>>,
    }

    impl CheckpointArchiveHook for UnsettledArchive {
        fn enter(&self) -> Result<std::sync::MutexGuard<'_, ()>, StoreError> {
            self.gate.lock().map_err(|_| StoreError::LockError)
        }

        fn before_superblock_seal(
            &self,
            _seal: &CheckpointSeal<'_>,
        ) -> Result<crate::api::ArchiveSealToken, StoreError> {
            Ok(crate::api::ArchiveSealToken::default())
        }

        fn after_superblock_seal(
            &self,
            _seal: &CheckpointSeal<'_>,
            _token: crate::api::ArchiveSealToken,
            seal_result: &Result<(), StoreError>,
        ) -> Result<(), StoreError> {
            self.sealed.lock().unwrap().push(seal_result.is_ok());
            Err(StoreError::Custom("the archive did not settle".to_string()))
        }
    }

    /// A checkpoint whose seal went through SHALL count as such, whatever the archive could not
    /// finish after it: the durable head is there, and the room it made is free. One whose seal
    /// failed SHALL fail with the error of the seal.
    #[test]
    fn a_seal_that_went_through_is_not_undone_by_the_archive() {
        let dir = tempfile::TempDir::new().unwrap();
        let backend = EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap();
        let headers = canonical_chain(&backend, 10);
        let archive = Arc::new(UnsettledArchive::default());
        backend.set_checkpoint_archive_hook(archive.clone());
        backend
            .overlay_budget_exhausted
            .store(true, Ordering::Release);

        let outcome = backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(3))
            .expect("the seal went through");
        assert!(
            matches!(outcome, CanonicalCheckpointOutcome::Advanced(advance)
                if (advance.block_number, advance.block_hash) == (7, headers[7].hash())),
            "{outcome:?}"
        );
        assert_eq!(durable_number(&backend), 7);
        assert!(!backend.overlay_budget_exhausted.load(Ordering::Acquire));

        backend.fail_next_checkpoint_for_test(false);
        let error = backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(1))
            .expect_err("the seal failed");
        assert!(!error.to_string().contains("did not settle"), "{error}");
        assert_eq!(*archive.sealed.lock().unwrap(), [true, false]);
        assert_eq!(durable_number(&backend), 7);
    }

    /// The target SHALL be the canonical block `retain` below the canonical head as the history
    /// store has it when the target is reserved, so after the head is lowered no checkpoint
    /// seals past the lowered head's window.
    #[test]
    fn canonical_checkpoint_target_follows_the_canonical_head_when_reserved() {
        let dir = tempfile::TempDir::new().unwrap();
        let backend = EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap();
        let headers = canonical_chain(&backend, 10);

        let outcome = backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(3))
            .unwrap();
        let CanonicalCheckpointOutcome::Advanced(advance) = outcome else {
            panic!("expected a checkpoint, got {outcome:?}");
        };
        assert_eq!(
            (advance.block_number, advance.block_hash),
            (7, headers[7].hash())
        );
        assert_eq!((advance.previous_durable, advance.canonical_head), (0, 10));
        assert_eq!(durable_number(&backend), 7);
        assert_eq!(backend.inline_merkle_v2_in_flight_checkpoint_target(), None);

        // A reorg lowers the canonical head to 8.
        let mut tx = backend.begin_write().unwrap();
        tx.put(
            CHAIN_DATA,
            &chain_data_key(ChainDataIndex::LatestBlockNumber),
            &8u64.to_le_bytes(),
        )
        .unwrap();
        tx.delete(CANONICAL_BLOCK_HASHES, &9u64.to_le_bytes())
            .unwrap();
        tx.delete(CANONICAL_BLOCK_HASHES, &10u64.to_le_bytes())
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            backend
                .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(3))
                .unwrap(),
            CanonicalCheckpointOutcome::NothingEligible
        );
        assert_eq!(durable_number(&backend), 7);
    }

    /// A canonical block whose stored header does not hash to it, whose state EthrexDB does not
    /// hold, or that was only stashed SHALL never be sealed, and a refused admission SHALL leave
    /// no reservation behind and SHALL be reported as such, also with nothing left to seal.
    #[test]
    fn canonical_checkpoint_skips_blocks_it_cannot_prove() {
        let dir = tempfile::TempDir::new().unwrap();
        let backend = EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap();
        let headers = canonical_chain(&backend, 4);

        // Block 4's canonical hash points at a header with another state root.
        let forged = ethrex_common::types::BlockHeader {
            state_root: ethrex_common::H256::repeat_byte(0xee),
            ..headers[4].clone()
        };
        let mut tx = backend.begin_write().unwrap();
        tx.put(
            HEADERS,
            &forged.hash().encode_to_vec(),
            &forged.encode_to_vec(),
        )
        .unwrap();
        tx.put(
            CANONICAL_BLOCK_HASHES,
            &4u64.to_le_bytes(),
            &forged.hash().encode_to_vec(),
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            backend
                .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(0))
                .unwrap(),
            CanonicalCheckpointOutcome::NothingEligible
        );

        // Block 3 was only stashed.
        let mut tx = backend.begin_write().unwrap();
        tx.put(
            MISC_VALUES,
            &crate::store::stashed_accepted_key(headers[3].hash()),
            &[1],
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            backend
                .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(1))
                .unwrap(),
            CanonicalCheckpointOutcome::NothingEligible
        );
        let refused_with_nothing_to_seal = CanonicalCheckpointRequest {
            admit: &|| Ok(false),
            ..below_canonical_tip(1)
        };
        assert_eq!(
            backend
                .checkpoint_inline_merkle_v2_canonical(&refused_with_nothing_to_seal)
                .unwrap(),
            CanonicalCheckpointOutcome::NotAdmitted
        );

        let refused = CanonicalCheckpointRequest {
            retain: 2,
            relieve_capacity: false,
            extended_blocks: &|blocks| blocks(&[]),
            caller_block: None,
            admit: &|| Ok(false),
            defer_pivot_recovery: false,
        };
        assert_eq!(
            backend
                .checkpoint_inline_merkle_v2_canonical(&refused)
                .unwrap(),
            CanonicalCheckpointOutcome::NotAdmitted
        );
        assert_eq!(backend.inline_merkle_v2_in_flight_checkpoint_target(), None);
        assert_eq!(backend.inline_merkle_v2_rollback_floor(), Some(0));
        assert_eq!(durable_number(&backend), 0);
    }

    /// A WAL sync failure SHALL stop the checkpoint before EthrexDB's durable head advances,
    /// and SHALL leave the rollback floors where they were.
    #[test]
    fn canonical_checkpoint_never_seals_ahead_of_a_failed_wal_sync() {
        let dir = tempfile::TempDir::new().unwrap();
        let history = Arc::new(RecordingInMemoryChainHistory::new());
        let backend = EthrexDbHybridBackend::open_with_owned_history_and_code_slab_env(
            dir.path(),
            Arc::clone(&history),
            0,
            None,
            None,
            false,
            false,
            &crate::store::EthrexDbConfig::default(),
        )
        .unwrap();
        canonical_chain(&backend, 6);

        history.fail_next_sync_wal.store(true, Ordering::SeqCst);
        let err = backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(2))
            .unwrap_err();
        assert!(
            err.to_string().contains("injected sync_wal failure"),
            "{err}"
        );
        assert_eq!(durable_number(&backend), 0);
        assert_eq!(backend.inline_merkle_v2_rollback_floor(), Some(0));
        assert_eq!(backend.inline_merkle_v2_in_flight_checkpoint_target(), None);

        backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(2))
            .unwrap();
        assert_eq!(durable_number(&backend), 4);
    }

    /// A checkpoint that fails once it may have sealed SHALL raise the rollback floor to its
    /// target, and a later failure SHALL never lower it.
    #[test]
    fn failed_canonical_checkpoints_latch_the_sealed_floor() {
        let dir = tempfile::TempDir::new().unwrap();
        let backend = EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap();
        canonical_chain(&backend, 10);
        backend.state_store().database().shutdown().unwrap();

        backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(3))
            .unwrap_err();
        assert_eq!(backend.sealed_rollback_floor.load(Ordering::Acquire), 7);
        assert_eq!(backend.inline_merkle_v2_rollback_floor(), Some(7));
        assert_eq!(backend.inline_merkle_v2_in_flight_checkpoint_target(), None);

        backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(6))
            .unwrap_err();
        assert_eq!(backend.sealed_rollback_floor.load(Ordering::Acquire), 7);
    }

    /// While a checkpoint has reserved its target, rolling back below it or discarding it SHALL
    /// be refused, and rolling back to a block above it SHALL go through.
    #[test]
    fn rollbacks_across_a_reserved_checkpoint_target_are_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let backend = Arc::new(EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap());
        let headers = canonical_chain(&backend, 5);
        let id = |n: usize| (headers[n].number, headers[n].hash(), headers[n].state_root);

        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let weak = Arc::downgrade(&backend);
        let recorded = Arc::clone(&outcomes);
        let (two, four, five) = (id(2), id(4), id(5));
        backend.set_checkpoint_reserved_hook(Some(Arc::new(move || {
            let Some(backend) = weak.upgrade() else {
                return;
            };
            let mut outcomes = recorded.lock().unwrap();
            outcomes.push(
                backend
                    .rollback_inline_merkle_v2_to_block(two.0, two.1, two.2)
                    .is_err(),
            );
            outcomes.push(
                backend
                    .rollback_inline_merkle_v2_if_head(five.0, five.1, five.2)
                    .is_ok_and(|rolled| rolled),
            );
            outcomes.push(
                backend
                    .rollback_inline_merkle_v2_if_head(four.0, four.1, four.2)
                    .is_err(),
            );
        })));

        // Target block 4: rolling back to 2 would discard it, rolling 5 back is fine, and
        // then rolling 4 back would discard the target itself.
        let outcome = backend
            .checkpoint_inline_merkle_v2_canonical(&below_canonical_tip(1))
            .unwrap();
        backend.set_checkpoint_reserved_hook(None);
        assert!(matches!(
            outcome,
            CanonicalCheckpointOutcome::Advanced(CanonicalCheckpointAdvance {
                block_number: 4,
                ..
            })
        ));
        assert_eq!(*outcomes.lock().unwrap(), vec![true, true, true]);
        assert_eq!(durable_number(&backend), 4);
        assert_eq!(backend.inline_merkle_v2_head_block(), Some(id(4)));
    }

    /// A checkpoint that panics as it reads the blocks being extended, once it has published the
    /// block it reserves, SHALL withdraw that reservation as it unwinds, whichever way it picked
    /// the block.
    #[test]
    fn a_panic_once_a_checkpoint_target_is_published_withdraws_it() {
        type Source<'a> = &'a dyn Fn(&mut ExtendedBlocksVisitor<'_>);
        type Checkpoint = fn(
            &EthrexDbHybridBackend,
            ethrex_common::H256,
            &Path,
            Source<'_>,
        ) -> Option<StoreError>;
        let checkpoints: [(&str, Checkpoint); 4] = [
            ("a copy", |backend, _, copy, _| {
                backend.create_checkpoint(copy).err()
            }),
            ("through a block", |backend, tip, _, _| {
                backend.checkpoint_inline_merkle_v2_through(tip).err()
            }),
            ("the tip", |backend, _, _, _| backend.flush().err()),
            ("below the tip", |backend, _, _, extended_blocks| {
                backend
                    .checkpoint_inline_merkle_v2_canonical(&CanonicalCheckpointRequest {
                        extended_blocks,
                        ..below_canonical_tip(0)
                    })
                    .err()
            }),
        ];
        for (name, checkpoint) in checkpoints {
            let dir = tempfile::TempDir::new().unwrap();
            let backend =
                Arc::new(EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap());
            let tip = canonical_chain(&backend, 3)[3].hash();
            let published_floor = Arc::new(AtomicU64::new(0));
            // The first read picks the target; the second publishes it, then panics.
            let source: ExtendedBlocksSource = Arc::new({
                let backend = Arc::downgrade(&backend);
                let published_floor = Arc::clone(&published_floor);
                let reads = AtomicU64::new(0);
                move |visitor: &mut ExtendedBlocksVisitor<'_>| {
                    visitor(&[]);
                    if reads.fetch_add(1, Ordering::SeqCst) == 1 {
                        let floor = backend
                            .upgrade()
                            .and_then(|backend| backend.inline_merkle_v2_rollback_floor());
                        published_floor.store(floor.unwrap_or(0), Ordering::SeqCst);
                        panic!("injected panic after the target is published");
                    }
                }
            });
            backend.set_inline_merkle_v2_extended_blocks(Arc::clone(&source));

            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                checkpoint(&backend, tip, &dir.path().join("copy"), &*source)
            }));
            assert!(unwound.is_err(), "{name}: {unwound:?}");
            assert_eq!(published_floor.load(Ordering::SeqCst), 3, "{name}");
            assert_eq!(
                backend.in_flight_ckpt_floor.load(Ordering::Acquire),
                0,
                "{name}"
            );
            assert_eq!(
                backend.inline_merkle_v2_in_flight_checkpoint_target(),
                None,
                "{name}"
            );
            // The panic poisoned the target's lock, which alone would read as no target.
            let target = *backend
                .in_flight_ckpt_target
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(target, None, "{name}");
            assert_eq!(backend.inline_merkle_v2_rollback_floor(), Some(0), "{name}");
            assert_eq!(durable_number(&backend), 0, "{name}");
        }
    }

    /// A commit refused for exceeding the overlay budget SHALL fail with a typed error and mark
    /// the budget exhausted, and relieving capacity SHALL seal enough canonical blocks for the
    /// same block to commit.
    #[test]
    fn overlay_budget_exhaustion_is_typed_and_relieved_by_sealing() {
        let dir = tempfile::TempDir::new().unwrap();
        let backend =
            EthrexDbHybridBackend::open_with_unsealed_limits_for_test(dir.path(), 256, 512 * 1024)
                .unwrap();
        let mut parent = ParentId::empty_genesis();
        let mut committed = 0;
        let err = loop {
            match commit_canonical_block(&backend, parent, 64) {
                Ok(header) => {
                    committed += 1;
                    assert!(committed < 200, "the budget never ran out");
                    parent = ParentId::from(&header);
                }
                Err(err) => break err,
            }
        };
        assert!(committed >= 2, "{committed} blocks fit");
        assert!(
            matches!(err, StoreError::OverlayBudgetExceeded { .. }),
            "{err:?}"
        );
        assert!(err.is_unsealed_capacity_exhausted());
        assert!(backend.inline_merkle_v2_overlay_budget_exhausted());
        assert_eq!(backend.inline_merkle_v2_head_block().unwrap().0, committed);

        let relieve = CanonicalCheckpointRequest {
            retain: 128,
            relieve_capacity: true,
            extended_blocks: &|blocks| blocks(&[]),
            caller_block: None,
            admit: &|| Ok(true),
            defer_pivot_recovery: false,
        };
        let outcome = backend
            .checkpoint_inline_merkle_v2_canonical(&relieve)
            .unwrap();
        assert!(
            matches!(outcome, CanonicalCheckpointOutcome::Advanced(advance) if advance.block_number == committed.div_ceil(2)),
            "{outcome:?}"
        );
        assert!(!backend.inline_merkle_v2_overlay_budget_exhausted());
        commit_canonical_block(&backend, parent, 64).unwrap();
    }

    /// A chain history read view SHALL answer every chain history table, `CHAIN_DATA` and
    /// `FULLSYNC_REPLAY` from the sidecar, and SHALL fail every read of state or code, by table or typed, even
    /// where the sidecar keeps a column family for the table and the full read view finds
    /// the row.
    #[test]
    fn history_read_view_fails_reads_of_state_and_code() {
        use crate::api::tables::{
            BLOCK_ACCESS_LISTS, BODIES, BODIES_V2, EXECUTION_WITNESSES, RECEIPTS_V2, RECEIPTS_V3,
            RECEIPTS_V4, TRANSACTION_LOCATIONS,
        };
        let dir = tempfile::TempDir::new().unwrap();
        let backend = EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap();
        let address = ethrex_common::Address::from_low_u64_be(0xA1);
        let update = AccountUpdate {
            address,
            removed: false,
            info: Some(AccountInfo {
                nonce: 3,
                balance: CommonU256::from(1_000),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: Default::default(),
            removed_storage: false,
        };
        let genesis_root = backend.inline_merkle_v2_head_root().unwrap();
        backend
            .commit_flat_v2_block(
                0,
                ethrex_common::H256::zero(),
                genesis_root,
                1,
                ethrex_common::H256::from_low_u64_be(1),
                None,
                &[update],
            )
            .unwrap();
        let hashed_address: [u8; 32] = crate::hash_address(&address).try_into().unwrap();

        let history_tables: Vec<&'static str> = CHAIN_HISTORY_TABLES
            .iter()
            .copied()
            .chain([CHAIN_DATA, FULLSYNC_REPLAY])
            .collect();
        assert_eq!(history_tables.len(), 13);
        for table in [
            HEADERS,
            BODIES,
            BODIES_V2,
            RECEIPTS_V2,
            RECEIPTS_V3,
            RECEIPTS_V4,
            CANONICAL_BLOCK_HASHES,
            BLOCK_ACCESS_LISTS,
            EXECUTION_WITNESSES,
            TRANSACTION_LOCATIONS,
        ] {
            assert!(history_tables.contains(&table), "{table}");
        }
        let mut write = backend.begin_write().unwrap();
        for table in &history_tables {
            write.put(table, b"key", table.as_bytes()).unwrap();
        }
        // A row the sidecar holds in a column family the history view does not answer.
        write.put(MISC_VALUES, b"key", b"misc").unwrap();
        write.commit().unwrap();

        let history = backend.begin_history_read().unwrap();
        for table in &history_tables {
            let expected = Some(table.as_bytes().to_vec());
            assert_eq!(history.get(table, b"key").unwrap(), expected, "{table}");
            let mut pinned = None;
            assert!(
                history
                    .get_pinned_with(table, b"key", &mut |bytes| pinned = Some(bytes.to_vec()))
                    .unwrap(),
                "{table}"
            );
            assert_eq!(pinned, expected, "{table}");
            let mut uncached = None;
            history
                .get_pinned_no_cache_with(table, b"key", &mut |bytes| {
                    uncached = Some(bytes.to_vec())
                })
                .unwrap();
            assert_eq!(uncached, expected, "{table}");
            let batch = history.multi_get(table, &[b"key".as_slice(), b"other".as_slice()]);
            assert_eq!(batch[0].as_ref().unwrap(), &expected, "{table}");
            assert_eq!(batch[1].as_ref().unwrap(), &None, "{table}");
            let first = history.prefix_iterator(table, b"key").unwrap().next();
            assert_eq!(
                first.map(|row| row.unwrap().1.to_vec()),
                expected,
                "{table}"
            );
            assert_eq!(
                history.first_key(table).unwrap(),
                Some(b"key".to_vec()),
                "{table}"
            );
        }

        // The full read view finds the account and the sidecar row.
        let full = backend.begin_read().unwrap();
        assert!(matches!(
            full.get_flat_account_typed(&hashed_address),
            Some(Ok(Some(_)))
        ));
        assert_eq!(
            full.get(MISC_VALUES, b"key").unwrap(),
            Some(b"misc".to_vec())
        );
        for table in [
            ACCOUNT_FLATKEYVALUE,
            STORAGE_FLATKEYVALUE,
            ACCOUNT_TRIE_NODES,
            STORAGE_TRIE_NODES,
            ACCOUNT_CODES,
            ACCOUNT_CODE_METADATA,
            MISC_VALUES,
        ] {
            assert!(history.get(table, &hashed_address).is_err(), "{table}");
            assert!(
                history
                    .get_pinned_with(table, &hashed_address, &mut |_| {})
                    .is_err(),
                "{table}"
            );
            assert!(
                history
                    .get_pinned_no_cache_with(table, &hashed_address, &mut |_| {})
                    .is_err(),
                "{table}"
            );
            assert!(
                history
                    .multi_get(table, &[hashed_address.as_slice()])
                    .iter()
                    .all(Result::is_err),
                "{table}"
            );
            let mut delivered = 0;
            history.multi_get_pinned_with(table, &[hashed_address.as_slice()], &mut |_, result| {
                assert!(result.is_err(), "{table}");
                delivered += 1;
            });
            assert_eq!(delivered, 1, "{table}");
            assert!(history.prefix_iterator(table, &[]).is_err(), "{table}");
            assert!(history.first_key(table).is_err(), "{table}");
            assert!(history.last_key(table).is_err(), "{table}");
            assert!(
                !history
                    .warm_multi_get_checked(table, &[hashed_address.as_slice()])
                    .1,
                "{table}"
            );
        }
        assert!(matches!(
            history.get_flat_account_typed(&hashed_address),
            Some(Err(_))
        ));
        assert!(matches!(
            history.get_flat_storage_typed(&hashed_address, &[0; 32]),
            Some(Err(_))
        ));
        assert!(
            history
                .multi_get_flat_accounts_typed(&[hashed_address])
                .is_some_and(|results| results.iter().all(Result::is_err))
        );
        assert!(
            history
                .multi_get_flat_storage_typed(&[(hashed_address, [0; 32])])
                .is_some_and(|results| results.iter().all(Result::is_err))
        );
        assert!(matches!(history.get_raw_code_typed(&[0; 32]), Some(Err(_))));
        assert!(
            history
                .get_raw_codes_batch_typed(&[[0; 32]])
                .is_some_and(|results| results.iter().all(Result::is_err))
        );
        assert!(matches!(
            history.multi_get_flat_mixed_typed(&[hashed_address], &[], None),
            Some(Err(_))
        ));
        let head_root = backend.inline_merkle_v2_head_root().unwrap();
        let account_hash = ethrex_common::H256(hashed_address);
        assert!(
            full.inline_merkle_v2_hashed_proof(head_root, account_hash, &[])
                .is_ok()
        );
        assert!(
            history
                .inline_merkle_v2_hashed_proof(head_root, account_hash, &[])
                .is_err()
        );
    }
}
