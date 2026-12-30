use thiserror::Error;

// TODO improve errors
#[derive(Debug, Error)]
pub enum RollupStoreError {
    #[error("DecodeError")]
    DecodeError,
    #[cfg(feature = "sql")]
    #[error("Limbo Query error: {0}")]
    SQLQueryError(#[from] libsql::Error),
    #[cfg(feature = "sql")]
    #[error("SQL Query error: unexpected type found while querying DB")]
    SQLInvalidTypeError,
    #[error(
        "the rollup store has data of batches but no complete batch 0, so it isn't a new one, and it can't be used. Nothing was changed"
    )]
    MissingGenesisBatch,
    #[error("batch 0 is stored with blocks {0} to {1}, and its only block is the genesis one")]
    InvalidGenesisBatch(u64, u64),
    #[error("batch {0} can't be sealed: too many batches were sealed with its number")]
    NoSealGenerationLeft(u64),
    #[error("{0}")]
    Custom(String),
    #[error("Bincode (de)serialization error: {0}")]
    BincodeError(#[from] bincode::Error),
}
