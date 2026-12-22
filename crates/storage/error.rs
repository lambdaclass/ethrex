use ethrex_common::{
    H256,
    types::{FrameHashError, GenesisError},
};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_trie::TrieError;
use thiserror::Error;

/// Details for [`StoreError::StateUnavailable`], boxed to avoid growing `StoreError` / `ChainError`.
#[derive(Debug)]
pub struct StateUnavailableError {
    pub state_root: H256,
    pub reason: String,
}

// TODO improve errors
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("DecodeError")]
    DecodeError,
    #[cfg(feature = "rocksdb")]
    #[error("Rocksdb error: {0}")]
    RocksdbError(#[from] rocksdb::Error),
    #[error("{0}")]
    Custom(String),
    #[error("cannot read state {:#x}: {}", .0.state_root, .0.reason)]
    StateUnavailable(Box<StateUnavailableError>),
    #[error(transparent)]
    RLPDecode(#[from] RLPDecodeError),
    #[error("receipt without a storage encoding: {0}")]
    IncompleteReceipt(#[from] FrameHashError),
    #[error(transparent)]
    Trie(#[from] TrieError),
    #[error("missing store: is an execution DB being used instead?")]
    MissingStore,
    #[error("Could not open DB for reading")]
    ReadError,
    #[error("Could not instantiate cursor for table {0}")]
    CursorError(String),
    #[error("Missing latest block number")]
    MissingLatestBlockNumber,
    #[error("Missing earliest block number")]
    MissingEarliestBlockNumber,
    #[error("Failed to lock mempool for writing")]
    MempoolWriteLock(String),
    #[error("Failed to lock mempool for reading")]
    MempoolReadLock(String),
    #[error("Failed to lock database for writing")]
    LockError,
    #[error("Incompatible chain configuration")]
    IncompatibleChainConfig,
    #[error(transparent)]
    Genesis(#[from] GenesisError),
    #[error("Failed to convert index: {0}")]
    TryInto(#[from] std::num::TryFromIntError),
    #[error("Update batch contains no blocks")]
    UpdateBatchNoBlocks,
    #[error("Pivot changed")]
    PivotChanged,
    #[error("Error reading from disk: {0}")]
    IoError(#[from] std::io::Error),
    #[error("Error serializing metadata: {0}")]
    DbMetadataError(#[from] serde_json::Error),
    #[error(
        "Cannot migrate the database: its version is unavailable, which means it predates versioning and migrations. A full resync (removedb) is required."
    )]
    NotFoundDBVersion,
    #[error("Incompatible DB Version: found v{found}, expected v{expected}")]
    IncompatibleDBVersion { found: u64, expected: u64 },
    #[error("Migration from v{from} to v{to} failed: {reason}")]
    MigrationFailed { from: u64, to: u64, reason: String },
    #[error("State root mismatch: expected {:#x}, got {:#x}", .0.0, .0.1)]
    StateRootMismatch(Box<(ethrex_common::H256, ethrex_common::H256)>),
}

impl StoreError {
    pub fn state_unavailable(state_root: H256, reason: impl Into<String>) -> Self {
        Self::StateUnavailable(Box::new(StateUnavailableError {
            state_root,
            reason: reason.into(),
        }))
    }
}
