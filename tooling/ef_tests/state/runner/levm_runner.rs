use crate::{
    report::{EFTestReport, EFTestReportForkResult, TestVector},
    runner::{EFTestRunnerError, InternalError},
    types::{EFTest, TransactionExpectedException},
    utils::{self, effective_gas_price},
};
use ethrex_common::utils::keccak;
use ethrex_common::{
    H256, U256,
    types::{
        AccountUpdate, EIP1559Transaction, EIP7702Transaction, Fork, Transaction, TxKind, TxType,
        tx_fields::*,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    EVMConfig, Environment,
    db::gen_db::GeneralizedDatabase,
    errors::{ExecutionReport, TxValidationError, VMError},
    tracing::LevmCallTracer,
    utils::get_base_fee_per_blob_gas,
    vm::{VM, VMType},
};
use ethrex_rlp::{encode::RLPEncode, error::RLPDecodeError};
use ethrex_vm::backends;

pub async fn run_ef_test(test: &EFTest) -> Result<EFTestReport, EFTestRunnerError> {
    // There are some tests that don't have a hash, unwrap will panic
    let hash = test
        ._info
        .generated_test_hash
        .or(test._info.hash)
        .unwrap_or_default();

    let mut ef_test_report = EFTestReport::new(
        test.name.clone(),
        test.dir.clone(),
        test._info.clone(),
        hash,
    );

    for fork in test.post.forks.keys() {
        let mut ef_test_report_fork = EFTestReportForkResult::new();

        for vector in test.transactions.keys() {
            // This is because there are some test vectors that are not valid for the current fork.
            if !test.post.has_vector_for_fork(vector, *fork) {
                continue;
            }
            match run_ef_test_tx(vector, test, fork).await {
                Ok(_) => continue,
                Err(EFTestRunnerError::VMInitializationFailed(reason)) => {
                    ef_test_report_fork.register_vm_initialization_failure(reason, *vector);
                }
                Err(EFTestRunnerError::FailedToEnsurePreState(reason)) => {
                    ef_test_report_fork.register_pre_state_validation_failure(reason, *vector);
                }
                Err(EFTestRunnerError::ExecutionFailedUnexpectedly(error)) => {
                    ef_test_report_fork.register_unexpected_execution_failure(error, *vector);
                }
                Err(EFTestRunnerError::FailedToEnsurePostState(
                    transaction_report,
                    reason,
                    levm_cache,
                )) => {
                    ef_test_report_fork.register_post_state_validation_failure(
                        *transaction_report,
                        reason,
                        *vector,
                        levm_cache,
                    );
                }
                Err(EFTestRunnerError::VMExecutionMismatch(_)) => {
                    return Err(EFTestRunnerError::Internal(InternalError::FirstRunInternal(
                        format!("VM execution mismatch errors should only happen when running with revm. This failed during levm's execution. LEVM runner {}",line!())
                            .to_owned(),
                    )));
                }
                Err(EFTestRunnerError::ExpectedExceptionDoesNotMatchReceived(reason)) => {
                    ef_test_report_fork
                        .register_post_state_validation_error_mismatch(reason, *vector);
                }
                Err(EFTestRunnerError::FailedToRevertLEVMState(reason)) => {
                    ef_test_report_fork.register_error_on_reverting_levm_state(reason, *vector);
                }
                Err(EFTestRunnerError::Internal(reason)) => {
                    return Err(EFTestRunnerError::Internal(reason));
                }
                Err(EFTestRunnerError::EIP7702ShouldNotBeCreateType) => {
                    return Err(EFTestRunnerError::Internal(InternalError::Custom(
                        format!("This case should not happen. LEVM Runner {}.", line!()).to_owned(),
                    )));
                }
                Err(EFTestRunnerError::TestsFailed) => {
                    unreachable!(
                        "An EFTestRunnerError::TestsFailed can't happen at this point. This error is only thrown in run_ef_tests under the summary flag. LEVM Runner {}.",
                        line!()
                    )
                }
            }
        }
        ef_test_report.register_fork_result(*fork, ef_test_report_fork);
    }
    Ok(ef_test_report)
}

pub async fn run_ef_test_tx(
    vector: &TestVector,
    test: &EFTest,
    fork: &Fork,
) -> Result<(), EFTestRunnerError> {
    let test_tx = test
        .transactions
        .get(vector)
        .ok_or(EFTestRunnerError::Internal(
            InternalError::FirstRunInternal(format!(
                "Failed to get transaction in run_ef_test_tx(). LEVM runner, line: {}.",
                line!()
            )),
        ))?;

    // A frame transaction (EIP-8141) has no `secretKey`, and its frames are not among the
    // `transaction` fields this runner reads, so it runs from the signed `post[].txbytes`.
    // One whose `txbytes` fail to decode is judged by the field the decoder rejected.
    let post = test.post.vector_post_value(vector, *fork);
    match Transaction::decode_canonical(&post.txbytes) {
        Ok(tx @ Transaction::FrameTransaction(_)) => {
            return run_frame_tx(&tx, vector, test, fork).await;
        }
        Err(error) if post.txbytes.first() == Some(&(TxType::Frame as u8)) => {
            return ensure_frame_decode_failure_expected(
                post.expect_exception.as_deref().unwrap_or_default(),
                &error,
            );
        }
        _ => {}
    }

    // Some transaction-validation failures are encoded only in the signed `post[].txbytes` and
    // cannot be reconstructed from the `transaction` fields: an invalid signature (no `secretKey`,
    // since no key produces a bad one) or a wrong chain id (the `transaction` object has no
    // `chainId`). The VM receives the sender/chain pre-resolved, so we validate those directly
    // from the signed bytes instead of executing.
    let expected = test
        .post
        .vector_post_value(vector, *fork)
        .expect_exception
        .unwrap_or_default();
    let needs_txbytes_validation = test_tx.secret_key.is_none()
        || expected.iter().any(|e| {
            matches!(
                e,
                TransactionExpectedException::InvalidSignatureVrs
                    | TransactionExpectedException::InvalidChainId
            )
        });
    if needs_txbytes_validation {
        return validate_from_txbytes(vector, test, fork);
    }

    let mut db = utils::load_initial_state_levm(test).await;
    // Build the tx first so it outlives the VM (the VM borrows it). The Type-4-create edge case
    // is detected here, before the VM exists, just as it was inside the old `prepare_vm_for_tx`.
    let levm_execution_result = match build_tx_for_vector(vector, test) {
        Err(EFTestRunnerError::EIP7702ShouldNotBeCreateType) => {
            Err(VMError::from(TxValidationError::Type4TxContractCreation))
        }
        Err(error) => return Err(error),
        Ok(tx) => match prepare_vm_for_tx(&tx, vector, test, fork, &mut db) {
            Err(error) => return Err(error),
            Ok(mut levm) => {
                ensure_pre_state(&levm, test)?;
                levm.execute()
            }
        },
    };

    ensure_post_state(&levm_execution_result, vector, test, fork, &mut db).await?;
    Ok(())
}

/// Runs a frame transaction (EIP-8141) decoded from `post[].txbytes`, in the environment a
/// block gives it: the origin is the transaction's own `sender`, and `GASPRICE` reports the
/// price its `max_fee` budget pays at the block's base fees.
async fn run_frame_tx(
    tx: &Transaction,
    vector: &TestVector,
    test: &EFTest,
    fork: &Fork,
) -> Result<(), EFTestRunnerError> {
    let Transaction::FrameTransaction(frame_tx) = tx else {
        return Err(EFTestRunnerError::Internal(InternalError::Custom(format!(
            "Expected a frame transaction. LEVM runner, line: {}.",
            line!()
        ))));
    };

    let config = EVMConfig::new(*fork, test.fork_blob_schedule(*fork));
    let block_excess_blob_gas = test
        .env
        .current_excess_blob_gas
        .map(|x| x.try_into().unwrap());
    let base_blob_fee_per_gas =
        get_base_fee_per_blob_gas(block_excess_blob_gas, &config).map_err(|e| {
            EFTestRunnerError::FailedToEnsurePreState(format!(
                "Failed to calculate base blob fee: {e}"
            ))
        })?;
    let base_fee_per_gas = test.env.current_base_fee.unwrap_or_default();
    // A budget below the requirement leaves the transaction invalid, which the VM reports
    // before any frame can read the price.
    let gas_price = frame_tx
        .fee_budget(base_fee_per_gas, base_blob_fee_per_gas.unwrap_or(U256::MAX))
        .map_or(base_fee_per_gas, |budget| budget.gas_price);

    let env = Environment {
        origin: frame_tx.sender,
        gas_limit: tx.gas_limit(),
        config,
        block_number: test.env.current_number.try_into().unwrap(),
        coinbase: test.env.current_coinbase,
        timestamp: test.env.current_timestamp.try_into().unwrap(),
        prev_randao: test.env.current_random,
        difficulty: test.env.current_difficulty,
        slot_number: test.env.slot_number.unwrap_or_default(),
        chain_id: U256::from(1),
        base_fee_per_gas,
        base_blob_fee_per_gas: base_blob_fee_per_gas.unwrap_or(U256::MAX),
        base_blob_fee_overflow: base_blob_fee_per_gas.is_none(),
        gas_price,
        block_excess_blob_gas,
        block_blob_gas_used: None,
        tx_blob_hashes: tx.blob_versioned_hashes(),
        tx_max_priority_fee_per_gas: tx.max_priority_fee(),
        tx_max_fee_per_gas: tx.max_fee_per_gas(),
        tx_max_fee_per_blob_gas: tx.max_fee_per_blob_gas(),
        tx_nonce: tx.nonce(),
        block_gas_limit: test.env.current_gas_limit,
        is_privileged: false,
        fee_token: None,
        disable_balance_check: false,
        disable_nonce_check: false,
        trace_eth_transfers: false,
        disable_gas_allowance_check: false,
        disable_sender_eoa_check: false,
        disable_execution_gas_cap: false,
        is_system_call: false,
    };

    let mut db = utils::load_initial_state_levm(test).await;
    let levm_execution_result = match VM::new(
        env,
        &mut db,
        tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    ) {
        Err(e) => {
            return Err(EFTestRunnerError::FailedToEnsurePreState(format!(
                "Failed to initialize VM: {e}"
            )));
        }
        Ok(mut levm) => {
            ensure_pre_state(&levm, test)?;
            levm.execute()
        }
    };

    ensure_post_state(&levm_execution_result, vector, test, fork, &mut db).await
}

/// Checks that a frame transaction (EIP-8141) whose `post[].txbytes` fail to decode was
/// expected to fail with one of the exceptions a decoding failure can stand for.
fn ensure_frame_decode_failure_expected(
    expected: &[TransactionExpectedException],
    error: &RLPDecodeError,
) -> Result<(), EFTestRunnerError> {
    if expected
        .iter()
        .any(|exception| frame_decode_error_is_expected(exception, error))
    {
        return Ok(());
    }
    Err(EFTestRunnerError::ExpectedExceptionDoesNotMatchReceived(
        format!(
            "Frame transaction failed to decode with {error:?}, which does not match expected {expected:?}"
        ),
    ))
}

/// Whether a frame transaction's decoding failure is the exception a fixture expects. The
/// decoder names the field it rejected (`Error decoding field '<name>' of type ...`), and the
/// field tells the exceptions apart: a frame or a reserved nonce key too wide for its type
/// breaks the frame format, and a fee of 2**128 or more, which the decoder says exceeds 128
/// bits, overflows the fee it names. A fee that is missing, cut short, not a canonical integer
/// or a list overflows nothing: it, like any other decoding failure, matches no exception.
pub(super) fn frame_decode_error_is_expected(
    exception: &TransactionExpectedException,
    error: &RLPDecodeError,
) -> bool {
    let RLPDecodeError::Custom(message) = error else {
        return false;
    };
    let rejected = |field: &str| message.starts_with(&format!("Error decoding field '{field}' "));
    let overflows = |field: &str| rejected(field) && message.ends_with(": exceeds 128 bits");
    match exception {
        TransactionExpectedException::Type6InvalidFrameFormat => {
            rejected("frames") || rejected("nonce_keys")
        }
        TransactionExpectedException::GasPriceOverflow => overflows("max_fee"),
        TransactionExpectedException::PriorityOverflow => overflows("max_priority_fee_per_gas"),
        _ => false,
    }
}

/// Validates a transaction whose invalidity lives only in the signed `post[].txbytes` —
/// a bad signature (`INVALID_SIGNATURE_VRS`) or a wrong chain id (`INVALID_CHAINID`). The tx is
/// decoded and checked directly: `Transaction::sender` enforces the EIP-2 low-s rule and r/s
/// range checks, and `chain_id()` is compared against the network id (1). A detected fault that
/// matches the fixture's expected exception is a pass.
fn validate_from_txbytes(
    vector: &TestVector,
    test: &EFTest,
    fork: &Fork,
) -> Result<(), EFTestRunnerError> {
    let post = test.post.vector_post_value(vector, *fork);
    let expected = post.expect_exception.unwrap_or_default();

    // Detect why the signed transaction is invalid. An undecodable payload counts as a bad
    // signature/encoding (its malformed fields can't be recovered).
    let (signature_bad, chain_id_bad) = match Transaction::decode_canonical(&post.txbytes) {
        Err(_) => (true, false),
        Ok(tx) => (
            tx.sender(&NativeCrypto).is_err(),
            tx.chain_id()
                .is_some_and(|chain_id| chain_id != U256::one()),
        ),
    };

    let matched = expected.iter().any(|e| match e {
        TransactionExpectedException::InvalidSignatureVrs => signature_bad,
        TransactionExpectedException::InvalidChainId => chain_id_bad,
        TransactionExpectedException::Other => signature_bad || chain_id_bad,
        _ => false,
    });

    if matched {
        Ok(())
    } else {
        Err(EFTestRunnerError::ExpectedExceptionDoesNotMatchReceived(
            format!(
                "txbytes validation found no matching fault (signature_bad={signature_bad}, chain_id_bad={chain_id_bad}); expected {expected:?}"
            ),
        ))
    }
}

/// Builds the concrete `Transaction` for a test vector. Split out from `prepare_vm_for_tx` so the
/// caller owns it for the VM's lifetime (`VM` borrows `&'a Transaction` rather than cloning).
pub fn build_tx_for_vector(
    vector: &TestVector,
    test: &EFTest,
) -> Result<Transaction, EFTestRunnerError> {
    let test_tx = test
        .transactions
        .get(vector)
        .ok_or(EFTestRunnerError::Internal(
            InternalError::FirstRunInternal(
                format!(
                    "Failed to get transaction in build_tx_for_vector(). LEVM runner, line: {}.",
                    line!()
                )
                .to_owned(),
            ),
        ))?;

    let access_list = test_tx
        .access_list
        .iter()
        .map(|arg| (arg.address, arg.storage_keys.clone()))
        .collect();

    // Check if the tx has the authorization_lists field implemented by eip7702.
    let authorization_list = test_tx.authorization_list.clone().map(|list| {
        list.iter()
            .map(|auth_tuple| AuthorizationTuple {
                chain_id: auth_tuple.chain_id,
                address: auth_tuple.address,
                nonce: auth_tuple.nonce,
                y_parity: auth_tuple.v,
                r_signature: auth_tuple.r,
                s_signature: auth_tuple.s,
            })
            .collect::<Vec<AuthorizationTuple>>()
    });

    let tx = match authorization_list {
        Some(list) => Transaction::EIP7702Transaction(EIP7702Transaction {
            to: match test_tx.to {
                TxKind::Call(to) => to,
                TxKind::Create => return Err(EFTestRunnerError::EIP7702ShouldNotBeCreateType),
            },
            value: test_tx.value,
            data: test_tx.data.clone(),
            access_list,
            authorization_list: list,
            gas_limit: test_tx.gas_limit,
            ..Default::default()
        }),
        None => Transaction::EIP1559Transaction(EIP1559Transaction {
            to: test_tx.to.clone(),
            value: test_tx.value,
            data: test_tx.data.clone(),
            access_list,
            gas_limit: test_tx.gas_limit,
            ..Default::default()
        }),
    };
    Ok(tx)
}

pub fn prepare_vm_for_tx<'a>(
    tx: &'a Transaction,
    vector: &TestVector,
    test: &EFTest,
    fork: &Fork,
    db: &'a mut GeneralizedDatabase,
) -> Result<VM<'a>, EFTestRunnerError> {
    let test_tx = test
        .transactions
        .get(vector)
        .ok_or(EFTestRunnerError::Internal(
            InternalError::FirstRunInternal(
                format!(
                    "Failed to get transaction in prepare_vm_for_tx(). LEVM runner, line: {}.",
                    line!()
                )
                .to_owned(),
            ),
        ))?;

    let blob_schedule = test.fork_blob_schedule(*fork);
    let config = EVMConfig::new(*fork, blob_schedule);

    let base_blob_fee_per_gas = get_base_fee_per_blob_gas(
        test.env
            .current_excess_blob_gas
            .map(|x| x.try_into().unwrap()),
        &config,
    )
    .map_err(|e| {
        EFTestRunnerError::FailedToEnsurePreState(format!("Failed to calculate base blob fee: {e}"))
    })?;

    VM::new(
        Environment {
            origin: test_tx.sender,
            gas_limit: test_tx.gas_limit,
            config,
            block_number: test.env.current_number.try_into().unwrap(),
            coinbase: test.env.current_coinbase,
            timestamp: test.env.current_timestamp.try_into().unwrap(),
            prev_randao: test.env.current_random,
            difficulty: test.env.current_difficulty,
            slot_number: test.env.slot_number.unwrap_or_default(),
            chain_id: U256::from(1),
            base_fee_per_gas: test.env.current_base_fee.unwrap_or_default(),
            base_blob_fee_per_gas: base_blob_fee_per_gas.unwrap_or(U256::MAX),
            base_blob_fee_overflow: base_blob_fee_per_gas.is_none(),
            gas_price: effective_gas_price(test, &test_tx)?,
            block_excess_blob_gas: test
                .env
                .current_excess_blob_gas
                .map(|x| x.try_into().unwrap()),
            block_blob_gas_used: None,
            tx_blob_hashes: test_tx.blob_versioned_hashes.clone(),
            tx_max_priority_fee_per_gas: test_tx.max_priority_fee_per_gas,
            tx_max_fee_per_gas: test_tx.max_fee_per_gas,
            tx_max_fee_per_blob_gas: test_tx.max_fee_per_blob_gas,
            tx_nonce: test_tx.nonce,
            block_gas_limit: test.env.current_gas_limit,
            is_privileged: false,
            fee_token: None,
            disable_balance_check: false,
            disable_nonce_check: false,
            trace_eth_transfers: false,
            disable_gas_allowance_check: false,
            disable_sender_eoa_check: false,
            disable_execution_gas_cap: false,
            is_system_call: false,
        },
        db,
        tx,
        LevmCallTracer::disabled(),
        VMType::L1, // TODO: Should we run the EF tests with L2?
        &NativeCrypto,
        None,
    )
    .map_err(|e| EFTestRunnerError::FailedToEnsurePreState(format!("Failed to initialize VM: {e}")))
}

