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
    EngineType, FLAT_STATE_CACHE_MID_MEMORY_MIN_BYTES, FLAT_STATE_CACHE_MIN_MEMORY_BYTES,
    FlatStateCacheBudget, MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, MAX_TRIE_NODE_RLP_BYTES,
    MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, PersistStats, PersistStatsSnapshot, PersistTelemetryHooks,
    ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT, SpeculativeCodeWarm, SpeculativeCodeWarmOutcome, StateView,
    Store, StoreConfig, TrieReadContext, TryStateViewOutcome, UpdateBatch,
    V2StartupReconcileOutcome, VerifiedAccountBatchItem, VerifiedAccountLookup,
    VerifiedBatchOutcome, VerifiedNodeCache, VerifiedSlotBatchItem, VerifiedSlotLookup,
    VerifiedStorageOwner, code_cache_size_for, default_rocksdb_block_cache_size,
    detected_memory_limit_bytes, encode_code, ethrexdb_flat_state_cache_budget_for,
    flat_state_cache_budget_for, has_valid_db, hash_address, hash_key, read_chain_id_from_db,
    rocksdb_block_cache_size_beside_flat_state_for, rocksdb_block_cache_size_for,
    thread_trie_root_wait_us, verify_pgo_seed_db_read_only,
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

/// Returns `true` when `name` is an EthrexDB state, index, filter, staging, backup, manifest, or
/// managed code-slab artifact inside a datadir. Shared between backend cleanup and operational
/// datadir detection/reset so filenames never drift.
pub fn is_ethrexdb_artifact_filename(name: &str) -> bool {
    matches!(
        name,
        ETHREXDB_STATE_FILENAME
            | "ethrexdb.dat.lidx"
            | "ethrexdb.dat.sflt"
            | ETHREXDB_PREV_STATE_FILENAME
            | ETHREXDB_PIVOT_MANIFEST_FILENAME
            | "ethrexdb.staging"
            | ETHREXDB_CODE_FILENAME
            | "code.slab"
    ) || name.starts_with(ETHREXDB_STAGING_PREFIX)
        || name.starts_with("ethrexdb.staging")
        || name.starts_with(ETHREXDB_PIVOT_MANIFEST_FILENAME)
        || name.starts_with(ETHREXDB_PREV_STATE_FILENAME)
        || name.starts_with("ethrexdb.dat.lidx.")
        || name.starts_with("ethrexdb.dat.sflt.")
        || name.starts_with("ethrexdb.code.")
        || name.starts_with("code.slab.")
}

/// Returns `true` when `name` proves a datadir holds active or in-progress EthrexDB state
/// (state file, pivot manifest, prev backup, or bulk-load staging file).
pub fn is_ethrexdb_presence_filename(name: &str) -> bool {
    name == ETHREXDB_STATE_FILENAME
        || name == ETHREXDB_PIVOT_MANIFEST_FILENAME
        || name == ETHREXDB_PREV_STATE_FILENAME
        || name.starts_with(ETHREXDB_STAGING_PREFIX)
        || name.starts_with("ethrexdb.staging")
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
