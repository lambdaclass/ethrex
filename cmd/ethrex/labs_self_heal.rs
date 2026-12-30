//! Zero-SSH operational self-healing and crash-atomic storage transition helpers (e.g. for Eth
//! PandaOps Labs where operators have no SSH access and recover or transition solely by pushing a
//! new Docker image against a persistent `/data` volume).
//!
//! All destructive reset behaviors require holding an OS-enforced, lifetime-scoped [`DatadirLock`]
//! on the datadir, write an fsynced [`TRANSITION_MARKER_FILENAME`] before deleting any file so
//! mid-wipe `SIGKILL`s always resume cleanly on the next startup, and strictly preserve node
//! identity, secrets, configuration, and application logs (`jwt.hex`, `node.key`, `nodekey`,
//! `node_config.json`, `peers*`, `ethrex_*.log`, `.ethrex_datadir.lock`):
//! - **Default L1 snap sync (Linux `--features ethrexdb`, non-L2, non-`--dev`):** a new datadir
//!   uses `ethrexdb` with [`COMPILED_DATA_EPOCH`]. An existing RocksDB datadir is opened in place
//!   and is replaced only with `ETHREX_AUTO_RESET_ON_MISMATCH=1`. On EthrexDB datadirs, data-epoch
//!   changes and corruption/crash-loop self-healing reset by default (opt-out via
//!   `ETHREX_AUTO_RESET_ON_MISMATCH=0` and `ETHREX_AUTO_RESET_ON_CORRUPT=0`).
//! - **Full sync (`--syncmode full`, archive included):** never reset automatically, not even with
//!   `ETHREX_AUTO_RESET_ON_MISMATCH=1`. This also covers a datadir that ran in full mode before:
//!   the recorded sync mode says so or, for a RocksDB datadir without one (v34 and earlier), the
//!   body of block 1, which snap sync does not download.
//! - **`--dev` and explicit backend flags:** reset only with `ETHREX_AUTO_RESET_ON_MISMATCH=1`.
//! - When `--storage-backend` is omitted in `--syncmode full` or `--dev`, existing RocksDB or
//!   EthrexDB datadirs are auto-detected and opened in place.
//! - **Protected errors** (newer-schema downgrade, wrong network / chain ID, concurrent DB lock,
//!   config/env errors, permission / read-only / disk-full / OOM / FD-exhaustion errors) NEVER
//!   increment `ethrex_boot_failures.json` and NEVER wipe the database.

use ethrex_p2p::sync::SyncMode;
use ethrex_storage::error::StoreError;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::{error, info, warn};

pub const STORAGE_META_FILENAME: &str = "ethrex_storage_meta.json";
pub const BOOT_FAILURES_FILENAME: &str = "ethrex_boot_failures.json";
pub use ethrex_storage::{DATADIR_LOCK_FILENAME, DatadirLock};
/// Crash-atomic transition marker written & fsynced before any DB state file is deleted, and
/// removed only after the wipe + fresh `ethrex_storage_meta.json` write complete and are fsynced.
pub const TRANSITION_MARKER_FILENAME: &str = ".ethrex_transition_in_progress";
/// Compiled-in data epoch for Linux L1 snap-sync default `ethrexdb` deployments.
/// Bumping this constant triggers a clean crash-atomic resync on zero-SSH nodes without CLI/env
/// changes. Overridable via `ETHREX_DATA_EPOCH`.
pub const COMPILED_DATA_EPOCH: &str = "ethrexdb-v6-default-1";
pub const DEFAULT_MAX_BOOT_FAILURES: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageDatadirMeta {
    pub backend: String,
    #[serde(default)]
    pub data_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genesis_hash: Option<String>,
    /// Fingerprint of the genesis file whose block hash is `genesis_hash`. Only set together with
    /// that hash, so a file with this fingerprint does not need its block built to get the hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genesis_fingerprint: Option<String>,
}

impl StorageDatadirMeta {
    pub fn new(backend: impl Into<String>, data_epoch: Option<String>) -> Self {
        Self {
            backend: backend.into(),
            data_epoch,
            sync_mode: None,
            chain_id: None,
            genesis_hash: None,
            genesis_fingerprint: None,
        }
    }

    pub fn with_identity(
        backend: impl Into<String>,
        data_epoch: Option<String>,
        identity: Option<&ExpectedDbIdentity>,
    ) -> Self {
        Self {
            backend: backend.into(),
            data_epoch,
            sync_mode: identity.map(|id| id.sync_mode.to_string()),
            chain_id: identity.map(|id| id.chain_id),
            genesis_hash: identity.map(|id| format!("{:#x}", id.genesis_hash)),
            genesis_fingerprint: None,
        }
    }
}

/// Expected chain/network and sync-mode identity for an L1 node startup, used to enforce
/// fail-closed network/genesis and role protection across all automatic reset and transition
/// recovery paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedDbIdentity {
    pub chain_id: u64,
    pub genesis_hash: ethrex_common::H256,
    pub sync_mode: &'static str,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootFailureState {
    pub consecutive_failures: u32,
    pub last_failure_unix: u64,
}

const TRANSITION_MARKER_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TransitionKind {
    Mismatch,
    Corrupt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct TransitionMarker {
    version: u32,
    reset_kind: TransitionKind,
    /// Backend of the database being deleted, because the files that tell it may be gone when the
    /// wipe resumes. The v35.0.0 release candidates did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_backend: Option<String>,
    target_backend: String,
    #[serde(default)]
    target_epoch: Option<String>,
    #[serde(default)]
    target_chain_id: Option<u64>,
    #[serde(default)]
    target_genesis_hash: Option<String>,
    #[serde(default)]
    target_sync_mode: Option<String>,
    reason: String,
    started_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatadirPrepareOutcome {
    Ready,
    Reset { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L1StoragePolicy {
    pub backend: &'static str,
    pub is_default_backend: bool,
    pub auto_detected_existing_backend: bool,
    /// An existing RocksDB datadir stays on RocksDB where a new one would use EthrexDB.
    pub keeps_existing_rocksdb: bool,
    pub explicit_mismatch_opt_in: bool,
    pub explicit_corrupt_opt_in: bool,
    pub data_epoch: Option<String>,
    pub auto_reset_on_mismatch: bool,
    pub auto_reset_on_corrupt: bool,
    pub max_boot_failures: u32,
}

/// Returns `true` when this binary's compiled default backend for L1 `--syncmode snap` is
/// `ethrexdb` (Linux L1 builds compiled with `--features ethrexdb` and without `--features l2`).
pub const fn compiled_default_l1_snap_is_ethrexdb() -> bool {
    cfg!(all(
        target_os = "linux",
        feature = "ethrexdb",
        not(feature = "l2")
    ))
}

/// Returns `true` when EthrexDB snap datadirs reset by default on a data-epoch change or corruption
/// (Linux L1 builds only; non-Linux and L2 builds stay opt-in via `ETHREX_AUTO_RESET_ON_MISMATCH=1`).
pub const fn compiled_linux_l1_auto_transition_supported() -> bool {
    cfg!(all(target_os = "linux", not(feature = "l2")))
}

fn parse_env_bool_override(var: &str, raw: Option<&str>) -> Result<Option<bool>, StoreError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(v) if v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on") => {
            Ok(Some(true))
        }
        Some(v) if v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off") => {
            Ok(Some(false))
        }
        Some(other) => Err(StoreError::Custom(format!(
            "invalid boolean value '{other}' for {var}; expected 0/1/true/false/on/off"
        ))),
    }
}

fn parse_max_boot_failures(raw: Option<&str>) -> Result<u32, StoreError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(DEFAULT_MAX_BOOT_FAILURES),
        Some(v) => match v.parse::<u32>() {
            Ok(n) if n >= 1 => Ok(n),
            _ => Err(StoreError::Custom(format!(
                "invalid ETHREX_MAX_BOOT_FAILURES value '{v}'; expected integer >= 1"
            ))),
        },
    }
}

pub fn read_env_utf8_strict(var: &str) -> Result<Option<String>, StoreError> {
    match std::env::var_os(var) {
        None => Ok(None),
        Some(os) => os
            .into_string()
            .map(Some)
            .map_err(|_| StoreError::Custom(format!("non-UTF-8 value for {var}"))),
    }
}

fn env_flag_override(var: &str) -> Result<Option<bool>, StoreError> {
    let raw = read_env_utf8_strict(var)?;
    parse_env_bool_override(var, raw.as_deref())
}

pub fn auto_reset_on_mismatch_enabled() -> bool {
    env_flag_override("ETHREX_AUTO_RESET_ON_MISMATCH")
        .ok()
        .flatten()
        .unwrap_or(false)
}

pub fn auto_reset_on_corrupt_enabled() -> bool {
    env_flag_override("ETHREX_AUTO_RESET_ON_CORRUPT")
        .ok()
        .flatten()
        .unwrap_or(false)
}

pub fn max_boot_failures_from_env() -> u32 {
    read_env_utf8_strict("ETHREX_MAX_BOOT_FAILURES")
        .ok()
        .and_then(|raw| parse_max_boot_failures(raw.as_deref()).ok())
        .unwrap_or(DEFAULT_MAX_BOOT_FAILURES)
}

pub fn requested_data_epoch_from_env_strict() -> Result<Option<String>, StoreError> {
    Ok(read_env_utf8_strict("ETHREX_DATA_EPOCH")?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty()))
}

/// Resolves the requested data epoch combining `ETHREX_DATA_EPOCH` (higher precedence) and
/// `ethrex.toml` `[storage.self_heal].data_epoch`.
pub fn requested_data_epoch_from_env_or_config(
    self_heal: &crate::config::SelfHealConfig,
) -> Result<Option<String>, StoreError> {
    Ok(requested_data_epoch_from_env_strict()?.or_else(|| {
        self_heal
            .data_epoch
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    }))
}

/// Resolves the effective L1 storage backend, data epoch, and self-healing flags for `init_l1`.
/// Rejects malformed or non-UTF-8 `ETHREX_AUTO_RESET_*` / `ETHREX_MAX_BOOT_FAILURES` /
/// `ETHREX_DATA_EPOCH` values before any destructive preparation can run.
/// Strictly read-only assessment of how L1 startup will handle an existing datadir under a
/// resolved [`L1StoragePolicy`] (for `ethrex doctor`). Never acquires locks or modifies disk state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatadirTransitionAssessment {
    /// Datadir is fresh or already matches the effective backend and data epoch.
    Ready,
    /// Startup will complete an interrupted transition or wipe & resync the datadir.
    /// `pre_open_wipe` is `true` when the wipe happens *before* `Store::open` (interrupted
    /// transition marker or authorized backend/epoch mismatch), and `false` for post-open resets
    /// (such as the crash-loop circuit breaker, which only triggers after `Store::open` succeeds).
    PendingReset { reason: String, pre_open_wipe: bool },
    /// Startup will refuse to open the datadir without operator intervention.
    Refused { reason: String },
}

/// Evaluates an existing datadir against `policy` and `expected_identity` without writing or
/// locking any files, mirroring the read-only guard checks in
/// `prepare_datadir_for_l1_policy_with_identity` and `crash_loop_threshold_reached`.
pub fn assess_datadir_transition_readonly(
    datadir: &Path,
    policy: &L1StoragePolicy,
    expected_identity: Option<&ExpectedDbIdentity>,
    skip_genesis_validation: bool,
) -> Result<DatadirTransitionAssessment, StoreError> {
    if !datadir.exists() {
        return Ok(DatadirTransitionAssessment::Ready);
    }

    // 1) Startup unconditionally refuses L1 operation against a datadir with L2 artifacts.
    if has_l2_datadir_artifacts(datadir)? {
        return Ok(DatadirTransitionAssessment::Refused {
            reason: format!(
                "datadir {} contains L2 rollup/checkpoint artifacts; refusing L1 storage initialization",
                datadir.display()
            ),
        });
    }

    // 2) Startup rejects a directory or non-regular file blocking `ethrex_boot_failures.json`.
    let boot_failures_path = datadir.join(BOOT_FAILURES_FILENAME);
    match fs::symlink_metadata(&boot_failures_path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "boot failure state path {} exists and is not a regular file",
                    boot_failures_path.display()
                ),
            });
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to stat boot failure state path {}: {e}",
                boot_failures_path.display()
            )));
        }
    }

    // 3) Interrupted transition marker check (mirrors `prepare_datadir_for_l1_policy_with_identity`
    //    Step 0 strictly read-only, without acquiring locks or mutating files).
    let marker_path = datadir.join(TRANSITION_MARKER_FILENAME);
    if path_exists_checked(&marker_path)? {
        let existing_marker = read_transition_marker_strict(datadir)?;
        let resume_authorized = match existing_marker.reset_kind {
            TransitionKind::Mismatch => policy.auto_reset_on_mismatch,
            TransitionKind::Corrupt => policy.auto_reset_on_corrupt,
        };
        if !resume_authorized {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "datadir {} has an interrupted {:?} transition marker ({TRANSITION_MARKER_FILENAME}); startup will refuse to resume under current policy",
                    datadir.display(),
                    existing_marker.reset_kind
                ),
            });
        }

        if let Some(expected) = expected_identity {
            let Some(marker_cid) = existing_marker.target_chain_id else {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "interrupted transition marker {} is missing required target_chain_id (startup will refuse recovery)",
                        marker_path.display()
                    ),
                });
            };
            let Some(marker_ghash_raw) = existing_marker.target_genesis_hash.as_deref() else {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "interrupted transition marker {} is missing required target_genesis_hash (startup will refuse recovery)",
                        marker_path.display()
                    ),
                });
            };
            let marker_ghash = match parse_hex_h256_strict(marker_ghash_raw) {
                Ok(h) => h,
                Err(err) => {
                    return Ok(DatadirTransitionAssessment::Refused {
                        reason: format!("invalid transition marker target_genesis_hash: {err}"),
                    });
                }
            };
            let Some(marker_mode) = existing_marker.target_sync_mode.as_deref() else {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "interrupted transition marker {} is missing required target_sync_mode (startup will refuse recovery)",
                        marker_path.display()
                    ),
                });
            };
            if !matches!(marker_mode, "snap" | "full" | "dev") {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "interrupted transition marker {} has invalid target_sync_mode '{marker_mode}' (startup will refuse recovery)",
                        marker_path.display()
                    ),
                });
            }
            if marker_cid != expected.chain_id || marker_ghash != expected.genesis_hash {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "interrupted transition marker in {} targets chain_id={marker_cid} genesis={marker_ghash:#x}, which does not match configured chain_id={} genesis={:#x}",
                        datadir.display(),
                        expected.chain_id,
                        expected.genesis_hash
                    ),
                });
            }
            let pure_rust_involved =
                marker_or_datadir_involves_pure_rust(datadir, &existing_marker, policy.backend)?;
            if let Some(refusal_reason) = authorize_pure_rust_transition_resume(
                datadir,
                &existing_marker,
                policy.backend,
                pure_rust_involved,
                policy.explicit_mismatch_opt_in,
                policy.explicit_corrupt_opt_in,
            )? {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: refusal_reason,
                });
            }
            let allow_protected_modes = match existing_marker.reset_kind {
                TransitionKind::Mismatch => policy.explicit_mismatch_opt_in,
                TransitionKind::Corrupt => false,
            };
            if is_reset_protected_mode(marker_mode, allow_protected_modes) {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "interrupted transition marker targets protected mode '{marker_mode}'; startup will refuse automatic resume"
                    ),
                });
            }
            if is_reset_protected_mode(expected.sync_mode, allow_protected_modes) {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "startup will refuse to resume interrupted transition in protected mode '{}'",
                        expected.sync_mode
                    ),
                });
            }

            match ethrex_storage::read_datadir_regular_file_safe(datadir, STORAGE_META_FILENAME) {
                Ok(Some(raw)) => {
                    if let Ok(meta) = serde_json::from_slice::<StorageDatadirMeta>(&raw) {
                        if let Some(meta_cid) = meta.chain_id
                            && meta_cid != expected.chain_id
                        {
                            return Ok(DatadirTransitionAssessment::Refused {
                                reason: format!(
                                    "storage metadata in {} records chain_id={meta_cid}, mismatching configured chain_id={}",
                                    datadir.display(),
                                    expected.chain_id
                                ),
                            });
                        }
                        if let Some(meta_ghash) = meta.genesis_hash.as_deref() {
                            match parse_hex_h256_strict(meta_ghash) {
                                Ok(h) if h != expected.genesis_hash => {
                                    return Ok(DatadirTransitionAssessment::Refused {
                                        reason: format!(
                                            "storage metadata in {} records genesis={h:#x}, mismatching configured genesis={:#x}",
                                            datadir.display(),
                                            expected.genesis_hash
                                        ),
                                    });
                                }
                                Err(err) => {
                                    return Ok(DatadirTransitionAssessment::Refused {
                                        reason: format!(
                                            "invalid genesis_hash in storage metadata {}: {err}",
                                            datadir.join(STORAGE_META_FILENAME).display()
                                        ),
                                    });
                                }
                                Ok(_) => {}
                            }
                        }
                        if let Some(prev_mode) = meta.sync_mode.as_deref()
                            && is_reset_protected_mode(prev_mode, allow_protected_modes)
                        {
                            return Ok(DatadirTransitionAssessment::Refused {
                                reason: format!(
                                    "datadir {} metadata indicates protected mode '{prev_mode}'; startup will refuse automatic resume",
                                    datadir.display()
                                ),
                            });
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed to read storage metadata {} during transition assessment: {e}",
                        datadir.join(STORAGE_META_FILENAME).display()
                    )));
                }
            }

            match ethrex_storage::inspect_rocksdb_identity_components_read_only(datadir) {
                Ok((cid_res, ghash_res)) => {
                    if let Ok(Some(cid)) = &cid_res
                        && *cid != expected.chain_id
                    {
                        return Ok(DatadirTransitionAssessment::Refused {
                            reason: format!(
                                "existing RocksDB in {} has chain_id={cid}, mismatching configured chain_id={}",
                                datadir.display(),
                                expected.chain_id
                            ),
                        });
                    }
                    if let Ok(Some(ghash)) = &ghash_res
                        && *ghash != expected.genesis_hash
                    {
                        return Ok(DatadirTransitionAssessment::Refused {
                            reason: format!(
                                "existing RocksDB in {} has genesis={ghash:#x}, mismatching configured genesis={:#x}",
                                datadir.display(),
                                expected.genesis_hash
                            ),
                        });
                    }
                    if let Err(err) = cid_res
                        && !is_interrupted_wipe_remnant_error(&err)
                    {
                        return Ok(DatadirTransitionAssessment::Refused {
                            reason: format!(
                                "failed to verify RocksDB chain_id in {}: {err}",
                                datadir.display()
                            ),
                        });
                    }
                    if let Err(err) = ghash_res
                        && !is_interrupted_wipe_remnant_error(&err)
                    {
                        return Ok(DatadirTransitionAssessment::Refused {
                            reason: format!(
                                "failed to verify RocksDB genesis_hash in {}: {err}",
                                datadir.display()
                            ),
                        });
                    }
                }
                Err(err) if !is_interrupted_wipe_remnant_error(&err) => {
                    return Ok(DatadirTransitionAssessment::Refused {
                        reason: format!(
                            "failed to inspect RocksDB identity in {}: {err}",
                            datadir.display()
                        ),
                    });
                }
                Err(_) => {}
            }

            if let Err(err) = verify_ethrexdb_head_identity(datadir, expected, false, true) {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "existing EthrexDB head identity check failed in {}: {err}",
                        datadir.display()
                    ),
                });
            }
        }

        let source_backend = interrupted_source_backend(datadir, &existing_marker)?;
        if let Err(err) = check_known_schema_version(datadir, Some(source_backend)) {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!("datadir {} schema check failed: {err}", datadir.display()),
            });
        }

        if let Err(err) = validate_identity_symlinks_for_wipe(datadir)
            .and_then(|()| preflight_pure_rust_history_entries_readonly(datadir))
        {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "startup will refuse transition wipe in {}: {err}",
                    datadir.display()
                ),
            });
        }

        return Ok(DatadirTransitionAssessment::PendingReset {
            reason: format!(
                "interrupted {:?} transition marker present in {} (orig_target='{}'); startup will complete crash-atomic wipe and resync to backend='{}' epoch={:?}",
                existing_marker.reset_kind,
                datadir.display(),
                existing_marker.target_backend,
                policy.backend,
                policy.data_epoch
            ),
            pre_open_wipe: true,
        });
    }

    // 4) Normal (no transition marker) state & schema check.
    //    Use `inspect_db_schema_version_read_only` (not only `read_store_schema_version`) so
    //    legacy RocksDB markers (`CURRENT` / `MANIFEST-*`) missing `metadata.json` (`NotFoundDBVersion`),
    //    schema 0, and downgrade are all caught consistently.
    let existing_meta = read_storage_meta_checked(datadir)?;
    let normal_layout = ethrex_storage::inspect_datadir_layout(datadir)?;
    let (existing_backend, existing_epoch, _) = detect_existing_datadir_state(datadir)?;
    let Some(existing_backend) = existing_backend else {
        // Pure-Rust `Store::new` rejects ANY RocksDB artifact filename (including diagnostic
        // `LOG` / `IDENTITY`) in the target datadir so zero RocksDB files coexist on disk.
        if policy.backend == "ethrexdb-pure" && normal_layout.has_rocksdb_files {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "datadir {} contains RocksDB artifact files (e.g. LOG/IDENTITY/SST) that are incompatible with pure-Rust backend 'ethrexdb-pure'",
                    datadir.display()
                ),
            });
        }
        if let Err(err) = ethrex_storage::inspect_db_schema_version_read_only(datadir) {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "datadir {} has incompatible or missing DB schema metadata: {err}",
                    datadir.display()
                ),
            });
        }
        // Even in a fresh/unpopulated datadir, a surviving `ethrex_boot_failures.json` at
        // threshold will trigger the crash-loop circuit breaker once startup initializes metadata.
        let fresh_corrupt_eligible = expected_identity.is_none_or(|e| e.sync_mode == "snap");
        if fresh_corrupt_eligible
            && let Some((prior_failures, threshold)) = crash_loop_threshold_reached(
                datadir,
                policy.auto_reset_on_corrupt,
                policy.max_boot_failures,
            )
        {
            if let Err(err) = validate_identity_symlinks_for_wipe(datadir)
                .and_then(|()| preflight_pure_rust_history_entries_readonly(datadir))
            {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "datadir {} reached crash-loop threshold ({prior_failures}/{threshold}), but startup will refuse automatic wipe: {err}",
                        datadir.display()
                    ),
                });
            }
            return Ok(DatadirTransitionAssessment::PendingReset {
                reason: format!(
                    "datadir {} has {prior_failures} recorded consecutive boot failure(s) (threshold={threshold}) with auto_reset_on_corrupt=true; next startup will trigger crash-loop wipe and resync",
                    datadir.display()
                ),
                pre_open_wipe: false,
            });
        }
        return Ok(DatadirTransitionAssessment::Ready);
    };

    let backend_mismatch = existing_backend != policy.backend;
    let epoch_mismatch = existing_epoch.as_deref() != policy.data_epoch.as_deref();

    if backend_mismatch || epoch_mismatch {
        if let Err(err) = check_known_schema_version(datadir, Some(&existing_backend)) {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!("datadir {} schema check failed: {err}", datadir.display()),
            });
        }
        let pure_rust_evidence = datadir_or_backends_involve_pure_rust(
            datadir,
            Some(&existing_backend),
            policy.backend,
            existing_meta.as_ref(),
        )?;
        if !policy.auto_reset_on_mismatch
            || (pure_rust_evidence && !policy.explicit_mismatch_opt_in)
        {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "datadir {} has existing backend='{existing_backend}' epoch={:?}, mismatching effective backend='{}' epoch={:?}; startup will refuse to open without explicit auto_reset_on_mismatch authorization. {}",
                    datadir.display(),
                    existing_epoch,
                    policy.backend,
                    policy.data_epoch,
                    mismatch_remedy(
                        &existing_backend,
                        cfg!(feature = "ethrexdb"),
                        expected_identity.map(|id| id.sync_mode)
                    )
                ),
            });
        }

        // Mirror `verify_identity_before_reset` + `validate_identity_symlinks_for_wipe` read-only.
        if let Err(err) = verify_identity_before_reset_readonly(
            datadir,
            expected_identity,
            existing_meta.as_ref(),
            Some(&existing_backend),
            policy.explicit_mismatch_opt_in,
            false,
        ) {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "datadir {} has mismatched state (existing backend='{existing_backend}' epoch={:?} vs effective backend='{}' epoch={:?}), and startup will refuse automatic reset: {err}",
                    datadir.display(),
                    existing_epoch,
                    policy.backend,
                    policy.data_epoch
                ),
            });
        }
        if let Err(err) = validate_identity_symlinks_for_wipe(datadir)
            .and_then(|()| preflight_pure_rust_history_entries_readonly(datadir))
        {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "startup will refuse automatic reset in {}: {err}",
                    datadir.display()
                ),
            });
        }

        return Ok(DatadirTransitionAssessment::PendingReset {
            reason: format!(
                "datadir {} has existing backend='{existing_backend}' epoch={:?}, mismatching effective backend='{}' epoch={:?}; startup will automatically wipe and resync (auto_reset_on_mismatch=true)",
                datadir.display(),
                existing_epoch,
                policy.backend,
                policy.data_epoch
            ),
            pre_open_wipe: true,
        });
    }

    // Backend and epoch match (normal open path):
    // 1) Validate schema version via `inspect_db_schema_version_read_only` (catches legacy
    //    `CURRENT`/`MANIFEST-*` missing `metadata.json`), then against the versions the selected
    //    backend opens.
    let schema_check = ethrex_storage::inspect_db_schema_version_read_only(datadir).and_then(
        |found| match found {
            Some(found) => ethrex_storage::store::check_schema_version(
                is_ethrexdb_backend(policy.backend),
                found,
            ),
            None => Ok(()),
        },
    );
    if let Err(err) = schema_check {
        return Ok(DatadirTransitionAssessment::Refused {
            reason: format!("datadir {} schema check failed: {err}", datadir.display()),
        });
    }

    // Reject orphaned pure-Rust transition trash on normal open (matching Store::open and direct
    // EthrexDbChainHistory::open).
    if normal_layout.has_pure_rust_transition_trash {
        return Ok(DatadirTransitionAssessment::Refused {
            reason: format!(
                "datadir {} contains detached pure-Rust transition trash ({}); startup will refuse normal open outside authorized transition recovery",
                datadir.display(),
                ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR
            ),
        });
    }

    // 2) Unconditional sidecar `chain_id` guard (mirrors `init_l1:1923-1933`, applies regardless
    //    of `--skip-genesis-validation` and regardless of RocksDB identity).
    if let (Some(expected), Some(meta)) = (expected_identity, existing_meta.as_ref())
        && let Some(meta_cid) = meta.chain_id
        && meta_cid != expected.chain_id
    {
        return Ok(DatadirTransitionAssessment::Refused {
            reason: format!(
                "datadir {} storage metadata records chain_id={meta_cid}, mismatching configured chain_id={}",
                datadir.display(),
                expected.chain_id
            ),
        });
    }

    let mode_eligible_for_corrupt_reset = expected_identity.is_none_or(|expected| {
        is_corrupt_reset_eligible_for_datadir(datadir, expected.sync_mode).unwrap_or(false)
    });
    // Strictly read-only mirror of production's corruption-reset identity gate (requires positive
    // chain_id + genesis_hash verification, rejects contradictory readable identity, enforces
    // protected mode & wipe-symlink checks).
    let pure_rust_present = datadir_or_backends_involve_pure_rust(
        datadir,
        Some(&existing_backend),
        policy.backend,
        existing_meta.as_ref(),
    )?;
    let can_auto_reset_corrupt_open = || -> bool {
        policy.auto_reset_on_corrupt
            && (!pure_rust_present || policy.explicit_corrupt_opt_in)
            && mode_eligible_for_corrupt_reset
            && verify_identity_before_reset_readonly(
                datadir,
                expected_identity,
                existing_meta.as_ref(),
                Some(&existing_backend),
                false,
                true,
            )
            .is_ok()
            && validate_identity_symlinks_for_wipe(datadir).is_ok()
            && preflight_pure_rust_history_entries_readonly(datadir).is_ok()
    };

    let mut stored_genesis: Option<ethrex_common::H256> = None;

    if let Some(expected) = expected_identity {
        // 3) Authoritative read-only RocksDB identity check.
        //    Preserves operational/decode errors on canonical genesis regardless of
        //    `--skip-genesis-validation` (only the configured-genesis equality comparison is
        //    waived by `--skip-genesis-validation`).
        match ethrex_storage::inspect_rocksdb_identity_components_read_only(datadir) {
            Ok((cid_res, ghash_res)) => {
                match cid_res {
                    Ok(Some(db_cid)) => {
                        if !skip_genesis_validation && db_cid != expected.chain_id {
                            return Ok(DatadirTransitionAssessment::Refused {
                                reason: format!(
                                    "datadir {} RocksDB records chain_id={db_cid}, mismatching configured chain_id={}",
                                    datadir.display(),
                                    expected.chain_id
                                ),
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if !skip_genesis_validation {
                            if is_rocksdb_read_only_corruption_error(&err)
                                && can_auto_reset_corrupt_open()
                            {
                                return Ok(DatadirTransitionAssessment::PendingReset {
                                    reason: format!(
                                        "datadir {} RocksDB ChainConfig appears corrupt ({err}); startup will auto-reset (auto_reset_on_corrupt=true)",
                                        datadir.display()
                                    ),
                                    pre_open_wipe: false,
                                });
                            }
                            return Ok(DatadirTransitionAssessment::Refused {
                                reason: format!(
                                    "datadir {} RocksDB ChainConfig inspection failed: {err}",
                                    datadir.display()
                                ),
                            });
                        }
                    }
                }
                match ghash_res {
                    Ok(Some(db_ghash)) => {
                        stored_genesis = Some(db_ghash);
                        if !skip_genesis_validation && db_ghash != expected.genesis_hash {
                            return Ok(DatadirTransitionAssessment::Refused {
                                reason: format!(
                                    "datadir {} RocksDB records genesis={db_ghash:#x}, mismatching configured genesis={:#x}",
                                    datadir.display(),
                                    expected.genesis_hash
                                ),
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if is_rocksdb_read_only_corruption_error(&err)
                            && can_auto_reset_corrupt_open()
                        {
                            return Ok(DatadirTransitionAssessment::PendingReset {
                                reason: format!(
                                    "datadir {} RocksDB canonical genesis read failed with corruption ({err}); startup will auto-reset (auto_reset_on_corrupt=true)",
                                    datadir.display()
                                ),
                                pre_open_wipe: false,
                            });
                        }
                        return Ok(DatadirTransitionAssessment::Refused {
                            reason: format!(
                                "datadir {} RocksDB canonical genesis inspection failed: {err}",
                                datadir.display()
                            ),
                        });
                    }
                }
            }
            Err(err) => {
                if is_rocksdb_read_only_corruption_error(&err) && can_auto_reset_corrupt_open() {
                    return Ok(DatadirTransitionAssessment::PendingReset {
                        reason: format!(
                            "datadir {} RocksDB open failed with corruption ({err}); startup will auto-reset (auto_reset_on_corrupt=true)",
                            datadir.display()
                        ),
                        pre_open_wipe: false,
                    });
                }
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "datadir {} RocksDB read-only open failed: {err}",
                        datadir.display()
                    ),
                });
            }
        }

        // 3b) Authoritative read-only RocksDB genesis header, durable head recovery
        //     (`FLUSHED_UPTO_KEY` walk), and forkchoice pointer (`Safe`/`Finalized`) check
        //     (mirrors `Store::add_initial_state_inner` + `Store::anchor_to_durable_head`, applies
        //     regardless of `--skip-genesis-validation`).
        let recovered_rocks_latest = match ethrex_storage::validate_rocksdb_genesis_header_read_only(
            datadir,
        ) {
            Ok(head) => head,
            Err(err) => {
                if is_auto_resettable_open_error(&err) && can_auto_reset_corrupt_open() {
                    return Ok(DatadirTransitionAssessment::PendingReset {
                        reason: format!(
                            "datadir {} RocksDB genesis/durable-head validation failed with corruption ({err}); startup will auto-reset (auto_reset_on_corrupt=true)",
                            datadir.display()
                        ),
                        pre_open_wipe: false,
                    });
                }
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "datadir {} RocksDB genesis/durable-head validation failed: {err}",
                        datadir.display()
                    ),
                });
            }
        };

        // 4) Separate read-only EthrexDB pivot-manifest & state-file integrity check (typed
        //    verdict: empty existing file, < 8192 B, page alignment, EOF-filtered root selection,
        //    physical_root / merkle_root / free-list validation, and pivot recovery retention).
        //    Retains the exact surviving head startup will open for step 5 ancestry validation.
        let retained_ethrexdb_head = if is_ethrexdb_backend(policy.backend) {
            match ethrex_storage::validate_ethrexdb_state_file_readonly(datadir) {
                ethrex_storage::EthrexDbStateIntegrity::Ok { head } => head,
                ethrex_storage::EthrexDbStateIntegrity::CorruptResettable { reason } => {
                    if can_auto_reset_corrupt_open() {
                        return Ok(DatadirTransitionAssessment::PendingReset {
                            reason: format!(
                                "datadir {} EthrexDB state file failed integrity check ({reason}); startup will auto-reset on corrupt open (auto_reset_on_corrupt=true)",
                                datadir.display()
                            ),
                            pre_open_wipe: false,
                        });
                    }
                    return Ok(DatadirTransitionAssessment::Refused {
                        reason: format!(
                            "datadir {} EthrexDB state file failed integrity check: {reason}",
                            datadir.display()
                        ),
                    });
                }
                ethrex_storage::EthrexDbStateIntegrity::HardError { reason } => {
                    return Ok(DatadirTransitionAssessment::Refused {
                        reason: format!(
                            "datadir {} EthrexDB state/pivot validation failed: {reason}",
                            datadir.display()
                        ),
                    });
                }
            }
        } else {
            None
        };

        // 5) Authoritative read-only EthrexDB cross-DB genesis/ancestry check against the exact
        //    surviving/retained head from step 4 (`Store::verify_v2_genesis_compatibility` runs
        //    at `initializers.rs:2012-2014` BEFORE the crash-loop circuit breaker).
        let cross_db_genesis = if skip_genesis_validation {
            stored_genesis.unwrap_or(expected.genesis_hash)
        } else {
            expected.genesis_hash
        };
        if let Some((_pivot, d_num, d_hash, d_root)) = retained_ethrexdb_head {
            match ethrex_storage::verify_ethrexdb_head_ancestry_at_latest_read_only(
                datadir,
                d_num,
                d_hash,
                d_root,
                cross_db_genesis,
                recovered_rocks_latest,
            ) {
                Ok(()) => {}
                Err(err @ StoreError::IncompatibleChainConfig) => {
                    return Ok(DatadirTransitionAssessment::Refused {
                        reason: format!(
                            "datadir {} EthrexDB head ancestry does not match canonical genesis ({cross_db_genesis:#x}): {err}",
                            datadir.display()
                        ),
                    });
                }
                Err(err) => {
                    // `Store::verify_v2_genesis_compatibility` runs at `initializers.rs:2013`
                    // OUTSIDE the corrupt-open auto-recovery handler; any error aborts startup.
                    return Ok(DatadirTransitionAssessment::Refused {
                        reason: format!(
                            "datadir {} EthrexDB head ancestry inspection failed: {err}",
                            datadir.display()
                        ),
                    });
                }
            }
        }

        // 6) Crash-loop circuit-breaker eligibility (mirrors `initializers.rs:2020-2060`, which
        //    runs AFTER `verify_v2_genesis_compatibility` and BEFORE `reconcile_v2_head_on_startup`).
        let out_of_band_genesis =
            stored_genesis.is_some_and(|actual| actual != expected.genesis_hash);
        let corrupt_reset_eligible = !out_of_band_genesis && mode_eligible_for_corrupt_reset;
        if corrupt_reset_eligible
            && let Some((prior_failures, threshold)) = crash_loop_threshold_reached(
                datadir,
                policy.auto_reset_on_corrupt,
                policy.max_boot_failures,
            )
        {
            if let Err(err) = validate_identity_symlinks_for_wipe(datadir)
                .and_then(|()| preflight_pure_rust_history_entries_readonly(datadir))
            {
                return Ok(DatadirTransitionAssessment::Refused {
                    reason: format!(
                        "datadir {} reached crash-loop threshold ({prior_failures}/{threshold}), but startup will refuse automatic wipe: {err}",
                        datadir.display()
                    ),
                });
            }
            return Ok(DatadirTransitionAssessment::PendingReset {
                reason: format!(
                    "datadir {} has {prior_failures} recorded consecutive boot failure(s) (threshold={threshold}) with auto_reset_on_corrupt=true; next startup will trigger crash-loop wipe and resync",
                    datadir.display()
                ),
                pre_open_wipe: false,
            });
        }

        // 7) Post-open EthrexDB head reconciliation check (mirrors `initializers.rs:2661` /
        //    `Store::reconcile_v2_head_on_startup`, which runs AFTER crash-loop evaluation and
        //    is NOT wrapped in corrupt-open auto-recovery — errors abort startup deterministically).
        if is_ethrexdb_backend(policy.backend)
            && let Err(err) = ethrex_storage::validate_v2_reconcile_head_read_only(
                datadir,
                retained_ethrexdb_head.map(|(_, n, h, r)| (n, h, r)),
                recovered_rocks_latest,
            )
        {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "datadir {} EthrexDB head reconciliation failed: {err}",
                    datadir.display()
                ),
            });
        }

        return Ok(DatadirTransitionAssessment::Ready);
    }

    // No `expected_identity` (e.g. caller passed `None` in direct unit test): still evaluate
    // crash-loop circuit breaker if eligible.
    if mode_eligible_for_corrupt_reset
        && let Some((prior_failures, threshold)) = crash_loop_threshold_reached(
            datadir,
            policy.auto_reset_on_corrupt,
            policy.max_boot_failures,
        )
    {
        if let Err(err) = validate_identity_symlinks_for_wipe(datadir) {
            return Ok(DatadirTransitionAssessment::Refused {
                reason: format!(
                    "datadir {} reached crash-loop threshold ({prior_failures}/{threshold}), but startup will refuse automatic wipe: {err}",
                    datadir.display()
                ),
            });
        }
        return Ok(DatadirTransitionAssessment::PendingReset {
            reason: format!(
                "datadir {} has {prior_failures} recorded consecutive boot failure(s) (threshold={threshold}) with auto_reset_on_corrupt=true; next startup will trigger crash-loop wipe and resync",
                datadir.display()
            ),
            pre_open_wipe: false,
        });
    }

    Ok(DatadirTransitionAssessment::Ready)
}