pub fn ensure_pre_state(evm: &VM, test: &EFTest) -> Result<(), EFTestRunnerError> {
    let world_state = &evm.db.store;
    for (address, pre_value) in &test.pre.0 {
        let account_info = world_state.get_account_state(*address).map_err(|e| {
            EFTestRunnerError::Internal(InternalError::Custom(format!(
                "Failed to read account {address:#x} from world state: {e}",
            )))
        })?;
        ensure_pre_state_condition(
            account_info.nonce == pre_value.nonce,
            format!(
                "Nonce mismatch for account {address:#x}: expected {}, got {}",
                pre_value.nonce, account_info.nonce
            ),
        )?;
        ensure_pre_state_condition(
            account_info.balance == pre_value.balance,
            format!(
                "Balance mismatch for account {address:#x}: expected {}, got {}",
                pre_value.balance, account_info.balance
            ),
        )?;
        for (k, v) in &pre_value.storage {
            let storage_slot = world_state
                .get_storage_value(*address, H256::from_slice(&k.to_big_endian()))
                .unwrap();
            ensure_pre_state_condition(
                &storage_slot == v,
                format!(
                    "Storage slot mismatch for account {address:#x} at key {k:?}: expected {v}, got {storage_slot}",
                ),
            )?;
        }
        ensure_pre_state_condition(
            account_info.code_hash == keccak(pre_value.code.as_ref()),
            format!(
                "Code hash mismatch for account {address:#x}: expected {}, got {}",
                keccak(pre_value.code.as_ref()),
                account_info.code_hash
            ),
        )?;
    }
    Ok(())
}

