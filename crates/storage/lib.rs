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
//! │  InMemoryBackend │       │  RocksDBBackend │
//! │    (Testing)     │       │  (Production)   │
//! └─────────────────┘       └─────────────────┘
//! ```
//!
//! ## Storage Backends
//!
//! - **InMemory**: Fast, non-persistent storage for testing
//! - **RocksDB**: Production-grade persistent storage (requires `rocksdb` feature)
//!
//! ## Usage
//!
//! ```ignore
//! use ethrex_storage::{Store, EngineType};
//!
//! // Create a new store with RocksDB backend
//! let store = Store::new("./data", EngineType::RocksDB)?;
//!
//! // Or from a genesis file
//! let store = Store::new_from_genesis(
//!     Path::new("./data"),
//!     EngineType::RocksDB,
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

pub mod api;
pub mod archive;
pub mod archive_checkpoint;
pub mod archive_support;
pub mod backend;
pub mod block_data_buffer;
mod canonical_cache;
pub mod chain_history;
mod checkpoint_worker;
pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod failpoint;
pub mod history_file;
pub mod history_router;
pub mod integrity;
pub mod journal;
mod layering;
pub mod migrations;
pub mod packed_history;
mod recent_headers;
pub mod reorg_marker;
pub mod rlp;
pub mod store;
pub mod trie;
pub mod trie_handoff;
pub mod tx_locator_v2;
pub mod utils;
pub mod v6_archive;
pub mod witness_cache;

pub use api::{
    CfStats, RocksDbStats, SaveHotPagesOutcome, SortedFileWriter, SpeculativeBatchResult,
    SstFilterProbe,
};
pub use archive::{
    ArchiveBackend, ArchiveCommitLayer, ArchiveCommitLayerRef, HistoricalStateView,
    UNCOMPUTED_STORAGE_ROOT,
};
pub use archive_checkpoint::DiskSnapshot;
pub use archive_support::{
    ARCHIVE_COMMIT_BATCH_LAYERS, ARCHIVE_COMMIT_BATCH_MAX_KEYS, CheckpointCounts,
    DEFAULT_ROCKSDB_BOTTOMMOST_ZSTD_LEVEL, FullSyncHeadersCheckpoint, IntermediateStateRoots,
    MissingArchive, StateHistorySkipGuard, StateTries, read_disk_edge_block,
    rocksdb_bottommost_zstd_level,
};
pub use backend::read_only::ReadOnlyBackend;
#[cfg(feature = "ethrexdb")]
pub use backend::{
    ethrexdb_hybrid::EthrexDbMemoryBudget,
    read_only::{ReadOnlyEthrexDb, ReadOnlyStateBranch},
};
pub use chain_history::{ChainHistoryRetention, RecordedChainHistory, check_first_pos_block};
pub use checkpoint_worker::{CheckpointPauseGuard, ExtendedBlockGuard};
#[cfg(feature = "ethrexdb")]
pub use ethrexdb;
pub use layering::apply_prefix;
pub use store::{
    AccountUpdatesList, BATCH_COMMIT_THRESHOLD, BackfilledBlock, CONSTRAINED_CODE_CACHE_SIZE,
    CONSTRAINED_MEMORY_MAX_BYTES, CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES, CapacityReliefOutcome,
    DATADIR_LOCK_FILENAME, DB_COMMIT_THRESHOLD, DatadirLock, DbIdentity, EngineType,
    EthrexDbConfig, EthrexDbIoBackend, FLAT_STATE_CACHE_MID_MEMORY_MIN_BYTES,
    FLAT_STATE_CACHE_MIN_MEMORY_BYTES, FlatStateCacheBudget, HostMemoryInfo,
    InlineMerkleV2CapacityRelief, MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, MAX_TRIE_NODE_RLP_BYTES,
    MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, PersistStats, PersistStatsSnapshot, PersistTelemetryHooks,
    ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT, RocksDbNativeLockGuard, SpeculativeCodeWarm,
    SpeculativeCodeWarmOutcome, StateView, Store, StoreConfig, TrieReadContext,
    TryStateViewOutcome, UpdateBatch, V2StartupReconcileOutcome, VerifiedAccountBatchItem,
    VerifiedAccountLookup, VerifiedBatchOutcome, VerifiedNodeCache, VerifiedSlotBatchItem,
    VerifiedSlotLookup, VerifiedStorageOwner, acquire_rocksdb_native_lock_guard,
    code_cache_size_for, default_rocksdb_block_cache_size, detected_memory_limit_bytes,
    encode_code, ethrexdb_flat_state_cache_budget_for, flat_state_cache_budget_for,
    has_archive_read_only, has_canonical_block_1_body_read_only, has_valid_db, hash_address,
    hash_key, host_memory_info, inspect_db_identity_read_only, inspect_db_schema_version_read_only,
    inspect_rocksdb_identity_components_read_only, inspect_rocksdb_identity_ignoring_schema_file,
    is_rocksdb_structural_remnant_error, memory_limit_bytes, mentions_exact_lock_path,
    mentions_lock_status_text, read_chain_id_from_db,
    rocksdb_block_cache_size_beside_flat_state_for, rocksdb_block_cache_size_for,
    thread_trie_root_wait_us, validate_rocksdb_genesis_header_read_only,
    validate_v2_reconcile_head_read_only, verify_ethrexdb_head_ancestry_at_latest_read_only,
    verify_ethrexdb_head_ancestry_read_only, verify_pgo_seed_db_read_only,
};
pub use trie_handoff::{HandoffInsertOutcome, PrewarmedTrieHandoff, TrieHandoffOutcome};
pub use witness_cache::{
    WitnessCache, WitnessLookup, WitnessPublisher, WitnessSlot, WitnessWaiter,
};

