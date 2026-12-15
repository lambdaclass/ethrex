//! Hybrid storage for EthrexDB live state and RocksDB archival data.
//!
//! Snap sync builds a scratch trie and streams verified state into a staged
//! Format v6 database. Headers, bodies, receipts and bytecode stay in RocksDB.
//! Linux uses buffered io_uring by default. Set `ETHREXDB_IO_BACKEND` to
//! `uring-direct` or `posix` to override it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use arc_swap::ArcSwap;
use bytes::Bytes;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::api::tables::{
    ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, CANONICAL_BLOCK_HASHES, CHAIN_DATA,
    HEADERS, MISC_VALUES, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
};
use crate::api::{
    BulkAccountIter, FlatStateSlotOpener, InlineMerkleV2PrefetchHandle, InlineMerkleV2Session,
    PinnedSliceResult, PrefixResult, RocksDbStats, ShardedFlatStateSource, SpeculativeBatchResult,
    SstFilterProbe, StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
    V2CommitOutput,
};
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
    U256 as DbU256, V2BlockCommitSession, default_lidx_path, hash_address, hash_slot, keccak256,
    translate_ethrex_key,
};

#[cfg(target_os = "linux")]
use ethrexdb::{
    IoUringDirectStore, RECOMMENDED_ETHREX_BATCH_QUEUE_DEPTH, RECOMMENDED_ETHREX_WORKERS,
};

pub const ETHREXDB_STATE_FILENAME: &str = "ethrexdb.dat";
pub const ETHREXDB_CODE_FILENAME: &str = "ethrexdb.code";
pub const ETHREXDB_PREV_STATE_FILENAME: &str = "ethrexdb.dat.prev";
pub const ETHREXDB_PIVOT_MANIFEST_FILENAME: &str = "ethrexdb.pivot_manifest";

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

