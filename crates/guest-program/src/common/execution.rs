use std::sync::Arc;

use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::block_execution_witness::{ExecutionWitness, GuestProgramState};
use ethrex_common::types::{Block, Receipt, validate_block_body};
use ethrex_common::{
    H256, U256, validate_block_access_list_hash, validate_block_pre_execution, validate_gas_used,
    validate_receipts_root_and_logs_bloom, validate_requests_hash,
};
use ethrex_crypto::Crypto;
use ethrex_vm::{Evm, GuestProgramStateWrapper, VmDatabase};

use crate::common::ExecutionError;
use crate::report_cycles;

/// Result of executing a batch of blocks.
pub struct BatchExecutionResult {
    /// Receipts for each block (outer vec) and each transaction (inner vec).
    pub receipts: Vec<Vec<Receipt>>,
    /// Initial state trie root hash.
    pub initial_state_hash: H256,
    /// Final state trie root hash.
    pub final_state_hash: H256,
    /// Hash of the last block in the batch.
    pub last_block_hash: H256,
    /// Number of non-privileged transactions in the batch.
    pub non_privileged_count: U256,
    /// Chain ID from the execution witness.
    pub chain_id: u64,
    /// Per-block recomputed burned fees (EIP-8079, LStar+). `None` for pre-LStar forks.
    /// One entry per block in the same order as `receipts`.
    pub burned_fees: Vec<Option<u64>>,
    /// Per-block recomputed Block Access List (EIP-7928, Amsterdam+). `None` for pre-Amsterdam.
    /// One entry per block in the same order as `receipts`.
    pub bals: Vec<Option<BlockAccessList>>,
}

