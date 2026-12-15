//! The stages of stateless validation, in the order the spec runs its checks
//! (`stateless.py:verify_stateless_new_payload`, `execution_engine/new_payload.py`,
//! `fork.py:execute_block`), each with a stable name, so a fixture's expected exception can be
//! mapped to the stage that must reject it.
//!
//! A false input reports the stage whose check failed it, a true input the last stage. A
//! storage trie decoded at its first read during execution reports [`Stage::TrieDecode`].

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// Schema id and SSZ (`stateless_guest.py:deserialize_stateless_input`): the sentinel.
    Decode,
    /// Witness headers: each decodes, they are contiguous, the list is not empty
    /// (`stateless.py:validate_headers`).
    Headers,
    /// No payload transaction is empty (`new_payload.py:execute_new_payload_request`).
    EmptyTransaction,
    /// The header rebuilt from the payload hashes to its `block_hash`
    /// (`new_payload.py:is_valid_block_hash`).
    BlockHash,
    /// Every transaction decodes and the blob hashes equal the request's versioned hashes
    /// (`new_payload.py:is_valid_versioned_hashes`).
    VersionedHashes,
    /// The block's RLP fits `MAX_RLP_BLOCK_SIZE` (`fork.py:execute_block`).
    BlockSize,
    /// Every check of `fork.py:validate_header` but the last.
    HeaderValidation,
    /// The last check of `validate_header`: the payload's parent hash is the hash of the last
    /// witness header.
    ParentHash,
    /// The state trie's root node is in the witness.
    StateRootLookup,
    /// A decoded trie holds a malformed node.
    TrieDecode,
    /// System calls, transactions, withdrawals and requests (`fork.py:apply_body`).
    Execution,
    /// The post-state root from the block diff (`witness_state.py:compute_state_root`).
    PostStateRoot,
    /// The comparisons that end `fork.py:execute_block`, in its order.
    GasUsed,
    TransactionsRoot,
    StateRoot,
    ReceiptsRoot,
    Bloom,
    WithdrawalsRoot,
    BlobGasUsed,
    RequestsHash,
    Bal,
}

impl Stage {
    pub const ALL: [Stage; 21] = [
        Stage::Decode,
        Stage::Headers,
        Stage::EmptyTransaction,
        Stage::BlockHash,
        Stage::VersionedHashes,
        Stage::BlockSize,
        Stage::HeaderValidation,
        Stage::ParentHash,
        Stage::StateRootLookup,
        Stage::TrieDecode,
        Stage::Execution,
        Stage::PostStateRoot,
        Stage::GasUsed,
        Stage::TransactionsRoot,
        Stage::StateRoot,
        Stage::ReceiptsRoot,
        Stage::Bloom,
        Stage::WithdrawalsRoot,
        Stage::BlobGasUsed,
        Stage::RequestsHash,
        Stage::Bal,
    ];

    /// The stage's stable name.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Decode => "decode",
            Stage::Headers => "headers",
            Stage::EmptyTransaction => "empty-transaction",
            Stage::BlockHash => "block-hash",
            Stage::VersionedHashes => "versioned-hashes",
            Stage::BlockSize => "block-size",
            Stage::HeaderValidation => "header-validation",
            Stage::ParentHash => "parent-hash",
            Stage::StateRootLookup => "state-root-lookup",
            Stage::TrieDecode => "trie-decode",
            Stage::Execution => "execution",
            Stage::PostStateRoot => "post-state-root",
            Stage::GasUsed => "gas-used",
            Stage::TransactionsRoot => "transactions-root",
            Stage::StateRoot => "state-root",
            Stage::ReceiptsRoot => "receipts-root",
            Stage::Bloom => "bloom",
            Stage::WithdrawalsRoot => "withdrawals-root",
            Stage::BlobGasUsed => "blob-gas-used",
            Stage::RequestsHash => "requests-hash",
            Stage::Bal => "bal",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_are_listed_in_order_with_distinct_names() {
        for pair in Stage::ALL.windows(2) {
            assert!(pair[0] < pair[1], "{:?} {:?}", pair[0], pair[1]);
        }
        let mut names: Vec<&str> = Stage::ALL.iter().map(|stage| stage.name()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), Stage::ALL.len());
        assert_eq!(Stage::ALL.first(), Some(&Stage::Decode));
        assert_eq!(Stage::ALL.last(), Some(&Stage::Bal));
    }
}
