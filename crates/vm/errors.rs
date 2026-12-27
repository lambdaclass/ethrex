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
    /// A fault of the node's own machinery that no block or block access list can
    /// cause: a poisoned lock, a worker thread or channel that went away. Like
    /// [`EvmError::DB`], it says nothing about whether the block being executed is valid.
    ///
    /// Not for LEVM's `InternalError`s other than database failures: those run on state
    /// the block (or its supplied BAL) determines, so a forged BAL can trigger them, an
    /// overflowing credit for one. They stay [`EvmError::Custom`] and reject the block.
    #[error("Internal EVM error: {0}")]
    Internal(String),
    /// The node does not hold the state the execution was asked to start from. Not a
    /// failed read ([`EvmError::DB`]): the store answered, and the state is absent, so
    /// the caller can fetch it (sync) instead of reporting an internal error.
    #[error("State not found: {0}")]
    MissingState(String),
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
            EvmError::DB(_)
            | EvmError::Internal(_)
            | EvmError::InvalidEVM(_)
            | EvmError::MissingState(_) => true,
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
            other => EvmError::Custom(format!("{context}: {other}")),
        }
    }

    /// `err`, raised while building state from a supplied block access list for
    /// `phase` (`tx N`, `system_tx` or `withdrawal`). A database failure stays one;
    /// anything else follows from the BAL's contents, so it rejects the block with
    /// the "BAL validation failed for <phase>" text the EEST exception mappers
    /// resolve to `INVALID_BLOCK_ACCESS_LIST`.
    pub fn from_bal_internal(
        phase: impl std::fmt::Display,
        context: impl std::fmt::Display,
        err: InternalError,
    ) -> Self {
        match err {
            InternalError::Database(db) => EvmError::DB(format!("{context}: {db}")),
            other => EvmError::Custom(format!(
                "BAL validation failed for {phase}: {context}: {other}"
            )),
        }
    }

    /// `vm_error`, raised by a transaction executing on state seeded from a supplied
    /// block access list. As [`EvmError::from_bal_internal`] for internal errors; a
    /// transaction validation error stays one.
    pub fn from_bal_tx_execution(tx_idx: usize, vm_error: VMError) -> Self {
        match vm_error {
            VMError::Internal(err) => {
                Self::from_bal_internal(format_args!("tx {tx_idx}"), "execution", *err)
            }
            other => EvmError::from(other),
        }
    }

    /// `self`, unless `self` proves the block invalid and `replacement` yields an error
    /// that should be reported in its place. A local failure is never replaced: the
    /// replacement comes from a recovery path that ran on state the failure left
    /// incomplete, so its verdict is speculative, and reporting it would turn a fault of
    /// this node into a verdict on the block.
    pub fn unless_replaced_by(self, replacement: impl FnOnce() -> Option<EvmError>) -> Self {
        if self.is_local_failure() {
            return self;
        }
        replacement().unwrap_or(self)
    }
}

impl From<VMError> for EvmError {
    fn from(value: VMError) -> Self {
        match value {
            // A database failure stays one, so it is never taken for a verdict on the block.
            VMError::Internal(err) if matches!(*err, InternalError::Database(_)) => {
                EvmError::from(*err)
            }
            // Other internal errors run on block-determined state: they reject the block.
            internal @ VMError::Internal(_) => EvmError::Custom(internal.to_string()),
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
            other => EvmError::Custom(other.to_string()),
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

        // A broken invariant runs on state the block determines (a forged BAL can
        // overflow a credit), so it rejects the block.
        let broken_invariant = EvmError::from(VMError::from(InternalError::Overflow));
        assert!(
            matches!(broken_invariant, EvmError::Custom(_)),
            "{broken_invariant:?}"
        );
        assert!(!broken_invariant.is_local_failure());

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

    #[test]
    fn bal_derived_failures_reject_the_block_with_the_bal_error_text() {
        let overflow = EvmError::from_bal_tx_execution(1, VMError::from(InternalError::Overflow));
        match &overflow {
            EvmError::Custom(msg) => {
                assert!(msg.starts_with("BAL validation failed for tx 1"), "{msg}")
            }
            other => panic!("expected a BAL validation failure, got {other:?}"),
        }
        assert!(!overflow.is_local_failure());

        let read = EvmError::from_bal_tx_execution(
            1,
            VMError::from(LevmDatabaseError::Custom("read failed".to_string())),
        );
        assert!(matches!(read, EvmError::DB(_)), "{read:?}");

        let invalid_tx = EvmError::from_bal_tx_execution(
            1,
            VMError::from(TxValidationError::InsufficientAccountFunds),
        );
        assert!(
            matches!(invalid_tx, EvmError::Transaction(_)),
            "{invalid_tx:?}"
        );
    }

    #[test]
    fn a_recovery_verdict_never_replaces_a_local_failure() {
        let system_call_failed = || Some(EvmError::SystemContractCallFailed("no code".to_string()));

        let mut ran = false;
        let kept = EvmError::DB("read failed".to_string()).unless_replaced_by(|| {
            ran = true;
            system_call_failed()
        });
        assert!(matches!(kept, EvmError::DB(_)), "{kept:?}");
        assert!(!ran, "the recovery must not run after a local failure");

        let replaced = EvmError::Custom("BAL validation failed for tx 0".to_string())
            .unless_replaced_by(system_call_failed);
        assert!(
            matches!(replaced, EvmError::SystemContractCallFailed(_)),
            "{replaced:?}"
        );

        let unreplaced = EvmError::Custom("BAL validation failed for tx 0".to_string())
            .unless_replaced_by(|| None);
        assert!(matches!(unreplaced, EvmError::Custom(_)), "{unreplaced:?}");
    }
}
