//! Stateless block validation utilities.
//!
//! This module provides pure validation functions that can be used without
//! storage dependencies, making them suitable for use in zkVM guest programs.

use crate::constants::{GAS_PER_BLOB, MAX_RLP_BLOCK_SIZE, POST_OSAKA_GAS_LIMIT_CAP};
use crate::errors::InvalidBlockError;
use crate::types::block_access_list::BlockAccessList;
use crate::types::requests::{EncodedRequests, Requests, compute_requests_hash};
use crate::types::{
    Block, BlockBody, BlockHeader, ChainConfig, EIP4844Transaction, Receipt, Transaction,
    Withdrawal, compute_receipts_root_and_logs_bloom, validate_block_header,
    validate_cancun_header_fields, validate_prague_header_fields,
    validate_pre_cancun_header_fields,
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rlp::error::RLPDecodeError;
use std::sync::Arc;

/// Checked equivalent of `ethrex_rlp::encode::list_length`, returning `None` on overflow.
#[inline]
const fn checked_rlp_list_length(payload_len: usize) -> Option<usize> {
    if payload_len < 56 {
        payload_len.checked_add(1)
    } else {
        let be_len = (payload_len.ilog2() / 8 + 1) as usize;
        match payload_len.checked_add(be_len) {
            Some(sum) => sum.checked_add(1),
            None => None,
        }
    }
}

#[inline]
fn decoded_transaction_rlp_length(raw: &[u8], tx: &Transaction) -> usize {
    match tx {
        Transaction::LegacyTransaction(_) => {
            debug_assert_eq!(RLPEncode::length(tx), raw.len());
            raw.len()
        }
        Transaction::EIP2930Transaction(_)
        | Transaction::EIP1559Transaction(_)
        | Transaction::EIP4844Transaction(_)
        | Transaction::EIP7702Transaction(_) => {
            let len = ethrex_rlp::encode::bytes_length(raw.len(), 0x80);
            debug_assert_eq!(RLPEncode::length(tx), len);
            len
        }
        _ => RLPEncode::length(tx),
    }
}

/// A decoded [`Transaction`] paired with its exact canonical RLP byte length, bound at decode
/// time so callers cannot pair an arbitrary byte length with a different transaction.
#[derive(Debug, Clone)]
pub struct DecodedTransactionRlp {
    tx: Transaction,
    rlp_len: usize,
}

impl DecodedTransactionRlp {
    /// Decodes a transaction from canonical bytes via [`Transaction::decode_canonical_seeded`]
    /// and binds its exact RLP length in O(1) for standard L1 transaction types.
    #[inline]
    pub fn decode_canonical_seeded(
        raw: &[u8],
        crypto: &dyn Crypto,
    ) -> Result<Self, RLPDecodeError> {
        let tx = Transaction::decode_canonical_seeded(raw, crypto)?;
        let rlp_len = decoded_transaction_rlp_length(raw, &tx);
        Ok(Self { tx, rlp_len })
    }

    /// Batch variant of [`Self::decode_canonical_seeded`] that decodes every transaction in
    /// `raws`, binds each exact canonical RLP length, and hashes BOTH transaction hashes and
    /// ordered-trie leaf hashes in a single Keccak-block-bucketed SIMD pass.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_canonical_chunk_with_ordered_leaves(
        trie_indices: &[usize],
        raws: &[&[u8]],
        trie: &ethrex_trie::OrderedTrie,
        crypto: &dyn Crypto,
        leaf_buf: &mut Vec<u8>,
        tx_scratch: &mut Vec<Result<Transaction, RLPDecodeError>>,
        out: &mut Vec<Result<Self, RLPDecodeError>>,
        leaf_out: &mut [ethrex_trie::NodeHash],
    ) {
        Transaction::decode_canonical_chunk_with_ordered_leaves(
            trie_indices,
            raws,
            trie,
            crypto,
            leaf_buf,
            tx_scratch,
            leaf_out,
        );
        out.clear();
        out.reserve(raws.len());
        for (&raw, res) in raws.iter().zip(tx_scratch.drain(..)) {
            out.push(res.map(|tx| {
                let rlp_len = decoded_transaction_rlp_length(raw, &tx);
                Self { tx, rlp_len }
            }));
        }
    }

    #[inline]
    pub fn tx(&self) -> &Transaction {
        &self.tx
    }

    #[inline]
    pub fn into_tx(self) -> Transaction {
        self.tx
    }
}

/// Ordered collection of decoded transactions whose summed RLP payload byte length is
/// accumulated exclusively from [`DecodedTransactionRlp`] items.
#[derive(Debug, Clone)]
pub struct VerifiedTxRlpVec {
    transactions: Vec<Transaction>,
    rlp_payload_len: Option<usize>,
}

impl Default for VerifiedTxRlpVec {
    #[inline]
    fn default() -> Self {
        Self::with_capacity(0)
    }
}

impl VerifiedTxRlpVec {
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            transactions: Vec::with_capacity(capacity),
            rlp_payload_len: Some(0),
        }
    }

    #[inline]
    pub fn push(&mut self, decoded: DecodedTransactionRlp) {
        self.rlp_payload_len = self
            .rlp_payload_len
            .and_then(|acc| acc.checked_add(decoded.rlp_len));
        self.transactions.push(decoded.tx);
    }

    #[inline]
    pub fn into_transactions(self) -> Vec<Transaction> {
        self.transactions
    }
}

/// Precomputed RLP byte size state bound to a [`SizedBlock`], distinguishing an arithmetic
/// overflow (`Overflow`, guaranteed `> MAX_RLP_BLOCK_SIZE`) from an uncomputed fallback
/// (`Uncomputed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundRlpSize {
    Uncomputed,
    Exact(usize),
    Overflow,
}

/// An immutable [`Arc<Block>`] paired at construction with its exact RLP byte length (when
/// computed from verified canonical transaction lengths without overflow).
///
/// Because both the block and its length are private and immutable, callers cannot pair a
/// mismatched length with a different block.
#[derive(Debug, Clone)]
pub struct SizedBlock {
    block: Arc<Block>,
    rlp_size: BoundRlpSize,
}

