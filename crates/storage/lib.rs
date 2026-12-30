//! # ethrex Storage
//!
//! This crate provides persistent storage for the ethrex Ethereum client.
//!
//! ## Overview
//!
//! The storage layer handles:
//! - Block storage (headers, bodies, receipts)
//! - State storage (accounts, code, storage slots)
//! - Merkle Patricia Trie management
//! - Transaction indexing
//! - Chain configuration
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────┐
//! │                    Store                        │
//! │  (High-level API for blockchain operations)     │
//! └─────────────────────────────────────────────────┘
//!                        │
//!           ┌────────────┴────────────┐
//!           ▼                         ▼
//! ┌─────────────────┐       ┌─────────────────┐
//! │  InMemoryBackend │       │  EthrexDB      │
//! │    (Testing)     │       │  (Production)   │
//! └─────────────────┘       └─────────────────┘
//! ```
//!
//! ## Storage Backends
//!
//! - **InMemory**: Fast, non-persistent storage for testing
//! - **EthrexDB**: Persistent state and chain history (requires `ethrexdb`)
//!
//! ## Usage
//!
//! ```ignore
//! use ethrex_storage::{Store, EngineType};
//!
//! // Create a new store with the pure-Rust backend
//! let store = Store::new("./data", EngineType::EthrexDbPureRust)?;
//!
//! // Or from a genesis file
//! let store = Store::new_from_genesis(
//!     Path::new("./data"),
//!     EngineType::EthrexDbPureRust,
//!     "genesis.json"
//! ).await?;
//!
//! // Add a block
//! store.add_block(block).await?;
//!
//! // Query state
//! let balance = store.get_account_info(block_number, address)?.map(|a| a.balance);
//! ```
//!
//! ## State Management
//!
//! State is stored using Merkle Patricia Tries for efficient verification:
//! - **State Trie**: Maps account addresses to account data
//! - **Storage Tries**: Maps storage keys to values for each contract
//! - **Code Storage**: Separate storage for contract bytecode
//!
//! The store maintains a cache layer (`TrieLayerCache`) for efficient state access
//! without requiring full trie traversal for recent blocks.

/// Reaches a crash point of the storage write path (see [`crate::failpoint`]). Compiles to
/// nothing outside tests and the `testing` feature.
/// `$block` is the block the write is about, if any, and `$detail` a closure returning
/// what it writes, as `key=value` pairs, for the crash report.
macro_rules! crash_point {
    ($point:ident) => {
        crash_point!($point, None, String::new)
    };
    ($point:ident, $block:expr, $detail:expr) => {
        #[cfg(any(test, feature = "testing"))]
        crate::failpoint::hit(crate::failpoint::CrashPoint::$point, $block, $detail);
    };
}

pub mod api;
pub mod backend;
pub mod block_data_buffer;
mod canonical_cache;
mod canonical_staging;
mod checkpoint_worker;
pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod failpoint;
#[cfg(all(test, feature = "ethrexdb"))]
mod history_scale_tests;
#[cfg(all(feature = "ethrexdb", target_os = "linux"))]
pub mod instant;
pub mod integrity;
pub mod journal;
mod layering;
#[cfg(feature = "ethrexdb")]
pub mod merkle_audit;
pub mod migrations;
pub mod offline_import;
mod recent_headers;
pub mod reorg_marker;
#[cfg(feature = "ethrexdb")]
pub mod repack;
pub mod rlp;
pub mod slot_hashes;
pub mod speculative_block;
pub mod store;
pub mod trie;
pub mod trie_handoff;
pub mod utils;
pub mod verification;
pub mod witness_cache;

