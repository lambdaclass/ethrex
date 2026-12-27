#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! # `ethrex-archive-lite` — 1-TB Full Mainnet Archive Reverse State-Diff Engine
//!
//! Stores append-only, CRC32C-checksummed compressed reverse (pre-state) state-diff segments
//! alongside per-segment sharded delta-varint `(address, slot?) -> [block_numbers]` change
//! indexes, an atomic durable commit manifest (`manifest.almn`), and an immutable content-addressed
//! bytecode archive (`codes.alcd`).
//!
//! Combined with Ethrex's `148 GiB` `EthrexDB v6` live state, [`HistoricalStateView`] serves
//! `O(log changes)` historical account/storage lookups across all archived blocks and read-only
//! historical `LEVM` `eth_call` execution for post-Merge (`Paris+`) blocks without mutating live
//! validator state or requiring multi-TB LSM compaction overhead.

pub mod codec;
pub mod error;
pub mod rewind;
pub mod store;
pub mod types;

pub use error::ArchiveLiteError;
pub use rewind::{
    ArchiveVmDatabase, HistoricalCallOutput, HistoricalStateView, MAX_CALL_GAS, RewindStats,
};
pub use store::ArchiveLiteStore;
pub use types::{
    ArchiveLiteConfig, ArchiveLiteStats, CompressionCodec, EthrexStoreTipReader, InMemoryTipState,
    PrevAccountState, ReverseBlockDiff, TipStateReader, build_reverse_block_diff,
};
