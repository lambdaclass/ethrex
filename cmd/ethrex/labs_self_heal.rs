//! Zero-SSH operational self-healing helpers for opt-in EthrexDB deployments (e.g. Eth PandaOps
//! Labs where operators have no SSH access and recover solely by pushing a new Docker image
//! against a persistent `/data` volume).
//!
//! All destructive reset behaviors are **strictly opt-in** via explicit environment variables and
//! require holding an OS-enforced, lifetime-scoped [`DatadirLock`] on the datadir:
//! - `ETHREX_AUTO_RESET_ON_MISMATCH=1`: wipe DB state files (preserving `jwt.hex`, `nodekey`,
//!   `node_config.json`, `.ethrex_datadir.lock`, etc.) and start a clean fresh Snap Sync when the
//!   requested storage backend (`--storage-backend` / `ETHREX_STORAGE_BACKEND`) or
//!   `ETHREX_DATA_EPOCH` changes.
//! - `ETHREX_AUTO_RESET_ON_CORRUPT=1`: automatically wipe DB state files ONLY on explicitly
//!   classified database/EthrexDB corruption errors OR after `ETHREX_MAX_BOOT_FAILURES` (default
//!   `3`) consecutive post-validation boot crashes recorded in `ethrex_boot_failures.json`
//!   (cleared once healthy for 60s, on the first committed canonical FCU, or on graceful
//!   shutdown). Protected errors (newer-schema downgrade, wrong network, concurrent DB lock,
//!   config/env errors, permission/disk-full errors) NEVER increment the counter and NEVER wipe
//!   the database.

use ethrex_storage::error::StoreError;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::{error, info, warn};

pub const STORAGE_META_FILENAME: &str = "ethrex_storage_meta.json";
pub const BOOT_FAILURES_FILENAME: &str = "ethrex_boot_failures.json";
pub const DATADIR_LOCK_FILENAME: &str = ".ethrex_datadir.lock";
pub const DEFAULT_MAX_BOOT_FAILURES: u32 = 3;

/// Lifetime-scoped exclusive OS lock on `<datadir>/.ethrex_datadir.lock`.
///
/// Must be acquired before any destructive datadir recovery operation and held for the entire
/// lifetime of the node so an overlapping startup on the same datadir can never treat lock
/// contention as corruption or delete files underneath a live process.
#[derive(Debug)]
pub struct DatadirLock {
    datadir: PathBuf,
    _file: File,
}