pub use api::{SaveHotPagesOutcome, SpeculativeBatchResult, SstFilterProbe, StorageStats};
pub use backend::pure_rust_history::{
    CHAIN_HISTORY_SUBDIR, PureRustHistoryHealth, TAINT_FILENAME as HISTORY_TAINT_FILENAME,
    TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR, inspect_pure_rust_history_readonly,
    is_pure_rust_history_init_dirname, is_pure_rust_history_snapshot_file,
    validate_pure_rust_history_dir_for_wipe, validate_pure_rust_history_dir_readonly,
    validate_pure_rust_init_staging_readonly, verify_pure_rust_history_readonly,
    verify_pure_rust_history_unless,
};
pub use backend::read_only::ReadOnlyBackend;
#[cfg(feature = "ethrexdb")]
pub use backend::read_only::{ReadOnlyEthrexDb, ReadOnlyStateBranch};
pub use checkpoint_worker::{CheckpointPauseGuard, ExtendedBlockGuard};
#[cfg(feature = "ethrexdb")]
pub use ethrexdb;
pub use layering::apply_prefix;
pub use store::{
    AccountUpdatesList, BATCH_COMMIT_THRESHOLD, BackfilledBlock, CONSTRAINED_CODE_CACHE_SIZE,
    CONSTRAINED_MEMORY_MAX_BYTES, CapacityReliefOutcome, DATADIR_LOCK_FILENAME,
    DB_COMMIT_THRESHOLD, DEFAULT_HISTORY_CACHE_BYTES, DatadirLayout, DatadirLock, DbIdentity,
    EngineType, EthrexDbConfig, EthrexDbIoBackend, FLAT_STATE_CACHE_MID_MEMORY_MIN_BYTES,
    FLAT_STATE_CACHE_MIN_MEMORY_BYTES, FlatStateCacheBudget, HEADERS_PER_ARCHIVE, HistoryLockGuard,
    HostMemoryInfo, InlineMerkleV2CapacityRelief, LockedManagedSlab, MAX_TRIE_NODE_RLP_BYTES,
    MigratingDbState, PersistStats, PersistStatsSnapshot, PersistTelemetryHooks, REPLACEMENT_BEGUN,
    STORAGE_META_FILENAME, SpeculativeCodeWarm, SpeculativeCodeWarmOutcome, StateView, Store,
    StoreConfig, TrieReadContext, TryStateViewOutcome, UpdateBatch, V2StartupReconcileOutcome,
    VerifiedAccountBatchItem, VerifiedAccountLookup, VerifiedBatchOutcome, VerifiedNodeCache,
    VerifiedSlotBatchItem, VerifiedSlotLookup, VerifiedStorageOwner, acquire_history_lock_guard,
    code_cache_size_for, detected_memory_limit_bytes, encode_code,
    ethrexdb_flat_state_cache_budget_for, flat_state_cache_budget_for,
    has_canonical_block_1_body_read_only, has_valid_db, hash_address, hash_key, host_memory_info,
    inspect_datadir_layout, inspect_db_identity_read_only, inspect_db_schema_version_read_only,
    inspect_history_identity_components_read_only, inspect_history_identity_ignoring_schema_file,
    inspect_migrating_db_state, is_rocksdb_artifact_filename, is_rocksdb_structural_remnant_error,
    mentions_exact_lock_path, mentions_local_failure, mentions_lock_status_text,
    read_chain_id_from_db, read_datadir_regular_file_safe, thread_trie_root_wait_us,
    try_read_chain_id_from_db, validate_history_genesis_header_read_only,
    validate_v2_reconcile_head_read_only, verify_datadir_child_no_symlink,
    verify_dir_path_no_symlink, verify_ethrexdb_head_ancestry_at_latest_read_only,
    verify_ethrexdb_head_ancestry_read_only, verify_pgo_seed_db_read_only,
};
pub use trie_handoff::{HandoffInsertOutcome, PrewarmedTrieHandoff, TrieHandoffOutcome};
pub use witness_cache::{
    WitnessCache, WitnessLookup, WitnessPublisher, WitnessSlot, WitnessWaiter,
};

/// Canonical filename for the primary EthrexDB Format v6 state file inside a datadir.
pub const ETHREXDB_STATE_FILENAME: &str = "ethrexdb.dat";
/// Prefix used by temporary EthrexDB bulk-load staging files inside a datadir.
pub const ETHREXDB_STAGING_PREFIX: &str = "ethrexdb.dat.staging.";
/// The state file that a snap sync builds. It stays when the process ends, as the sync goes on with it.
pub const ETHREXDB_BULK_FILENAME: &str = "ethrexdb.dat.bulk";
/// Filename prefix for the pre-pivot backup created during atomic pivot installation.
pub const ETHREXDB_PREV_STATE_FILENAME: &str = "ethrexdb.dat.prev";
/// Filename for the atomic pivot installation recovery manifest.
pub const ETHREXDB_PIVOT_MANIFEST_FILENAME: &str = "ethrexdb.pivot_manifest";
/// Filename for the managed EthrexDB bytecode slab inside a datadir.
pub const ETHREXDB_CODE_FILENAME: &str = "ethrexdb.code";

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_two_dot_separated_digits(s: &str) -> bool {
    let Some((a, b)) = s.split_once('.') else {
        return false;
    };
    is_ascii_digits(a) && is_ascii_digits(b)
}

fn is_uuid_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            *b == b'-'
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

/// Returns `true` when `name` is an exact EthrexDB bulk-load staging file
/// (`ethrexdb.dat.staging.<pid>.<nonce>`).
pub fn is_ethrexdb_staging_filename(name: &str) -> bool {
    name.strip_prefix(ETHREXDB_STAGING_PREFIX)
        .is_some_and(is_two_dot_separated_digits)
}

/// Returns `true` when `name` is an exact EthrexDB bulk-load staging file or one of its
/// `.lidx`/`.sflt` sidecar artifacts (including temporary sidecar write files left by a crash).
pub fn is_ethrexdb_staging_or_sidecar_filename(name: &str) -> bool {
    if is_ethrexdb_staging_filename(name) {
        return true;
    }
    if let Some(base) = name
        .strip_suffix(".lidx")
        .or_else(|| name.strip_suffix(".sflt"))
        .or_else(|| name.strip_suffix(".sflt.tmp"))
    {
        return is_unfinished_state_filename(base);
    }
    if let Some(rest) = name.strip_prefix('.')
        && let Some((base, uuid_part)) = rest.split_once(".lidx.tmp.")
    {
        return is_unfinished_state_filename(base) && is_uuid_str(uuid_part);
    }
    false
}

fn is_unfinished_state_filename(name: &str) -> bool {
    is_ethrexdb_staging_filename(name) || name == ETHREXDB_BULK_FILENAME
}

/// Returns `true` when `name` is an exact temporary pivot-manifest or pre-pivot backup copy file
/// (`ethrexdb.pivot_manifest.tmp.<pid>` or `ethrexdb.dat.prev.tmp.<pid>`).
pub fn is_ethrexdb_pivot_temp_filename(name: &str) -> bool {
    name.strip_prefix("ethrexdb.pivot_manifest.tmp.")
        .is_some_and(is_ascii_digits)
        || name
            .strip_prefix("ethrexdb.dat.prev.tmp.")
            .is_some_and(is_ascii_digits)
}

