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
use ethrex_vm::{backends::levm::LEVM, receipt_from_report};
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
    runner::{frame_tx_from_txbytes, get_tx_from_test_case, get_vm_env_for_test},
    types::{Test, header_u64},
    utils::{load_initial_state, required},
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
///
/// EIP-8037: the header's gas is the larger of the block's regular gas and state gas, as
/// in `LEVM::execute_block`, while the report's `gas_used` is their sum. Before Amsterdam
/// there is no state gas and both are the same.
fn block_receipts(tx: &Transaction, report: &ExecutionReport) -> (Vec<Receipt>, u64) {
    let state_gas = report.state_gas_used;
    let regular_gas = report.gas_used.saturating_sub(state_gas);
    (
        vec![receipt_from_report(tx, report, report.gas_spent)],
        regular_gas.max(state_gas),
    )
}

/// The hash of the EIP-7928 access list that executing `block`, whose header does not hold
/// it yet, on the test's pre-state records, the block's system calls included. A block that
/// fails to execute records none and gets the zero hash: its import fails as well, on what
/// the execution failed on.
async fn block_access_list_hash(
    test: &Test,
    fork: &Fork,
    block: &Block,
) -> Result<H256, RunnerError> {
    let (mut db, ..) = load_initial_state(test, fork, false).await?;
    Ok(
        match LEVM::execute_block(block, &mut db, VMType::L1, &NativeCrypto, None) {
            Ok((_, Some(access_list))) => access_list.compute_hash(&NativeCrypto),
            _ => H256::zero(),
        },
    )
}