fn ensure_pre_state_condition(
    condition: bool,
    error_reason: String,
) -> Result<(), EFTestRunnerError> {
    if !condition {
        return Err(EFTestRunnerError::FailedToEnsurePreState(error_reason));
    }
    Ok(())
}

// Exceptions not covered: RlpInvalidValue, and GasPriceOverflow and PriorityOverflow, which
// only a decoding failure raises (see `frame_decode_error_is_expected`).
pub(super) fn exception_is_expected(
    expected_exceptions: Vec<TransactionExpectedException>,
    returned_error: VMError,
) -> bool {
    let VMError::TxValidation(returned_error) = &returned_error else {
        return false;
    };
    expected_exceptions.iter().any(|exception| {
        matches!(
            (exception, returned_error.as_ref()),
            (
                TransactionExpectedException::IntrinsicGasTooLow,
                TxValidationError::IntrinsicGasTooLow
            ) | (
                TransactionExpectedException::IntrinsicGasBelowFloorGasCost,
                TxValidationError::IntrinsicGasBelowFloorGasCost
            ) | (
                // The spec raises a single InsufficientTransactionGasError for both the
                // intrinsic-gas and calldata-floor insufficiency cases (amsterdam
                // transactions.py: `Insufficient intrinsic gas` / `Insufficient calldata
                // floor`), so the TooLow vs BelowFloor distinction is finer than the spec
                // defines. Accept either spec-faithful rejection for the other's label.
                TransactionExpectedException::IntrinsicGasTooLow,
                TxValidationError::IntrinsicGasBelowFloorGasCost
            ) | (
                TransactionExpectedException::IntrinsicGasBelowFloorGasCost,
                TxValidationError::IntrinsicGasTooLow
            ) | (
                TransactionExpectedException::InsufficientAccountFunds,
                TxValidationError::InsufficientAccountFunds
            ) | (
                TransactionExpectedException::PriorityGreaterThanMaxFeePerGas,
                TxValidationError::PriorityGreaterThanMaxFeePerGas {
                    priority_fee: _,
                    max_fee_per_gas: _
                }
            ) | (
                TransactionExpectedException::GasLimitPriceProductOverflow,
                TxValidationError::GasLimitPriceProductOverflow
            ) | (
                TransactionExpectedException::SenderNotEoa,
                TxValidationError::SenderNotEOA(_)
            ) | (
                TransactionExpectedException::InsufficientMaxFeePerGas,
                TxValidationError::InsufficientMaxFeePerGas
            ) | (
                TransactionExpectedException::NonceIsMax,
                TxValidationError::NonceIsMax
            ) | (
                TransactionExpectedException::GasAllowanceExceeded,
                TxValidationError::GasAllowanceExceeded {
                    block_gas_limit: _,
                    tx_gas_limit: _
                }
            ) | (
                TransactionExpectedException::Type3TxPreFork,
                TxValidationError::Type3TxPreFork
            ) | (
                TransactionExpectedException::Type3TxBlobCountExceeded,
                TxValidationError::Type3TxBlobCountExceeded {
                    max_blob_count: _,
                    actual_blob_count: _
                } | TxValidationError::Type3TxMaxBlobGasAllowanceExceeded {
                    max_blob_count: _,
                    actual_blob_count: _
                }
            ) | (
                TransactionExpectedException::Type3TxZeroBlobs,
                TxValidationError::Type3TxZeroBlobs
            ) | (
                TransactionExpectedException::Type3TxContractCreation,
                TxValidationError::Type3TxContractCreation
            ) | (
                TransactionExpectedException::Type3TxInvalidBlobVersionedHash,
                TxValidationError::Type3TxInvalidBlobVersionedHash
            ) | (
                TransactionExpectedException::InsufficientMaxFeePerBlobGas,
                TxValidationError::InsufficientMaxFeePerBlobGas {
                    base_fee_per_blob_gas: _,
                    tx_max_fee_per_blob_gas: _,
                }
            ) | (
                TransactionExpectedException::InitcodeSizeExceeded,
                TxValidationError::InitcodeSizeExceeded {
                    max_size: _,
                    actual_size: _
                }
            ) | (
                TransactionExpectedException::Type4TxContractCreation,
                TxValidationError::Type4TxContractCreation
            ) | (
                TransactionExpectedException::TxMaxGasLimitExceeded,
                TxValidationError::TxMaxGasLimitExceeded {
                    tx_hash: _,
                    tx_gas_limit: _
                }
            ) | (
                // EIP-8141 invalidates a frame transaction during execution when no VERIFY
                // frame approves it or a proof frame's claim does not hold.
                TransactionExpectedException::Type6InvalidFrameExecution,
                TxValidationError::InvalidFrameTransaction | TxValidationError::InvalidFrameProof
            ) | (
                // A static frame rule the transaction breaks, which the error names.
                TransactionExpectedException::Type6InvalidFrameFormat,
                TxValidationError::InvalidFrameTransactionFormat(_)
            ) | (
                TransactionExpectedException::Other,
                _ //TODO: Decide whether to support more specific errors, I think this is enough.
            )
        )
    })
}