/// Returns `true` when `name` is an exact temporary EthrexDB hot-page hint write file
/// (`.ethrexdb.dat.hotpages.tmp.<uuid>`).
pub fn is_ethrexdb_hotpages_temp_filename(name: &str) -> bool {
    name.strip_prefix(".ethrexdb.dat.hotpages.tmp.")
        .is_some_and(is_uuid_str)
}

/// Returns `true` when `name` is an EthrexDB state, index, filter, staging, backup, manifest, or
/// managed code-slab artifact inside a datadir. Shared between backend cleanup and operational
/// datadir detection/reset so filenames never drift and unrelated operator backups (e.g.
/// `ethrexdb.code.backup`, `code.slab.archive`, `ethrexdb.dat.sflt.operator`) are never touched.
pub fn is_ethrexdb_artifact_filename(name: &str) -> bool {
    matches!(
        name,
        ETHREXDB_STATE_FILENAME
            | "ethrexdb.dat.lidx"
            | "ethrexdb.dat.sflt"
            | "ethrexdb.dat.sflt.tmp"
            | "ethrexdb.dat.hotpages"
            | ETHREXDB_BULK_FILENAME
            | ETHREXDB_PREV_STATE_FILENAME
            | ETHREXDB_PIVOT_MANIFEST_FILENAME
            | ETHREXDB_CODE_FILENAME
            | "ethrexdb.code.cidx"
            | "ethrexdb.code.cidx.tmp"
            | "code.slab"
            | "code.slab.cidx"
            | "code.slab.cidx.tmp"
    ) || is_ethrexdb_staging_or_sidecar_filename(name)
        || is_ethrexdb_pivot_temp_filename(name)
        || is_ethrexdb_hotpages_temp_filename(name)
        || name
            .strip_prefix(".ethrexdb.dat.lidx.tmp.")
            .is_some_and(is_uuid_str)
        || name
            .strip_prefix(".ethrexdb.dat.tmp.")
            .is_some_and(is_uuid_str)
        || name
            .strip_prefix(".ethrexdb.dat.snapshot.tmp.")
            .is_some_and(is_uuid_str)
        || name
            .strip_prefix(".ethrexdb.dat.migrate.tmp.")
            .is_some_and(is_uuid_str)
}

/// Reject a zero budget before opening the history sidecar.
pub fn validate_history_cache_size(bytes: usize) -> Result<(), error::StoreError> {
    if bytes == 0 {
        return Err(error::StoreError::Custom(
            "history cache size must be positive".into(),
        ));
    }
    Ok(())
}

/// Sets the process-wide default for the Ira Shared Read Arena from typed configuration
/// (`ethrex.toml` `[storage.ethrexdb].ira_arena`). Explicit `ETHREX_IRA_ARENA` env vars always
/// take precedence.
pub fn set_ira_arena_default(enabled: bool) {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ira_arena::set_ira_arena_default(enabled);
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = enabled;
    }
}

/// Validates `ETHREXDB_IO_BACKEND` / `ETHREXDB_DIRECT_IO` environment configuration up front so
/// invalid operator settings fail closed before any datadir transition or wipe occurs.
pub fn validate_ethrexdb_io_env() -> Result<(), error::StoreError> {
    validate_ethrexdb_io_config(&EthrexDbConfig::default())
}

/// Validates EthrexDB I/O configuration combining environment variables (higher precedence) and
/// typed `ethrex.toml` `[storage.ethrexdb]` settings.
pub fn validate_ethrexdb_io_config(cfg: &EthrexDbConfig) -> Result<(), error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::validate_ethrexdb_io_config(cfg)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = cfg;
        Ok(())
    }
}

/// Probes explicitly/implicitly configured EthrexDB target paths, CodeSlab configuration, and I/O
/// capabilities on `datadir` before any destructive datadir transition or wipe occurs.
pub fn probe_ethrexdb_io_capabilities(datadir: &std::path::Path) -> Result<(), error::StoreError> {
    probe_ethrexdb_io_capabilities_with_config(datadir, &EthrexDbConfig::default())
}

/// Probes EthrexDB target paths, CodeSlab configuration, and I/O capabilities on `datadir` using
/// environment variables (higher precedence) overlaid on typed `ethrex.toml` `[storage.ethrexdb]`.
pub fn probe_ethrexdb_io_capabilities_with_config(
    datadir: &std::path::Path,
    cfg: &EthrexDbConfig,
) -> Result<(), error::StoreError> {
    probe_ethrexdb_io_capabilities_with_config_opts(datadir, cfg, false)
}

/// Variant of [`probe_ethrexdb_io_capabilities_with_config`] that can skip superseded
/// persisted-history metadata lookups when a pre-open transition wipe or `--removedb` is pending
/// (while still validating all explicitly configured I/O modes, external CodeSlab headers/locks,
/// `.cidx`/`.cidx.tmp` paths, and `datadir` I/O capabilities BEFORE any deletion occurs).
pub fn probe_ethrexdb_io_capabilities_with_config_opts(
    datadir: &std::path::Path,
    cfg: &EthrexDbConfig,
    skip_persisted: bool,
) -> Result<(), error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::probe_ethrexdb_io_capabilities_with_config_opts(
            datadir,
            cfg,
            skip_persisted,
        )
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (datadir, cfg, skip_persisted);
        Ok(())
    }
}