impl SizedBlock {
    /// Constructs a [`SizedBlock`] from decoded parts, binding the O(1) Osaka RLP block length
    /// computed from `txs` to the resulting immutable `Arc<Block>`.
    pub fn from_decoded_parts(
        header: BlockHeader,
        txs: VerifiedTxRlpVec,
        ommers: Vec<BlockHeader>,
        withdrawals: Option<Vec<Withdrawal>>,
    ) -> Self {
        let txs_payload_len = txs.rlp_payload_len;
        let block = Block::new(
            header,
            BlockBody {
                transactions: txs.transactions,
                ommers,
                withdrawals,
            },
        );
        let rlp_size = match txs_payload_len
            .and_then(|len| block_rlp_size_from_txs_payload_len(&block, len))
        {
            Some(len) => BoundRlpSize::Exact(len),
            None => BoundRlpSize::Overflow,
        };
        Self {
            block: Arc::new(block),
            rlp_size,
        }
    }

    /// Wraps an existing `Arc<Block>` without a precomputed RLP size; Osaka validation falls back
    /// to computing `block.length()` directly.
    #[inline]
    pub fn from_arc(block: Arc<Block>) -> Self {
        Self {
            block,
            rlp_size: BoundRlpSize::Uncomputed,
        }
    }

    /// Wraps an owned [`Block`] without a precomputed RLP size.
    #[inline]
    pub fn new(block: Block) -> Self {
        Self::from_arc(Arc::new(block))
    }

    #[inline]
    pub fn block(&self) -> &Arc<Block> {
        &self.block
    }

    #[inline]
    pub fn into_block(self) -> Arc<Block> {
        self.block
    }

    #[inline]
    pub fn rlp_size(&self) -> Option<usize> {
        match self.rlp_size {
            BoundRlpSize::Exact(len) => Some(len),
            BoundRlpSize::Uncomputed | BoundRlpSize::Overflow => None,
        }
    }
}

impl std::ops::Deref for SizedBlock {
    type Target = Block;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.block
    }
}

/// Computes the exact RLP-encoded byte length of `block` in O(1) (w.r.t. transactions) given the
/// precomputed sum of `tx.length()` over `block.body.transactions`.
///
/// Matches `<Block as RLPEncode>::length` bit-for-bit across all transaction types, ommers, and
/// optional withdrawals, using checked arithmetic at every prefix and payload addition.
#[inline]
fn block_rlp_size_from_txs_payload_len(block: &Block, txs_rlp_payload_len: usize) -> Option<usize> {
    let txs_len = if block.body.transactions.is_empty() {
        1
    } else {
        checked_rlp_list_length(txs_rlp_payload_len)?
    };
    let mut payload_len = block
        .header
        .length()
        .checked_add(txs_len)?
        .checked_add(block.body.ommers.length())?;
    if let Some(withdrawals) = &block.body.withdrawals {
        payload_len = payload_len.checked_add(withdrawals.length())?;
    }
    checked_rlp_list_length(payload_len)
}

/// Performs pre-execution validation of the block's header values in reference to the parent_header.
/// Verifies that blob gas fields in the header are correct in reference to the block's body.
/// If a block passes this check, execution will still fail with execute_block when a transaction runs out of gas.
///
/// # WARNING
///
/// This doesn't validate that the transactions or withdrawals root of the header matches the body
/// contents, since we assume the caller already did it. And, in any case, that wouldn't invalidate the block header.
///
/// To validate it, use [`ethrex_common::types::validate_block_body`]
pub fn validate_block_pre_execution(
    block: &Block,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
    elasticity_multiplier: u64,
) -> Result<(), InvalidBlockError> {
    validate_block_pre_execution_inner(
        block,
        parent_header,
        chain_config,
        elasticity_multiplier,
        BoundRlpSize::Uncomputed,
    )
}

/// Like [`validate_block_pre_execution`], using the immutable RLP byte length bound to `sized`
/// (when available) to avoid serially re-walking all transactions in `block.length()` on Core 0
/// for Osaka's `MAX_RLP_BLOCK_SIZE` check.
pub fn validate_sized_block_pre_execution(
    sized: &SizedBlock,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
    elasticity_multiplier: u64,
) -> Result<(), InvalidBlockError> {
    validate_block_pre_execution_inner(
        sized.block(),
        parent_header,
        chain_config,
        elasticity_multiplier,
        sized.rlp_size,
    )
}

