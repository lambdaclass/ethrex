use ethrex_levm::errors::{
    DatabaseError as LevmDatabaseError, InternalError, TxValidationError, VMError,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EvmError {
    #[error("Invalid Transaction: {0}")]
    Transaction(String),
    #[error("Invalid Header: {0}")]
    Header(String),
    #[error("DB error: {0}")]
    DB(String),
    #[error("{0}")]
    Precompile(String),
    #[error("Invalid EVM or EVM not supported: {0}")]
    InvalidEVM(String),
    #[error("{0}")]
    Custom(String),
    #[error("Invalid deposit request layout")]
    InvalidDepositRequest,
    #[error("System call failed: {0}")]
    SystemContractCallFailed(String),
    /// A fault of this node rather than of the block: a broken LEVM invariant (an
    /// `InternalError` other than a database failure), a poisoned lock, a worker thread
    /// or channel that went away. Like [`EvmError::DB`], it says nothing about whether
    /// the block being executed is valid.
    #[error("Internal EVM error: {0}")]
    Internal(String),
}

impl EvmError {
    /// Whether the error is a failure of this node (its database, its threads, an
    /// internal invariant) rather than proof that the block or transaction being
    /// executed breaks a protocol rule.
    ///
    /// A local failure must never get a block recorded as bad or answered as `INVALID`:
    /// the same block can be valid on a retry. The match is exhaustive on purpose, so a
    /// new variant has to be classified here before it compiles.
    pub fn is_local_failure(&self) -> bool {
        match self {
            EvmError::DB(_) | EvmError::Internal(_) | EvmError::InvalidEVM(_) => true,
            EvmError::Transaction(_)
            | EvmError::Header(_)
            | EvmError::Precompile(_)
            | EvmError::Custom(_)
            | EvmError::InvalidDepositRequest
            | EvmError::SystemContractCallFailed(_) => false,
        }
    }

    /// `err` with `context` prepended, kept a database failure if it is one.
    pub fn from_internal_with_context(context: impl std::fmt::Display, err: InternalError) -> Self {
        match err {
            InternalError::Database(db) => EvmError::DB(format!("{context}: {db}")),
            other => EvmError::Internal(format!("{context}: {other}")),
        }
    }
}

impl From<VMError> for EvmError {
    fn from(value: VMError) -> Self {
        match value {
            // Internal errors break execution; a database failure among them stays one.
            VMError::Internal(err) => EvmError::from(*err),
            // If an error is not internal it means it is a transaction validation error.
            other => EvmError::Transaction(other.to_string()),
        }
    }
}

/// Error type for `eth_simulateV1` transaction execution. Unlike
/// [`From<VMError> for EvmError`], it keeps validation failures structured so
/// the RPC layer can map each [`TxValidationError`] variant to its spec error
/// code (nonce too low/high, base fee too low, insufficient funds, ...).
#[derive(Debug, Error)]
pub enum SimulationTxError {
    #[error("Invalid transaction: {0}")]
    Validation(TxValidationError),
    #[error(transparent)]
    Evm(EvmError),
}

impl From<VMError> for SimulationTxError {
    fn from(value: VMError) -> Self {
        match value {
            VMError::TxValidation(validation) => SimulationTxError::Validation(*validation),
            other => SimulationTxError::Evm(other.into()),
        }
    }
}

impl From<EvmError> for SimulationTxError {
    fn from(value: EvmError) -> Self {
        SimulationTxError::Evm(value)
    }
}

impl From<LevmDatabaseError> for EvmError {
    fn from(value: LevmDatabaseError) -> Self {
        EvmError::DB(value.to_string())
    }
}

impl From<InternalError> for EvmError {
    fn from(value: InternalError) -> Self {
        match value {
            InternalError::Database(err) => err.into(),
            other => EvmError::Internal(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_failure_inside_the_vm_stays_a_local_failure() {
        let from_vm = EvmError::from(VMError::from(LevmDatabaseError::Custom(
            "read failed".to_string(),
        )));
        assert!(matches!(from_vm, EvmError::DB(_)), "{from_vm:?}");
        assert!(from_vm.is_local_failure());

        let broken_invariant = EvmError::from(VMError::from(InternalError::Overflow));
        assert!(
            matches!(broken_invariant, EvmError::Internal(_)),
            "{broken_invariant:?}"
        );
        assert!(broken_invariant.is_local_failure());

        let with_context = EvmError::from_internal_with_context(
            "seed",
            InternalError::Database(LevmDatabaseError::Custom("read failed".to_string())),
        );
        assert!(matches!(with_context, EvmError::DB(_)), "{with_context:?}");
    }

    #[test]
    fn protocol_violations_are_not_local_failures() {
        let invalid_tx = EvmError::from(VMError::from(TxValidationError::InsufficientAccountFunds));
        assert!(
            matches!(invalid_tx, EvmError::Transaction(_)),
            "{invalid_tx:?}"
        );
        assert!(!invalid_tx.is_local_failure());
        assert!(!EvmError::Custom("BAL validation failed for tx 0".to_string()).is_local_failure());
        assert!(!EvmError::SystemContractCallFailed(String::new()).is_local_failure());
        assert!(!EvmError::Header(String::new()).is_local_failure());
    }
}