/// Typed read-only structural integrity verdict for `<datadir>/ethrexdb.dat` and
/// `<datadir>/ethrexdb.pivot_manifest` (used by `ethrex doctor` to avoid fragile string matching).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EthrexDbStateIntegrity {
    /// Absent or structurally intact state file (or valid recoverable pivot manifest).
    /// `head` carries the surviving EOF-filtered (or pivot-retained) `(genesis_hash, block_number,
    /// block_hash, state_root)` that startup will actually open.
    Ok {
        head: Option<(
            ethrex_common::H256,
            u64,
            ethrex_common::H256,
            ethrex_common::H256,
        )>,
    },
    /// Structurally corrupt/empty/truncated/misaligned state file that startup's
    /// `auto_reset_on_corrupt` path classifies as resettable (subject to positive identity gate).
    CorruptResettable { reason: String },
    /// Non-resettable hard error (non-regular file, unsupported EthrexDB version/features,
    /// conflicting root UUIDs, malformed/unrecoverable pivot manifest, or operational I/O failure).
    HardError { reason: String },
}

/// Strictly read-only file-integrity validation of `<datadir>/ethrexdb.pivot_manifest` and
/// `<datadir>/ethrexdb.dat` for `ethrex doctor` (zero locks, zero writes).
pub fn validate_ethrexdb_state_file_readonly(datadir: &std::path::Path) -> EthrexDbStateIntegrity {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::validate_ethrexdb_state_file_readonly(datadir)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = datadir;
        EthrexDbStateIntegrity::Ok { head: None }
    }
}

/// Strictly read-only (zero writes, zero locks) validation of EthrexDB CodeSlab env + TOML
/// configuration against `datadir` (for `ethrex doctor` preflight).
///
/// When `ignore_persisted_metadata` is `true` (e.g., an authorized pending datadir reset will
/// wipe existing sidecar metadata before opening the store), persisted `CODE_SLAB_PATH_META_KEY`
/// conflict checks are skipped to match startup's pre-wipe probe semantics.
pub fn validate_ethrexdb_code_slab_config_readonly(
    datadir: &std::path::Path,
    cfg: &EthrexDbConfig,
    ignore_persisted_metadata: bool,
) -> Result<(), error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::validate_ethrexdb_code_slab_config_readonly(
            datadir,
            cfg,
            ignore_persisted_metadata,
        )
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (datadir, cfg, ignore_persisted_metadata);
        Ok(())
    }
}

/// Returns configured and persisted external CodeSlab paths plus their `.cidx` and `.cidx.tmp`
/// sibling index paths so CLI preflight can reject collisions with `--authrpc.jwtsecret`,
/// `node.key`, or `--ipcpath`.
pub fn configured_external_code_slab_paths(
    datadir: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, error::StoreError> {
    configured_external_code_slab_paths_with_config(datadir, &EthrexDbConfig::default())
}

/// Variant of [`configured_external_code_slab_paths`] that also accounts for typed
/// `ethrex.toml` `[storage.ethrexdb].code_slab_path` (with `ETHREXDB_CODE_SLAB_PATH` env taking
/// precedence).
pub fn configured_external_code_slab_paths_with_config(
    datadir: &std::path::Path,
    cfg: &EthrexDbConfig,
) -> Result<Vec<std::path::PathBuf>, error::StoreError> {
    configured_external_code_slab_paths_with_config_opts(datadir, cfg, false)
}

/// Variant of [`configured_external_code_slab_paths_with_config`] that can skip superseded
/// persisted-history metadata lookups when a pre-open transition wipe is pending (while still
/// validating all explicitly configured `ETHREXDB_CODE_SLAB_PATH` / `[storage.ethrexdb]` paths).
pub fn configured_external_code_slab_paths_with_config_opts(
    datadir: &std::path::Path,
    cfg: &EthrexDbConfig,
    skip_persisted: bool,
) -> Result<Vec<std::path::PathBuf>, error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::configured_external_code_slab_paths_with_config_opts(
            datadir,
            cfg,
            skip_persisted,
        )
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (datadir, cfg, skip_persisted);
        Ok(Vec::new())
    }
}

/// Whether the environment or the config file turns the bytecode file off.
#[cfg(feature = "ethrexdb")]
pub fn is_code_slab_disabled(config: &EthrexDbConfig) -> Result<bool, error::StoreError> {
    backend::ethrexdb_hybrid::is_code_slab_disabled(config)
}

