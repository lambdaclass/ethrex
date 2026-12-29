use std::cell::Cell;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use arc_swap::ArcSwap;
use ethrex_blockchain::{Blockchain, BlockchainOptions};
use ethrex_common::H256;
use ethrex_crypto::NativeCrypto;
use ethrex_rpc::{
    ActiveFilters, BlockWorkerChannel, ClientVersion, GasTipEstimator, LogQueryLimits, NodeData,
    RpcApiContext, RpcResultCache,
};
use ethrex_storage::{
    DATADIR_LOCK_FILENAME, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME, Store, StoreConfig,
    is_ethrexdb_presence_filename,
};
use serde::Serialize;
use thiserror::Error;
use tokio::sync::Mutex as TokioMutex;

use crate::cli::{ReplicaConfig, StorageBackendChoice};
use crate::policy::replica_allowed_namespaces;

/// First two 4 KiB CoW RootPages (superblocks) of `ethrexdb.dat`.
const ETHREXDB_ROOT_HEADER_BYTES: usize = 8192;
/// Maximum bytes read from RocksDB's `CURRENT` pointer file.
const MAX_CURRENT_FILE_BYTES: usize = 4096;
/// Bounded tail sample read from RocksDB's active `MANIFEST-*` file to detect same-mtime appends.
const MAX_MANIFEST_TAIL_BYTES: usize = 8192;
/// Maximum simultaneously live open database instances (1 active + at most 1 draining retired
/// generation, tracked strictly until `ReadOnlyBackend` AND all escaping `Store`/`ReadView`
/// handles finish teardown).
const MAX_LIVE_DB_INSTANCES: usize = 2;

thread_local! {
    /// Marks a blocking-pool thread currently executing an offloaded `ActiveSnapshot` drop so
    /// nested drops do not recursively re-spawn.
    static IN_OFFLOADED_DROP: Cell<bool> = const { Cell::new(false) };
}

struct OffloadedDropFlagReset;

impl Drop for OffloadedDropFlagReset {
    fn drop(&mut self) {
        IN_OFFLOADED_DROP.with(|flag| flag.set(false));
    }
}

/// Errors returned by read-only RPC replica setup, snapshot refresh, and serving.
#[derive(Debug, Error)]
pub enum ReplicaError {
    #[error("invalid datadir {path}: {reason}")]
    InvalidDatadir { path: PathBuf, reason: String },

    #[error(
        "datadir {path} is missing coordination lock file {lock_file}; refusing to create it in strict read-only mode (mount an ethrex-initialized datadir or pre-create an empty {lock_file} file in the snapshot directory)"
    )]
    MissingLockFile {
        path: PathBuf,
        lock_file: &'static str,
    },

    #[error("storage backend mismatch for {path}: {reason}")]
    BackendMismatch { path: PathBuf, reason: String },

    #[error("failed to open read-only store at {path}: {reason}")]
    StoreOpen { path: PathBuf, reason: String },

    #[error(
        "datadir {path} changed while opening read-only snapshot; rejecting inconsistent candidate for retry"
    )]
    ConcurrentModification { path: PathBuf },

    #[error(
        "refusing snapshot swap across different chain IDs (expected {expected}, found {found})"
    )]
    ChainIdMismatch { expected: u64, found: u64 },

    #[error(
        "refusing snapshot swap across different genesis blocks (expected {expected:#x}, found {found:#x})"
    )]
    GenesisMismatch { expected: H256, found: H256 },

    #[error(
        "refusing snapshot rollback from block #{current} to older block #{candidate} (forward progression or same-height reorg required)"
    )]
    HeadRollback { current: u64, candidate: u64 },

    #[error(
        "deferring snapshot refresh while {live_db_instances} database generation(s) remain live/draining (cap {max_live})"
    )]
    RetiredGenerationDraining {
        live_db_instances: usize,
        max_live: usize,
    },

    #[error("failed to bind HTTP listener on {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },

    #[error("HTTP server exited with I/O error: {0}")]
    Serve(#[source] std::io::Error),

    #[error("background task failed: {0}")]
    TaskJoin(String),
}

/// Immutable metadata describing the currently pinned canonical head snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadSnapshot {
    pub chain_id: u64,
    pub genesis_hash: H256,
    pub block_number: u64,
    pub block_hash: H256,
    pub state_root: H256,
    pub backend: &'static str,
    pub snapshot_generation: u64,
}

/// Outcome of a single [`ReplicaState::refresh_if_changed`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// On-disk fingerprint is unchanged; no database reopen was performed.
    Unchanged,
    /// Swapped to a newer head (`block_number > previous`).
    HeadAdvanced,
    /// Swapped at the same block height with a different canonical block hash or state root.
    SameHeightReorg,
    /// Swapped after an on-disk snapshot/metadata change at the same `(block_number, block_hash, state_root)`.
    SnapshotRefreshed,
}

/// Lightweight refresh health telemetry reported on `GET /health`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshStatus {
    pub consecutive_refresh_failures: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_refresh_error: Option<String>,
}

/// Tracks the TRUE lifetime of an opened read-only database instance.
///
/// Attached inside `ReadOnlyBackend` after its `inner` database field so this guard stays alive
/// across all cloned `Store`, `Blockchain`, and escaping `StorageReadView` handles, and decrements
/// `live_db_instances` ONLY AFTER `RocksDB::drop` / `EthrexDB::drop` has completely finished.
struct DbInstanceLifetimeGuard {
    counter: Arc<AtomicUsize>,
}