impl DatadirLock {
    pub fn try_acquire(datadir: &Path) -> Result<Self, StoreError> {
        fs::create_dir_all(datadir).map_err(|e| {
            StoreError::Custom(format!(
                "failed to create datadir {} before acquiring lock: {e}",
                datadir.display()
            ))
        })?;
        let lock_path = datadir.join(DATADIR_LOCK_FILENAME);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed to open datadir lock {}: {e}",
                    lock_path.display()
                ))
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                datadir: datadir.to_path_buf(),
                _file: file,
            }),
            Err(fs::TryLockError::WouldBlock) => Err(StoreError::Custom(format!(
                "datadir {} is already exclusively locked by another running ethrex process",
                datadir.display()
            ))),
            Err(fs::TryLockError::Error(e)) => Err(StoreError::Custom(format!(
                "failed to lock datadir {}: {e}",
                lock_path.display()
            ))),
        }
    }

    pub fn datadir(&self) -> &Path {
        &self.datadir
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageDatadirMeta {
    pub backend: String,
    #[serde(default)]
    pub data_epoch: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootFailureState {
    pub consecutive_failures: u32,
    pub last_failure_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatadirPrepareOutcome {
    Ready,
    Reset { reason: String },
}

fn env_flag_enabled(var: &str) -> bool {
    std::env::var(var)
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
}

pub fn auto_reset_on_mismatch_enabled() -> bool {
    env_flag_enabled("ETHREX_AUTO_RESET_ON_MISMATCH")
}

pub fn auto_reset_on_corrupt_enabled() -> bool {
    env_flag_enabled("ETHREX_AUTO_RESET_ON_CORRUPT")
}

pub fn max_boot_failures_from_env() -> u32 {
    std::env::var("ETHREX_MAX_BOOT_FAILURES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_MAX_BOOT_FAILURES)
}

pub fn requested_data_epoch_from_env() -> Option<String> {
    std::env::var("ETHREX_DATA_EPOCH")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn normalize_storage_backend_name(raw: Option<&str>) -> Result<&'static str, StoreError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok("rocksdb"),
        Some(v) if v.eq_ignore_ascii_case("rocksdb") => Ok("rocksdb"),
        Some(v) if v.eq_ignore_ascii_case("ethrexdb") => Ok("ethrexdb"),
        Some(other) => Err(StoreError::Custom(format!(
            "unknown storage backend '{other}'; expected 'rocksdb' or 'ethrexdb'"
        ))),
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("json.tmp.{}.{nanos}", std::process::id()));
    let mut file = File::create(&tmp)?;
    io::Write::write_all(&mut file, &bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read_storage_meta_checked(datadir: &Path) -> Result<Option<StorageDatadirMeta>, StoreError> {
    let path = datadir.join(STORAGE_META_FILENAME);
    match fs::read(&path) {
        Ok(raw) => serde_json::from_slice(&raw).map(Some).map_err(|e| {
            StoreError::Custom(format!(
                "failed to parse storage metadata {}: {e} (refusing automatic mismatch reset)",
                path.display()
            ))
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(StoreError::Custom(format!(
            "failed to read storage metadata {}: {e} (refusing automatic mismatch reset)",
            path.display()
        ))),
    }
}

pub fn read_storage_meta(datadir: &Path) -> Option<StorageDatadirMeta> {
    read_storage_meta_checked(datadir).ok().flatten()
}

pub fn write_storage_meta(datadir: &Path, meta: &StorageDatadirMeta) -> Result<(), StoreError> {
    atomic_write_json(&datadir.join(STORAGE_META_FILENAME), meta).map_err(|e| {
        StoreError::Custom(format!(
            "failed to write {}: {e}",
            datadir.join(STORAGE_META_FILENAME).display()
        ))
    })
}

pub fn read_boot_failure_state(datadir: &Path) -> BootFailureState {
    fs::read(datadir.join(BOOT_FAILURES_FILENAME))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

pub fn clear_boot_failures(datadir: &Path) {
    let path = datadir.join(BOOT_FAILURES_FILENAME);
    if path.exists()
        && let Err(err) = fs::remove_file(&path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            error = %err,
            "Failed to clear boot failure counter"
        );
    }
}

/// Restores a previously snapshotted [`BootFailureState`] (or removes the file if prior count
/// was 0) when a controlled configuration/listener or protected operational error aborts startup
/// after the store opened, so operator config mistakes or transient ENOSPC/lock failures never
/// accumulate toward a destructive crash-loop reset.
///
/// Falls back to an in-place overwrite when atomic temp-file creation fails (e.g. under ENOSPC
/// where allocating a fresh temp file fails but rewriting the existing file succeeds).
pub fn restore_boot_failure_state(lock: &DatadirLock, prior: &BootFailureState) {
    let datadir = lock.datadir();
    let path = datadir.join(BOOT_FAILURES_FILENAME);
    if prior.consecutive_failures == 0 {
        clear_boot_failures(datadir);
    } else if let Err(atomic_err) = atomic_write_json(&path, prior) {
        let in_place_res = serde_json::to_vec_pretty(prior)
            .map_err(io::Error::other)
            .and_then(|bytes| {
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&path)?;
                io::Write::write_all(&mut f, &bytes)?;
                f.sync_all()
            });
        if let Err(in_place_err) = in_place_res {
            error!(
                datadir = %datadir.display(),
                atomic_error = %atomic_err,
                in_place_error = %in_place_err,
                "Failed to restore prior boot failure counter after protected startup error"
            );
        }
    }
}

fn path_exists_checked(path: &Path) -> Result<bool, StoreError> {
    path.try_exists().map_err(|e| {
        StoreError::Custom(format!(
            "failed to stat {} during backend detection: {e} (refusing automatic mismatch reset)",
            path.display()
        ))
    })
}

/// Infers the active storage backend and data epoch present in `datadir`.
/// Disk reality (EthrexDB state/manifest/staging files) takes precedence over stale metadata files.
/// Propagates directory-enumeration, stat, and metadata read/parse errors so transient filesystem
/// or metadata failures can NEVER be mistaken for a backend/epoch mismatch and trigger a wipe.
pub fn detect_existing_datadir_state(
    datadir: &Path,
) -> Result<(Option<String>, Option<String>, bool), StoreError> {
    let meta = read_storage_meta_checked(datadir)?;
    let meta_present = meta.is_some();
    let has_ethrexdb_files = match fs::read_dir(datadir) {
        Ok(entries) => {
            let mut found = false;
            for entry in entries {
                let entry = entry.map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to enumerate entry in {} during backend detection: {e} (refusing automatic mismatch reset)",
                        datadir.display()
                    ))
                })?;
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(ethrex_storage::is_ethrexdb_presence_filename)
                {
                    found = true;
                    break;
                }
            }
            found
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to read datadir {} during backend detection: {e} (refusing automatic mismatch reset)",
                datadir.display()
            )));
        }
    };
    let has_rocksdb_files = path_exists_checked(&datadir.join("CURRENT"))?
        || path_exists_checked(&datadir.join("metadata.json"))?
        || path_exists_checked(&datadir.join("store_metadata.json"))?;

    let backend = if has_ethrexdb_files {
        Some("ethrexdb".to_string())
    } else if has_rocksdb_files {
        Some(
            meta.as_ref()
                .map(|m| m.backend.clone())
                .unwrap_or_else(|| "rocksdb".to_string()),
        )
    } else {
        meta.as_ref().map(|m| m.backend.clone())
    };
    let epoch = meta.and_then(|m| m.data_epoch);
    Ok((backend, epoch, meta_present))
}