/// Returns configured external CodeSlab paths (`ETHREXDB_CODE_SLAB_PATH` / `[storage.ethrexdb]`)
/// plus `.cidx` / `.cidx.tmp` sibling index paths WITHOUT touching any datadir on disk (safe for
/// `--datadir memory` exports). Preserves exact filename whitespace, using `.trim().is_empty()`
/// solely for blank checks.
pub fn configured_external_code_slab_paths_without_datadir(
    cfg: &EthrexDbConfig,
) -> Result<Vec<std::path::PathBuf>, error::StoreError> {
    let raw_cfg = match std::env::var("ETHREXDB_CODE_SLAB_PATH") {
        Ok(v) if !v.trim().is_empty() => Some(std::path::PathBuf::from(v)),
        Ok(_) => cfg
            .code_slab_path
            .as_ref()
            .filter(|p| !p.to_string_lossy().trim().is_empty())
            .cloned(),
        Err(std::env::VarError::NotPresent) => cfg
            .code_slab_path
            .as_ref()
            .filter(|p| !p.to_string_lossy().trim().is_empty())
            .cloned(),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(error::StoreError::Custom(
                "ETHREXDB_CODE_SLAB_PATH contains non-UTF-8 bytes".to_string(),
            ));
        }
    };
    let mut out = Vec::new();
    if let Some(p) = raw_cfg {
        let abs = if p.is_absolute() {
            p
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&p))
                .map_err(|e| {
                    error::StoreError::Custom(format!(
                        "failed resolving relative CodeSlab path {}: {e}",
                        p.display()
                    ))
                })?
        };
        let mut cidx = abs.as_os_str().to_os_string();
        cidx.push(".cidx");
        let mut cidx_tmp = cidx.clone();
        cidx_tmp.push(".tmp");
        out.push(abs);
        out.push(std::path::PathBuf::from(cidx));
        out.push(std::path::PathBuf::from(cidx_tmp));
    }
    Ok(out)
}

/// Strict, feature-independent external CodeSlab / index path discovery for export collision
/// checks (`ethrex export`, `ethrex import-bench --export-bal`):
/// - Directly inspects whichever chain-history store exists (`chain_history/` pure-Rust OR
///   `RocksDB` via `CURRENT`) on BOTH `--features ethrexdb` AND default (non-`ethrexdb`) builds,
///   propagating ALL corruption/read errors without swallowing structural failures,
/// - Fails closed if EthrexDB state files exist without readable chain history, if substantive
///   RocksDB remnants exist without `CURRENT`, or if detached pure-Rust transition trash exists,
/// - Always returns the UNION of persisted external bindings AND configured
///   `ETHREXDB_CODE_SLAB_PATH` / `[storage.ethrexdb].code_slab_path` (preserving exact filename
///   whitespace and expanding `.cidx` / `.cidx.tmp`), even when a checkpoint sentinel is present.
pub fn external_code_slab_paths_for_export_guard(
    datadir: &std::path::Path,
    cfg: &EthrexDbConfig,
) -> Result<Vec<std::path::PathBuf>, error::StoreError> {
    use crate::backend::chain_history::ChainHistoryStore as _;

    const CODE_SLAB_PATH_META_KEY: &[u8] = b"ethrexdb_code_slab_path_v1";
    const MANAGED_CODE_SLAB_SENTINEL: &str = "@datadir/code.slab";
    const CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL: &str = "@checkpoint/code.slab";

    let layout = inspect_datadir_layout(datadir)?;
    if layout.has_pure_rust_transition_trash {
        return Err(error::StoreError::Custom(format!(
            "cannot verify persisted external CodeSlab bindings in {} while detached pure-Rust transition trash exists",
            datadir.display()
        )));
    }
    let persisted_raw: Option<Vec<u8>> = if layout.has_pure_rust_history {
        backend::pure_rust_history::EthrexDbChainHistory::read_metadata_value_readonly(
            datadir,
            api::tables::MISC_VALUES,
            CODE_SLAB_PATH_META_KEY,
        )?
    } else if layout.has_rocksdb_current {
        {
            return Err(error::StoreError::Custom(format!(
                "cannot verify persisted external CodeSlab bindings in RocksDB datadir {} with this build",
                datadir.display()
            )));
        }
    } else if layout.has_substantive_rocksdb_files {
        return Err(error::StoreError::Custom(format!(
            "cannot verify persisted external CodeSlab bindings in {}: substantive RocksDB remnants exist without CURRENT",
            datadir.display()
        )));
    } else if layout.has_ethrexdb_files {
        return Err(error::StoreError::Custom(format!(
            "cannot verify persisted external CodeSlab bindings in {}: EthrexDB state files exist without readable chain history",
            datadir.display()
        )));
    } else {
        None
    };

    let mut out = configured_external_code_slab_paths_without_datadir(cfg)?;
    if let Some(raw) = persisted_raw {
        let s = String::from_utf8(raw).map_err(|err| {
            error::StoreError::Custom(format!("invalid UTF-8 in persisted CodeSlab path: {err}"))
        })?;
        if s != MANAGED_CODE_SLAB_SENTINEL && s != CHECKPOINT_MANAGED_CODE_SLAB_SENTINEL {
            if s.trim().is_empty() {
                return Err(error::StoreError::Custom(
                    "persisted CodeSlab path metadata is empty or whitespace-only".to_string(),
                ));
            }
            let p = std::path::PathBuf::from(&s);
            let abs = if p.is_absolute() {
                p
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&p))
                    .map_err(|e| {
                        error::StoreError::Custom(format!(
                            "failed resolving relative persisted CodeSlab path {}: {e}",
                            p.display()
                        ))
                    })?
            };
            let mut cidx = abs.as_os_str().to_os_string();
            cidx.push(".cidx");
            let mut cidx_tmp = cidx.clone();
            cidx_tmp.push(".tmp");
            out.push(abs);
            out.push(std::path::PathBuf::from(cidx));
            out.push(std::path::PathBuf::from(cidx_tmp));
        }
    }
    Ok(out)
}

