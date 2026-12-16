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
pub mod backend;
pub mod block_data_buffer;
mod canonical_cache;
pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod failpoint;
pub mod integrity;
pub mod journal;
mod layering;
pub mod migrations;
mod recent_headers;
pub mod reorg_marker;
pub mod rlp;
pub mod store;
pub mod trie;
pub mod trie_handoff;
pub mod utils;

pub use api::{CfStats, RocksDbStats, SpeculativeBatchResult, SstFilterProbe};
pub use layering::apply_prefix;
pub use store::{
    AccountUpdatesList, BATCH_COMMIT_THRESHOLD, BackfilledBlock, CONSTRAINED_CODE_CACHE_SIZE,
    CONSTRAINED_MEMORY_MAX_BYTES, CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES, DB_COMMIT_THRESHOLD,
    DbIdentity, EngineType, FLAT_STATE_CACHE_MID_MEMORY_MIN_BYTES,
    FLAT_STATE_CACHE_MIN_MEMORY_BYTES, FlatStateCacheBudget, MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
    MAX_TRIE_NODE_RLP_BYTES, MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, PersistStats,
    PersistStatsSnapshot, PersistTelemetryHooks, ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT,
    RocksDbNativeLockGuard, SpeculativeCodeWarm, SpeculativeCodeWarmOutcome, StateView, Store,
    StoreConfig, TrieReadContext, TryStateViewOutcome, UpdateBatch, V2StartupReconcileOutcome,
    VerifiedAccountBatchItem, VerifiedAccountLookup, VerifiedBatchOutcome, VerifiedNodeCache,
    VerifiedSlotBatchItem, VerifiedSlotLookup, VerifiedStorageOwner,
    acquire_rocksdb_native_lock_guard, code_cache_size_for, default_rocksdb_block_cache_size,
    detected_memory_limit_bytes, encode_code, ethrexdb_flat_state_cache_budget_for,
    flat_state_cache_budget_for, has_valid_db, hash_address, hash_key,
    inspect_db_identity_read_only, inspect_db_schema_version_read_only,
    inspect_rocksdb_identity_components_read_only, inspect_rocksdb_identity_ignoring_schema_file,
    is_rocksdb_structural_remnant_error, mentions_exact_lock_path, mentions_lock_status_text,
    read_chain_id_from_db, rocksdb_block_cache_size_beside_flat_state_for,
    rocksdb_block_cache_size_for, thread_trie_root_wait_us,
    verify_ethrexdb_head_ancestry_read_only, verify_pgo_seed_db_read_only,
};
pub use trie_handoff::{HandoffInsertOutcome, PrewarmedTrieHandoff, TrieHandoffOutcome};

/// Canonical filename for the primary EthrexDB Format v6 state file inside a datadir.
pub const ETHREXDB_STATE_FILENAME: &str = "ethrexdb.dat";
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

/// Validates a RocksDB `block_cache_size` (or `ETHREXDB_ROCKS_COLD_CACHE_BYTES`) against RocksDB's
/// exact open-time bounds before any destructive datadir transition can run.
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

/// Validates `ETHREXDB_IO_BACKEND` / `ETHREXDB_DIRECT_IO` environment configuration up front so
/// invalid operator settings fail closed before any datadir transition or wipe occurs.
pub fn validate_ethrexdb_io_env() -> Result<(), error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::validate_ethrexdb_io_env()
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        Ok(())
    }
}

/// Probes explicitly/implicitly configured EthrexDB target paths, CodeSlab configuration, and I/O
/// capabilities on `datadir` before any destructive datadir transition or wipe occurs.
pub fn probe_ethrexdb_io_capabilities(datadir: &std::path::Path) -> Result<(), error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::probe_ethrexdb_io_capabilities(datadir)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = datadir;
        Ok(())
    }
}

/// Returns configured and persisted external CodeSlab paths plus their `.cidx` and `.cidx.tmp`
/// sibling index paths so CLI preflight can reject collisions with `--authrpc.jwtsecret`,
/// `node.key`, or `--ipcpath`.
pub fn configured_external_code_slab_paths(
    datadir: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, error::StoreError> {
    #[cfg(feature = "ethrexdb")]
    {
        backend::ethrexdb_hybrid::configured_external_code_slab_paths(datadir)
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = datadir;
        Ok(Vec::new())
    }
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
pub const STORE_SCHEMA_VERSION: u64 = 4;

/// Name of the file storing the metadata about the database.
///
/// This file contains version information and is used to detect
/// incompatible database formats on startup.
pub const STORE_METADATA_FILENAME: &str = "metadata.json";
