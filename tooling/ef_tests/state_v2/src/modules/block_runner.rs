use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::ChainError;
use ethrex_blockchain::get_total_blob_gas;
use ethrex_common::constants::DEFAULT_REQUESTS_HASH;
use ethrex_common::types::{
    Block, BlockBody, BlockHeader, Fork, Receipt, Transaction, bloom_from_logs,
    compute_receipts_root, compute_transactions_root,
    requests::{EncodedRequests, compute_requests_hash},
};
use ethrex_common::{H256, InvalidBlockError, U256};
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
    result_check::exception_matches_expected,
    runner::{
        decode_txbytes, get_tx_from_test_case, get_vm_env_for_test, needs_txbytes_validation,
        validate_from_txbytes,
    },
    types::{Test, header_u64},
    utils::{load_initial_state, required},
};

/// Runs every test case as a block, reporting each that fails. Fails itself, after running
/// them all, when any did.
pub async fn run_tests(tests: Vec<Test>) -> Result<(), RunnerError> {
    // Fusaka EIPs that block-mode supports; mirrors the allowlist in runner.rs.
    // TODO: drop once all Fusaka EIPs land.
    let fusaka_eips_to_test: Vec<&str> =
        vec!["eip-7594", "eip-7939", "eip-7918", "eip-7892", "eip-7883"];
    let mut failed = 0;
    let mut total = 0;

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
            total += 1;
            if let Err(e) = run_test(test, test_case).await {
                failed += 1;
                println!(
                    "Error: {} ({:?}, {:?}): {e:?}",
                    test.name, test_case.fork, test_case.vector
                );
            }
        }
    }

    println!("{} of {total} test cases passed", total - failed);
    if failed > 0 {
        return Err(RunnerError::FailedCases { failed, total });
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

/// What the header of a block commits to of its execution as a whole, system calls included.
#[derive(Debug)]
struct BlockCommitments {
    /// The hash of the EIP-7685 requests it makes, from Prague on.
    requests_hash: Option<H256>,
    /// The hash of the EIP-7928 access list it records, from Amsterdam on.
    block_access_list_hash: Option<H256>,
}

/// Executes `block`, whose header does not hold its commitments yet, on the test's pre-state
/// for them. A block that does not execute has none, and is not imported.
async fn block_commitments(
    test: &Test,
    fork: Fork,
    block: &Block,
) -> Result<BlockCommitments, RunnerError> {
    let (mut db, ..) = load_initial_state(test, &fork, false).await?;
    let (result, access_list) =
        LEVM::execute_block(block, &mut db, VMType::L1, &NativeCrypto, None)
            .map_err(RunnerError::BlockExecution)?;
    let requests: Vec<EncodedRequests> = result.requests.iter().map(|r| r.encode()).collect();
    let block_access_list_hash = (fork >= Fork::Amsterdam)
        .then(|| {
            access_list
                .map(|list| list.compute_hash(&NativeCrypto))
                .ok_or_else(|| {
                    RunnerError::Custom("the block's execution recorded no access list".to_string())
                })
        })
        .transpose()?;
    Ok(BlockCommitments {
        requests_hash: (fork >= Fork::Prague).then(|| compute_requests_hash(&requests)),
        block_access_list_hash,
    })
}

/// Whether the import refused a block for its transaction, rather than for its header, for
/// what its execution commits to or for a failure of the node. The transaction is what a test
/// expects an exception of, and block validation reaches it once the header is found valid
/// and before anything the header commits to of the execution is compared.
fn refuses_the_transaction(error: &ChainError) -> bool {
    match error {
        ChainError::InvalidTransaction(_) => true,
        ChainError::InvalidBlock(error) => matches!(
            error,
            InvalidBlockError::InvalidTransaction(_)
                | InvalidBlockError::InvalidTransactionChainId { .. }
                | InvalidBlockError::UnsupportedTransactionType(_)
                | InvalidBlockError::ExceededMaxBlobGasPerBlock
                | InvalidBlockError::ExceededMaxBlobNumberPerBlock
        ),
        _ => false,
    }
}

/// Runs a test case as a block holding its transaction alone. The transaction is executed by
/// itself first: that gives the header its receipts and gas or, when the test expects an
/// exception, that exception, whose kind only LEVM's own error tells. Then the block is
/// imported, which must succeed, or fail on that same transaction.
pub async fn run_test(test: &Test, test_case: &TestCase) -> Result<(), RunnerError> {
    let expected_exceptions = test_case.post.expected_exceptions.as_ref();
    let decoded = decode_txbytes(test_case);
    // A fault only the signed bytes hold, as `VM::new` takes the sender and chain resolved: the
    // block holds the transaction they encode, never one signed anew from the fixture's
    // fields, which has no fault.
    let is_faulty =
        expected_exceptions.is_some() && needs_txbytes_validation(test_case, decoded.as_ref());
    if is_faulty && !validate_from_txbytes(test_case, decoded.as_ref()).passed {
        return Err(RunnerError::TxBytesWithoutFault {
            expected: expected_exceptions.cloned().unwrap_or_default(),
        });
    }
    let tx = match decoded {
        // There is no transaction to build a block of: not decoding is its refusal.
        Some(Err(_)) if is_faulty => return Ok(()),
        Some(Ok(tx)) if is_faulty => tx,
        decoded => get_tx_from_test_case(test_case, decoded).await?,
    };

    let (mut db, initial_block_hash, store, _genesis) =
        load_initial_state(test, &test_case.fork, false).await?;

    // 1. We need to do a pre-execution with LEVM because we need to know gas used and generate receipts for the block header.
    // A block whose transaction is refused commits to no execution.
    let (receipts, gas_used) = if is_faulty {
        (vec![], 0)
    } else {
        let env = get_vm_env_for_test(test.env, test_case, &tx)?;
        let tracer = LevmCallTracer::disabled();
        let execution_result = VM::new(env, &mut db, &tx, tracer, VMType::L1, &NativeCrypto, None)
            .and_then(|mut vm| vm.execute());
        match (execution_result, expected_exceptions) {
            (Ok(report), None) => block_receipts(&tx, &report),
            (Err(error), None) => return Err(RunnerError::VMError(error)),
            (Err(error), Some(expected))
                if exception_matches_expected(expected.clone(), error.clone()) =>
            {
                (vec![], 0)
            }
            (result, Some(expected)) => {
                return Err(RunnerError::UnexpectedOutcome {
                    expected: expected.clone(),
                    got: result.err(),
                });
            }
        }
    };

    // A frame transaction with a fee of 2**128 or more has no tree hash, so no transactions
    // root can commit to it: there is no block to import, as when it does not decode.
    if expected_exceptions.is_some() && tx.check_hashable().is_err() {
        return Ok(());
    }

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
    let (excess_blob_gas, blob_gas_used, parent_beacon_block_root) = if fork >= Fork::Cancun {
        let blob_gas_used = match &tx {
            Transaction::EIP4844Transaction(blob_tx) => Some(get_total_blob_gas(blob_tx) as u64),
            Transaction::FrameTransaction(frame_tx) => Some(frame_tx.blob_gas()),
            _ => Some(0),
        };
        let excess_blob_gas = header_u64(
            "currentExcessBlobGas",
            test.env.current_excess_blob_gas.unwrap_or_default(),
        )?;
        (Some(excess_blob_gas), blob_gas_used, Some(H256::zero()))
    } else {
        (None, None, None)
    };
    // Amsterdam added the slot number (EIP-7843).
    let slot_number = (fork >= Fork::Amsterdam)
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
        // Prague added requests (EIP-7685) and Amsterdam the access list (EIP-7928). The
        // block's execution gives both below; a block refused for its transaction has none,
        // and is refused before either is compared.
        requests_hash: (fork >= Fork::Prague).then_some(*DEFAULT_REQUESTS_HASH),
        block_access_list_hash: (fork >= Fork::Amsterdam).then(H256::zero),
        slot_number,
        burned_fees: None,
    };
    if expected_exceptions.is_none() {
        let block = Block::new(header.clone(), body.clone());
        let commitments = block_commitments(test, fork, &block).await?;
        header.requests_hash = commitments.requests_hash;
        header.block_access_list_hash = commitments.block_access_list_hash;
    }
    let block = Block::new(header, body);

    // 3. Create Blockchain and add block.

    let blockchain = Blockchain::for_test_harness_with_pool(store, merkle_pool());

    match (
        blockchain.add_block_pipeline(block, None),
        expected_exceptions,
    ) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(expected)) => Err(RunnerError::InvalidBlockImported {
            expected: expected.clone(),
        }),
        (Err(error), Some(_)) if refuses_the_transaction(&error) => Ok(()),
        (Err(error), _) => Err(RunnerError::BlockImport(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::{
        test_fixtures::{
            SENDER, STORER, frame_fixture, frame_tx, run_alone, txbytes, undecodable_frame_txs,
        },
        types::{Env, TransactionExpectedException},
    };
    use ethrex_common::Address;
    use ethrex_common::constants::GAS_PER_BLOB;
    use ethrex_common::types::{
        EIP1559Transaction, FRAME_RECEIPT_STATUS_SUCCESS, FrameReceipt, FrameTransaction,
        InvalidBlockHeaderError, Log, TxKind, TxType,
    };
    use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
    use ethrex_levm::errors::{TxResult, TxValidationError, VMError};
    use ethrex_rlp::structs::Encoder;
    use ethrex_vm::{EvmError, system_contracts::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS};
    use secp256k1::SecretKey;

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

            let error = run(&test).await.expect_err("a zero state root");
            assert!(
                matches!(
                    error,
                    RunnerError::BlockImport(ChainError::InvalidBlock(
                        InvalidBlockError::StateRootMismatch
                    ))
                ),
                "{error:?}"
            );
            test.test_cases[0].post.hash = root;
            run(&test).await.unwrap();
        }
    }

    async fn run(test: &Test) -> Result<(), RunnerError> {
        run_test(test, &test.test_cases[0]).await
    }

    /// [`frame_fixture`] at Hegota with the post-state root running it leaves.
    async fn passing_fixture() -> Test {
        with_post_root(frame_fixture("Hegota")).await
    }

    async fn with_post_root(mut test: Test) -> Test {
        test.test_cases[0].post.hash = run_alone(&test).await.1;
        test
    }

    /// `test` expecting its transaction to be refused for `exception`.
    fn expecting(mut test: Test, exception: TransactionExpectedException) -> Test {
        test.test_cases[0].post.expected_exceptions = Some(vec![exception]);
        test
    }

    /// The parent the runner builds leads to the fixture's own base fee and excess blob gas,
    /// also where EIP-7918's reserve price decides the excess: a parent of base fee 80, which
    /// a block of base fee 70 follows, prices a blob over a blob base fee of 1, and one with
    /// the target's excess and no blobs would lead to that excess and not to none.
    #[tokio::test]
    async fn a_block_has_the_base_fee_and_excess_blob_gas_of_its_fixture() {
        let gas_per_blob = u64::from(GAS_PER_BLOB);
        for (base_fee, excess_blob_gas) in [
            (70, 0),
            (70, 10 * gas_per_blob),
            (1_000_000_000, 0),
            (7, 0),
            (7, 3 * gas_per_blob),
        ] {
            let mut test = frame_fixture("Hegota");
            test.env.current_base_fee = Some(base_fee.into());
            test.env.current_excess_blob_gas = Some(excess_blob_gas.into());
            let test = with_post_root(test).await;
            let result = run(&test).await;
            assert!(
                result.is_ok(),
                "base fee {base_fee}, excess blob gas {excess_blob_gas}: {result:?}"
            );
        }
    }

    /// The header commits to the requests the block's execution makes, here one withdrawal
    /// request its predeploy returns, and not to an empty list of them.
    #[tokio::test]
    async fn a_block_that_makes_requests_commits_to_them() {
        let mut test = frame_fixture("Hegota");
        let predeploy = test
            .pre
            .get_mut(&WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address)
            .expect("the withdrawal request predeploy");
        // PUSH1 76, PUSH0, RETURN: one request, all zeros.
        predeploy.code = Bytes::from_static(&[0x60, 0x4c, 0x5f, 0xf3]);
        let test = with_post_root(test).await;
        run(&test).await.unwrap();

        let mut request = vec![0x01];
        request.extend([0; 76]);
        let hash = compute_requests_hash(&[EncodedRequests(request.into())]);
        assert_ne!(hash, *DEFAULT_REQUESTS_HASH);
        let case = &test.test_cases[0];
        let block = Block::new(
            BlockHeader {
                number: 1,
                timestamp: 1_000,
                gas_limit: test.env.current_gas_limit,
                base_fee_per_gas: Some(7),
                excess_blob_gas: Some(0),
                blob_gas_used: Some(0),
                parent_beacon_block_root: Some(H256::zero()),
                ..Default::default()
            },
            BlockBody {
                transactions: vec![Transaction::FrameTransaction(frame_tx())],
                withdrawals: Some(vec![]),
                ..Default::default()
            },
        );
        let commitments = block_commitments(&test, case.fork, &block).await.unwrap();
        assert_eq!(commitments.requests_hash, Some(hash));
        assert!(commitments.block_access_list_hash.is_some());
    }

    /// A block that does not execute, here without code at a request predeploy, has no
    /// access list: the failure is the test's, whatever else the test expects of its import.
    #[tokio::test]
    async fn a_block_that_does_not_execute_fails_with_its_own_error() {
        let mut test = passing_fixture().await;
        test.pre
            .remove(&WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address);
        let error = run(&test).await.expect_err("a block without a predeploy");
        assert!(
            matches!(
                error,
                RunnerError::BlockExecution(EvmError::SystemContractCallFailed(_))
            ),
            "{error:?}"
        );
    }

    /// A test expecting an exception passes only when that exception is what refuses its
    /// transaction, alone and in the block.
    #[tokio::test]
    async fn an_expected_exception_passes_only_for_that_exception() {
        use TransactionExpectedException::*;
        // The budget of 1 ETH does not pay the transaction's gas at this base fee.
        let mut unpayable = passing_fixture().await;
        unpayable.env.current_base_fee = Some(U256::from(10).pow(15.into()));
        run(&expecting(unpayable.clone(), InsufficientMaxFeePerGas))
            .await
            .unwrap();

        // Refused for another reason than the one expected, or than one the runner has no
        // error for.
        for unrelated in [
            NonceIsMax,
            Type6InvalidFrameFormat,
            Type6InvalidFrameExecution,
            Type6FieldWidthExceeded,
            GasPriceOverflow,
            PriorityOverflow,
            Unsupported("TransactionException.NOT_A_LISTED_EXCEPTION".to_string()),
        ] {
            let error = run(&expecting(unpayable.clone(), unrelated.clone()))
                .await
                .expect_err("another exception");
            assert!(
                matches!(
                    &error,
                    RunnerError::UnexpectedOutcome {
                        got: Some(VMError::TxValidation(got)),
                        expected,
                    } if matches!(**got, TxValidationError::InsufficientMaxFeePerGas)
                        && *expected == [unrelated.clone()]
                ),
                "{unrelated:?}: {error:?}"
            );
        }
        // Refused when no exception is expected.
        let error = run(&unpayable).await.expect_err("an unexpected exception");
        assert!(matches!(error, RunnerError::VMError(_)), "{error:?}");
        // Not refused at all.
        let error = run(&expecting(passing_fixture().await, Type6InvalidFrameFormat))
            .await
            .expect_err("no exception");
        assert!(
            matches!(error, RunnerError::UnexpectedOutcome { got: None, .. }),
            "{error:?}"
        );
        // Refused as expected, in a block whose header is invalid: it says nothing of the
        // transaction. Its timestamp is its parent's.
        let mut setup = expecting(unpayable, InsufficientMaxFeePerGas);
        setup.env.current_timestamp = U256::zero();
        let error = run(&setup).await.expect_err("an invalid header");
        assert!(
            matches!(
                error,
                RunnerError::BlockImport(ChainError::InvalidBlock(
                    InvalidBlockError::InvalidHeader(_)
                ))
            ),
            "{error:?}"
        );
    }

    /// The exceptions of a frame transaction, and the fee overflows, are those that refuse it,
    /// alone and in the block, whether it decodes or not: a static rule it breaks, a VERIFY
    /// frame that approves nothing, and a fee of 2**128, which decodes, or of 2**256, which
    /// does not. A fee with a leading zero or none at all does not decode either, and is no
    /// overflow.
    #[tokio::test]
    async fn a_frame_transaction_is_refused_for_the_exception_that_names_its_fault() {
        use TransactionExpectedException::*;
        let valid = passing_fixture().await;
        let encoded = |shape: fn(&mut FrameTransaction)| {
            let mut tx = frame_tx();
            shape(&mut tx);
            txbytes(tx)
        };
        // With fees that no `FrameTransaction` holds.
        let with_fees = |max_fee: &[u8], priority_fee: Option<&[u8]>| {
            let tx = frame_tx();
            let mut fees = Vec::new();
            Encoder::new(&mut fees)
                .encode_bytes(max_fee)
                .encode_optional_field(&priority_fee.map(Bytes::copy_from_slice))
                .finish();
            let mut bytes = vec![TxType::Frame as u8];
            Encoder::new(&mut bytes)
                .encode_field(&tx.chain_id)
                .encode_field(&tx.nonce_keys)
                .encode_field(&tx.nonce)
                .encode_field(&tx.sender)
                .encode_field(&tx.frames)
                .encode_raw(&fees)
                .encode_field(&tx.blob_versioned_hashes)
                .finish();
            Bytes::from(bytes)
        };
        let cases: [(Bytes, &[TransactionExpectedException]); 9] = [
            (
                encoded(|tx| tx.frames[0].flags |= 0x80),
                &[Type6InvalidFrameFormat],
            ),
            (
                encoded(|tx| tx.frames[0].target = STORER),
                &[Type6InvalidFrameFormat],
            ),
            (
                encoded(|tx| {
                    tx.frames[0].flags = 0;
                    tx.frames[0].target = STORER;
                }),
                &[Type6InvalidFrameExecution],
            ),
            (
                encoded(|tx| tx.max_fee = U256::from(u128::MAX) + 1),
                &[Type6InvalidFrameFormat, GasPriceOverflow],
            ),
            (
                with_fees(&[1], Some(&[1; 33])),
                &[PriorityOverflow, Type6FieldWidthExceeded],
            ),
            (
                with_fees(&[1; 33], Some(&[1])),
                &[GasPriceOverflow, Type6FieldWidthExceeded],
            ),
            (with_fees(&[0, 1], Some(&[1])), &[]),
            (with_fees(&[1], Some(&[0, 1])), &[]),
            (with_fees(&[1], None), &[]),
        ];
        for (bytes, faults) in cases {
            for exception in [
                Type6InvalidFrameFormat,
                Type6InvalidFrameExecution,
                Type6FieldWidthExceeded,
                GasPriceOverflow,
                PriorityOverflow,
                InsufficientMaxFeePerGas,
            ] {
                let mut test = expecting(valid.clone(), exception.clone());
                test.test_cases[0].tx_bytes = bytes.clone();
                let result = run(&test).await;
                if faults.contains(&exception) {
                    assert!(result.is_ok(), "{exception:?} of {faults:?}: {result:?}");
                } else {
                    assert!(
                        matches!(
                            result,
                            Err(RunnerError::UnexpectedOutcome { .. }
                                | RunnerError::TxBytesWithoutFault { .. })
                        ),
                        "{exception:?} against {faults:?}: {result:?}"
                    );
                }
            }
        }
    }

    /// A frame transaction that does not decode, and so is in no block, passes a test of a field
    /// too wide only for an integer wider than its type, as it does outside a block.
    #[tokio::test]
    async fn an_undecodable_frame_transaction_exceeds_a_field_width_only_by_a_wide_integer() {
        let valid = passing_fixture().await;
        for (fault, tx_bytes, is_wide) in undecodable_frame_txs() {
            let mut test = expecting(
                valid.clone(),
                TransactionExpectedException::Type6FieldWidthExceeded,
            );
            test.test_cases[0].tx_bytes = tx_bytes;
            let result = run(&test).await;
            if is_wide {
                assert!(result.is_ok(), "{fault}: {result:?}");
            } else {
                assert!(
                    matches!(result, Err(RunnerError::TxBytesWithoutFault { .. })),
                    "{fault}: {result:?}"
                );
            }
        }
    }

    /// A blob transaction past the blobs a block holds is refused for either exception, and one
    /// past those a transaction may carry, which a block holds, for that alone. Before Osaka,
    /// which set the limit of a transaction, there is only the block's.
    #[tokio::test]
    async fn a_blob_transaction_exceeds_a_block_only_past_the_blobs_a_block_holds() {
        use TransactionExpectedException::*;
        for (fork, blobs, exceeds_block) in [
            ("Cancun", 7, true),
            ("Prague", 10, true),
            ("Osaka", 7, false),
            ("Osaka", 9, false),
            ("Osaka", 10, true),
        ] {
            let signer = LocalSigner::new(SecretKey::from_slice(&[0x46; 32]).unwrap());
            let mut test = frame_fixture(fork);
            let mut account = test.pre[&SENDER].clone();
            account.code = Bytes::new();
            test.pre.insert(signer.address, account);
            let case = &mut test.test_cases[0];
            case.tx_bytes = Bytes::new();
            case.secret_key = Some(H256::repeat_byte(0x46));
            case.sender = signer.address;
            case.to = TxKind::Call(Address::repeat_byte(0xaa));
            case.gas = 100_000;
            case.max_fee_per_gas = Some(100.into());
            case.max_priority_fee_per_gas = Some(1.into());
            case.max_fee_per_blob_gas = Some(100.into());
            case.blob_versioned_hashes = vec![H256::repeat_byte(0x01); blobs];
            for (exception, expected) in [
                (Type3TxBlobCountExceeded, true),
                (Type3TxMaxBlobGasAllowanceExceeded, exceeds_block),
            ] {
                let what = format!("{blobs} blobs at {fork}, {exception:?}");
                let result = run(&expecting(test.clone(), exception)).await;
                if expected {
                    assert!(result.is_ok(), "{what}: {result:?}");
                } else {
                    assert!(
                        matches!(
                            &result,
                            Err(RunnerError::UnexpectedOutcome {
                                got: Some(VMError::TxValidation(got)),
                                ..
                            }) if matches!(
                                **got,
                                TxValidationError::Type3TxBlobCountExceeded {
                                    max_blob_count: 6,
                                    ..
                                }
                            )
                        ),
                        "{what}: {result:?}"
                    );
                }
            }
        }
    }

    /// Only what block validation finds of the transaction itself counts as refusing it.
    #[test]
    fn only_a_fault_of_the_transaction_refuses_it() {
        let block = |error| ChainError::InvalidBlock(error);
        for refusal in [
            block(InvalidBlockError::InvalidTransaction("nonce".to_string())),
            block(InvalidBlockError::InvalidTransactionChainId {
                have: U256::from(2),
                want: 1,
            }),
            block(InvalidBlockError::ExceededMaxBlobNumberPerBlock),
            ChainError::InvalidTransaction("nonce".to_string()),
        ] {
            assert!(refuses_the_transaction(&refusal), "{refusal:?}");
        }
        for unrelated in [
            block(InvalidBlockHeaderError::ExcessBlobGasIncorrect.into()),
            block(InvalidBlockError::RequestsHashMismatch),
            block(InvalidBlockError::BlockAccessListHashMismatch),
            block(InvalidBlockError::ReceiptsRootMismatch),
            block(InvalidBlockError::GasUsedMismatch(1, 0)),
            block(InvalidBlockError::StateRootMismatch),
            ChainError::EvmError(EvmError::SystemContractCallFailed("empty".to_string())),
            ChainError::ParentNotFound,
        ] {
            assert!(!refuses_the_transaction(&unrelated), "{unrelated:?}");
        }
    }

    /// A frame transaction whose fault its signed bytes hold is judged by them and then
    /// refused in a block, or by them alone when they do not decode: then no transaction can
    /// be built from the fixture's fields, whose fees a frame fixture lacks, with a
    /// `secretKey` or without.
    #[tokio::test]
    async fn a_fault_of_the_signed_bytes_is_the_expected_exception() {
        use TransactionExpectedException::*;
        let with_txbytes = |mut test: Test, bytes: Bytes| {
            test.test_cases[0].tx_bytes = bytes;
            test
        };
        let valid = passing_fixture().await;
        let other_chain = with_txbytes(
            valid.clone(),
            txbytes(FrameTransaction {
                chain_id: U256::from(2),
                ..frame_tx()
            }),
        );
        run(&expecting(other_chain.clone(), InvalidChainId))
            .await
            .unwrap();
        for (test, expected) in [
            (&valid, InvalidChainId),
            (&other_chain, InvalidSignatureVrs),
        ] {
            let error = run(&expecting(test.clone(), expected))
                .await
                .expect_err("no such fault");
            assert!(
                matches!(error, RunnerError::TxBytesWithoutFault { .. }),
                "{error:?}"
            );
        }

        for secret_key in [None, Some(H256::repeat_byte(0x46))] {
            let mut undecodable = with_txbytes(valid.clone(), Bytes::from_static(&[0x06, 0xc0]));
            undecodable.test_cases[0].secret_key = secret_key;
            run(&expecting(undecodable.clone(), RlpInvalidValue))
                .await
                .unwrap();
            // It has no signature to be invalid.
            for unrelated in [NonceIsMax, InvalidSignatureVrs] {
                let error = run(&expecting(undecodable.clone(), unrelated))
                    .await
                    .expect_err("another exception");
                assert!(
                    matches!(error, RunnerError::TxBytesWithoutFault { .. }),
                    "{error:?}"
                );
            }
            let error = run(&undecodable).await.expect_err("nothing to run");
            assert!(
                matches!(&error, RunnerError::Custom(reason) if reason.contains("txbytes")),
                "{error:?}"
            );
        }
    }

    /// The block of a test whose fault its signed bytes hold carries the transaction they
    /// encode, which it is refused for, and not the one a `secretKey` beside them would sign
    /// from the fixture's fields, which is valid.
    #[tokio::test]
    async fn a_block_holds_the_faulty_transaction_the_signed_bytes_encode() {
        let signer = LocalSigner::new(SecretKey::from_slice(&[0x46; 32]).unwrap());
        let mut test = passing_fixture().await;
        let account = test.pre[&SENDER].clone();
        test.pre.insert(signer.address, account);
        let case = &mut test.test_cases[0];
        case.secret_key = Some(H256::repeat_byte(0x46));
        case.sender = signer.address;
        case.to = TxKind::Call(Address::repeat_byte(0xaa));
        case.gas = 100_000;
        case.max_fee_per_gas = Some(100.into());
        case.max_priority_fee_per_gas = Some(1.into());
        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 2,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 100,
            gas_limit: 100_000,
            to: case.to.clone(),
            ..Default::default()
        });
        tx.sign_inplace(&Signer::Local(signer)).await.unwrap();
        case.tx_bytes = tx.encode_canonical_to_vec().into();
        run(&expecting(
            test,
            TransactionExpectedException::InvalidChainId,
        ))
        .await
        .unwrap();
    }

    /// A frame transaction runs from its `txbytes` with a `secretKey` beside them as without
    /// one: its block is the same.
    #[tokio::test]
    async fn a_secret_key_beside_a_frame_transaction_changes_nothing() {
        let mut test = passing_fixture().await;
        test.test_cases[0].secret_key = Some(H256::repeat_byte(0x46));
        run(&test).await.unwrap();
    }

    /// A number wider than the header field it is meant for is an error of the fixture, not a
    /// panic of the runner.
    #[tokio::test]
    async fn a_fixture_number_too_wide_for_the_header_is_an_error() {
        let wide = U256::from(u64::MAX) + 1;
        let valid = passing_fixture().await;
        type Set = fn(&mut Env, U256);
        let fields: [(&str, Set); 5] = [
            ("slotNumber", |env, wide| env.slot_number = Some(wide)),
            ("currentExcessBlobGas", |env, wide| {
                env.current_excess_blob_gas = Some(wide)
            }),
            ("currentBaseFee", |env, wide| {
                env.current_base_fee = Some(wide)
            }),
            ("currentTimestamp", |env, wide| env.current_timestamp = wide),
            ("currentNumber", |env, wide| env.current_number = wide),
        ];
        for (field, set) in fields {
            let mut test = valid.clone();
            set(&mut test.env, wide);
            let error = run(&test).await.expect_err(field);
            assert!(
                matches!(&error, RunnerError::Custom(reason) if reason.contains(field)),
                "{field}: {error:?}"
            );
        }
        // The widest the header holds: a valid slot, and an excess blob gas no parent leads to.
        let mut test = valid.clone();
        test.env.slot_number = Some(u64::MAX.into());
        run(&test).await.unwrap();
        test.env.current_excess_blob_gas = Some(u64::MAX.into());
        run(&test).await.expect_err("no block has it");
    }

    /// A bulk run runs every case and fails when any of them did, so its exit status does.
    #[tokio::test]
    async fn a_bulk_run_fails_when_a_case_does() {
        let passing = passing_fixture().await;
        let failing = frame_fixture("Hegota");
        run_tests(vec![]).await.unwrap();
        run_tests(vec![passing.clone(), passing.clone()])
            .await
            .unwrap();
        let error = run_tests(vec![failing.clone(), passing, failing])
            .await
            .expect_err("two cases fail");
        assert!(
            matches!(
                error,
                RunnerError::FailedCases {
                    failed: 2,
                    total: 3
                }
            ),
            "{error:?}"
        );
    }
}