/// Read-only filesystem metadata returned by [`probe_directory_readonly`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirProbeInfo {
    /// Whether the current user has write (+ execute) access to the directory.
    pub writable: bool,
    /// Available (unprivileged) free space in bytes on the containing filesystem, if supported.
    pub available_bytes: Option<u64>,
    /// Total filesystem capacity in bytes, if supported.
    pub total_bytes: Option<u64>,
}

/// Inspects write permissions and free disk space on an existing directory without creating,
/// modifying, or locking any files inside it.
pub fn probe_directory_readonly(path: &std::path::Path) -> Result<DirProbeInfo, error::StoreError> {
    #[cfg(unix)]
    {
        let writable = rustix::fs::access(
            path,
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
        )
        .is_ok();
        let (available_bytes, total_bytes) = match rustix::fs::statvfs(path) {
            Ok(stat) => {
                let frsize = stat.f_frsize;
                let avail = u128::from(stat.f_bavail).saturating_mul(u128::from(frsize));
                let total = u128::from(stat.f_blocks).saturating_mul(u128::from(frsize));
                (
                    Some(avail.min(u128::from(u64::MAX)) as u64),
                    Some(total.min(u128::from(u64::MAX)) as u64),
                )
            }
            Err(_) => (None, None),
        };
        Ok(DirProbeInfo {
            writable,
            available_bytes,
            total_bytes,
        })
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::metadata(path).map_err(|e| {
            error::StoreError::Custom(format!("failed to stat {}: {e}", path.display()))
        })?;
        Ok(DirProbeInfo {
            writable: !meta.permissions().readonly(),
            available_bytes: None,
            total_bytes: None,
        })
    }
}

/// Outcome of a strictly file-free, read-only Linux `io_uring` availability check for
/// `ethrex doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoUringProbeStatus {
    /// Linux kernel >= 5.1 with `kernel.io_uring_disabled = 0` and `Seccomp = 0` confirmed.
    Available { detail: String },
    /// Linux kernel did not disable `io_uring` system-wide, but `io_uring_disabled = 1`,
    /// `Seccomp: 2`, or unreadable `/proc` metadata means availability depends on privileges/seccomp.
    Restricted { reason: String },
    /// `io_uring` is disabled system-wide (`kernel.io_uring_disabled = 2`) or unsupported by kernel
    /// version (`< 5.1`).
    Unavailable { reason: String },
    /// Non-Linux platform where `io_uring` does not apply.
    UnsupportedPlatform,
}

