use crate::{cache::Cache, cli::ProofType};
#[cfg(not(feature = "l2"))]
use ethrex_common::types::{Block, block_execution_witness::ExecutionWitness, stateless_ssz};
#[cfg(feature = "l2")]
use ethrex_common::types::{ELASTICITY_MULTIPLIER, fee_config::FeeConfig};
use ethrex_common::{
    H256, NativeCrypto,
    types::{
        AccountUpdate, Receipt,
        block_execution_witness::{GuestProgramState, decode_witness_headers},
    },
};
use ethrex_guest_program::input::ProgramInput;
#[cfg(not(feature = "l2"))]
use ethrex_guest_program::l1::{decode_stateless_input, validate_blocks_statelessly};
#[cfg(not(feature = "l2"))]
use ethrex_l2::sequencer::native_rollup::l1_advancer::build_ssz_stateless_input_with_requests;
use ethrex_levm::{db::gen_db::GeneralizedDatabase, vm::VMType};
#[cfg(feature = "risc0")]
use ethrex_prover::Risc0Backend;
#[cfg(feature = "sp1")]
use ethrex_prover::Sp1Backend;
#[cfg(feature = "zisk")]
use ethrex_prover::ZiskBackend;
use ethrex_prover::{BackendType, ExecBackend, ProverBackend};
use ethrex_vm::{DynVmDatabase, Evm, GuestProgramStateWrapper, backends::levm::LEVM};
use eyre::Context;
#[cfg(not(feature = "l2"))]
use libssz::SszEncode;
#[cfg(not(feature = "l2"))]
use std::time::Instant;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Duration,
};

pub async fn exec(backend: BackendType, cache: Cache) -> eyre::Result<Duration> {
    #[cfg(not(feature = "l2"))]
    if matches!(backend, BackendType::Exec) {
        return exec_natively(cache);
    }
    #[cfg(feature = "l2")]
    let input = get_l2_input(cache)?;
    #[cfg(not(feature = "l2"))]
    let input = get_l1_input(cache)?;

    // Use catch_unwind to capture panics
    let result = catch_unwind(AssertUnwindSafe(|| match backend {
        BackendType::Exec => ExecBackend::new().execute_timed(input),
        #[cfg(feature = "sp1")]
        BackendType::SP1 => Sp1Backend::new().execute_timed(input),
        #[cfg(feature = "risc0")]
        BackendType::RISC0 => Risc0Backend::new().execute_timed(input),
        #[cfg(feature = "zisk")]
        BackendType::ZisK => ZiskBackend::new().execute_timed(input),
    }));

    match result {
        Ok(exec_result) => {
            let elapsed =
                exec_result.map_err(|e| eyre::Error::msg(format!("Execution failed: {}", e)))?;
            Ok(elapsed)
        }
        Err(panic_info) => {
            // Try to extract meaningful error message from panic info
            let panic_msg = extract_panic_message(&panic_info);

            Err(eyre::Error::msg(format!(
                "Execution panicked: {}",
                panic_msg
            )))
        }
    }
}

pub async fn prove(
    backend: BackendType,
    proof_type: ProofType,
    cache: Cache,
) -> eyre::Result<Duration> {
    #[cfg(not(feature = "l2"))]
    if matches!(backend, BackendType::Exec) {
        return exec_natively(cache);
    }
    #[cfg(feature = "l2")]
    let input = get_l2_input(cache)?;
    #[cfg(not(feature = "l2"))]
    let input = get_l1_input(cache)?;

    // Use catch_unwind to capture panics
    let result = catch_unwind(AssertUnwindSafe(|| match backend {
        BackendType::Exec => ExecBackend::new()
            .prove_timed(input, proof_type.into())
            .map(|(_, duration)| duration),
        #[cfg(feature = "sp1")]
        BackendType::SP1 => Sp1Backend::new()
            .prove_timed(input, proof_type.into())
            .map(|(_, duration)| duration),
        #[cfg(feature = "risc0")]
        BackendType::RISC0 => Risc0Backend::new()
            .prove_timed(input, proof_type.into())
            .map(|(_, duration)| duration),
        #[cfg(feature = "zisk")]
        BackendType::ZisK => ZiskBackend::new()
            .prove_timed(input, proof_type.into())
            .map(|(_, duration)| duration),
    }));

    match result {
        Ok(prove_result) => {
            let elapsed =
                prove_result.map_err(|e| eyre::Error::msg(format!("Proving failed: {}", e)))?;
            Ok(elapsed)
        }
        Err(panic_info) => {
            // Try to extract meaningful error message from panic info
            let panic_msg = extract_panic_message(&panic_info);

            Err(eyre::Error::msg(format!("Proving panicked: {}", panic_msg)))
        }
    }
}

