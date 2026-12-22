use std::path::PathBuf;

use ethrex_blockchain::error::ChainError;
use ethrex_levm::errors::VMError;
use ethrex_vm::EvmError;

use crate::modules::types::TransactionExpectedException;

#[derive(Debug)]
pub enum RunnerError {
    FailedToGetAccountsUpdates(String),
    VMError(VMError),
    EIP7702ShouldNotBeCreateType,
    FailedToGetIndexValue(String),
    /// Wraps an I/O or serde error encountered while parsing a fixture.
    /// Holds the offending path and the underlying error message.
    ParseFixture {
        path: PathBuf,
        source: String,
    },
    /// The test expects its transaction to be refused for one of `expected`, and it was
    /// refused for `got`, or not at all when that is `None`.
    UnexpectedOutcome {
        expected: Vec<TransactionExpectedException>,
        got: Option<VMError>,
    },
    /// The signed `txbytes` do not have the fault the test expects, one of `expected`.
    TxBytesWithoutFault {
        expected: Vec<TransactionExpectedException>,
    },
    /// The block built for a test does not execute, so it has no header.
    BlockExecution(EvmError),
    /// The import of the block built for a test failed on something other than the fault the
    /// test expects of its transaction, or on anything when it expects none.
    BlockImport(ChainError),
    /// The import accepted a block holding a transaction the test expects to be refused.
    InvalidBlockImported {
        expected: Vec<TransactionExpectedException>,
    },
    /// Some of the test cases of a bulk run failed.
    FailedCases {
        failed: usize,
        total: usize,
    },
    Custom(String),
}