fn is_wipeable_db_file(name: &str) -> bool {
    if name == DATADIR_LOCK_FILENAME {
        return false;
    }
    ethrex_storage::is_ethrexdb_artifact_filename(name)
        || matches!(
            name,
            "metadata.json"
                | "store_metadata.json"
                | STORAGE_META_FILENAME
                | BOOT_FAILURES_FILENAME
                | "CURRENT"
                | "IDENTITY"
                | "LOCK"
                | "LOG"
                | "warm_start_keys.bin"
        )
        || matches!(
            name,
            "rollup_store" | "rollup_store-wal" | "rollup_store-shm" | "rollup_store-journal"
        )
        || name
            .strip_prefix("MANIFEST-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || name
            .strip_prefix("OPTIONS-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || name.starts_with("LOG.old.")
        || name.ends_with(".sst")
        // RocksDB WAL segments are strictly numeric (`<digits>.log`); never delete application
        // log files such as `ethrex_YYYY-MM-DD.log` if log output shares the datadir.
        || name
            .strip_suffix(".log")
            .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
        || name.ends_with(".blob")
        || name.ends_with(".dbtmp")
        || name.ends_with(".ldb")
}

fn is_wipeable_db_dir(name: &str) -> bool {
    matches!(
        name,
        "snap1_flat_staging"
            | "snap_code_hashes"
            | "account_state_snapshots"
            | "account_storages_snapshots"
            | "bytecode_hashes_snapshots"
            | "state_trie_leaves_snapshots"
            | "temp_acc_dir"
            | "temp_storage_dir"
            | "rollup_store"
    ) || name.starts_with("checkpoint_batch_")
}

/// Removes ONLY database, EthrexDB, and snap-sync state artifacts inside `lock.datadir()`,
/// strictly preserving node identity, secrets (`jwt.hex`, `nodekey`, `node_config.json`), and
/// the active `.ethrex_datadir.lock`.
///
/// Requires `&DatadirLock` so callers must prove exclusive OS ownership of the datadir before
/// deleting any file.
pub fn wipe_db_state_preserving_identity(lock: &DatadirLock) -> io::Result<()> {
    let datadir = lock.datadir();
    if !datadir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(datadir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if is_wipeable_db_dir(&name) {
                fs::remove_dir_all(&path)?;
            }
        } else if is_wipeable_db_file(&name)
            && let Err(err) = fs::remove_file(&path)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err);
        }
    }
    Ok(())
}

/// Validates (and optionally resets) `lock.datadir()` for the requested `(backend, data_epoch)`.
///
/// Never wipes `datadir` if the requested backend is unavailable in this binary build (e.g.
/// requesting `ethrexdb` without `--features ethrexdb`).
pub fn prepare_datadir_for_backend_and_epoch(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    auto_reset_on_mismatch: bool,
) -> Result<DatadirPrepareOutcome, StoreError> {
    let datadir = lock.datadir();
    let requested_backend = normalize_storage_backend_name(Some(requested_backend))?;
    if requested_backend == "ethrexdb" && !cfg!(feature = "ethrexdb") {
        return Err(StoreError::Custom(
            "storage backend 'ethrexdb' requested, but this ethrex binary was compiled without the `ethrexdb` Cargo feature"
                .to_string(),
        ));
    }

    let (existing_backend, existing_epoch, meta_present) = detect_existing_datadir_state(datadir)?;
    let backend_mismatch = existing_backend
        .as_deref()
        .is_some_and(|existing| existing != requested_backend);
    let epoch_mismatch = existing_backend.is_some() && existing_epoch.as_deref() != requested_epoch;

    if backend_mismatch || epoch_mismatch {
        let reason = if backend_mismatch && epoch_mismatch {
            format!(
                "backend changed ({:?} -> {requested_backend}) and ETHREX_DATA_EPOCH changed ({:?} -> {:?})",
                existing_backend, existing_epoch, requested_epoch
            )
        } else if backend_mismatch {
            format!(
                "storage backend changed ({:?} -> {requested_backend})",
                existing_backend
            )
        } else {
            format!(
                "ETHREX_DATA_EPOCH changed ({:?} -> {:?})",
                existing_epoch, requested_epoch
            )
        };

        if auto_reset_on_mismatch {
            warn!(
                datadir = %datadir.display(),
                %reason,
                "ETHREX_AUTO_RESET_ON_MISMATCH=1: wiping DB state files (preserving node identity/JWT) for clean fresh Snap Sync"
            );
            wipe_db_state_preserving_identity(lock).map_err(|e| {
                StoreError::Custom(format!(
                    "failed to wipe datadir {} during auto-reset: {e}",
                    datadir.display()
                ))
            })?;
            write_storage_meta(
                datadir,
                &StorageDatadirMeta {
                    backend: requested_backend.to_string(),
                    data_epoch: requested_epoch.map(str::to_string),
                },
            )?;
            return Ok(DatadirPrepareOutcome::Reset { reason });
        }

        return Err(StoreError::Custom(format!(
            "datadir {} mismatch ({reason}); refusing to open with mismatched state (set ETHREX_AUTO_RESET_ON_MISMATCH=1 to auto-wipe and resync)",
            datadir.display()
        )));
    }

    if existing_backend.is_none() || !meta_present {
        write_storage_meta(
            datadir,
            &StorageDatadirMeta {
                backend: requested_backend.to_string(),
                data_epoch: requested_epoch.map(str::to_string),
            },
        )?;
    }

    Ok(DatadirPrepareOutcome::Ready)
}

/// Checks whether previously recorded post-validation boot failures have reached `max_failures`.
///
/// MUST only be called **after** the store has been opened and validated (schema version and
/// chain config matched) so repeated downgrade or wrong-network startups can never trip the
/// circuit breaker. Because it checks *prior* failed boots before recording the current boot,
/// even `ETHREX_MAX_BOOT_FAILURES=1` never wipes on a clean first startup.
pub fn crash_loop_threshold_reached(
    datadir: &Path,
    auto_reset_on_corrupt: bool,
    max_failures: u32,
) -> Option<(u32, u32)> {
    if !auto_reset_on_corrupt {
        return None;
    }
    let threshold = max_failures.max(1);
    let prior_failures = read_boot_failure_state(datadir).consecutive_failures;
    (prior_failures >= threshold).then_some((prior_failures, threshold))
}