pub fn resolve_l1_storage_policy(
    datadir: &Path,
    is_memory: bool,
    explicit_backend: Option<&str>,
    syncmode: &SyncMode,
    dev: bool,
) -> Result<L1StoragePolicy, StoreError> {
    resolve_l1_storage_policy_with_config(
        datadir,
        is_memory,
        explicit_backend,
        syncmode,
        dev,
        &crate::config::SelfHealConfig::default(),
    )
}

/// Resolves the effective L1 storage policy with optional `ethrex.toml` `[storage.self_heal]`
/// defaults. Explicit `ETHREX_AUTO_RESET_*` / `ETHREX_MAX_BOOT_FAILURES` / `ETHREX_DATA_EPOCH`
/// environment variables always take precedence over TOML values.
pub fn resolve_l1_storage_policy_with_config(
    datadir: &Path,
    is_memory: bool,
    explicit_backend: Option<&str>,
    syncmode: &SyncMode,
    dev: bool,
    self_heal: &crate::config::SelfHealConfig,
) -> Result<L1StoragePolicy, StoreError> {
    let env_mismatch =
        env_flag_override("ETHREX_AUTO_RESET_ON_MISMATCH")?.or(self_heal.auto_reset_on_mismatch);
    let env_corrupt =
        env_flag_override("ETHREX_AUTO_RESET_ON_CORRUPT")?.or(self_heal.auto_reset_on_corrupt);
    let env_max_raw = read_env_utf8_strict("ETHREX_MAX_BOOT_FAILURES")?;
    let max_boot_failures = match env_max_raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => parse_max_boot_failures(Some(raw))?,
        None => self_heal
            .max_boot_failures
            .unwrap_or(DEFAULT_MAX_BOOT_FAILURES),
    };
    let env_epoch = requested_data_epoch_from_env_or_config(self_heal)?;
    resolve_l1_storage_policy_with_inputs(
        datadir,
        is_memory,
        explicit_backend,
        syncmode,
        dev,
        compiled_default_l1_snap_is_ethrexdb(),
        compiled_linux_l1_auto_transition_supported(),
        cfg!(feature = "ethrexdb"),
        COMPILED_DATA_EPOCH,
        env_epoch,
        env_mismatch,
        env_corrupt,
        max_boot_failures,
    )
}

/// Deterministic policy resolver used by [`resolve_l1_storage_policy`] and unit tests to exercise
/// Linux/non-Linux, `--features ethrexdb`/default, forward cutover, reverse rollback, epoch bump,
/// and `--syncmode full` auto-detection without mutating process environment variables.
#[allow(clippy::too_many_arguments)]
pub fn resolve_l1_storage_policy_with_inputs(
    datadir: &Path,
    is_memory: bool,
    explicit_backend: Option<&str>,
    syncmode: &SyncMode,
    dev: bool,
    compiled_snap_default_ethrexdb: bool,
    linux_l1_auto_transition_supported: bool,
    ethrexdb_compiled: bool,
    compiled_data_epoch: &str,
    env_data_epoch: Option<String>,
    env_auto_reset_on_mismatch: Option<bool>,
    env_auto_reset_on_corrupt: Option<bool>,
    max_boot_failures: u32,
) -> Result<L1StoragePolicy, StoreError> {
    let explicit_trimmed = explicit_backend.map(str::trim).filter(|s| !s.is_empty());
    let is_default_backend = explicit_trimmed.is_none();
    let is_l1_snap_production =
        !is_memory && matches!(syncmode, SyncMode::Snap | SyncMode::Witness) && !dev;
    let explicit_mismatch_opt_in = env_auto_reset_on_mismatch == Some(true);

    let mut auto_detected_existing_backend = false;
    let mut keeps_existing_rocksdb = false;
    let mut preserved_existing_epoch: Option<String> = None;

    let backend: &'static str = if let Some(raw) = explicit_trimmed {
        let normalized = normalize_storage_backend_name(Some(raw))?;
        // Preserve an existing matching datadir's (or interrupted transition marker's) target
        // epoch when the operator explicitly selects `--storage-backend <same>` without setting
        // `ETHREX_DATA_EPOCH`.
        if !is_memory {
            if path_exists_checked(&datadir.join(TRANSITION_MARKER_FILENAME))? {
                let marker = read_transition_marker_strict(datadir)?;
                if normalize_persisted_backend_name(&marker.target_backend)? == normalized {
                    preserved_existing_epoch = marker.target_epoch;
                }
            } else {
                let (existing_backend, existing_epoch, _) = detect_existing_datadir_state(datadir)?;
                if existing_backend.as_deref() == Some(normalized) {
                    preserved_existing_epoch = existing_epoch;
                }
            }
        }
        normalized
    } else if is_memory {
        "rocksdb"
    } else if is_l1_snap_production {
        let compiled_default = if compiled_snap_default_ethrexdb {
            "ethrexdb"
        } else {
            "rocksdb"
        };
        if path_exists_checked(&datadir.join(TRANSITION_MARKER_FILENAME))? {
            // An authorized reset was interrupted and its files are partly gone: finish it.
            compiled_default
        } else {
            let (existing_backend, existing_epoch, _) = detect_existing_datadir_state(datadir)?;
            match existing_backend.as_deref() {
                // Replacing RocksDB state needs the explicit opt-in.
                Some("rocksdb") if compiled_default == "rocksdb" || !explicit_mismatch_opt_in => {
                    auto_detected_existing_backend = true;
                    keeps_existing_rocksdb = compiled_default != "rocksdb";
                    preserved_existing_epoch = existing_epoch;
                    "rocksdb"
                }
                // Kept as is, except that a build whose default is EthrexDB asks for its own epoch.
                // A datadir created with an explicit `--storage-backend ethrexdb` has none, which
                // is not an older epoch: keep it when the flag is dropped.
                Some("ethrexdb")
                    if ethrexdb_compiled
                        && (compiled_default != "ethrexdb" || existing_epoch.is_none()) =>
                {
                    auto_detected_existing_backend = true;
                    preserved_existing_epoch = existing_epoch;
                    "ethrexdb"
                }
                _ => compiled_default,
            }
        }
    } else {
        // `--syncmode full` or `--dev` without explicit `--storage-backend`:
        // NEVER auto-wipe an existing full/archive/prover/dev datadir. Auto-detect any existing
        // RocksDB or EthrexDB datadir on disk and open it safely in place.
        let marker_present = path_exists_checked(&datadir.join(TRANSITION_MARKER_FILENAME))?;
        if marker_present {
            // Preserve the validated interrupted-transition marker's recorded target backend and
            // target epoch when full/dev backend selection depends on datadir detection so
            // resuming an interrupted explicit transition never silently flips backend or drops
            // its recorded epoch.
            let marker = read_transition_marker_strict(datadir)?;
            let target = normalize_persisted_backend_name(&marker.target_backend)?;
            if is_ethrexdb_backend(target) && !ethrexdb_compiled {
                return Err(StoreError::Custom(format!(
                    "interrupted transition marker in {} targets '{target}', but this binary was compiled without the `ethrexdb` feature",
                    datadir.display()
                )));
            }
            preserved_existing_epoch = marker.target_epoch;
            target
        } else {
            let (existing_backend, existing_epoch, _) = detect_existing_datadir_state(datadir)?;
            match existing_backend.as_deref() {
                Some("rocksdb") => {
                    auto_detected_existing_backend = true;
                    preserved_existing_epoch = existing_epoch;
                    "rocksdb"
                }
                Some("ethrexdb") if ethrexdb_compiled => {
                    auto_detected_existing_backend = true;
                    preserved_existing_epoch = existing_epoch;
                    "ethrexdb"
                }
                Some("ethrexdb-pure") if ethrexdb_compiled => {
                    auto_detected_existing_backend = true;
                    preserved_existing_epoch = existing_epoch;
                    "ethrexdb-pure"
                }
                _ => "rocksdb",
            }
        }
    };

    let normalized_env_epoch = env_data_epoch
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let data_epoch = match normalized_env_epoch {
        Some(explicit) => Some(explicit),
        None if auto_detected_existing_backend
            || !is_default_backend
            || preserved_existing_epoch.is_some() =>
        {
            preserved_existing_epoch
        }
        None if is_default_backend && is_l1_snap_production && backend == "ethrexdb" => {
            Some(compiled_data_epoch.to_string())
        }
        None => None,
    };

    // Reset by default (data-epoch change, corruption) ONLY on implicit default Linux L1 snap-sync
    // `ethrexdb` deployments. RocksDB state never gets here without the opt-in: the backend above
    // stays `rocksdb`. An explicit `--storage-backend ethrexdb` remains opt-in via
    // `ETHREX_AUTO_RESET_ON_MISMATCH=1` / `ETHREX_AUTO_RESET_ON_CORRUPT=1`.
    let default_auto_reset = linux_l1_auto_transition_supported
        && is_default_backend
        && is_l1_snap_production
        && backend == "ethrexdb";
    // Full-sync (and archive) datadirs are never reset, whatever the operator set.
    let mismatch_reset_allowed = dev || *syncmode != SyncMode::Full;
    let auto_reset_on_mismatch =
        mismatch_reset_allowed && env_auto_reset_on_mismatch.unwrap_or(default_auto_reset);
    let auto_reset_on_corrupt = env_auto_reset_on_corrupt.unwrap_or(default_auto_reset);
    let explicit_corrupt_opt_in = env_auto_reset_on_corrupt == Some(true);

    Ok(L1StoragePolicy {
        backend,
        is_default_backend,
        auto_detected_existing_backend,
        keeps_existing_rocksdb,
        explicit_mismatch_opt_in: mismatch_reset_allowed && explicit_mismatch_opt_in,
        explicit_corrupt_opt_in,
        data_epoch,
        auto_reset_on_mismatch,
        auto_reset_on_corrupt,
        max_boot_failures: max_boot_failures.max(1),
    })
}

/// Operator notice for a datadir kept on RocksDB ([`L1StoragePolicy::keeps_existing_rocksdb`]),
/// shared by startup and `ethrex doctor`.
pub fn existing_rocksdb_kept_notice(datadir: &Path) -> String {
    format!(
        "existing RocksDB datadir {} is kept and opened in place: nothing is deleted and no resync is needed. \
         New Linux L1 snap-sync datadirs use EthrexDB v6. To migrate, start with an empty --datadir, or start once with \
         ETHREX_AUTO_RESET_ON_MISMATCH=1, which deletes this database (node keys, JWT secret, peers and logs are kept) \
         and snap-syncs again. A full-sync datadir is never reset this way: one that v35 or later has opened with \
         --syncmode full, or one from v34 that stores the body of block 1. \
         To stay on RocksDB without this warning, set --storage-backend rocksdb",
        datadir.display()
    )
}

/// How to open a refused database in place.
///
/// It must name the backend. An explicit `--storage-backend` keeps the stored data epoch and turns
/// the default resets off, while a Linux L1 snap-sync node without it asks for its own epoch and
/// resets an EthrexDB datadir that has another one.
fn keep_database_remedy(existing_backend: &str, ethrexdb_compiled: bool) -> String {
    let build = if is_ethrexdb_backend(existing_backend) && !ethrexdb_compiled {
        "use an ethrex build compiled with `--features ethrexdb`, such as the Linux L1 release binary or Docker image, and "
    } else {
        ""
    };
    format!(
        "To keep this database, {build}start with --storage-backend {existing_backend} and ETHREX_DATA_EPOCH unset \
         (also `data_epoch` in ethrex.toml)"
    )
}

/// What the operator can do about a backend or data-epoch mismatch that startup refused.
fn mismatch_remedy(
    existing_backend: &str,
    ethrexdb_compiled: bool,
    sync_mode: Option<&str>,
) -> String {
    let keep = keep_database_remedy(existing_backend, ethrexdb_compiled);
    let migrate = if sync_mode == Some("full") {
        "Full-sync datadirs are never reset automatically: to migrate, use an empty --datadir or run `ethrex removedb`"
    } else {
        "To migrate, use an empty --datadir, or start once with ETHREX_AUTO_RESET_ON_MISMATCH=1 to delete this database and resync"
    };
    format!("{keep}. {migrate}")
}

/// Whether a datadir of this sync mode is off limits to an automatic reset. `full` always is;
/// other non-snap modes need the explicit mismatch opt-in.
fn is_reset_protected_mode(mode: &str, explicit_mismatch_opt_in: bool) -> bool {
    mode == "full" || (mode != "snap" && !explicit_mismatch_opt_in)
}

/// Refusal for a datadir whose recorded sync mode is protected ([`is_reset_protected_mode`]).
fn protected_datadir_error(datadir: &Path, existing_backend: &str, prev_mode: &str) -> StoreError {
    let keep = keep_database_remedy(existing_backend, cfg!(feature = "ethrexdb"));
    let migrate = if prev_mode == "full" {
        "Full-sync datadirs are never reset automatically: to migrate, use an empty --datadir or run `ethrex removedb`"
    } else {
        "To delete it and resync, set ETHREX_AUTO_RESET_ON_MISMATCH=1"
    };
    StoreError::Custom(format!(
        "datadir {} was initialized in '{prev_mode}' mode; refusing automatic snap transition. {keep}. {migrate}",
        datadir.display()
    ))
}

/// Refusal for a RocksDB datadir without a recorded sync mode that has the full block history.
fn full_history_datadir_error(datadir: &Path) -> StoreError {
    StoreError::Custom(format!(
        "datadir {} has no recorded sync mode, but it stores the body of block 1, so it has the full block history, \
         as full-sync and archive nodes do; refusing automatic reset. {}. \
         To migrate, use an empty --datadir or run `ethrex removedb`",
        datadir.display(),
        keep_database_remedy("rocksdb", cfg!(feature = "ethrexdb"))
    ))
}

/// Refuses to reset a datadir with schema version 0 or one newer than this binary knows for the
/// backend that wrote it.
///
/// RocksDB datadirs stop at `STORE_SCHEMA_VERSION`. EthrexDB ones already use the next number, but
/// a RocksDB datadir that has it was written by a later release.
fn check_known_schema_version(
    datadir: &Path,
    existing_backend: Option<&str>,
) -> Result<(), StoreError> {
    let expected = if existing_backend.is_some_and(is_ethrexdb_backend) {
        ethrex_storage::ETHREXDB_STORE_SCHEMA_VERSION
    } else {
        ethrex_storage::STORE_SCHEMA_VERSION
    };
    match ethrex_storage::store::read_store_schema_version(datadir)? {
        Some(found) if !(1..=expected).contains(&found) => {
            Err(StoreError::IncompatibleDBVersion { found, expected })
        }
        _ => Ok(()),
    }
}

/// Returns `true` for any EthrexDB-backed L1 storage engine (`"ethrexdb"` hybrid or
/// `"ethrexdb-pure"` zero-RocksDB pure-Rust).
pub fn is_ethrexdb_backend(backend: &str) -> bool {
    matches!(backend, "ethrexdb" | "ethrexdb-pure")
}

/// Returns `true` when either side of a backend transition is the opt-in `"ethrexdb-pure"`
/// backend. Implicit default snap-sync auto-transitions MUST NEVER silently wipe an
/// `"ethrexdb-pure"` datadir (or wipe another datadir into `"ethrexdb-pure"`) without explicit
/// operator opt-in (`ETHREX_AUTO_RESET_ON_MISMATCH=1` or `[storage.self_heal]
/// auto_reset_on_mismatch = true`).
fn backend_transition_involves_pure_rust(existing: Option<&str>, requested: &str) -> bool {
    existing == Some("ethrexdb-pure") || requested == "ethrexdb-pure"
}

/// Returns `true` if `datadir` contains any pure-Rust history/staging/trash directories or
/// persisted `ethrexdb-pure` storage metadata, propagating all filesystem enumeration and
/// lock-safe read errors.
pub fn datadir_has_pure_rust_evidence(datadir: &Path) -> Result<bool, StoreError> {
    if let Some(raw) =
        ethrex_storage::read_datadir_regular_file_safe(datadir, STORAGE_META_FILENAME)?
        && let Ok(meta) = serde_json::from_slice::<StorageDatadirMeta>(&raw)
        && meta.backend.trim().eq_ignore_ascii_case("ethrexdb-pure")
    {
        return Ok(true);
    }
    let entries = match fs::read_dir(datadir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to enumerate {} while checking pure-Rust evidence: {e}",
                datadir.display()
            )));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|e| {
            StoreError::Custom(format!(
                "failed to read entry in {} while checking pure-Rust evidence: {e}",
                datadir.display()
            ))
        })?;
        if let Some(name) = entry.file_name().to_str()
            && (name == ethrex_storage::CHAIN_HISTORY_SUBDIR
                || name == ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR
                || ethrex_storage::is_pure_rust_history_init_dirname(name))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn datadir_or_backends_involve_pure_rust(
    datadir: &Path,
    existing_backend: Option<&str>,
    requested_backend: &str,
    existing_meta: Option<&StorageDatadirMeta>,
) -> Result<bool, StoreError> {
    if backend_transition_involves_pure_rust(existing_backend, requested_backend)
        || existing_meta.is_some_and(|m| m.backend == "ethrexdb-pure")
    {
        return Ok(true);
    }
    datadir_has_pure_rust_evidence(datadir)
}

/// Returns `true` if ANY side of an interrupted transition (the marker's recorded `source_backend`
/// or `target_backend`, the current `requested_backend`, surviving storage metadata, or surviving
/// pure-Rust history/staging/trash directories on disk) is `"ethrexdb-pure"`.
fn marker_or_datadir_involves_pure_rust(
    datadir: &Path,
    marker: &TransitionMarker,
    requested_backend: &str,
) -> Result<bool, StoreError> {
    let target = normalize_persisted_backend_name(&marker.target_backend)?;
    if backend_transition_involves_pure_rust(Some(target), requested_backend) {
        return Ok(true);
    }
    if let Some(src_raw) = marker.source_backend.as_deref()
        && normalize_persisted_backend_name(src_raw)? == "ethrexdb-pure"
    {
        return Ok(true);
    }
    datadir_has_pure_rust_evidence(datadir)
}

/// Shared authorization predicate used by BOTH startup and `ethrex doctor` for interrupted
/// transition markers involving `ethrexdb-pure`: requires explicit operator opt-in regardless of
/// whether the marker kind is `Mismatch` (`explicit_mismatch_opt_in`) or `Corrupt`
/// (`explicit_corrupt_opt_in`), and forbids silent retargeting without `explicit_mismatch_opt_in`.
fn authorize_pure_rust_transition_resume(
    datadir: &Path,
    marker: &TransitionMarker,
    requested_backend: &str,
    pure_rust_involved: bool,
    explicit_mismatch_opt_in: bool,
    explicit_corrupt_opt_in: bool,
) -> Result<Option<String>, StoreError> {
    if !pure_rust_involved {
        return Ok(None);
    }
    let marker_target = normalize_persisted_backend_name(&marker.target_backend)?;
    if marker_target != requested_backend && !explicit_mismatch_opt_in {
        return Ok(Some(format!(
            "interrupted transition marker in {} targets backend '{marker_target}', which conflicts with requested backend '{requested_backend}'; refusing to silently retarget without explicit auto_reset_on_mismatch authorization",
            datadir.display()
        )));
    }
    match marker.reset_kind {
        TransitionKind::Mismatch if !explicit_mismatch_opt_in => Ok(Some(format!(
            "interrupted mismatch transition marker in {} involves opt-in backend 'ethrexdb-pure' (marker source={:?}, target='{marker_target}', requested='{requested_backend}'); refusing automatic resume without explicit auto_reset_on_mismatch authorization",
            datadir.display(),
            marker.source_backend
        ))),
        TransitionKind::Corrupt if !explicit_corrupt_opt_in => Ok(Some(format!(
            "interrupted corrupt transition marker in {} involves opt-in backend 'ethrexdb-pure' (marker source={:?}, target='{marker_target}', requested='{requested_backend}'); refusing automatic resume without explicit auto_reset_on_corrupt authorization",
            datadir.display(),
            marker.source_backend
        ))),
        _ => Ok(None),
    }
}

/// Strictly validates a persisted storage backend identifier from on-disk metadata or transition
/// markers. Rejects empty, whitespace-only, or unknown backend names so malformed metadata can
/// never masquerade as a backend transition or normalize to `"rocksdb"`.
fn normalize_persisted_backend_name(raw: &str) -> Result<&'static str, StoreError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("rocksdb") {
        Ok("rocksdb")
    } else if trimmed.eq_ignore_ascii_case("ethrexdb") {
        Ok("ethrexdb")
    } else if trimmed.eq_ignore_ascii_case("ethrexdb-pure") {
        Ok("ethrexdb-pure")
    } else {
        Err(StoreError::Custom(format!(
            "invalid persisted storage backend '{raw}'; expected 'rocksdb', 'ethrexdb', or 'ethrexdb-pure'"
        )))
    }
}

