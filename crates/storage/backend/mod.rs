//! This module contains the implementations of the [`StorageBackend`](crate::api::StorageBackend) trait for our
//! different databases.

/// Hybrid Smart Shortcut backend (ethrexdb Format v2 inline-Merkle / v1 live state + RocksDB cold tables)
#[cfg(feature = "ethrexdb")]
pub mod ethrexdb_hybrid;
/// In memory backend - most useful for testing
pub mod in_memory;
/// RocksDB backend
#[cfg(feature = "rocksdb")]
pub mod rocksdb;