/// Canonical filename for the primary EthrexDB Format v6 state file inside a datadir.
pub const ETHREXDB_STATE_FILENAME: &str = "ethrexdb.dat";
/// Directory a snapshot restore keeps in the datadir until it is done: its journal and the files
/// still being written.
pub const SNAPSHOT_SYNC_DIR: &str = ".snapshot_sync";
/// The journal of a snapshot restore, in [`SNAPSHOT_SYNC_DIR`]. While it is there the restore is not
/// done, and the database may lack anything.
pub const SNAPSHOT_SYNC_JOURNAL_FILE: &str = "journal.json";
/// Prefix used by temporary EthrexDB bulk-load staging files inside a datadir.
pub const ETHREXDB_STAGING_PREFIX: &str = "ethrexdb.dat.staging.";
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
        return is_ethrexdb_staging_filename(base);
    }
    if let Some(rest) = name.strip_prefix('.')
        && let Some((base, uuid_part)) = rest.split_once(".lidx.tmp.")
    {
        return is_ethrexdb_staging_filename(base) && is_uuid_str(uuid_part);
    }
    false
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
            | ETHREXDB_PREV_STATE_FILENAME
            | ETHREXDB_PIVOT_MANIFEST_FILENAME
            | ETHREXDB_CODE_FILENAME
            | "ethrexdb.code.cidx"
            | "ethrexdb.code.cidx.tmp"
            | "ethrexdb.code.taint"
            | "code.slab"
            | "code.slab.cidx"
            | "code.slab.cidx.tmp"
            | "code.slab.taint"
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
        || is_ethrexdb_delta_run_sidecar_filename(name)
}

fn is_ethrexdb_delta_run_sidecar_filename(name: &str) -> bool {
    #[cfg(feature = "ethrexdb")]
    {
        let cand = std::ffi::OsStr::new(name);
        ethrexdb::is_owned_delta_sidecar_name(std::ffi::OsStr::new(ETHREXDB_STATE_FILENAME), cand)
            || ethrexdb::is_owned_delta_sidecar_name(
                std::ffi::OsStr::new(ETHREXDB_PREV_STATE_FILENAME),
                cand,
            )
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let matches_for = |base: &str| {
            let Some(rest) = name.strip_prefix(base) else {
                return false;
            };
            let Some(suffix) = rest.strip_prefix(".drun.") else {
                return false;
            };
            let suffix = if let Some((head, tail)) = suffix.split_once(".tmp.") {
                let mut parts = tail.split('.');
                let (Some(p1), Some(p2), None) = (parts.next(), parts.next(), parts.next()) else {
                    return false;
                };
                if !is_ascii_digits(p1) || !is_ascii_digits(p2) {
                    return false;
                }
                head
            } else {
                suffix
            };
            if suffix == "manifest" || suffix == "manifest.pending" {
                return true;
            }
            suffix
                .strip_suffix(".seg")
                .is_some_and(|d| d.len() >= 8 && is_ascii_digits(d))
        };
        matches_for(ETHREXDB_STATE_FILENAME) || matches_for(ETHREXDB_PREV_STATE_FILENAME)
    }
}