fn read_rocks_durable_canonical_head(
    rocks: &RocksDBBackend,
) -> Result<Option<(u64, ethrex_common::H256)>, StoreError> {
    let view = rocks.begin_read()?;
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

fn validate_ethrexdb_file_head(path: &Path, expected: BlockId) -> Result<bool, StoreError> {
    let store =
        Arc::new(PosixFileStore::open(path).map_err(|e| {
            StoreError::Custom(format!("open {} for validation: {e}", path.display()))
        })?);
    let cfg = Config::default()
        .cache_bytes(16 * 1024 * 1024)
        .pin_upper_branches(false)
        .preallocate_page_frames(false)
        .disable_storage_row_cache()
        .async_checkpoint(false)
        .auto_checkpoint(false);
    let db = Database::open(store, cfg).map_err(map_db_err)?;
    let actual = db.head_block();
    db.shutdown().map_err(map_db_err)?;
    Ok(actual == expected)
}

fn recover_incomplete_pivot_installation(
    dir: &Path,
    rocks: &RocksDBBackend,
) -> Result<(), StoreError> {
    // Clean up any leftover temporary manifest or backup copy files from a crash mid-write.
    let tmp_manifest_prefix = format!("{ETHREXDB_PIVOT_MANIFEST_FILENAME}.tmp.");
    let tmp_prev_prefix = format!("{ETHREXDB_PREV_STATE_FILENAME}.tmp.");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && (name.starts_with(&tmp_manifest_prefix) || name.starts_with(&tmp_prev_prefix))
            {
                let _ = remove_file_if_exists(&entry.path());
            }
        }
    }

    let manifest_path = pivot_manifest_path(dir);
    let prev_path = prev_state_path(dir);
    let live_path = dir.join(ETHREXDB_STATE_FILENAME);

    if !manifest_path.exists() {
        // No pending installation; remove any leftover `.prev` backup from a crash right after
        // manifest deletion.
        if prev_path.exists() {
            remove_file_if_exists(&prev_path)?;
            fsync_dir(dir)?;
        }
        return Ok(());
    }

    let raw = std::fs::read(&manifest_path).map_err(|e| {
        StoreError::Custom(format!(
            "read pivot manifest {}: {e}",
            manifest_path.display()
        ))
    })?;
    let manifest: PivotInstallManifest = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::Custom(format!("parse pivot manifest: {e}")))?;

    let rocks_head = read_rocks_durable_canonical_head(rocks)?;
    let target_hash = ethrex_common::H256::from(manifest.target_block_hash);
    let rocks_reached_target = rocks_head == Some((manifest.target_block_number, target_hash));

    if rocks_reached_target {
        info!(
            target_block = manifest.target_block_number,
            target_hash = %target_hash,
            phase = %manifest.phase,
            "Recovering completed pivot installation: RocksDB reached target; keeping new ethrexdb.dat"
        );
        remove_file_if_exists(&prev_path)?;
        remove_file_if_exists(&manifest_path)?;
        fsync_dir(dir)?;
        return Ok(());
    }

    warn!(
        target_block = manifest.target_block_number,
        target_hash = %target_hash,
        rocks_head = ?rocks_head,
        phase = %manifest.phase,
        "Recovering incomplete pivot installation: RocksDB did not reach target; restoring previous ethrexdb generation"
    );
    let expected_prev = BlockId {
        number: manifest.prev_block_number,
        hash: H256(manifest.prev_block_hash),
        state_root: H256(manifest.prev_state_root),
    };
    if prev_path.exists() {
        match validate_ethrexdb_file_head(&prev_path, expected_prev) {
            Ok(true) => {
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
                std::fs::rename(&prev_path, &live_path).map_err(|e| {
                    StoreError::Custom(format!(
                        "restore previous ethrexdb {} -> {}: {e}",
                        prev_path.display(),
                        live_path.display()
                    ))
                })?;
                fsync_file_and_parent(&live_path, dir)?;
            }
            Ok(false) | Err(_) => {
                // Never overwrite an intact live database with an invalid or truncated backup.
                if live_path.exists()
                    && matches!(
                        validate_ethrexdb_file_head(&live_path, expected_prev),
                        Ok(true)
                    )
                {
                    warn!(
                        prev_path = %prev_path.display(),
                        "Discarding invalid/truncated backup; live ethrexdb.dat already matches previous generation"
                    );
                    remove_file_if_exists(&prev_path)?;
                } else {
                    return Err(StoreError::Custom(format!(
                        "incomplete pivot recovery failed: backup {} does not match recorded previous generation {:?}",
                        prev_path.display(),
                        expected_prev
                    )));
                }
            }
        }
    } else if manifest.has_prev
        && !(live_path.exists()
            && matches!(
                validate_ethrexdb_file_head(&live_path, expected_prev),
                Ok(true)
            ))
    {
        return Err(StoreError::Custom(format!(
            "incomplete pivot recovery failed: missing backup {} and live {} does not match recorded previous generation {:?}",
            prev_path.display(),
            live_path.display(),
            expected_prev
        )));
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

fn auto_lidx_enabled() -> bool {
    // Respect both the underlying `ethrexdb` disable switch (`ETHREXDB_LIDX=0`) and the hybrid
    // wrapper switch (`ETHREXDB_AUTO_LIDX=0`).
    env_bool_default("ETHREXDB_LIDX", true) && env_bool_default("ETHREXDB_AUTO_LIDX", true)
}

fn resolve_sflt_load_path(state_path: &Path) -> (PathBuf, bool) {
    if let Ok(v) = std::env::var("ETHREXDB_SFLT_PATH") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return (PathBuf::from(trimmed), true);
        }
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
) {
    if !auto_lidx_enabled()
        || !db.is_format_v2()
        || db.durable_head().block.state_root == EMPTY_TRIE_HASH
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
fn try_load_bound_storage_filter(db: &Database, state_path: &Path) -> bool {
    let (primary_path, explicit_env) = resolve_sflt_load_path(state_path);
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

/// Optional opt-in bounded `.sflt` Ribbon build (`ETHREXDB_AUTO_SFLT=1`, budget controlled by
/// `ETHREXDB_AUTO_SFLT_BUDGET_MIB`, default `64` MiB L3-resident `r = 7`).
///
/// Runs ONLY before the database is exposed to live commits/FCU (either on private `new_db`
/// during snap-sync pivot activation or during `open` before returning the backend), and persists
/// strictly to `default_sflt_path(&live_path)` so it NEVER stalls live head-following checkpoints,
/// reorgs, or shutdown, NEVER races with subsequent pivot swaps, and NEVER overwrites user-supplied
/// paths.
fn maybe_build_opt_in_sflt(db: &Database, save_path: Option<&Path>) {
    if !env_bool_default("ETHREXDB_AUTO_SFLT", false)
        || !db.is_format_v2()
        || db.durable_head().block.state_root == EMPTY_TRIE_HASH
        || db.storage_filter_stats().is_some()
    {
        return;
    }
    let budget_mib = env_usize("ETHREXDB_AUTO_SFLT_BUDGET_MIB")
        .unwrap_or(64)
        .clamp(1, 2048);
    let t0 = std::time::Instant::now();
    match db.build_storage_filter_ribbon(budget_mib * 1024 * 1024, 7) {
        Ok(st) => {
            let build_ms = t0.elapsed().as_secs_f64() * 1000.0;
            info!(
                build_ms = format_args!("{:.2}", build_ms),
                memory_bytes = st.memory_bytes,
                covered_contracts = st.covered_contracts,
                covered_slots = st.covered_slots,
                is_ribbon = st.is_ribbon,
                "Built and attached opt-in ethrexdb .sflt Ribbon filter"
            );
            if let Some(out_path) = save_path {
                save_sflt_best_effort(db, out_path);
            }
        }
        Err(e) => {
            warn!(
                error = %e,
                "Opt-in ethrexdb .sflt Ribbon build failed; continuing with authoritative reads"
            );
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

#[derive(Clone, Copy, Debug)]
enum EthrexDbIoMode {
    UringBuffered,
    UringDirect,
    Posix,
}

impl EthrexDbIoMode {
    fn from_env() -> Self {
        if let Ok(v) = std::env::var("ETHREXDB_IO_BACKEND") {
            let trimmed = v.trim();
            if trimmed.eq_ignore_ascii_case("posix") {
                return Self::Posix;
            }
            if trimmed.eq_ignore_ascii_case("uring-direct")
                || trimmed.eq_ignore_ascii_case("direct")
                || trimmed.eq_ignore_ascii_case("uring")
            {
                return Self::UringDirect;
            }
            if trimmed.eq_ignore_ascii_case("uring-buffered")
                || trimmed.eq_ignore_ascii_case("buffered")
            {
                return Self::UringBuffered;
            }
        }
        if std::env::var("ETHREXDB_DIRECT_IO")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
        {
            return Self::UringDirect;
        }
        Self::UringBuffered
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::UringBuffered => "uring-buffered",
            Self::UringDirect => "uring-direct",
            Self::Posix => "posix",
        }
    }
}

fn open_page_store(
    path: &Path,
    create_if_missing: bool,
    mode: EthrexDbIoMode,
) -> Result<Arc<dyn PageStore>, StoreError> {
    #[cfg(target_os = "linux")]
    let default_qd = RECOMMENDED_ETHREX_BATCH_QUEUE_DEPTH;
    #[cfg(not(target_os = "linux"))]
    let default_qd = 256;
    #[cfg(target_os = "linux")]
    let default_workers = RECOMMENDED_ETHREX_WORKERS;
    #[cfg(not(target_os = "linux"))]
    let default_workers = 4;
    let queue_depth = env_usize("ETHREXDB_QUEUE_DEPTH").unwrap_or(default_qd);
    let workers = env_usize("ETHREXDB_WORKERS").unwrap_or(default_workers);

    #[cfg(target_os = "linux")]
    if !matches!(mode, EthrexDbIoMode::Posix) {
        let store = match (path.exists(), mode) {
            (true, EthrexDbIoMode::UringBuffered) => {
                IoUringDirectStore::open_buffered(path, queue_depth, workers)
            }
            (false, EthrexDbIoMode::UringBuffered) if create_if_missing => {
                IoUringDirectStore::create_new_buffered(path, queue_depth, workers)
            }
            (true, EthrexDbIoMode::UringDirect) => {
                IoUringDirectStore::open(path, queue_depth, workers)
            }
            (false, EthrexDbIoMode::UringDirect) if create_if_missing => {
                IoUringDirectStore::create_new(path, queue_depth, workers)
            }
            _ => {
                return Err(StoreError::Custom(format!(
                    "ethrexdb state file missing at {}",
                    path.display()
                )));
            }
        }
        .map_err(|e| StoreError::Custom(format!("IoUringDirectStore error: {e}")))?;
        return Ok(Arc::new(store));
    }

    let _ = (queue_depth, workers, mode);
    let store = if path.exists() {
        PosixFileStore::open(path)
    } else if create_if_missing {
        PosixFileStore::create_new(path)
    } else {
        return Err(StoreError::Custom(format!(
            "ethrexdb state file missing at {}",
            path.display()
        )));
    }
    .map_err(|e| StoreError::Custom(format!("PosixFileStore error: {e}")))?;
    Ok(Arc::new(store))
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
    let prefix = format!("{ETHREXDB_STATE_FILENAME}.staging.");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && s.starts_with(&prefix)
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

fn open_existing_database_with_mode(
    state_path: &Path,
    cfg: Config,
    io_mode: EthrexDbIoMode,
    queue_depth: usize,
    workers: usize,
) -> Result<Arc<Database>, StoreError> {
    #[cfg(target_os = "linux")]
    let page_store: Arc<dyn PageStore> = match io_mode {
        EthrexDbIoMode::UringDirect => Arc::new(
            IoUringDirectStore::open(state_path, queue_depth, workers)
                .map_err(|e| StoreError::Custom(format!("IoUringDirectStore error: {e}")))?,
        ),
        EthrexDbIoMode::UringBuffered => Arc::new(
            IoUringDirectStore::open_buffered(state_path, queue_depth, workers)
                .map_err(|e| StoreError::Custom(format!("IoUringDirectStore error: {e}")))?,
        ),
        EthrexDbIoMode::Posix => Arc::new(
            PosixFileStore::open(state_path)
                .map_err(|e| StoreError::Custom(format!("PosixFileStore error: {e}")))?,
        ),
    };
    #[cfg(not(target_os = "linux"))]
    let page_store: Arc<dyn PageStore> = {
        let _ = (io_mode, queue_depth, workers);
        Arc::new(
            PosixFileStore::open(state_path)
                .map_err(|e| StoreError::Custom(format!("PosixFileStore error: {e}")))?,
        )
    };
    Ok(Arc::new(
        Database::open(page_store, cfg).map_err(map_db_err)?,
    ))
}

pub struct EthrexDbHybridBackend {
    dir: PathBuf,
    rocks: Arc<RocksDBBackend>,
    state_store: ArcSwap<EthrexStateStore>,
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
    /// always reflects the single active checkpoint target and resets cleanly on error.
    ckpt_lock: Mutex<()>,
    /// Target block number of the currently in-flight `checkpoint_through` (0 when idle).
    /// Combined with `durable_head().block.number`, this keeps `inline_merkle_v2_can_extend_block`
    /// exact during in-flight checkpoints without permanently inflating the floor on failure.
    in_flight_ckpt_floor: AtomicU64,
}

impl fmt::Debug for EthrexDbHybridBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let store = self.state_store();
        f.debug_struct("EthrexDbHybridBackend")
            .field("format_major", &store.database().format_major())
            .field("head", &store.database().head_block())
            .field("durable", &store.database().durable_head())
            .finish()
    }
}

impl EthrexDbHybridBackend {
    #[inline]
    fn state_store(&self) -> Arc<EthrexStateStore> {
        self.state_store.load_full()
    }

    /// Snapshot of the currently attached 1-hop `.lidx` leaf directory (`None` if inactive).
    pub fn leaf_directory_stats(&self) -> Option<LeafDirStats> {
        self.state_store().database().leaf_directory_stats()
    }

    /// Snapshot of the currently attached `.sflt` storage slot filter (`None` if inactive).
    pub fn storage_filter_stats(&self) -> Option<StorageFilterStats> {
        self.state_store().database().storage_filter_stats()
    }

    pub fn open(path: impl AsRef<Path>, block_cache_size: usize) -> Result<Self, StoreError> {
        let dir = path.as_ref().to_path_buf();
        let rocks_cold_cache = env_usize("ETHREXDB_ROCKS_COLD_CACHE_BYTES")
            .unwrap_or_else(|| (block_cache_size / 8).clamp(8 * 1024 * 1024, 64 * 1024 * 1024));
        let rocks = Arc::new(RocksDBBackend::open(&dir, rocks_cold_cache)?);
        rocks.drop_obsolete_cfs(&dir);
        // Safe to recover any incomplete pivot installation and remove leftover staging files
        // once RocksDB holds the exclusive datadir LOCK.
        recover_incomplete_pivot_installation(&dir, &rocks)?;
        cleanup_stale_staging_files(&dir);

        let state_cache_bytes = env_usize("ETHREXDB_CACHE_BYTES").unwrap_or(block_cache_size);
        let row_cache_override = env_usize("ETHREXDB_ROW_CACHE_BYTES");
        let owner_gen_override = env_usize("ETHREXDB_OWNER_GEN_CACHE_BYTES");
        let storage_row_cache_override = env_usize("ETHREXDB_STORAGE_ROW_CACHE_BYTES");
        let ring_capacity = env_usize("ETHREXDB_RING_CAPACITY").unwrap_or(256).max(4);
        let max_pending_sealed = env_usize("ETHREXDB_MAX_PENDING_SEALED").unwrap_or(64);
        // Always run explicit checkpoints synchronously on the hybrid backend (`checkpoint_through`
        // is already offloaded to `spawn_blocking` by FCU) so `durable_head` and the internal
        // rollback floor never drift apart with hidden pending-sealed overlays.
        let async_ckpt = false;
        // Always disable automatic speculative checkpointing in the hybrid backend so EthrexDB's
        // durable base can NEVER advance ahead of RocksDB's durable canonical metadata/code or
        // bypass explicit CodeSlab + RocksDB WAL fsync barriers.
        if std::env::var("ETHREXDB_AUTO_CHECKPOINT")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
        {
            warn!(
                "Ignoring ETHREXDB_AUTO_CHECKPOINT=true: hybrid backend enforces canonical-only explicit checkpointing"
            );
        }
        let auto_ckpt = false;
        // Keep the unsealed rollback window at the full ring capacity (`ring_capacity - 1`) so
        // speculative execution never seals overlays early and FCU's `ETHREXDB_CHECKPOINT_LAG`
        // always stays strictly below the speculative rollback window.
        let checkpoint_lag = ring_capacity.saturating_sub(1);

        let mut cfg = Config::default()
            .cache_bytes(state_cache_bytes)
            .pin_upper_branches(true)
            .ring_capacity(ring_capacity)
            .overlay_budget_bytes(1024 * 1024 * 1024)
            .checkpoint_lag(checkpoint_lag)
            .max_pending_sealed(max_pending_sealed)
            .async_checkpoint(async_ckpt)
            .auto_checkpoint(auto_ckpt);
        // Milestone 17: Ethrex `FlatStateCache` sits above `ethrexdb`, so `row_stor` had 0.00-0.08%
        // hit rate while consuming ~11% RAM. Disable `row_stor` by default (`Some(0)`) to eliminate
        // 0%-hit probes and return +11% RAM directly to `S3FifoPageCache`.
        cfg = match storage_row_cache_override {
            Some(bytes) => cfg.storage_row_cache_bytes(bytes),
            None => cfg.disable_storage_row_cache(),
        };
        if row_cache_override.is_some() || owner_gen_override.is_some() {
            let row = row_cache_override.unwrap_or(0);
            let og = owner_gen_override.unwrap_or_else(|| {
                (state_cache_bytes / 32).clamp(2 * 1024 * 1024, 8 * 1024 * 1024)
            });
            let page = state_cache_bytes
                .saturating_sub(row)
                .saturating_sub(og)
                .max(16 * 1024 * 1024);
            cfg = cfg
                .cache_bytes(page)
                .row_cache_bytes(row)
                .owner_gen_cache_bytes(og);
        }
        let prealloc_frames = std::env::var("ETHREXDB_PREALLOCATE_PAGE_FRAMES")
            .ok()
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
            .unwrap_or(state_cache_bytes >= 512 * 1024 * 1024);
        cfg = cfg.preallocate_page_frames(prealloc_frames);

        let storage_row_cache_bytes = cfg.storage_row_cache_bytes;
        let (eff_page_bytes, eff_row_bytes, eff_og_bytes) = cfg.effective_cache_budgets();

        #[cfg(target_os = "linux")]
        let default_qd = RECOMMENDED_ETHREX_BATCH_QUEUE_DEPTH;
        #[cfg(not(target_os = "linux"))]
        let default_qd = 256;
        #[cfg(target_os = "linux")]
        let default_workers = RECOMMENDED_ETHREX_WORKERS;
        #[cfg(not(target_os = "linux"))]
        let default_workers = 4;
        let queue_depth = env_usize("ETHREXDB_QUEUE_DEPTH").unwrap_or(default_qd);
        let workers = env_usize("ETHREXDB_WORKERS").unwrap_or(default_workers);

        let state_path = dir.join(ETHREXDB_STATE_FILENAME);
        let existed = state_path.exists();
        let io_mode = EthrexDbIoMode::from_env();
        let state_store = if existed {
            let db =
                open_existing_database_with_mode(&state_path, cfg, io_mode, queue_depth, workers)?;
            Arc::new(EthrexStateStore::new(db))
        } else {
            let page_store = open_page_store(&state_path, true, io_mode)?;
            let genesis = BlockId {
                number: 0,
                hash: H256::ZERO,
                state_root: EMPTY_TRIE_HASH,
            };
            Arc::new(EthrexStateStore::new(Arc::new(
                Database::create_v6(page_store, cfg, genesis).map_err(map_db_err)?,
            )))
        };

        // Automatically load or build the 1-hop `.lidx` leaf directory for non-empty Format v2–v6
        // databases (~0.75 s from L1 branches, zero L0 leaf reads) so full M58 speed is active out
        // of the box without any manual CLI step.
        if existed {
            let lidx_path = default_lidx_path(&state_path);
            attach_or_build_leaf_directory(state_store.database(), &lidx_path, true, true);
        }

        // Automatically load any bound `.sflt` sidecar if present (zero startup delay if missing;
        // fail-closed on stale/corrupt/legacy-unkeyed sidecars), and if explicitly opted in
        // (`ETHREXDB_AUTO_SFLT=1`) build a bounded L3-resident Ribbon filter before returning.
        let sflt_loaded = try_load_bound_storage_filter(state_store.database(), &state_path);
        if !sflt_loaded {
            let sflt_out = default_sflt_path(&state_path);
            maybe_build_opt_in_sflt(state_store.database(), Some(&sflt_out));
        }

        let pin_base_snapshot = std::env::var("ETHREXDB_PIN_BASE_SNAPSHOT")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
        if pin_base_snapshot {
            let snap = state_store
                .database()
                .begin_read(At::Head)
                .map_err(map_db_err)?;
            std::mem::forget(snap);
        }

        let enable_code_slab = std::env::var("ETHREXDB_CODE_SLAB")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
        let mut code_slab_stats_opt = None;
        let mut code_slab_path = None;
        if enable_code_slab {
            let code_path = std::env::var("ETHREXDB_CODE_SLAB_PATH")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| dir.join(ETHREXDB_CODE_FILENAME));
            let code_cache_bytes =
                env_usize("ETHREXDB_CODE_SLAB_CACHE_BYTES").unwrap_or(64 * 1024 * 1024);
            let st = state_store
                .attach_code_slab(&code_path, code_cache_bytes)
                .map_err(map_db_err)?;
            code_slab_stats_opt = Some(st);
            code_slab_path = Some(code_path);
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
            rocks_cold_cache_bytes = rocks_cold_cache,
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

        Ok(Self {
            dir,
            rocks,
            state_store: ArcSwap::new(state_store),
            swap_lock: Mutex::new(()),
            pub_fence: Arc::new(PublicationFence::new()),
            base_cfg: cfg,
            io_mode,
            queue_depth,
            workers,
            code_slab_enabled: code_slab_stats_opt.is_some(),
            code_slab_path,
            commit_seq: Arc::new(AtomicU64::new(head.number)),
            ckpt_lock: Mutex::new(()),
            in_flight_ckpt_floor: AtomicU64::new(0),
        })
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

    /// Execute `checkpoint_through(target)` synchronously under `ckpt_lock`, tracking the target
    /// block number in `in_flight_ckpt_floor` ONLY while the call is active so a failed checkpoint
    /// before sealing never permanently inflates the rollback floor.
    fn checkpoint_through_tracked(
        &self,
        store: &EthrexStateStore,
        target: H256,
        target_num: u64,
    ) -> Result<(), StoreError> {
        struct InFlightFloorGuard<'a>(&'a AtomicU64);
        impl Drop for InFlightFloorGuard<'_> {
            fn drop(&mut self) {
                self.0.store(0, Ordering::Release);
            }
        }
        let _ckpt_guard = self
            .ckpt_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb ckpt_lock poisoned".to_string()))?;
        if store.database().durable_head().block.hash == target {
            return Ok(());
        }
        self.in_flight_ckpt_floor
            .store(target_num, Ordering::Release);
        let _floor_guard = InFlightFloorGuard(&self.in_flight_ckpt_floor);
        store
            .database()
            .checkpoint_through(target)
            .map_err(map_db_err)?;
        Ok(())
    }

    /// Capture RocksDB's current durable canonical target BEFORE flushing `CodeSlab` and RocksDB
    /// (verifying the exact block's committed `HEADERS` row already exists in RocksDB and is NOT
    /// an unexecuted ACCEPTED stash so a racing replacement sibling whose `UpdateBatch`/bytecodes
    /// are still buffered can never be checkpointed), then advance EthrexDB's durable checkpoint
    /// only up to that already-flushed target after verifying it is still canonical.
    /// Caller MUST hold `pub_fence` (shared or exclusive).
    fn flush_durable_canonical_inner(&self) -> Result<(), StoreError> {
        let store = self.state_store();
        let captured_target = if !pivot_manifest_path(&self.dir).exists() {
            if let Some((num, hash)) = read_rocks_durable_canonical_head(&self.rocks)? {
                let view = self.rocks.begin_read()?;
                let header_key = hash.encode_to_vec();
                let block_committed = view.get(HEADERS, &header_key)?.is_some()
                    && view
                        .get(MISC_VALUES, &crate::store::stashed_accepted_key(hash))?
                        .is_none();
                block_committed.then_some((num, hash))
            } else {
                None
            }
        } else {
            None
        };
        store.flush_code_slab().map_err(map_db_err)?;
        self.rocks.flush()?;
        if let Some((target_num, target_hash)) = captured_target
            && !pivot_manifest_path(&self.dir).exists()
        {
            // Verify `target_hash` is still canonical at `target_num` after the flush.
            let still_canonical = self
                .rocks
                .begin_read()?
                .get(CANONICAL_BLOCK_HASHES, &target_num.to_le_bytes())?
                .and_then(|bytes| ethrex_common::H256::decode(&bytes).ok())
                == Some(target_hash);
            if still_canonical {
                let target = H256(target_hash.0);
                if store.database().durable_head().block.hash != target
                    && let Ok(snap) = store.database().begin_read(At::BlockHash(target))
                {
                    let snap_num = snap.block().number;
                    drop(snap);
                    self.checkpoint_through_tracked(&store, target, snap_num)?;
                }
            }
        }
        Ok(())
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
        self.bulk_load_inline_merkle_v2_with_builder(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            keep_manifest,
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
    fn bulk_load_inline_merkle_v2_sharded_inner(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        source: &dyn ShardedFlatStateSource,
        keep_manifest: bool,
    ) -> Result<ethrex_common::H256, StoreError> {
        self.bulk_load_inline_merkle_v2_with_builder(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            keep_manifest,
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

                let bulk_workers = std::thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(4)
                    .clamp(1, 16);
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
    fn bulk_load_inline_merkle_v2_with_builder<B>(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        keep_manifest: bool,
        build_db: B,
    ) -> Result<ethrex_common::H256, StoreError>
    where
        B: FnOnce(
            Arc<dyn PageStore>,
            Config,
            Option<H256>,
        ) -> Result<(Database, ethrexdb::BulkLoadStats, H256), StoreError>,
    {
        let _swap_guard = self
            .swap_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb swap_lock poisoned".to_string()))?;

        let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
        let staging_path = self.dir.join(format!(
            "{ETHREXDB_STATE_FILENAME}.staging.{}.{nonce}",
            std::process::id()
        ));
        let mut staging_guard = StagingFileGuard::new(staging_path.clone());

        let staging_store: Arc<dyn PageStore> = {
            #[cfg(target_os = "linux")]
            {
                if matches!(self.io_mode, EthrexDbIoMode::Posix) {
                    Arc::new(
                        PosixFileStore::create_new(&staging_path)
                            .map_err(|e| StoreError::Custom(format!("staging create: {e}")))?,
                    )
                } else {
                    Arc::new(
                        IoUringDirectStore::create_new_buffered(
                            &staging_path,
                            self.queue_depth,
                            self.workers,
                        )
                        .map_err(|e| StoreError::Custom(format!("staging uring create: {e}")))?,
                    )
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                Arc::new(
                    PosixFileStore::create_new(&staging_path)
                        .map_err(|e| StoreError::Custom(format!("staging create: {e}")))?,
                )
            }
        };

        // Keep staging cache small so bulk ingestion does not double runtime page-cache RSS.
        let staging_cfg = Config::default()
            .cache_bytes(32 * 1024 * 1024)
            .pin_upper_branches(false)
            .preallocate_page_frames(false)
            .disable_storage_row_cache()
            .async_checkpoint(false)
            .auto_checkpoint(false);

        let expected_db_root = expected_state_root.map(|r| H256(r.0));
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

        let expected_head = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: computed_root,
        };

        if verify_merkle_after_load {
            let verify_store = Arc::new(
                PosixFileStore::open(&staging_path)
                    .map_err(|e| StoreError::Custom(format!("reopen staging for verify: {e}")))?,
            );
            let verify_db = Database::open(verify_store, staging_cfg).map_err(map_db_err)?;
            if verify_db.head_block() != expected_head {
                let actual = verify_db.head_block();
                let _ = verify_db.shutdown();
                return Err(StoreError::Custom(format!(
                    "staging head metadata mismatch: expected {expected_head:?}, got {actual:?}"
                )));
            }
            let verified_root = verify_db.verify_inline_merkle_v2().map_err(map_db_err)?;
            verify_db.shutdown().map_err(map_db_err)?;
            drop(verify_db);
            if verified_root != computed_root {
                return Err(StoreError::Custom(format!(
                    "ethrexdb verify_inline_merkle_v2 mismatch: expected {computed_root}, got {verified_root}"
                )));
            }
        }

        // Flush staging file data before opening in runtime mode.
        std::fs::File::open(&staging_path)
            .and_then(|f| f.sync_all())
            .map_err(|e| StoreError::Custom(format!("fsync staging file: {e}")))?;

        // Open and validate the staged database in its intended runtime configuration BEFORE
        // touching the live destination file so runtime open failures can NEVER split disk
        // state from live in-memory state (POSIX preserves open inodes across atomic rename).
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
        // Build, attach, and stage the 1-hop `.lidx` leaf directory (and opt-in `.sflt` if
        // enabled) on the private `new_db` BEFORE acquiring `excl_fence` so:
        // (1) the very first post-snap read/commit gets full M58 1-hop speed with zero race window,
        // (2) serialization & fsync happen strictly before publication, never holding
        //     `checkpoint_lock` after live traffic resumes!
        let live_path_for_sidecars = self.dir.join(ETHREXDB_STATE_FILENAME);
        let lidx_path = default_lidx_path(&live_path_for_sidecars);
        let sflt_path = default_sflt_path(&live_path_for_sidecars);
        let staging_lidx_path = default_lidx_path(&staging_path);
        let staging_sflt_path = default_sflt_path(&staging_path);
        let mut staging_lidx_guard = StagingFileGuard::new(staging_lidx_path.clone());
        let mut staging_sflt_guard = StagingFileGuard::new(staging_sflt_path.clone());
        attach_or_build_leaf_directory(&new_db, &staging_lidx_path, false, true);
        let staged_lidx_ready = staging_lidx_path.exists();
        maybe_build_opt_in_sflt(&new_db, Some(&staging_sflt_path));
        let staged_sflt_ready = staging_sflt_path.exists();
        let new_state_store = Arc::new(EthrexStateStore::with_shared_code_slab(
            new_db,
            existing_code_slab,
        ));

        // Exclusive publication boundary: wait for all in-flight block sessions / commits /
        // rollbacks to finish before replacing the live database and bumping the generation.
        let mut excl_fence = self.pub_fence.acquire_exclusive()?;
        let manifest_path = pivot_manifest_path(&self.dir);
        let live_path = self.dir.join(ETHREXDB_STATE_FILENAME);
        let prev_path = prev_state_path(&self.dir);

        // If an earlier pivot installation failed after the live swap but before RocksDB
        // canonical finalization, preserve the original `.prev` backup and recorded `prev_*`
        // metadata so a retry can never overwrite the recoverable generation with an uncommitted
        // pivot.
        let mut pending_manifest: Option<PivotInstallManifest> = None;
        if manifest_path.exists() {
            let raw = std::fs::read(&manifest_path).map_err(|e| {
                StoreError::Custom(format!(
                    "read pending pivot manifest {}: {e}",
                    manifest_path.display()
                ))
            })?;
            let existing: PivotInstallManifest = serde_json::from_slice(&raw)
                .map_err(|e| StoreError::Custom(format!("parse pending pivot manifest: {e}")))?;
            let rocks_head = read_rocks_durable_canonical_head(&self.rocks)?;
            let existing_target = ethrex_common::H256::from(existing.target_block_hash);
            if rocks_head == Some((existing.target_block_number, existing_target)) {
                remove_file_if_exists(&prev_path)?;
                remove_file_if_exists(&manifest_path)?;
                fsync_dir(&self.dir)?;
            } else {
                if existing.has_prev && !prev_path.exists() {
                    return Err(StoreError::Custom(format!(
                        "pending pivot manifest exists but backup {} is missing; refusing to overwrite",
                        prev_path.display()
                    )));
                }
                pending_manifest = Some(existing);
            }
        }
        let had_pending_manifest = pending_manifest.is_some();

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
            }
        } else {
            // Record the on-disk durable head (NOT in-memory speculative `head_block()`) because
            // `.prev` is a copy/hard-link of the on-disk `ethrexdb.dat` file, which always reopens
            // at `durable_head().block`.
            let prev_head = self.state_store().database().durable_head().block;
            let has_prev = live_path.exists();
            if has_prev {
                // Prepare `.prev` durably BEFORE publishing the manifest so a crash or ENOSPC
                // during copy fallback can never leave a truncated `.prev` alongside an active
                // manifest.
                remove_file_if_exists(&prev_path)?;
                if std::fs::hard_link(&live_path, &prev_path).is_err() {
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
                } else {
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

        if let Err(e) = std::fs::rename(&staging_path, &live_path) {
            if !had_pending_manifest {
                let _ = remove_file_if_exists(&prev_path);
                let _ = remove_file_if_exists(&manifest_path);
                let _ = fsync_dir(&self.dir);
            }
            return Err(StoreError::Custom(format!(
                "atomic rename {} -> {}: {e}",
                staging_path.display(),
                live_path.display()
            )));
        }
        staging_guard.disarm();

        // If durability sync or manifest update fails after rename, attempt to restore `.prev`
        // when this call created it so disk and live memory stay reconciled before returning the
        // error; when retrying over an already-pending manifest, keep `.prev` and the manifest
        // intact so crash recovery still restores the original generation.
        let post_rename = (|| -> Result<(), StoreError> {
            fsync_file_and_parent(&live_path, &self.dir)?;
            manifest.phase = "activated".to_string();
            write_pivot_manifest_atomic(&self.dir, &manifest)?;
            Ok(())
        })();
        if let Err(err) = post_rename {
            if !had_pending_manifest && prev_path.exists() {
                if let Err(restore_err) = std::fs::rename(&prev_path, &live_path) {
                    warn!(
                        error = %restore_err,
                        "Failed to restore previous ethrexdb after post-rename durability error"
                    );
                } else {
                    let _ = fsync_file_and_parent(&live_path, &self.dir);
                    let _ = remove_file_if_exists(&manifest_path);
                    let _ = fsync_dir(&self.dir);
                }
            }
            return Err(err);
        }

        let old_store = self.state_store.swap(new_state_store);
        let new_gen = excl_fence.bump_generation()?;
        self.commit_seq.store(block_number, Ordering::SeqCst);
        self.in_flight_ckpt_floor.store(0, Ordering::Release);
        drop(old_store);

        if !keep_manifest {
            remove_file_if_exists(&pivot_manifest_path(&self.dir))?;
            remove_file_if_exists(&prev_path)?;
            fsync_dir(&self.dir)?;
        }
        // Release the exclusive publication fence before moving pre-staged sidecars into place
        // (pure rename under `_swap_guard`: zero `checkpoint_lock` contention with live FCU!).
        drop(excl_fence);
        if staged_lidx_ready {
            match std::fs::rename(&staging_lidx_path, &lidx_path) {
                Ok(()) => {
                    staging_lidx_guard.disarm();
                    let _ = fsync_dir(&self.dir);
                }
                Err(e) => {
                    warn!(
                        src = %staging_lidx_path.display(),
                        dst = %lidx_path.display(),
                        error = %e,
                        "Failed to install staged .lidx sidecar; in-memory leaf directory remains active"
                    );
                }
            }
        }
        if staged_sflt_ready {
            match std::fs::rename(&staging_sflt_path, &sflt_path) {
                Ok(()) => {
                    staging_sflt_guard.disarm();
                    let _ = fsync_dir(&self.dir);
                }
                Err(e) => {
                    warn!(
                        src = %staging_sflt_path.display(),
                        dst = %sflt_path.display(),
                        error = %e,
                        "Failed to install staged .sflt sidecar; in-memory filter remains active"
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
            entries = stats.entries,
            total_pages = stats.total_pages,
            physical_mb = stats.physical_bytes / (1024 * 1024),
            elapsed_ms = stats.elapsed_ms,
            verified = verify_merkle_after_load,
            "Atomically activated bulk-loaded ethrexdb Format v6 state"
        );
        Ok(computed_h256)
    }
}

struct EthrexDbHybridReadView {
    rocks_view: Arc<dyn StorageReadView>,
    state_snap: ReadSnapshot,
    code_slab: Option<Arc<CodeSlab>>,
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
        {
            return Ok(slab
                .get(H256(h))
                .map_err(map_db_err)?
                .map(|raw| encode_raw_code_for_legacy_read(h, &raw)));
        }
        self.rocks_view.get(table, key)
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
        {
            return match slab.get(H256(h)).map_err(map_db_err)? {
                Some(raw) => {
                    let encoded = encode_raw_code_for_legacy_read(h, &raw);
                    f(&encoded);
                    Ok(true)
                }
                None => Ok(false),
            };
        }
        self.rocks_view.get_pinned_with(table, key, f)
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
        self.rocks_view.get_pinned_no_cache_with(table, key, f)
    }

    #[inline]
    fn supports_typed_flat_reads(&self) -> bool {
        true
    }

    #[inline]
    fn get_flat_account_typed(
        &self,
        hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        Some(
            self.state_snap
                .get_account_direct(AccountHash(H256(*hashed_address)))
                .map(|opt| opt.map(convert_account_state))
                .map_err(map_db_err),
        )
    }

    #[inline]
    fn get_flat_storage_typed(
        &self,
        hashed_address: &[u8; 32],
        hashed_slot: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::U256>, StoreError>> {
        Some(
            self.state_snap
                .get_storage_direct(
                    AccountHash(H256(*hashed_address)),
                    SlotHash(H256(*hashed_slot)),
                )
                .map(|opt| opt.map(|be| ethrex_common::U256::from_big_endian(&be)))
                .map_err(map_db_err),
        )
    }

    fn multi_get_flat_accounts_typed(
        &self,
        hashed_addresses: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<ethrex_common::types::AccountState>, StoreError>>> {
        if hashed_addresses.is_empty() {
            return Some(Vec::new());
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
        self.code_slab
            .as_ref()
            .map(|slab| slab.get(H256(*code_hash)).map_err(map_db_err))
    }

    fn get_raw_codes_batch_typed(
        &self,
        code_hashes: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<Bytes>, StoreError>>> {
        self.code_slab.as_ref().map(|slab| {
            let hs: Vec<H256> = code_hashes.iter().map(|h| H256(*h)).collect();
            slab.get_batch(&hs)
                .into_iter()
                .map(|res| res.map_err(map_db_err))
                .collect()
        })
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
        self.rocks_view.multi_get(table, keys)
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
        self.rocks_view.multi_get_pinned_with(table, keys, f)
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
        self.rocks_view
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
        self.rocks_view.speculative_multi_get_until(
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
        self.rocks_view.prefix_iterator(table, prefix)
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        if is_ethrexdb_state_table(table) {
            return Ok(None);
        }
        self.rocks_view.first_key(table)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        if is_ethrexdb_state_table(table) {
            return Ok(None);
        }
        self.rocks_view.last_key(table)
    }
}

struct EthrexDbLockedView {
    state_snap: ReadSnapshot,
}

impl StorageLockedView for EthrexDbLockedView {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.state_snap
            .trie_db_get_with(key, |opt| opt.map(|slice| slice.to_vec()))
            .map_err(map_db_err)
    }
}

struct EthrexDbHybridWriteBatch {
    rocks_tx: Box<dyn StorageWriteBatch + 'static>,
    state_store: Arc<EthrexStateStore>,
    code_slab: Option<Arc<CodeSlab>>,
    staged_codes: Vec<(H256, Vec<u8>)>,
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
        self.rocks_tx.put(table, key, value)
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
        self.rocks_tx.put_batch(table, batch)
    }

    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
        if is_ethrexdb_state_table(table) {
            return self.stage_state_kv(key, None);
        }
        self.rocks_tx.delete(table, key)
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
        self.rocks_tx.delete_range(table, start, end)
    }

    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError> {
        self.rocks_tx.merge(table, key, operand)
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        if let Some(ref slab) = self.code_slab
            && !self.staged_codes.is_empty()
        {
            let items: Vec<(H256, &[u8])> = self
                .staged_codes
                .iter()
                .map(|(h, b)| (*h, b.as_slice()))
                .collect();
            slab.put_batch(&items).map_err(map_db_err)?;
            self.staged_codes.clear();
        }
        self.rocks_tx.commit()?;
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

impl StorageBackend for EthrexDbHybridBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        if is_ethrexdb_state_table(table) {
            return Ok(());
        }
        self.rocks.clear_table(table)
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let store = self.state_store();
        let rocks_view = self.rocks.begin_read()?;
        let state_snap = store.database().begin_read(At::Head).map_err(map_db_err)?;
        Ok(Arc::new(EthrexDbHybridReadView {
            rocks_view,
            state_snap,
            code_slab: store.code_slab(),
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
        {
            return match slab.get(H256(h)).map_err(map_db_err)? {
                Some(raw) => {
                    let encoded = encode_raw_code_for_legacy_read(h, &raw);
                    f(&encoded);
                    Ok(true)
                }
                None => Ok(false),
            };
        }
        self.rocks.get_pinned_with(table, key, f)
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
        self.rocks.get_pinned_no_cache_with(table, key, f)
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
        Some(
            self.state_store()
                .get_code(H256(*code_hash))
                .map_err(map_db_err),
        )
    }

    #[inline]
    fn contains_raw_code_typed(&self, code_hash: &[u8; 32]) -> Option<bool> {
        if !self.code_slab_enabled {
            return None;
        }
        Some(self.state_store().contains_code(H256(*code_hash)))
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
        let durable = db.durable_head().block;
        let floor = durable
            .number
            .max(self.in_flight_ckpt_floor.load(Ordering::Acquire));
        let lag = self.base_cfg.checkpoint_lag.unwrap_or(1) as u64;
        if block_number < floor || head.number.saturating_sub(block_number) > lag {
            return false;
        }
        db.begin_read(At::BlockHash(expected.hash))
            .is_ok_and(|snap| snap.block() == expected)
    }

    #[inline]
    fn inline_merkle_v2_rollback_window(&self) -> usize {
        self.base_cfg.checkpoint_lag.unwrap_or(1)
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
    fn inline_merkle_v2_generation(&self) -> u64 {
        self.pub_fence.current_generation()
    }

    fn rollback_inline_merkle_v2_if_head(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> Result<bool, StoreError> {
        let _fence = self.pub_fence.acquire_shared()?;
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
        let _fence = self.pub_fence.acquire_shared()?;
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
        let _fence = self.pub_fence.acquire_shared()?;
        if pivot_manifest_path(&self.dir).exists() {
            return Ok(());
        }
        let store = self.state_store();
        if !store.database().is_format_v2() {
            return Ok(());
        }
        let target = H256(block_hash.0);
        if store.database().durable_head().block.hash == target {
            return Ok(());
        }
        // Only checkpoint if `target` is actually present in the active chain; an ancestor
        // already below `durable_head` or a hash on another branch is a safe no-op.
        if let Ok(snap) = store.database().begin_read(At::BlockHash(target)) {
            let target_num = snap.block().number;
            drop(snap);
            // Ensure CodeSlab and RocksDB WAL (canonical metadata + ACCOUNT_CODES) are fsynced
            // BEFORE advancing EthrexDB's durable base so a power loss can never leave EthrexDB
            // ahead of RocksDB or referencing missing bytecode.
            store.flush_code_slab().map_err(map_db_err)?;
            self.rocks.sync_wal()?;
            self.checkpoint_through_tracked(&store, target, target_num)?;
        }
        Ok(())
    }

    fn flush_code_slab(&self) -> Result<(), StoreError> {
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
        self.bulk_load_inline_merkle_v2_sharded_inner(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            source,
            true,
        )
    }

    fn complete_pivot_installation(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        let _swap_guard = self
            .swap_lock
            .lock()
            .map_err(|_| StoreError::Custom("ethrexdb swap_lock poisoned".to_string()))?;
        let _fence = self.pub_fence.acquire_shared()?;
        let head = self.state_store().database().head_block();
        let expected = BlockId {
            number: block_number,
            hash: H256(block_hash.0),
            state_root: H256(state_root.0),
        };
        if head != expected {
            return Err(StoreError::Custom(format!(
                "complete_pivot_installation head mismatch: expected {expected:?}, got {head:?}"
            )));
        }
        remove_file_if_exists(&pivot_manifest_path(&self.dir))?;
        remove_file_if_exists(&prev_state_path(&self.dir))?;
        fsync_dir(&self.dir)?;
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
        let _fence = self.pub_fence.acquire_shared()?;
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
        let state_overlap = *V2_STATE_OVERLAP.get_or_init(|| {
            std::env::var("ETHREXDB_V2_STATE_OVERLAP")
                .ok()
                .is_none_or(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
        });
        let max_spec_submits = *V2_MAX_SPEC_SUBMITS.get_or_init(|| {
            env_usize("ETHREXDB_V2_MAX_SPEC_SUBMITS")
                .map(|v| v.min(u32::MAX as usize) as u32)
                .unwrap_or(4)
        });
        let max_acct_submits = *V2_MAX_ACCT_SUBMITS.get_or_init(|| {
            env_usize("ETHREXDB_V2_MAX_ACCT_SUBMITS")
                .map(|v| v.min(u32::MAX as usize) as u32)
                .unwrap_or(8)
        });
        let wave_txs = *V2_WAVE_TXS
            .get_or_init(|| env_usize("ETHREXDB_V2_WAVE_TXS").unwrap_or(1).max(1) as u32);
        let sflt_eager_leaves = store.database().storage_filter_stats().is_some()
            && *V2_SFLT_EAGER_LEAVES.get_or_init(|| {
                std::env::var("ETHREXDB_V2_SFLT_EAGER_LEAVES")
                    .ok()
                    .is_none_or(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
            });
        Ok(Box::new(EthrexDbV2Session {
            fence_guard,
            state_store: store,
            session,
            parent,
            block_number,
            block_hash: H256(block_hash.0),
            state_overlap,
            max_spec_submits,
            max_acct_submits,
            wave_txs,
            tx_in_wave: 0,
            sflt_eager_leaves,
            per_acct: FxHashMap::with_capacity_and_hasher(512, Default::default()),
            order: Vec::with_capacity(512),
            wave_dirty: Vec::with_capacity(64),
            batch_accts: Vec::with_capacity(64),
            batch_wave_slots: Vec::with_capacity(128),
            batch_acct_deltas: Vec::with_capacity(64),
            batch_prefetch_slots: Vec::with_capacity(64),
            batch_sflt_leaves: Vec::with_capacity(64),
            batch_spec_jobs: Vec::with_capacity(16),
        }))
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
        let rocks_view = self.rocks.begin_snapshot_read()?;
        let state_snap = store.database().begin_read(At::Head).map_err(map_db_err)?;
        Ok(Arc::new(EthrexDbHybridReadView {
            rocks_view,
            state_snap,
            code_slab: store.code_slab(),
        }))
    }

    fn begin_snapshot_read_at_state_root(
        &self,
        state_root: ethrex_common::H256,
    ) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let store = self.state_store();
        let rocks_view = self.rocks.begin_snapshot_read()?;
        let state_snap = store
            .database()
            .begin_read(At::StateRoot(H256(state_root.0)))
            .map_err(map_db_err)?;
        Ok(Arc::new(EthrexDbHybridReadView {
            rocks_view,
            state_snap,
            code_slab: store.code_slab(),
        }))
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        let store = self.state_store();
        let rocks_tx = self.rocks.begin_write()?;
        Ok(Box::new(EthrexDbHybridWriteBatch {
            rocks_tx,
            code_slab: store.code_slab(),
            state_store: store,
            staged_codes: Vec::new(),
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
            return Ok(Box::new(EthrexDbLockedView { state_snap }));
        }
        self.rocks.begin_locked(table_name)
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        let _fence = self.pub_fence.acquire_exclusive()?;
        if pivot_manifest_path(&self.dir).exists() {
            return Err(StoreError::Custom(
                "cannot create checkpoint while a snap-sync pivot installation is in progress"
                    .to_string(),
            ));
        }
        self.flush_durable_canonical_inner()?;
        self.rocks.create_checkpoint(path)?;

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
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), StoreError> {
        let _fence = self.pub_fence.acquire_shared()?;
        self.flush_durable_canonical_inner()
    }

    fn compact_all_cfs(&self) -> Result<(), StoreError> {
        self.flush()?;
        self.rocks.compact_all_cfs()
    }

    fn db_stats(&self) -> Option<RocksDbStats> {
        self.rocks.db_stats()
    }

    fn block_cache_usage_and_capacity(&self) -> Option<(u64, u64)> {
        self.rocks.block_cache_usage_and_capacity()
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
        self.rocks
            .hot_sst_filter_probe_keys(&cold_tables, max_keys, should_stop)
    }
}

static V2_STATE_OVERLAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
static V2_MAX_SPEC_SUBMITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
static V2_MAX_ACCT_SUBMITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
static V2_WAVE_TXS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
static V2_SFLT_EAGER_LEAVES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[derive(Default)]
struct V2SessionDelta {
    removed: bool,
    was_removed_earlier: bool,
    wiped: bool,
    info: Option<AccountState>,
    resolved_parent_info: Option<AccountState>,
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
    state_overlap: bool,
    max_spec_submits: u32,
    max_acct_submits: u32,
    wave_txs: u32,
    tx_in_wave: u32,
    sflt_eager_leaves: bool,
    per_acct: FxHashMap<AccountHash, V2SessionDelta>,
    order: Vec<AccountHash>,
    wave_dirty: Vec<AccountHash>,
    batch_accts: Vec<AccountHash>,
    batch_wave_slots: Vec<(AccountHash, SlotHash)>,
    batch_acct_deltas: Vec<(AccountHash, Option<AccountState>)>,
    batch_prefetch_slots: Vec<(AccountHash, SlotHash)>,
    batch_sflt_leaves: Vec<(AccountHash, SlotHash)>,
    batch_spec_jobs: Vec<V2ContractSpecJob>,
}

impl EthrexDbV2Session<'_> {
    fn flush_wave(&mut self) {
        if self.wave_dirty.is_empty() {
            self.tx_in_wave = 0;
            return;
        }
        self.batch_accts.clear();
        self.batch_wave_slots.clear();
        self.batch_acct_deltas.clear();
        self.batch_prefetch_slots.clear();
        self.batch_sflt_leaves.clear();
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
                if self.state_overlap
                    && self.max_acct_submits > 0
                    && delta.acct_spec_submits < self.max_acct_submits
                {
                    self.batch_acct_deltas.push((acct_hash, None));
                    delta.acct_spec_submits += 1;
                }
                continue;
            }

            let storage_touched_wave = delta.pending_wiped || !delta.pending_slots.is_empty();
            if !delta.was_removed_earlier && !delta.pending_wiped {
                for &(slot_hash, opt) in &delta.pending_slots {
                    self.batch_wave_slots.push((acct_hash, slot_hash));
                    if self.sflt_eager_leaves && opt.is_some() {
                        self.batch_sflt_leaves.push((acct_hash, slot_hash));
                    }
                }
            }

            if storage_touched_wave {
                let can_spec = self.max_spec_submits > 0
                    && !delta.was_removed_earlier
                    && delta.spec_submits < self.max_spec_submits;
                let pending_wiped = std::mem::take(&mut delta.pending_wiped);
                let pending_slots = std::mem::take(&mut delta.pending_slots);

                if can_spec {
                    // Milestone 29: NEVER call synchronous `self.state_snap.account(acct_hash)` on Core 0!
                    // When `delta.info` is None and `self.state_overlap` is true, dispatch via
                    // `submit_contract_storage_overlap_owned` so `V2WorkerPool` resolves parent off Core 0!
                    let acct_state_opt = if self.state_overlap { delta.info } else { None };
                    self.batch_spec_jobs.push((
                        acct_hash,
                        acct_state_opt,
                        pending_wiped,
                        pending_slots,
                    ));
                    delta.spec_submits += 1;
                } else if !delta.was_removed_earlier && !pending_wiped {
                    for (slot_hash, _) in pending_slots {
                        self.batch_prefetch_slots.push((acct_hash, slot_hash));
                    }
                }
            } else if delta.wiped || !delta.slots.is_empty() {
                // Account had storage mutated earlier in this block; re-submit via
                // `submit_contract_update_owned` (empty incremental slots) so its cumulative
                // `staged_slots` and updated account header stay synchronized.
                if self.state_overlap
                    && self.max_spec_submits > 0
                    && !delta.was_removed_earlier
                    && delta.spec_submits < self.max_spec_submits
                    && let Some(st) = delta.info
                {
                    self.batch_spec_jobs
                        .push((acct_hash, Some(st), false, Vec::new()));
                    delta.spec_submits += 1;
                }
            } else if self.state_overlap
                && self.max_acct_submits > 0
                && delta.acct_spec_submits < self.max_acct_submits
                && let Some(st) = delta.info
            {
                self.batch_acct_deltas.push((acct_hash, Some(st)));
                delta.acct_spec_submits += 1;
            }
        }
        self.wave_dirty.clear();
        self.tx_in_wave = 0;

        // 1. M20 slot-guided unified `merkle_root` + `physical_root` warming on `V2PrefetchActor`
        //    (covers newly touched accounts AND all mutated `(acct, slot)` pairs in ONE wave!).
        if !self.batch_accts.is_empty() || !self.batch_wave_slots.is_empty() {
            let accts = std::mem::take(&mut self.batch_accts);
            let slots = std::mem::take(&mut self.batch_wave_slots);
            self.session.prefetch_touched_with_slots_owned(accts, slots);
        }
        // 1a. Clear redundant lists already covered by slot-guided warming above.
        self.batch_sflt_leaves.clear();
        self.batch_prefetch_slots.clear();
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
            } else if self.state_overlap {
                self.session
                    .submit_contract_storage_overlap_owned(acct_hash, slots, wiped);
            } else {
                self.session
                    .submit_storage_deltas_owned(acct_hash, slots, wiped);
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
        if updates.is_empty() {
            return;
        }

        for upd in updates {
            let acct_hash = hash_address(&upd.address.0);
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
                delta.resolved_parent_info = None;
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

            for (raw_slot, val) in &upd.added_storage {
                let slot_hash = hash_slot(&raw_slot.0);
                let opt = if val.is_zero() {
                    None
                } else {
                    Some(convert_u256_to_db(*val))
                };
                delta.slots.insert(slot_hash, opt);
                delta.pending_slots.push((slot_hash, opt));
            }
        }

        self.tx_in_wave += 1;
        if self.tx_in_wave >= self.wave_txs {
            self.flush_wave();
        }
    }

    fn finish(mut self: Box<Self>) -> Result<V2CommitOutput, StoreError> {
        self.fence_guard.verify_current()?;
        let mut accounts: Vec<(AccountHash, Option<AccountState>)> =
            Vec::with_capacity(self.order.len());
        let mut storage = Vec::new();
        let mut wiped_storages: Vec<AccountHash> = Vec::new();

        for acct_hash in self.order {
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

        let receipt = self
            .session
            .finish(FlatBlockUpdate {
                parent: self.parent,
                block_number: self.block_number,
                block_hash: self.block_hash,
                accounts,
                storage,
                wiped_storages,
            })
            .map_err(map_db_err)?;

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

        if let Ok(spec) = std::env::var("ETHREXDB_BUILD_L3_HOT_SFLT_AT_BLOCK") {
            let parts: Vec<&str> = spec.trim().splitn(3, ':').collect();
            if parts.len() == 3
                && let (Ok(target_blk), Ok(budget_mib)) =
                    (parts[0].parse::<u64>(), parts[2].parse::<usize>())
                && target_blk == self.block_number
            {
                let out_path = Path::new(parts[1]);
                let t0 = std::time::Instant::now();
                let misses = self.state_store.database().empty_sload_total_misses();
                let hot_cnt = self
                    .state_store
                    .database()
                    .empty_sload_hot_contracts(1024)
                    .len();
                let st = self
                    .state_store
                    .database()
                    .build_storage_filter_l3_hot(budget_mib * 1024 * 1024, 7)
                    .map_err(map_db_err)?;
                let build_s = t0.elapsed().as_secs_f64();
                let t1 = std::time::Instant::now();
                let saved = self
                    .state_store
                    .database()
                    .save_storage_filter(out_path)
                    .map_err(map_db_err)?;
                let save_s = t1.elapsed().as_secs_f64();
                eprintln!(
                    "[M18_L3HOT_BUILD] blk={} saved={} path={} build_s={:.2} save_s={:.2} empty_sload_misses={} hot_contracts={} mem_bytes={} covered_contracts={} covered_slots={} all_storage={} is_ribbon={} fp_bits={}",
                    self.block_number,
                    saved,
                    out_path.display(),
                    build_s,
                    save_s,
                    misses,
                    hot_cnt,
                    st.memory_bytes,
                    st.covered_contracts,
                    st.covered_slots,
                    st.all_storage_mode,
                    st.is_ribbon,
                    st.fingerprint_bits,
                );
            }
        }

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
        if !env_bool_default("ETHREXDB_AUTO_SFLT", false) {
            assert!(
                backend3.storage_filter_stats().is_none(),
                "corrupted .sflt must fail closed cleanly on open"
            );
        }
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
}