pub async fn ensure_post_state(
    levm_execution_result: &Result<ExecutionReport, VMError>,
    vector: &TestVector,
    test: &EFTest,
    fork: &Fork,
    db: &mut GeneralizedDatabase,
) -> Result<(), EFTestRunnerError> {
    let cache = db.current_accounts_state.clone();
    match levm_execution_result {
        Ok(execution_report) => {
            match test.post.vector_post_value(vector, *fork).expect_exception {
                // Execution result was successful but an exception was expected.
                Some(expected_exceptions) => {
                    let error_reason = format!("Expected exception: {expected_exceptions:?}");
                    return Err(EFTestRunnerError::FailedToEnsurePostState(
                        Box::new(execution_report.clone()),
                        error_reason,
                        cache.into_iter().collect(),
                    ));
                }
                // Execution result was successful and no exception was expected.
                None => {
                    let levm_account_updates = backends::levm::LEVM::get_state_transitions(db)
                        .map_err(|_| {
                            InternalError::Custom(
                                format!("Error at LEVM::get_state_transitions in ensure_post_state(). LEVM runner, line:{}",line!())
                                    .to_owned(),
                            )
                        })?;
                    let vector_post_value = test.post.vector_post_value(vector, *fork);

                    // 1. Compare the post-state root hash with the expected post-state root hash
                    if vector_post_value.hash != post_state_root(&levm_account_updates, test).await
                    {
                        return Err(EFTestRunnerError::FailedToEnsurePostState(
                            Box::new(execution_report.clone()),
                            format!("Post-state root mismatch. LEVM runner, line:{}", line!()),
                            cache.into_iter().collect(),
                        ));
                    }

                    // 2. Compare keccak of logs with test's expected logs hash.

                    // Do keccak of the RLP of logs
                    let keccak_logs = {
                        let logs = execution_report.logs.clone();
                        let mut encoded_logs = Vec::new();
                        logs.encode(&mut encoded_logs);
                        keccak(encoded_logs)
                    };

                    if keccak_logs != vector_post_value.logs {
                        return Err(EFTestRunnerError::FailedToEnsurePostState(
                            Box::new(execution_report.clone()),
                            format!("Logs mismatch. LEVM runner, line:{}", line!()),
                            cache.into_iter().collect(),
                        ));
                    }
                }
            }
        }
        Err(err) => {
            match test.post.vector_post_value(vector, *fork).expect_exception {
                // Execution result was unsuccessful and an exception was expected.
                Some(expected_exceptions) => {
                    if !exception_is_expected(expected_exceptions.clone(), err.clone()) {
                        let error_reason = format!(
                            "Returned exception {err:?} does not match expected {expected_exceptions:?}",
                        );
                        return Err(EFTestRunnerError::ExpectedExceptionDoesNotMatchReceived(
                            error_reason,
                        ));
                    }

                    let levm_account_updates = backends::levm::LEVM::get_state_transitions(db)
                        .map_err(|_| {
                            InternalError::Custom(
                                format!("Error at LEVM::get_state_transitions in ensure_post_state(). LEVM runner, line:{}", line!())
                                    .to_owned(),
                            )
                        })?;
                    let vector_post_value = test.post.vector_post_value(vector, *fork);

                    // Compare the post-state root hash with the expected post-state root hash to ensure levm state is correct (was reverted)
                    if vector_post_value.hash != post_state_root(&levm_account_updates, test).await
                    {
                        return Err(EFTestRunnerError::FailedToRevertLEVMState(format!(
                            "Failed to revert LEVM state. LEVM runner, line:{}",
                            line!()
                        )));
                    }
                }
                // Execution result was unsuccessful but no exception was expected.
                None => {
                    return Err(EFTestRunnerError::ExecutionFailedUnexpectedly(err.clone()));
                }
            }
        }
    };
    Ok(())
}