/// Validates a RocksDB `block_cache_size` against RocksDB's exact open-time bounds before any
/// destructive datadir transition can run.
pub fn validate_rocksdb_block_cache_size(block_cache_size: usize) -> Result<(), error::StoreError> {
    #[cfg(feature = "rocksdb")]
    {
        backend::rocksdb::RocksDBBackend::validate_block_cache_size(block_cache_size)
    }
    #[cfg(not(feature = "rocksdb"))]
    {
        let _ = block_cache_size;
        Ok(())
    }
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
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::probe_ethrexdb_io_capabilities_with_config(datadir, cfg)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (datadir, cfg);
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

/// Fails if the environment or `cfg` has databases keep their bytecode elsewhere than in
/// `<datadir>/ethrexdb.code`, which is where a restored snapshot has it.
pub fn require_managed_code_slab(cfg: &EthrexDbConfig) -> Result<(), error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::require_managed_code_slab(cfg)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = cfg;
        Ok(())
    }
}

/// The command that runs [`acknowledge_code_slab_writeback`].
pub const ACK_CODE_SLAB_WRITEBACK_COMMAND: &str = "ethrex doctor --ack-code-slab-writeback";

/// Lets the CodeSlabs of the database at `datadir` that a failed write closed be opened again, and
/// returns them. Only for an operator who has rebooted, or unmounted the file system, since the
/// write failed: until then the page cache can hold bytecode that the disk does not. The next open
/// recovers what is on disk.
pub fn acknowledge_code_slab_writeback(
    datadir: &std::path::Path,
    cfg: &EthrexDbConfig,
) -> Result<Vec<std::path::PathBuf>, error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::acknowledge_code_slab_writeback(datadir, cfg)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (datadir, cfg);
        Err(error::StoreError::Custom(
            "this binary was compiled without the `ethrexdb` feature, so it has no CodeSlab"
                .to_string(),
        ))
    }
}

/// Returns configured and persisted external CodeSlab paths plus their `.cidx`, `.cidx.tmp` and
/// `.taint` sibling paths so CLI preflight can reject collisions with `--authrpc.jwtsecret`,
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
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::configured_external_code_slab_paths_with_config(datadir, cfg)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (datadir, cfg);
        Ok(Vec::new())
    }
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
        || is_ethrexdb_staging_filename(name)
}

/// Registers the calling persistent thread to run RocksDB batched reads inline (zero-copy pinned
/// slices without `POOL` channel handoff) when `rocksdb-io-uring` is enabled.
///
/// Only threads that live as long as the process may call this, since each registered thread may
/// keep one `io_uring` ring for the process lifetime.
pub fn read_batches_on_this_thread() -> bool {
    #[cfg(feature = "rocksdb")]
    {
        backend::rocksdb::read_batches_on_this_thread()
    }
    #[cfg(not(feature = "rocksdb"))]
    {
        true
    }
}

/// Store Schema Version, must be updated on any breaking change.
///
/// When bumping this version, add a corresponding migration function to
/// `migrations::MIGRATIONS`. The migration framework will automatically
/// upgrade existing databases instead of requiring a full resync.
///
/// This is the version of RocksDB datadirs. EthrexDB hybrid datadirs carry
/// [`ETHREXDB_STORE_SCHEMA_VERSION`] instead.
///
/// To keep an earlier release out, a version must be above every one that release opens with
/// either backend. v35 opens 5 when it is told to use EthrexDB, so v36 goes from 4 to 6.
pub const STORE_SCHEMA_VERSION: u64 = 6;