fn validate_block_pre_execution_inner(
    block: &Block,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
    elasticity_multiplier: u64,
    precomputed_rlp_size: BoundRlpSize,
) -> Result<(), InvalidBlockError> {
    // Verify initial header validity against parent
    validate_block_header(
        &block.header,
        parent_header,
        chain_config,
        elasticity_multiplier,
    )?;

    // EIP-4895: a Shanghai+ header commits to withdrawals, an earlier one does not. The
    // engine API's payload versions enforce this for payloads, but a block can also reach
    // execution without one (a body synced from peers, a forkchoice replay, an execution
    // witness request), and the body check accepts an absent root with an absent list.
    match (
        chain_config.is_shanghai_activated(block.header.timestamp),
        block.header.withdrawals_root.is_some(),
    ) {
        (true, false) => {
            return Err(crate::types::InvalidBlockHeaderError::WithdrawalsRootNotPresent.into());
        }
        (false, true) => {
            return Err(crate::types::InvalidBlockHeaderError::WithdrawalsRootPresent.into());
        }
        _ => {}
    }

    if chain_config.is_osaka_activated(block.header.timestamp) {
        let block_rlp_size = match precomputed_rlp_size {
            BoundRlpSize::Exact(size) => {
                debug_assert_eq!(
                    size,
                    block.length(),
                    "precomputed block RLP size must match Block::length()"
                );
                size
            }
            BoundRlpSize::Overflow => {
                return Err(InvalidBlockError::MaximumRlpSizeExceeded(
                    MAX_RLP_BLOCK_SIZE,
                    u64::MAX,
                ));
            }
            BoundRlpSize::Uncomputed => block.length(),
        };
        if block_rlp_size > MAX_RLP_BLOCK_SIZE as usize {
            return Err(InvalidBlockError::MaximumRlpSizeExceeded(
                MAX_RLP_BLOCK_SIZE,
                block_rlp_size as u64,
            ));
        }
    }
    if chain_config.is_prague_activated(block.header.timestamp) {
        validate_prague_header_fields(&block.header, parent_header, chain_config)?;
        verify_blob_gas_usage(block, chain_config)?;
        if chain_config.is_osaka_activated(block.header.timestamp)
            && !chain_config.is_amsterdam_activated(block.header.timestamp)
        {
            verify_transaction_max_gas_limit(block)?;
        }
    } else if chain_config.is_cancun_activated(block.header.timestamp) {
        validate_cancun_header_fields(&block.header, parent_header, chain_config)?;
        verify_blob_gas_usage(block, chain_config)?;
    } else {
        validate_pre_cancun_header_fields(&block.header)?;
    }

    // A transaction's chain id is bound into its signature (EIP-155 / the typed-tx
    // `chain_id` field), so the recovered sender is only valid for that chain. Reject any
    // transaction whose chain id does not match this chain: other clients (geth's signer)
    // reject it at block validation, so accepting one would split consensus. Legacy
    // pre-EIP-155 transactions carry no chain id (`None`) and are left untouched.
    //
    // Privileged (L2) transactions are exempt: their sender comes from an unsigned `from`
    // field, so chain id is not a signature-binding scalar for them, and on L2 it may name
    // a different source chain (cross-chain deposits). On L1 they are rejected outright as
    // an unsupported transaction type, so this exemption opens no L1 gap. The other L2-only
    // type, `FeeTokenTransaction` (0x7d), is signature-recovered and therefore stays
    // checked — on L2 it carries the L2 chain id; on L1 it is rejected as unsupported.
    for tx in &block.body.transactions {
        if matches!(tx, Transaction::PrivilegedL2Transaction(_)) {
            continue;
        }
        if let Some(tx_chain_id) = tx.chain_id()
            && tx_chain_id != chain_config.chain_id
        {
            return Err(InvalidBlockError::InvalidTransactionChainId {
                have: tx_chain_id,
                want: chain_config.chain_id,
            });
        }
    }

    Ok(())
}

/// Validates that the block gas used matches the block header.
/// For Amsterdam+ (EIP-7778), block_gas_used is PRE-REFUND and differs from
/// receipt cumulative_gas_used which is POST-REFUND.
pub fn validate_gas_used(
    block_gas_used: u64,
    block_header: &BlockHeader,
) -> Result<(), InvalidBlockError> {
    if block_gas_used != block_header.gas_used {
        return Err(InvalidBlockError::GasUsedMismatch(
            block_gas_used,
            block_header.gas_used,
        ));
    }
    Ok(())
}