pub fn normalize_storage_backend_name(raw: Option<&str>) -> Result<&'static str, StoreError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok("rocksdb"),
        Some(v) if v.eq_ignore_ascii_case("rocksdb") => Ok("rocksdb"),
        Some(v) if v.eq_ignore_ascii_case("ethrexdb") => Ok("ethrexdb"),
        Some(v) if v.eq_ignore_ascii_case("ethrexdb-pure") => Ok("ethrexdb-pure"),
        Some(other) => Err(StoreError::Custom(format!(
            "unknown storage backend '{other}'; expected 'rocksdb', 'ethrexdb', or 'ethrexdb-pure'"
        ))),
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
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
    let tmp_name = format!(
        "{}.tmp.{}.{nanos}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("atomic"),
        std::process::id()
    );
    let tmp = path.with_file_name(tmp_name);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    io::Write::write_all(&mut file, &bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

pub fn read_storage_meta_checked(datadir: &Path) -> Result<Option<StorageDatadirMeta>, StoreError> {
    let path = datadir.join(STORAGE_META_FILENAME);
    match ethrex_storage::read_datadir_regular_file_safe(datadir, STORAGE_META_FILENAME) {
        Ok(Some(raw)) => {
            let mut meta: StorageDatadirMeta = serde_json::from_slice(&raw).map_err(|e| {
                StoreError::Custom(format!(
                    "failed to parse storage metadata {}: {e} (refusing automatic mismatch reset)",
                    path.display()
                ))
            })?;
            // Reject blank, whitespace-only, unknown, or corrupted persisted backend/sync_mode
            // values up front so malformed metadata can never masquerade as a backend transition
            // and trigger automatic database deletion.
            meta.backend = normalize_persisted_backend_name(&meta.backend)?.to_string();
            if let Some(mode) = meta.sync_mode.as_deref()
                && !matches!(mode, "snap" | "full" | "dev" | "l2")
            {
                return Err(StoreError::Custom(format!(
                    "invalid sync_mode '{mode}' in storage metadata {} (refusing automatic mismatch reset)",
                    path.display()
                )));
            }
            Ok(Some(meta))
        }
        Ok(None) => Ok(None),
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
    ethrex_storage::read_datadir_regular_file_safe(datadir, BOOT_FAILURES_FILENAME)
        .ok()
        .flatten()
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
/// Delegates to the centralized, fallible, no-follow [`ethrex_storage::inspect_datadir_layout`]
/// classifier so startup, self-heal, doctor, offline commands, L2, and `Store::open` enforce
/// identical layout rules.
pub fn detect_existing_datadir_state(
    datadir: &Path,
) -> Result<(Option<String>, Option<String>, bool), StoreError> {
    let meta = read_storage_meta_checked(datadir)?;
    let meta_present = meta.is_some();
    let layout = ethrex_storage::inspect_datadir_layout(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "backend detection failed for {} ({e}) (refusing automatic mismatch reset)",
            datadir.display()
        ))
    })?;

    if meta.as_ref().is_some_and(|m| m.backend == "ethrexdb-pure") && layout.has_rocksdb_files {
        return Err(StoreError::Custom(format!(
            "datadir {} has persisted pure-Rust storage metadata alongside RocksDB artifacts (refusing ambiguous backend classification)",
            datadir.display()
        )));
    }

    let backend = if layout.has_any_pure_rust() {
        Some("ethrexdb-pure".to_string())
    } else if layout.has_ethrexdb_files {
        if meta.as_ref().is_some_and(|m| m.backend == "ethrexdb-pure") {
            Some("ethrexdb-pure".to_string())
        } else {
            Some("ethrexdb".to_string())
        }
    } else if layout.has_substantive_rocksdb_files {
        Some(match meta.as_ref().map(|m| m.backend.as_str()) {
            Some("ethrexdb") => "ethrexdb".to_string(),
            _ => "rocksdb".to_string(),
        })
    } else if layout.has_schema_metadata {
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

/// Conservative L2 artifact detector used to REFUSE L1 automatic transitions on any datadir
/// containing rollup or checkpoint artifacts.
fn is_l2_artifact_name(name: &str) -> bool {
    name.starts_with("rollup_store") || name.starts_with("checkpoint_batch_")
}

/// Narrow L2 artifact deletion predicate used ONLY by explicit `ethrex removedb` / `--removedb`.
/// Strictly targets known ethrex L2 store and checkpoint filenames (`checkpoint_batch_<digits>`
/// with no extra suffixes) so unrelated operator files or backups such as `rollup_store_backup`,
/// `rollup_store_notes.txt`, `checkpoint_batch_42.backup`, or `checkpoint_batch_42.notes.txt`
/// are NEVER deleted.
fn is_explicit_removedb_l2_artifact(name: &str) -> bool {
    matches!(
        name,
        "rollup_store"
            | "rollup_store-wal"
            | "rollup_store-shm"
            | "rollup_store-journal"
            | "rollup_store.db"
            | "rollup_store.sqlite"
            | "rollup_store.sqlite-wal"
            | "rollup_store.sqlite-shm"
            | "rollup_store.sqlite-journal"
    ) || name
        .strip_prefix("checkpoint_batch_")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Returns `true` when `datadir` contains L2 rollup or batch-checkpoint artifacts, which an L1
/// automatic transition/reset MUST NEVER erase.
pub fn has_l2_datadir_artifacts(datadir: &Path) -> Result<bool, StoreError> {
    match fs::read_dir(datadir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to enumerate {} while checking L2 artifacts: {e}",
                        datadir.display()
                    ))
                })?;
                if entry.file_name().to_str().is_some_and(is_l2_artifact_name) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StoreError::Custom(format!(
            "failed to read datadir {} while checking L2 artifacts: {e}",
            datadir.display()
        ))),
    }
}

fn is_two_dot_separated_digits(s: &str) -> bool {
    let Some((a, b)) = s.split_once('.') else {
        return false;
    };
    !a.is_empty()
        && a.bytes().all(|b| b.is_ascii_digit())
        && !b.is_empty()
        && b.bytes().all(|b| b.is_ascii_digit())
}

/// Matches the exact warm-start checkpoint temp format written by `warm_start.rs`:
/// `.warm_start_keys.bin.<pid>.<16hex>.<seq>.tmp`.
fn is_warm_start_temp_filename(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix(".warm_start_keys.bin.")
        .and_then(|s| s.strip_suffix(".tmp"))
    else {
        return false;
    };
    let mut parts = middle.split('.');
    let (Some(pid), Some(nonce), Some(seq), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && nonce.len() == 16
        && nonce.bytes().all(|b| b.is_ascii_hexdigit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
}

fn is_protected_operator_filename(name: &str) -> bool {
    matches!(
        name,
        DATADIR_LOCK_FILENAME
            | TRANSITION_MARKER_FILENAME
            | "jwt.hex"
            | "jwtsecret"
            | "node.key"
            | "nodekey"
            | "node_config.json"
    ) || name.starts_with("peers")
        || name.starts_with("nodekey.")
        || name.starts_with("ethrex_")
            && name != STORAGE_META_FILENAME
            && name != BOOT_FAILURES_FILENAME
            && !name
                .strip_prefix("ethrex_storage_meta.json.tmp.")
                .is_some_and(is_two_dot_separated_digits)
            && !name
                .strip_prefix("ethrex_boot_failures.json.tmp.")
                .is_some_and(is_two_dot_separated_digits)
}

fn is_wipeable_db_file(name: &str) -> bool {
    // Preserve `<datadir>/LOCK` (the native RocksDB writer lock inode) alongside
    // `.ethrex_datadir.lock` and `.ethrex_transition_in_progress` so our held
    // `RocksDbNativeLockGuard` maintains continuous OS-enforced ownership throughout the wipe
    // and an older running binary can never create a fresh `LOCK` inode mid-deletion.
    if name == "LOCK" || is_protected_operator_filename(name) || is_l2_artifact_name(name) {
        return false;
    }
    ethrex_storage::is_ethrexdb_artifact_filename(name)
        || matches!(
            name,
            "metadata.json"
                | "metadata.json.tmp"
                | "store_metadata.json"
                | STORAGE_META_FILENAME
                | BOOT_FAILURES_FILENAME
                | "CURRENT"
                | "CURRENT.dbtmp"
                | "IDENTITY"
                | "LOG"
                | "warm_start_keys.bin"
        )
        || name
            .strip_prefix("metadata.json.tmp.")
            .is_some_and(is_two_dot_separated_digits)
        || name
            .strip_prefix("ethrex_storage_meta.json.tmp.")
            .is_some_and(is_two_dot_separated_digits)
        || name
            .strip_prefix("ethrex_boot_failures.json.tmp.")
            .is_some_and(is_two_dot_separated_digits)
        || name
            .strip_prefix(".ethrex_transition_in_progress.tmp.")
            .is_some_and(is_two_dot_separated_digits)
        || name
            .strip_prefix(".ethrexdb_io_probe.")
            .is_some_and(is_two_dot_separated_digits)
        || is_warm_start_temp_filename(name)
        // Exact shared RocksDB artifact grammar (`CURRENT`, `IDENTITY`, `LOG`, `LOG.old.<digits>`,
        // `MANIFEST-<digits>`, `OPTIONS-<digits>`, and numeric `.sst`/`.log`/`.blob`/`.dbtmp`/
        // `.ldb`) so detection and deletion can NEVER disagree and operator backups like
        // `LOG.old.backup` or `peers.blob` are never touched.
        || ethrex_storage::is_rocksdb_artifact_filename(name)
}

fn is_wipeable_db_dir(name: &str) -> bool {
    if is_l2_artifact_name(name) {
        return false;
    }
    matches!(
        name,
        "snap1_flat_staging"
            | "snap1_trie_scratch"
            | "snap_code_hashes"
            | "account_state_snapshots"
            | "account_storages_snapshots"
            | "bytecode_hashes_snapshots"
            | "state_trie_leaves_snapshots"
            | "temp_acc_dir"
            | "temp_storage_dir"
    ) || name == ethrex_storage::CHAIN_HISTORY_SUBDIR
        || name == ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR
        || ethrex_storage::is_pure_rust_history_init_dirname(name)
        || ethrex_p2p::sync::is_retired_staging_trash_name(name)
}

/// Removes ONLY database, EthrexDB, and snap-sync state artifacts inside `lock.datadir()`,
/// strictly preserving node identity, secrets (`jwt.hex`, `node.key`, `nodekey`,
/// `node_config.json`, `peers*`, `ethrex_*.log`), L2 rollup/checkpoint artifacts, the active
/// `.ethrex_datadir.lock`, `<datadir>/LOCK`, and any in-progress `.ethrex_transition_in_progress`
/// marker.
///
/// Private primitive requiring BOTH `&DatadirLock` AND `&RocksDbNativeLockGuard` so no external
/// caller can erase a datadir without native RocksDB locking, identity validation, and
/// crash-atomic transition markers.
fn normalize_path_preserving_leaf_local(path: &Path) -> PathBuf {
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
        if let Ok(canon_parent) = fs::canonicalize(parent) {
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

/// Walks every intermediate lexical prefix AND every symlink hop (up to 40 hops) starting from
/// `datadir/<identity_filename>` component-by-component, propagating traversal errors (other than
/// `NotFound`) and failing if any intermediate directory symlink or ultimate target lies inside a
/// wipeable or explicit-L2 path of `datadir` (e.g. `nodekey -> alias/key`, `alias ->
/// snap1_trie_scratch/secrets`, `snap1_trie_scratch/secrets -> /external`).
///
/// Shared by BOTH automatic transitions (pre-marker AND pre-delete) AND explicit `removedb`.
fn ensure_identity_symlink_hops_outside_wipe_targets(
    datadir: &Path,
    identity_filename: &str,
) -> io::Result<()> {
    let start_path = datadir.join(identity_filename);
    let sym_meta = match fs::symlink_metadata(&start_path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !sym_meta.file_type().is_symlink() {
        return Ok(());
    }
    let norm_datadir = fs::canonicalize(datadir).unwrap_or_else(|_| {
        if datadir.is_absolute() {
            datadir.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(datadir))
                .unwrap_or_else(|_| datadir.to_path_buf())
        }
    });
    let first_target = fs::read_link(&start_path)?;
    let initial_resolved = if first_target.is_absolute() {
        first_target
    } else {
        norm_datadir.join(first_target)
    };
    let mut prefix = PathBuf::new();
    let mut remaining_comps: Vec<std::ffi::OsString> = initial_resolved
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let mut hops = 1usize;
    let mut idx = 0usize;
    while idx < remaining_comps.len() {
        let comp = &remaining_comps[idx];
        if comp == std::ffi::OsStr::new("..") {
            match fs::symlink_metadata(&prefix) {
                Ok(meta) if meta.is_dir() => {
                    prefix.pop();
                    idx += 1;
                    continue;
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing datadir wipe: identity symlink {identity_filename} traverses '..' through non-directory {}",
                            prefix.display()
                        ),
                    ));
                }
                Err(e) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing datadir wipe: identity symlink {identity_filename} contains unresolved parent traversal ('..') through {}: {e}",
                            prefix.display()
                        ),
                    ));
                }
            }
        }
        prefix.push(comp);
        let check_prefix = normalize_path_preserving_leaf_local(&prefix);
        if let Ok(rel) = check_prefix.strip_prefix(&norm_datadir)
            && let Some(first) = rel.components().next().and_then(|c| c.as_os_str().to_str())
            && (is_wipeable_db_dir(first)
                || is_wipeable_db_file(first)
                || is_explicit_removedb_l2_artifact(first))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing datadir wipe: identity symlink {identity_filename} traverses wipeable datadir path {}",
                    check_prefix.display()
                ),
            ));
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing datadir wipe: identity symlink {identity_filename} contains a symlink loop"
                        ),
                    ));
                }
                let link_target = fs::read_link(&prefix)?;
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
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        idx += 1;
    }
    Ok(())
}

/// Validates ALL protected operator identity/secret filenames (`node.key`, `nodekey`, `jwt.hex`,
/// `jwtsecret`, `node_config.json`) do not traverse wipeable or explicit-L2 datadir paths.
fn validate_identity_symlinks_for_wipe(datadir: &Path) -> io::Result<()> {
    for identity_name in [
        "node.key",
        "nodekey",
        "jwt.hex",
        "jwtsecret",
        "node_config.json",
    ] {
        ensure_identity_symlink_hops_outside_wipe_targets(datadir, identity_name)?;
    }
    Ok(())
}

/// Lock-free diagnostic preflight of reserved pure-Rust history entries AND managed CodeSlab
/// structural invariants (`ethrexdb.code` / `code.slab`: regular file, no symlink, `nlink == 1`),
/// used by `ethrex doctor` so read-only transition assessments mirror destructive preflights
/// without acquiring any exclusive `flock` locks.
fn preflight_pure_rust_history_entries_readonly(datadir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(datadir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == ethrex_storage::CHAIN_HISTORY_SUBDIR
            || name == ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR
            || ethrex_storage::is_pure_rust_history_init_dirname(&name)
        {
            ethrex_storage::validate_pure_rust_history_dir_readonly(datadir, &name)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        }
    }
    for slab_name in [ethrex_storage::ETHREXDB_CODE_FILENAME, "code.slab"] {
        let slab_path = datadir.join(slab_name);
        match fs::symlink_metadata(&slab_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing wipe: managed CodeSlab {} is a symlink or non-regular file",
                            slab_path.display()
                        ),
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt as _;
                    if meta.nlink() != 1 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "refusing wipe: managed CodeSlab {} is hard-linked (nlink={})",
                                slab_path.display(),
                                meta.nlink()
                            ),
                        ));
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Preflights every reserved pure-Rust history (`chain_history`,
/// `.ethrex_transition_trash_chain_history`, and `.chain_history.init.*`) entry under `datadir`
/// BEFORE marker publication and BEFORE any file is deleted, refusing symlinks, non-directories,
/// non-private staging modes, hard links, actively locked files, or unrecognized operator files.
fn preflight_pure_rust_history_entries_for_wipe(datadir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(datadir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == ethrex_storage::CHAIN_HISTORY_SUBDIR
            || name == ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR
            || ethrex_storage::is_pure_rust_history_init_dirname(&name)
        {
            ethrex_storage::validate_pure_rust_history_dir_for_wipe(datadir, &name)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        }
    }
    Ok(())
}

fn lock_managed_slabs_before_wipe(
    datadir: &Path,
    native_rocks_lock: &ethrex_storage::RocksDbNativeLockGuard,
) -> Result<Vec<ethrex_storage::LockedManagedSlab>, StoreError> {
    let mut slabs = Vec::new();
    for slab_name in [ethrex_storage::ETHREXDB_CODE_FILENAME, "code.slab"] {
        if let Some(locked) = native_rocks_lock.lock_managed_slab_for_unlink(datadir, slab_name)? {
            slabs.push(locked);
        }
    }
    Ok(slabs)
}

fn wipe_db_state_preserving_identity_with_slabs(
    lock: &DatadirLock,
    native_rocks_lock: &ethrex_storage::RocksDbNativeLockGuard,
    prelocked_slabs: Option<Vec<ethrex_storage::LockedManagedSlab>>,
) -> io::Result<()> {
    let datadir = lock.datadir();
    // Final safety checks immediately before deleting anything (covering BOTH automatic
    // transitions AND explicit `removedb`): verify the locked datadir `(dev, ino)` identity,
    // identity symlink safety, pure-Rust history directory ownership, AND managed CodeSlab
    // exclusive ownership BEFORE a single file is deleted!
    native_rocks_lock
        .verify_datadir_identity(datadir)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    validate_identity_symlinks_for_wipe(datadir)?;
    preflight_pure_rust_history_entries_for_wipe(datadir)?;
    let locked_slabs = match prelocked_slabs {
        Some(slabs) => slabs,
        None => lock_managed_slabs_before_wipe(datadir, native_rocks_lock)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?,
    };

    // Remove any validated leftover transition trash directory from a prior interrupted wipe first,
    // strictly relative to the guard's pinned `datadir_fd`.
    native_rocks_lock
        .remove_pure_rust_history_dir_safe(
            datadir,
            ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR,
        )
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let entries = match fs::read_dir(datadir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if name == ethrex_storage::CHAIN_HISTORY_SUBDIR
                || name == ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR
                || ethrex_storage::is_pure_rust_history_init_dirname(&name)
            {
                // Route ALL THREE reserved pure-Rust directory forms exclusively through the
                // pinned-descriptor validated remover (never generic `remove_dir_all`).
                native_rocks_lock
                    .remove_pure_rust_history_dir_safe(datadir, &name)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            } else if is_wipeable_db_dir(&name) {
                fs::remove_dir_all(&path)?;
            }
        } else if matches!(
            name.as_str(),
            ethrex_storage::ETHREXDB_CODE_FILENAME | "code.slab"
        ) {
            // Unlinked exclusively via the pre-locked `LockedManagedSlab` guards below so a
            // locked or hard-linked slab fails BEFORE deleting any history or DB files.
        } else if is_wipeable_db_file(&name)
            && let Err(err) = fs::remove_file(&path)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err);
        }
    }
    for slab in locked_slabs {
        slab.unlink(native_rocks_lock, datadir)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    }
    Ok(())
}

/// Pre-acquired native lock + exclusive managed CodeSlab guards for explicit `removedb` / L2 dev
/// cleanup so multi-target callers validate and lock EVERY target before deleting a single file.
pub struct ExplicitRemoveDbGuards {
    native_lock: ethrex_storage::RocksDbNativeLockGuard,
    locked_slabs: Vec<ethrex_storage::LockedManagedSlab>,
}

/// Acquires native RocksDB `LOCK` ownership AND exclusive locks on any managed CodeSlabs, and
/// completes all destructive preflight checks (datadir identity, identity symlink safety,
/// pure-Rust history ownership) WITHOUT deleting any files yet.
pub fn preflight_explicit_removedb(
    lock: &DatadirLock,
) -> Result<ExplicitRemoveDbGuards, StoreError> {
    let datadir = lock.datadir();
    let native_lock = ethrex_storage::acquire_rocksdb_native_lock_guard(datadir)?;
    native_lock.verify_datadir_identity(datadir)?;
    validate_identity_symlinks_for_wipe(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "refusing explicit removedb on {}: {e}",
            datadir.display()
        ))
    })?;
    preflight_pure_rust_history_entries_for_wipe(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "refusing explicit removedb on {}: {e}",
            datadir.display()
        ))
    })?;
    let locked_slabs = lock_managed_slabs_before_wipe(datadir, &native_lock)?;
    Ok(ExplicitRemoveDbGuards {
        native_lock,
        locked_slabs,
    })
}

/// Removes database state for an **explicit** operator `ethrex removedb` / `--removedb` / L2
/// `--dev` command using already-acquired `&DatadirLock` and [`ExplicitRemoveDbGuards`].
pub fn wipe_db_state_for_explicit_removedb_with_guards(
    lock: &DatadirLock,
    guards: ExplicitRemoveDbGuards,
) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    let ExplicitRemoveDbGuards {
        native_lock,
        locked_slabs,
    } = guards;
    wipe_db_state_preserving_identity_with_slabs(lock, &native_lock, Some(locked_slabs)).map_err(
        |e| {
            StoreError::Custom(format!(
                "failed to remove database state at {}: {e}",
                datadir.display()
            ))
        },
    )?;
    let entries = match fs::read_dir(datadir) {
        Ok(entries) => Some(entries),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(StoreError::Custom(format!(
                "failed to enumerate {} during explicit removedb: {err}",
                datadir.display()
            )));
        }
    };
    if let Some(entries) = entries {
        for entry in entries {
            let entry = entry.map_err(|e| {
                StoreError::Custom(format!(
                    "failed to read entry in {} during explicit removedb: {e}",
                    datadir.display()
                ))
            })?;
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let file_type = entry.file_type().map_err(|e| {
                StoreError::Custom(format!(
                    "failed to stat {} during explicit removedb: {e}",
                    path.display()
                ))
            })?;
            if name == TRANSITION_MARKER_FILENAME {
                if let Err(err) = fs::remove_file(&path)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    return Err(StoreError::Custom(format!(
                        "failed to remove transition marker {}: {err}",
                        path.display()
                    )));
                }
            } else if is_explicit_removedb_l2_artifact(&name) {
                if file_type.is_dir() {
                    fs::remove_dir_all(&path).map_err(|e| {
                        StoreError::Custom(format!(
                            "failed to remove L2 directory {}: {e}",
                            path.display()
                        ))
                    })?;
                } else if let Err(err) = fs::remove_file(&path)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    return Err(StoreError::Custom(format!(
                        "failed to remove L2 file {}: {err}",
                        path.display()
                    )));
                }
            }
        }
        native_lock.fsync_datadir()?;
    }
    Ok(())
}

/// Removes database state for an **explicit** operator `ethrex removedb` / `--removedb` / L2
/// `--dev` command: acquires RocksDB's native `LOCK` + managed CodeSlab locks first (refusing to
/// erase a database held by an older running node or active slab writer), deletes L1 DB state, L2
/// `rollup_store*` / `checkpoint_batch_*` artifacts, and any stranded
/// `.ethrex_transition_in_progress` marker, while strictly preserving node identity, secrets
/// (`jwt.hex`, `node.key`, `nodekey`, `node_config.json`, `peers*`, `ethrex_*.log`), and
/// `.ethrex_datadir.lock`.
pub fn wipe_db_state_for_explicit_removedb(lock: &DatadirLock) -> Result<(), StoreError> {
    let guards = preflight_explicit_removedb(lock)?;
    wipe_db_state_for_explicit_removedb_with_guards(lock, guards)
}

fn read_transition_marker_strict(datadir: &Path) -> Result<TransitionMarker, StoreError> {
    let marker_path = datadir.join(TRANSITION_MARKER_FILENAME);
    let raw = ethrex_storage::read_datadir_regular_file_safe(datadir, TRANSITION_MARKER_FILENAME)
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed to read transition marker {}: {e} (refusing recovery)",
                marker_path.display()
            ))
        })?
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "transition marker {} disappeared during recovery read",
                marker_path.display()
            ))
        })?;
    let marker: TransitionMarker = serde_json::from_slice(&raw).map_err(|e| {
        StoreError::Custom(format!(
            "failed to parse transition marker {}: {e} (refusing recovery)",
            marker_path.display()
        ))
    })?;
    if marker.version != TRANSITION_MARKER_VERSION {
        return Err(StoreError::Custom(format!(
            "unsupported transition marker version {} in {} (expected {TRANSITION_MARKER_VERSION})",
            marker.version,
            marker_path.display()
        )));
    }
    let _ = normalize_persisted_backend_name(&marker.target_backend)?;
    if let Some(src) = marker.source_backend.as_deref() {
        let _ = normalize_persisted_backend_name(src)?;
    }
    Ok(marker)
}

/// Backend of the database that an interrupted transition was deleting.
fn interrupted_source_backend(
    datadir: &Path,
    marker: &TransitionMarker,
) -> Result<&'static str, StoreError> {
    match marker.source_backend.as_deref() {
        Some(raw) => normalize_persisted_backend_name(raw),
        None if path_exists_checked(&datadir.join(ethrex_storage::ETHREXDB_STATE_FILENAME))? => {
            Ok("ethrexdb")
        }
        None => Ok("rocksdb"),
    }
}

/// Reads and validates an existing `.ethrex_transition_in_progress` marker and returns its
/// normalized `(source_backend, target_backend)` pair.
pub fn read_transition_marker_backends(
    datadir: &Path,
) -> Result<(Option<&'static str>, &'static str), StoreError> {
    let marker = read_transition_marker_strict(datadir)?;
    let src = marker
        .source_backend
        .as_deref()
        .map(normalize_persisted_backend_name)
        .transpose()?;
    let target = normalize_persisted_backend_name(&marker.target_backend)?;
    Ok((src, target))
}

/// Returns `true` when `datadir` and the current `expected_sync_mode` are eligible for automatic
/// corruption/crash-loop resets (strictly `"snap"` mode on a non-full/non-dev datadir).
///
/// Used by startup to gate BOTH crash-loop counter recording and threshold evaluation so a
/// protected `full`-sync datadir never accumulates boot failures or drops a healthy store to
/// attempt a reset that persisted full-mode protection will refuse.
pub fn is_corrupt_reset_eligible_for_datadir(
    datadir: &Path,
    expected_sync_mode: &str,
) -> Result<bool, StoreError> {
    if expected_sync_mode != "snap" {
        return Ok(false);
    }
    if let Some(meta) = read_storage_meta_checked(datadir)?
        && meta
            .sync_mode
            .as_deref()
            .is_some_and(|prev_mode| prev_mode != "snap")
    {
        return Ok(false);
    }
    Ok(true)
}

fn parse_hex_h256_strict(raw: &str) -> Result<ethrex_common::H256, StoreError> {
    raw.trim()
        .parse::<ethrex_common::H256>()
        .map_err(|e| StoreError::Custom(format!("invalid H256 '{raw}': {e}")))
}

fn is_rocksdb_read_only_corruption_error(err: &StoreError) -> bool {
    match err {
        StoreError::Custom(msg) => {
            let lower = msg.to_ascii_lowercase();
            if is_protected_operational_error_text(&lower) {
                return false;
            }
            lower
                .strip_prefix("failed to open rocksdb read-only:")
                .or_else(|| lower.strip_prefix("failed to list rocksdb cfs:"))
                .or_else(|| {
                    lower
                        .strip_prefix("failed to get from ")
                        .and_then(|rest| rest.split_once(": ").map(|(_, s)| s))
                })
                .is_some_and(is_rocksdb_corruption_status)
                || is_rocksdb_corruption_status(&lower)
        }
        _ => false,
    }
}

/// Returns `true` when `name` is any reserved datadir storage, lock, marker, L2, or operator
/// identity filename/directory that `--ipcpath` MUST NEVER overwrite or impersonate.
pub fn is_reserved_datadir_artifact_name(name: &str) -> bool {
    name == "LOCK"
        || is_protected_operator_filename(name)
        || is_l2_artifact_name(name)
        || is_wipeable_db_file(name)
        || is_wipeable_db_dir(name)
        || ethrex_storage::is_ethrexdb_artifact_filename(name)
}

/// Returns `true` when `name` is a reserved storage, lock, marker, L2, or node-key path inside
/// `datadir` that `--authrpc.jwtsecret` MUST NEVER target (while allowing operator JWT filenames
/// such as `jwt.hex` and `jwtsecret`).
pub fn is_reserved_non_jwt_datadir_artifact_name(name: &str) -> bool {
    !matches!(name, "jwt.hex" | "jwtsecret") && is_reserved_datadir_artifact_name(name)
}

/// Returns `true` when `name` is a directory recursively deleted by automatic or explicit wipes
/// (or an L2 rollup/checkpoint directory) so neither `--ipcpath` nor `--authrpc.jwtsecret` may be
/// nested underneath it.
pub fn is_wipeable_or_l2_datadir_subdir(name: &str) -> bool {
    is_wipeable_db_dir(name) || is_l2_artifact_name(name)
}