pub async fn run_test(test: &Test, test_case: &TestCase) -> Result<(), RunnerError> {
    // 1. We need to do a pre-execution with LEVM because we need to know gas used and generate receipts for the block header.
    let tx = get_tx_from_test_case(test_case, frame_tx_from_txbytes(test_case)).await?;
    let env = get_vm_env_for_test(test.env, test_case, &tx)?;
    let tracer = LevmCallTracer::disabled();

    let (mut db, initial_block_hash, store, _genesis) =
        load_initial_state(test, &test_case.fork, false).await?;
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
    let (excess_blob_gas, blob_gas_used, parent_beacon_block_root, requests_hash) = if fork
        >= Fork::Cancun
    {
        let blob_gas_used = match &tx {
            Transaction::EIP4844Transaction(blob_tx) => Some(get_total_blob_gas(blob_tx) as u64),
            Transaction::FrameTransaction(frame_tx) => Some(frame_tx.blob_gas()),
            _ => Some(0),
        };

        let excess_blob_gas = Some(header_u64(
            "currentExcessBlobGas",
            test.env.current_excess_blob_gas.unwrap_or_default(),
        )?);
        let parent_beacon_block_root = Some(H256::zero());
        // Prague added requests; the forks after it inherit the same mechanism.
        let requests_hash = (fork >= Fork::Prague).then_some(*DEFAULT_REQUESTS_HASH);
        (
            excess_blob_gas,
            blob_gas_used,
            parent_beacon_block_root,
            requests_hash,
        )
    } else {
        (None, None, None, None)
    };
    // Amsterdam added the slot number (EIP-7843) and the access list hash (EIP-7928) below.
    let amsterdam = fork >= Fork::Amsterdam;
    let slot_number = amsterdam
        .then(|| header_u64("slotNumber", test.env.slot_number.unwrap_or_default()))
        .transpose()?;

    let mut header = BlockHeader {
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
        timestamp: header_u64("currentTimestamp", test.env.current_timestamp)?,
        extra_data: Bytes::new(),
        prev_randao: test.env.current_random.unwrap_or_default(),
        nonce: 0,
        base_fee_per_gas: Some(header_u64(
            "currentBaseFee",
            required("currentBaseFee", test.env.current_base_fee)?,
        )?),
        withdrawals_root,
        blob_gas_used,
        excess_blob_gas,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash: None,
        slot_number,
        burned_fees: None,
    };
    if amsterdam {
        let block = Block::new(header.clone(), body.clone());
        header.block_access_list_hash = Some(block_access_list_hash(test, &fork, &block).await?);
    }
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
    use crate::modules::test_fixtures::{frame_fixture, frame_tx, run_alone};
    use ethrex_common::Address;
    use ethrex_common::types::{
        FRAME_RECEIPT_STATUS_SUCCESS, FrameReceipt, FrameTransaction, Log, TxType,
    };
    use ethrex_levm::errors::{TxResult, VMError};

    /// A frame transaction in a state test's block gets the receipt block execution
    /// gives it: its payer, its per-frame receipts in frame order and the post-refund
    /// gas spent, so the receipts root is the one execution commits to. The header gets
    /// the gas the block accounts for, the larger of the regular and the state gas.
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
            state_gas_used: 25_000,
            output: Bytes::new(),
            logs: vec![log(1), log(2)],
            payer_address: Some(payer),
            frame_results: Some(vec![
                (1, 30_000, 25_000, vec![log(1), log(2)]),
                (0, 35_000, 0, vec![]),
            ]),
        };

        let (receipts, header_gas_used) = block_receipts(&tx, &report);

        let mut expected = Receipt::new(TxType::Frame, false, 70_000, vec![log(1), log(2)]);
        expected.payer = Some(payer);
        expected.frame_receipts = Some(vec![
            FrameReceipt {
                status: 1,
                gas_used: 30_000,
                state_gas_used: 25_000,
                logs: vec![log(1), log(2)],
            },
            FrameReceipt {
                status: 0,
                gas_used: 35_000,
                state_gas_used: 0,
                logs: vec![],
            },
        ]);
        assert_eq!(receipts, vec![expected.clone()]);
        assert_eq!(header_gas_used, 65_000);
        assert_eq!(
            compute_receipts_root(&receipts, &NativeCrypto).unwrap(),
            compute_receipts_root(&[expected], &NativeCrypto).unwrap()
        );
        // The state gas is the header's when it is the larger.
        let report = ExecutionReport {
            state_gas_used: 60_000,
            ..report
        };
        assert_eq!(block_receipts(&tx, &report).1, 60_000);
    }

    /// A frame transaction using both execution and state gas runs in a block at Hegota:
    /// the header the runner builds, its gas the larger of the two and not their sum, its
    /// receipts root over the frame receipt's SSZ root and its access list hash, is the one
    /// block execution validates. A wrong post-state root still fails it.
    #[tokio::test]
    async fn a_frame_transaction_with_execution_and_state_gas_runs_in_a_block() {
        for fork in ["Hegota", "Bogota"] {
            let mut test = frame_fixture(fork);
            assert_eq!(test.test_cases[0].fork, Fork::Hegota);

            let (report, root) = run_alone(&test).await;
            let frames = report.frame_results.clone().expect("per-frame results");
            assert_eq!(frames.len(), 2);
            assert!(
                frames
                    .iter()
                    .all(|(status, ..)| *status == FRAME_RECEIPT_STATUS_SUCCESS),
                "{frames:?}"
            );
            let state_gas = report.state_gas_used;
            let regular_gas = report.gas_used - state_gas;
            assert!(state_gas > 0 && regular_gas > 0, "{report:?}");
            let tx = Transaction::FrameTransaction(frame_tx());
            let (_, header_gas) = block_receipts(&tx, &report);
            assert_eq!(header_gas, regular_gas.max(state_gas));
            assert!(header_gas < report.gas_used);

            let error = run_test(&test, &test.test_cases[0])
                .await
                .expect_err("a zero state root");
            assert!(format!("{error:?}").contains("State Root"), "{error:?}");
            test.test_cases[0].post.hash = root;
            // The same with a `secretKey` beside its `txbytes`, which signs nothing.
            for secret_key in [None, Some(H256::repeat_byte(0x46))] {
                test.test_cases[0].secret_key = secret_key;
                run_test(&test, &test.test_cases[0]).await.unwrap();
            }
        }
    }
}