pub async fn post_state_root(account_updates: &[AccountUpdate], test: &EFTest) -> H256 {
    let (_initial_state, block_hash, store) = utils::load_initial_state_revm(test).await;
    let ret_account_updates_batch = store
        .apply_account_updates_batch(block_hash, account_updates)
        .unwrap()
        .unwrap();
    ret_account_updates_batch.state_trie_hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use ethrex_common::Address;
    use ethrex_rlp::structs::Encoder;

    use TransactionExpectedException::{
        GasPriceOverflow, Other, PriorityOverflow, Type6InvalidFrameExecution,
        Type6InvalidFrameFormat,
    };

    /// An RLP string of `len` bytes: past a field's width, it fails to decode as that field.
    fn wide_integer(len: usize) -> Bytes {
        Bytes::from(vec![0xff; len])
    }

    /// The RLP list of one frame whose execution gas limit is `gas_limit`.
    fn frames_with_gas_limit<G: RLPEncode>(gas_limit: G) -> Vec<u8> {
        let mut frame = Vec::new();
        Encoder::new(&mut frame)
            .encode_field(&0u64) // mode
            .encode_field(&0u64) // flags
            .encode_field(&Address::zero()) // target
            .encode_field(&(gas_limit, 0u64)) // limits
            .encode_field(&U256::zero()) // value
            .encode_field(&Bytes::new()) // data
            .finish();
        let mut frames = Vec::new();
        Encoder::new(&mut frames).encode_raw(&frame).finish();
        frames
    }

    /// A type-0x06 payload with the given RLP nonce keys, frames and fees around otherwise
    /// well-formed frame transaction fields.
    fn frame_tx_payload(nonce_keys: &[u8], frames: &[u8], fees: &[u8]) -> Vec<u8> {
        let mut payload = vec![TxType::Frame as u8];
        Encoder::new(&mut payload)
            .encode_field(&1u64) // chain_id
            .encode_raw(nonce_keys)
            .encode_field(&0u64) // nonce
            .encode_field(&Address::zero()) // sender
            .encode_raw(frames)
            .encode_raw(fees)
            .encode_field(&Vec::<H256>::new()) // blob_versioned_hashes
            .finish();
        payload
    }

    fn decode_error(payload: &[u8]) -> RLPDecodeError {
        Transaction::decode_canonical(payload).expect_err("the payload must not decode")
    }

    #[test]
    fn frame_execution_exception_matches_only_frame_execution_errors() {
        let expected = || vec![Type6InvalidFrameExecution];
        assert!(exception_is_expected(
            expected(),
            TxValidationError::InvalidFrameTransaction.into()
        ));
        assert!(exception_is_expected(
            expected(),
            TxValidationError::InvalidFrameProof.into()
        ));
        assert!(!exception_is_expected(
            expected(),
            TxValidationError::InvalidFrameTransactionFormat("nonce_keys must be empty".into())
                .into()
        ));
        assert!(!exception_is_expected(
            expected(),
            TxValidationError::InsufficientAccountFunds.into()
        ));
        assert!(!exception_is_expected(expected(), VMError::RevertOpcode));
    }

    #[test]
    fn frame_format_exception_matches_only_frame_format_errors() {
        let expected = || vec![Type6InvalidFrameFormat];
        assert!(exception_is_expected(
            expected(),
            TxValidationError::InvalidFrameTransactionFormat("nonce_keys must be empty".into())
                .into()
        ));
        assert!(!exception_is_expected(
            expected(),
            TxValidationError::InvalidFrameTransaction.into()
        ));
        assert!(!exception_is_expected(
            expected(),
            TxValidationError::InvalidFrameProof.into()
        ));
        assert!(!exception_is_expected(
            expected(),
            TxValidationError::IntrinsicGasTooLow.into()
        ));
        assert!(!exception_is_expected(expected(), VMError::RevertOpcode));
    }

    #[test]
    fn frame_decode_failure_matches_only_the_exception_its_field_names() {
        let no_keys = Vec::<U256>::new().encode_to_vec();
        let wide_key = vec![wide_integer(33)].encode_to_vec();
        let frames = frames_with_gas_limit(0u64);
        let wide_gas_frames = frames_with_gas_limit(wide_integer(9));
        let fees = (U256::zero(), U256::zero()).encode_to_vec();
        // The fees are below 2**128, so 2**128 is the first to overflow. 2**256 overflows a
        // 256-bit integer as well.
        let two_to_the = |bits: usize| Bytes::from([vec![1], vec![0; bits / 8]].concat());
        let wide_max_fee = |bits| (two_to_the(bits), U256::zero()).encode_to_vec();
        let wide_priority_fee = |bits| (U256::zero(), two_to_the(bits)).encode_to_vec();

        // The well-formed payload decodes, so each failure below comes from the field it widens.
        assert!(Transaction::decode_canonical(&frame_tx_payload(&no_keys, &frames, &fees)).is_ok());

        let cases = [
            (
                frame_tx_payload(&no_keys, &wide_gas_frames, &fees),
                Type6InvalidFrameFormat,
            ),
            (
                frame_tx_payload(&wide_key, &frames, &fees),
                Type6InvalidFrameFormat,
            ),
            (
                frame_tx_payload(&no_keys, &frames, &wide_max_fee(128)),
                GasPriceOverflow,
            ),
            (
                frame_tx_payload(&no_keys, &frames, &wide_max_fee(256)),
                GasPriceOverflow,
            ),
            (
                frame_tx_payload(&no_keys, &frames, &wide_priority_fee(128)),
                PriorityOverflow,
            ),
            (
                frame_tx_payload(&no_keys, &frames, &wide_priority_fee(256)),
                PriorityOverflow,
            ),
        ];
        for (payload, expected) in cases {
            let error = decode_error(&payload);
            for exception in [
                Type6InvalidFrameFormat,
                GasPriceOverflow,
                PriorityOverflow,
                Type6InvalidFrameExecution,
                Other,
            ] {
                let is_expected =
                    std::mem::discriminant(&exception) == std::mem::discriminant(&expected);
                assert_eq!(
                    frame_decode_error_is_expected(&exception, &error),
                    is_expected,
                    "{exception:?} against {error:?}"
                );
            }
            assert!(ensure_frame_decode_failure_expected(&[expected], &error).is_ok());
            // A decoding failure the fixture does not expect fails the case.
            assert!(ensure_frame_decode_failure_expected(&[], &error).is_err());
        }
    }

    /// A fee that fails to decode for anything but its width, one that is missing, cut short or
    /// a list, or that has a leading zero, is no fee overflow, although the error names the
    /// same field.
    #[test]
    fn a_malformed_fee_is_no_fee_overflow() {
        let no_keys = Vec::<U256>::new().encode_to_vec();
        let frames = frames_with_gas_limit(0u64);
        let leading_zero = || Bytes::from(vec![0, 1]);
        let wide_leading_zero = || Bytes::from(vec![0; 17]);
        let list = Vec::<U256>::new;
        let zero = U256::zero();
        for (fees, field, reason) in [
            // `[]`, `[1]`, and a fee of 17 bytes of which the list has two.
            (vec![0xc0], "max_fee", "InvalidLength"),
            (vec![0xc1, 1], "max_priority_fee_per_gas", "InvalidLength"),
            (vec![0xc3, 0x91, 1, 0], "max_fee", "InvalidLength"),
            (
                vec![0xc4, 1, 0x91, 1, 0],
                "max_priority_fee_per_gas",
                "InvalidLength",
            ),
            (
                (leading_zero(), zero).encode_to_vec(),
                "max_fee",
                "MalformedData",
            ),
            (
                (wide_leading_zero(), zero).encode_to_vec(),
                "max_fee",
                "MalformedData",
            ),
            ((list(), zero).encode_to_vec(), "max_fee", "UnexpectedList"),
            (
                (zero, leading_zero()).encode_to_vec(),
                "max_priority_fee_per_gas",
                "MalformedData",
            ),
            (
                (zero, wide_leading_zero()).encode_to_vec(),
                "max_priority_fee_per_gas",
                "MalformedData",
            ),
            (
                (zero, list()).encode_to_vec(),
                "max_priority_fee_per_gas",
                "UnexpectedList",
            ),
        ] {
            let error = decode_error(&frame_tx_payload(&no_keys, &frames, &fees));
            assert_eq!(
                error,
                RLPDecodeError::Custom(format!(
                    "Error decoding field '{field}' of type u128: {reason}"
                ))
            );
            for exception in [GasPriceOverflow, PriorityOverflow, Type6InvalidFrameFormat] {
                assert!(
                    !frame_decode_error_is_expected(&exception, &error),
                    "{exception:?} against {error:?}"
                );
            }
        }
    }

    #[test]
    fn unrelated_decode_failure_matches_no_frame_exception() {
        let errors = [
            // Nothing after the type byte.
            decode_error(&[TxType::Frame as u8]),
            // An empty list, which fails at the first field, `chain_id`.
            decode_error(&[TxType::Frame as u8, 0xc0]),
            // A field whose name merely starts with `max_fee`.
            RLPDecodeError::Custom(
                "Error decoding field 'max_fee_per_gas' of type primitive_types::U256: InvalidLength"
                    .to_string(),
            ),
        ];
        for error in errors {
            let expected = [
                Type6InvalidFrameFormat,
                GasPriceOverflow,
                PriorityOverflow,
                Type6InvalidFrameExecution,
                Other,
            ];
            for exception in &expected {
                assert!(
                    !frame_decode_error_is_expected(exception, &error),
                    "{exception:?} against {error:?}"
                );
            }
            assert!(ensure_frame_decode_failure_expected(&expected, &error).is_err());
        }
    }
}
