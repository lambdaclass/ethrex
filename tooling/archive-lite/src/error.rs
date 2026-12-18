#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

use bytes::Bytes;
use thiserror::Error;

/// Errors returned by [`crate::ArchiveLiteStore`], [`crate::HistoricalStateView`], and local
/// historical `LEVM` execution.
#[derive(Debug, Error)]
pub enum ArchiveLiteError {
    #[error("archive I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("archive corruption detected: {0}")]
    Corruption(String),

    #[error("chain continuity error: {0}")]
    ChainContinuity(String),

    #[error("block out of queryable archive range: {0}")]
    BlockOutOfRange(String),

    #[error("tip state mismatch: {0}")]
    TipMismatch(String),

    #[error("bytecode integrity error: {0}")]
    BytecodeIntegrity(String),

    #[error("backing tip store error: {0}")]
    TipStore(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("local LEVM execution error: {0}")]
    Vm(String),

    #[error("{reason}")]
    Revert { reason: String, data: Bytes },
}