/// Executes the crash-loop circuit breaker reset after the caller has dropped its open `Store`
/// handle (while still holding `&DatadirLock`), wiping DB state files, preserving identity, and
/// resetting the failure counter to 0.
pub fn execute_crash_loop_reset(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    prior_failures: u32,
    threshold: u32,
) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    error!(
        datadir = %datadir.display(),
        consecutive_failures = prior_failures,
        threshold,
        "CRASH-LOOP CIRCUIT BREAKER TRIGGERED (ETHREX_AUTO_RESET_ON_CORRUPT=1): wiping DB state files (preserving node identity/JWT) to recover via fresh Snap Sync"
    );
    wipe_db_state_preserving_identity(lock).map_err(|e| {
        StoreError::Custom(format!(
            "failed to wipe datadir {} on crash-loop auto-reset: {e}",
            datadir.display()
        ))
    })?;
    write_storage_meta(
        datadir,
        &StorageDatadirMeta {
            backend: requested_backend.to_string(),
            data_epoch: requested_epoch.map(str::to_string),
        },
    )?;
    clear_boot_failures(datadir);
    Ok(())
}

/// Records that the current validated boot is in flight when `auto_reset_on_corrupt` is enabled.
///
/// Called strictly **after** store open + schema + chain-config validation succeed. Cleared once
/// the node commits a canonical FCU, runs healthy for 60s, or shuts down cleanly; if the process
/// crashes before reaching healthy state, the persisted count survives to the next startup.
pub fn record_in_flight_boot(
    lock: &DatadirLock,
    auto_reset_on_corrupt: bool,
    max_failures: u32,
) -> Result<u32, StoreError> {
    if !auto_reset_on_corrupt {
        return Ok(0);
    }
    let datadir = lock.datadir();
    let threshold = max_failures.max(1);
    let mut state = read_boot_failure_state(datadir);
    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
    state.last_failure_unix = now_unix_secs();
    atomic_write_json(&datadir.join(BOOT_FAILURES_FILENAME), &state).map_err(|e| {
        StoreError::Custom(format!(
            "failed to update boot failure counter at {}: {e}",
            datadir.display()
        ))
    })?;
    info!(
        consecutive_failures = state.consecutive_failures,
        threshold,
        "Recorded in-flight validated boot for ETHREX_AUTO_RESET_ON_CORRUPT circuit breaker"
    );
    Ok(state.consecutive_failures)
}

/// Shared protected operational-error text classifier used by BOTH `is_protected_startup_error`
/// and `is_auto_resettable_open_error` so disk-full, file-descriptor exhaustion, OOM, read-only
/// filesystem, permission, and lock-contention errors can NEVER trigger destructive DB deletion.
fn is_protected_operational_error_text(lower: &str) -> bool {
    lower.contains("no space left")
        || lower.contains("enospc")
        || lower.contains("disk full")
        || lower.contains("permission denied")
        || lower.contains("eacces")
        || lower.contains("read-only file system")
        || lower.contains("erofs")
        || lower.contains("failed to lock database")
        || lower.contains("lock file")
        || lower.contains("lock hold")
        || lower.contains("exclusively locked")
        || lower.contains("no locks available")
        || lower.contains("/lock")
        || lower.contains("\\lock")
        || lower.contains("resource temporarily unavailable")
        || lower.contains("would block")
        || lower.contains("out of memory")
        || lower.contains("cannot allocate memory")
        || lower.contains("enomem")
        || lower.contains("too many open files")
        || lower.contains("emfile")
        || lower.contains("enfile")
}

/// Returns `true` when a post-validation startup error (e.g. `generate_flatkeyvalue`,
/// `regenerate_head_state`, checkpointing) is a protected operational/configuration/environment
/// failure (disk full / `ENOSPC`, read-only FS, permission denied, lock contention, FD exhaustion,
/// incompatible chain/schema config) that MUST NOT increment the crash-loop counter or wipe DBs.
pub fn is_protected_startup_error(err: &eyre::Report) -> bool {
    for cause in err.chain() {
        if let Some(store_err) = cause.downcast_ref::<StoreError>() {
            match store_err {
                StoreError::IncompatibleChainConfig
                | StoreError::NotFoundDBVersion
                | StoreError::LockError
                | StoreError::MigrationFailed { .. } => return true,
                StoreError::IncompatibleDBVersion { found, expected } if found > expected => {
                    return true;
                }
                _ => {}
            }
        }
        if let Some(io_err) = cause.downcast_ref::<io::Error>()
            && matches!(
                io_err.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::ReadOnlyFilesystem
                    | io::ErrorKind::StorageFull
                    | io::ErrorKind::OutOfMemory
            )
        {
            return true;
        }
    }
    let lower = format!("{err:#}").to_ascii_lowercase();
    is_protected_operational_error_text(&lower)
        || lower.contains("incompatible chain")
        || lower.contains("incompatible db version")
        || lower.contains("cannot downgrade")
}

/// Production open-error recovery gate used by `initializers.rs`.
///
/// Returns `Ok(true)` iff `auto_reset_on_corrupt` is enabled, `datadir_lock` is held, and `err`
/// classifies as genuine unrecoverable DB corruption via [`is_auto_resettable_open_error`], after
/// wiping DB state files (preserving node identity/JWT/config/logs), refreshing backend metadata,
/// and clearing boot failure counters so the caller can immediately retry a clean open.
/// Returns `Ok(false)` when auto-reset is disabled or `err` is not auto-resettable (fail-closed).
pub fn maybe_reset_on_corrupt_open_error(
    err: &StoreError,
    datadir_lock: Option<&DatadirLock>,
    auto_reset_on_corrupt: bool,
    requested_backend: &str,
    requested_epoch: Option<&str>,
) -> eyre::Result<bool> {
    let Some(lock) = datadir_lock else {
        return Ok(false);
    };
    if !auto_reset_on_corrupt || !is_auto_resettable_open_error(err) {
        return Ok(false);
    }
    let datadir = lock.datadir();
    error!(
        datadir = %datadir.display(),
        error = %err,
        "UNRECOVERABLE STORE OPEN FAILURE (ETHREX_AUTO_RESET_ON_CORRUPT=1): wiping DB state files (preserving node identity/JWT) and retrying clean startup for fresh Snap Sync"
    );
    wipe_db_state_preserving_identity(lock)?;
    write_storage_meta(
        datadir,
        &StorageDatadirMeta {
            backend: requested_backend.to_string(),
            data_epoch: requested_epoch.map(str::to_string),
        },
    )?;
    clear_boot_failures(datadir);
    Ok(true)
}