pub async fn run_tx(cache: Cache, tx_hash: H256) -> eyre::Result<(Receipt, Vec<AccountUpdate>)> {
    let block = cache
        .blocks
        .first()
        .ok_or(eyre::Error::msg("missing block data"))?;

    let execution_witness = cache.witness;
    let network = cache.network;
    let chain_config = network
        .get_genesis()
        .map_err(|_| eyre::Error::msg("Failed to get genesis block"))?
        .config;

    let decoded_headers = decode_witness_headers(&execution_witness.headers)
        .wrap_err("Failed to decode witness headers")?;
    let execution_witness = execution_witness
        .into_execution_witness(
            chain_config,
            block.header.number,
            &decoded_headers,
            &NativeCrypto,
        )
        .wrap_err("Failed to convert execution witness")?;

    let guest_program_state = GuestProgramState::from_witness(execution_witness, &NativeCrypto)
        .map_err(eyre::Error::msg)?;

    let mut wrapped_db = GuestProgramStateWrapper::new(guest_program_state, Arc::new(NativeCrypto));

    #[cfg(feature = "l2")]
    let fee_config = FeeConfig::default();

    #[cfg(feature = "l2")]
    let vm_type = VMType::L2(fee_config);
    #[cfg(not(feature = "l2"))]
    let vm_type = VMType::L1;

    let changes = {
        let store: Arc<DynVmDatabase> = Arc::new(Box::new(wrapped_db.clone()));
        let mut db = GeneralizedDatabase::new(store.clone());
        LEVM::prepare_block(block, &mut db, vm_type, &NativeCrypto)?;
        LEVM::get_state_transitions(&mut db)?
    };
    wrapped_db.apply_account_updates(&changes)?;

    for (tx, tx_sender) in block.body.get_transactions_with_sender(&NativeCrypto)? {
        #[cfg(feature = "l2")]
        let mut vm = Evm::new_for_l2(wrapped_db.clone(), fee_config, Arc::new(NativeCrypto))?;
        #[cfg(not(feature = "l2"))]
        let mut vm = Evm::new_for_l1(wrapped_db.clone(), Arc::new(NativeCrypto));
        let mut cumulative_gas_spent = 0;
        let (receipt, _) =
            vm.execute_tx(tx, &block.header, &mut cumulative_gas_spent, tx_sender)?;
        let account_updates = vm.get_state_transitions()?;
        wrapped_db.apply_account_updates(&account_updates)?;
        if tx.hash(&NativeCrypto) == tx_hash {
            return Ok((receipt, account_updates));
        }
    }

    Err(eyre::Error::msg("transaction not found inside block"))
}

/// The blocks of the cache with the state they need, for the chain they belong to.
#[cfg(not(feature = "l2"))]
fn l1_blocks_and_witness(cache: Cache) -> eyre::Result<(Vec<Block>, ExecutionWitness)> {
    let first_block_number = cache.get_first_block_number()?;

    let Cache {
        blocks,
        witness: db,
        network,
        chain_config,
        l2_fields,
        ..
    } = cache;

    if l2_fields.is_some() {
        return Err(eyre::eyre!("Unexpected L2 fields in cache"));
    }
    if chain_config.is_some() {
        return Err(eyre::eyre!("Unexpected chain config in cache"));
    }
    let chain_config = network
        .get_genesis()
        .map_err(|_| eyre::Error::msg("Failed to get genesis block"))?
        .config;

    let decoded_headers =
        decode_witness_headers(&db.headers).wrap_err("Failed to decode witness headers")?;
    let execution_witness = db
        .into_execution_witness(
            chain_config,
            first_block_number,
            &decoded_headers,
            &NativeCrypto,
        )
        .wrap_err("Failed to convert execution witness")?;

    Ok((blocks, execution_witness))
}