impl DbInstanceLifetimeGuard {
    /// Atomically reserves one live-database slot under `max_live` via CAS BEFORE scheduling any
    /// blocking open so concurrent or cancelled refreshes can never exceed `max_live`.
    fn try_reserve(counter: Arc<AtomicUsize>, max_live: usize) -> Result<Self, usize> {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            if current >= max_live {
                return Err(current);
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(Self { counter }),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for DbInstanceLifetimeGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStat {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileStat {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
        }
    }

    fn stat_opt(path: &Path) -> std::io::Result<Option<Self>> {
        match fs::metadata(path) {
            Ok(meta) => Ok(Some(Self::from_metadata(&meta))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// Strictly read-only change-detection fingerprint for a canonicalized datadir target.
///
/// Capturing a fingerprint NEVER creates, modifies, or locks any file inside the datadir; it only
/// performs read-only `stat()` calls plus bounded `O_RDONLY` reads (`ethrexdb.dat` dual CoW
/// superblock pages, `ethrexdb.code`, RocksDB's `CURRENT` pointer, active `MANIFEST-*` tail, and
/// sorted SST/WAL metadata) so idle polling causes zero DB reopens and zero cache churn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatadirFingerprint {
    resolved_dir: PathBuf,
    dir_stat: FileStat,
    ethrexdb_stat: Option<FileStat>,
    ethrexdb_root_pages: Option<Vec<u8>>,
    ethrexdb_code_stat: Option<FileStat>,
    ethrexdb_code_cidx_stat: Option<FileStat>,
    ethrexdb_lidx_stat: Option<FileStat>,
    ethrexdb_sflt_stat: Option<FileStat>,
    current_bytes: Option<Vec<u8>>,
    manifest_stat: Option<FileStat>,
    manifest_tail: Option<Vec<u8>>,
    rocksdb_files: Vec<(String, FileStat)>,
    chain_history_manifest_stat: Option<FileStat>,
}

impl DatadirFingerprint {
    /// Captures a read-only fingerprint of an already-canonicalized target directory `resolved_dir`.
    pub fn capture(resolved_dir: &Path) -> std::io::Result<Self> {
        let dir_meta = fs::metadata(resolved_dir)?;
        let dir_stat = FileStat::from_metadata(&dir_meta);

        let ethrexdb_path = resolved_dir.join(ETHREXDB_STATE_FILENAME);
        let ethrexdb_stat = FileStat::stat_opt(&ethrexdb_path)?;
        let ethrexdb_root_pages = if ethrexdb_stat.is_some() {
            read_prefix_readonly(&ethrexdb_path, ETHREXDB_ROOT_HEADER_BYTES)?
        } else {
            None
        };

        let ethrexdb_code_stat = FileStat::stat_opt(&resolved_dir.join(ETHREXDB_CODE_FILENAME))?;
        let ethrexdb_code_cidx_stat = FileStat::stat_opt(&resolved_dir.join("ethrexdb.code.cidx"))?;
        let ethrexdb_lidx_stat = FileStat::stat_opt(&resolved_dir.join("ethrexdb.dat.lidx"))?;
        let ethrexdb_sflt_stat = FileStat::stat_opt(&resolved_dir.join("ethrexdb.dat.sflt"))?;

        let current_path = resolved_dir.join("CURRENT");
        let current_bytes = read_prefix_readonly(&current_path, MAX_CURRENT_FILE_BYTES)?;
        let (manifest_stat, manifest_tail) = match current_bytes
            .as_deref()
            .and_then(parse_safe_single_filename)
        {
            Some(manifest_name) => {
                let manifest_path = resolved_dir.join(manifest_name);
                let stat = FileStat::stat_opt(&manifest_path)?;
                let tail = if stat.is_some() {
                    read_tail_readonly(&manifest_path, MAX_MANIFEST_TAIL_BYTES)?
                } else {
                    None
                };
                (stat, tail)
            }
            None => (None, None),
        };

        let mut rocksdb_files = Vec::new();
        for entry in fs::read_dir(resolved_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if is_tracked_rocksdb_filename(name_str) {
                let meta = fs::metadata(entry.path())?;
                rocksdb_files.push((name_str.to_owned(), FileStat::from_metadata(&meta)));
            }
        }
        rocksdb_files.sort_by(|a, b| a.0.cmp(&b.0));

        let chain_history_manifest_stat =
            FileStat::stat_opt(&resolved_dir.join("chain_history").join("manifest.bin"))?;

        Ok(Self {
            resolved_dir: resolved_dir.to_path_buf(),
            dir_stat,
            ethrexdb_stat,
            ethrexdb_root_pages,
            ethrexdb_code_stat,
            ethrexdb_code_cidx_stat,
            ethrexdb_lidx_stat,
            ethrexdb_sflt_stat,
            current_bytes,
            manifest_stat,
            manifest_tail,
            rocksdb_files,
            chain_history_manifest_stat,
        })
    }
}

fn is_tracked_rocksdb_filename(name: &str) -> bool {
    name.ends_with(".sst")
        || name.ends_with(".ldb")
        || name.ends_with(".log")
        || name.starts_with("MANIFEST-")
}

fn read_prefix_readonly(path: &Path, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>> {
    match fs::File::open(path) {
        Ok(file) => {
            let mut buf = Vec::with_capacity(max_bytes.min(ETHREXDB_ROOT_HEADER_BYTES));
            file.take(max_bytes as u64).read_to_end(&mut buf)?;
            Ok(Some(buf))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_tail_readonly(path: &Path, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>> {
    match fs::File::open(path) {
        Ok(mut file) => {
            let len = file.metadata()?.len();
            let start = len.saturating_sub(max_bytes as u64);
            file.seek(SeekFrom::Start(start))?;
            let mut buf = Vec::with_capacity((len - start) as usize);
            file.take(max_bytes as u64).read_to_end(&mut buf)?;
            Ok(Some(buf))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn parse_safe_single_filename(raw: &[u8]) -> Option<&str> {
    let trimmed = std::str::from_utf8(raw).ok()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Some(trimmed),
        _ => None,
    }
}

/// Authoritative layout classification derived from inspecting a concrete resolved datadir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedLayout {
    pub is_ethrexdb: bool,
}

impl ValidatedLayout {
    pub fn backend_label(self) -> &'static str {
        if self.is_ethrexdb {
            "ethrexdb"
        } else {
            "rocksdb"
        }
    }
}

/// Validates that `datadir` resolves to a directory containing an existing regular coordination
/// lock file (`.ethrex_datadir.lock`) and matching the requested [`StorageBackendChoice`],
/// strictly read-only before opening the database.
pub fn validate_backend_choice(
    datadir: &Path,
    backend: StorageBackendChoice,
) -> Result<ValidatedLayout, ReplicaError> {
    let resolved = fs::canonicalize(datadir).map_err(|err| ReplicaError::InvalidDatadir {
        path: datadir.to_path_buf(),
        reason: format!("cannot resolve datadir: {err}"),
    })?;
    let (layout, _) = validate_resolved_datadir(&resolved, backend)?;
    Ok(layout)
}

fn validate_resolved_datadir(
    resolved_dir: &Path,
    backend: StorageBackendChoice,
) -> Result<(ValidatedLayout, FileStat), ReplicaError> {
    let meta = fs::metadata(resolved_dir).map_err(|err| ReplicaError::InvalidDatadir {
        path: resolved_dir.to_path_buf(),
        reason: format!("cannot stat datadir: {err}"),
    })?;
    if !meta.is_dir() {
        return Err(ReplicaError::InvalidDatadir {
            path: resolved_dir.to_path_buf(),
            reason: "path is not a directory".to_string(),
        });
    }
    let dir_stat = FileStat::from_metadata(&meta);

    // Pre-validate `.ethrex_datadir.lock` exists as a regular file for crisp typed errors.
    // `Store::open_read_only_strict_with_config` re-enforces this atomically at open time with
    // `O_RDONLY` only (never `.create_new(true)`), eliminating any TOCTOU file-creation race.
    let lock_path = resolved_dir.join(DATADIR_LOCK_FILENAME);
    match fs::symlink_metadata(&lock_path) {
        Ok(lock_meta) if lock_meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(ReplicaError::InvalidDatadir {
                path: resolved_dir.to_path_buf(),
                reason: format!(
                    "{DATADIR_LOCK_FILENAME} must be a regular file, refusing non-regular/symlink lock path"
                ),
            });
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReplicaError::MissingLockFile {
                path: resolved_dir.to_path_buf(),
                lock_file: DATADIR_LOCK_FILENAME,
            });
        }
        Err(err) => {
            return Err(ReplicaError::InvalidDatadir {
                path: resolved_dir.to_path_buf(),
                reason: format!("failed to stat {DATADIR_LOCK_FILENAME}: {err}"),
            });
        }
    }

    let has_ethrexdb = resolved_dir
        .join(ETHREXDB_STATE_FILENAME)
        .try_exists()
        .map_err(|err| ReplicaError::InvalidDatadir {
            path: resolved_dir.to_path_buf(),
            reason: format!("failed to stat {ETHREXDB_STATE_FILENAME}: {err}"),
        })?;
    let has_rocksdb =
        resolved_dir
            .join("CURRENT")
            .try_exists()
            .map_err(|err| ReplicaError::InvalidDatadir {
                path: resolved_dir.to_path_buf(),
                reason: format!("failed to stat CURRENT: {err}"),
            })?;

    let mut has_any_ethrexdb_artifact = has_ethrexdb;
    if !has_ethrexdb {
        let entries = fs::read_dir(resolved_dir).map_err(|err| ReplicaError::InvalidDatadir {
            path: resolved_dir.to_path_buf(),
            reason: format!("failed to read directory entries: {err}"),
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| ReplicaError::InvalidDatadir {
                path: resolved_dir.to_path_buf(),
                reason: format!("failed to inspect directory entry: {err}"),
            })?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(is_ethrexdb_presence_filename)
            {
                has_any_ethrexdb_artifact = true;
                break;
            }
        }
    }

    match backend {
        StorageBackendChoice::Auto => {
            if !has_ethrexdb && has_any_ethrexdb_artifact {
                return Err(ReplicaError::BackendMismatch {
                    path: resolved_dir.to_path_buf(),
                    reason: format!(
                        "datadir contains incomplete EthrexDB artifacts without {ETHREXDB_STATE_FILENAME}"
                    ),
                });
            }
            if !has_ethrexdb && !has_rocksdb {
                return Err(ReplicaError::InvalidDatadir {
                    path: resolved_dir.to_path_buf(),
                    reason: format!(
                        "datadir does not contain an EthrexDB ({ETHREXDB_STATE_FILENAME}) or RocksDB (CURRENT) database"
                    ),
                });
            }
            #[cfg(not(feature = "ethrexdb"))]
            if has_ethrexdb {
                return Err(ReplicaError::BackendMismatch {
                    path: resolved_dir.to_path_buf(),
                    reason: format!(
                        "datadir contains EthrexDB state ({ETHREXDB_STATE_FILENAME}); rebuild ethrex-rpc-replica with `--features ethrexdb`"
                    ),
                });
            }
        }
        StorageBackendChoice::EthrexDb => {
            #[cfg(not(feature = "ethrexdb"))]
            {
                return Err(ReplicaError::BackendMismatch {
                    path: resolved_dir.to_path_buf(),
                    reason: "`--storage-backend ethrexdb` requires building ethrex-rpc-replica with `--features ethrexdb`".to_string(),
                });
            }
            #[cfg(feature = "ethrexdb")]
            if !has_ethrexdb {
                return Err(ReplicaError::BackendMismatch {
                    path: resolved_dir.to_path_buf(),
                    reason: format!(
                        "requested `--storage-backend ethrexdb`, but {ETHREXDB_STATE_FILENAME} does not exist"
                    ),
                });
            }
        }
        StorageBackendChoice::RocksDb => {
            if has_ethrexdb || has_any_ethrexdb_artifact {
                return Err(ReplicaError::BackendMismatch {
                    path: resolved_dir.to_path_buf(),
                    reason: "requested `--storage-backend rocksdb`, but datadir contains EthrexDB state/artifacts (use `--storage-backend ethrexdb` or `auto`)".to_string(),
                });
            }
            if !has_rocksdb {
                return Err(ReplicaError::BackendMismatch {
                    path: resolved_dir.to_path_buf(),
                    reason: "requested `--storage-backend rocksdb`, but RocksDB CURRENT file does not exist".to_string(),
                });
            }
        }
    }

    Ok((
        ValidatedLayout {
            is_ethrexdb: has_ethrexdb,
        },
        dir_stat,
    ))
}

struct OpenedSnapshot {
    snapshot: ActiveSnapshot,
    fingerprint: DatadirFingerprint,
}

#[derive(Debug, Clone, Copy)]
struct RefreshInvariants {
    expected_chain_id: u64,
    expected_genesis_hash: H256,
    current_block_number: u64,
}

fn replica_client_version() -> ClientVersion {
    ClientVersion::new(
        "ethrex-rpc-replica".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
        "replica".to_string(),
        "unknown".to_string(),
        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
        "unknown".to_string(),
    )
}

fn open_read_only_snapshot(
    configured_datadir: &Path,
    backend_choice: StorageBackendChoice,
    rpc_gas_cap: u64,
    snapshot_generation: u64,
    lifetime_guard: DbInstanceLifetimeGuard,
    invariants: Option<RefreshInvariants>,
) -> Result<OpenedSnapshot, ReplicaError> {
    // Resolve the configured path (which may be a rotating symlink) ONCE into a concrete target
    // directory and pin its `(dev, ino)` identity across validation, fingerprinting, strict
    // zero-mutation `LOCK_SH` acquisition, DB opening, and post-open verification.
    let resolved_dir =
        fs::canonicalize(configured_datadir).map_err(|err| ReplicaError::InvalidDatadir {
            path: configured_datadir.to_path_buf(),
            reason: format!("cannot resolve datadir: {err}"),
        })?;
    let (validated_layout, validated_dir_stat) =
        validate_resolved_datadir(&resolved_dir, backend_choice)?;

    let fp_before =
        DatadirFingerprint::capture(&resolved_dir).map_err(|err| ReplicaError::InvalidDatadir {
            path: resolved_dir.clone(),
            reason: format!("failed to capture read-only datadir fingerprint: {err}"),
        })?;
    if fp_before.dir_stat != validated_dir_stat {
        return Err(ReplicaError::ConcurrentModification { path: resolved_dir });
    }

    let lifetime_guard: Arc<dyn std::any::Any + Send + Sync> = Arc::new(lifetime_guard);

    // Strict zero-create open: requires `.ethrex_datadir.lock` to exist as a regular file at
    // open time, reuses that single verified lock across hybrid opening, and returns the
    // authoritative backend label directly from the opened storage branch.
    let (store, authoritative_backend) = Store::open_read_only_strict_with_config(
        &resolved_dir,
        StoreConfig::default(),
        Some(lifetime_guard),
    )
    .map_err(|err| ReplicaError::StoreOpen {
        path: resolved_dir.clone(),
        reason: err.to_string(),
    })?;

    // Enforce explicit `--storage-backend` against the authoritative backend actually mounted by
    // `Store::open_read_only_strict_with_config`, and confirm it agrees with pre-validation.
    if authoritative_backend != validated_layout.backend_label() {
        return Err(ReplicaError::ConcurrentModification { path: resolved_dir });
    }
    match backend_choice {
        StorageBackendChoice::EthrexDb if authoritative_backend != "ethrexdb" => {
            return Err(ReplicaError::BackendMismatch {
                path: resolved_dir,
                reason: format!("expected ethrexdb backend, opened {authoritative_backend}"),
            });
        }
        StorageBackendChoice::RocksDb if authoritative_backend != "rocksdb" => {
            return Err(ReplicaError::BackendMismatch {
                path: resolved_dir,
                reason: format!("expected rocksdb backend, opened {authoritative_backend}"),
            });
        }
        _ => {}
    }

    // Post-open consistency verification: confirm the concrete directory's contents and inode
    // identity did NOT change mid-open AND `configured_datadir` still resolves to the exact same
    // directory inode. On mismatch, `store` drops right here inside the blocking worker thread.
    let fp_after =
        DatadirFingerprint::capture(&resolved_dir).map_err(|err| ReplicaError::InvalidDatadir {
            path: resolved_dir.clone(),
            reason: format!("failed to re-verify read-only datadir fingerprint: {err}"),
        })?;
    if fp_after != fp_before {
        return Err(ReplicaError::ConcurrentModification { path: resolved_dir });
    }
    let current_resolved_meta = fs::canonicalize(configured_datadir)
        .and_then(|p| fs::metadata(&p))
        .map(|m| FileStat::from_metadata(&m))
        .map_err(|_| ReplicaError::ConcurrentModification {
            path: configured_datadir.to_path_buf(),
        })?;
    if current_resolved_meta != fp_before.dir_stat {
        return Err(ReplicaError::ConcurrentModification {
            path: configured_datadir.to_path_buf(),
        });
    }

    let chain_id = store.get_chain_config().chain_id;
    let genesis_hash = store
        .get_canonical_block_hash_sync(0)
        .map_err(|err| ReplicaError::StoreOpen {
            path: resolved_dir.clone(),
            reason: format!("failed to read canonical genesis hash: {err}"),
        })?
        .ok_or_else(|| ReplicaError::StoreOpen {
            path: resolved_dir.clone(),
            reason: "read-only datadir is missing canonical genesis block #0".to_string(),
        })?;

    // Verify complete genesis block (header + body) exists and matches `genesis_hash` so
    // `eth_config` and genesis RPC lookups can never panic on an incomplete snapshot.
    let genesis_block = store
        .get_block_by_hash_sync(genesis_hash)
        .map_err(|err| ReplicaError::StoreOpen {
            path: resolved_dir.clone(),
            reason: format!("failed to load canonical genesis block #0: {err}"),
        })?
        .ok_or_else(|| ReplicaError::StoreOpen {
            path: resolved_dir.clone(),
            reason: format!(
                "read-only datadir is missing genesis block body/header for {genesis_hash:#x}"
            ),
        })?;
    let computed_genesis_hash = genesis_block.header.compute_block_hash(&NativeCrypto);
    if genesis_block.header.number != 0 || computed_genesis_hash != genesis_hash {
        return Err(ReplicaError::StoreOpen {
            path: resolved_dir,
            reason: format!(
                "genesis header mismatch: canonical hash {genesis_hash:#x} != computed {computed_genesis_hash:#x} (number={})",
                genesis_block.header.number
            ),
        });
    }

    let latest_header = store.get_latest_block_header();
    let head_number = latest_header.number;

    // Validate refresh invariants INSIDE the blocking worker so any rejected `Store` (and its
    // RocksDB/EthrexDB handles) is destroyed off the async Tokio runtime.
    if let Some(inv) = invariants {
        if chain_id != inv.expected_chain_id {
            return Err(ReplicaError::ChainIdMismatch {
                expected: inv.expected_chain_id,
                found: chain_id,
            });
        }
        if genesis_hash != inv.expected_genesis_hash {
            return Err(ReplicaError::GenesisMismatch {
                expected: inv.expected_genesis_hash,
                found: genesis_hash,
            });
        }
        if head_number < inv.current_block_number {
            return Err(ReplicaError::HeadRollback {
                current: inv.current_block_number,
                candidate: head_number,
            });
        }
    }

    let head = HeadSnapshot {
        chain_id,
        genesis_hash,
        block_number: head_number,
        block_hash: latest_header.hash(),
        state_root: latest_header.state_root,
        backend: authoritative_backend,
        snapshot_generation,
    };

    let blockchain = Arc::new(Blockchain::new(
        store.clone(),
        BlockchainOptions {
            max_mempool_size: 0,
            precompute_witnesses: false,
            mempool_prewarm_enabled: false,
            ..Default::default()
        },
    ));
    // Mark the read-only replica's Blockchain view as synced so missing historical state returns
    // EIP-4444 (`PrunedHistoryUnavailable`, code 4444) consistently with `eth_syncing: false`
    // rather than misreporting "the node is syncing" (-32603).
    blockchain.set_synced();

    let context = RpcApiContext {
        storage: store,
        blockchain,
        active_filters: ActiveFilters::default(),
        syncer: None,
        peer_handler: None,
        node_data: NodeData::read_only(replica_client_version()),
        gas_tip_estimator: Arc::new(TokioMutex::new(GasTipEstimator::new())),
        log_filter_handler: None,
        gas_ceil: 0,
        rpc_gas_cap,
        block_worker_channel: BlockWorkerChannel::closed_read_only(),
        ws: None,
        allowed_namespaces: Arc::new(replica_allowed_namespaces()),
        log_query_limits: LogQueryLimits::default(),
        result_cache: Arc::new(RpcResultCache::default()),
        quotes: Default::default(),
        mip16: None,
    };

    Ok(OpenedSnapshot {
        snapshot: ActiveSnapshot::new(context, head),
        fingerprint: fp_before,
    })
}

struct ActiveSnapshotInner {
    context: RpcApiContext,
    head: HeadSnapshot,
}

/// Atomically swapped pair of read-only RPC context and canonical head metadata whose destructor
/// offloads DB teardown onto Tokio's blocking pool whenever dropped on a multi-threaded Tokio
/// runtime (the standalone `ethrex-rpc-replica` binary always uses a multi-threaded runtime; on a
/// current-thread runtime or OS thread, teardown runs inline).
pub struct ActiveSnapshot {
    inner: Option<ActiveSnapshotInner>,
}

impl ActiveSnapshot {
    fn new(context: RpcApiContext, head: HeadSnapshot) -> Self {
        Self {
            inner: Some(ActiveSnapshotInner { context, head }),
        }
    }

    /// Borrow the pinned read-only [`RpcApiContext`].
    #[inline]
    pub fn context(&self) -> &RpcApiContext {
        &self
            .inner
            .as_ref()
            .expect("ActiveSnapshot inner is present until Drop")
            .context
    }

    /// Borrow the pinned canonical [`HeadSnapshot`] metadata.
    #[inline]
    pub fn head(&self) -> &HeadSnapshot {
        &self
            .inner
            .as_ref()
            .expect("ActiveSnapshot inner is present until Drop")
            .head
    }
}

impl Drop for ActiveSnapshot {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        let already_offloaded = IN_OFFLOADED_DROP.with(Cell::get);
        if !already_offloaded
            && let Ok(handle) = tokio::runtime::Handle::try_current()
            && matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            )
        {
            drop(handle.spawn_blocking(move || {
                IN_OFFLOADED_DROP.with(|flag| flag.set(true));
                let _reset = OffloadedDropFlagReset;
                drop(inner);
            }));
        } else {
            drop(inner);
        }
    }
}

/// Shared hot-swappable read-only replica state.
///
/// Incoming HTTP requests load the active `Arc<ActiveSnapshot>` wait-free via
/// [`ArcSwap::load_full`] without taking any lock or blocking on background head refreshes.
pub struct ReplicaState {
    config: ReplicaConfig,
    initial_chain_id: u64,
    initial_genesis_hash: H256,
    live_db_instances: Arc<AtomicUsize>,
    active: ArcSwap<ActiveSnapshot>,
    refresh_guard: TokioMutex<DatadirFingerprint>,
    refresh_status: StdMutex<RefreshStatus>,
}

impl ReplicaState {
    /// Opens the initial strictly read-only snapshot from `config.datadir`.
    pub fn open_initial(config: ReplicaConfig) -> Result<Self, ReplicaError> {
        let live_db_instances = Arc::new(AtomicUsize::new(0));
        let lifetime_guard = DbInstanceLifetimeGuard::try_reserve(
            Arc::clone(&live_db_instances),
            MAX_LIVE_DB_INSTANCES,
        )
        .map_err(|live| ReplicaError::RetiredGenerationDraining {
            live_db_instances: live,
            max_live: MAX_LIVE_DB_INSTANCES,
        })?;
        let opened = open_read_only_snapshot(
            &config.datadir,
            config.storage_backend,
            config.rpc_gas_cap,
            1,
            lifetime_guard,
            None,
        )?;
        let initial_chain_id = opened.snapshot.head().chain_id;
        let initial_genesis_hash = opened.snapshot.head().genesis_hash;
        Ok(Self {
            config,
            initial_chain_id,
            initial_genesis_hash,
            live_db_instances,
            active: ArcSwap::from_pointee(opened.snapshot),
            refresh_guard: TokioMutex::new(opened.fingerprint),
            refresh_status: StdMutex::new(RefreshStatus::default()),
        })
    }

    /// Wait-free snapshot load for serving an incoming HTTP request.
    #[inline]
    pub fn load_active(&self) -> Arc<ActiveSnapshot> {
        self.active.load_full()
    }

    /// Returns the currently pinned canonical head metadata.
    #[inline]
    pub fn head_snapshot(&self) -> HeadSnapshot {
        self.active.load().head().clone()
    }

    /// Returns the true count of currently open/tearing-down read-only database instances
    /// (including active, retired, and any escaping `Store`/`StorageReadView` handles).
    #[inline]
    pub fn live_database_instances(&self) -> usize {
        self.live_db_instances.load(Ordering::Acquire)
    }

    /// Returns the current refresh health status for `GET /health`.
    #[inline]
    pub fn refresh_status(&self) -> RefreshStatus {
        self.refresh_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Configured periodic refresh interval (`Duration::ZERO` disables polling).
    #[inline]
    pub fn refresh_interval(&self) -> std::time::Duration {
        self.config.refresh_interval
    }

    /// Configured datadir path.
    #[inline]
    pub fn datadir(&self) -> &Path {
        &self.config.datadir
    }

    /// Polls the shared datadir read-only and atomically swaps in a freshly opened snapshot if the
    /// resolved target directory or on-disk fingerprint has changed.
    ///
    /// - Enforces identical `chain_id`, identical `genesis_hash`, complete genesis block, and
    ///   non-decreasing `block_number` (allowing forward progression and same-height reorgs while
    ///   rejecting rollbacks to older block heights).
    /// - Bounds simultaneously live open database instances (`MAX_LIVE_DB_INSTANCES = 2`) tracked
    ///   strictly until underlying `ReadOnlyBackend` teardown completes across all escaping handles.
    /// - Destroys rejected and retired `Store` instances strictly off Tokio async workers.
    pub async fn refresh_if_changed(&self) -> Result<RefreshOutcome, ReplicaError> {
        let result = self.refresh_if_changed_inner().await;
        let mut status = self
            .refresh_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match &result {
            Ok(_) => {
                status.consecutive_refresh_failures = 0;
                status.last_refresh_error = None;
            }
            Err(err) => {
                status.consecutive_refresh_failures =
                    status.consecutive_refresh_failures.saturating_add(1);
                status.last_refresh_error = Some(err.to_string());
            }
        }
        result
    }

    async fn refresh_if_changed_inner(&self) -> Result<RefreshOutcome, ReplicaError> {
        let mut last_fp = self.refresh_guard.lock().await;

        let configured_datadir = self.config.datadir.clone();
        let current_fp = tokio::task::spawn_blocking(move || {
            let resolved = fs::canonicalize(&configured_datadir)?;
            DatadirFingerprint::capture(&resolved)
        })
        .await
        .map_err(|err| ReplicaError::TaskJoin(err.to_string()))?
        .map_err(|err| ReplicaError::InvalidDatadir {
            path: self.config.datadir.clone(),
            reason: format!("failed to capture read-only datadir fingerprint: {err}"),
        })?;

        if current_fp == *last_fp {
            return Ok(RefreshOutcome::Unchanged);
        }

        // Atomically reserve a live-database slot BEFORE scheduling `spawn_blocking`, then
        // transfer ownership into the blocking closure -> `ReadOnlyBackend`. Even if this async
        // refresh future is cancelled mid-open, the slot stays reserved until the blocking open
        // (and any resulting `Store`) finishes teardown, strictly enforcing `MAX_LIVE_DB_INSTANCES`.
        let lifetime_guard = DbInstanceLifetimeGuard::try_reserve(
            Arc::clone(&self.live_db_instances),
            MAX_LIVE_DB_INSTANCES,
        )
        .map_err(|live_now| ReplicaError::RetiredGenerationDraining {
            live_db_instances: live_now,
            max_live: MAX_LIVE_DB_INSTANCES,
        })?;

        let current_head = self.active.load().head().clone();
        let next_gen = current_head.snapshot_generation.saturating_add(1);
        let invariants = RefreshInvariants {
            expected_chain_id: self.initial_chain_id,
            expected_genesis_hash: self.initial_genesis_hash,
            current_block_number: current_head.block_number,
        };
        let datadir = self.config.datadir.clone();
        let backend_choice = self.config.storage_backend;
        let rpc_gas_cap = self.config.rpc_gas_cap;

        let opened = tokio::task::spawn_blocking(move || {
            open_read_only_snapshot(
                &datadir,
                backend_choice,
                rpc_gas_cap,
                next_gen,
                lifetime_guard,
                Some(invariants),
            )
        })
        .await
        .map_err(|err| ReplicaError::TaskJoin(err.to_string()))??;

        let new_head = opened.snapshot.head();
        let outcome = if new_head.block_number > current_head.block_number {
            RefreshOutcome::HeadAdvanced
        } else if new_head.block_hash != current_head.block_hash
            || new_head.state_root != current_head.state_root
        {
            RefreshOutcome::SameHeightReorg
        } else {
            RefreshOutcome::SnapshotRefreshed
        };

        let prev_snapshot = self.active.swap(Arc::new(opened.snapshot));
        *last_fp = opened.fingerprint;
        // `ActiveSnapshot::drop` guarantees off-worker teardown if this was the final reference.
        drop(prev_snapshot);

        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn touch_lock_file(dir: &Path) {
        fs::write(dir.join(DATADIR_LOCK_FILENAME), b"").expect("create test lock file");
    }

    #[test]
    fn parse_safe_single_filename_rejects_traversal_and_empty() {
        assert_eq!(
            parse_safe_single_filename(b"MANIFEST-000042\n"),
            Some("MANIFEST-000042")
        );
        assert_eq!(parse_safe_single_filename(b""), None);
        assert_eq!(parse_safe_single_filename(b"   \n"), None);
        assert_eq!(parse_safe_single_filename(b"../MANIFEST-000001\n"), None);
        assert_eq!(parse_safe_single_filename(b"sub/MANIFEST-000001\n"), None);
        assert_eq!(parse_safe_single_filename(b"/etc/passwd\n"), None);
    }

    #[test]
    fn validate_backend_choice_rejects_missing_lock_file_without_creating_it() {
        let dir = TempDir::new().expect("create tempdir");
        fs::write(dir.path().join("CURRENT"), b"MANIFEST-000001\n").expect("write CURRENT");

        let err = validate_backend_choice(dir.path(), StorageBackendChoice::Auto)
            .expect_err("missing .ethrex_datadir.lock must fail closed");
        assert!(matches!(err, ReplicaError::MissingLockFile { .. }));
        assert!(
            !dir.path().join(DATADIR_LOCK_FILENAME).exists(),
            "strict read-only validation must never create .ethrex_datadir.lock"
        );
    }

    #[test]
    fn validate_backend_choice_enforces_strict_layout_contract() {
        let missing = PathBuf::from("/tmp/ethrex-rpc-replica-does-not-exist-test-dir");
        assert!(matches!(
            validate_backend_choice(&missing, StorageBackendChoice::Auto),
            Err(ReplicaError::InvalidDatadir { .. })
        ));

        let empty = TempDir::new().expect("create tempdir");
        touch_lock_file(empty.path());
        assert!(matches!(
            validate_backend_choice(empty.path(), StorageBackendChoice::Auto),
            Err(ReplicaError::InvalidDatadir { .. })
        ));

        // Plain RocksDB datadir
        let rocks = TempDir::new().expect("create rocks tempdir");
        touch_lock_file(rocks.path());
        fs::write(rocks.path().join("CURRENT"), b"MANIFEST-000001\n").expect("write CURRENT");
        assert_eq!(
            validate_backend_choice(rocks.path(), StorageBackendChoice::Auto)
                .expect("auto accepts"),
            ValidatedLayout { is_ethrexdb: false }
        );
        assert_eq!(
            validate_backend_choice(rocks.path(), StorageBackendChoice::RocksDb)
                .expect("rocksdb accepts"),
            ValidatedLayout { is_ethrexdb: false }
        );
        assert!(matches!(
            validate_backend_choice(rocks.path(), StorageBackendChoice::EthrexDb),
            Err(ReplicaError::BackendMismatch { .. })
        ));

        // EthrexDB hybrid datadir (both ethrexdb.dat and RocksDB CURRENT)
        let hybrid = TempDir::new().expect("create hybrid tempdir");
        touch_lock_file(hybrid.path());
        fs::write(hybrid.path().join(ETHREXDB_STATE_FILENAME), b"stub").expect("write dat");
        fs::write(hybrid.path().join("CURRENT"), b"MANIFEST-000001\n").expect("write CURRENT");
        // Must NEVER allow mounting an EthrexDB hybrid datadir as plain RocksDB!
        assert!(matches!(
            validate_backend_choice(hybrid.path(), StorageBackendChoice::RocksDb),
            Err(ReplicaError::BackendMismatch { .. })
        ));
        #[cfg(feature = "ethrexdb")]
        {
            assert_eq!(
                validate_backend_choice(hybrid.path(), StorageBackendChoice::Auto)
                    .expect("auto accepts hybrid under ethrexdb feature"),
                ValidatedLayout { is_ethrexdb: true }
            );
            assert_eq!(
                validate_backend_choice(hybrid.path(), StorageBackendChoice::EthrexDb)
                    .expect("ethrexdb accepts hybrid under ethrexdb feature"),
                ValidatedLayout { is_ethrexdb: true }
            );
        }
        #[cfg(not(feature = "ethrexdb"))]
        {
            assert!(matches!(
                validate_backend_choice(hybrid.path(), StorageBackendChoice::Auto),
                Err(ReplicaError::BackendMismatch { .. })
            ));
            assert!(matches!(
                validate_backend_choice(hybrid.path(), StorageBackendChoice::EthrexDb),
                Err(ReplicaError::BackendMismatch { .. })
            ));
        }

        // Incomplete EthrexDB artifacts without ethrexdb.dat
        let partial = TempDir::new().expect("create partial tempdir");
        touch_lock_file(partial.path());
        fs::write(partial.path().join("CURRENT"), b"MANIFEST-000001\n").expect("write CURRENT");
        fs::write(partial.path().join("ethrexdb.pivot_manifest"), b"tmp")
            .expect("write pivot manifest");
        assert!(matches!(
            validate_backend_choice(partial.path(), StorageBackendChoice::Auto),
            Err(ReplicaError::BackendMismatch { .. })
        ));
        assert!(matches!(
            validate_backend_choice(partial.path(), StorageBackendChoice::RocksDb),
            Err(ReplicaError::BackendMismatch { .. })
        ));
    }

    #[test]
    fn fingerprint_detects_same_timestamp_superblock_codeslab_and_rocksdb_changes() {
        let dir = TempDir::new().expect("create tempdir");
        let resolved = fs::canonicalize(dir.path()).expect("canonicalize tempdir");
        let dat = resolved.join(ETHREXDB_STATE_FILENAME);
        let code = resolved.join(ETHREXDB_CODE_FILENAME);
        let current = resolved.join("CURRENT");
        let manifest = resolved.join("MANIFEST-000001");
        let sst = resolved.join("000005.sst");

        fs::write(&dat, vec![0xAAu8; ETHREXDB_ROOT_HEADER_BYTES]).expect("write dat");
        fs::write(&code, b"code-v1").expect("write ethrexdb.code");
        fs::write(&current, b"MANIFEST-000001\n").expect("write CURRENT");
        fs::write(&manifest, b"m1-payload").expect("write manifest");
        fs::write(&sst, b"sst-1").expect("write sst");

        let orig_dat_mtime = fs::metadata(&dat).unwrap().modified().unwrap();
        let orig_manifest_mtime = fs::metadata(&manifest).unwrap().modified().unwrap();

        let fp1 = DatadirFingerprint::capture(&resolved).expect("capture fp1");
        let fp2 = DatadirFingerprint::capture(&resolved).expect("capture fp2");
        assert_eq!(
            fp1, fp2,
            "identical directory must produce identical fingerprint"
        );

        // In-place same-length overwrite of superblock bytes WITH IDENTICAL RESTORED MTIME!
        let mut updated = vec![0xAAu8; ETHREXDB_ROOT_HEADER_BYTES];
        updated[64] = 0xBB;
        {
            let mut f = fs::OpenOptions::new().write(true).open(&dat).unwrap();
            use std::io::Write;
            f.write_all(&updated).unwrap();
            f.set_modified(orig_dat_mtime).unwrap();
        }
        let fp3 = DatadirFingerprint::capture(&resolved).expect("capture fp3");
        assert_ne!(
            fp2, fp3,
            "superblock root-page update must change fingerprint even with identical size & mtime"
        );

        // Same-size, same-mtime overwrite of active RocksDB manifest tail!
        {
            let mut f = fs::OpenOptions::new().write(true).open(&manifest).unwrap();
            use std::io::Write;
            f.write_all(b"m2-payload").unwrap();
            f.set_modified(orig_manifest_mtime).unwrap();
        }
        let fp4 = DatadirFingerprint::capture(&resolved).expect("capture fp4");
        assert_ne!(
            fp3, fp4,
            "manifest content change must change fingerprint even with identical size & mtime"
        );

        // New SST file added
        fs::write(resolved.join("000006.sst"), b"sst-2").expect("write sst 2");
        let fp5 = DatadirFingerprint::capture(&resolved).expect("capture fp5");
        assert_ne!(fp4, fp5, "new RocksDB SST file must change fingerprint");

        // Managed CodeSlab (`ethrexdb.code`) growth
        fs::write(&code, b"code-v1-extended").expect("extend ethrexdb.code");
        let fp6 = DatadirFingerprint::capture(&resolved).expect("capture fp6");
        assert_ne!(fp5, fp6, "ethrexdb.code update must change fingerprint");
    }
}
