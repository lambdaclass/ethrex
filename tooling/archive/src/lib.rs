//! # ethrex archive
//!
//! Historical state for every block a node executes, so state reads, Merkle proofs, calls,
//! traces and execution witnesses can be served at any past block and not only near the
//! head.
//!
//! ## How it works
//!
//! The main store keeps a single version of the state, keyed by trie path: each commit
//! overwrites the paths its block wrote. On every commit it hands an
//! [`ArchiveBackend`](ethrex_storage::archive::ArchiveBackend) the value each written key held
//! before the block (see [`ethrex_storage::archive`]). [`RocksDbArchiveStore`] keeps those
//! values in its own RocksDB instance, one entry per key and block (layout in [`keys`]), plus
//! a per-block index of what each block wrote ([`index`]).
//!
//! The value of a key as of block `N` is the pre-value recorded by the first block after `N`
//! that changed it, or, if none did up to the block on disk, the value on disk. Finding that
//! first change is a single seek ([`lookup`]), on a version of the archive pinned for the
//! whole read ([`snapshot`]).
//!
//! A deep reorg that replaces archived blocks is staged before the main commit and applied
//! after it ([`pending`]), so a crash at any point leaves either chain's history intact.
//!
//! ## Modes
//!
//! [`ArchiveMode::Full`] also keeps trie nodes, which historical tries need: proofs
//! (`eth_getProof`) and execution witnesses. [`ArchiveMode::Plain`] keeps flat account and
//! storage values only, enough for state reads, calls and traces, at a fraction of the size.
//! [`ArchiveMode::Sparse`] keeps flat values for every block and trie nodes only as of one
//! checkpoint block in every `stride`, and rebuilds the tries of the blocks in between from
//! the nearest checkpoint, checked against their state roots ([`sparse`]): proofs at every
//! block for little more than a plain archive's size.
//!
//! ## Bulk writes
//!
//! A bulk import can have its large commits written as sorted SST files and ingested, rather
//! than through the WAL and memtables, with a pending marker that rolls back a write cut short
//! ([`bulk`]).
//!
//! ## History import and verification
//!
//! [`era1`] reads era1 history files (e2store records: snappy-compressed headers, bodies
//! and receipts, total difficulties, an SSZ accumulator per file) and imports them from
//! genesis through the regular block pipeline, so an attached archive records every
//! block's state. [`verify`] checks sampled blocks of an archive against their headers:
//! servable state, receipts, and account proofs checked node by node against each state
//! root. The `ethrex archive` subcommands (`import-era1`, `stats`, `verify`) drive both.
//!
//! ## Usage
//!
//! ```ignore
//! use std::sync::Arc;
//! use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
//! use ethrex_storage::{EngineType, Store, StoreConfig};
//!
//! let archive = RocksDbArchiveStore::open(datadir.join("archive"), ArchiveMode::Full)?;
//! let config = StoreConfig {
//!     archive: Some(Arc::new(archive)),
//!     ..StoreConfig::default()
//! };
//! let store = Store::new_with_config(datadir, EngineType::RocksDB, config)?;
//! // Historical reads go through the `*_at` entry points, e.g.
//! let view = store.state_view_at(header.number, header.state_root)?;
//! ```

pub mod block_source;
pub mod bulk;
pub mod era1;
pub mod era_parallel;
pub mod erae;
pub mod history_sync;
pub mod hypersync;
pub mod index;
pub mod keys;
pub mod lookup;
pub mod metrics;
pub mod native_merkle;
pub mod pending;
pub mod rollback;
pub mod segments;
pub mod snapshot;
pub mod snapshot_sync;
pub mod sparse;
pub mod store;
pub mod verify;
pub mod view;

pub use keys::HistorySchema;
pub use sparse::DEFAULT_TRIE_CHECKPOINT_STRIDE;
pub use store::{
    ARCHIVE_SCHEMA_VERSION, ArchiveMode, ColumnFamilySize, DEFAULT_ARCHIVE_BLOCK_CACHE_SIZE,
    HistorySample, RocksDbArchiveStore, archive_block_cache_size, archive_block_cache_size_for,
};
pub use view::{ArchiveStateView, ArchiveTrieDB};