/// Runs the blocks natively, on nothing but their witness. Unlike the input of the zkVM guests,
/// this takes blocks of any fork.
#[cfg(not(feature = "l2"))]
fn exec_natively(cache: Cache) -> eyre::Result<Duration> {
    let (blocks, witness) = l1_blocks_and_witness(cache)?;
    let start = Instant::now();
    validate_blocks_statelessly(&blocks, witness, Arc::new(NativeCrypto))?;
    Ok(start.elapsed())
}

/// The input of the zkVM guests: the spec's `statelessInputBytes`. It holds one block, and the
/// only fork it can express is Amsterdam.
#[cfg(not(feature = "l2"))]
pub fn get_l1_input(cache: Cache) -> eyre::Result<ProgramInput> {
    let (blocks, witness) = l1_blocks_and_witness(cache)?;
    let [block] = <[Block; 1]>::try_from(blocks).map_err(|blocks| {
        eyre::eyre!(
            "the input of the zkVM guests holds one block, not {}",
            blocks.len()
        )
    })?;
    l1_input(&block, witness)
}

#[cfg(not(feature = "l2"))]
fn l1_input(block: &Block, witness: ExecutionWitness) -> eyre::Result<ProgramInput> {
    if !witness
        .chain_config
        .is_amsterdam_activated(block.header.timestamp)
    {
        eyre::bail!(
            "block {} is from before the Amsterdam fork, which the zkVM guests do not take. \
             Without --zkvm it can be executed, but not proven",
            block.header.number
        );
    }

    // The input carries the requests and the access list, which come from running the block.
    let state = GuestProgramState::from_witness(witness.clone(), &NativeCrypto)
        .map_err(eyre::Error::msg)?;
    let db = GuestProgramStateWrapper::new(state, Arc::new(NativeCrypto));
    let (result, access_list) = Evm::new_for_l1(db, Arc::new(NativeCrypto)).execute_block(block)?;
    let requests: Vec<_> = result
        .requests
        .iter()
        .map(|requests| requests.encode())
        .filter(|requests| !requests.is_empty())
        .collect();
    let input = build_ssz_stateless_input_with_requests(
        &block.header,
        &block.body,
        &witness,
        access_list.as_ref(),
        &requests,
    )
    .map_err(eyre::Error::msg)?;

    // That builder is for L2 blocks and leaves these two out.
    let mut input = decode_stateless_input(&input).map_err(|e| eyre::eyre!("{e}"))?;
    let request = &mut input.new_payload_request;
    request.execution_payload.withdrawals = block
        .body
        .withdrawals
        .iter()
        .flatten()
        .map(|withdrawal| stateless_ssz::Withdrawal {
            index: withdrawal.index,
            validator_index: withdrawal.validator_index,
            address: stateless_ssz::Bytes20(withdrawal.address.0),
            amount: withdrawal.amount,
        })
        .collect::<Vec<_>>()
        .into();
    let hashes: Vec<[u8; 32]> = block
        .body
        .transactions
        .iter()
        .flat_map(|tx| tx.blob_versioned_hashes())
        .map(|hash| hash.0)
        .collect();
    request.versioned_hashes = hashes
        .try_into()
        .map_err(|e| eyre::eyre!("too many blobs: {e:?}"))?;

    let mut bytes = stateless_ssz::STATELESS_INPUT_SCHEMA_ID
        .to_be_bytes()
        .to_vec();
    input.ssz_append(&mut bytes);
    Ok(bytes)
}

/// Extract a meaningful error message from panic information.
fn extract_panic_message(panic_info: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic_info.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = panic_info.downcast_ref::<&str>() {
        s.to_string()
    } else {
        "Unknown panic occurred".to_string()
    }
}

