use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::get_total_blob_gas;
use ethrex_common::constants::DEFAULT_REQUESTS_HASH;
use ethrex_common::types::{
    Block, BlockBody, BlockHeader, Fork, Receipt, Transaction, bloom_from_logs,
    compute_receipts_root, compute_transactions_root,
};
use ethrex_common::{H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    errors::ExecutionReport,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_vm::receipt_from_report;
use std::str::FromStr;
use std::sync::Arc;

thread_local! {
    /// Per-OS-thread merkleization pool, lazily built on first use. See the
    /// matching helper in `tooling/ef_tests/blockchain/test_runner.rs` for the
    /// reasoning; the merkle protocol requires exclusive ownership of its pool
    /// per concurrent caller, and keying by `thread_local!` provides that.
    static MERKLE_POOL: std::cell::OnceCell<Arc<rayon::ThreadPool>> =
        const { std::cell::OnceCell::new() };
}

fn merkle_pool() -> Arc<rayon::ThreadPool> {
    MERKLE_POOL.with(|cell| cell.get_or_init(Blockchain::build_merkle_pool).clone())
}

use crate::modules::types::TestCase;
use crate::modules::{
    error::RunnerError,
    runner::{get_tx_from_test_case, get_vm_env_for_test},
    types::Test,
    utils::load_initial_state,
};

pub async fn run_tests(tests: Vec<Test>) -> Result<(), RunnerError> {
    // Fusaka EIPs that block-mode supports; mirrors the allowlist in runner.rs.
    // TODO: drop once all Fusaka EIPs land.
    let fusaka_eips_to_test: Vec<&str> =
        vec!["eip-7594", "eip-7939", "eip-7918", "eip-7892", "eip-7883"];

    for test in &tests {
        // Apply the same gating runner.rs uses so we don't unconditionally run
        // every Osaka fixture in block mode. Fixtures without `_info` (e.g.
        // goevmlab-generated) bypass the filter — we can't read the EIP list,
        // so silently dropping them would be wrong.
        if test.path.to_str().unwrap().contains("osaka")
            && let Some(spec) = test
                ._info
                .as_ref()
                .and_then(|info| info.reference_spec.as_deref())
            && !fusaka_eips_to_test.iter().any(|eip| spec.contains(eip))
        {
            continue;
        }

        println!("Running test group: {}", test.name);
        for test_case in &test.test_cases {
            let res = run_test(test, test_case).await;
            if let Err(e) = res {
                println!("Error: {:?}", e);
            }
        }
    }

    Ok(())
}

/// The receipts of the block holding only `tx`, which executed into `report`, and the
/// gas its header accounts for. The receipt is the one block execution gives the
/// transaction (see [`receipt_from_report`]): its cumulative gas is the post-refund gas
/// spent, and an EIP-8141 frame transaction's holds its payer and per-frame receipts,
/// which its receipt trie value commits to.
fn block_receipts(tx: &Transaction, report: &ExecutionReport) -> (Vec<Receipt>, u64) {
    (
        vec![receipt_from_report(tx, report, report.gas_spent)],
        report.gas_used,
    )
}

pub async fn run_test(test: &Test, test_case: &TestCase) -> Result<(), RunnerError> {
    // 1. We need to do a pre-execution with LEVM because we need to know gas used and generate receipts for the block header.
    let env = get_vm_env_for_test(test.env, test_case)?;
    let tx = get_tx_from_test_case(test_case).await?;
    let tracer = LevmCallTracer::disabled();

    let (mut db, initial_block_hash, store, _genesis) =
        load_initial_state(test, &test_case.fork, false).await;
    let mut vm = VM::new(
        env.clone(),
        &mut db,
        &tx,
        tracer,
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .map_err(RunnerError::VMError)?;
    let execution_result = vm.execute();

    let (receipts, gas_used) = match execution_result {
        Ok(report) => block_receipts(&tx, &report),
        Err(e) => {
            if test_case.post.expected_exceptions.is_some() {
                (vec![], 0)
            } else {
                return Err(RunnerError::Custom(format!("Internal error {e}")));
            }
        }
    };

    // 2. Set up Block Body and Block Header

    let transactions = vec![tx.clone()];
    let computed_tx_root = compute_transactions_root(&transactions, &ethrex_crypto::NativeCrypto)
        .map_err(|e| RunnerError::Custom(format!("transactions root: {e}")))?;
    let fork = test_case.fork;
    // Withdrawals start at Shanghai (EIP-4895): a pre-Shanghai block has neither
    // withdrawals nor a withdrawals root; from Shanghai on it has an empty list,
    // whose root is the empty trie's.
    let shanghai = fork >= Fork::Shanghai;
    let body = BlockBody {
        transactions,
        withdrawals: shanghai.then(Vec::new),
        ..Default::default()
    };
    let withdrawals_root = shanghai.then(|| {
        H256::from_str("0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421")
            .unwrap()
    });
    let logs: Vec<_> = receipts
        .iter()
        .flat_map(|r| r.logs.iter().cloned())
        .collect();
    let logs_bloom = bloom_from_logs(&logs, &ethrex_crypto::NativeCrypto);
    // These variables are Some or None depending on the fork.
    // So they could be specified in the test but if the fork is e.g. Paris we should set them to None despite that.
    // Otherwise it will fail block header validations
    let (excess_blob_gas, blob_gas_used, parent_beacon_block_root, requests_hash) = match fork {
        Fork::Cancun | Fork::Prague | Fork::Osaka => {
            let blob_gas_used = match tx {
                Transaction::EIP4844Transaction(blob_tx) => {
                    Some(get_total_blob_gas(&blob_tx) as u64)
                }
                _ => Some(0),
            };

            let excess_blob_gas = Some(
                test.env
                    .current_excess_blob_gas
                    .unwrap_or_default()
                    .try_into()
                    .unwrap(),
            );
            let parent_beacon_block_root = Some(H256::zero());
            // Prague added requests; Osaka inherits the same mechanism.
            let requests_hash = match fork {
                Fork::Prague | Fork::Osaka => Some(*DEFAULT_REQUESTS_HASH),
                _ => None,
            };
            (
                excess_blob_gas,
                blob_gas_used,
                parent_beacon_block_root,
                requests_hash,
            )
        }
        _ => (None, None, None, None),
    };

    let header = BlockHeader {
        hash: Default::default(), // It is initialized later with block.hash().
        parent_hash: initial_block_hash,
        ommers_hash: H256::from_str(
            "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        )
        .unwrap(),
        coinbase: test.env.current_coinbase,
        state_root: test_case.post.hash,
        transactions_root: computed_tx_root,
        receipts_root: compute_receipts_root(&receipts, &ethrex_crypto::NativeCrypto)
            .map_err(|e| RunnerError::Custom(format!("receipts root: {e}")))?,
        logs_bloom,
        difficulty: U256::zero(),
        number: 1, // In Ethereum state tests, the block being constructed is always the first block after genesis, which has block number 1.
        gas_limit: test.env.current_gas_limit,
        gas_used,
        timestamp: test.env.current_timestamp.try_into().unwrap(),
        extra_data: Bytes::new(),
        prev_randao: test.env.current_random.unwrap_or_default(),
        nonce: 0,
        base_fee_per_gas: test.env.current_base_fee.map(|f| f.try_into().unwrap()),
        withdrawals_root,
        blob_gas_used,
        excess_blob_gas,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash: None,
        slot_number: None,
        burned_fees: None,
    };
    let block = Block::new(header, body);

    // 3. Create Blockchain and add block.

    let blockchain = Blockchain::for_test_harness_with_pool(store, merkle_pool());

    let result = blockchain.add_block_pipeline(block, None);

    if let Err(err) = &result
        && test_case.post.expected_exceptions.is_none()
    {
        return Err(RunnerError::Custom(format!(
            "Execution failed but test didn't expect any error: {err}"
        )));
    }
    if test_case.post.expected_exceptions.is_some() && result.is_ok() {
        return Err(RunnerError::Custom(
            "Test expected an error but execution didn't fail.".to_string(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::Address;
    use ethrex_common::types::{FrameReceipt, FrameTransaction, Log, TxType};
    use ethrex_levm::errors::{TxResult, VMError};

    /// A frame transaction in a state test's block gets the receipt block execution
    /// gives it: its payer, its per-frame receipts in frame order and the post-refund
    /// gas spent, so the receipts root is the one execution commits to. The header
    /// keeps the gas the block accounts for.
    #[test]
    fn a_frame_transaction_gets_the_receipt_block_execution_gives_it() {
        let tx = Transaction::FrameTransaction(FrameTransaction::default());
        let payer = Address::from_low_u64_be(0xAA);
        let log = |n: u8| Log {
            address: Address::from_low_u64_be(n.into()),
            topics: vec![H256::from_low_u64_be(n.into())],
            data: Bytes::from(vec![n]),
        };
        let report = ExecutionReport {
            result: TxResult::Revert(VMError::RevertOpcode),
            gas_used: 90_000,
            gas_spent: 70_000,
            gas_refunded: 20_000,
            state_gas_used: 0,
            output: Bytes::new(),
            logs: vec![log(1), log(2)],
            payer_address: Some(payer),
            frame_results: Some(vec![
                (1, 30_000, 0, vec![log(1), log(2)]),
                (0, 40_000, 0, vec![]),
            ]),
        };

        let (receipts, header_gas_used) = block_receipts(&tx, &report);

        let mut expected = Receipt::new(TxType::Frame, false, 70_000, vec![log(1), log(2)]);
        expected.payer = Some(payer);
        expected.frame_receipts = Some(vec![
            FrameReceipt {
                status: 1,
                gas_used: 30_000,
                state_gas_used: 0,
                logs: vec![log(1), log(2)],
            },
            FrameReceipt {
                status: 0,
                gas_used: 40_000,
                state_gas_used: 0,
                logs: vec![],
            },
        ]);
        assert_eq!(receipts, vec![expected.clone()]);
        assert_eq!(header_gas_used, 90_000);
        assert_eq!(
            compute_receipts_root(&receipts, &NativeCrypto).unwrap(),
            compute_receipts_root(&[expected], &NativeCrypto).unwrap()
        );
    }
}
