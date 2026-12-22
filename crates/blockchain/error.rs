use ethrex_common::{
    Address, H256, U256,
    types::{BlobsBundleError, BlockHash, FrameValidationError},
};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_storage::error::StoreError;
use ethrex_trie::TrieError;
use ethrex_vm::EvmError;

// Re-export InvalidBlockError from ethrex-common for backwards compatibility
pub use ethrex_common::InvalidBlockError;

#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error("Invalid Block: {0}")]
    InvalidBlock(#[from] InvalidBlockError),
    #[error("Parent block not found")]
    ParentNotFound,
    //TODO: If a block with block_number greater than latest plus one is received
    //maybe we are missing data and should wait for syncing
    #[error("The post-state of the parent-block.")]
    ParentStateNotFound,
    #[error("DB error: {0}")]
    StoreError(#[from] StoreError),
    #[error("Trie error: {0}")]
    TrieError(#[from] TrieError),
    #[error("RLP decode error: {0}")]
    RLPDecodeError(#[from] RLPDecodeError),
    #[error("EVM error: {0}")]
    EvmError(EvmError),
    #[error("Invalid Transaction: {0}")]
    InvalidTransaction(String),
    #[error("Failed to generate witness: {0}")]
    WitnessGeneration(String),
    #[error("{0}")]
    Custom(String),
    #[error("Unknown Payload")]
    UnknownPayload,
}

impl From<EvmError> for ChainError {
    fn from(value: EvmError) -> Self {
        match value {
            EvmError::Transaction(err) => {
                ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(err))
            }
            EvmError::InvalidDepositRequest => ChainError::InvalidBlock(
                InvalidBlockError::InvalidTransaction("Invalid deposit request layout".to_string()),
            ),
            other_errors => ChainError::EvmError(other_errors),
        }
    }
}

impl ChainError {
    /// Whether the error proves the block invalid, as opposed to a failure of this node
    /// (its database, an internal invariant, missing data) that says nothing about the
    /// block. Only an error for which this holds may get a block recorded as bad, its
    /// descendants marked as having an invalid ancestor, or answered as `INVALID`.
    ///
    /// The match is exhaustive on purpose: a new variant has to be classified here
    /// before it compiles.
    pub fn is_invalid_block(&self) -> bool {
        match self {
            ChainError::InvalidBlock(_) | ChainError::InvalidTransaction(_) => true,
            ChainError::EvmError(error) => !error.is_local_failure(),
            ChainError::ParentNotFound
            | ChainError::ParentStateNotFound
            | ChainError::StoreError(_)
            | ChainError::TrieError(_)
            | ChainError::RLPDecodeError(_)
            | ChainError::WitnessGeneration(_)
            | ChainError::Custom(_)
            | ChainError::UnknownPayload => false,
        }
    }
}

#[cfg(feature = "metrics")]
impl ChainError {
    pub fn to_metric(&self) -> &str {
        match self {
            ChainError::InvalidBlock(_) => "invalid_block",
            ChainError::ParentNotFound => "parent_not_found",
            ChainError::ParentStateNotFound => "parent_state_not_found",
            ChainError::StoreError(_) => "store_error",
            ChainError::TrieError(_) => "trie_error",
            ChainError::RLPDecodeError(_) => "rlp_decode_error",
            ChainError::EvmError(_) => "evm_error",
            ChainError::InvalidTransaction(_) => "invalid_transaction",
            ChainError::WitnessGeneration(_) => "witness_generation",
            ChainError::Custom(_) => "custom_error",
            ChainError::UnknownPayload => "unknown_payload",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MempoolError {
    #[error("No block header")]
    NoBlockHeaderError,
    #[error("DB error: {0}")]
    StoreError(#[from] StoreError),
    #[error("BlobsBundle error: {0}")]
    BlobsBundleError(#[from] BlobsBundleError),
    #[error("Transaction max init code size exceeded")]
    TxMaxInitCodeSizeError,
    #[error("Transaction encoded size ({actual} bytes) exceeds the {limit}-byte limit")]
    TxSizeExceeded { actual: usize, limit: usize },
    #[error("Tip cap {actual} wei below the configured minimum of {limit} wei")]
    TipBelowMinimum { actual: u64, limit: u64 },
    #[error(
        "Sender {sender:#x} has {count} queued (future-nonce) transactions (per-account cap {limit}); rejecting new future transaction"
    )]
    MaxQueuedTxsPerAccountExceeded {
        sender: Address,
        count: usize,
        limit: usize,
    },
    #[error("Transaction sender is a contract account (EIP-3607)")]
    SenderIsContract,
    #[error("Transaction gas limit exceeded")]
    TxGasLimitExceededError,
    #[error(
        "Transaction gas limit exceeds maximum. Transaction hash: {0}, transaction gas limit: {1}"
    )]
    TxMaxGasLimitExceededError(H256, u64),
    #[error("Transaction intrinsic gas overflow")]
    TxGasOverflowError,
    #[error("Could not compute transaction intrinsic gas: {0}")]
    IntrinsicGasError(String),
    #[error("Transaction priority fee above gas fee")]
    TxTipAboveFeeCapError,
    #[error("Transaction intrinsic gas cost above gas limit")]
    TxIntrinsicGasCostAboveLimitError,
    #[error("Transaction blob base fee too low")]
    TxBlobBaseFeeTooLowError,
    #[error("Blob transaction submited without blobs bundle")]
    BlobTxNoBlobsBundle,
    #[error("Nonce for account too low")]
    NonceTooLow,
    #[error("Nonce already used")]
    InvalidNonce,
    #[error("Transaction chain id mismatch, expected chain id: {0}")]
    InvalidChainId(u64),
    #[error("Account does not have enough balance to cover the tx cost")]
    NotEnoughBalance,
    #[error("Sender's cumulative pending-tx cost ({required}) exceeds balance ({available})")]
    InsufficientCumulativeBalance { required: U256, available: U256 },
    #[error("Transaction gas fields are invalid")]
    InvalidTxGasvalues,
    #[error("Invalid pooled TxType, expected: {0}")]
    InvalidPooledTxType(u8),
    #[error("Invalid pooled transaction size, differs from expected")]
    InvalidPooledTxSize,
    #[error("Requested pooled transaction was not received")]
    RequestedPooledTxNotFound,
    #[error("Received a duplicate pooled transaction (more txs than requested)")]
    DuplicatePooledTx,
    #[error("Transaction sender is invalid {0}")]
    InvalidTxSender(#[from] ethrex_crypto::CryptoError),
    #[error("Attempted to replace a pooled transaction with an underpriced transaction")]
    UnderpricedReplacement,
    #[error(
        "Attempted to replace a pooled transaction with one of a different category (blob vs. non-blob)"
    )]
    ReplacementTypeMismatch,
    #[error("Frame transactions (EIP-8141) are not supported before the Hegota fork")]
    FrameTxPreFork,
    #[error("Frame transaction expiry deadline has passed")]
    FrameTxExpired,
    #[error("Invalid frame transaction: {0}")]
    InvalidFrameTransaction(String),
    #[error("Invalid frame transaction: the claim of a proof frame does not hold")]
    InvalidFrameProof,
    #[error("Frame transaction is outside the public mempool's structural rules: {0}")]
    FrameTxInvalidPrefixStructure(String),
    #[error("Frame transaction validation prefix declares more execution gas than MAX_VERIFY_GAS")]
    FrameTxVerifyGasBudgetExceeded,
    #[error("Frame transaction nonce {actual} is not the sender's nonce {expected}")]
    FrameTxNonceNotCurrent { expected: u64, actual: u64 },
    #[error("A pending frame transaction from this sender is already in the pool")]
    FrameTxSenderAlreadyPending,
    #[error("Frame transaction validation-prefix simulation failed: {0}")]
    FrameTxValidationFailed(String),
    /// The validation prefix of a frame transaction could not be simulated here, for a
    /// failure of this node that says nothing about the transaction: a failed read of its
    /// store, or state or a header it does not hold ([`EvmError::is_local_failure`]).
    #[error("Frame transaction validation prefix could not be simulated here: {0}")]
    FrameTxValidationUnavailable(EvmError),
    #[error("EIP-7702 transaction has an empty authorization list")]
    EmptyAuthorizationList,
    #[error("EIP-7702 (type-4) transaction is not valid before Prague")]
    Eip7702TxPreFork,
    #[error("Mempool {occupancy_pct}% full; rejecting gapped-nonce tx (nonce gap = {nonce_gap})")]
    GapAdmissionDeniedUnderPressure { occupancy_pct: u8, nonce_gap: u64 },
    #[error("L2-only transaction type is not valid on an L1 node")]
    L2OnlyTransactionType,
    #[error("KZG verification queue is full; try again later")]
    KzgVerificationOverloaded,
    #[error("KZG verification could not run: {0}")]
    KzgVerificationUnavailable(String),
    #[error("The canonical head kept changing while the frame transaction was validated")]
    FrameTxHeadChanged,
}

impl MempoolError {
    /// Whether a blob sidecar could not be verified here, for a reason that says
    /// nothing about the sidecar: the verification queue was full or closed, its
    /// worker could not be spawned or failed, or the KZG library could not allocate.
    /// The peer that delivered it is not at fault, and the delivery does not complete
    /// the request, which is retried.
    pub fn is_local_kzg_failure(&self) -> bool {
        matches!(
            self,
            MempoolError::KzgVerificationOverloaded | MempoolError::KzgVerificationUnavailable(_)
        )
    }

    /// Whether a delivered transaction was refused for a failure of this node that
    /// says nothing about it: a local KZG failure ([`Self::is_local_kzg_failure`]), a
    /// failed read of the node's own store, the fork read before the sidecar is
    /// verified among them, the header of its own head missing from its store, a frame
    /// transaction's validation prefix that could not be simulated here, or a head that
    /// changed each time a frame transaction was validated against it. The peer that
    /// delivered it is not at fault, and the delivery does not complete the request,
    /// which is retried.
    pub fn is_local_failure(&self) -> bool {
        self.is_local_kzg_failure()
            || matches!(
                self,
                MempoolError::StoreError(_)
                    | MempoolError::NoBlockHeaderError
                    | MempoolError::FrameTxValidationUnavailable(_)
                    | MempoolError::FrameTxHeadChanged
            )
    }

    /// Whether this rejection of a frame transaction proves its payload invalid
    /// under the network and fork rules every peer on the network shares
    /// (EIP-8141 §Peer Handling): it fails the static constraints, a malformed
    /// claim among them, it carries another network's chain ID, or the claim of
    /// one of its proof frames does not hold. A peer that supplies such a payload
    /// is disconnected. Every other rejection, a mempool policy, a fork the peers
    /// do not share yet or state such as a stale nonce, too small a balance, a
    /// sender that does not approve or a passed deadline, is never grounds for it.
    pub fn proves_frame_tx_invalid(&self) -> bool {
        matches!(
            self,
            MempoolError::InvalidFrameTransaction(_)
                | MempoolError::InvalidChainId(_)
                | MempoolError::InvalidFrameProof
        )
    }
}

impl From<FrameValidationError> for MempoolError {
    fn from(err: FrameValidationError) -> Self {
        match err {
            FrameValidationError::VerifyGasBudgetExceeded { .. } => {
                MempoolError::FrameTxVerifyGasBudgetExceeded
            }
            other => MempoolError::FrameTxInvalidPrefixStructure(other.to_string()),
        }
    }
}

#[derive(Debug)]
pub enum ForkChoiceElement {
    Head,
    Safe,
    Finalized,
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidForkChoice {
    #[error("DB error: {0}")]
    StoreError(#[from] StoreError),
    #[error("The node has not finished syncing.")]
    Syncing,
    #[error("Head hash value is invalid.")]
    InvalidHeadHash,
    #[error("New head block is already canonical. Skipping update.")]
    NewHeadAlreadyCanonical,
    #[error("A fork choice element ({:?}) was not found, but an ancestor was, so it's not a sync problem.", ._0)]
    ElementNotFound(ForkChoiceElement),
    #[error("Pre merge block can't be a fork choice update.")]
    PreMergeBlock,
    #[error("Safe, finalized and head blocks are not in the correct order.")]
    Unordered,
    #[error("The following blocks are not connected between each other: {:?}, {:?}", ._0, ._1)]
    Disconnected(ForkChoiceElement, ForkChoiceElement),
    #[error("Requested head is an invalid block.")]
    InvalidHead,
    #[error("Previously rejected block.")]
    InvalidAncestor(BlockHash),
    #[error("Cannot find link between Head and the canonical chain")]
    UnlinkedHead,
    #[error("Reorg depth {reorg_depth} exceeds the client's limit of {limit}")]
    TooDeepReorg { reorg_depth: u64, limit: u64 },

    // TODO(#5564): handle arbitrary reorgs
    #[error("State root of the new head is not reachable from the database")]
    StateNotReachable,
    /// The bodies of these side-chain blocks, whose headers are stored, are needed to
    /// replay the branch and are missing: data to fetch, not a reason to reject it.
    #[error("Bodies of {} side-chain blocks to replay are missing", ._0.len())]
    MissingBodies(Vec<H256>),
    /// A deep reorg was put off for a moment (an execution-witness request was still
    /// executing a block) and nothing was changed: retry, no data is missing.
    #[error("The deep reorg was deferred; retry the update")]
    ReorgDeferred,
    /// The head is stored, its link to the canonical chain has reachable state, but this
    /// node has no record of executing the head and could not execute it now. Main took
    /// the reachable root as proof enough and answered VALID. Answered SYNCING without
    /// starting a sync, which main would not have started either.
    #[error("The head was not executed here and cannot be executed now")]
    UnexecutedHead,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transaction refused because the node's store does not hold the header of its own
    /// head is refused for a failure of the node: a local failure, proving nothing about
    /// the transaction.
    #[test]
    fn a_missing_head_header_is_a_local_failure() {
        assert!(MempoolError::NoBlockHeaderError.is_local_failure());
        assert!(!MempoolError::NoBlockHeaderError.proves_frame_tx_invalid());
    }

    /// A frame transaction refused because the head changed under each of its validations is
    /// as good as one not validated yet: a local failure, proving nothing about it.
    #[test]
    fn a_head_that_kept_changing_is_a_local_failure() {
        assert!(MempoolError::FrameTxHeadChanged.is_local_failure());
        assert!(!MempoolError::FrameTxHeadChanged.proves_frame_tx_invalid());
    }

    #[test]
    fn only_protocol_violations_prove_a_block_invalid() {
        let local = [
            ChainError::from(EvmError::DB("read failed".to_string())),
            ChainError::from(EvmError::Internal("lock poisoned".to_string())),
            ChainError::StoreError(StoreError::Custom("read failed".to_string())),
            ChainError::ParentStateNotFound,
            ChainError::Custom("execution thread panicked".to_string()),
        ];
        for error in local {
            assert!(!error.is_invalid_block(), "{error:?}");
        }
        let invalid = [
            ChainError::from(EvmError::Transaction("nonce too low".to_string())),
            ChainError::from(EvmError::Custom("BAL validation failed".to_string())),
            ChainError::from(EvmError::SystemContractCallFailed(String::new())),
            ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch),
        ];
        for error in invalid {
            assert!(error.is_invalid_block(), "{error:?}");
        }
    }
}