/// Execute a batch of blocks using the provided VM factory.
///
/// This is the core execution logic shared by both L1 and L2 programs.
/// The VM factory closure allows L1 and L2 to create their respective VM types
/// without coupling this code to either.
///
/// # Arguments
/// * `blocks` - The blocks to execute
/// * `execution_witness` - Database containing all data necessary to execute
/// * `elasticity_multiplier` - Value used to calculate base fee
/// * `vm_factory` - Closure that creates an EVM instance for a given block index
pub fn execute_blocks<F>(
    blocks: &[Block],
    execution_witness: ExecutionWitness,
    elasticity_multiplier: u64,
    vm_factory: F,
    crypto: Arc<dyn Crypto + Send + Sync>,
) -> Result<BatchExecutionResult, ExecutionError>
where
    F: Fn(&GuestProgramStateWrapper, usize) -> Result<Evm, ExecutionError>,
{
    let chain_id = execution_witness.chain_config.chain_id;

    let ethrex_guest_program_state: GuestProgramState =
        report_cycles("ethrex_guest_program_state_initialization", || {
            GuestProgramState::from_witness(execution_witness, crypto.as_ref())
                .map_err(ExecutionError::GuestProgramState)
        })?;

    let mut wrapped_db = GuestProgramStateWrapper::new(ethrex_guest_program_state, crypto.clone());

    let chain_config = wrapped_db.get_chain_config().map_err(|_| {
        ExecutionError::Internal("No chain config in execution witness".to_string())
    })?;

    // Hashing is expensive in zkVMs - initialize block header hashes once
    report_cycles("initialize_block_header_hashes", || {
        wrapped_db.initialize_block_header_hashes(blocks)
    })?;

    // Validate execution witness' block hashes (fail closed on any error such as
    // `NoncontiguousBlockHeaders` or `NoBlockHeaders` so an adversarial prover cannot
    // skip header-chain verification by supplying a non-contiguous header list).
    report_cycles("get_first_invalid_block_hash", || {
        if let Some(invalid_block_header) = wrapped_db
            .get_first_invalid_block_hash()
            .map_err(ExecutionError::GuestProgramState)?
        {
            return Err(ExecutionError::InvalidBlockHash(invalid_block_header));
        }
        Ok(())
    })?;

    // Validate initial state
    let parent_block_header = wrapped_db
        .get_block_parent_header(
            blocks
                .first()
                .ok_or(ExecutionError::EmptyBatch)?
                .header
                .number,
        )
        .map_err(ExecutionError::GuestProgramState)?;

    let initial_state_hash = report_cycles("state_trie_root", || {
        wrapped_db
            .state_trie_root()
            .map_err(ExecutionError::GuestProgramState)
    })?;

    if initial_state_hash != parent_block_header.state_root {
        return Err(ExecutionError::InvalidInitialStateTrie);
    }

    // Execute blocks
    let mut parent_block_header = &parent_block_header;
    let mut acc_receipts = Vec::new();
    let mut acc_burned_fees: Vec<Option<u64>> = Vec::new();
    let mut acc_bals: Vec<Option<BlockAccessList>> = Vec::new();
    let mut non_privileged_count: usize = 0;

    for (i, block) in blocks.iter().enumerate() {
        // Validate that the block header and body match (transactions root, withdrawals root)
        report_cycles("validate_block_body", || {
            validate_block_body(&block.header, &block.body, crypto.as_ref())
                .map_err(ExecutionError::BlockBodyValidation)
        })?;

        // Validate the block header pre-execution
        report_cycles("validate_block_pre_execution", || {
            validate_block_pre_execution(
                block,
                parent_block_header,
                &chain_config,
                elasticity_multiplier,
            )
            .map_err(ExecutionError::BlockValidation)
        })?;

        // Create VM using the provided factory
        let mut vm = report_cycles("setup_evm", || vm_factory(&wrapped_db, i))?;

        // Execute block
        let (result, bal) = report_cycles("execute_block", || {
            vm.execute_block(block).map_err(ExecutionError::Evm)
        })?;

        let receipts = result.receipts;
        let block_gas_used = result.block_gas_used;
        let block_burned_fees = result.burned_fees;

        let account_updates = report_cycles("get_state_transitions", || {
            vm.get_state_transitions().map_err(ExecutionError::Evm)
        })?;

        // Apply state transitions to the db (needed for both next block execution
        // and final state validation via state_trie_root())
        report_cycles("apply_account_updates", || {
            wrapped_db
                .apply_account_updates(&account_updates)
                .map_err(ExecutionError::GuestProgramState)
        })?;

        // The state root of the last block is validated below, once.
        if i + 1 < blocks.len() {
            let state_root = report_cycles("get_intermediate_state_root", || {
                wrapped_db
                    .state_trie_root()
                    .map_err(ExecutionError::GuestProgramState)
            })?;
            if state_root != block.header.state_root {
                return Err(ExecutionError::InvalidIntermediateStateTrie(
                    block.header.number,
                ));
            }
        }

        // Count non-privileged transactions
        non_privileged_count += block
            .body
            .transactions
            .iter()
            .filter(|tx| !tx.is_privileged())
            .count();

        // Validate gas and receipts
        report_cycles("validate_gas_and_receipts", || {
            validate_gas_used(block_gas_used, &block.header).map_err(ExecutionError::GasValidation)
        })?;

        report_cycles("validate_receipts_root_and_logs_bloom", || {
            validate_receipts_root_and_logs_bloom(&block.header, &receipts, crypto.as_ref())
                .map_err(ExecutionError::ReceiptsRootValidation)
        })?;

        report_cycles("validate_requests_hash", || {
            validate_requests_hash(&block.header, &chain_config, &result.requests)
                .map_err(ExecutionError::RequestsRootValidation)
        })?;

        if let Some(bal) = &bal {
            report_cycles("validate_block_access_list_hash", || {
                validate_block_access_list_hash(
                    &block.header,
                    &chain_config,
                    bal,
                    block.body.transactions.len(),
                    crypto.as_ref(),
                )
                .map_err(ExecutionError::BlockValidation)
            })?;
        }

        acc_receipts.push(receipts);
        acc_burned_fees.push(block_burned_fees);
        acc_bals.push(bal);
        parent_block_header = &block.header;
    }

    // Validate final state
    let last_block = blocks.last().ok_or(ExecutionError::EmptyBatch)?;

    let final_state_hash = report_cycles("get_final_state_root", || {
        wrapped_db
            .state_trie_root()
            .map_err(ExecutionError::GuestProgramState)
    })?;

    if final_state_hash != last_block.header.state_root {
        return Err(ExecutionError::InvalidFinalStateTrie);
    }

    let last_block_hash = last_block.header.compute_block_hash(crypto.as_ref());

    Ok(BatchExecutionResult {
        receipts: acc_receipts,
        initial_state_hash,
        final_state_hash,
        last_block_hash,
        non_privileged_count: non_privileged_count.into(),
        chain_id,
        burned_fees: acc_burned_fees,
        bals: acc_bals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::NativeCrypto;
    use ethrex_common::Address;
    use ethrex_common::constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH};
    use ethrex_common::types::{
        BlockBody, BlockHeader, ChainConfig, Genesis, GenesisAccount, Withdrawal,
        compute_withdrawals_root,
    };
    use ethrex_rlp::encode::RLPEncode;

    const RECIPIENT: Address = Address::repeat_byte(0xbe);

    /// The root of a state where `RECIPIENT` has this balance and there is nobody else.
    fn state_root(gwei: u64) -> H256 {
        let account = GenesisAccount {
            code: Default::default(),
            storage: Default::default(),
            balance: U256::from(gwei) * 1_000_000_000,
            nonce: 0,
        };
        let genesis = Genesis {
            alloc: [(RECIPIENT, account)].into(),
            ..Default::default()
        };
        genesis.compute_state_root()
    }

    /// The header of the genesis block, with nobody in the state, and three blocks after it that
    /// give 1 gwei to `RECIPIENT` each.
    fn chain() -> (BlockHeader, Vec<Block>) {
        let genesis = BlockHeader {
            ommers_hash: *DEFAULT_OMMERS_HASH,
            state_root: *EMPTY_TRIE_HASH,
            transactions_root: *EMPTY_TRIE_HASH,
            receipts_root: *EMPTY_TRIE_HASH,
            withdrawals_root: Some(*EMPTY_TRIE_HASH),
            gas_limit: 30_000_000,
            // The lowest one that blocks without gas don't change.
            base_fee_per_gas: Some(7),
            ..Default::default()
        };
        let mut blocks: Vec<Block> = (1..=3)
            .map(|number| {
                let withdrawals = vec![Withdrawal {
                    index: number,
                    validator_index: 0,
                    address: RECIPIENT,
                    amount: 1,
                }];
                let header = BlockHeader {
                    number,
                    timestamp: number,
                    state_root: state_root(number),
                    withdrawals_root: Some(compute_withdrawals_root(&withdrawals, &NativeCrypto)),
                    ..genesis.clone()
                };
                let body = BlockBody {
                    withdrawals: Some(withdrawals),
                    ..Default::default()
                };
                Block::new(header, body)
            })
            .collect();
        link(&genesis, &mut blocks);
        (genesis, blocks)
    }

    /// Makes `blocks` a chain after `parent`, whatever their headers have.
    fn link(parent: &BlockHeader, blocks: &mut [Block]) {
        let mut parent_hash = parent.compute_block_hash(&NativeCrypto);
        for block in blocks {
            block.header.parent_hash = parent_hash;
            parent_hash = block.header.compute_block_hash(&NativeCrypto);
        }
    }

    fn execute(
        blocks: &[Block],
        witness_headers: &[&BlockHeader],
    ) -> Result<BatchExecutionResult, ExecutionError> {
        let witness = ExecutionWitness {
            block_headers_bytes: witness_headers.iter().map(|h| h.encode_to_vec()).collect(),
            first_block_number: 1,
            chain_config: ChainConfig {
                homestead_block: Some(0),
                eip150_block: Some(0),
                eip155_block: Some(0),
                eip158_block: Some(0),
                byzantium_block: Some(0),
                constantinople_block: Some(0),
                petersburg_block: Some(0),
                istanbul_block: Some(0),
                berlin_block: Some(0),
                london_block: Some(0),
                terminal_total_difficulty: Some(0.into()),
                terminal_total_difficulty_passed: true,
                shanghai_time: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        execute_blocks(
            blocks,
            witness,
            2,
            |db, _| Ok(Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto))),
            Arc::new(NativeCrypto),
        )
    }

    #[test]
    fn a_batch_has_the_state_root_and_the_hash_of_its_last_block() {
        let (genesis, blocks) = chain();
        let headers: Vec<_> = blocks.iter().map(|block| &block.header).collect();
        // The witness has the headers of the batch too if `BLOCKHASH` needs them.
        for witness_headers in [vec![&genesis], vec![&genesis, headers[0], headers[1]]] {
            let result = execute(&blocks, &witness_headers).expect("it is valid");
            assert_eq!(result.initial_state_hash, genesis.state_root);
            assert_eq!(result.final_state_hash, state_root(3));
            assert_eq!(
                result.last_block_hash,
                headers[2].compute_block_hash(&NativeCrypto)
            );
        }
    }

    /// The headers after the wrong one go on from it, and the last one has the right state root.
    #[test]
    fn a_block_with_a_wrong_state_root_is_refused_wherever_it_is() {
        for wrong in 0..3 {
            let (genesis, mut blocks) = chain();
            blocks[wrong].header.state_root = H256::repeat_byte(1);
            link(&genesis, &mut blocks);

            let error = execute(&blocks, &[&genesis]).err().expect("it is invalid");

            match error {
                ExecutionError::InvalidIntermediateStateTrie(number) => {
                    assert_eq!(number, blocks[wrong].header.number);
                    assert!(wrong < 2);
                }
                ExecutionError::InvalidFinalStateTrie => assert_eq!(wrong, 2),
                error => panic!("block {wrong}: {error:?}"),
            }
        }
    }

    /// It links to the block before, and nothing links to it.
    #[test]
    fn a_witness_header_that_is_not_the_one_of_its_block_is_refused() {
        let (genesis, blocks) = chain();
        for forged in 0..2 {
            let forged = BlockHeader {
                state_root: H256::repeat_byte(1),
                ..blocks[forged].header.clone()
            };
            let mut headers = vec![&genesis, &blocks[0].header];
            headers.truncate(usize::try_from(forged.number).unwrap());
            headers.push(&forged);

            let error = execute(&blocks, &headers).err().expect("it is invalid");

            let expected = format!("another header for block {}", forged.number);
            assert!(error.to_string().contains(&expected), "{error:?}");
        }
    }

    /// Regression guard: `execute_blocks` must propagate `NoncontiguousBlockHeaders` from
    /// `get_first_invalid_block_hash()` instead of swallowing `Err(...)` and executing with
    /// unverified ancestor headers for `BLOCKHASH`.
    #[test]
    fn execute_blocks_rejects_noncontiguous_witness_headers() {
        let forged_h0 = BlockHeader {
            number: 0,
            state_root: *EMPTY_TRIE_HASH,
            extra_data: bytes::Bytes::from_static(b"forged-0"),
            ..Default::default()
        };
        let parent_h2 = BlockHeader {
            number: 2,
            state_root: *EMPTY_TRIE_HASH,
            ..Default::default()
        };
        let block3 = Block::new(
            BlockHeader {
                number: 3,
                parent_hash: parent_h2.compute_block_hash(&NativeCrypto),
                ..Default::default()
            },
            BlockBody::default(),
        );
        let witness = ExecutionWitness {
            codes: vec![],
            block_headers_bytes: vec![forged_h0.encode_to_vec(), parent_h2.encode_to_vec()],
            first_block_number: 3,
            chain_config: ChainConfig::default(),
            state_trie_root: None,
            storage_trie_roots: Default::default(),
        };
        let err = execute_blocks(
            &[block3],
            witness,
            2,
            |db, _| Ok(Evm::new_for_l1(db.clone(), Arc::new(NativeCrypto))),
            Arc::new(NativeCrypto),
        )
        .err()
        .expect("noncontiguous witness block_headers MUST fail closed");
        assert!(
            matches!(
                err,
                ExecutionError::GuestProgramState(
                    ethrex_common::types::block_execution_witness::GuestProgramStateError::NoncontiguousBlockHeaders
                )
            ),
            "expected NoncontiguousBlockHeaders, got {err:?}"
        );
    }
}