/// Shared strictly read-only EthrexDB genesis & ancestry compatibility guard called by BOTH normal
/// pre-reset identity verification AND interrupted-transition marker recovery under the native lock.
///
/// NOTE: `RootPage.genesis_hash` stores the bulk-load Snap Sync pivot hash on snap-synced databases
/// (NOT Ethereum block 0), so compatibility is verified via `verify_ethrexdb_head_ancestry_read_only`
/// (`d_num == 0 => d_hash == expected.genesis_hash`; `d_num > 0 => bounded canonical/header ancestry`
/// matching `Store::verify_v2_genesis_compatibility`).
fn verify_ethrexdb_head_identity(
    datadir: &Path,
    expected: &ExpectedDbIdentity,
    allow_corrupt_rocksdb: bool,
    allow_marker_remnants: bool,
) -> Result<(), StoreError> {
    if let Some((_pivot_or_genesis, d_num, d_hash, d_root)) =
        ethrex_storage::inspect_ethrexdb_head_read_only(datadir)?
    {
        match ethrex_storage::verify_ethrexdb_head_ancestry_read_only(
            datadir,
            d_num,
            d_hash,
            d_root,
            expected.genesis_hash,
        ) {
            Ok(()) => {}
            Err(err @ StoreError::IncompatibleChainConfig) => return Err(err),
            Err(err) if allow_corrupt_rocksdb && is_rocksdb_read_only_corruption_error(&err) => {}
            Err(err)
                if allow_marker_remnants
                    && (is_interrupted_wipe_remnant_error(&err)
                        || err
                            .to_string()
                            .starts_with("inconclusive ethrexdb ancestry:")) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Checks schema version, L2-artifact protection, persisted `StorageDatadirMeta` identity, and
/// strictly read-only RocksDB identity (`chain_id` + `genesis_hash`) BEFORE any automatic wipe,
/// while the caller continuously holds `&RocksDbNativeLockGuard`.
///
/// Fails closed on EVERY operational, lock-contention, decode, schema-0/downgrade, L2-artifact,
/// missing-identity (on populated DBs), or network mismatch error.
fn verify_identity_before_reset(
    datadir: &Path,
    _native_rocks_lock: &ethrex_storage::RocksDbNativeLockGuard,
    expected_identity: Option<&ExpectedDbIdentity>,
    existing_meta: Option<&StorageDatadirMeta>,
    existing_backend: Option<&str>,
    explicit_mismatch_opt_in: bool,
    allow_corrupt_rocksdb: bool,
) -> Result<(), StoreError> {
    if has_l2_datadir_artifacts(datadir)? {
        return Err(StoreError::Custom(format!(
            "datadir {} contains L2 rollup/checkpoint artifacts; refusing automatic L1 reset",
            datadir.display()
        )));
    }
    verify_identity_before_reset_readonly(
        datadir,
        expected_identity,
        existing_meta,
        existing_backend,
        explicit_mismatch_opt_in,
        allow_corrupt_rocksdb,
    )
}

/// The checks of [`verify_identity_before_reset`] on the database itself, shared with
/// `ethrex doctor`: never acquires locks or modifies files on disk.
fn verify_identity_before_reset_readonly(
    datadir: &Path,
    expected_identity: Option<&ExpectedDbIdentity>,
    existing_meta: Option<&StorageDatadirMeta>,
    existing_backend: Option<&str>,
    explicit_mismatch_opt_in: bool,
    allow_corrupt_rocksdb: bool,
) -> Result<(), StoreError> {
    check_known_schema_version(datadir, existing_backend)?;

    let mut verified_chain_id: Option<u64> = None;
    let mut verified_genesis_hash: Option<ethrex_common::H256> = None;

    if let Some(expected) = expected_identity
        && is_reset_protected_mode(expected.sync_mode, explicit_mismatch_opt_in)
    {
        return Err(StoreError::Custom(format!(
            "refusing automatic reset in protected mode '{}'",
            expected.sync_mode
        )));
    }

    if let Some(meta) = existing_meta {
        if let Some(prev_mode) = meta.sync_mode.as_deref()
            && is_reset_protected_mode(prev_mode, explicit_mismatch_opt_in)
        {
            return Err(protected_datadir_error(
                datadir,
                existing_backend.unwrap_or(&meta.backend),
                prev_mode,
            ));
        }
        if let Some(meta_cid) = meta.chain_id {
            if let Some(expected) = expected_identity
                && meta_cid != expected.chain_id
            {
                return Err(StoreError::IncompatibleChainConfig);
            }
            verified_chain_id = Some(meta_cid);
        }
        if let Some(meta_ghash_raw) = meta.genesis_hash.as_deref() {
            let meta_ghash = parse_hex_h256_strict(meta_ghash_raw)?;
            if let Some(expected) = expected_identity
                && meta_ghash != expected.genesis_hash
            {
                return Err(StoreError::IncompatibleChainConfig);
            }
            verified_genesis_hash = Some(meta_ghash);
        }
    }

    if let Some(expected) = expected_identity {
        // Fail closed on a legacy DB without schema metadata, then inspect RocksDB `chain_id` and
        // canonical block 0 (`genesis_hash`) independently so a `Corruption:` error on one
        // component can NEVER hide a readable foreign identity in the other component.
        if ethrex_storage::inspect_db_schema_version_read_only(datadir)?.is_some() {
            match ethrex_storage::inspect_rocksdb_identity_components_read_only(datadir) {
                Ok((cid_res, ghash_res)) => {
                    if let Ok(Some(db_cid)) = &cid_res {
                        if *db_cid != expected.chain_id {
                            return Err(StoreError::IncompatibleChainConfig);
                        }
                        verified_chain_id = Some(*db_cid);
                    }
                    if let Ok(Some(db_ghash)) = &ghash_res {
                        if *db_ghash != expected.genesis_hash {
                            return Err(StoreError::IncompatibleChainConfig);
                        }
                        verified_genesis_hash = Some(*db_ghash);
                    }
                    if let Err(err) = cid_res
                        && !(allow_corrupt_rocksdb && is_rocksdb_read_only_corruption_error(&err))
                    {
                        return Err(err);
                    }
                    if let Err(err) = ghash_res
                        && !(allow_corrupt_rocksdb && is_rocksdb_read_only_corruption_error(&err))
                    {
                        return Err(err);
                    }
                }
                // Inside `maybe_reset_on_corrupt_open_error` only, a genuinely corrupt RocksDB
                // open (`Corruption:` status, never RLPDecode/operational/lock errors) may rely
                // on the positively verified `StorageDatadirMeta` chain_id + genesis_hash checked
                // above.
                Err(err)
                    if allow_corrupt_rocksdb && is_rocksdb_read_only_corruption_error(&err) => {}
                Err(err)
                    if is_rocksdb_read_only_corruption_error(&err)
                        && existing_backend.is_some()
                        && (verified_chain_id.is_none() || verified_genesis_hash.is_none()) =>
                {
                    return Err(StoreError::Custom(format!(
                        "cannot positively verify chain_id and genesis_hash of populated datadir {}: {err}",
                        datadir.display()
                    )));
                }
                Err(err) => return Err(err),
            }
        }

        // Also inspect readable `ethrexdb.dat` head block (if present) so a foreign-genesis
        // `ethrexdb.dat` sitting next to matching RocksDB/sidecar identity can NEVER be erased by
        // an epoch/backend transition before `verify_v2_genesis_compatibility()` runs.
        verify_ethrexdb_head_identity(datadir, expected, allow_corrupt_rocksdb, false)?;

        // Require positive chain_id + genesis_hash evidence before wiping any populated database
        // so partially damaged or unidentified databases (e.g. missing `CURRENT` with SSTs and no
        // identity metadata) can NEVER be erased blindly.
        if existing_backend.is_some()
            && (verified_chain_id.is_none() || verified_genesis_hash.is_none())
        {
            return Err(StoreError::Custom(format!(
                "cannot positively verify chain_id and genesis_hash of populated datadir {} (chain_id={verified_chain_id:?}, genesis_hash={verified_genesis_hash:?}); refusing automatic reset",
                datadir.display()
            )));
        }

        // v34 and earlier did not record the sync mode, so the blocks tell a full-sync datadir.
        if existing_backend == Some("rocksdb")
            && existing_meta.is_none_or(|meta| meta.sync_mode.is_none())
            && ethrex_storage::has_canonical_block_1_body_read_only(datadir)?
        {
            return Err(full_history_datadir_error(datadir));
        }
    }

    Ok(())
}

/// Executes a crash-atomic datadir wipe and metadata update while the caller continuously holds
/// BOTH `&DatadirLock` and `&RocksDbNativeLockGuard` (preserving `<datadir>/LOCK`'s inode
/// throughout deletion so older legacy writers can never race to open the directory mid-wipe):
/// 1. Writes and fsyncs versioned `.ethrex_transition_in_progress` (and fsyncs the datadir) BEFORE
///    deleting any DB file so a `SIGKILL` mid-wipe is always detected and finished cleanly.
/// 2. Wipes ONLY L1 DB/snap state files (preserving all identity/config/log/L2 files + lock + marker).
/// 3. Fsyncs the datadir, writes & fsyncs fresh `ethrex_storage_meta.json`, and clears boot
///    failures.
/// 4. Removes `.ethrex_transition_in_progress` and fsyncs the datadir.
#[allow(clippy::too_many_arguments)]
fn atomic_transition_wipe_and_write_meta(
    lock: &DatadirLock,
    _native_rocks_lock: &ethrex_storage::RocksDbNativeLockGuard,
    reset_kind: TransitionKind,
    source_backend: Option<&str>,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    expected_identity: Option<&ExpectedDbIdentity>,
    reason: &str,
) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    // Validate identity symlink safety AND reserved pure-Rust history/trash/staging ownership
    // BEFORE durably publishing `.ethrex_transition_in_progress`, so a refused wipe can NEVER
    // leave an armed transition marker behind on disk.
    validate_identity_symlinks_for_wipe(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "refusing crash-atomic transition for datadir {}: {e}",
            datadir.display()
        ))
    })?;
    preflight_pure_rust_history_entries_for_wipe(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "refusing transition wipe in {}: {e}",
            datadir.display()
        ))
    })?;

    // Run ALL non-destructive preflight checks AND acquire managed CodeSlab exclusive locks
    // BEFORE publishing `.ethrex_transition_in_progress`, so a locked/symlinked slab or bad
    // datadir layout fails closed WITHOUT arming an interrupted transition marker!
    _native_rocks_lock
        .verify_datadir_identity(datadir)
        .map_err(|e| {
            StoreError::Custom(format!(
                "datadir {} failed identity check before transition: {e}",
                datadir.display()
            ))
        })?;
    validate_identity_symlinks_for_wipe(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "datadir {} failed identity symlink check before transition: {e}",
            datadir.display()
        ))
    })?;
    preflight_pure_rust_history_entries_for_wipe(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "datadir {} failed pure-Rust history preflight before transition: {e}",
            datadir.display()
        ))
    })?;
    let locked_slabs = lock_managed_slabs_before_wipe(datadir, _native_rocks_lock)?;

    let marker_path = datadir.join(TRANSITION_MARKER_FILENAME);
    let marker = TransitionMarker {
        version: TRANSITION_MARKER_VERSION,
        reset_kind,
        source_backend: source_backend.map(str::to_string),
        target_backend: requested_backend.to_string(),
        target_epoch: requested_epoch.map(str::to_string),
        target_chain_id: expected_identity.map(|id| id.chain_id),
        target_genesis_hash: expected_identity.map(|id| format!("{:#x}", id.genesis_hash)),
        target_sync_mode: expected_identity.map(|id| id.sync_mode.to_string()),
        reason: reason.to_string(),
        started_unix: now_unix_secs(),
    };
    atomic_write_json(&marker_path, &marker).map_err(|e| {
        StoreError::Custom(format!(
            "failed to write transition marker {}: {e}",
            marker_path.display()
        ))
    })?;

    wipe_db_state_preserving_identity_with_slabs(lock, _native_rocks_lock, Some(locked_slabs))
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed to wipe datadir {} during crash-atomic transition: {e}",
                datadir.display()
            ))
        })?;
    fsync_dir(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "failed to fsync datadir {} after transition wipe: {e}",
            datadir.display()
        ))
    })?;

    write_storage_meta(
        datadir,
        &StorageDatadirMeta::with_identity(
            requested_backend,
            requested_epoch.map(str::to_string),
            expected_identity,
        ),
    )?;
    clear_boot_failures(datadir);

    if let Err(err) = fs::remove_file(&marker_path)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(StoreError::Custom(format!(
            "failed to remove transition marker {} after wipe completed: {e}",
            marker_path.display(),
            e = err
        )));
    }
    fsync_dir(datadir).map_err(|e| {
        StoreError::Custom(format!(
            "failed to fsync datadir {} after removing transition marker: {e}",
            datadir.display()
        ))
    })?;
    Ok(())
}

/// Non-destructive datadir validation for offline CLI tools (`import`, `import-bench`).
/// Never wipes `datadir` and always refuses any outstanding `.ethrex_transition_in_progress`
/// marker. Refuses L2 rollup artifacts unless `allow_l2_artifacts` is `true` (e.g. `import --l2`).
pub fn prepare_datadir_non_destructive(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    allow_l2_artifacts: bool,
) -> Result<DatadirPrepareOutcome, StoreError> {
    prepare_datadir_internal(
        lock,
        requested_backend,
        requested_epoch,
        false,
        false,
        false,
        false,
        false,
        allow_l2_artifacts,
        None,
    )
}

/// Read-only check returning `true` iff [`prepare_datadir_for_backend_and_epoch_checked`] could
/// perform a destructive datadir transition or wipe (an interrupted transition marker is present,
/// or the existing datadir backend/epoch differs from the requested target).
///
/// Returns `false` on normal matching restarts and empty datadirs so startup does not enter
/// `TCP_LISTEN` on Auth-RPC before storage open, sidecar loading, and head reconciliation finish.
pub fn prepare_datadir_may_wipe(
    datadir: &Path,
    requested_backend: &str,
    requested_epoch: Option<&str>,
) -> Result<bool, StoreError> {
    let requested_backend = normalize_storage_backend_name(Some(requested_backend))?;
    if path_exists_checked(&datadir.join(TRANSITION_MARKER_FILENAME))? {
        return Ok(true);
    }
    let (existing_backend, existing_epoch, _) = detect_existing_datadir_state(datadir)?;
    let backend_mismatch = existing_backend
        .as_deref()
        .is_some_and(|existing| existing != requested_backend);
    let epoch_mismatch = existing_backend.is_some() && existing_epoch.as_deref() != requested_epoch;
    Ok(backend_mismatch || epoch_mismatch)
}

/// Production datadir preparation with full fail-closed schema, continuous native RocksDB lock,
/// L2, sync-mode, chain-ID, genesis-hash, and versioned transition-marker validation.
///
/// Requires a concrete `&ExpectedDbIdentity` so NO public caller can trigger a destructive reset
/// without positive chain/genesis identity validation. Never stamps `chain_id`/`genesis_hash`/
/// `sync_mode` onto an existing unvalidated datadir before `open_l1_store` validates the network;
/// callers invoke [`stamp_validated_storage_meta`] strictly AFTER store open and genesis
/// validation succeed.
/// Policy-driven datadir preparation mirroring [`assess_datadir_transition_readonly`] verbatim,
/// threading both `explicit_mismatch_opt_in` and `explicit_corrupt_opt_in`.
pub fn prepare_datadir_for_l1_policy_checked(
    lock: &DatadirLock,
    policy: &L1StoragePolicy,
    expected_identity: &ExpectedDbIdentity,
) -> Result<DatadirPrepareOutcome, StoreError> {
    prepare_datadir_internal(
        lock,
        policy.backend,
        policy.data_epoch.as_deref(),
        policy.auto_reset_on_mismatch,
        policy.explicit_mismatch_opt_in,
        policy.auto_reset_on_mismatch,
        policy.auto_reset_on_corrupt,
        policy.explicit_corrupt_opt_in,
        false,
        Some(expected_identity),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_datadir_for_backend_and_epoch_checked(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    auto_reset_on_mismatch: bool,
    explicit_mismatch_opt_in: bool,
    allow_mismatch_resume: bool,
    allow_corrupt_resume: bool,
    expected_identity: &ExpectedDbIdentity,
) -> Result<DatadirPrepareOutcome, StoreError> {
    prepare_datadir_internal(
        lock,
        requested_backend,
        requested_epoch,
        auto_reset_on_mismatch,
        explicit_mismatch_opt_in,
        allow_mismatch_resume,
        allow_corrupt_resume,
        false,
        false,
        Some(expected_identity),
    )
}

/// Test-only helper allowing legacy mock-datadir tests to invoke `prepare_datadir_internal`
/// without constructing a full `ExpectedDbIdentity`. Not part of the production public API.
#[cfg(test)]
fn prepare_datadir_for_backend_and_epoch(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    auto_reset_on_mismatch: bool,
) -> Result<DatadirPrepareOutcome, StoreError> {
    prepare_datadir_internal(
        lock,
        requested_backend,
        requested_epoch,
        auto_reset_on_mismatch,
        auto_reset_on_mismatch,
        auto_reset_on_mismatch,
        false,
        false,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_datadir_internal(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    auto_reset_on_mismatch: bool,
    explicit_mismatch_opt_in: bool,
    allow_mismatch_resume: bool,
    allow_corrupt_resume: bool,
    explicit_corrupt_opt_in: bool,
    allow_l2_artifacts: bool,
    expected_identity: Option<&ExpectedDbIdentity>,
) -> Result<DatadirPrepareOutcome, StoreError> {
    let datadir = lock.datadir();
    let requested_backend = normalize_storage_backend_name(Some(requested_backend))?;
    if is_ethrexdb_backend(requested_backend) && !cfg!(feature = "ethrexdb") {
        return Err(StoreError::Custom(format!(
            "storage backend '{requested_backend}' requested, but this ethrex binary was compiled without the `ethrexdb` Cargo feature"
        )));
    }

    // Always refuse L1 operation against an L2 datadir containing rollup/checkpoint artifacts.
    if !allow_l2_artifacts && has_l2_datadir_artifacts(datadir)? {
        return Err(StoreError::Custom(format!(
            "datadir {} contains L2 rollup/checkpoint artifacts; refusing L1 storage initialization",
            datadir.display()
        )));
    }

    // Reject a directory or non-regular file blocking `ethrex_boot_failures.json` BEFORE any
    // destructive transition so post-wipe boot-failure recording cannot deterministically fail.
    let boot_failures_path = datadir.join(BOOT_FAILURES_FILENAME);
    match fs::symlink_metadata(&boot_failures_path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(StoreError::Custom(format!(
                "boot failure state path {} exists and is not a regular file",
                boot_failures_path.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to stat boot failure state path {}: {e}",
                boot_failures_path.display()
            )));
        }
    }

    // Step 0: Crash-atomic transition recovery. If a previous transition was `SIGKILL`ed mid-wipe,
    // `.ethrex_transition_in_progress` is still present on disk. Only matching authorized recovery
    // boots (mismatch policy for mismatch markers, corrupt policy for corrupt markers) with a
    // complete, valid, chain-compatible v1 marker may resume it.
    let marker_path = datadir.join(TRANSITION_MARKER_FILENAME);
    if path_exists_checked(&marker_path)? {
        let existing_marker = read_transition_marker_strict(datadir)?;
        let resume_authorized = match existing_marker.reset_kind {
            TransitionKind::Mismatch => allow_mismatch_resume,
            TransitionKind::Corrupt => allow_corrupt_resume,
        };
        if !resume_authorized {
            return Err(StoreError::Custom(format!(
                "datadir {} has an interrupted {:?} transition marker ({TRANSITION_MARKER_FILENAME}); refusing to resume under current policy. \
                 Its database is partly deleted: run `ethrex removedb` to finish, or start with the options that began the reset",
                datadir.display(),
                existing_marker.reset_kind
            )));
        }
        // Acquire and hold RocksDB's native `LOCK` continuously across marker-recovery identity
        // verification AND the completion wipe so older legacy writers can never race mid-wipe.
        let native_rocks_lock = ethrex_storage::acquire_rocksdb_native_lock_guard(datadir)?;
        if let Some(expected) = expected_identity {
            let marker_cid = existing_marker.target_chain_id.ok_or_else(|| {
                StoreError::Custom(format!(
                    "interrupted transition marker {} is missing required target_chain_id (refusing recovery)",
                    marker_path.display()
                ))
            })?;
            let marker_ghash_raw =
                existing_marker
                    .target_genesis_hash
                    .as_deref()
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "interrupted transition marker {} is missing required target_genesis_hash (refusing recovery)",
                            marker_path.display()
                        ))
                    })?;
            let marker_ghash = parse_hex_h256_strict(marker_ghash_raw)?;
            let marker_mode = existing_marker
                .target_sync_mode
                .as_deref()
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "interrupted transition marker {} is missing required target_sync_mode (refusing recovery)",
                        marker_path.display()
                    ))
                })?;
            if !matches!(marker_mode, "snap" | "full" | "dev") {
                return Err(StoreError::Custom(format!(
                    "interrupted transition marker {} has invalid target_sync_mode '{marker_mode}' (refusing recovery)",
                    marker_path.display()
                )));
            }
            if marker_cid != expected.chain_id || marker_ghash != expected.genesis_hash {
                return Err(StoreError::IncompatibleChainConfig);
            }
            let allow_protected_modes = match existing_marker.reset_kind {
                TransitionKind::Mismatch => explicit_mismatch_opt_in,
                TransitionKind::Corrupt => false,
            };
            if is_reset_protected_mode(marker_mode, allow_protected_modes) {
                return Err(StoreError::Custom(format!(
                    "interrupted transition marker targets protected mode '{marker_mode}'; refusing automatic resume"
                )));
            }
            if is_reset_protected_mode(expected.sync_mode, allow_protected_modes) {
                return Err(StoreError::Custom(format!(
                    "refusing to resume interrupted transition in protected mode '{}'",
                    expected.sync_mode
                )));
            }
            // Check storage metadata if present using lock-inode-safe no-follow read: propagate
            // operational I/O / symlink / lock-alias errors, tolerate `NotFound` or truncated/
            // unparseable JSON (expected if SIGKILL struck mid-meta-write), and reject any
            // readable contradictory chain/genesis/role.
            match ethrex_storage::read_datadir_regular_file_safe(datadir, STORAGE_META_FILENAME) {
                Ok(Some(raw)) => {
                    if let Ok(meta) = serde_json::from_slice::<StorageDatadirMeta>(&raw) {
                        if let Some(meta_cid) = meta.chain_id
                            && meta_cid != expected.chain_id
                        {
                            return Err(StoreError::IncompatibleChainConfig);
                        }
                        if let Some(meta_ghash) = meta.genesis_hash.as_deref()
                            && parse_hex_h256_strict(meta_ghash)? != expected.genesis_hash
                        {
                            return Err(StoreError::IncompatibleChainConfig);
                        }
                        if let Some(prev_mode) = meta.sync_mode.as_deref()
                            && is_reset_protected_mode(prev_mode, allow_protected_modes)
                        {
                            return Err(StoreError::Custom(format!(
                                "datadir {} metadata indicates protected mode '{prev_mode}'; refusing automatic resume",
                                datadir.display()
                            )));
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed to read storage metadata {} during transition recovery: {e}",
                        datadir.join(STORAGE_META_FILENAME).display()
                    )));
                }
            }
            // Reject contradictory readable RocksDB identity independently of `metadata.json`
            // availability AND independently per component (`chain_id` vs `genesis_hash`), so a
            // `Corruption:` error reading block 0 can NEVER discard an already-read contradictory
            // `chain_id` (or vice versa). Propagate ALL operational I/O and unknown errors — allow
            // resuming ONLY when RocksDB reports an explicit structural remnant of an interrupted
            // wipe.
            match ethrex_storage::inspect_rocksdb_identity_components_read_only(datadir) {
                Ok((cid_res, ghash_res)) => {
                    if let Ok(Some(cid)) = &cid_res
                        && *cid != expected.chain_id
                    {
                        return Err(StoreError::IncompatibleChainConfig);
                    }
                    if let Ok(Some(ghash)) = &ghash_res
                        && *ghash != expected.genesis_hash
                    {
                        return Err(StoreError::IncompatibleChainConfig);
                    }
                    if let Err(err) = cid_res
                        && !is_interrupted_wipe_remnant_error(&err)
                    {
                        return Err(err);
                    }
                    if let Err(err) = ghash_res
                        && !is_interrupted_wipe_remnant_error(&err)
                    {
                        return Err(err);
                    }
                }
                Err(err) => {
                    if !is_interrupted_wipe_remnant_error(&err) {
                        return Err(err);
                    }
                }
            }
            // Also verify any remaining readable `ethrexdb.dat` head block under the native lock
            // so a valid marker alongside matching RocksDB identity cannot erase a foreign-genesis
            // `ethrexdb.dat`.
            verify_ethrexdb_head_identity(datadir, expected, false, true)?;
        }
        let pure_rust_involved =
            marker_or_datadir_involves_pure_rust(datadir, &existing_marker, requested_backend)?;
        if let Some(refusal_reason) = authorize_pure_rust_transition_resume(
            datadir,
            &existing_marker,
            requested_backend,
            pure_rust_involved,
            explicit_mismatch_opt_in,
            explicit_corrupt_opt_in,
        )? {
            return Err(StoreError::Custom(refusal_reason));
        }
        let source_backend = interrupted_source_backend(datadir, &existing_marker)?;
        let preserved_source_backend = if pure_rust_involved && source_backend != "ethrexdb-pure" {
            "ethrexdb-pure"
        } else {
            source_backend
        };
        check_known_schema_version(datadir, Some(preserved_source_backend))?;
        let reason = format!(
            "resumed interrupted datadir transition ({TRANSITION_MARKER_FILENAME} v{}, kind={:?}, orig_target={}, orig_reason={}) -> {requested_backend}",
            existing_marker.version,
            existing_marker.reset_kind,
            existing_marker.target_backend,
            existing_marker.reason
        );
        warn!(
            datadir = %datadir.display(),
            requested_backend,
            requested_epoch = ?requested_epoch,
            %reason,
            "Interrupted datadir transition detected; completing crash-atomic wipe (preserving node identity/JWT)"
        );
        atomic_transition_wipe_and_write_meta(
            lock,
            &native_rocks_lock,
            existing_marker.reset_kind,
            Some(preserved_source_backend),
            requested_backend,
            requested_epoch,
            expected_identity,
            &reason,
        )?;
        return Ok(DatadirPrepareOutcome::Reset { reason });
    }

    let existing_meta = read_storage_meta_checked(datadir)?;
    let (existing_backend, existing_epoch, _meta_present) = detect_existing_datadir_state(datadir)?;
    let backend_mismatch = existing_backend
        .as_deref()
        .is_some_and(|existing| existing != requested_backend);
    let epoch_mismatch = existing_backend.is_some() && existing_epoch.as_deref() != requested_epoch;

    if backend_mismatch || epoch_mismatch {
        let existing = existing_backend.as_deref().unwrap_or("none");
        let reason = if backend_mismatch && epoch_mismatch {
            format!(
                "it uses the {existing} backend but {requested_backend} is selected, and ETHREX_DATA_EPOCH changed ({existing_epoch:?} -> {requested_epoch:?})"
            )
        } else if backend_mismatch {
            format!("it uses the {existing} backend but {requested_backend} is selected")
        } else {
            format!(
                "ETHREX_DATA_EPOCH changed ({:?} -> {:?})",
                existing_epoch, requested_epoch
            )
        };

        let pure_rust_requires_explicit_opt_in = datadir_or_backends_involve_pure_rust(
            datadir,
            existing_backend.as_deref(),
            requested_backend,
            existing_meta.as_ref(),
        )? && !explicit_mismatch_opt_in;
        if auto_reset_on_mismatch && !pure_rust_requires_explicit_opt_in {
            // Acquire and hold RocksDB's native `LOCK` continuously from identity verification
            // through transition completion (preserving `<datadir>/LOCK` inode across wipe).
            let native_rocks_lock = ethrex_storage::acquire_rocksdb_native_lock_guard(datadir)?;
            verify_identity_before_reset(
                datadir,
                &native_rocks_lock,
                expected_identity,
                existing_meta.as_ref(),
                existing_backend.as_deref(),
                explicit_mismatch_opt_in,
                false,
            )?;

            warn!(
                datadir = %datadir.display(),
                %reason,
                "Auto-resetting datadir on backend/epoch transition: wiping DB state files (preserving node identity/JWT) for clean fresh Snap Sync"
            );
            atomic_transition_wipe_and_write_meta(
                lock,
                &native_rocks_lock,
                TransitionKind::Mismatch,
                existing_backend.as_deref(),
                requested_backend,
                requested_epoch,
                expected_identity,
                &reason,
            )?;
            return Ok(DatadirPrepareOutcome::Reset { reason });
        }

        return Err(StoreError::Custom(format!(
            "datadir {} mismatch ({reason}); refusing to open with mismatched state, nothing was deleted. {}",
            datadir.display(),
            mismatch_remedy(
                existing,
                cfg!(feature = "ethrexdb"),
                expected_identity.map(|id| id.sync_mode)
            )
        )));
    }

    // Only write initial metadata immediately for a brand-new empty datadir; for any pre-existing
    // database, defer stamping `chain_id`/`genesis_hash`/`sync_mode` until AFTER `open_l1_store`
    // validates the network (see `stamp_validated_storage_meta`) so a wrong-network boot can never
    // poison `ethrex_storage_meta.json`.
    if existing_backend.is_none() {
        // Reject RocksDB diagnostic/remnant files (e.g. `LOG` / `IDENTITY`) BEFORE stamping
        // `ethrexdb-pure` metadata, mirroring `Store::new_with_config`'s refusal so a failed
        // pure-Rust boot never leaves contradictory `ethrex_storage_meta.json` behind.
        if requested_backend == "ethrexdb-pure" {
            let layout = ethrex_storage::inspect_datadir_layout(datadir)?;
            if layout.has_rocksdb_files {
                return Err(StoreError::Custom(format!(
                    "datadir {} contains RocksDB files; refusing to open with pure-Rust ethrexdb-pure backend (select --storage-backend ethrexdb or start with a fresh datadir)",
                    datadir.display()
                )));
            }
        }
        write_storage_meta(
            datadir,
            &StorageDatadirMeta::with_identity(
                requested_backend,
                requested_epoch.map(str::to_string),
                expected_identity,
            ),
        )?;
    }

    Ok(DatadirPrepareOutcome::Ready)
}

/// Sync mode to record for a datadir that `store` opened in `sync_mode`.
///
/// v34 and earlier did not record one. A snap node that opens such a full-sync datadir in place
/// must not record `"snap"`, which would let a later reset delete it: block 1 decides instead, as
/// in [`verify_identity_before_reset`].
pub async fn sync_mode_to_record(
    store: &ethrex_storage::Store,
    datadir: &Path,
    backend: &str,
    sync_mode: &'static str,
) -> Result<&'static str, StoreError> {
    let unrecorded =
        read_storage_meta_checked(datadir)?.is_none_or(|meta| meta.sync_mode.is_none());
    if unrecorded
        && sync_mode == "snap"
        && backend == "rocksdb"
        && store.get_block_body(1).await?.is_some()
    {
        return Ok("full");
    }
    Ok(sync_mode)
}

/// Stamps validated `(backend, data_epoch, sync_mode, chain_id, genesis_hash)` into
/// `ethrex_storage_meta.json` strictly AFTER `open_l1_store` and cross-DB genesis validation have
/// succeeded.
///
/// Full/dev sync-mode protection is monotonic: `"full"` is never replaced, and `"dev"` only by
/// `"full"`, so a later `"snap"` or `"dev"` boot cannot remove the protection.
pub fn stamp_validated_storage_meta(
    lock: &DatadirLock,
    backend: &str,
    data_epoch: Option<&str>,
    validated_identity: &ExpectedDbIdentity,
) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    let prev = read_storage_meta_checked(datadir)?;
    let effective_sync_mode = match (
        prev.as_ref().and_then(|m| m.sync_mode.as_deref()),
        validated_identity.sync_mode,
    ) {
        (Some("full"), _) => "full",
        (Some(prev_mode), "snap") => prev_mode,
        (_, mode) => mode,
    }
    .to_string();
    let genesis_hash = Some(format!("{:#x}", validated_identity.genesis_hash));
    // The fingerprint belongs to the recorded hash: it is dropped if that changes.
    let genesis_fingerprint = prev
        .as_ref()
        .filter(|meta| meta.genesis_hash == genesis_hash)
        .and_then(|meta| meta.genesis_fingerprint.clone());
    let desired = StorageDatadirMeta {
        backend: backend.to_string(),
        data_epoch: data_epoch.map(str::to_string),
        sync_mode: Some(effective_sync_mode),
        chain_id: Some(validated_identity.chain_id),
        genesis_hash,
        genesis_fingerprint,
    };
    if prev.as_ref() != Some(&desired) {
        write_storage_meta(datadir, &desired)?;
    }
    Ok(())
}

/// Records that the genesis with `fingerprint` has the block hash `genesis_hash`, for
/// [`recorded_genesis_hash`] to find on the next startup. Does nothing if the metadata holds
/// another genesis hash, as it does for a genesis accepted with `--skip-genesis-validation`.
pub fn record_genesis_fingerprint(
    lock: &DatadirLock,
    genesis_hash: ethrex_common::H256,
    fingerprint: ethrex_common::H256,
) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    let Some(mut meta) = read_storage_meta_checked(datadir)? else {
        return Ok(());
    };
    let fingerprint = Some(format!("{fingerprint:#x}"));
    if meta.genesis_hash != Some(format!("{genesis_hash:#x}"))
        || meta.genesis_fingerprint == fingerprint
    {
        return Ok(());
    }
    meta.genesis_fingerprint = fingerprint;
    write_storage_meta(datadir, &meta)
}