/// Strictly read-only, file-free check of Linux `io_uring` availability via `/proc`.
/// Never creates, locks, or deletes any file on disk (even if `TMPDIR` points inside a datadir).
pub fn probe_io_uring_support() -> IoUringProbeStatus {
    #[cfg(not(target_os = "linux"))]
    {
        IoUringProbeStatus::UnsupportedPlatform
    }
    #[cfg(target_os = "linux")]
    {
        let osrelease = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        let (kernel, parsed_version) = match osrelease
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(release) => {
                let version = parse_linux_kernel_major_minor(release);
                if let Some((major, minor)) = version
                    && (major < 5 || (major == 5 && minor < 1))
                {
                    return IoUringProbeStatus::Unavailable {
                        reason: format!(
                            "Linux kernel {release} is older than 5.1 (io_uring unsupported)"
                        ),
                    };
                }
                (release, version)
            }
            None => {
                return IoUringProbeStatus::Restricted {
                    reason: "could not read /proc/sys/kernel/osrelease to verify kernel io_uring support".to_string(),
                };
            }
        };

        let sysctl_enabled = match std::fs::read_to_string("/proc/sys/kernel/io_uring_disabled") {
            Ok(raw) => match raw.trim() {
                "0" => true,
                "1" => {
                    return IoUringProbeStatus::Restricted {
                        reason: "kernel.io_uring_disabled=1 (restricted to privileged/configured group; unprivileged io_uring_setup returns EPERM)".to_string(),
                    };
                }
                "2" => {
                    return IoUringProbeStatus::Unavailable {
                        reason: "kernel.io_uring_disabled=2 (disabled system-wide)".to_string(),
                    };
                }
                other => {
                    return IoUringProbeStatus::Restricted {
                        reason: format!("unrecognized kernel.io_uring_disabled value {other:?}"),
                    };
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Only pre-6.6 kernels omit `kernel.io_uring_disabled` when io_uring is compiled
                // in; on >= 6.6 (or unparseable releases), absence may indicate CONFIG_IO_URING=n
                // or a hidden sysctl.
                if parsed_version
                    .is_some_and(|(major, minor)| major < 6 || (major == 6 && minor < 6))
                {
                    true
                } else {
                    return IoUringProbeStatus::Restricted {
                        reason: format!(
                            "/proc/sys/kernel/io_uring_disabled not found on Linux {kernel}; kernel may have CONFIG_IO_URING disabled or sysctl hidden"
                        ),
                    };
                }
            }
            Err(e) => {
                return IoUringProbeStatus::Restricted {
                    reason: format!("could not read /proc/sys/kernel/io_uring_disabled: {e}"),
                };
            }
        };

        let seccomp_mode = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    line.strip_prefix("Seccomp:")
                        .map(str::trim)
                        .and_then(|v| v.parse::<u8>().ok())
                })
            });
        match seccomp_mode {
            Some(0) if sysctl_enabled => IoUringProbeStatus::Available {
                detail: format!("Linux {kernel}, io_uring enabled, Seccomp=0"),
            },
            Some(mode) => IoUringProbeStatus::Restricted {
                reason: format!(
                    "seccomp filter active (Seccomp: {mode}); container profile may restrict io_uring_setup"
                ),
            },
            None => IoUringProbeStatus::Restricted {
                reason: "could not read Seccomp state from /proc/self/status".to_string(),
            },
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_kernel_major_minor(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor_raw = parts.next()?;
    let minor_digits: String = minor_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let minor: u32 = minor_digits.parse().ok()?;
    Some((major, minor))
}

/// Strictly read-only (ZERO writes, ZERO fsyncs) inspection of an existing `ethrexdb.dat` file's
/// winning root superblock `(genesis_hash, block_number, block_hash, state_root)`.
///
/// Propagates unsupported future EthrexDB format versions/features and OS I/O errors.
/// When compiled without the `ethrexdb` feature, returns `Ok(None)` if `ethrexdb.dat` is absent,
/// and fails closed with an error if `ethrexdb.dat` exists on disk (so a feature-disabled binary
/// can never silently skip foreign-genesis verification before wiping an existing EthrexDB file).
pub fn inspect_ethrexdb_head_read_only(
    datadir: &std::path::Path,
) -> Result<
    Option<(
        ethrex_common::H256,
        u64,
        ethrex_common::H256,
        ethrex_common::H256,
    )>,
    error::StoreError,
> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::inspect_ethrexdb_head_read_only(datadir)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let state_path = datadir.join(ETHREXDB_STATE_FILENAME);
        match std::fs::symlink_metadata(&state_path) {
            Ok(_) => Err(error::StoreError::Custom(format!(
                "cannot verify genesis identity of existing {} in a binary compiled without the `ethrexdb` feature; refusing automatic reset",
                state_path.display()
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(error::StoreError::Custom(format!(
                "failed to stat {}: {e}",
                state_path.display()
            ))),
        }
    }
}

/// Returns `true` when `name` proves a datadir holds active or in-progress EthrexDB state
/// (state file, pivot manifest, prev backup, or recognized `ethrexdb.dat.staging.<pid>.<nonce>`
/// bulk-load staging file).
pub fn is_ethrexdb_presence_filename(name: &str) -> bool {
    name == ETHREXDB_STATE_FILENAME
        || name == ETHREXDB_PIVOT_MANIFEST_FILENAME
        || name == ETHREXDB_PREV_STATE_FILENAME
        || is_unfinished_state_filename(name)
}

/// Store Schema Version, must be updated on any breaking change.
///
/// When bumping this version, add a corresponding migration function to
/// `migrations::MIGRATIONS`. The migration framework will automatically
/// upgrade existing databases instead of requiring a full resync.
///
/// This is the version of RocksDB datadirs. EthrexDB hybrid datadirs carry
/// [`ETHREXDB_STORE_SCHEMA_VERSION`] instead.
pub const STORE_SCHEMA_VERSION: u64 = 4;

/// Schema version of EthrexDB hybrid datadirs, and the newest version this binary knows.
///
/// Their RocksDB companion holds no state trie, so a binary that only knows RocksDB must not
/// open it. Releases before v35 compare `metadata.json` with their own [`STORE_SCHEMA_VERSION`]
/// and refuse a newer one with `IncompatibleDBVersion`, so this version must stay above every
/// RocksDB one.
///
/// # Raising it
///
/// The hybrid backend opens this version and [`ETHREXDB_RC_LEGACY_SCHEMA_VERSION`], nothing else.
/// Raising this constant alone makes it refuse the datadirs of the previous version: nothing
/// migrates them, and nothing stamps the new version on data in the old format. Raise it when:
/// - the hybrid format changes. Migrate the previous version and the release-candidate one, which
///   holds the same data, before the new version is stamped.
/// - `STORE_SCHEMA_VERSION` reaches it. The two are separate sequences that share `metadata.json`,
///   so a number means a different format in each. Code that accepts a version must know the
///   backend first: a RocksDB datadir is only valid up to `STORE_SCHEMA_VERSION`.
pub const ETHREXDB_STORE_SCHEMA_VERSION: u64 = 5;

/// Version the v35.0.0 release candidates stamped on hybrid datadirs, which was the RocksDB one.
///
/// The data is the same as in version 5, so opening such a datadir only stamps version 5 on it.
/// A literal, because it does not follow `STORE_SCHEMA_VERSION`.
pub const ETHREXDB_RC_LEGACY_SCHEMA_VERSION: u64 = 4;

const _: () = assert!(
    ETHREXDB_STORE_SCHEMA_VERSION > STORE_SCHEMA_VERSION,
    "a RocksDB-only binary must see an EthrexDB datadir as newer than itself"
);

const _: () = assert!(
    ETHREXDB_STORE_SCHEMA_VERSION == 5,
    "release-candidate datadirs hold version 5 data: migrate them and version 5 before stamping a newer version"
);

/// Name of the file storing the metadata about the database.
///
/// This file contains version information and is used to detect
/// incompatible database formats on startup.
pub const STORE_METADATA_FILENAME: &str = "metadata.json";

/// Cooperatively cancellable recursive directory removal using directory-handle-relative
/// `O_NOFOLLOW | O_DIRECTORY` traversal (`openat` / `unlinkat`) on Unix so a directory replaced
/// by a symlink mid-traversal can never be followed outside `root`.
///
/// Checks `is_cancelled()` before every directory read, subdirectory open, file unlink, and
/// directory removal. Returns:
/// - `Ok(true)` if `root` was completely removed,
/// - `Ok(false)` if `root` was already absent OR removal yielded early on cancellation.
pub fn remove_dir_all_cancellable_nofollow(
    root: &std::path::Path,
    is_cancelled: impl Fn() -> bool,
) -> std::io::Result<bool> {
    if is_cancelled() {
        return Ok(false);
    }

    #[cfg(unix)]
    {
        use rustix::fd::OwnedFd;
        use rustix::fs::{AtFlags, Dir, Mode, OFlags, open, openat, unlinkat};
        use rustix::io::Errno;
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let Some(root_name) = root.file_name() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to recursively delete path without final component",
            ));
        };
        let parent_path = root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let root_name_cstr = CString::new(root_name.as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "directory name contains interior NUL byte",
            )
        })?;

        let parent_fd = match open(
            parent_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(false),
            Err(err) => return Err(std::io::Error::from(err)),
        };

        if is_cancelled() {
            return Ok(false);
        }
        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root_fd = match openat(
            &parent_fd,
            root_name_cstr.as_c_str(),
            dir_flags,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(false),
            Err(Errno::NOTDIR | Errno::LOOP) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to recursively delete non-directory or symlink path",
                ));
            }
            Err(err) => return Err(std::io::Error::from(err)),
        };

        struct Frame {
            fd: OwnedFd,
            name_in_parent: Option<CString>,
            pending_names: Vec<CString>,
            initialized: bool,
        }

        let mut stack = vec![Frame {
            fd: root_fd,
            name_in_parent: None,
            pending_names: Vec::new(),
            initialized: false,
        }];

        while !stack.is_empty() {
            if is_cancelled() {
                return Ok(false);
            }
            let Some(top) = stack.last_mut() else {
                break;
            };
            if !top.initialized {
                top.initialized = true;
                let mut dir = Dir::read_from(&top.fd).map_err(std::io::Error::from)?;
                loop {
                    if is_cancelled() {
                        return Ok(false);
                    }
                    let Some(entry_res) = dir.read() else {
                        break;
                    };
                    let entry = entry_res.map_err(std::io::Error::from)?;
                    let name_bytes = entry.file_name().to_bytes();
                    if name_bytes == b"." || name_bytes == b".." {
                        continue;
                    }
                    top.pending_names.push(entry.file_name().to_owned());
                }
            }

            if let Some(name) = top.pending_names.pop() {
                if is_cancelled() {
                    return Ok(false);
                }
                match openat(&top.fd, name.as_c_str(), dir_flags, Mode::empty()) {
                    Ok(child_fd) => {
                        stack.push(Frame {
                            fd: child_fd,
                            name_in_parent: Some(name),
                            pending_names: Vec::new(),
                            initialized: false,
                        });
                    }
                    Err(Errno::NOTDIR | Errno::LOOP) => {
                        if is_cancelled() {
                            return Ok(false);
                        }
                        match unlinkat(&top.fd, name.as_c_str(), AtFlags::empty()) {
                            Ok(()) | Err(Errno::NOENT) => {}
                            Err(err) => return Err(std::io::Error::from(err)),
                        }
                    }
                    Err(Errno::NOENT) => {}
                    Err(err) => return Err(std::io::Error::from(err)),
                }
            } else {
                if is_cancelled() {
                    return Ok(false);
                }
                let Some(finished) = stack.pop() else {
                    break;
                };
                // Close directory handle before unlinking it from its parent.
                drop(finished.fd);
                match (finished.name_in_parent, stack.last()) {
                    (Some(name), Some(parent_frame)) => {
                        match unlinkat(&parent_frame.fd, name.as_c_str(), AtFlags::REMOVEDIR) {
                            Ok(()) | Err(Errno::NOENT) => {}
                            Err(err) => return Err(std::io::Error::from(err)),
                        }
                    }
                    (None, _) => {
                        match unlinkat(&parent_fd, root_name_cstr.as_c_str(), AtFlags::REMOVEDIR) {
                            Ok(()) | Err(Errno::NOENT) => {}
                            Err(err) => return Err(std::io::Error::from(err)),
                        }
                    }
                    (Some(_), None) => {
                        return Err(std::io::Error::other(
                            "missing parent directory handle during recursive removal",
                        ));
                    }
                }
            }
        }
        Ok(true)
    }

    #[cfg(not(unix))]
    {
        match std::fs::symlink_metadata(root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to recursively delete non-directory path",
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
        let mut stack = vec![(root.to_path_buf(), false)];
        while let Some((dir, visited)) = stack.pop() {
            if is_cancelled() {
                return Ok(false);
            }
            if visited {
                match std::fs::remove_dir(&dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
                continue;
            }
            stack.push((dir.clone(), true));
            let mut entries = match std::fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    stack.pop();
                    continue;
                }
                Err(err) => return Err(err),
            };
            loop {
                if is_cancelled() {
                    return Ok(false);
                }
                let Some(entry) = entries.next() else {
                    break;
                };
                if is_cancelled() {
                    return Ok(false);
                }
                let entry = entry?;
                let path = entry.path();
                let ft = entry.file_type()?;
                if is_cancelled() {
                    return Ok(false);
                }
                if ft.is_dir() {
                    stack.push((path, false));
                } else {
                    match std::fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        Ok(true)
    }
}
