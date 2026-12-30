//! This module contains the implementations of the [`StorageBackend`](crate::api::StorageBackend) trait for our
//! different databases.

/// Zero-overhead [`ChainHistoryStore`](chain_history::ChainHistoryStore) trait boundary decoupling
/// cold chain-history & metadata persistence from RocksDB.
pub mod chain_history;
/// Hybrid Smart Shortcut backend (ethrexdb Format v2 inline-Merkle / v1 live state + pluggable `ChainHistoryStore` sidecar)
#[cfg(feature = "ethrexdb")]
pub mod ethrexdb_hybrid;
/// Canonical headers of a stretch of blocks in one immutable, compact file for [`pure_rust_history`].
pub(crate) mod header_archive;
/// In memory backend - most useful for testing
pub mod in_memory;
/// Ira Shared Physical Read Arena for EthrexDB Format v2/v6
#[cfg(feature = "ethrexdb")]
pub mod ira_arena;
/// Pure-Rust on-disk [`ChainHistoryStore`](chain_history::ChainHistoryStore) implementation
/// (Wave A Stage 2b — replaces the archival RocksDB sidecar with zero C++ dependencies).
pub mod pure_rust_history;
/// Disk-backed immutable SST index (`idx-NNNNNN.sst`) for [`pure_rust_history`]
/// (Wave A Stage 3a of RocksDB removal).
pub(crate) mod pure_rust_index;
/// Fail-closed read-only backend wrapper for zero-write mounts
pub mod read_only;