/// Schema version of EthrexDB hybrid datadirs, and the newest version this binary knows.
///
/// Their RocksDB companion holds no state trie, so a binary that only knows RocksDB must not
/// open it. Releases before v35 compare `metadata.json` with their own [`STORE_SCHEMA_VERSION`]
/// and refuse a newer one with `IncompatibleDBVersion`, so this version must stay above every
/// RocksDB one.
///
/// # Raising it
///
/// The hybrid backend opens this version and [`ETHREXDB_UPGRADABLE_SCHEMA_VERSIONS`], nothing else.
/// Raising this constant alone makes it refuse the datadirs of the previous version: nothing
/// migrates them, and nothing stamps the new version on data in the old format. Raise it when:
/// - the hybrid format changes. Migrate the earlier versions before the new one is stamped, or add
///   the previous one to the list if this format reads its data as it is.
/// - `STORE_SCHEMA_VERSION` reaches it. The two are separate sequences that share `metadata.json`,
///   so a number can mean a different format in each: 4 is a RocksDB datadir of v34 or v35, and an
///   EthrexDB one of the v35.0.0 release candidates. Code that accepts a version must know the
///   backend first: a RocksDB datadir is only valid up to `STORE_SCHEMA_VERSION`.
pub const ETHREXDB_STORE_SCHEMA_VERSION: u64 = 7;

/// Version the v35.0.0 release candidates stamped on hybrid datadirs, which was the RocksDB one.
///
/// The oldest version an EthrexDB datadir can have: one of an earlier version holds its state in
/// RocksDB, which no migration moves into EthrexDB. A literal, because it does not follow
/// `STORE_SCHEMA_VERSION`.
pub const ETHREXDB_RC_LEGACY_SCHEMA_VERSION: u64 = 4;

/// The lowest version, of either backend, whose release can attach an archive to a database. One
/// of an earlier version never had an archive.
pub const FIRST_ARCHIVE_SCHEMA_VERSION: u64 = 6;

/// Earlier versions of EthrexDB datadirs that open as they are: the one of the release candidates
/// and the one of v35, which hold the same data.
///
/// Version 7 adds the tables of the packed bodies and receipts and still reads the earlier ones, so
/// there is nothing to rewrite: opening such a datadir only stamps version 7 on it. The stamp keeps
/// v35 out, which drops the tables it does not know when it opens a database.
///
/// Version 6 is not one of them: it is the RocksDB version of v36.
pub const ETHREXDB_UPGRADABLE_SCHEMA_VERSIONS: &[u64] = &[ETHREXDB_RC_LEGACY_SCHEMA_VERSION, 5];

const _: () = assert!(
    ETHREXDB_STORE_SCHEMA_VERSION > STORE_SCHEMA_VERSION,
    "a RocksDB-only binary must see an EthrexDB datadir as newer than itself"
);

const _: () = assert!(
    ETHREXDB_STORE_SCHEMA_VERSION == 7,
    "version 7 reads the data of ETHREXDB_UPGRADABLE_SCHEMA_VERSIONS as it is: check that a newer version does, or migrate them and version 7 before stamping it"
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

#[cfg(test)]
mod artifact_matcher_tests {
    use super::is_ethrexdb_artifact_filename;

    #[test]
    fn delta_run_sidecar_filename_matcher_is_exact() {
        assert!(is_ethrexdb_artifact_filename("ethrexdb.dat.drun.manifest"));
        assert!(is_ethrexdb_artifact_filename(
            "ethrexdb.dat.drun.00000000.seg"
        ));
        assert!(is_ethrexdb_artifact_filename(
            "ethrexdb.dat.drun.manifest.tmp.1234.56"
        ));
        assert!(is_ethrexdb_artifact_filename(
            "ethrexdb.dat.drun.00000007.seg.tmp.99.1"
        ));
        assert!(is_ethrexdb_artifact_filename(
            "ethrexdb.dat.prev.drun.manifest"
        ));
        assert!(!is_ethrexdb_artifact_filename("ethrexdb.dat.drun.backup"));
        assert!(!is_ethrexdb_artifact_filename("ethrexdb.dat.drun.123.seg"));
        assert!(!is_ethrexdb_artifact_filename(
            "ethrexdb.dat.drun.manifest.bak"
        ));
    }
}
