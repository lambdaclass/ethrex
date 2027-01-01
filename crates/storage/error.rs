use ethrex_common::H256;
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
    #[error("{0}")]
    Custom(String),
    #[error("cannot read state {:#x}: {}", .0.state_root, .0.reason)]
    StateUnavailable(Box<StateUnavailableError>),
    #[error(transparent)]
    RLPDecode(#[from] RLPDecodeError),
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
    #[error(
        "Incompatible DB Version: found v{found}, expected v{expected}{}",
        advice_for_newer_database(*found, *expected)
    )]
    IncompatibleDBVersion { found: u64, expected: u64 },
    #[error("Migration from v{from} to v{to} failed: {reason}")]
    MigrationFailed { from: u64, to: u64, reason: String },
    #[error("State root mismatch: expected {:#x}, got {:#x}", .0.0, .0.1)]
    StateRootMismatch(Box<(ethrex_common::H256, ethrex_common::H256)>),
    #[error(
        "ethrexdb unsealed rollback window full (block={block_number}, durable={durable_number}, window={window}); a durable checkpoint is needed to free capacity"
    )]
    RollbackWindowFull {
        block_number: u64,
        durable_number: u64,
        window: u64,
    },
    #[error(
        "ethrexdb unsealed overlay memory budget exceeded ({used} > {budget} bytes); a durable checkpoint is needed to free capacity"
    )]
    OverlayBudgetExceeded { used: usize, budget: usize },
    /// EthrexDB `refused` a block for lack of room above its durable checkpoint, and sealing
    /// older canonical blocks to make room stopped for a reason that may pass (`outcome` is one
    /// of the deferrals of [`crate::CapacityReliefOutcome`]), so the block may fit later.
    #[error("{refused}; sealing older blocks to make room was deferred ({outcome:?})")]
    UnsealedCapacityReliefDeferred {
        refused: Box<StoreError>,
        outcome: crate::CapacityReliefOutcome,
    },
    #[error("preview branch overlay budget of {limit} bytes exceeded")]
    PreviewOverlayBudgetExceeded { limit: usize },
    /// A durable checkpoint through `block_number` was refused: it would seal past the newest
    /// canonical ancestor of a block that a child is being committed on, leaving that child
    /// nothing to be committed on. Trying again once the child is committed may succeed.
    #[error(
        "ethrexdb checkpoint through block {block_number} would seal away the parent of a block being committed; retry once that commit ends"
    )]
    CheckpointConflictsWithHeldBlock { block_number: u64 },
}

impl StoreError {
    pub fn state_unavailable(state_root: H256, reason: impl Into<String>) -> Self {
        Self::StateUnavailable(Box::new(StateUnavailableError {
            state_root,
            reason: reason.into(),
        }))
    }

    /// Whether EthrexDB refused a block because its unsealed overlays ran out of depth or
    /// memory, including when sealing older blocks to make room was deferred. The block itself
    /// is not at fault: advancing the durable checkpoint frees capacity, after which the same
    /// block can be committed.
    pub fn is_unsealed_capacity_exhausted(&self) -> bool {
        matches!(
            self,
            Self::RollbackWindowFull { .. }
                | Self::OverlayBudgetExceeded { .. }
                | Self::UnsealedCapacityReliefDeferred { .. }
        )
    }
}

/// What to do about a database of a newer release. Every command that opens one shows it. Whether a new
/// sync can replace it is not known here: an L2 cannot get its state again from peers.
fn advice_for_newer_database(found: u64, expected: u64) -> &'static str {
    if found > expected {
        ". A newer ethrex wrote this database, or it has a format that this version cannot read. \
         Nothing was changed. Use the version that wrote it, which goes on where it stopped, or a \
         backup of the datadir from before the upgrade"
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_database_comes_with_advice() {
        let text =
            |found, expected| StoreError::IncompatibleDBVersion { found, expected }.to_string();
        let newer = text(6, 5);
        for part in [
            "found v6, expected v5",
            "newer ethrex",
            "Nothing was changed",
            "backup",
        ] {
            assert!(newer.contains(part), "{part:?} is not in {newer:?}");
        }
        assert!(!newer.contains("removedb"), "an L2 cannot sync again");
        assert_eq!(text(0, 5), "Incompatible DB Version: found v0, expected v5");
    }
}