#[cfg(feature = "l2")]
pub fn get_l2_input(cache: Cache) -> eyre::Result<ProgramInput> {
    use ethrex_common::types::fee_config::FeeConfig;

    let first_block_number = cache.get_first_block_number()?;

    let Cache {
        blocks,
        witness: db,
        chain_config,
        l2_fields,
        ..
    } = cache;

    let l2_fields = l2_fields.ok_or_else(|| eyre::eyre!("Missing L2 fields in cache"))?;
    let chain_config = chain_config.ok_or_else(|| eyre::eyre!("Missing chain config in cache"))?;

    let decoded_headers =
        decode_witness_headers(&db.headers).wrap_err("Failed to decode witness headers")?;
    let execution_witness = db
        .into_execution_witness(
            chain_config,
            first_block_number,
            &decoded_headers,
            &NativeCrypto,
        )
        .wrap_err("Failed to convert execution witness")?;

    let block_len = blocks.len();
    Ok(ProgramInput {
        blocks,
        execution_witness,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        blob_commitment: l2_fields.blob_commitment,
        blob_proof: l2_fields.blob_proof,
        fee_configs: vec![FeeConfig::default(); block_len],
    })
}

#[cfg(all(test, not(feature = "l2")))]
mod tests {
    use super::*;
    use crate::workloads::{GenCtx, Workload, WorkloadParams};
    use ethrex_blockchain::{
        Blockchain, BlockchainOptions,
        payload::{BuildPayloadArgs, create_payload},
    };
    use ethrex_common::{
        Address,
        types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, Withdrawal},
    };
    use ethrex_storage::{EngineType, Store};

    /// A block with a transfer and a withdrawal on a local chain, and its witness.
    async fn block_and_witness(amsterdam: bool) -> eyre::Result<(Block, ExecutionWitness)> {
        let genesis = include_str!("../../../fixtures/genesis/l1-bal.json");
        let mut genesis: Genesis = serde_json::from_str(genesis)?;
        genesis.config.amsterdam_time = amsterdam.then_some(0);
        let mut ctx = GenCtx::new(genesis.config.chain_id, 1, 1, WorkloadParams::default())?;
        ctx.fund_senders(&mut genesis);
        let mut store = Store::new("", EngineType::InMemory)?;
        store.add_initial_state(genesis.clone()).await?;
        let blockchain = Arc::new(Blockchain::new(store.clone(), BlockchainOptions::default()));

        let args = BuildPayloadArgs {
            parent: genesis.get_block().hash(),
            timestamp: genesis.timestamp + 12,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(vec![Withdrawal {
                index: 3,
                validator_index: 4,
                address: Address::repeat_byte(5),
                amount: 6,
            }]),
            beacon_root: Some(H256::zero()),
            slot_number: amsterdam.then_some(1),
            version: if amsterdam { 4 } else { 3 },
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        ctx.init_nonces(&store).await?;
        blockchain
            .add_transaction_to_pool(Workload::EthTransfer.next_tx(&mut ctx).await?)
            .await?;
        let payload = create_payload(&args, &store, bytes::Bytes::new())?;
        let block = blockchain.build_payload(payload)?.payload;
        assert_eq!(block.body.transactions.len(), 1);
        blockchain.add_block(block.clone())?;
        let witness = blockchain
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await?;
        Ok((block, witness))
    }

    #[tokio::test]
    async fn the_guest_accepts_the_input_of_an_amsterdam_block() -> eyre::Result<()> {
        let (block, witness) = block_and_witness(true).await?;
        let input = l1_input(&block, witness)?;
        // This is what the zkVM guests run.
        ExecBackend::new().execute(input)?;
        Ok(())
    }

    #[tokio::test]
    async fn blocks_from_before_amsterdam_are_refused_with_the_reason() -> eyre::Result<()> {
        let (block, witness) = block_and_witness(false).await?;
        let error = l1_input(&block, witness).unwrap_err().to_string();
        assert!(error.contains("before the Amsterdam fork"), "{error}");
        Ok(())
    }
}