/// Block hash of the genesis with `fingerprint`, if an earlier startup recorded it. Unreadable
/// metadata counts as not recorded: the checks that depend on it report the error.
pub fn recorded_genesis_hash(
    datadir: &Path,
    fingerprint: ethrex_common::H256,
) -> Option<ethrex_common::H256> {
    let meta = read_storage_meta(datadir)?;
    if meta.genesis_fingerprint? != format!("{fingerprint:#x}") {
        return None;
    }
    parse_hex_h256_strict(&meta.genesis_hash?).ok()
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
/// handle (while still holding `&DatadirLock`), verifying positive identity and continuous native
/// RocksDB lock ownership before wiping DB state files.
pub fn execute_crash_loop_reset_with_identity(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    prior_failures: u32,
    threshold: u32,
    expected_identity: &ExpectedDbIdentity,
) -> Result<(), StoreError> {
    execute_crash_loop_reset_internal(
        lock,
        requested_backend,
        requested_epoch,
        prior_failures,
        threshold,
        Some(expected_identity),
    )
}

#[cfg(test)]
fn execute_crash_loop_reset(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    prior_failures: u32,
    threshold: u32,
) -> Result<(), StoreError> {
    execute_crash_loop_reset_internal(
        lock,
        requested_backend,
        requested_epoch,
        prior_failures,
        threshold,
        None,
    )
}

fn execute_crash_loop_reset_internal(
    lock: &DatadirLock,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    prior_failures: u32,
    threshold: u32,
    expected_identity: Option<&ExpectedDbIdentity>,
) -> Result<(), StoreError> {
    let datadir = lock.datadir();
    let native_rocks_lock = ethrex_storage::acquire_rocksdb_native_lock_guard(datadir)?;
    let existing_meta = read_storage_meta_checked(datadir)?;
    let (existing_backend, _, _) = detect_existing_datadir_state(datadir)?;
    verify_identity_before_reset(
        datadir,
        &native_rocks_lock,
        expected_identity,
        existing_meta.as_ref(),
        existing_backend.as_deref(),
        false,
        false,
    )?;
    let reason = format!(
        "crash-loop circuit breaker ({prior_failures} >= {threshold} consecutive boot failures)"
    );
    error!(
        datadir = %datadir.display(),
        consecutive_failures = prior_failures,
        threshold,
        "CRASH-LOOP CIRCUIT BREAKER TRIGGERED: wiping DB state files (preserving node identity/JWT) to recover via fresh Snap Sync"
    );
    atomic_transition_wipe_and_write_meta(
        lock,
        &native_rocks_lock,
        TransitionKind::Corrupt,
        existing_backend.as_deref().or(Some(requested_backend)),
        requested_backend,
        requested_epoch,
        expected_identity,
        &reason,
    )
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
    let prior = read_boot_failure_state(datadir);
    let mut state = prior.clone();
    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
    state.last_failure_unix = now_unix_secs();
    if let Err(e) = atomic_write_json(&datadir.join(BOOT_FAILURES_FILENAME), &state) {
        // If `atomic_write_json` renamed the incremented counter onto disk and then failed on
        // directory fsync, restore `prior` best-effort so a single transient fsync error cannot
        // leave an incremented counter that triggers a destructive reset on the next startup.
        restore_boot_failure_state(lock, &prior);
        return Err(StoreError::Custom(format!(
            "failed to update boot failure counter at {}: {e}",
            datadir.display()
        )));
    }
    info!(
        consecutive_failures = state.consecutive_failures,
        threshold,
        "Recorded in-flight validated boot for ETHREX_AUTO_RESET_ON_CORRUPT circuit breaker"
    );
    Ok(state.consecutive_failures)
}

/// Shared protected operational-error text classifier used by BOTH `is_protected_startup_error`
/// and `is_auto_resettable_open_error` so disk-full, hardware/disk I/O (`EIO` / `IO error:`),
/// file-descriptor exhaustion, OOM, read-only filesystem, permission, and lock-contention errors
/// can NEVER trigger destructive DB deletion or increment the crash-loop counter.
fn is_protected_operational_error_text(lower: &str) -> bool {
    lower.contains("no space left")
        || lower.contains("enospc")
        || lower.contains("disk full")
        || lower.contains("permission denied")
        || lower.contains("eacces")
        || lower.contains("read-only file system")
        || lower.contains("erofs")
        || lower.contains("input/output error")
        || lower.contains("io error:")
        || lower.contains("os i/o error")
        || (lower.contains("io_uring unsupported")
            && !(lower.contains("file length ") && lower.contains("is not a multiple of")))
        || lower.contains("short write")
        || lower.contains("injected fault")
        || (lower.contains("i/o error:")
            && !lower.contains("page validation error:")
            && !lower.contains("unexpected eof reading page"))
        || lower.contains("(os error 5)")
        || lower.contains(" eio")
        || ethrex_storage::mentions_lock_status_text(lower)
        || lower.contains("resource temporarily unavailable")
        || lower.contains("would block")
        || lower.contains("out of memory")
        || lower.contains("cannot allocate memory")
        || lower.contains("enomem")
        || lower.contains("too many open files")
        || lower.contains("emfile")
        || lower.contains("enfile")
}

/// Strictly whitelists ONLY identified structural remnants of a half-wiped RocksDB directory
/// during `.ethrex_transition_in_progress` marker recovery (e.g., `SIGKILL` after unlinking
/// `MANIFEST-*` or `*.sst` while `CURRENT` still existed, or truncated/corrupt RocksDB metadata).
///
/// Requires a recognized RocksDB read-only wrapper + status prefix and an identified DB filename
/// for missing-file exceptions. Rejects arbitrary wrappers, path-interpolated corruption strings,
/// ALL operational I/O errors (`EIO`, `Input/output error`, generic RocksDB `IO error:` statuses,
/// `ENOSPC`, `EACCES`, `EROFS`, `ENOMEM`, `EMFILE`, lock contention), and ALL unknown errors.
fn is_interrupted_wipe_remnant_error(err: &StoreError) -> bool {
    if ethrex_storage::is_rocksdb_structural_remnant_error(err) {
        return true;
    }
    if let StoreError::Custom(msg) = err {
        let lower = msg.to_ascii_lowercase();
        if is_protected_operational_error_text(&lower) {
            return false;
        }
        return lower.contains("corrupt ethrexdbchainhistory: missing ")
            || lower.contains("incomplete pure-rust initialization staging without committed");
    }
    false
}

/// Returns `true` when a post-validation startup error (e.g. `generate_flatkeyvalue`,
/// `regenerate_head_state`, checkpointing) is a protected operational/configuration/environment
/// failure (disk full / `ENOSPC`, hardware `EIO`, read-only FS, permission denied, lock contention,
/// FD exhaustion, incompatible chain/schema config) that MUST NOT increment the crash-loop counter
/// or wipe DBs.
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
        if let Some(io_err) = cause.downcast_ref::<io::Error>() {
            if matches!(
                io_err.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::ReadOnlyFilesystem
                    | io::ErrorKind::StorageFull
                    | io::ErrorKind::OutOfMemory
            ) {
                return true;
            }
            #[cfg(unix)]
            if io_err.raw_os_error() == Some(5) {
                return true;
            }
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
/// Requires a concrete `&ExpectedDbIdentity` and continuous native RocksDB lock ownership so no
/// public caller can erase a datadir without positive chain/genesis identity validation.
pub fn maybe_reset_on_corrupt_open_error_with_identity(
    err: &StoreError,
    datadir_lock: Option<&DatadirLock>,
    auto_reset_on_corrupt: bool,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    expected_identity: &ExpectedDbIdentity,
) -> eyre::Result<bool> {
    maybe_reset_on_corrupt_open_error_internal(
        err,
        datadir_lock,
        auto_reset_on_corrupt,
        requested_backend,
        requested_epoch,
        Some(expected_identity),
    )
}

#[cfg(all(test, feature = "ethrexdb"))]
fn maybe_reset_on_corrupt_open_error(
    err: &StoreError,
    datadir_lock: Option<&DatadirLock>,
    auto_reset_on_corrupt: bool,
    requested_backend: &str,
    requested_epoch: Option<&str>,
) -> eyre::Result<bool> {
    maybe_reset_on_corrupt_open_error_internal(
        err,
        datadir_lock,
        auto_reset_on_corrupt,
        requested_backend,
        requested_epoch,
        None,
    )
}

fn maybe_reset_on_corrupt_open_error_internal(
    err: &StoreError,
    datadir_lock: Option<&DatadirLock>,
    auto_reset_on_corrupt: bool,
    requested_backend: &str,
    requested_epoch: Option<&str>,
    expected_identity: Option<&ExpectedDbIdentity>,
) -> eyre::Result<bool> {
    let Some(lock) = datadir_lock else {
        return Ok(false);
    };
    if !auto_reset_on_corrupt || !is_auto_resettable_open_error(err) {
        return Ok(false);
    }
    let datadir = lock.datadir();
    let native_rocks_lock = ethrex_storage::acquire_rocksdb_native_lock_guard(datadir)?;
    let existing_meta = read_storage_meta_checked(datadir)?;
    let (existing_backend, _, _) = detect_existing_datadir_state(datadir)?;
    verify_identity_before_reset(
        datadir,
        &native_rocks_lock,
        expected_identity,
        existing_meta.as_ref(),
        existing_backend.as_deref(),
        false,
        true,
    )?;
    let reason = format!("corrupt store open error: {err}");
    error!(
        datadir = %datadir.display(),
        error = %err,
        "UNRECOVERABLE STORE OPEN FAILURE: wiping DB state files (preserving node identity/JWT) and retrying clean startup for fresh Snap Sync"
    );
    atomic_transition_wipe_and_write_meta(
        lock,
        &native_rocks_lock,
        TransitionKind::Corrupt,
        existing_backend.as_deref().or(Some(requested_backend)),
        requested_backend,
        requested_epoch,
        expected_identity,
        &reason,
    )?;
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
        StoreError::IncompatibleDBVersion { found, expected } => *found >= 1 && found < expected,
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
            // Always reject operational/resource/permission/lock errors first under EVERY wrapper.
            if is_protected_operational_error_text(&lower) {
                return false;
            }
            // Classify trusted RocksDB wrappers and structured `Corruption:` statuses BEFORE broad
            // configuration-string exclusions (`ethrex_`, `ethrexdb_`, etc.) so a genuine RocksDB
            // checksum diagnostic naming a datadir path like `/data/ethrex_node/000123.sst` is
            // never falsely excluded.
            if let Some(rocks_status) = lower.strip_prefix("failed to open rocksdb with all cfs:") {
                return is_rocksdb_corruption_status(rocks_status);
            }
            if is_rocksdb_read_only_corruption_error(err) {
                return true;
            }
            let is_excluded = lower.contains("is a directory")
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
            // Trusted EthrexDB page-store open wrappers (`IoUringDirectStore error:` /
            // `PosixFileStore error:`) ONLY for structural file truncation / page-alignment
            // corruption (e.g. `file length 128 is not a multiple of 4096`). Generic kernel
            // `io_uring unsupported` (ENOSYS/EPERM), OS I/O errors, and lock errors fail closed.
            if let Some(detail) = lower
                .strip_prefix("iouringdirectstore error:")
                .or_else(|| lower.strip_prefix("posixfilestore error:"))
            {
                let detail = detail.trim_start();
                if detail.contains("os i/o error") || detail.contains("no space left") {
                    return false;
                }
                return (detail.contains("file length ")
                    && detail.contains("is not a multiple of "))
                    || detail.contains("page validation error:")
                    || detail.contains("unexpected eof reading page");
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

    /// Policy of a Linux L1 `--features ethrexdb` build.
    fn linux_policy(
        dir: &Path,
        syncmode: SyncMode,
        explicit_backend: Option<&str>,
        env_epoch: Option<&str>,
        auto_reset_on_mismatch: Option<bool>,
    ) -> L1StoragePolicy {
        resolve_l1_storage_policy_with_inputs(
            dir,
            false,
            explicit_backend,
            &syncmode,
            false,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            env_epoch.map(str::to_string),
            auto_reset_on_mismatch,
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap()
    }

    fn snap_policy(
        dir: &Path,
        explicit_backend: Option<&str>,
        env_epoch: Option<&str>,
        auto_reset_on_mismatch: Option<bool>,
    ) -> L1StoragePolicy {
        linux_policy(
            dir,
            SyncMode::Snap,
            explicit_backend,
            env_epoch,
            auto_reset_on_mismatch,
        )
    }

    /// Prepares the datadir with the arguments `init_l1` derives from `policy`.
    fn prepare(
        lock: &DatadirLock,
        policy: &L1StoragePolicy,
        identity: &ExpectedDbIdentity,
    ) -> Result<DatadirPrepareOutcome, StoreError> {
        prepare_datadir_for_backend_and_epoch_checked(
            lock,
            policy.backend,
            policy.data_epoch.as_deref(),
            policy.auto_reset_on_mismatch,
            policy.explicit_mismatch_opt_in,
            policy.auto_reset_on_mismatch,
            policy.auto_reset_on_corrupt,
            identity,
        )
    }

    fn mainnet_identity(sync_mode: &'static str) -> ExpectedDbIdentity {
        let genesis = ethrex_config::networks::Network::mainnet()
            .get_genesis()
            .unwrap();
        ExpectedDbIdentity {
            chain_id: genesis.config.chain_id,
            genesis_hash: genesis.get_block().hash(),
            sync_mode,
        }
    }

    #[test]
    fn genesis_hash_is_only_reused_for_the_recorded_fingerprint() {
        let dir = temp_datadir("genesis_fingerprint");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let identity = mainnet_identity("full");
        let fingerprint = ethrex_common::H256::repeat_byte(1);
        assert_eq!(recorded_genesis_hash(&dir, fingerprint), None);

        stamp_validated_storage_meta(&lock, "rocksdb", None, &identity).unwrap();
        assert_eq!(recorded_genesis_hash(&dir, fingerprint), None);

        record_genesis_fingerprint(&lock, identity.genesis_hash, fingerprint).unwrap();
        assert_eq!(
            recorded_genesis_hash(&dir, fingerprint),
            Some(identity.genesis_hash)
        );
        assert_eq!(
            recorded_genesis_hash(&dir, ethrex_common::H256::repeat_byte(2)),
            None
        );

        // Every startup stamps the metadata again, which keeps the fingerprint...
        stamp_validated_storage_meta(&lock, "rocksdb", None, &identity).unwrap();
        assert_eq!(
            recorded_genesis_hash(&dir, fingerprint),
            Some(identity.genesis_hash)
        );

        // ...unless the datadir now holds another genesis.
        let other_genesis = ExpectedDbIdentity {
            genesis_hash: ethrex_common::H256::repeat_byte(3),
            ..identity
        };
        stamp_validated_storage_meta(&lock, "rocksdb", None, &other_genesis).unwrap();
        assert_eq!(recorded_genesis_hash(&dir, fingerprint), None);
        drop(lock);
        fs::remove_dir_all(dir).unwrap();
    }

    /// With `--skip-genesis-validation` the stored genesis can differ from the one in the file.
    /// The file's fingerprint must not be paired with the stored hash, or the next startup would
    /// take the two for the same genesis.
    #[test]
    fn fingerprint_is_not_recorded_next_to_the_hash_of_another_genesis() {
        let dir = temp_datadir("genesis_fingerprint_out_of_band");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let stored = mainnet_identity("full");
        stamp_validated_storage_meta(&lock, "rocksdb", None, &stored).unwrap();
        let before = read_storage_meta(&dir);

        let file_hash = ethrex_common::H256::repeat_byte(3);
        let fingerprint = ethrex_common::H256::repeat_byte(1);
        record_genesis_fingerprint(&lock, file_hash, fingerprint).unwrap();

        assert_eq!(read_storage_meta(&dir), before);
        assert_eq!(recorded_genesis_hash(&dir, fingerprint), None);
        drop(lock);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A real mainnet datadir at genesis, without storage metadata.
    async fn genesis_datadir(tag: &str, engine: ethrex_storage::EngineType) -> PathBuf {
        let dir = temp_datadir(tag);
        fs::write(dir.join("jwt.hex"), b"jwt").unwrap();
        fs::write(dir.join("node.key"), b"node-key").unwrap();
        let genesis = ethrex_config::networks::Network::mainnet()
            .get_genesis()
            .unwrap();
        let mut store = ethrex_storage::Store::new(&dir, engine).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        store.shutdown().await.unwrap();
        assert!(!dir.join(STORAGE_META_FILENAME).exists());
        dir
    }

    /// A real RocksDB datadir as v34.0.0 leaves it: schema 4 and no storage metadata.
    async fn v34_rocksdb_datadir(tag: &str) -> PathBuf {
        genesis_datadir(tag, ethrex_storage::EngineType::RocksDB).await
    }

    /// [`v34_rocksdb_datadir`] with canonical blocks 1 and 2, which only have the bodies in
    /// `bodies`: `1..=2` is what full sync leaves, `2..=2` snap sync with its pivot at block 2.
    async fn v34_rocksdb_datadir_with_bodies(
        tag: &str,
        bodies: std::ops::RangeInclusive<u64>,
    ) -> PathBuf {
        let dir = v34_rocksdb_datadir(tag).await;
        let store = ethrex_storage::Store::new(&dir, ethrex_storage::EngineType::RocksDB).unwrap();
        store.load_initial_state().await.unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let mut canonical = vec![];
        let mut parent_hash = genesis.hash();
        for number in 1..=2 {
            let header = ethrex_common::types::BlockHeader {
                number,
                parent_hash,
                state_root: genesis.state_root,
                ..Default::default()
            };
            parent_hash = header.hash();
            canonical.push((number, parent_hash));
            store.add_block_headers(vec![header]).await.unwrap();
            if bodies.contains(&number) {
                store
                    .add_block_body(parent_hash, Default::default())
                    .await
                    .unwrap();
            }
        }
        store
            .forkchoice_update(canonical, 2, parent_hash, None, None)
            .await
            .unwrap();
        // The next open rewinds to the last block recorded as durable.
        store.advance_flushed_upto(2).unwrap();
        store.shutdown().await.unwrap();
        drop(store);
        assert_eq!(
            ethrex_storage::has_canonical_block_1_body_read_only(&dir).unwrap(),
            bodies.contains(&1)
        );
        dir
    }

    fn set_schema_version(dir: &Path, version: u64) {
        fs::write(
            dir.join("metadata.json"),
            format!("{{\"schema_version\":{version}}}"),
        )
        .unwrap();
    }

    /// The reason `ethrex doctor` gives for a startup refusal.
    fn doctor_refusal(
        dir: &Path,
        policy: &L1StoragePolicy,
        identity: &ExpectedDbIdentity,
    ) -> String {
        match assess_datadir_transition_readonly(dir, policy, Some(identity), false).unwrap() {
            DatadirTransitionAssessment::Refused { reason } => reason,
            other => panic!("doctor does not predict the refusal: {other:?}"),
        }
    }

    /// The `--storage-backend` that a refusal tells the operator to keep the database with. Every
    /// remedy leaves the data epoch unset.
    fn recommended_backend(message: &str) -> Option<&'static str> {
        let (_, advice) = message
            .split_once("To keep this database")
            .unwrap_or_else(|| panic!("no way to keep the database in: {message}"));
        let advice = advice.split("migrate").next().unwrap_or(advice);
        assert!(advice.contains("ETHREX_DATA_EPOCH"), "{advice}");
        let (_, value) = advice.split_once("--storage-backend ")?;
        ["rocksdb", "ethrexdb"]
            .into_iter()
            .find(|backend| value.starts_with(backend))
    }

    /// Follows `message` with the rest of the operator's settings unchanged, on a Linux L1 build
    /// with EthrexDB, and proves that the datadir opens in place.
    fn assert_remedy_keeps_the_database(
        name: &str,
        lock: &DatadirLock,
        message: &str,
        syncmode: SyncMode,
        opt_in: Option<bool>,
    ) {
        let dir = lock.datadir();
        let before = snapshot_files(dir);
        let identity = mainnet_identity(match syncmode {
            SyncMode::Full => "full",
            SyncMode::Snap => "snap",
            SyncMode::Witness => "witness",
        });
        let policy = linux_policy(dir, syncmode, recommended_backend(message), None, opt_in);
        assert_eq!(
            prepare(lock, &policy, &identity).unwrap(),
            DatadirPrepareOutcome::Ready,
            "{name}: following {message:?}"
        );
        assert_eq!(
            assess_datadir_transition_readonly(dir, &policy, Some(&identity), false).unwrap(),
            DatadirTransitionAssessment::Ready,
            "{name}: following {message:?}"
        );
        assert_eq!(snapshot_files(dir), before, "{name}: files changed");
    }

    /// Content of every regular file in `dir`, to prove that nothing was deleted or rewritten.
    fn snapshot_files(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| (path.clone(), fs::read(&path).unwrap()))
            .collect()
    }

    /// The backend, epoch and default reset authority a snap node gets for each kind of datadir.
    #[test]
    fn snap_policy_follows_the_existing_datadir() {
        struct Case {
            name: &'static str,
            files: &'static [&'static str],
            meta: Option<(&'static str, Option<&'static str>)>,
            env_epoch: Option<&'static str>,
            opt_in: Option<bool>,
            expected: (&'static str, Option<&'static str>, bool, bool),
        }
        let case = |name, files, meta, env_epoch, opt_in, expected| Case {
            name,
            files,
            meta,
            env_epoch,
            opt_in,
            expected,
        };
        const EPOCH: Option<&str> = Some(COMPILED_DATA_EPOCH);
        const ROCKSDB: &[&str] = &["CURRENT", "metadata.json"];
        const ETHREXDB: &[&str] = &["CURRENT", "metadata.json", "ethrexdb.dat"];
        // expected = (backend, epoch, reset on mismatch, keeps an existing RocksDB)
        let cases = [
            case(
                "empty",
                &[],
                None,
                None,
                None,
                ("ethrexdb", EPOCH, true, false),
            ),
            case(
                "only a JWT secret",
                &["jwt.hex"],
                None,
                None,
                None,
                ("ethrexdb", EPOCH, true, false),
            ),
            case(
                "v34 rocksdb",
                ROCKSDB,
                None,
                None,
                None,
                ("rocksdb", None, false, true),
            ),
            case(
                "v34 rocksdb, opted out",
                ROCKSDB,
                None,
                None,
                Some(false),
                ("rocksdb", None, false, true),
            ),
            case(
                "v34 rocksdb, opted in",
                ROCKSDB,
                None,
                None,
                Some(true),
                ("ethrexdb", EPOCH, true, false),
            ),
            case(
                "rocksdb after its first v35 boot",
                ROCKSDB,
                Some(("rocksdb", None)),
                None,
                None,
                ("rocksdb", None, false, true),
            ),
            case(
                "rocksdb keeps its epoch",
                ROCKSDB,
                Some(("rocksdb", Some("e1"))),
                None,
                None,
                ("rocksdb", Some("e1"), false, true),
            ),
            case(
                "an epoch alone does not reset rocksdb",
                ROCKSDB,
                None,
                Some("e2"),
                None,
                ("rocksdb", Some("e2"), false, true),
            ),
            case(
                "release candidate ethrexdb",
                ETHREXDB,
                Some(("ethrexdb", EPOCH)),
                None,
                None,
                ("ethrexdb", EPOCH, true, false),
            ),
            case(
                "ethrexdb created with the explicit flag",
                ETHREXDB,
                Some(("ethrexdb", None)),
                None,
                None,
                ("ethrexdb", None, true, false),
            ),
            case(
                "ethrexdb without metadata",
                ETHREXDB,
                None,
                None,
                None,
                ("ethrexdb", None, true, false),
            ),
            case(
                "ethrexdb epoch bump",
                ETHREXDB,
                Some(("ethrexdb", EPOCH)),
                Some("e2"),
                None,
                ("ethrexdb", Some("e2"), true, false),
            ),
        ];
        for case in cases {
            let dir = temp_datadir("snap_policy_table");
            for file in case.files {
                fs::write(dir.join(file), b"x").unwrap();
            }
            if let Some((backend, epoch)) = case.meta {
                write_storage_meta(
                    &dir,
                    &StorageDatadirMeta::new(backend, epoch.map(str::to_string)),
                )
                .unwrap();
            }
            let policy = snap_policy(&dir, None, case.env_epoch, case.opt_in);
            assert_eq!(
                (
                    policy.backend,
                    policy.data_epoch.as_deref(),
                    policy.auto_reset_on_mismatch,
                    policy.keeps_existing_rocksdb,
                ),
                case.expected,
                "{}",
                case.name
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn explicit_ethrexdb_over_rocksdb_needs_the_opt_in() {
        let dir = v34_rocksdb_datadir("explicit_over_rocksdb").await;
        let identity = mainnet_identity("snap");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let before = snapshot_files(&dir);

        for opt_out in [None, Some(false)] {
            let policy = snap_policy(&dir, Some("ethrexdb"), None, opt_out);
            let err = prepare(&lock, &policy, &identity).unwrap_err().to_string();
            for expected in [
                "uses the rocksdb backend but ethrexdb is selected",
                "nothing was deleted",
                "ETHREX_AUTO_RESET_ON_MISMATCH=1",
                "empty --datadir",
            ] {
                assert!(err.contains(expected), "missing {expected:?} in: {err}");
            }
            // `ethrex doctor` predicts the refusal.
            let assessment =
                assess_datadir_transition_readonly(&dir, &policy, Some(&identity), false).unwrap();
            assert!(
                matches!(assessment, DatadirTransitionAssessment::Refused { .. }),
                "{assessment:?}"
            );
        }
        // A data epoch alone does not reset RocksDB either.
        let policy = snap_policy(&dir, None, Some("e2"), None);
        assert!(prepare(&lock, &policy, &identity).is_err());
        assert_eq!(snapshot_files(&dir), before);

        let policy = snap_policy(&dir, Some("ethrexdb"), None, Some(true));
        assert!(matches!(
            prepare(&lock, &policy, &identity).unwrap(),
            DatadirPrepareOutcome::Reset { .. }
        ));
        assert!(!dir.join("CURRENT").exists());
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"jwt");
        assert_eq!(fs::read(dir.join("node.key")).unwrap(), b"node-key");
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `--syncmode full` never resets, and neither does snap over a datadir that ran in full mode.
    #[tokio::test]
    async fn full_sync_datadirs_are_never_reset_even_with_the_opt_in() {
        let dir = v34_rocksdb_datadir("full_opt_in").await;
        let full = mainnet_identity("full");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let before = snapshot_files(&dir);

        // Without a mismatch it opens in place, opt-in or not.
        let policy = linux_policy(&dir, SyncMode::Full, None, None, Some(true));
        assert_eq!(policy.backend, "rocksdb");
        assert!(!policy.auto_reset_on_mismatch && !policy.explicit_mismatch_opt_in);
        assert_eq!(
            prepare(&lock, &policy, &full).unwrap(),
            DatadirPrepareOutcome::Ready
        );

        for (backend, epoch) in [
            #[cfg(feature = "ethrexdb")]
            (Some("ethrexdb"), None),
            (None, Some("e2")),
            (Some("rocksdb"), Some("e2")),
        ] {
            let policy = linux_policy(&dir, SyncMode::Full, backend, epoch, Some(true));
            let err = prepare(&lock, &policy, &full).unwrap_err().to_string();
            assert!(
                err.contains("Full-sync datadirs are never reset automatically"),
                "{err}"
            );
        }
        // The guard below the policy refuses too, even when called with every authority.
        let err = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            "rocksdb",
            Some("e2"),
            true,
            true,
            true,
            true,
            &full,
        )
        .unwrap_err();
        assert!(err.to_string().contains("protected mode 'full'"), "{err}");
        assert_eq!(snapshot_files(&dir), before);

        // Once a full-sync node has opened it, a snap node keeps it in place...
        stamp_validated_storage_meta(&lock, "rocksdb", None, &full).unwrap();
        let snap = mainnet_identity("snap");
        let before = snapshot_files(&dir);
        let policy = snap_policy(&dir, None, None, None);
        assert_eq!(
            prepare(&lock, &policy, &snap).unwrap(),
            DatadirPrepareOutcome::Ready
        );
        // ...and the opt-in does not replace it.
        #[cfg(feature = "ethrexdb")]
        {
            let policy = snap_policy(&dir, None, None, Some(true));
            let err = prepare(&lock, &policy, &snap).unwrap_err().to_string();
            assert!(err.contains("initialized in 'full' mode"), "{err}");
            let assessment =
                assess_datadir_transition_readonly(&dir, &policy, Some(&snap), false).unwrap();
            assert!(
                matches!(assessment, DatadirTransitionAssessment::Refused { .. }),
                "{assessment:?}"
            );
        }
        assert_eq!(snapshot_files(&dir), before);
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every refusal over a RocksDB datadir says how to keep it, and doing so works.
    #[tokio::test]
    async fn the_remedy_of_a_refused_rocksdb_datadir_opens_it_in_place() {
        let dir = v34_rocksdb_datadir("remedy_rocksdb").await;
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let before = snapshot_files(&dir);
        // (case, sync mode, --storage-backend, ETHREX_DATA_EPOCH, ETHREX_AUTO_RESET_ON_MISMATCH)
        for (name, syncmode, backend, epoch, opt_in) in [
            #[cfg(feature = "ethrexdb")]
            ("ethrexdb", SyncMode::Snap, Some("ethrexdb"), None, None),
            ("epoch", SyncMode::Snap, None, Some("e2"), None),
            (
                "explicit rocksdb and epoch",
                SyncMode::Snap,
                Some("rocksdb"),
                Some("e2"),
                Some(false),
            ),
            #[cfg(feature = "ethrexdb")]
            (
                "full sync, ethrexdb",
                SyncMode::Full,
                Some("ethrexdb"),
                None,
                Some(true),
            ),
            (
                "full sync, epoch",
                SyncMode::Full,
                None,
                Some("e2"),
                Some(true),
            ),
        ] {
            let identity = mainnet_identity(match syncmode {
                SyncMode::Full => "full",
                SyncMode::Snap => "snap",
                SyncMode::Witness => "witness",
            });
            let policy = linux_policy(&dir, syncmode.clone(), backend, epoch, opt_in);
            let err = prepare(&lock, &policy, &identity).unwrap_err().to_string();
            assert_eq!(recommended_backend(&err), Some("rocksdb"), "{name}: {err}");
            let doctor = doctor_refusal(&dir, &policy, &identity);
            assert_eq!(recommended_backend(&doctor), Some("rocksdb"), "{name}");
            assert_remedy_keeps_the_database(name, &lock, &err, syncmode, opt_in);
        }
        assert_eq!(snapshot_files(&dir), before);
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Same for EthrexDB, where a snap node without `--storage-backend` resets a datadir with
    /// another data epoch by default: a remedy that does not name the backend deletes it.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn the_remedy_of_a_refused_ethrexdb_datadir_opens_it_in_place() {
        let dir = genesis_datadir(
            "remedy_ethrexdb",
            ethrex_storage::EngineType::EthrexDbHybrid,
        )
        .await;
        let snap = mainnet_identity("snap");
        let full = mainnet_identity("full");
        let lock = DatadirLock::try_acquire(&dir).unwrap();

        for stored_epoch in [None, Some(COMPILED_DATA_EPOCH), Some("custom")] {
            let stored_epoch = stored_epoch.map(str::to_string);
            write_storage_meta(
                &dir,
                &StorageDatadirMeta::with_identity("ethrexdb", stored_epoch.clone(), Some(&snap)),
            )
            .unwrap();
            let before = snapshot_files(&dir);

            for (name, syncmode, backend, epoch, opt_in) in [
                (
                    "explicit ethrexdb and epoch",
                    SyncMode::Snap,
                    Some("ethrexdb"),
                    Some("e2"),
                    None,
                ),
                (
                    "epoch, opted out",
                    SyncMode::Snap,
                    None,
                    Some("e2"),
                    Some(false),
                ),
                ("rocksdb", SyncMode::Snap, Some("rocksdb"), None, None),
                (
                    "full sync, epoch",
                    SyncMode::Full,
                    None,
                    Some("e2"),
                    Some(true),
                ),
                (
                    "full sync, rocksdb",
                    SyncMode::Full,
                    Some("rocksdb"),
                    None,
                    Some(true),
                ),
            ] {
                let name = format!("{name} over epoch {stored_epoch:?}");
                let identity = if syncmode == SyncMode::Full {
                    &full
                } else {
                    &snap
                };
                let policy = linux_policy(&dir, syncmode.clone(), backend, epoch, opt_in);
                let err = prepare(&lock, &policy, identity).unwrap_err().to_string();
                assert_eq!(recommended_backend(&err), Some("ethrexdb"), "{name}: {err}");
                let doctor = doctor_refusal(&dir, &policy, identity);
                assert_eq!(recommended_backend(&doctor), Some("ethrexdb"), "{name}");
                assert_remedy_keeps_the_database(&name, &lock, &err, syncmode, opt_in);
            }

            // A build without EthrexDB sends the operator to one that has it, whose defaults must
            // not reset the datadir either.
            for syncmode in [SyncMode::Snap, SyncMode::Full] {
                let mode = if syncmode == SyncMode::Full {
                    "full"
                } else {
                    "snap"
                };
                let remedy = mismatch_remedy("ethrexdb", false, Some(mode));
                for expected in ["--features ethrexdb", "release binary", "Docker image"] {
                    assert!(
                        remedy.contains(expected),
                        "missing {expected:?} in: {remedy}"
                    );
                }
                let name = format!("{mode} build without ethrexdb over epoch {stored_epoch:?}");
                assert_remedy_keeps_the_database(&name, &lock, &remedy, syncmode, None);
            }
            assert_eq!(snapshot_files(&dir), before);
        }

        // Control: with the custom epoch, starting without any flag is what deletes it.
        assert!(matches!(
            assess_datadir_transition_readonly(
                &dir,
                &snap_policy(&dir, None, None, None),
                Some(&snap),
                false
            )
            .unwrap(),
            DatadirTransitionAssessment::PendingReset {
                pre_open_wipe: true,
                ..
            }
        ));

        // The refusal of a datadir that ran in full mode has a working remedy too, although no
        // reset setting is on.
        stamp_validated_storage_meta(&lock, "ethrexdb", Some("custom"), &full).unwrap();
        let policy = snap_policy(&dir, None, None, None);
        let err = prepare(&lock, &policy, &snap).unwrap_err().to_string();
        assert!(err.contains("initialized in 'full' mode"), "{err}");
        assert_remedy_keeps_the_database("recorded full", &lock, &err, SyncMode::Snap, None);
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The refusal itself, in a build without EthrexDB: dropping flags would change nothing there.
    #[cfg(not(feature = "ethrexdb"))]
    #[test]
    fn a_build_without_ethrexdb_points_to_one_that_has_it() {
        let dir = temp_datadir("remedy_not_compiled");
        for file in ["CURRENT", "ethrexdb.dat"] {
            fs::write(dir.join(file), b"x").unwrap();
        }
        set_schema_version(&dir, ethrex_storage::ETHREXDB_STORE_SCHEMA_VERSION);
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let before = snapshot_files(&dir);
        let snap = mainnet_identity("snap");
        let policy = resolve_l1_storage_policy(&dir, false, None, &SyncMode::Snap, false).unwrap();
        assert_eq!(policy.backend, "rocksdb");
        for message in [
            prepare(&lock, &policy, &snap).unwrap_err().to_string(),
            doctor_refusal(&dir, &policy, &snap),
        ] {
            assert!(message.contains("--features ethrexdb"), "{message}");
            assert_eq!(recommended_backend(&message), Some("ethrexdb"), "{message}");
        }
        assert_eq!(snapshot_files(&dir), before);
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The reset requests that `ETHREX_AUTO_RESET_ON_MISMATCH=1` authorizes over a RocksDB datadir.
    fn opted_in_resets(dir: &Path) -> Vec<L1StoragePolicy> {
        vec![
            snap_policy(dir, Some("rocksdb"), Some("e2"), Some(true)),
            #[cfg(feature = "ethrexdb")]
            snap_policy(dir, None, None, Some(true)),
            #[cfg(feature = "ethrexdb")]
            snap_policy(dir, Some("ethrexdb"), None, Some(true)),
        ]
    }

    /// v34 recorded no sync mode: the body of block 1 tells its full-sync datadirs.
    #[tokio::test]
    async fn v34_full_sync_datadirs_are_never_reset() {
        let dir = v34_rocksdb_datadir_with_bodies("v34_full", 1..=2).await;
        let snap = mainnet_identity("snap");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let before = snapshot_files(&dir);

        for policy in opted_in_resets(&dir) {
            let err = prepare(&lock, &policy, &snap).unwrap_err().to_string();
            let doctor = doctor_refusal(&dir, &policy, &snap);
            for message in [&err, &doctor] {
                for expected in [
                    "stores the body of block 1",
                    "full block history",
                    "empty --datadir",
                    "`ethrex removedb`",
                ] {
                    assert!(
                        message.contains(expected),
                        "missing {expected:?} in: {message}"
                    );
                }
            }
            assert_remedy_keeps_the_database("v34 full", &lock, &err, SyncMode::Snap, Some(true));
        }
        // A corruption reset is refused for the same reason.
        let err = maybe_reset_on_corrupt_open_error_with_identity(
            &StoreError::DecodeError,
            Some(&lock),
            true,
            "rocksdb",
            None,
            &snap,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("stores the body of block 1"), "{err}");

        assert_eq!(snapshot_files(&dir), before);
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Control for the test above: without that body the opt-in works.
    #[tokio::test]
    async fn v34_snap_sync_datadirs_migrate_with_the_opt_in() {
        for (tag, at_genesis) in [("v34_genesis", true), ("v34_snap", false)] {
            for request in 0..opted_in_resets(Path::new("missing")).len() {
                let dir = if at_genesis {
                    v34_rocksdb_datadir(tag).await
                } else {
                    v34_rocksdb_datadir_with_bodies(tag, 2..=2).await
                };
                let snap = mainnet_identity("snap");
                let lock = DatadirLock::try_acquire(&dir).unwrap();
                let policy = opted_in_resets(&dir).swap_remove(request);
                assert!(matches!(
                    assess_datadir_transition_readonly(&dir, &policy, Some(&snap), false).unwrap(),
                    DatadirTransitionAssessment::PendingReset { .. }
                ));
                assert!(matches!(
                    prepare(&lock, &policy, &snap).unwrap(),
                    DatadirPrepareOutcome::Reset { .. }
                ));
                assert!(!dir.join("CURRENT").exists());
                assert_eq!(fs::read(dir.join("node.key")).unwrap(), b"node-key");
                drop(lock);
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }

    /// The first v35 boot records a sync mode. A snap boot over a v34 full-sync datadir must not
    /// record `snap`, or the opt-in would delete it on the next one.
    #[tokio::test]
    async fn a_snap_boot_does_not_hide_a_v34_full_sync_datadir() {
        let snap = mainnet_identity("snap");
        for (bodies, recorded) in [(1..=2, "full"), (2..=2, "snap")] {
            let dir = v34_rocksdb_datadir_with_bodies("first_boot", bodies).await;
            let lock = DatadirLock::try_acquire(&dir).unwrap();
            let policy = snap_policy(&dir, None, None, None);
            assert_eq!(
                prepare(&lock, &policy, &snap).unwrap(),
                DatadirPrepareOutcome::Ready
            );
            let sync_mode = {
                let store =
                    ethrex_storage::Store::new(&dir, ethrex_storage::EngineType::RocksDB).unwrap();
                store.load_initial_state().await.unwrap();
                assert_eq!(store.get_latest_block_number().unwrap(), 2);
                assert_eq!(
                    sync_mode_to_record(&store, &dir, "rocksdb", "dev")
                        .await
                        .unwrap(),
                    "dev"
                );
                let sync_mode = sync_mode_to_record(&store, &dir, "rocksdb", "snap")
                    .await
                    .unwrap();
                store.shutdown().await.unwrap();
                sync_mode
            };
            assert_eq!(sync_mode, recorded);
            stamp_validated_storage_meta(
                &lock,
                "rocksdb",
                None,
                &ExpectedDbIdentity {
                    sync_mode,
                    ..snap.clone()
                },
            )
            .unwrap();
            assert_eq!(
                is_corrupt_reset_eligible_for_datadir(&dir, "snap").unwrap(),
                recorded == "snap"
            );

            let before = snapshot_files(&dir);
            let policy = snap_policy(&dir, Some("rocksdb"), Some("e2"), Some(true));
            if recorded == "full" {
                let err = prepare(&lock, &policy, &snap).unwrap_err().to_string();
                assert!(err.contains("initialized in 'full' mode"), "{err}");
                assert_eq!(snapshot_files(&dir), before);
            } else {
                assert!(matches!(
                    prepare(&lock, &policy, &snap).unwrap(),
                    DatadirPrepareOutcome::Reset { .. }
                ));
            }
            drop(lock);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn the_recorded_sync_mode_never_loses_its_protection() {
        for (recorded, booted, expected) in [
            (None, "snap", "snap"),
            (None, "dev", "dev"),
            (None, "full", "full"),
            (Some("snap"), "snap", "snap"),
            (Some("snap"), "dev", "dev"),
            (Some("snap"), "full", "full"),
            (Some("dev"), "snap", "dev"),
            (Some("dev"), "full", "full"),
            (Some("full"), "snap", "full"),
            (Some("full"), "dev", "full"),
            (Some("full"), "full", "full"),
        ] {
            let dir = temp_datadir("stamp");
            let lock = DatadirLock::try_acquire(&dir).unwrap();
            if let Some(mode) = recorded {
                write_storage_meta(
                    &dir,
                    &StorageDatadirMeta::with_identity(
                        "rocksdb",
                        None,
                        Some(&mainnet_identity(mode)),
                    ),
                )
                .unwrap();
            }
            stamp_validated_storage_meta(&lock, "rocksdb", None, &mainnet_identity(booted))
                .unwrap();
            assert_eq!(
                read_storage_meta(&dir).unwrap().sync_mode.as_deref(),
                Some(expected),
                "{recorded:?} then {booted}"
            );
            drop(lock);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// EthrexDB datadirs use the number after the RocksDB one, so a RocksDB datadir that has it
    /// comes from a later release. No setting may reset it.
    #[tokio::test]
    async fn a_rocksdb_datadir_of_a_later_release_is_never_reset() {
        use ethrex_storage::{ETHREXDB_STORE_SCHEMA_VERSION, STORE_SCHEMA_VERSION};
        let newer = STORE_SCHEMA_VERSION + 1;
        assert!(newer <= ETHREXDB_STORE_SCHEMA_VERSION);
        let dir = v34_rocksdb_datadir("later_release").await;
        set_schema_version(&dir, newer);
        let snap = mainnet_identity("snap");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let before = snapshot_files(&dir);
        let assert_refused = |policy: &L1StoragePolicy, case: &str| {
            let err = prepare(&lock, policy, &snap).unwrap_err();
            assert!(
                matches!(err, StoreError::IncompatibleDBVersion { found, expected }
                    if (found, expected) == (newer, STORE_SCHEMA_VERSION)),
                "{case}: {err}"
            );
            assert!(!is_auto_resettable_open_error(&err));
            let doctor = doctor_refusal(&dir, policy, &snap);
            assert!(doctor.contains("schema check failed"), "{case}: {doctor}");
        };

        for policy in opted_in_resets(&dir) {
            assert_refused(&policy, "opt-in");
        }
        assert_eq!(snapshot_files(&dir), before);

        // Nor does an interrupted reset finish on one, whether or not the marker says which
        // backend it was deleting.
        for source in ["", "\"source_backend\":\"rocksdb\","] {
            fs::write(
                dir.join(TRANSITION_MARKER_FILENAME),
                interrupted_marker(source, &snap),
            )
            .unwrap();
            for policy in opted_in_resets(&dir) {
                assert_refused(&policy, "marker");
            }
        }
        fs::remove_file(dir.join(TRANSITION_MARKER_FILENAME)).unwrap();
        assert_eq!(snapshot_files(&dir), before);

        // Control: the same datadir at the version this binary knows.
        set_schema_version(&dir, STORE_SCHEMA_VERSION);
        let policy = opted_in_resets(&dir).swap_remove(0);
        assert!(matches!(
            prepare(&lock, &policy, &snap).unwrap(),
            DatadirPrepareOutcome::Reset { .. }
        ));
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    fn interrupted_marker(source: &str, identity: &ExpectedDbIdentity) -> String {
        format!(
            "{{\"version\":1,\"reset_kind\":\"mismatch\",{source}\"target_backend\":\"rocksdb\",\"target_chain_id\":{},\"target_genesis_hash\":\"{:#x}\",\"target_sync_mode\":\"snap\",\"reason\":\"interrupted\",\"started_unix\":1}}",
            identity.chain_id, identity.genesis_hash
        )
    }

    /// The wipe of an EthrexDB datadir can stop after `ethrexdb.dat` is gone but before
    /// `metadata.json` is. What is left looks like RocksDB at a newer version, and must still finish.
    #[test]
    fn an_interrupted_ethrexdb_wipe_finishes_without_its_state_file() {
        let dir = temp_datadir("interrupted_ethrexdb");
        set_schema_version(&dir, ethrex_storage::ETHREXDB_STORE_SCHEMA_VERSION);
        fs::write(dir.join("000001.sst"), b"left").unwrap();
        let snap = mainnet_identity("snap");
        fs::write(
            dir.join(TRANSITION_MARKER_FILENAME),
            interrupted_marker("\"source_backend\":\"ethrexdb\",", &snap),
        )
        .unwrap();
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let policy = snap_policy(&dir, Some("rocksdb"), None, Some(true));
        assert!(matches!(
            assess_datadir_transition_readonly(&dir, &policy, Some(&snap), false).unwrap(),
            DatadirTransitionAssessment::PendingReset { .. }
        ));
        assert!(matches!(
            prepare(&lock, &policy, &snap).unwrap(),
            DatadirPrepareOutcome::Reset { .. }
        ));
        assert!(!dir.join("000001.sst").exists());
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A reset records the backend it deletes, which the test above relies on.
    #[tokio::test]
    async fn a_reset_records_the_backend_it_deletes() {
        let dir = v34_rocksdb_datadir("marker_source").await;
        let snap = mainnet_identity("snap");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        // A directory in place of a database file stops the wipe after the marker is written.
        let blocker = dir.join("ethrex_storage_meta.json");
        let native_lock = ethrex_storage::acquire_rocksdb_native_lock_guard(&dir).unwrap();
        fs::create_dir(&blocker).unwrap();
        atomic_transition_wipe_and_write_meta(
            &lock,
            &native_lock,
            TransitionKind::Mismatch,
            Some("rocksdb"),
            "ethrexdb",
            None,
            Some(&snap),
            "test",
        )
        .unwrap_err();
        let marker = read_transition_marker_strict(&dir).unwrap();
        assert_eq!(marker.source_backend.as_deref(), Some("rocksdb"));
        drop((native_lock, lock));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A schema bump without a migration refuses the previous version. That error must not count as
    /// corruption, which snap-sync nodes on EthrexDB reset by default.
    #[test]
    fn an_older_ethrexdb_schema_version_is_not_resettable_corruption() {
        for (found, current) in [(3, 5), (5, 6)] {
            let err = ethrex_storage::store::check_ethrexdb_schema_version(found, current, 4)
                .unwrap_err();
            assert!(!is_auto_resettable_open_error(&err), "{err}");
        }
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
        fs::write(
            dir.join("metadata.json"),
            format!(
                "{{\"schema_version\":{}}}",
                ethrex_storage::STORE_SCHEMA_VERSION
            ),
        )
        .unwrap();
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
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "IoUringDirectStore error: O_DIRECT / io_uring unsupported: ENOSYS".to_string(),
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "IoUringDirectStore error: file is already exclusively locked by another process"
                .to_string(),
        )));
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "IoUringDirectStore error: O_DIRECT / io_uring unsupported: file length 128 is not a multiple of 4096"
                .to_string(),
        )));
        assert!(is_auto_resettable_open_error(&StoreError::DecodeError));
        assert!(!is_auto_resettable_open_error(
            &StoreError::IncompatibleDBVersion {
                found: 0,
                expected: 5,
            }
        ));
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
            Some(StorageDatadirMeta::new(
                "ethrexdb",
                Some("labs-v1".to_string())
            ))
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

    #[test]
    fn scenario_2_interrupted_mid_wipe_transition_marker_completes_wipe_cleanly() {
        let dir = temp_datadir("interrupted_transition");
        let lock = DatadirLock::try_acquire(&dir).unwrap();

        // Operator/identity files that MUST survive byte-for-byte (including peers.blob / peers.ldb).
        fs::write(dir.join("jwt.hex"), b"jwt-secret-keep").unwrap();
        fs::write(dir.join("node.key"), b"node-dot-key-keep").unwrap();
        fs::write(dir.join("nodekey"), b"nodekey-keep").unwrap();
        fs::write(dir.join("node_config.json"), b"{\"enr\":\"keep\"}").unwrap();
        fs::write(dir.join("peers.json"), b"[\"enode://keep\"]").unwrap();
        fs::write(dir.join("peers.blob"), b"peers-blob-keep").unwrap();
        fs::write(dir.join("custom.blob"), b"custom-blob-keep").unwrap();
        fs::write(dir.join("ethrex_2026-12-15.log"), b"app-log-keep").unwrap();

        // Simulate a SIGKILL mid-wipe: versioned transition marker present alongside half-deleted
        // RocksDB, EthrexDB, hidden temp files, snap scratch dirs, and truncated storage meta JSON.
        let mainnet_hash = ethrex_config::networks::Network::mainnet()
            .get_genesis()
            .unwrap()
            .get_block()
            .hash();
        let expected_id = ExpectedDbIdentity {
            chain_id: 1,
            genesis_hash: mainnet_hash,
            sync_mode: "snap",
        };
        fs::write(
            dir.join(TRANSITION_MARKER_FILENAME),
            format!(
                "{{\"version\":1,\"reset_kind\":\"mismatch\",\"target_backend\":\"ethrexdb\",\"target_epoch\":\"ethrexdb-v6-default-1\",\"target_chain_id\":1,\"target_genesis_hash\":\"{mainnet_hash:#x}\",\"target_sync_mode\":\"snap\",\"reason\":\"cutover\",\"started_unix\":1}}"
            ),
        )
        .unwrap();
        fs::write(dir.join("000042.sst"), b"leftover-sst").unwrap();
        fs::write(dir.join("MANIFEST-000007"), b"leftover-manifest").unwrap();
        fs::write(dir.join("000009.log"), b"leftover-wal").unwrap();
        fs::write(dir.join("ethrexdb.dat.staging.99.1"), b"leftover-staging").unwrap();
        fs::write(
            dir.join(".warm_start_keys.bin.123.0123456789abcdef.1.tmp"),
            b"leftover-ws",
        )
        .unwrap();
        fs::write(
            dir.join(".ethrexdb.dat.lidx.tmp.550e8400-e29b-41d4-a716-446655440000"),
            b"leftover-lidx",
        )
        .unwrap();
        fs::write(dir.join(STORAGE_META_FILENAME), b"{\"backend\":\"trunc").unwrap();
        fs::create_dir_all(dir.join("snap1_trie_scratch")).unwrap();
        fs::write(dir.join("snap1_trie_scratch/000001.sst"), b"scratch").unwrap();
        fs::create_dir_all(dir.join("snap1_flat_staging")).unwrap();
        fs::write(dir.join("snap1_flat_staging/shard0.bin"), b"staging").unwrap();

        // Non-recovery invocations (e.g. `import`, `export`, `--syncmode full`) MUST refuse an
        // outstanding transition marker instead of wiping.
        assert!(
            prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                "rocksdb",
                None,
                false,
                false,
                false,
                false,
                &expected_id,
            )
            .is_err()
        );
        assert!(dir.join(TRANSITION_MARKER_FILENAME).exists());

        // Corrupt-only recovery policy (`allow_mismatch_resume=false, allow_corrupt_resume=true`)
        // MUST NOT resume a `mismatch` transition marker (independent policy separation).
        assert!(
            prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                "rocksdb",
                None,
                false,
                false,
                false,
                true,
                &expected_id,
            )
            .is_err()
        );
        assert!(dir.join(TRANSITION_MARKER_FILENAME).exists());

        // Mismatched network/chain_id MUST refuse interrupted transition recovery.
        let wrong_net_id = ExpectedDbIdentity {
            chain_id: 11155111,
            genesis_hash: ethrex_common::H256::repeat_byte(0xAA),
            sync_mode: "snap",
        };
        assert!(matches!(
            prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                "rocksdb",
                None,
                true,
                false,
                true,
                false,
                &wrong_net_id,
            ),
            Err(StoreError::IncompatibleChainConfig)
        ));
        assert!(dir.join(TRANSITION_MARKER_FILENAME).exists());

        // Authorized recovery boot with matching chain identity finishes wiping cleanly!
        let outcome = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            "rocksdb",
            None,
            true,
            false,
            true,
            false,
            &expected_id,
        )
        .unwrap();
        assert!(matches!(outcome, DatadirPrepareOutcome::Reset { .. }));

        // All DB leftovers, hidden temp artifacts, and transition marker are gone.
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        assert!(!dir.join("000042.sst").exists());
        assert!(!dir.join("MANIFEST-000007").exists());
        assert!(!dir.join("000009.log").exists());
        assert!(!dir.join("ethrexdb.dat.staging.99.1").exists());
        assert!(
            !dir.join(".warm_start_keys.bin.123.0123456789abcdef.1.tmp")
                .exists()
        );
        assert!(
            !dir.join(".ethrexdb.dat.lidx.tmp.550e8400-e29b-41d4-a716-446655440000")
                .exists()
        );
        assert!(!dir.join("snap1_trie_scratch").exists());
        assert!(!dir.join("snap1_flat_staging").exists());

        // Fresh metadata written cleanly with identity.
        assert_eq!(
            read_storage_meta(&dir),
            Some(StorageDatadirMeta::with_identity(
                "rocksdb",
                None,
                Some(&expected_id),
            ))
        );

        // Operator/identity files preserved byte-for-byte.
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"jwt-secret-keep");
        assert_eq!(
            fs::read(dir.join("node.key")).unwrap(),
            b"node-dot-key-keep"
        );
        assert_eq!(fs::read(dir.join("nodekey")).unwrap(), b"nodekey-keep");
        assert_eq!(
            fs::read(dir.join("node_config.json")).unwrap(),
            b"{\"enr\":\"keep\"}"
        );
        assert_eq!(
            fs::read(dir.join("peers.json")).unwrap(),
            b"[\"enode://keep\"]"
        );
        assert_eq!(
            fs::read(dir.join("peers.blob")).unwrap(),
            b"peers-blob-keep"
        );
        assert_eq!(
            fs::read(dir.join("custom.blob")).unwrap(),
            b"custom-blob-keep"
        );
        assert_eq!(
            fs::read(dir.join("ethrex_2026-12-15.log")).unwrap(),
            b"app-log-keep"
        );

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scenario_3_and_4_policy_reverse_rollback_and_compiled_epoch_bump() {
        let dir = temp_datadir("rollback_and_epoch");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        fs::write(dir.join("jwt.hex"), b"jwt-rollback").unwrap();
        fs::write(dir.join("node.key"), b"node-dot-key-rollback").unwrap();
        fs::write(dir.join("node_config.json"), b"{\"enr\":\"rollback\"}").unwrap();

        // Populate an EthrexDB datadir at COMPILED_DATA_EPOCH.
        fs::write(dir.join("ethrexdb.dat"), b"ethrexdb-state").unwrap();
        fs::write(dir.join("ethrexdb.dat.lidx"), b"lidx").unwrap();
        fs::write(dir.join("ethrexdb.dat.sflt"), b"sflt").unwrap();
        fs::write(dir.join("ethrexdb.code"), b"codeslab").unwrap();
        fs::write(dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(dir.join("000001.sst"), b"sst").unwrap();
        write_storage_meta(
            &dir,
            &StorageDatadirMeta::new("ethrexdb", Some(COMPILED_DATA_EPOCH.to_string())),
        )
        .unwrap();

        // Scenario 4 (policy): bumping COMPILED_DATA_EPOCH enables default auto-reset on snap.
        let bumped_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            None,
            &SyncMode::Snap,
            false,
            true,
            true,
            true,
            "ethrexdb-v6-default-2",
            None,
            None,
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert_eq!(bumped_policy.backend, "ethrexdb");
        assert!(bumped_policy.is_default_backend);
        assert_eq!(
            bumped_policy.data_epoch.as_deref(),
            Some("ethrexdb-v6-default-2")
        );
        assert!(bumped_policy.auto_reset_on_mismatch);
        assert!(bumped_policy.auto_reset_on_corrupt);

        // Explicit `--storage-backend ethrexdb` preserves existing COMPILED_DATA_EPOCH and keeps
        // both auto-reset flags OFF by default (explicit-flag safety policy).
        let explicit_ethrexdb_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            Some("ethrexdb"),
            &SyncMode::Snap,
            false,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert_eq!(explicit_ethrexdb_policy.backend, "ethrexdb");
        assert!(!explicit_ethrexdb_policy.is_default_backend);
        assert_eq!(
            explicit_ethrexdb_policy.data_epoch.as_deref(),
            Some(COMPILED_DATA_EPOCH)
        );
        assert!(!explicit_ethrexdb_policy.auto_reset_on_mismatch);
        assert!(!explicit_ethrexdb_policy.auto_reset_on_corrupt);

        // Opt-out via ETHREX_AUTO_RESET_ON_MISMATCH=0 and ETHREX_AUTO_RESET_ON_CORRUPT=0 works.
        let opt_out_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            None,
            &SyncMode::Snap,
            false,
            true,
            true,
            true,
            "ethrexdb-v6-default-2",
            None,
            Some(false),
            Some(false),
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert!(!opt_out_policy.auto_reset_on_mismatch);
        assert!(!opt_out_policy.auto_reset_on_corrupt);

        // Non-Linux / non-auto-transition builds keep default_auto_reset_on_mismatch OFF.
        let non_linux_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            None,
            &SyncMode::Snap,
            false,
            false,
            false,
            false,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert_eq!(non_linux_policy.backend, "rocksdb");
        assert!(!non_linux_policy.auto_reset_on_mismatch);
        assert!(!non_linux_policy.auto_reset_on_corrupt);

        // A build that supports EthrexDB without defaulting to it (macOS, L2) keeps the datadir.
        let opted_in_non_linux_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            None,
            &SyncMode::Snap,
            false,
            false,
            false,
            true,
            COMPILED_DATA_EPOCH,
            None,
            Some(true),
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert_eq!(
            (
                opted_in_non_linux_policy.backend,
                opted_in_non_linux_policy.data_epoch.as_deref()
            ),
            ("ethrexdb", Some(COMPILED_DATA_EPOCH))
        );

        // Scenario 3: Reverse rollback on Linux L1 (main reverted so compiled default flips back
        // to rocksdb). First verify feature-disabled refusal under production `ExpectedDbIdentity`
        // when `ethrexdb.dat` cannot be inspected, then verify full rollback when inspectable.
        let resolve_rollback = |auto_reset_on_mismatch| {
            resolve_l1_storage_policy_with_inputs(
                &dir,
                false,
                None,
                &SyncMode::Snap,
                false,
                false,
                true,
                false,
                COMPILED_DATA_EPOCH,
                None,
                auto_reset_on_mismatch,
                None,
                DEFAULT_MAX_BOOT_FAILURES,
            )
            .unwrap()
        };
        // Replacing EthrexDB with RocksDB is never a default.
        assert!(!resolve_rollback(None).auto_reset_on_mismatch);
        let rollback_policy = resolve_rollback(Some(true));
        assert_eq!(rollback_policy.backend, "rocksdb");
        assert!(rollback_policy.is_default_backend);
        assert_eq!(rollback_policy.data_epoch, None);
        assert!(rollback_policy.auto_reset_on_mismatch);
        assert!(!rollback_policy.auto_reset_on_corrupt);

        #[cfg(not(feature = "ethrexdb"))]
        {
            let mainnet_id = ExpectedDbIdentity {
                chain_id: 1,
                genesis_hash: ethrex_config::networks::Network::mainnet()
                    .get_genesis()
                    .unwrap()
                    .get_block()
                    .hash(),
                sync_mode: "snap",
            };
            // Seed valid schema metadata + sidecar identity (without a RocksDB store) so
            // pre-reset verification advances past schema/identity checks and reaches the
            // feature-disabled `inspect_ethrexdb_head_read_only` guard.
            let _ = fs::remove_file(dir.join("CURRENT"));
            let _ = fs::remove_file(dir.join("000001.sst"));
            fs::write(
                dir.join(ethrex_storage::STORE_METADATA_FILENAME),
                format!(
                    "{{\"schema_version\":{}}}",
                    ethrex_storage::STORE_SCHEMA_VERSION
                ),
            )
            .unwrap();
            write_storage_meta(
                &dir,
                &StorageDatadirMeta::with_identity(
                    "ethrexdb",
                    Some(COMPILED_DATA_EPOCH.to_string()),
                    Some(&mainnet_id),
                ),
            )
            .unwrap();
            let err = prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                rollback_policy.backend,
                rollback_policy.data_epoch.as_deref(),
                rollback_policy.auto_reset_on_mismatch,
                rollback_policy.explicit_mismatch_opt_in,
                rollback_policy.auto_reset_on_mismatch,
                rollback_policy.auto_reset_on_corrupt,
                &mainnet_id,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("without the `ethrexdb` feature"),
                "expected fail-closed refusal in non-ethrexdb binary, got: {err}"
            );
            assert!(dir.join("ethrexdb.dat").exists());
            fs::write(dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
            fs::write(dir.join("000001.sst"), b"sst").unwrap();
        }

        let outcome = prepare_datadir_internal(
            &lock,
            rollback_policy.backend,
            rollback_policy.data_epoch.as_deref(),
            rollback_policy.auto_reset_on_mismatch,
            rollback_policy.explicit_mismatch_opt_in,
            rollback_policy.auto_reset_on_mismatch,
            rollback_policy.auto_reset_on_corrupt,
            rollback_policy.explicit_corrupt_opt_in,
            false,
            None,
        )
        .unwrap();
        assert!(matches!(outcome, DatadirPrepareOutcome::Reset { .. }));
        assert!(!dir.join("ethrexdb.dat").exists());
        assert!(!dir.join("ethrexdb.dat.lidx").exists());
        assert!(!dir.join("ethrexdb.dat.sflt").exists());
        assert!(!dir.join("ethrexdb.code").exists());
        assert!(!dir.join("CURRENT").exists());
        assert!(!dir.join("000001.sst").exists());
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        assert_eq!(
            read_storage_meta(&dir),
            Some(StorageDatadirMeta::new("rocksdb", None))
        );
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"jwt-rollback");
        assert_eq!(
            fs::read(dir.join("node.key")).unwrap(),
            b"node-dot-key-rollback"
        );
        assert_eq!(
            fs::read(dir.join("node_config.json")).unwrap(),
            b"{\"enr\":\"rollback\"}"
        );

        // Subsequent restart on the rolled-back RocksDB binary is Ready (no second wipe).
        let second_outcome = prepare_datadir_internal(
            &lock,
            rollback_policy.backend,
            rollback_policy.data_epoch.as_deref(),
            rollback_policy.auto_reset_on_mismatch,
            rollback_policy.explicit_mismatch_opt_in,
            rollback_policy.auto_reset_on_mismatch,
            rollback_policy.auto_reset_on_corrupt,
            rollback_policy.explicit_corrupt_opt_in,
            false,
            None,
        )
        .unwrap();
        assert_eq!(second_outcome, DatadirPrepareOutcome::Ready);

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn scenario_1_and_4_legacy_rocksdb_cutover_to_ethrexdb_and_epoch_bump_real_stores() {
        use ethrex_config::networks::Network;
        use ethrex_storage::{EngineType, Store};

        let dir = temp_datadir("real_cutover_and_epoch");
        let genesis = Network::mainnet().get_genesis().unwrap();
        let expected_id = ExpectedDbIdentity {
            chain_id: genesis.config.chain_id,
            genesis_hash: genesis.get_block().hash(),
            sync_mode: "snap",
        };

        // Operator/identity files that must survive every transition byte-for-byte.
        fs::write(dir.join("jwt.hex"), b"mainnet-jwt-secret").unwrap();
        fs::write(dir.join("node.key"), b"mainnet-node-dot-key").unwrap();
        fs::write(dir.join("node_config.json"), b"{\"enr\":\"mainnet\"}").unwrap();
        fs::write(dir.join("ethrex_2026-12-15.log"), b"mainnet-app-log").unwrap();

        // Create a REAL legacy RocksDB datadir (NO ethrex_storage_meta.json!) + snap1_trie_scratch.
        {
            let mut store = Store::new(&dir, EngineType::RocksDB).unwrap();
            store.add_initial_state(genesis.clone()).await.unwrap();
            store.flush_all_cfs().unwrap();
        }
        fs::create_dir_all(dir.join("snap1_trie_scratch")).unwrap();
        fs::write(dir.join("snap1_trie_scratch/000001.sst"), b"scratch").unwrap();
        assert!(!dir.join(STORAGE_META_FILENAME).exists());
        assert!(dir.join("CURRENT").exists());

        let lock = DatadirLock::try_acquire(&dir).unwrap();

        // By default a Linux L1 snap-sync node keeps the RocksDB datadir and opens it in place.
        let default_policy = snap_policy(&dir, None, None, None);
        assert_eq!(default_policy.backend, "rocksdb");
        assert!(default_policy.keeps_existing_rocksdb);
        assert_eq!(
            prepare(&lock, &default_policy, &expected_id).unwrap(),
            DatadirPrepareOutcome::Ready
        );
        assert!(dir.join("CURRENT").exists());
        assert!(dir.join("snap1_trie_scratch/000001.sst").exists());
        assert_eq!(
            ethrex_storage::store::read_store_schema_version(&dir).unwrap(),
            Some(ethrex_storage::STORE_SCHEMA_VERSION)
        );
        {
            let store = Store::new(&dir, EngineType::RocksDB).unwrap();
            store.load_initial_state().await.unwrap();
            assert_eq!(
                store.get_canonical_block_hash(0).await.unwrap(),
                Some(expected_id.genesis_hash)
            );
        }

        // With the opt-in the default policy selects ethrexdb + COMPILED_DATA_EPOCH + reset.
        let policy = snap_policy(&dir, None, None, Some(true));
        assert_eq!(policy.backend, "ethrexdb");
        assert!(!policy.keeps_existing_rocksdb);
        assert_eq!(policy.data_epoch.as_deref(), Some(COMPILED_DATA_EPOCH));
        assert!(policy.auto_reset_on_mismatch);
        assert!(policy.auto_reset_on_corrupt);

        let outcome = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            policy.backend,
            policy.data_epoch.as_deref(),
            policy.auto_reset_on_mismatch,
            policy.explicit_mismatch_opt_in,
            policy.auto_reset_on_mismatch,
            policy.auto_reset_on_corrupt,
            &expected_id,
        )
        .unwrap();
        assert!(matches!(outcome, DatadirPrepareOutcome::Reset { .. }));
        assert!(!dir.join("CURRENT").exists());
        assert!(!dir.join("snap1_trie_scratch").exists());
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        assert_eq!(
            read_storage_meta(&dir),
            Some(StorageDatadirMeta::with_identity(
                "ethrexdb",
                Some(COMPILED_DATA_EPOCH.to_string()),
                Some(&expected_id),
            ))
        );
        assert_eq!(
            fs::read(dir.join("jwt.hex")).unwrap(),
            b"mainnet-jwt-secret"
        );
        assert_eq!(
            fs::read(dir.join("node.key")).unwrap(),
            b"mainnet-node-dot-key"
        );
        assert_eq!(
            fs::read(dir.join("node_config.json")).unwrap(),
            b"{\"enr\":\"mainnet\"}"
        );
        assert_eq!(
            fs::read(dir.join("ethrex_2026-12-15.log")).unwrap(),
            b"mainnet-app-log"
        );

        // Open a REAL EthrexDbHybrid store in the transitioned datadir.
        {
            let mut store = Store::new(&dir, EngineType::EthrexDbHybrid).unwrap();
            assert!(store.is_inline_merkle_v2());
            store.add_initial_state(genesis.clone()).await.unwrap();
            store.flush_all_cfs().unwrap();
        }
        assert!(dir.join("ethrexdb.dat").exists());
        assert_eq!(
            ethrex_storage::store::read_store_schema_version(&dir).unwrap(),
            Some(ethrex_storage::ETHREXDB_STORE_SCHEMA_VERSION)
        );

        // Second startup at the same epoch MUST be Ready (zero wipe).
        assert_eq!(
            prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                policy.backend,
                policy.data_epoch.as_deref(),
                policy.auto_reset_on_mismatch,
                policy.explicit_mismatch_opt_in,
                true,
                true,
                &expected_id,
            )
            .unwrap(),
            DatadirPrepareOutcome::Ready
        );
        assert!(dir.join("ethrexdb.dat").exists());

        // Scenario 4: Bump COMPILED_DATA_EPOCH -> cleanly wipes and writes the new epoch.
        let bumped_outcome = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            "ethrexdb",
            Some("ethrexdb-v6-default-2"),
            true,
            false,
            true,
            true,
            &expected_id,
        )
        .unwrap();
        assert!(matches!(
            bumped_outcome,
            DatadirPrepareOutcome::Reset { .. }
        ));
        assert!(!dir.join("ethrexdb.dat").exists());
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        assert_eq!(
            read_storage_meta(&dir),
            Some(StorageDatadirMeta::with_identity(
                "ethrexdb",
                Some("ethrexdb-v6-default-2".to_string()),
                Some(&expected_id),
            ))
        );
        assert_eq!(
            fs::read(dir.join("jwt.hex")).unwrap(),
            b"mainnet-jwt-secret"
        );
        assert_eq!(
            fs::read(dir.join("node.key")).unwrap(),
            b"mainnet-node-dot-key"
        );
        assert_eq!(
            fs::read(dir.join("node_config.json")).unwrap(),
            b"{\"enr\":\"mainnet\"}"
        );

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scenario_6_protected_errors_never_wipe_or_increment_boot_failures() {
        use ethrex_config::networks::{Network, PublicNetwork};
        use ethrex_storage::{
            ETHREXDB_STORE_SCHEMA_VERSION, EngineType, STORE_SCHEMA_VERSION, Store,
        };

        // 6a: Wrong network across transition (Sepolia RocksDB datadir opened for Mainnet) ->
        // MUST refuse with IncompatibleChainConfig, wipe ZERO files, and leave boot failures 0.
        let dir = temp_datadir("protected_wrong_network");
        let sepolia = Network::PublicNetwork(PublicNetwork::Sepolia)
            .get_genesis()
            .unwrap();
        let mainnet = Network::mainnet().get_genesis().unwrap();
        let mainnet_id = ExpectedDbIdentity {
            chain_id: mainnet.config.chain_id,
            genesis_hash: mainnet.get_block().hash(),
            sync_mode: "snap",
        };
        fs::write(dir.join("jwt.hex"), b"sepolia-jwt").unwrap();
        {
            let mut store = Store::new(&dir, EngineType::RocksDB).unwrap();
            store.add_initial_state(sepolia).await.unwrap();
            store.flush_all_cfs().unwrap();
        }
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let err = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            "rocksdb",
            Some("forced-epoch"),
            true,
            false,
            true,
            false,
            &mainnet_id,
        )
        .unwrap_err();
        assert!(
            matches!(err, StoreError::IncompatibleChainConfig),
            "expected IncompatibleChainConfig, got: {err}"
        );
        assert!(dir.join("CURRENT").exists());
        assert_eq!(read_boot_failure_state(&dir).consecutive_failures, 0);

        // 6a-ii: Contradictory marker recovery: a Mainnet v1 transition marker sitting alongside
        // an intact Sepolia RocksDB database MUST fail closed with IncompatibleChainConfig!
        fs::write(
            dir.join(TRANSITION_MARKER_FILENAME),
            format!(
                "{{\"version\":1,\"reset_kind\":\"mismatch\",\"target_backend\":\"rocksdb\",\"target_chain_id\":1,\"target_genesis_hash\":\"{:#x}\",\"target_sync_mode\":\"snap\",\"reason\":\"contradictory\",\"started_unix\":1}}",
                mainnet_id.genesis_hash
            ),
        )
        .unwrap();
        let contra_err = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            "rocksdb",
            None,
            true,
            false,
            true,
            false,
            &mainnet_id,
        )
        .unwrap_err();
        assert!(
            matches!(contra_err, StoreError::IncompatibleChainConfig),
            "marker recovery next to contradictory intact Sepolia DB must fail closed, got: {contra_err}"
        );
        assert!(dir.join("CURRENT").exists());
        fs::remove_file(dir.join(TRANSITION_MARKER_FILENAME)).unwrap();

        // 6b: Newer-schema downgrade AND schema version 0 protection -> refuse even with auto-reset.
        for bad_schema in [
            0u64,
            STORE_SCHEMA_VERSION + 1,
            ETHREXDB_STORE_SCHEMA_VERSION + 1,
        ] {
            fs::write(
                dir.join("metadata.json"),
                format!("{{\"schema_version\":{bad_schema}}}"),
            )
            .unwrap();
            let schema_err = prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                "rocksdb",
                Some("forced-epoch"),
                true,
                false,
                true,
                false,
                &mainnet_id,
            )
            .unwrap_err();
            assert!(
                matches!(
                    schema_err,
                    StoreError::IncompatibleDBVersion { found, expected }
                    if found == bad_schema && expected == STORE_SCHEMA_VERSION
                ),
                "expected IncompatibleDBVersion refusal for schema {bad_schema}, got: {schema_err}"
            );
            assert!(dir.join("CURRENT").exists());
            assert_eq!(read_boot_failure_state(&dir).consecutive_failures, 0);
        }

        // 6b-ii: Malformed metadata.json MUST fail closed (never bypass schema check and wipe!).
        fs::write(dir.join("metadata.json"), b"{not-valid-json").unwrap();
        assert!(
            prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                "rocksdb",
                Some("forced-epoch"),
                true,
                false,
                true,
                false,
                &mainnet_id,
            )
            .is_err()
        );
        assert!(dir.join("CURRENT").exists());

        // 6b-iii: Unidentified populated DB (missing CURRENT, SSTs present, no storage meta)
        // MUST fail closed instead of wiping without positive chain/genesis identity!
        let unid_dir = temp_datadir("unidentified_populated");
        let unid_lock = DatadirLock::try_acquire(&unid_dir).unwrap();
        fs::write(
            unid_dir.join("metadata.json"),
            format!("{{\"schema_version\":{STORE_SCHEMA_VERSION}}}"),
        )
        .unwrap();
        fs::write(unid_dir.join("000001.sst"), b"populated-sst").unwrap();
        let unid_err = prepare_datadir_for_backend_and_epoch_checked(
            &unid_lock,
            "rocksdb",
            Some("forced-epoch"),
            true,
            false,
            true,
            false,
            &mainnet_id,
        )
        .unwrap_err();
        assert!(
            unid_err.to_string().contains("cannot positively verify"),
            "expected positive-identity refusal, got: {unid_err}"
        );
        assert!(unid_dir.join("000001.sst").exists());
        drop(unid_lock);
        let _ = fs::remove_dir_all(&unid_dir);

        // 6b-iv: L2 artifacts (`rollup_store*`, `checkpoint_batch_*`) MUST fail closed even when
        // backend/epoch match, while explicit `wipe_db_state_for_explicit_removedb` cleans them.
        fs::write(
            dir.join("metadata.json"),
            format!("{{\"schema_version\":{}}}", STORE_SCHEMA_VERSION),
        )
        .unwrap();
        fs::create_dir_all(dir.join("rollup_store")).unwrap();
        fs::write(dir.join("rollup_store/db.sqlite"), b"l2-state").unwrap();
        let l2_err = prepare_datadir_non_destructive(&lock, "rocksdb", None, false).unwrap_err();
        assert!(
            l2_err.to_string().contains("L2"),
            "expected L2 protection error even on matching backend, got: {l2_err}"
        );
        assert!(dir.join("rollup_store/db.sqlite").exists());
        assert!(dir.join("CURRENT").exists());

        // Operator files sharing a `rollup_store` or `checkpoint_batch_` prefix (e.g. backups/notes)
        // MUST survive explicit removedb while the actual `rollup_store` and `checkpoint_batch_42`
        // artifacts are deleted.
        fs::write(dir.join("rollup_store_notes.txt"), b"keep-me").unwrap();
        fs::create_dir_all(dir.join("checkpoint_batch_42")).unwrap();
        fs::create_dir_all(dir.join("checkpoint_batch_42.backup")).unwrap();
        fs::write(dir.join("checkpoint_batch_42.notes.txt"), b"keep-cp").unwrap();

        // 6b-v: Non-RocksDB protected operator file `peers.ldb` must NOT trigger RocksDB detection!
        let peers_only_dir = temp_datadir("peers_ldb_only");
        fs::write(peers_only_dir.join("peers.ldb"), b"operator-peers").unwrap();
        assert_eq!(
            detect_existing_datadir_state(&peers_only_dir).unwrap(),
            (None, None, false)
        );
        let _ = fs::remove_dir_all(&peers_only_dir);

        // 6b-vi: Malformed env values MUST fail closed (never silently enabling destructive defaults).
        assert!(parse_env_bool_override("ETHREX_AUTO_RESET_ON_MISMATCH", Some("nope")).is_err());
        assert!(parse_env_bool_override("ETHREX_AUTO_RESET_ON_CORRUPT", Some("falsee")).is_err());
        assert!(parse_max_boot_failures(Some("0")).is_err());
        assert!(parse_max_boot_failures(Some("abc")).is_err());
        assert_eq!(
            parse_env_bool_override("ETHREX_AUTO_RESET_ON_MISMATCH", Some("0")).unwrap(),
            Some(false)
        );
        assert_eq!(
            parse_env_bool_override("ETHREX_AUTO_RESET_ON_MISMATCH", Some("1")).unwrap(),
            Some(true)
        );

        // 6b-vii: Corrupt, incomplete, OR invalid-sync-mode v1 transition markers MUST fail closed!
        let bad_marker_dir = temp_datadir("corrupt_marker");
        let bad_marker_lock = DatadirLock::try_acquire(&bad_marker_dir).unwrap();
        fs::write(bad_marker_dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        let bogus_mode_marker = format!(
            "{{\"version\":1,\"reset_kind\":\"mismatch\",\"target_backend\":\"rocksdb\",\"target_chain_id\":1,\"target_genesis_hash\":\"{:#x}\",\"target_sync_mode\":\"bogus\",\"reason\":\"bad-mode\",\"started_unix\":1}}",
            mainnet_id.genesis_hash
        );
        for bad_json in [
            "{broken-json",
            r#"{"version":1,"reset_kind":"mismatch","target_backend":"ethrexdb","reason":"incomplete","started_unix":1}"#,
            bogus_mode_marker.as_str(),
        ] {
            fs::write(bad_marker_dir.join(TRANSITION_MARKER_FILENAME), bad_json).unwrap();
            assert!(
                prepare_datadir_for_backend_and_epoch_checked(
                    &bad_marker_lock,
                    "rocksdb",
                    None,
                    true,
                    true,
                    true,
                    true,
                    &mainnet_id,
                )
                .is_err(),
                "expected refusal for bad/incomplete/bogus-mode marker: {bad_json}"
            );
            assert!(bad_marker_dir.join("CURRENT").exists());
        }
        drop(bad_marker_lock);
        let _ = fs::remove_dir_all(&bad_marker_dir);

        // 6c: Concurrent DatadirLock held -> second acquire fails closed without wiping.
        let lock_err = DatadirLock::try_acquire(&dir).unwrap_err();
        assert!(lock_err.to_string().contains("exclusively locked"));
        assert!(!is_auto_resettable_open_error(&lock_err));
        assert!(dir.join("CURRENT").exists());
        assert_eq!(read_boot_failure_state(&dir).consecutive_failures, 0);

        // Explicit removedb removes `rollup_store` and `checkpoint_batch_42` while strictly
        // preserving operator files/backups sharing their prefixes.
        wipe_db_state_for_explicit_removedb(&lock).unwrap();
        assert!(!dir.join("rollup_store").exists());
        assert!(!dir.join("checkpoint_batch_42").exists());
        assert_eq!(
            fs::read(dir.join("rollup_store_notes.txt")).unwrap(),
            b"keep-me"
        );
        assert!(dir.join("checkpoint_batch_42.backup").exists());
        assert_eq!(
            fs::read(dir.join("checkpoint_batch_42.notes.txt")).unwrap(),
            b"keep-cp"
        );

        drop(lock);
        let _ = fs::remove_dir_all(&dir);

        // 6d: Read-only datadir -> fails closed without wiping or writing boot failures.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_dir = temp_datadir("protected_readonly");
            fs::write(ro_dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            let ro_attempt = DatadirLock::try_acquire(&ro_dir);
            let is_root = fs::write(ro_dir.join(".root_probe"), b"x").is_ok();
            let _ = fs::remove_file(ro_dir.join(".root_probe"));
            if !is_root {
                assert!(
                    ro_attempt.is_err(),
                    "read-only datadir must refuse lock acquisition"
                );
                assert!(ro_dir.join("CURRENT").exists());
                assert_eq!(read_boot_failure_state(&ro_dir).consecutive_failures, 0);
            }
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_dir_all(&ro_dir);
        }
    }

    #[tokio::test]
    async fn scenario_7_syncmode_full_on_existing_rocksdb_never_wipes_and_auto_opens() {
        use ethrex_config::networks::Network;
        use ethrex_storage::{EngineType, Store};

        let dir = temp_datadir("full_mode_rocksdb");
        let genesis = Network::mainnet().get_genesis().unwrap();
        let chain_id = genesis.config.chain_id;

        // Create a REAL existing RocksDB datadir (no ethrex_storage_meta.json).
        {
            let mut store = Store::new(&dir, EngineType::RocksDB).unwrap();
            store.add_initial_state(genesis.clone()).await.unwrap();
            store.flush_all_cfs().unwrap();
        }
        assert!(dir.join("CURRENT").exists());
        assert!(!dir.join(STORAGE_META_FILENAME).exists());

        let lock = DatadirLock::try_acquire(&dir).unwrap();

        // Even on a Linux `--features ethrexdb` binary where snap defaults to ethrexdb,
        // `--syncmode full` without explicit `--storage-backend` MUST auto-detect RocksDB and
        // NEVER auto-wipe!
        let full_id = ExpectedDbIdentity {
            chain_id,
            genesis_hash: genesis.get_block().hash(),
            sync_mode: "full",
        };
        let full_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            None,
            &SyncMode::Full,
            false,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert_eq!(full_policy.backend, "rocksdb");
        assert!(full_policy.is_default_backend);
        assert!(full_policy.auto_detected_existing_backend);
        assert_eq!(full_policy.data_epoch, None);
        assert!(!full_policy.auto_reset_on_mismatch);
        assert!(!full_policy.auto_reset_on_corrupt);

        let outcome = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            full_policy.backend,
            full_policy.data_epoch.as_deref(),
            full_policy.auto_reset_on_mismatch,
            full_policy.explicit_mismatch_opt_in,
            false,
            false,
            &full_id,
        )
        .unwrap();
        assert_eq!(outcome, DatadirPrepareOutcome::Ready);
        assert!(dir.join("CURRENT").exists());
        // Prepare MUST NOT stamp metadata onto an existing unvalidated DB before store open!
        assert!(read_storage_meta(&dir).is_none());

        // Reopen with RocksDB, validate genesis, and THEN stamp validated full-mode metadata.
        let mut store = Store::new(&dir, EngineType::RocksDB).unwrap();
        assert!(!store.is_inline_merkle_v2());
        store.add_initial_state(genesis.clone()).await.unwrap();
        assert_eq!(store.get_chain_config().chain_id, chain_id);
        drop(store);
        stamp_validated_storage_meta(
            &lock,
            full_policy.backend,
            full_policy.data_epoch.as_deref(),
            &full_id,
        )
        .unwrap();
        assert_eq!(
            read_storage_meta(&dir).unwrap().sync_mode.as_deref(),
            Some("full")
        );

        // Even if a DB was originally stamped `sync_mode: "snap"`, opening it in `full` mode
        // monotonically upgrades `sync_mode` to `"full"` so a subsequent snap boot never wipes it!
        write_storage_meta(
            &dir,
            &StorageDatadirMeta::with_identity(
                "rocksdb",
                None,
                Some(&ExpectedDbIdentity {
                    chain_id,
                    genesis_hash: genesis.get_block().hash(),
                    sync_mode: "snap",
                }),
            ),
        )
        .unwrap();
        stamp_validated_storage_meta(&lock, "rocksdb", None, &full_id).unwrap();
        assert_eq!(
            read_storage_meta(&dir).unwrap().sync_mode.as_deref(),
            Some("full")
        );

        // Once stamped `sync_mode: "full"`, a subsequent accidental default `--syncmode snap`
        // launch MUST fail closed and NEVER wipe the full-sync database!
        let snap_id = ExpectedDbIdentity {
            chain_id,
            genesis_hash: genesis.get_block().hash(),
            sync_mode: "snap",
        };
        let full_guard_err = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            "rocksdb",
            Some(COMPILED_DATA_EPOCH),
            true,
            false,
            true,
            false,
            &snap_id,
        )
        .unwrap_err();
        assert!(
            full_guard_err
                .to_string()
                .contains("initialized in 'full' mode"),
            "expected full-mode protection error, got: {full_guard_err}"
        );
        assert!(dir.join("CURRENT").exists());

        // `--dev` mode also never auto-wipes and defaults to rocksdb.
        let dev_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            None,
            &SyncMode::Snap,
            true,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert_eq!(dev_policy.backend, "rocksdb");
        assert!(!dev_policy.auto_reset_on_mismatch);
        assert!(!dev_policy.auto_reset_on_corrupt);

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "ethrexdb")]
    #[test]
    fn scenario_5_truncated_and_zeroed_ethrexdb_auto_heals_by_default_on_snap_and_respects_opt_out()
    {
        use ethrex_storage::{EngineType, Store};
        use std::io::{Seek, SeekFrom, Write};

        let dir = temp_datadir("scenario5_corrupt_default");
        let lock = DatadirLock::try_acquire(&dir).unwrap();
        fs::write(dir.join("jwt.hex"), b"snap-jwt").unwrap();
        fs::write(dir.join("node.key"), b"snap-node-key").unwrap();

        // Default L1 snap-sync ethrexdb policy has auto_reset_on_corrupt == true.
        let snap_policy = resolve_l1_storage_policy_with_inputs(
            &dir,
            false,
            None,
            &SyncMode::Snap,
            false,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            DEFAULT_MAX_BOOT_FAILURES,
        )
        .unwrap();
        assert!(snap_policy.auto_reset_on_corrupt);

        // Case 5a: Both root slots zeroed (0..8192 = 0x00).
        {
            let store = Store::new(&dir, EngineType::EthrexDbHybrid).unwrap();
            store.flush_all_cfs().unwrap();
        }
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(dir.join("ethrexdb.dat"))
                .unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(&[0u8; 8192]).unwrap();
            f.sync_all().unwrap();
        }
        let zeroed_err = match Store::new(&dir, EngineType::EthrexDbHybrid) {
            Ok(_) => panic!("expected zeroed roots to fail open"),
            Err(err) => err,
        };
        // Corrupt ethrexdb.dat with mismatched persisted network identity MUST fail closed!
        let mainnet_genesis = ethrex_config::networks::Network::mainnet()
            .get_genesis()
            .unwrap();
        let mainnet_id = ExpectedDbIdentity {
            chain_id: mainnet_genesis.config.chain_id,
            genesis_hash: mainnet_genesis.get_block().hash(),
            sync_mode: "snap",
        };
        let wrong_net_id = ExpectedDbIdentity {
            chain_id: 11155111,
            genesis_hash: ethrex_common::H256::repeat_byte(0xBB),
            sync_mode: "snap",
        };
        write_storage_meta(
            &dir,
            &StorageDatadirMeta::with_identity(
                "ethrexdb",
                Some(COMPILED_DATA_EPOCH.to_string()),
                Some(&mainnet_id),
            ),
        )
        .unwrap();
        assert!(
            maybe_reset_on_corrupt_open_error_with_identity(
                &zeroed_err,
                Some(&lock),
                snap_policy.auto_reset_on_corrupt,
                snap_policy.backend,
                snap_policy.data_epoch.as_deref(),
                &wrong_net_id,
            )
            .is_err()
        );
        assert!(dir.join("ethrexdb.dat").exists());

        // Matching identity auto-heals cleanly!
        assert!(
            maybe_reset_on_corrupt_open_error_with_identity(
                &zeroed_err,
                Some(&lock),
                snap_policy.auto_reset_on_corrupt,
                snap_policy.backend,
                snap_policy.data_epoch.as_deref(),
                &mainnet_id,
            )
            .unwrap()
        );
        assert!(!dir.join("ethrexdb.dat").exists());
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"snap-jwt");
        assert_eq!(fs::read(dir.join("node.key")).unwrap(), b"snap-node-key");

        // Case 5b: Truncated ethrexdb.dat (128 bytes) -> auto-heals cleanly.
        {
            let store = Store::new(&dir, EngineType::EthrexDbHybrid).unwrap();
            store.flush_all_cfs().unwrap();
        }
        fs::OpenOptions::new()
            .write(true)
            .open(dir.join("ethrexdb.dat"))
            .unwrap()
            .set_len(128)
            .unwrap();
        let truncated_err = match Store::new(&dir, EngineType::EthrexDbHybrid) {
            Ok(_) => panic!("expected truncated ethrexdb.dat to fail open"),
            Err(err) => err,
        };
        assert!(
            is_auto_resettable_open_error(&truncated_err),
            "truncated ethrexdb.dat error must be auto-resettable, got: {truncated_err}"
        );
        assert!(
            maybe_reset_on_corrupt_open_error(
                &truncated_err,
                Some(&lock),
                snap_policy.auto_reset_on_corrupt,
                snap_policy.backend,
                snap_policy.data_epoch.as_deref(),
            )
            .unwrap()
        );
        assert!(!dir.join("ethrexdb.dat").exists());
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        let reopened = Store::new(&dir, EngineType::EthrexDbHybrid).unwrap();
        assert!(reopened.is_inline_merkle_v2());
        drop(reopened);

        // Case 5c: 3-boot crash loop auto-heals under default snap policy via the production
        // identity-aware reset gate (`execute_crash_loop_reset_with_identity`), and refuses
        // mismatched network identity!
        for expected in 1..=3 {
            assert_eq!(
                crash_loop_threshold_reached(
                    &dir,
                    snap_policy.auto_reset_on_corrupt,
                    snap_policy.max_boot_failures,
                ),
                None
            );
            assert_eq!(
                record_in_flight_boot(
                    &lock,
                    snap_policy.auto_reset_on_corrupt,
                    snap_policy.max_boot_failures,
                )
                .unwrap(),
                expected
            );
        }
        let (prior, threshold) = crash_loop_threshold_reached(
            &dir,
            snap_policy.auto_reset_on_corrupt,
            snap_policy.max_boot_failures,
        )
        .unwrap();
        // Stamp matching identity on the reopened store metadata, verify wrong-network refuses,
        // then verify matching identity resets cleanly.
        write_storage_meta(
            &dir,
            &StorageDatadirMeta::with_identity(
                snap_policy.backend,
                snap_policy.data_epoch.clone(),
                Some(&mainnet_id),
            ),
        )
        .unwrap();
        assert!(
            execute_crash_loop_reset_with_identity(
                &lock,
                snap_policy.backend,
                snap_policy.data_epoch.as_deref(),
                prior,
                threshold,
                &wrong_net_id,
            )
            .is_err()
        );
        assert!(dir.join("ethrexdb.dat").exists());

        execute_crash_loop_reset_with_identity(
            &lock,
            snap_policy.backend,
            snap_policy.data_epoch.as_deref(),
            prior,
            threshold,
            &mainnet_id,
        )
        .unwrap();
        assert!(!dir.join("ethrexdb.dat").exists());
        assert!(!dir.join(TRANSITION_MARKER_FILENAME).exists());
        assert_eq!(read_boot_failure_state(&dir).consecutive_failures, 0);
        assert_eq!(fs::read(dir.join("jwt.hex")).unwrap(), b"snap-jwt");
        assert_eq!(fs::read(dir.join("node.key")).unwrap(), b"snap-node-key");

        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_recovery_rejects_operational_io_errors_and_intact_foreign_db_without_schema_file() {
        // Operational / hardware I/O errors and unknown errors MUST NEVER be whitelisted as
        // interrupted-wipe remnants, and MUST be protected from incrementing crash-loop failures.
        for rejected in [
            StoreError::Custom(
                "Failed to get from CHAIN_DATA: IO error: while pread to offset 0: Input/output error"
                    .to_string(),
            ),
            StoreError::Custom(
                "Failed to open RocksDB read-only: IO error: device error".to_string(),
            ),
            StoreError::Custom("Failed to list RocksDB CFs: EIO".to_string()),
            StoreError::Custom(
                "Failed to open RocksDB read-only: IO error: /data/corruption:/CURRENT: Invalid argument"
                    .to_string(),
            ),
            StoreError::Custom(
                "Failed to list RocksDB CFs: IO error: No such file or directory: /unidentified/path"
                    .to_string(),
            ),
            StoreError::Custom(
                "Failed to list RocksDB CFs: IO error: No such file or directory: /data/current-backup/unrelated"
                    .to_string(),
            ),
            StoreError::Custom(
                "Failed to list RocksDB CFs: IO error: No such file or directory: /data/archive.sst.backup/unrelated"
                    .to_string(),
            ),
            StoreError::Custom(
                "Failed to list RocksDB CFs: IO error: No such file or directory: /data/current backup/unrelated"
                    .to_string(),
            ),
            StoreError::Custom("unexpected error during identity read".to_string()),
            StoreError::IncompatibleChainConfig,
        ] {
            assert!(
                !is_interrupted_wipe_remnant_error(&rejected),
                "must reject operational/unknown error during marker recovery: {rejected}"
            );
        }
        assert!(is_protected_startup_error(&eyre::eyre!(
            "Failed to get from CHAIN_DATA: IO error: while pread: Input/output error"
        )));
        assert!(is_protected_startup_error(&eyre::eyre!(
            "RocksDB IO error: transient storage fault"
        )));

        // Structural remnants of an interrupted wipe ARE explicitly whitelisted.
        for allowed in [
            StoreError::Custom(
                "Failed to list RocksDB CFs: IO error: No such file or directory: While opening a file for sequentially reading: /data/MANIFEST-000004: No such file or directory"
                    .to_string(),
            ),
            StoreError::Custom(
                "Failed to open RocksDB read-only: Corruption: CURRENT file does not end with newline"
                    .to_string(),
            ),
        ] {
            assert!(
                is_interrupted_wipe_remnant_error(&allowed),
                "must allow genuine interrupted-wipe structural remnant: {allowed}"
            );
        }

        // An intact Sepolia RocksDB database whose `metadata.json` was removed + no storage
        // sidecar + a valid Mainnet transition marker MUST still fail closed with
        // `IncompatibleChainConfig` instead of wiping Sepolia!
        let dir = temp_datadir("p0_2_missing_schema_foreign_db");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let sepolia_genesis = ethrex_config::networks::Network::PublicNetwork(
            ethrex_config::networks::PublicNetwork::Sepolia,
        )
        .get_genesis()
        .unwrap();
        rt.block_on(async {
            let mut store =
                ethrex_storage::Store::new(&dir, ethrex_storage::EngineType::RocksDB).unwrap();
            store.add_initial_state(sepolia_genesis).await.unwrap();
        });
        // Delete `metadata.json` while leaving the intact Sepolia RocksDB DB on disk.
        let _ = fs::remove_file(dir.join(ethrex_storage::STORE_METADATA_FILENAME));
        let mainnet_ghash = ethrex_config::networks::Network::mainnet()
            .get_genesis()
            .unwrap()
            .get_block()
            .hash();
        let mainnet_id = ExpectedDbIdentity {
            chain_id: 1,
            genesis_hash: mainnet_ghash,
            sync_mode: "snap",
        };
        fs::write(
            dir.join(TRANSITION_MARKER_FILENAME),
            format!(
                "{{\"version\":1,\"reset_kind\":\"mismatch\",\"target_backend\":\"rocksdb\",\"target_chain_id\":1,\"target_genesis_hash\":\"{mainnet_ghash:#x}\",\"target_sync_mode\":\"snap\",\"reason\":\"forged\",\"started_unix\":1}}"
            ),
        )
        .unwrap();

        let lock = DatadirLock::try_acquire(&dir).unwrap();
        let err = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            "rocksdb",
            Some(COMPILED_DATA_EPOCH),
            true,
            false,
            true,
            true,
            &mainnet_id,
        )
        .unwrap_err();
        assert!(
            matches!(err, StoreError::IncompatibleChainConfig),
            "intact Sepolia DB without metadata.json must fail closed on Mainnet marker: {err}"
        );
        assert!(dir.join("CURRENT").exists());

        // Unknown or blank persisted backend in `ethrex_storage_meta.json` MUST fail
        // closed instead of authorizing an automatic mismatch wipe!
        let typo_meta_dir = temp_datadir("p1_5_unknown_persisted_backend");
        fs::write(typo_meta_dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(
            typo_meta_dir.join(STORAGE_META_FILENAME),
            b"{\"backend\":\"rocksbd\",\"data_epoch\":null}",
        )
        .unwrap();
        assert!(read_storage_meta_checked(&typo_meta_dir).is_err());
        fs::write(
            typo_meta_dir.join(STORAGE_META_FILENAME),
            b"{\"backend\":\"   \",\"data_epoch\":null}",
        )
        .unwrap();
        assert!(read_storage_meta_checked(&typo_meta_dir).is_err());

        // Non-destructive preparation allows L2 rollup artifacts ONLY when
        // `allow_l2_artifacts` is true (e.g. `import --l2` / `import-bench --l2`).
        let l2_dir = temp_datadir("p1_5_l2_non_destructive");
        fs::create_dir_all(l2_dir.join("rollup_store")).unwrap();
        let l2_lock = DatadirLock::try_acquire(&l2_dir).unwrap();
        assert!(prepare_datadir_non_destructive(&l2_lock, "rocksdb", None, false).is_err());
        assert!(prepare_datadir_non_destructive(&l2_lock, "rocksdb", None, true).is_ok());

        drop(lock);
        drop(l2_lock);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&l2_dir);
        let _ = fs::remove_dir_all(&typo_meta_dir);
    }

    #[test]
    fn symlink_traversal_marker_safety_and_corruption_classifier_regressions() {
        // Genuine RocksDB Corruption diagnostics naming a datadir with `ethrex_` in its
        // path MUST still be recognized as auto-resettable corruption, while operational I/O and
        // config errors remain excluded.
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to get from chain_data: Corruption: block checksum mismatch in /data/ethrex_node/000123.sst"
                .to_string(),
        )));
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to open RocksDB with all CFs: Corruption: corrupted manifest in /data/ethrex_node/MANIFEST-000001"
                .to_string(),
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to get from chain_data: IO error: Input/output error in /data/ethrex_node/000123.sst"
                .to_string(),
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "invalid ETHREXDB_IO_BACKEND=bogus".to_string(),
        )));

        // Shared filename-aware structural-remnant classifier rejects unrelated missing
        // files even under valid RocksDB wrappers.
        assert!(!ethrex_storage::is_rocksdb_structural_remnant_error(
            &StoreError::Custom(
                "Failed to open RocksDB read-only: NotFound: /data/current backup/unrelated"
                    .to_string(),
            ),
        ));

        // Exact numeric EthrexDB staging/pivot-temp/sidecar
        // predicates reject unrelated files (`ethrexdb.staging-notes`,
        // `ethrexdb.dat.staging.2026.12.15`, `ethrexdb.pivot_manifest.tmp.operator`) while
        // recognizing exact staging files and their `.lidx`/`.sflt`/`.sflt.tmp` sidecars.
        assert!(!ethrex_storage::is_ethrexdb_presence_filename(
            "ethrexdb.staging-notes"
        ));
        assert!(!ethrex_storage::is_ethrexdb_artifact_filename(
            "ethrexdb.staging-notes"
        ));
        assert!(!ethrex_storage::is_ethrexdb_presence_filename(
            "ethrexdb.dat.staging.2026.12.15"
        ));
        assert!(!ethrex_storage::is_ethrexdb_artifact_filename(
            "ethrexdb.dat.staging.2026.12.15"
        ));
        assert!(!ethrex_storage::is_ethrexdb_pivot_temp_filename(
            "ethrexdb.pivot_manifest.tmp.operator"
        ));
        assert!(!ethrex_storage::is_ethrexdb_artifact_filename(
            "ethrexdb.pivot_manifest.tmp.operator"
        ));
        assert!(ethrex_storage::is_ethrexdb_pivot_temp_filename(
            "ethrexdb.pivot_manifest.tmp.12345"
        ));
        assert!(ethrex_storage::is_ethrexdb_pivot_temp_filename(
            "ethrexdb.dat.prev.tmp.12345"
        ));
        assert!(ethrex_storage::is_ethrexdb_presence_filename(
            "ethrexdb.dat.staging.1234.999"
        ));
        assert!(ethrex_storage::is_ethrexdb_staging_or_sidecar_filename(
            "ethrexdb.dat.staging.1234.999.lidx"
        ));
        assert!(ethrex_storage::is_ethrexdb_staging_or_sidecar_filename(
            "ethrexdb.dat.staging.1234.999.sflt"
        ));
        assert!(ethrex_storage::is_ethrexdb_staging_or_sidecar_filename(
            "ethrexdb.dat.staging.1234.999.sflt.tmp"
        ));
        assert!(ethrex_storage::is_ethrexdb_staging_or_sidecar_filename(
            ".ethrexdb.dat.staging.1234.999.lidx.tmp.550e8400-e29b-41d4-a716-446655440000"
        ));
        // Unrelated operator backups sharing prefixes must NEVER be wiped.
        for operator_backup in [
            "ethrexdb.code.backup",
            "code.slab.archive",
            "ethrexdb.dat.sflt.operator",
            "warm_start_keys.bin.backup",
            ".ethrex_transition_in_progress.tmp.notes",
            ".ethrexdb.dat.lidx.tmp.notes",
            "LOG.old.backup",
            "LOG.old.operator",
        ] {
            assert!(
                !is_wipeable_db_file(operator_backup),
                "operator backup '{operator_backup}' must never be wipeable"
            );
        }
        assert!(is_wipeable_db_file("LOG.old.1734200000123456"));
        assert!(is_wipeable_db_file("metadata.json.tmp.1234.567890"));
        // Paths like `/data/lock files/MANIFEST-000001` must NOT trigger lock
        // status exclusions while genuine lock-file status segments still stay protected.
        assert!(ethrex_storage::is_rocksdb_structural_remnant_error(
            &StoreError::Custom(
                "Failed to open RocksDB read-only: IO error: No such file or directory: /data/lock files/MANIFEST-000001"
                    .to_string(),
            ),
        ));
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to get from chain_data: Corruption: bad block in /data/lock files/000123.sst"
                .to_string(),
        )));
        // EthrexDB operational I/O failures (`I/O error:` / `OS I/O error:`) MUST be
        // protected during startup recovery so transient disk/NFS timeouts cannot increment the
        // crash-loop counter, while structural page validation & page-truncation EOF stay
        // auto-resettable.
        assert!(is_protected_startup_error(&eyre::eyre!(
            "ethrexdb: tree error: I/O error: OS I/O error: Connection timed out (os error 110)"
        )));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: tree error: I/O error: OS I/O error: Connection timed out (os error 110)"
                .to_string(),
        )));
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: I/O error: page validation error: invalid page checksum".to_string(),
        )));
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "ethrexdb: I/O error: unexpected EOF reading page 42".to_string(),
        )));
        let staging_dir = temp_datadir("unrelated_staging");
        fs::write(staging_dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(staging_dir.join("ethrexdb.staging-notes"), b"notes").unwrap();
        fs::write(
            staging_dir.join("ethrexdb.dat.staging.2026.12.15"),
            b"dated-notes",
        )
        .unwrap();
        let (detected_backend, _, _) = detect_existing_datadir_state(&staging_dir).unwrap();
        assert_eq!(detected_backend.as_deref(), Some("rocksdb"));
        fs::create_dir_all(staging_dir.join("ethrexdb.dat")).unwrap();
        assert!(detect_existing_datadir_state(&staging_dir).is_err());
        let _ = fs::remove_dir_all(&staging_dir);

        // Lock path matching must NOT suppress genuine corruption or
        // remnants under `/data/locked_volume/` OR `/data/lock backup/`, while still protecting
        // actual `/data/db/LOCK` errors (including datadirs containing spaces).
        assert!(is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to get from chain_data: Corruption: checksum mismatch in /data/locked_volume/000123.sst"
                .to_string(),
        )));
        assert!(ethrex_storage::is_rocksdb_structural_remnant_error(
            &StoreError::Custom(
                "Failed to open RocksDB read-only: IO error: No such file or directory: /data/lock backup/MANIFEST-000001"
                    .to_string(),
            ),
        ));
        assert!(!is_auto_resettable_open_error(&StoreError::Custom(
            "Failed to open RocksDB with all CFs: IO error: While lock file: /data/my db/LOCK: Resource temporarily unavailable"
                .to_string(),
        )));
        assert!(!ethrex_storage::is_rocksdb_structural_remnant_error(
            &StoreError::Custom(
                "Failed to open RocksDB read-only: Corruption: /data/db/LOCK".to_string(),
            ),
        ));

        // Full-sync auto-detection with an interrupted EthrexDB transition marker
        // MUST resolve back to the marker's target backend (`ethrexdb`), not silently switch to
        // `rocksdb`.
        {
            let full_marker_dir = temp_datadir("full_marker_target");
            fs::write(
                full_marker_dir.join(TRANSITION_MARKER_FILENAME),
                "{\"version\":1,\"reset_kind\":\"mismatch\",\"target_backend\":\"ethrexdb\",\"target_chain_id\":1,\"target_genesis_hash\":\"0x0000000000000000000000000000000000000000000000000000000000000001\",\"target_sync_mode\":\"full\",\"reason\":\"epoch\",\"started_unix\":1}",
            )
            .unwrap();
            let resumed_policy = resolve_l1_storage_policy_with_inputs(
                &full_marker_dir,
                false,
                None,
                &SyncMode::Full,
                false,
                true,
                true,
                true,
                COMPILED_DATA_EPOCH,
                Some("epoch-2".into()),
                Some(true),
                None,
                3,
            )
            .unwrap();
            assert_eq!(resumed_policy.backend, "ethrexdb");
            let _ = fs::remove_dir_all(&full_marker_dir);
        }

        // Corruption reset MUST refuse protected modes (`full`/`dev`) BEFORE
        // publishing any marker, matching marker recovery authorization.
        {
            let full_corrupt_dir = temp_datadir("full_corrupt");
            let rt = tokio::runtime::Runtime::new().unwrap();
            let mainnet_genesis = ethrex_config::networks::Network::mainnet()
                .get_genesis()
                .unwrap();
            let mainnet_ghash = mainnet_genesis.get_block().hash();
            rt.block_on(async {
                let mut store = ethrex_storage::Store::new(
                    &full_corrupt_dir,
                    ethrex_storage::EngineType::RocksDB,
                )
                .unwrap();
                store.add_initial_state(mainnet_genesis).await.unwrap();
            });
            let snap_id = ExpectedDbIdentity {
                chain_id: 1,
                genesis_hash: mainnet_ghash,
                sync_mode: "snap",
            };
            write_storage_meta(
                &full_corrupt_dir,
                &StorageDatadirMeta::with_identity("rocksdb", None, Some(&snap_id)),
            )
            .unwrap();
            let full_id = ExpectedDbIdentity {
                chain_id: 1,
                genesis_hash: mainnet_ghash,
                sync_mode: "full",
            };
            let lock = DatadirLock::try_acquire(&full_corrupt_dir).unwrap();
            let err = maybe_reset_on_corrupt_open_error_with_identity(
                &StoreError::Custom("ethrexdb: no valid root page found on open".to_string()),
                Some(&lock),
                true,
                "rocksdb",
                None,
                &full_id,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("protected mode 'full'"),
                "expected protected-mode refusal, got: {err}"
            );
            assert!(!full_corrupt_dir.join(TRANSITION_MARKER_FILENAME).exists());
            assert!(full_corrupt_dir.join("CURRENT").exists());
            drop(lock);
            let _ = fs::remove_dir_all(&full_corrupt_dir);
        }

        // Intermediate directory symlinks traversing wipeable datadir dirs
        // (`nodekey -> alias/key`, `alias -> snap1_trie_scratch/secrets`,
        // `snap1_trie_scratch/secrets -> external_dir`) MUST be rejected BEFORE any transition
        // marker is written and BEFORE `removedb` deletes anything.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let dir = temp_datadir("intermediate_symlink");
            let ext = temp_datadir("external_target");
            fs::write(ext.join("key"), b"operator-secret-key").unwrap();
            fs::create_dir_all(dir.join("snap1_trie_scratch")).unwrap();
            symlink(&ext, dir.join("snap1_trie_scratch/secrets")).unwrap();
            symlink("snap1_trie_scratch/secrets", dir.join("alias")).unwrap();
            symlink("alias/key", dir.join("nodekey")).unwrap();

            // Seed a matching valid RocksDB + metadata so epoch mismatch tries to run
            // `atomic_transition_wipe_and_write_meta`.
            let rt = tokio::runtime::Runtime::new().unwrap();
            let mainnet_genesis = ethrex_config::networks::Network::mainnet()
                .get_genesis()
                .unwrap();
            let mainnet_ghash = mainnet_genesis.get_block().hash();
            rt.block_on(async {
                let mut store =
                    ethrex_storage::Store::new(&dir, ethrex_storage::EngineType::RocksDB).unwrap();
                store.add_initial_state(mainnet_genesis).await.unwrap();
            });
            let id = ExpectedDbIdentity {
                chain_id: 1,
                genesis_hash: mainnet_ghash,
                sync_mode: "snap",
            };
            write_storage_meta(
                &dir,
                &StorageDatadirMeta::with_identity("rocksdb", Some("epoch-old".into()), Some(&id)),
            )
            .unwrap();

            let lock = DatadirLock::try_acquire(&dir).unwrap();
            let err = prepare_datadir_for_backend_and_epoch_checked(
                &lock,
                "rocksdb",
                Some("epoch-new"),
                true,
                false,
                true,
                false,
                &id,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("traverses wipeable datadir path"),
                "expected wipeable-traversal refusal, got: {err}"
            );
            // Transition marker MUST NOT have been left armed on disk!
            assert!(
                !dir.join(TRANSITION_MARKER_FILENAME).exists(),
                "refused identity check must never leave an armed transition marker behind"
            );
            assert!(dir.join("CURRENT").exists());
            assert!(dir.join("snap1_trie_scratch/secrets").exists());

            // Explicit `removedb` must also refuse and preserve `snap1_trie_scratch/secrets`.
            let err = wipe_db_state_for_explicit_removedb(&lock).unwrap_err();
            assert!(
                err.to_string().contains("traverses wipeable datadir path"),
                "removedb must also refuse intermediate directory symlink: {err}"
            );
            assert!(dir.join("snap1_trie_scratch/secrets").exists());
            assert_eq!(
                fs::read(dir.join("nodekey")).unwrap(),
                b"operator-secret-key"
            );

            drop(lock);
            let _ = fs::remove_dir_all(&dir);
            let _ = fs::remove_dir_all(&ext);
        }
    }

    #[test]
    fn ethrexdb_pure_detection_mixed_refusal_and_policy_preserves_hybrid_default() {
        let dir_guard = tempfile::tempdir().unwrap();
        let dir = dir_guard.path();
        fs::create_dir_all(dir.join(ethrex_storage::CHAIN_HISTORY_SUBDIR)).unwrap();
        let (detected, _, _) = detect_existing_datadir_state(dir).unwrap();
        assert_eq!(detected.as_deref(), Some("ethrexdb-pure"));

        // Default Linux L1 snap-sync stays strictly on hybrid `"ethrexdb"`.
        let empty_guard = tempfile::tempdir().unwrap();
        let empty = empty_guard.path();
        let snap_default = resolve_l1_storage_policy_with_inputs(
            empty,
            false,
            None,
            &SyncMode::Snap,
            false,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            3,
        )
        .unwrap();
        assert_eq!(snap_default.backend, "ethrexdb");

        // `--syncmode full` without explicit `--storage-backend` auto-detects `"ethrexdb-pure"`.
        let full_auto = resolve_l1_storage_policy_with_inputs(
            dir,
            false,
            None,
            &SyncMode::Full,
            false,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            3,
        )
        .unwrap();
        assert_eq!(full_auto.backend, "ethrexdb-pure");
        assert!(full_auto.auto_detected_existing_backend);

        // `chain_history` and `.chain_history.init.*` are recognized as wipeable DB dirs.
        assert!(is_wipeable_db_dir(ethrex_storage::CHAIN_HISTORY_SUBDIR));
        assert!(is_wipeable_db_dir(".chain_history.init.1234.5"));

        // Mixed `chain_history/` + RocksDB `CURRENT` MUST fail closed!
        fs::write(dir.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        let err = detect_existing_datadir_state(dir).unwrap_err();
        assert!(
            err.to_string().contains("both pure-Rust"),
            "expected mixed-datadir refusal, got: {err}"
        );
    }

    #[cfg(feature = "ethrexdb")]
    #[test]
    fn implicit_snap_startup_never_auto_wipes_pure_rust_datadir_and_wipe_preflights_history_dir() {
        let dir_guard = tempfile::tempdir().unwrap();
        let dir = dir_guard.path();
        let network = ethrex_config::networks::Network::PublicNetwork(
            ethrex_config::networks::PublicNetwork::Hoodi,
        );
        let genesis = network.get_genesis().unwrap();
        let genesis_hash = genesis.get_block().hash();
        let id = ExpectedDbIdentity {
            chain_id: genesis.config.chain_id,
            genesis_hash,
            sync_mode: "snap",
        };

        // Populate a real `ethrexdb-pure` snap datadir.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut store =
                ethrex_storage::Store::new(dir, ethrex_storage::EngineType::EthrexDbPureRust)
                    .unwrap();
            store.add_initial_state(genesis.clone()).await.unwrap();
            store.shutdown().await.unwrap();
        });
        write_storage_meta(
            dir,
            &StorageDatadirMeta::with_identity("ethrexdb-pure", None, Some(&id)),
        )
        .unwrap();

        // Implicit default Linux L1 snap-sync policy resolves hybrid `ethrexdb` with implicit
        // `auto_reset_on_mismatch = true` (`explicit_mismatch_opt_in = false`).
        let implicit_snap_policy = resolve_l1_storage_policy_with_inputs(
            dir,
            false,
            None,
            &SyncMode::Snap,
            false,
            true,
            true,
            true,
            COMPILED_DATA_EPOCH,
            None,
            None,
            None,
            3,
        )
        .unwrap();
        assert_eq!(implicit_snap_policy.backend, "ethrexdb");
        assert!(implicit_snap_policy.auto_reset_on_mismatch);
        assert!(!implicit_snap_policy.explicit_mismatch_opt_in);

        // Both doctor (`assess_datadir_transition_readonly`) AND startup MUST REFUSE without
        // touching `chain_history/` or `ethrexdb.dat`!
        let assessment =
            assess_datadir_transition_readonly(dir, &implicit_snap_policy, Some(&id), false)
                .unwrap();
        assert!(
            matches!(assessment, DatadirTransitionAssessment::Refused { .. }),
            "expected Refused for implicit snap default on ethrexdb-pure datadir, got {assessment:?}"
        );

        let lock = DatadirLock::try_acquire(dir).unwrap();
        let err = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            implicit_snap_policy.backend,
            implicit_snap_policy.data_epoch.as_deref(),
            implicit_snap_policy.auto_reset_on_mismatch,
            implicit_snap_policy.explicit_mismatch_opt_in,
            implicit_snap_policy.auto_reset_on_mismatch,
            implicit_snap_policy.auto_reset_on_corrupt,
            &id,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("mismatch"),
            "expected mismatch refusal, got: {err}"
        );
        assert!(
            dir.join(ethrex_storage::CHAIN_HISTORY_SUBDIR).is_dir(),
            "chain_history/ MUST remain intact after implicit snap refusal"
        );
        assert!(
            dir.join("ethrexdb.dat").is_file(),
            "ethrexdb.dat MUST remain intact after implicit snap refusal"
        );

        // Planting an unrecognized operator file inside `chain_history/` MUST block explicit
        // `removedb` BEFORE deleting a single database file!
        let foreign_file = dir
            .join(ethrex_storage::CHAIN_HISTORY_SUBDIR)
            .join("operator_backup.txt");
        fs::write(&foreign_file, b"do-not-delete").unwrap();
        let wipe_err = wipe_db_state_for_explicit_removedb(&lock).unwrap_err();
        assert!(
            wipe_err.to_string().contains("unrecognized file"),
            "expected unrecognized-file refusal, got: {wipe_err}"
        );
        assert!(
            dir.join("ethrexdb.dat").is_file(),
            "ethrexdb.dat must not be deleted on preflight failure"
        );
        assert!(foreign_file.is_file(), "foreign file must remain intact");
        fs::remove_file(&foreign_file).unwrap();

        // An interrupted transition marker targeting `ethrexdb-pure` MUST NOT silently retarget to
        // hybrid `ethrexdb` under implicit snap restart.
        let marker = TransitionMarker {
            version: TRANSITION_MARKER_VERSION,
            reset_kind: TransitionKind::Mismatch,
            source_backend: Some("ethrexdb-pure".to_string()),
            target_backend: "ethrexdb-pure".to_string(),
            target_epoch: None,
            target_chain_id: Some(id.chain_id),
            target_genesis_hash: Some(format!("{:#x}", id.genesis_hash)),
            target_sync_mode: Some("snap".to_string()),
            reason: "interrupted pure-rust transition".to_string(),
            started_unix: now_unix_secs(),
        };
        atomic_write_json(&dir.join(TRANSITION_MARKER_FILENAME), &marker).unwrap();
        let retarget_err = prepare_datadir_for_backend_and_epoch_checked(
            &lock,
            implicit_snap_policy.backend,
            implicit_snap_policy.data_epoch.as_deref(),
            implicit_snap_policy.auto_reset_on_mismatch,
            implicit_snap_policy.explicit_mismatch_opt_in,
            implicit_snap_policy.auto_reset_on_mismatch,
            implicit_snap_policy.auto_reset_on_corrupt,
            &id,
        )
        .unwrap_err();
        assert!(
            retarget_err
                .to_string()
                .contains("conflicts with requested backend"),
            "expected marker retarget refusal, got: {retarget_err}"
        );
        assert!(dir.join(ethrex_storage::CHAIN_HISTORY_SUBDIR).is_dir());

        // Pass 2 P0 #1 regression: even if an interrupted transition marker targets hybrid
        // `ethrexdb` (same as implicit snap default), a surviving pure-Rust source MUST still
        // refuse implicit snap resume without explicit opt-in (in BOTH startup AND doctor)!
        let pure_to_hybrid_marker = TransitionMarker {
            version: TRANSITION_MARKER_VERSION,
            reset_kind: TransitionKind::Mismatch,
            source_backend: Some("ethrexdb-pure".to_string()),
            target_backend: "ethrexdb".to_string(),
            target_epoch: Some(COMPILED_DATA_EPOCH.to_string()),
            target_chain_id: Some(id.chain_id),
            target_genesis_hash: Some(format!("{:#x}", id.genesis_hash)),
            target_sync_mode: Some("snap".to_string()),
            reason: "interrupted pure->hybrid transition".to_string(),
            started_unix: now_unix_secs(),
        };
        atomic_write_json(
            &dir.join(TRANSITION_MARKER_FILENAME),
            &pure_to_hybrid_marker,
        )
        .unwrap();
        let doc_assess =
            assess_datadir_transition_readonly(dir, &implicit_snap_policy, Some(&id), false)
                .unwrap();
        assert!(
            matches!(doc_assess, DatadirTransitionAssessment::Refused { .. }),
            "doctor must refuse implicit resume when source is ethrexdb-pure: {doc_assess:?}"
        );
        let src_err =
            prepare_datadir_for_l1_policy_checked(&lock, &implicit_snap_policy, &id).unwrap_err();
        assert!(
            src_err.to_string().contains("ethrexdb-pure"),
            "startup must refuse implicit resume when source is ethrexdb-pure, got: {src_err}"
        );
        assert!(dir.join(ethrex_storage::CHAIN_HISTORY_SUBDIR).is_dir());

        // Pass 3 P0-1 regression: a `Corrupt` marker whose target matches the implicit hybrid
        // default MUST ALSO refuse implicit snap recovery when source OR surviving datadir is
        // pure-Rust (`explicit_corrupt_opt_in == false`) in BOTH doctor AND startup!
        let corrupt_pure_marker = TransitionMarker {
            version: TRANSITION_MARKER_VERSION,
            reset_kind: TransitionKind::Corrupt,
            source_backend: Some("ethrexdb-pure".to_string()),
            target_backend: "ethrexdb".to_string(),
            target_epoch: Some(COMPILED_DATA_EPOCH.to_string()),
            target_chain_id: Some(id.chain_id),
            target_genesis_hash: Some(format!("{:#x}", id.genesis_hash)),
            target_sync_mode: Some("snap".to_string()),
            reason: "interrupted corrupt transition".to_string(),
            started_unix: now_unix_secs(),
        };
        atomic_write_json(&dir.join(TRANSITION_MARKER_FILENAME), &corrupt_pure_marker).unwrap();
        let doc_corrupt =
            assess_datadir_transition_readonly(dir, &implicit_snap_policy, Some(&id), false)
                .unwrap();
        assert!(
            matches!(doc_corrupt, DatadirTransitionAssessment::Refused { .. }),
            "doctor must refuse implicit corrupt resume involving ethrexdb-pure: {doc_corrupt:?}"
        );
        let corrupt_err =
            prepare_datadir_for_l1_policy_checked(&lock, &implicit_snap_policy, &id).unwrap_err();
        assert!(
            corrupt_err.to_string().contains("auto_reset_on_corrupt"),
            "startup must refuse implicit corrupt resume involving ethrexdb-pure, got: {corrupt_err}"
        );
        assert!(dir.join(ethrex_storage::CHAIN_HISTORY_SUBDIR).is_dir());

        // Pass 3 P0-2 regression: unmarked detached transition trash alongside stray `LOG` and
        // pure-Rust metadata must NEVER be misclassified as hybrid or implicitly wiped.
        fs::remove_file(dir.join(TRANSITION_MARKER_FILENAME)).unwrap();
        fs::rename(
            dir.join(ethrex_storage::CHAIN_HISTORY_SUBDIR),
            dir.join(ethrex_storage::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR),
        )
        .unwrap();
        fs::write(dir.join("LOG"), b"stray log").unwrap();
        assert!(
            detect_existing_datadir_state(dir).is_err(),
            "detached pure-Rust trash + stray LOG must fail closed as mixed layout"
        );
    }
}