/// Checks whether a lowercase RocksDB status string starts with RocksDB's structured
/// `Corruption:` status code (never `IO error:` or arbitrary user-controlled path wrappers).
fn is_rocksdb_corruption_status(lower_status: &str) -> bool {
    lower_status.trim_start().starts_with("corruption:")
}

/// Returns `true` ONLY if `err` represents genuine on-disk corruption or an unreadable DB
/// state on open (NOT a newer schema downgrade, chain-config mismatch, permission/ENOSPC error,
/// lock contention, or path-interpolated wrapper message).
///
/// Deliberately fail-closed:
/// - `IncompatibleDBVersion { found, expected }` -> ONLY resettable when `found < expected` (older);
///   `found > expected` (downgrade from newer ethrex) is NEVER auto-resettable.
/// - `IncompatibleChainConfig`, `NotFoundDBVersion`, `LockError`, `MigrationFailed` -> NEVER.
/// - `StoreError::RocksdbError` / `"Failed to open RocksDB with all CFs: ..."` -> ONLY when
///   RocksDB's structured status starts with `Corruption:`.
/// - `StoreError::Custom("ethrexdb: ...")` -> ONLY trusted `ethrexdb` structural open-corruption
///   diagnostics (which never interpolate user directory paths).
/// - Unknown/unclassified `StoreError` variants or path-interpolating custom wrappers -> NEVER.
pub fn is_auto_resettable_open_error(err: &StoreError) -> bool {
    match err {
        StoreError::IncompatibleDBVersion { found, expected } => found < expected,
        StoreError::DecodeError | StoreError::RLPDecode(_) => true,
        #[cfg(feature = "rocksdb")]
        StoreError::RocksdbError(e) => {
            let lower = e.to_string().to_ascii_lowercase();
            !is_protected_operational_error_text(&lower) && is_rocksdb_corruption_status(&lower)
        }
        StoreError::IncompatibleChainConfig
        | StoreError::NotFoundDBVersion
        | StoreError::LockError
        | StoreError::MigrationFailed { .. } => false,
        StoreError::Custom(msg) => {
            let lower = msg.to_ascii_lowercase();
            let is_excluded = is_protected_operational_error_text(&lower)
                || lower.contains("is a directory")
                || lower.contains("not a directory")
                || lower.contains("unsupported format")
                || lower.contains("unsupported feature")
                || lower.contains("unsupported version")
                || lower.contains("legacy rocksdb")
                || lower.contains("cannot migrate")
                || lower.contains("refusing")
                || lower.contains("ethrexdb_")
                || lower.contains("ethrex_")
                || lower.contains("codeslab")
                || lower.contains("code_slab")
                || lower.contains("code slab")
                || lower.contains("compiled without the `ethrexdb`")
                || lower.contains("unknown storage backend")
                || lower.contains("supported for l1 nodes only")
                || lower.contains("mismatch (");
            if is_excluded {
                return false;
            }
            // Trusted RocksDB open wrapper (`Failed to open RocksDB with all CFs: <rocksdb status>`)
            // or raw RocksDB `Corruption:` status: require RocksDB's structured `Corruption:` code
            // so `IO error:` (e.g. ENOSPC, EACCES, lock contention on a path named `/data/corrupt`)
            // can never trigger deletion.
            if let Some(rocks_status) = lower.strip_prefix("failed to open rocksdb with all cfs:") {
                return is_rocksdb_corruption_status(rocks_status);
            }
            if is_rocksdb_corruption_status(&lower) {
                return true;
            }
            // Trusted EthrexDB `DbError` / `PageError` wrapper (`ethrexdb: ...`), which formats
            // structural open-corruption diagnostics without interpolating user filesystem paths.
            if let Some(detail) = lower.strip_prefix("ethrexdb:") {
                let detail = detail.trim_start();
                // Reject both top-level (`ethrexdb: I/O error: ...`) and nested operational I/O
                // errors (`ethrexdb: allocator error: I/O error: OS I/O error: ...`, tree/leaf-dir
                // I/O errors), EXCEPT when `IoError` specifically wraps structural page
                // validation (`page validation error:`) or file truncation (`unexpected eof reading page`).
                if detail.contains("os i/o error")
                    || detail.contains("no space left")
                    || detail.contains("io_uring unsupported")
                    || detail.contains("short write")
                    || detail.contains("injected fault")
                    || (detail.contains("i/o error:")
                        && !detail.contains("page validation error:")
                        && !detail.contains("unexpected eof reading page"))
                {
                    return false;
                }
                return detail.contains("no valid root page")
                    || detail.contains("different database uuids")
                    || detail.contains("smaller than required logical length")
                    || detail.contains("root slot parity mismatch")
                    || detail.contains("invalid page kind")
                    || detail.contains("unexpected page kind")
                    || detail.contains("invalid page shift")
                    || detail.contains("invalid header length")
                    || detail.contains("non-zero reserved or padding bytes")
                    || detail.contains("invalid layout version")
                    || detail.contains("invalid tree level")
                    || detail.contains("page reference mismatch")
                    || detail.contains("invalid page reference")
                    || detail.contains("page reference out of bounds")
                    || detail.contains("invalid directory bounds")
                    || detail.contains("cycle detected in free-list chain")
                    || detail.contains("extents across free-list chain are not ordered")
                    || detail.contains("duplicate page ownership")
                    || detail.contains("invalid free extent at index")
                    || detail.contains("free extents out of order or overlapping at index")
                    || detail.contains("corrupt")
                    || detail.contains("checksum")
                    || detail.contains("crc")
                    || detail.contains("bad magic")
                    || detail.contains("invalid magic")
                    || detail.contains("invalid superblock")
                    || detail.contains("truncated")
                    || detail.contains("unexpected eof")
                    || detail.contains("malformed");
            }
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_datadir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ethrex_labs_self_heal_{tag}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn backend_switch_fails_closed_without_opt_in_and_resets_with_opt_in() {
        let dir = temp_datadir("backend_switch");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        fs::write(dir.join("jwt.hex"), b"secret-jwt-token").unwrap();
        fs::write(dir.join("nodekey"), b"secret-nodekey").unwrap();
        fs::write(dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(dir.join("MANIFEST-000001"), b"rocks-manifest").unwrap();
        fs::write(dir.join("000001.sst"), b"sst-bytes").unwrap();
        fs::create_dir_all(dir.join("snap1_flat_staging")).unwrap();
        fs::write(dir.join("snap1_flat_staging/part.bin"), b"staging").unwrap();

        // Simulate existing ethrexdb datadir (including actual bulk-load staging, managed
        // CodeSlab + index, and schema metadata.json) switching back to rocksdb.
        fs::write(dir.join("metadata.json"), b"{\"schema_version\":5}").unwrap();
        fs::write(dir.join("ethrexdb.dat"), b"fake-ethrexdb").unwrap();
        fs::write(dir.join("ethrexdb.code"), b"fake-codeslab").unwrap();
        fs::write(dir.join("ethrexdb.code.cidx"), b"fake-cidx").unwrap();
        fs::write(dir.join("ethrexdb.dat.staging.1234.999"), b"bulk-staging").unwrap();

        // Without opt-in, backend mismatch fails closed and preserves all files.
        let err = prepare_datadir_for_backend_and_epoch(&lock, "rocksdb", None, false).unwrap_err();
        assert!(
            err.to_string().contains("mismatch"),
            "expected mismatch error, got: {err}"
        );
        assert!(dir.join("ethrexdb.dat").exists());
        assert!(dir.join("ethrexdb.code").exists());
        assert!(dir.join("ethrexdb.code.cidx").exists());
        assert!(dir.join("metadata.json").exists());
        assert!(dir.join("ethrexdb.dat.staging.1234.999").exists());

        // With opt-in, backend switch wipes DB + CodeSlab + schema metadata + staging artifacts
        // while strictly preserving jwt.hex, nodekey, and the active datadir lock.
        let outcome = prepare_datadir_for_backend_and_epoch(&lock, "rocksdb", None, true).unwrap();
        assert!(matches!(outcome, DatadirPrepareOutcome::Reset { .. }));
        assert!(!dir.join("ethrexdb.dat").exists());
        assert!(!dir.join("ethrexdb.code").exists());
        assert!(!dir.join("ethrexdb.code.cidx").exists());
        assert!(!dir.join("metadata.json").exists());
        assert!(!dir.join("ethrexdb.dat.staging.1234.999").exists());
        assert!(!dir.join("CURRENT").exists());
        assert!(!dir.join("000001.sst").exists());
        assert!(!dir.join("snap1_flat_staging").exists());
        assert!(dir.join(DATADIR_LOCK_FILENAME).exists());
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"secret-jwt-token");
        assert_eq!(fs::read(dir.join("nodekey")).unwrap(), b"secret-nodekey");
        let meta = read_storage_meta(&dir).unwrap();
        assert_eq!(meta.backend, "rocksdb");
        assert_eq!(meta.data_epoch, None);

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_epoch_bump_resets_only_when_opt_in_enabled() {
        let dir = temp_datadir("data_epoch");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        fs::write(dir.join("jwt.hex"), b"jwt").unwrap();
        assert_eq!(
            prepare_datadir_for_backend_and_epoch(&lock, "rocksdb", Some("v1"), false).unwrap(),
            DatadirPrepareOutcome::Ready
        );
        fs::write(dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(dir.join("000002.sst"), b"data").unwrap();

        // Same epoch is a no-op.
        assert_eq!(
            prepare_datadir_for_backend_and_epoch(&lock, "rocksdb", Some("v1"), true).unwrap(),
            DatadirPrepareOutcome::Ready
        );
        assert!(dir.join("000002.sst").exists());

        // Bumping epoch without opt-in fails closed.
        assert!(
            prepare_datadir_for_backend_and_epoch(&lock, "rocksdb", Some("v2"), false).is_err()
        );
        assert!(dir.join("000002.sst").exists());

        // Bumping epoch with opt-in wipes DB state and persists new epoch while preserving jwt.hex.
        let outcome =
            prepare_datadir_for_backend_and_epoch(&lock, "rocksdb", Some("v2"), true).unwrap();
        assert!(matches!(outcome, DatadirPrepareOutcome::Reset { .. }));
        assert!(!dir.join("000002.sst").exists());
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"jwt");
        assert_eq!(
            read_storage_meta(&dir).unwrap().data_epoch.as_deref(),
            Some("v2")
        );

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_datadir_lock_prevents_overlapping_open_and_preserves_files() {
        let dir = temp_datadir("concurrent_lock");
        fs::write(dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(dir.join("ethrexdb.dat"), b"healthy-live-db").unwrap();

        let lock_a = DatadirLock::try_acquire(&dir).unwrap();
        let err = DatadirLock::try_acquire(&dir).unwrap_err();
        assert!(
            err.to_string().contains("already exclusively locked"),
            "expected exclusive lock error, got: {err}"
        );
        // Contended lock error must NEVER be classified as auto-resettable corruption.
        assert!(!is_auto_resettable_open_error(&err));
        assert!(dir.join("CURRENT").exists());
        assert!(dir.join("ethrexdb.dat").exists());

        drop(lock_a);
        // After Node A releases the lock, Node B can acquire cleanly.
        let _lock_b = DatadirLock::try_acquire(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corruption_classifier_rejects_locks_downgrade_wrong_network_and_config_errors() {
        // RocksDB lock contention (e.g. overlapping start against older binary without DatadirLock).
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "IO error: lock hold by current process, acquire time 1700000000 acquiring lock file: /data/LOCK: No locks available".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "IO error: While lock file: /data/LOCK: Resource temporarily unavailable".to_string()
        )));
        // CodeSlab / env var config errors must never wipe healthy state.
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "refusing to disable EthrexDB CodeSlab while datadir metadata binds persisted slab /data/code.slab; unset ETHREXDB_CODE_SLAB".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "refusing to switch ETHREXDB_CODE_SLAB_PATH from persisted /a to /b".to_string()
        )));
        // Downgrade & wrong-network protections.
        assert!(!is_auto_resettable_open_error(
            &StoreError::IncompatibleDBVersion {
                found: 99,
                expected: 5,
            }
        ));
        assert!(!is_auto_resettable_open_error(
            &StoreError::IncompatibleChainConfig
        ));
        assert!(!is_auto_resettable_open_error(
            &StoreError::NotFoundDBVersion
        ));
        // Unsupported EthrexDB format/feature, CodeSlab directory path, legacy migration refusal,
        // and migration I/O failures must NEVER trigger destructive recovery.
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: page error: unsupported format version 7.0".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: I/O error: OS I/O error: Is a directory".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "cannot migrate legacy RocksDB schema v4 directly into EthrexDB hybrid backend"
                .to_string()
        )));
        assert!(!is_auto_resettable_open_error(
            &StoreError::MigrationFailed {
                from: 4,
                to: 5,
                reason: "No space left on device".to_string(),
            }
        ));
        // Permission / ENOSPC / unknown generic errors must fail closed.
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "IO error: No space left on device".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "Permission denied".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "some unexpected transient error".to_string()
        )));
        // User-controlled paths or pivot/CodeSlab/RocksDB-IO wrappers containing corruption-like
        // words must NEVER trigger automatic DB deletion.
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "failed to stat code slab /data/invalid page kind: Too many levels of symbolic links (os error 40)".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "stat previous state backup /data/invalid header length/ethrexdb.dat.prev: Too many levels of symbolic links (os error 40)".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "incomplete pivot recovery failed: backup /data/crc/ethrexdb.dat.prev does not match recorded previous generation 7".to_string()
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to open RocksDB with all CFs: IO error: While lock file: /data/corrupt/LOCK: Resource temporarily unavailable".to_string()
        )));

        // Genuine corruption / unreadable DB errors ARE resettable when opted in.
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "Corruption: bad entry in MANIFEST-000001".to_string()
        )));
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to open RocksDB with all CFs: Corruption: bad entry in MANIFEST-000001"
                .to_string()
        )));
        // Nested operational I/O errors (e.g. `DbError::Alloc(AllocError::Io(Os(_)))`) MUST be
        // rejected, while structural `IoError::CorruptPage(PageError)` / `UnexpectedEof` remain
        // resettable.
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: allocator error: I/O error: OS I/O error: input/output error (os error 5)"
                .to_string(),
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: tree error: I/O error: OS I/O error: permission denied".to_string(),
        )));
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: allocator error: I/O error: page validation error: CRC32C mismatch: stored 0x1, computed 0x2"
                .to_string(),
        )));
        // EthrexDB v0.5.0 DbError / PageError / epoch-allocator open-corruption strings.
        for msg in [
            "ethrexdb: no valid root page found on open",
            "ethrexdb: root pages have different database UUIDs",
            "ethrexdb: file is smaller than required logical length",
            "ethrexdb: root slot parity mismatch",
            "ethrexdb: invalid page kind 0xff",
            "ethrexdb: invalid page shift 3",
            "ethrexdb: invalid header length",
            "ethrexdb: non-zero reserved or padding bytes",
            "ethrexdb: invalid free extent at index 0",
            "ethrexdb: free extents out of order or overlapping at index 1",
            "ethrexdb: invalid superblock checksum",
        ] {
            assert!(
                is_auto_resettable_open_error(&StoreError::Custom(msg.to_string())),
                "expected auto-resettable for: {msg}"
            );
        }
        assert!(is_auto_resettable_open_error(&StoreError::DecodeError));
        assert!(is_auto_resettable_open_error(
            &StoreError::IncompatibleDBVersion {
                found: 2,
                expected: 5,
            }
        ));
    }

    #[test]
    fn crash_loop_circuit_breaker_counts_post_validation_failures_and_never_wipes_on_boot_one() {
        let dir = temp_datadir("crash_loop");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        fs::write(dir.join("jwt.hex"), b"jwt").unwrap();
        fs::write(dir.join("ethrexdb.dat"), b"healthy-db").unwrap();
        fs::write(dir.join("ethrexdb.dat.staging.42.1"), b"stale-staging").unwrap();
        fs::create_dir_all(dir.join("snap1_flat_staging")).unwrap();

        // Even with max_failures=1, boot 1 sees 0 prior failures and does NOT wipe.
        assert_eq!(crash_loop_threshold_reached(&dir, true, 1), None);

        // Simulate 3 consecutive validated boots that crashed before becoming healthy.
        for expected in 1..=3 {
            assert_eq!(crash_loop_threshold_reached(&dir, true, 3), None);
            assert_eq!(record_in_flight_boot(&lock, true, 3).unwrap(), expected);
            assert!(dir.join("ethrexdb.dat").exists());
        }

        // Next validated startup sees prior_failures == 3 >= 3 and resets cleanly.
        let (prior, threshold) = crash_loop_threshold_reached(&dir, true, 3).unwrap();
        assert_eq!((prior, threshold), (3, 3));
        execute_crash_loop_reset(&lock, "rocksdb", None, prior, threshold).unwrap();
        assert_eq!(read_boot_failure_state(&dir).consecutive_failures, 0);
        assert!(!dir.join("ethrexdb.dat").exists());
        assert!(!dir.join("ethrexdb.dat.staging.42.1").exists());
        assert!(!dir.join("snap1_flat_staging").exists());
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"jwt");

        // Clearing after a healthy boot resets consecutive_failures back to 0.
        assert_eq!(record_in_flight_boot(&lock, true, 3).unwrap(), 1);
        clear_boot_failures(&dir);
        assert_eq!(read_boot_failure_state(&dir).consecutive_failures, 0);

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "ethrexdb")]
    #[test]
    fn ethrexdb_double_root_corruption_fails_closed_by_default_and_auto_resets_when_opted_in() {
        use ethrex_storage::{EngineType, Store};
        use std::io::{Seek, SeekFrom, Write};

        let dir = temp_datadir("double_root_corrupt");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        fs::write(dir.join("jwt.hex"), b"secret-jwt-token").unwrap();
        fs::write(dir.join("nodekey"), b"secret-nodekey").unwrap();
        fs::write(dir.join("node_config.json"), b"{\"node\":\"labs\"}").unwrap();
        fs::write(dir.join("ethrex_2026-12-15.log"), b"application-log").unwrap();

        // Create a real EthrexDB v0.5.0 hybrid store, flush, and close cleanly.
        {
            let store = Store::new(&dir, EngineType::EthrexDbHybrid).unwrap();
            store.flush_all_cfs().unwrap();
        }
        let dat_path = dir.join("ethrexdb.dat");
        assert!(dat_path.exists());

        // Overwrite bytes 0..8192 (both root page slots 0 & 1) with garbage to trigger
        // `DbError::NoValidRoot` ("ethrexdb: no valid root page found on open").
        {
            let mut f = fs::OpenOptions::new().write(true).open(&dat_path).unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(&[0xA5u8; 8192]).unwrap();
            f.sync_all().unwrap();
        }

        // Opening the double-root-corrupted store must fail with an auto-resettable open error.
        let open_err = match Store::new(&dir, EngineType::EthrexDbHybrid) {
            Ok(_) => panic!("expected double-root corruption to fail Store::new"),
            Err(err) => err,
        };
        assert!(
            is_auto_resettable_open_error(&open_err),
            "expected double-root corruption error to be auto-resettable, got: {open_err}"
        );

        // Default OFF (`auto_reset_on_corrupt == false`): production gate MUST fail closed and
        // wipe ZERO files.
        assert!(
            !maybe_reset_on_corrupt_open_error(
                &open_err,
                Some(&lock),
                false,
                "ethrexdb",
                Some("labs-v1"),
            )
            .unwrap(),
            "production open-error reset gate must fail closed when ETHREX_AUTO_RESET_ON_CORRUPT is OFF"
        );
        assert!(dat_path.exists());
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"secret-jwt-token");
        assert_eq!(fs::read(dir.join("nodekey")).unwrap(), b"secret-nodekey");
        assert_eq!(
            fs::read(dir.join("node_config.json")).unwrap(),
            b"{\"node\":\"labs\"}"
        );
        assert_eq!(
            fs::read(dir.join("ethrex_2026-12-15.log")).unwrap(),
            b"application-log"
        );

        // Opt-in ON (`ETHREX_AUTO_RESET_ON_CORRUPT=1`): production gate MUST wipe corrupt DB
        // state, preserve node identity/secrets/application logs, refresh metadata, and allow
        // reopening a clean fresh EthrexDB store.
        assert!(
            maybe_reset_on_corrupt_open_error(
                &open_err,
                Some(&lock),
                true,
                "ethrexdb",
                Some("labs-v1"),
            )
            .unwrap(),
            "production open-error reset gate must auto-reset double-root corruption when opted in"
        );
        assert!(!dat_path.exists());
        assert_eq!(
            read_storage_meta(&dir),
            Some(StorageDatadirMeta {
                backend: "ethrexdb".to_string(),
                data_epoch: Some("labs-v1".to_string()),
            })
        );
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"secret-jwt-token");
        assert_eq!(fs::read(dir.join("nodekey")).unwrap(), b"secret-nodekey");
        assert_eq!(
            fs::read(dir.join("node_config.json")).unwrap(),
            b"{\"node\":\"labs\"}"
        );
        assert_eq!(
            fs::read(dir.join("ethrex_2026-12-15.log")).unwrap(),
            b"application-log"
        );

        let recovered = Store::new(&dir, EngineType::EthrexDbHybrid).unwrap();
        assert!(recovered.is_inline_merkle_v2());
        drop(recovered);

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }
}