/// Validates both the receipts root and the header `logs_bloom` against the executed
/// receipts in a single pass.
///
/// The receipts root commits to each receipt's per-receipt bloom, but *not* to the
/// header's aggregate `logs_bloom` field — so the aggregate must be checked separately
/// or a block with a correct receipts root but an arbitrary bloom would be accepted,
/// diverging from geth/reth. Both checks need each receipt's bloom, so computing them
/// together hashes it only once (it is cycle-counted in the zkVM guest).
pub fn validate_receipts_root_and_logs_bloom(
    block_header: &BlockHeader,
    receipts: &[Receipt],
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockError> {
    let (receipts_root, logs_bloom) = compute_receipts_root_and_logs_bloom(receipts, crypto);

    if receipts_root != block_header.receipts_root {
        return Err(InvalidBlockError::ReceiptsRootMismatch);
    }
    if logs_bloom != block_header.logs_bloom {
        return Err(InvalidBlockError::LogsBloomMismatch);
    }
    Ok(())
}

/// Validates that the requests hash matches the block header (Prague+).
pub fn validate_requests_hash(
    header: &BlockHeader,
    chain_config: &ChainConfig,
    requests: &[Requests],
) -> Result<(), InvalidBlockError> {
    if !chain_config.is_prague_activated(header.timestamp) {
        return Ok(());
    }

    let encoded_requests: Vec<EncodedRequests> = requests.iter().map(|r| r.encode()).collect();
    let computed_requests_hash = compute_requests_hash(&encoded_requests);
    let valid = header
        .requests_hash
        .map(|requests_hash| requests_hash == computed_requests_hash)
        .unwrap_or(false);

    if !valid {
        return Err(InvalidBlockError::RequestsHashMismatch);
    }

    Ok(())
}

/// Validates a block access list a peer supplied for a block, before anything uses it: it
/// must be canonically ordered, carry no oversized code, and match the header's commitment.
///
/// The commitment alone is not enough: it is computed over a re-sorted encoding, so it
/// accepts any permutation of the canonical list, and the parallel executor seeds each
/// transaction's starting state by binary search over the list's entries, which assumes
/// the canonical order. The engine API runs the same checks on the lists it is handed.
pub fn validate_supplied_block_access_list(
    bal: &crate::types::block_access_list::BlockAccessList,
    commitment: Option<crate::H256>,
    crypto: &dyn Crypto,
) -> Result<(), String> {
    bal.validate_ordering()?;
    validate_bal_code_sizes(bal, crate::constants::AMSTERDAM_MAX_CODE_SIZE)
        .map_err(|err| err.to_string())?;
    if !bal.matches_commitment(commitment, crypto) {
        return Err("block access list does not match the header's commitment".to_string());
    }
    Ok(())
}

/// Validates that the burned fees match the block header (LStar+, EIP-8079).
///
/// Whether the field may be present at all for the block's fork is checked before
/// execution by the header validators; here the value the block commits to is compared
/// with the one execution computed, as the receipts root and requests hash are.
pub fn validate_burned_fees(
    header: &BlockHeader,
    chain_config: &ChainConfig,
    computed_burned_fees: Option<u64>,
) -> Result<(), InvalidBlockError> {
    if !chain_config.is_lstar_activated(header.timestamp) {
        return Ok(());
    }
    if header.burned_fees != computed_burned_fees {
        return Err(InvalidBlockError::BurnedFeesMismatch);
    }
    Ok(())
}

/// Helper to validate that all indices in an iterator are within bounds.
fn validate_bal_indices(
    indices: impl Iterator<Item = u32>,
    max_valid_index: u32,
) -> Result<(), InvalidBlockError> {
    for index in indices {
        if index > max_valid_index {
            return Err(InvalidBlockError::BlockAccessListIndexOutOfBounds {
                index,
                max: max_valid_index,
            });
        }
    }
    Ok(())
}

/// Validates that all indices in the header BAL are within valid bounds (Amsterdam+).
/// This is a subset of the full hash check — used in the parallel execution path
/// where we have the header BAL but do not build a new BAL during execution.
/// Per EIP-7928: valid indices are 0 (pre-exec) through len(transactions)+1 (post-exec).
pub fn validate_header_bal_indices(
    bal: &crate::types::block_access_list::BlockAccessList,
    transaction_count: usize,
) -> Result<(), InvalidBlockError> {
    let max_valid_index = u32::try_from(transaction_count + 1).unwrap_or(u32::MAX);

    for account in bal.accounts() {
        validate_bal_indices(
            account
                .storage_changes
                .iter()
                .flat_map(|slot| slot.slot_changes.iter().map(|c| c.block_access_index)),
            max_valid_index,
        )?;
        validate_bal_indices(
            account.balance_changes.iter().map(|c| c.block_access_index),
            max_valid_index,
        )?;
        validate_bal_indices(
            account.nonce_changes.iter().map(|c| c.block_access_index),
            max_valid_index,
        )?;
        validate_bal_indices(
            account.code_changes.iter().map(|c| c.block_access_index),
            max_valid_index,
        )?;
    }
    Ok(())
}

/// Validates that no code change in the BAL is larger than `max_code_size`, the fork's
/// maximum deployed bytecode size.
///
/// Code can only be deployed within that limit, so a larger code change cannot appear in
/// the BAL of a valid block. This is structural, like [`validate_header_bal_indices`], so
/// it runs before the BAL is used to seed execution rather than after.
pub fn validate_bal_code_sizes(
    bal: &BlockAccessList,
    max_code_size: u64,
) -> Result<(), InvalidBlockError> {
    for account in bal.accounts() {
        for change in &account.code_changes {
            let size = change.new_code.len();
            if u64::try_from(size).map_or(true, |size| size > max_code_size) {
                return Err(InvalidBlockError::BlockAccessListCodeTooLarge {
                    address: account.address,
                    size,
                    max: max_code_size,
                });
            }
        }
    }
    Ok(())
}

/// The most items (addresses plus unique storage keys) `header`'s block access list may
/// hold: `gas_limit / BAL_ITEM_COST` per EIP-7928, plus `BAL_SYSTEM_ITEMS` from the fork
/// that activates EIP-8483, whose system calls add items that pay no block gas.
pub fn max_bal_items(header: &BlockHeader, chain_config: &ChainConfig) -> u64 {
    use crate::constants::{BAL_ITEM_COST, BAL_SYSTEM_ITEMS};
    use crate::types::Fork;

    let paid_items = header.gas_limit / BAL_ITEM_COST;
    // The same fork gate as the EIP-8483 dequeue system calls.
    if chain_config.fork(header.timestamp) >= Fork::Hegota {
        paid_items.saturating_add(BAL_SYSTEM_ITEMS)
    } else {
        paid_items
    }
}

/// Validates that the block access list hash matches the block header (Amsterdam+).
/// Also validates that all BlockAccessIndex values are within valid bounds per EIP-7928,
/// and that the BAL size does not exceed [`max_bal_items`].
pub fn validate_block_access_list_hash(
    header: &BlockHeader,
    chain_config: &ChainConfig,
    computed_bal: &crate::types::block_access_list::BlockAccessList,
    transaction_count: usize,
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockError> {
    // BAL validation only applies to Amsterdam+ forks
    if !chain_config.is_amsterdam_activated(header.timestamp) {
        return Ok(());
    }

    // Per EIP-7928: "Invalidate block if access list...contains indices exceeding len(transactions) + 1"
    // Index semantics: 0=pre-exec, 1..n=tx indices, n+1=post-exec (withdrawals)
    let max_valid_index = u32::try_from(transaction_count + 1).unwrap_or(u32::MAX);

    // Validate all indices and compute item count in a single pass over the BAL.
    let mut bal_items: u64 = 0;
    for account in computed_bal.accounts() {
        bal_items += 1; // address
        bal_items += account.storage_reads.len() as u64;
        bal_items += account.storage_changes.len() as u64;

        // Check storage_changes indices
        validate_bal_indices(
            account
                .storage_changes
                .iter()
                .flat_map(|slot| slot.slot_changes.iter().map(|c| c.block_access_index)),
            max_valid_index,
        )?;

        // Check balance_changes indices
        validate_bal_indices(
            account.balance_changes.iter().map(|c| c.block_access_index),
            max_valid_index,
        )?;

        // Check nonce_changes indices
        validate_bal_indices(
            account.nonce_changes.iter().map(|c| c.block_access_index),
            max_valid_index,
        )?;

        // Check code_changes indices
        validate_bal_indices(
            account.code_changes.iter().map(|c| c.block_access_index),
            max_valid_index,
        )?;
    }

    // EIP-7928 size cap, with EIP-8483's allowance for system call items.
    let max_items = max_bal_items(header, chain_config);
    if bal_items > max_items {
        return Err(InvalidBlockError::BlockAccessListSizeExceeded {
            items: bal_items,
            max_items,
        });
    }

    let computed_hash = computed_bal.compute_hash(crypto);
    let valid = header
        .block_access_list_hash
        .map(|expected_hash| expected_hash == computed_hash)
        .unwrap_or(false);

    if !valid {
        return Err(InvalidBlockError::BlockAccessListHashMismatch);
    }

    Ok(())
}

/// Validates that the block access list does not exceed the maximum allowed size (Amsterdam+).
/// Per EIP-7928, with EIP-8483's allowance: bal_items <= [`max_bal_items`].
///
/// Prefer using [`validate_block_access_list_hash`] when both hash and size validation are needed,
/// as it performs both checks in a single pass over the BAL.
pub fn validate_block_access_list_size(
    header: &BlockHeader,
    chain_config: &ChainConfig,
    computed_bal: &crate::types::block_access_list::BlockAccessList,
) -> Result<(), InvalidBlockError> {
    if !chain_config.is_amsterdam_activated(header.timestamp) {
        return Ok(());
    }

    let bal_items = computed_bal.item_count();
    let max_items = max_bal_items(header, chain_config);

    if bal_items > max_items {
        return Err(InvalidBlockError::BlockAccessListSizeExceeded {
            items: bal_items,
            max_items,
        });
    }

    Ok(())
}

/// Perform validations over the block's blob gas usage.
/// Must be called only if the block has cancun activated.
pub fn verify_blob_gas_usage(block: &Block, config: &ChainConfig) -> Result<(), InvalidBlockError> {
    let mut blob_gas_used = 0_u64;
    let mut blobs_in_block = 0_u64;
    let max_blob_number_per_block = u64::from(
        config
            .get_fork_blob_schedule(block.header.timestamp)
            .map(|schedule| schedule.max)
            .ok_or(InvalidBlockError::InvalidBlockFork)?,
    );
    let max_blob_gas_per_block = max_blob_number_per_block
        .checked_mul(u64::from(GAS_PER_BLOB))
        .ok_or(InvalidBlockError::ExceededMaxBlobGasPerBlock)?;

    for transaction in block.body.transactions.iter() {
        let tx_blobs = match transaction {
            crate::types::Transaction::EIP4844Transaction(tx) => tx.blob_versioned_hashes.len(),
            crate::types::Transaction::FrameTransaction(tx) => tx.blob_versioned_hashes.len(),
            _ => continue,
        };
        let tx_blobs_u64 = u64::try_from(tx_blobs)
            .map_err(|_| InvalidBlockError::ExceededMaxBlobNumberPerBlock)?;
        let tx_blob_gas = tx_blobs_u64
            .checked_mul(u64::from(GAS_PER_BLOB))
            .ok_or(InvalidBlockError::ExceededMaxBlobGasPerBlock)?;
        blob_gas_used = blob_gas_used
            .checked_add(tx_blob_gas)
            .ok_or(InvalidBlockError::ExceededMaxBlobGasPerBlock)?;
        blobs_in_block = blobs_in_block
            .checked_add(tx_blobs_u64)
            .ok_or(InvalidBlockError::ExceededMaxBlobNumberPerBlock)?;
    }
    if blob_gas_used > max_blob_gas_per_block {
        return Err(InvalidBlockError::ExceededMaxBlobGasPerBlock);
    }
    if blobs_in_block > max_blob_number_per_block {
        return Err(InvalidBlockError::ExceededMaxBlobNumberPerBlock);
    }
    if block
        .header
        .blob_gas_used
        .is_some_and(|header_blob_gas_used| header_blob_gas_used != blob_gas_used)
    {
        return Err(InvalidBlockError::BlobGasUsedMismatch);
    }
    Ok(())
}

/// Perform validations over the block's gas usage.
/// Must be called only if the block has osaka activated
/// as specified in https://eips.ethereum.org/EIPS/eip-7825
fn verify_transaction_max_gas_limit(block: &Block) -> Result<(), InvalidBlockError> {
    for transaction in block.body.transactions.iter() {
        if transaction.gas_limit() > POST_OSAKA_GAS_LIMIT_CAP {
            return Err(InvalidBlockError::InvalidTransaction(format!(
                "Transaction gas limit exceeds maximum. Transaction hash: {}, transaction gas limit: {}",
                transaction.hash(&NativeCrypto),
                transaction.gas_limit()
            )));
        }
    }
    Ok(())
}

/// Calculates the blob gas required by a transaction.
pub fn get_total_blob_gas(tx: &EIP4844Transaction) -> u32 {
    u32::try_from(tx.blob_versioned_hashes.len())
        .unwrap_or(u32::MAX)
        .saturating_mul(GAS_PER_BLOB)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::H256;
    use crate::types::{Block, BlockBody, BlockHeader, ChainConfig, Transaction};

    /// EIP-1559: a block has a base fee from the one that activates London on, and an earlier
    /// one does not, whatever its parent has. The block that activates London, by the chain
    /// config's `london_block`, has the initial base fee and twice its parent's gas limit, also
    /// on a parent with a base fee, as on a custom genesis that sets one.
    #[test]
    fn base_fee_follows_the_london_block() {
        use crate::types::{INITIAL_BASE_FEE, InvalidBlockHeaderError, calculate_base_fee_per_gas};
        let parent = |base_fee_per_gas| BlockHeader {
            ommers_hash: *crate::constants::DEFAULT_OMMERS_HASH,
            gas_limit: 30_000_000,
            base_fee_per_gas,
            ..Default::default()
        };
        let block = |parent: &BlockHeader, gas_limit, base_fee_per_gas| Block {
            header: BlockHeader {
                parent_hash: parent.hash(),
                ommers_hash: *crate::constants::DEFAULT_OMMERS_HASH,
                number: 1,
                timestamp: 12,
                gas_limit,
                base_fee_per_gas,
                ..Default::default()
            },
            body: BlockBody::default(),
        };
        let validate = |block: &Block, parent: &BlockHeader, london_block| {
            let config = ChainConfig {
                london_block,
                ..Default::default()
            };
            validate_block_pre_execution(block, parent, &config, 2)
        };
        let has_error = |result, error: InvalidBlockHeaderError| {
            matches!(
                result,
                Err(InvalidBlockError::InvalidHeader(found))
                    if found.to_string() == error.to_string()
            )
        };

        for parent_base_fee in [None, Some(7), Some(INITIAL_BASE_FEE)] {
            let parent = parent(parent_base_fee);
            let first_london = block(&parent, 60_000_000, Some(INITIAL_BASE_FEE));
            let before_london = block(&parent, 30_000_000, None);
            let case = format!("parent base fee {parent_base_fee:?}");
            validate(&first_london, &parent, Some(1)).expect(&case);
            for london_block in [Some(0), Some(1)] {
                assert!(
                    has_error(
                        validate(&before_london, &parent, london_block),
                        InvalidBlockHeaderError::BaseFeePerGasNotPresent
                    ),
                    "{case}"
                );
            }
            for london_block in [None, Some(2)] {
                validate(&before_london, &parent, london_block).expect(&case);
                assert!(
                    has_error(
                        validate(&first_london, &parent, london_block),
                        InvalidBlockHeaderError::BaseFeePerGasPresent
                    ),
                    "{case}"
                );
            }
            // After the block that activates London, the base fee follows the parent's.
            match parent_base_fee {
                Some(parent_base_fee) => {
                    let base_fee =
                        calculate_base_fee_per_gas(30_000_000, 30_000_000, 0, parent_base_fee, 2);
                    let later = block(&parent, 30_000_000, base_fee);
                    validate(&later, &parent, Some(0)).expect(&case);
                    assert!(
                        has_error(
                            validate(&later, &parent, Some(1)),
                            InvalidBlockHeaderError::GasLimitTooFarFromParent
                        ),
                        "{case}"
                    );
                    assert!(
                        has_error(
                            validate(&first_london, &parent, Some(0)),
                            InvalidBlockHeaderError::GasLimitTooFarFromParent
                        ),
                        "{case}"
                    );
                }
                None => assert!(
                    has_error(
                        validate(&first_london, &parent, Some(0)),
                        InvalidBlockHeaderError::BaseFeePerGasIncorrect
                    ),
                    "{case}"
                ),
            }
        }
    }

    /// Minimal cancun-active ChainConfig: only cancun_time set (= 0), default
    /// blob schedule (max = 6 blobs per block).
    fn cancun_config() -> ChainConfig {
        ChainConfig {
            cancun_time: Some(0),
            ..Default::default()
        }
    }

    /// Build a minimal Block with the given transactions and blob_gas_used header
    /// value. timestamp = 1 so cancun_time = 0 is active.
    fn make_block(transactions: Vec<Transaction>, blob_gas_used: u64) -> Block {
        Block {
            header: BlockHeader {
                timestamp: 1,
                gas_limit: 30_000_000,
                blob_gas_used: Some(blob_gas_used),
                excess_blob_gas: Some(0),
                ..Default::default()
            },
            body: BlockBody {
                transactions,
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
        }
    }

    // --- EIP-4844 blob gas accounting (regression guard) ---

    #[test]
    fn eip4844_blob_gas_counts_correctly() {
        let config = cancun_config();
        let tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            blob_versioned_hashes: vec![H256::zero(), H256::zero()],
            ..Default::default()
        });
        let block = make_block(vec![tx], 2 * GAS_PER_BLOB as u64);
        assert!(verify_blob_gas_usage(&block, &config).is_ok());
    }

    #[test]
    fn eip4844_blob_gas_mismatch_fails() {
        let config = cancun_config();
        let tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            blob_versioned_hashes: vec![H256::zero(), H256::zero()],
            ..Default::default()
        });
        // Header claims 0 but actual is 2 * GAS_PER_BLOB
        let block = make_block(vec![tx], 0);
        assert!(matches!(
            verify_blob_gas_usage(&block, &config),
            Err(InvalidBlockError::BlobGasUsedMismatch)
        ));
    }

    #[test]
    fn osaka_fast_rlp_size_matches_block_length_across_all_tx_types_and_withdrawals() {
        use crate::types::{
            AuthorizationTuple, EIP1559Transaction, EIP2930Transaction, EIP7702Transaction,
            LegacyTransaction, TxKind, Withdrawal,
        };
        use crate::{Address, U256};
        use bytes::Bytes;

        let legacy = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 1,
            gas_price: U256::from(20_000_000_000u64),
            gas: 21_000,
            to: TxKind::Call(Address::repeat_byte(0x11)),
            value: U256::from(12345),
            data: Bytes::from(vec![0xaa; 17]),
            v: U256::from(37),
            r: U256::from(1),
            s: U256::from(2),
            ..Default::default()
        });
        let eip2930 = Transaction::EIP2930Transaction(EIP2930Transaction {
            chain_id: 1,
            nonce: 2,
            gas_price: U256::from(25_000_000_000u64),
            gas_limit: 50_000,
            to: TxKind::Call(Address::repeat_byte(0x22)),
            value: U256::from(99),
            data: Bytes::from(vec![0xbb; 64]),
            access_list: vec![(Address::repeat_byte(0x33), vec![H256::repeat_byte(0x44)])],
            signature_y_parity: U256::from(1),
            signature_r: U256::from(3),
            signature_s: U256::from(4),
            ..Default::default()
        });
        let eip1559 = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 3,
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            max_fee_per_gas: U256::from(30_000_000_000u64),
            gas_limit: 100_000,
            to: TxKind::Create,
            value: U256::zero(),
            data: Bytes::from(vec![0xcc; 300]),
            access_list: vec![(Address::repeat_byte(0x34), vec![H256::repeat_byte(0x45)])],
            signature_y_parity: U256::zero(),
            signature_r: U256::from(5),
            signature_s: U256::from(6),
            ..Default::default()
        });
        let eip4844 = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id: 1,
            nonce: 4,
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            max_fee_per_gas: U256::from(30_000_000_000u64),
            gas: 150_000,
            to: Address::repeat_byte(0x55),
            value: U256::from(1),
            data: Bytes::from(vec![0xdd; 1024]),
            max_fee_per_blob_gas: U256::from(10),
            blob_versioned_hashes: vec![H256::repeat_byte(0x01), H256::repeat_byte(0x02)],
            signature_y_parity: U256::from(1),
            signature_r: U256::from(7),
            signature_s: U256::from(8),
            ..Default::default()
        });
        let eip7702 = Transaction::EIP7702Transaction(EIP7702Transaction {
            chain_id: 1,
            nonce: 5,
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            max_fee_per_gas: U256::from(30_000_000_000u64),
            gas_limit: 200_000,
            to: Address::repeat_byte(0x66),
            value: U256::zero(),
            data: Bytes::from(vec![0xee; 55]),
            authorization_list: vec![AuthorizationTuple {
                chain_id: U256::from(1),
                address: Address::repeat_byte(0x77),
                nonce: 0,
                y_parity: U256::zero(),
                r_signature: U256::from(9),
                s_signature: U256::from(10),
            }],
            signature_y_parity: U256::zero(),
            signature_r: U256::from(11),
            signature_s: U256::from(12),
            ..Default::default()
        });

        let withdrawals_cases = [
            None,
            Some(vec![]),
            Some(vec![
                Withdrawal {
                    index: 1,
                    validator_index: 42,
                    address: Address::repeat_byte(0x88),
                    amount: 1_000_000,
                },
                Withdrawal {
                    index: 2,
                    validator_index: 43,
                    address: Address::repeat_byte(0x99),
                    amount: 2_000_000,
                },
            ]),
        ];
        let tx_sets = [
            vec![],
            vec![legacy.clone()],
            vec![legacy, eip2930, eip1559, eip4844, eip7702],
        ];
        for txs in tx_sets {
            for withdrawals in &withdrawals_cases {
                let block = Block {
                    header: BlockHeader {
                        number: 1,
                        timestamp: 12,
                        gas_limit: 30_000_000,
                        base_fee_per_gas: Some(1_000_000_000),
                        withdrawals_root: withdrawals.as_ref().map(|_| H256::repeat_byte(0xab)),
                        blob_gas_used: Some(0),
                        excess_blob_gas: Some(0),
                        parent_beacon_block_root: Some(H256::repeat_byte(0xcd)),
                        requests_hash: Some(H256::repeat_byte(0xef)),
                        ..Default::default()
                    },
                    body: BlockBody {
                        transactions: txs.clone(),
                        ommers: vec![],
                        withdrawals: withdrawals.clone(),
                    },
                };
                // Simulate computing each tx's RLP length from its canonical bytes (as payload_pool does).
                let txs_payload_len: usize = block
                    .body
                    .transactions
                    .iter()
                    .map(|tx| {
                        let canonical = tx.encode_canonical_to_vec();
                        match tx {
                            Transaction::LegacyTransaction(_) => canonical.len(),
                            _ => ethrex_rlp::encode::bytes_length(canonical.len(), 0x80),
                        }
                    })
                    .sum();
                let fast_len = block_rlp_size_from_txs_payload_len(&block, txs_payload_len)
                    .expect("no overflow");
                assert_eq!(fast_len, block.length());
            }
        }
    }

    #[test]
    fn osaka_precomputed_rlp_size_enforces_max_rlp_block_size() {
        let parent = BlockHeader {
            number: 0,
            timestamp: 10,
            gas_limit: 30_000_000,
            gas_used: 15_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            ommers_hash: *crate::constants::DEFAULT_OMMERS_HASH,
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            ..Default::default()
        };
        let oversized_tx = Transaction::EIP1559Transaction(crate::types::EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 1.into(),
            max_fee_per_gas: 1_000_000_000.into(),
            gas_limit: 100_000,
            data: bytes::Bytes::from(vec![0xaa; MAX_RLP_BLOCK_SIZE as usize + 1024]),
            ..Default::default()
        });
        let block = Block {
            header: BlockHeader {
                parent_hash: parent.hash(),
                ommers_hash: *crate::constants::DEFAULT_OMMERS_HASH,
                number: 1,
                timestamp: 22,
                gas_limit: 30_000_000,
                base_fee_per_gas: Some(1_000_000_000),
                withdrawals_root: Some(H256::zero()),
                blob_gas_used: Some(0),
                excess_blob_gas: Some(0),
                parent_beacon_block_root: Some(H256::zero()),
                requests_hash: Some(H256::zero()),
                ..Default::default()
            },
            body: BlockBody {
                transactions: vec![oversized_tx],
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
        };
        let config = ChainConfig {
            chain_id: 1,
            london_block: Some(0),
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            osaka_time: Some(0),
            ..Default::default()
        };
        let mut verified_txs = VerifiedTxRlpVec::with_capacity(1);
        let raw = block.body.transactions[0].encode_canonical_to_vec();
        verified_txs
            .push(DecodedTransactionRlp::decode_canonical_seeded(&raw, &NativeCrypto).unwrap());
        let sized = SizedBlock::from_decoded_parts(
            block.header.clone(),
            verified_txs,
            vec![],
            Some(vec![]),
        );
        let fast_len = sized.rlp_size().unwrap();
        assert_eq!(fast_len, block.length());
        assert!(fast_len > MAX_RLP_BLOCK_SIZE as usize);
        let err = validate_sized_block_pre_execution(&sized, &parent, &config, 2).unwrap_err();
        assert!(matches!(
            err,
            InvalidBlockError::MaximumRlpSizeExceeded(limit, actual)
                if limit == MAX_RLP_BLOCK_SIZE && actual == fast_len as u64
        ));

        // Checked list-length prefix arithmetic must return `None` near `usize::MAX` (never wrap
        // or panic) at both inner tx list and outer block list levels.
        assert_eq!(checked_rlp_list_length(usize::MAX), None);
        assert_eq!(checked_rlp_list_length(usize::MAX - 4), None);
        assert_eq!(
            block_rlp_size_from_txs_payload_len(&block, usize::MAX - 2),
            None
        );
        // Inner tx list succeeds, outer block list prefix hits exact boundary (Some(usize::MAX))
        // and 1 byte higher overflows -> must return `None` without wrapping or panicking.
        // Compute prefix sizes from `usize::BITS` so this boundary holds on both 32-bit and
        // 64-bit targets.
        let long_prefix_len = 1 + (usize::BITS / 8) as usize;
        let overhead = long_prefix_len
            + block.body.ommers.length()
            + block.body.withdrawals.as_ref().map_or(0, RLPEncode::length)
            + long_prefix_len;
        let exact_max_inner = usize::MAX - block.header.length() - overhead;
        assert_eq!(
            block_rlp_size_from_txs_payload_len(&block, exact_max_inner),
            Some(usize::MAX)
        );
        assert_eq!(
            block_rlp_size_from_txs_payload_len(&block, exact_max_inner + 1),
            None
        );
    }

    /// The blob gas of a body is counted in 64 bits: 32_768 blobs, in one transaction or over
    /// several of either blob-carrying type, are 2^32 blob gas, which 32 bits hold as 0.
    #[test]
    fn blob_gas_past_32_bits_is_over_the_limit() {
        let config = cancun_config();
        let blob_tx = |blobs| {
            Transaction::EIP4844Transaction(EIP4844Transaction {
                blob_versioned_hashes: vec![H256::zero(); blobs],
                ..Default::default()
            })
        };
        let frame_tx = |blobs| {
            Transaction::FrameTransaction(crate::types::FrameTransaction {
                blob_versioned_hashes: vec![H256::zero(); blobs],
                ..Default::default()
            })
        };
        for transactions in [
            vec![blob_tx(32_768)],
            vec![frame_tx(32_768)],
            vec![blob_tx(16_384), blob_tx(16_384)],
            vec![frame_tx(16_384), blob_tx(16_384)],
            vec![blob_tx(32_768), blob_tx(1)],
        ] {
            assert!(matches!(
                verify_blob_gas_usage(&make_block(transactions, 0), &config),
                Err(InvalidBlockError::ExceededMaxBlobGasPerBlock)
            ));
        }
        let Transaction::EIP4844Transaction(tx) = blob_tx(32_768) else {
            unreachable!()
        };
        assert_eq!(get_total_blob_gas(&tx), u32::MAX);

        // The most blobs a block can have, 6, and one more.
        let gas = |blobs| blobs * u64::from(GAS_PER_BLOB);
        let most = make_block(vec![frame_tx(3), blob_tx(3)], gas(6));
        assert!(verify_blob_gas_usage(&most, &config).is_ok());
        let over = make_block(vec![frame_tx(3), blob_tx(3), frame_tx(1)], gas(7));
        assert!(matches!(
            verify_blob_gas_usage(&over, &config),
            Err(InvalidBlockError::ExceededMaxBlobGasPerBlock)
        ));
    }

    /// A block access list of exactly `items` items: one account with two storage changes
    /// and three storage reads (six items), then bare addresses.
    fn bal_with_items(items: u64) -> BlockAccessList {
        use crate::types::block_access_list::{AccountChanges, SlotChange, StorageChange};

        let change = |slot: u64| {
            SlotChange::with_changes(
                crate::U256::from(slot),
                vec![StorageChange::new(0, crate::U256::from(slot))],
            )
        };
        let mut accounts = vec![
            AccountChanges::new(crate::Address::from_low_u64_be(1))
                .with_storage_changes(vec![change(1), change(2)])
                .with_storage_reads((3u64..=5).map(crate::U256::from).collect()),
        ];
        let mut count = 6;
        while count < items {
            count += 1;
            accounts.push(AccountChanges::new(crate::Address::from_low_u64_be(count)));
        }
        let bal = BlockAccessList::from_accounts(accounts);
        assert_eq!(bal.item_count(), items);
        bal
    }

    fn bal_config(hegota_time: Option<u64>, lstar_time: Option<u64>) -> ChainConfig {
        ChainConfig {
            amsterdam_time: Some(0),
            hegota_time,
            lstar_time,
            ..Default::default()
        }
    }

    /// EIP-8483 adds `BAL_SYSTEM_ITEMS` to the EIP-7928 cap from Hegota on, and LStar,
    /// which keeps Hegota's system calls, keeps the allowance.
    #[test]
    fn max_bal_items_adds_the_system_items_allowance_from_hegota_on() {
        use crate::constants::{BAL_ITEM_COST, BAL_SYSTEM_ITEMS};

        let header = BlockHeader {
            gas_limit: 60_000,
            ..Default::default()
        };
        assert_eq!(60_000 / BAL_ITEM_COST + BAL_SYSTEM_ITEMS, 12_030);
        assert_eq!(max_bal_items(&header, &bal_config(None, None)), 30);
        assert_eq!(max_bal_items(&header, &bal_config(Some(0), None)), 12_030);
        assert_eq!(max_bal_items(&header, &bal_config(Some(1), None)), 30);
        assert_eq!(max_bal_items(&header, &bal_config(None, Some(0))), 12_030);
    }

    /// At 60,000 gas a Hegota block access list may hold 12,030 items and an Amsterdam one
    /// 30. The hash and the size validators agree at both sides of both caps.
    #[test]
    fn both_bal_validators_apply_the_hegota_item_cap() {
        let amsterdam = bal_config(None, None);
        let hegota = bal_config(Some(0), None);
        for (config, items, max_items) in [
            (&hegota, 12_030, None),
            (&hegota, 12_031, Some(12_030)),
            (&amsterdam, 12_030, Some(30)),
            (&amsterdam, 30, None),
            (&amsterdam, 31, Some(30)),
        ] {
            let bal = bal_with_items(items);
            let header = BlockHeader {
                gas_limit: 60_000,
                block_access_list_hash: Some(bal.compute_hash(&NativeCrypto)),
                ..Default::default()
            };
            let results = [
                validate_block_access_list_size(&header, config, &bal),
                validate_block_access_list_hash(&header, config, &bal, 0, &NativeCrypto),
            ];
            for result in results {
                match max_items {
                    None => assert!(result.is_ok(), "{items} items: {result:?}"),
                    Some(max) => assert!(
                        matches!(
                            result,
                            Err(InvalidBlockError::BlockAccessListSizeExceeded {
                                items: got,
                                max_items,
                            }) if got == items && max_items == max
                        ),
                        "{items} items: {result:?}"
                    ),
                }
            }
        }
    }
}
