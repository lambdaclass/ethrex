use colored::Colorize;
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use secp256k1::SecretKey;

use ethrex_common::{
    U256,
    types::{
        EIP1559Transaction, EIP2930Transaction, EIP4844Transaction, EIP7702Transaction, Frame,
        LegacyTransaction, Transaction, TxKind, TxType,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    EVMConfig, Environment, tracing::LevmCallTracer, utils::get_base_fee_per_blob_gas, vm::VM,
    vm::VMType,
};
use ethrex_rlp::{
    decode::{RLPDecode, decode_bytes, decode_rlp_item, get_item_with_prefix},
    error::RLPDecodeError,
};

use crate::modules::{
    error::RunnerError,
    report::{add_test_to_report, ensure_reports_dir},
    result_check::{PostCheckResult, check_test_case_results},
    types::{
        Env, Test, TestCase, TransactionExpectedException, get_chain_config_from_fork, header_u64,
    },
    utils::{effective_gas_price, load_initial_state, required},
};

/// Runs all the tests that have been parsed.
pub async fn run_tests(tests: Vec<Test>) -> Result<(), RunnerError> {
    // Ensure reports directory exists
    ensure_reports_dir()?;
    let mut passing_tests = 0;
    let mut failing_tests = 0;
    let mut total_run = 0;

    //Test with the Fusaka tests that should pass. TODO: Once we've implemented all the Fusaka EIPs this should be removed
    //EIPs should be added as strings in the format 'eip-XXXX'
    let fusaka_eips_to_test: Vec<&str> =
        vec!["eip-7594", "eip-7939", "eip-7918", "eip-7892", "eip-7883"];

    for test in tests {
        // Fusaka EIP allowlist only applies when `_info.reference_spec` is
        // present. Fixtures without it (e.g. goevmlab-generated) bypass the
        // filter so they aren't silently dropped just because we can't read
        // the EIP list.
        if test.path.to_str().unwrap().contains("osaka")
            && let Some(spec) = test
                ._info
                .as_ref()
                .and_then(|info| info.reference_spec.as_deref())
            && !fusaka_eips_to_test.iter().any(|eip| spec.contains(eip))
        {
            continue;
        }
        run_test(
            &test,
            &mut passing_tests,
            &mut failing_tests,
            &mut total_run,
        )
        .await?;
    }
    Ok(())
}

/// Runs each individual test case (combination of <fork, transaction, post-state>) of a specific test.
pub async fn run_test(
    test: &Test,
    passing_tests: &mut usize,
    failing_tests: &mut usize,
    total_run: &mut usize,
) -> Result<(), RunnerError> {
    let mut failing_test_cases = Vec::new();
    for test_case in &test.test_cases {
        let decoded = decode_txbytes(test_case);
        if needs_txbytes_validation(test_case, decoded.as_ref()) {
            let checks_result = validate_from_txbytes(test_case, decoded.as_ref());
            if checks_result.passed {
                *passing_tests += 1;
            } else {
                failing_test_cases.push(checks_result);
                *failing_tests += 1;
            }
            *total_run += 1;
            continue;
        }

        // Setup VM for transaction.
        let (mut db, initial_block_hash, storage, genesis) =
            load_initial_state(test, &test_case.fork, true).await?;
        let tx = get_tx_from_test_case(test_case, decoded).await?;
        let env = get_vm_env_for_test(test.env, test_case, &tx)?;
        let tracer = LevmCallTracer::disabled();
        let mut vm = VM::new(env, &mut db, &tx, tracer, VMType::L1, &NativeCrypto, None)
            .map_err(RunnerError::VMError)?;

        // Execute transaction with VM.
        let execution_result = vm.execute();

        // Verify transaction execution results where the ones expected by the test case.
        let checks_result = check_test_case_results(
            &mut vm,
            initial_block_hash,
            storage,
            test_case,
            execution_result,
            genesis,
        )
        .await?;

        // If test case did not pass the checks, add it to failing test cases record (for future reporting)
        if !checks_result.passed {
            failing_test_cases.push(checks_result);
            *failing_tests += 1;
        } else {
            *passing_tests += 1;
        }
        *total_run += 1;

        print!(
            "\rTotal tests ran: {} - Total passed: {} - Total failed: {}",
            format!("{}", total_run).blue(),
            format!("{}", passing_tests).green(),
            format!("{}", failing_tests).red()
        );
    }
    add_test_to_report((test, failing_test_cases))?;

    Ok(())
}

/// Whether a test case is judged by its signed `post[].txbytes` alone instead of executed.
///
/// Some transaction-validation failures are encoded only there and cannot be reconstructed
/// from the `transaction` fields: an invalid signature (no `secretKey`, since no key produces
/// a bad one) or a wrong chain id (the `transaction` object has no `chainId`). The VM receives
/// the sender/chain pre-resolved, so those are validated directly from the signed bytes.
///
/// `decoded` is the test case's [`decode_txbytes`]. An EIP-8141 frame transaction runs from its
/// `txbytes`, with or without a `secretKey` beside them, and one that does not decode has
/// nothing to run.
pub(crate) fn needs_txbytes_validation(test_case: &TestCase, decoded: Option<&DecodedTx>) -> bool {
    // A fixture with neither `secretKey` nor `txbytes` names only its `sender`: it runs
    // unsigned from that sender, as in `get_tx_from_test_case` and geth.
    let runs = if is_frame_tx(test_case) {
        decoded.is_some_and(|decoded| decoded.is_ok())
    } else {
        test_case.secret_key.is_some() || decoded.is_none()
    };
    !runs
        || test_case
            .post
            .expected_exceptions
            .iter()
            .flatten()
            .any(|e| {
                matches!(
                    e,
                    TransactionExpectedException::InvalidSignatureVrs
                        | TransactionExpectedException::InvalidChainId
                )
            })
}

/// The transaction a test case's signed `post[].txbytes` encode, or why they encode none.
pub(crate) type DecodedTx = Result<Transaction, RLPDecodeError>;

/// Decodes the `txbytes` of a test case, `None` when its fixture has none. Each entry point
/// does it once and gives the outcome to [`needs_txbytes_validation`],
/// [`validate_from_txbytes`] and [`get_tx_from_test_case`], so every step treats the case as
/// the same transaction.
pub(crate) fn decode_txbytes(test_case: &TestCase) -> Option<DecodedTx> {
    (!test_case.tx_bytes.is_empty()).then(|| Transaction::decode_canonical(&test_case.tx_bytes))
}

/// Whether the `txbytes` of a test case are an EIP-8141 frame transaction's, whether or not
/// they decode. Only they hold what it is made of, not the fixture's `transaction` fields.
pub(crate) fn is_frame_tx(test_case: &TestCase) -> bool {
    test_case.tx_bytes.first() == Some(&(TxType::Frame as u8))
}

/// Validates a transaction whose invalidity lives only in the signed `post[].txbytes`, which
/// `decoded` is the [`decode_txbytes`] of: a bad signature (`INVALID_SIGNATURE_VRS`), a wrong
/// chain id (`INVALID_CHAINID`), or bytes that encode no transaction (see
/// [`decode_error_is_expected`]). `Transaction::sender` enforces the EIP-2 low-s rule and r/s
/// range checks, and `chain_id()` is compared against the network id (1). A detected fault that
/// matches the fixture's expected exception is a pass.
pub(crate) fn validate_from_txbytes(
    test_case: &TestCase,
    decoded: Option<&DecodedTx>,
) -> PostCheckResult {
    let expected = test_case
        .post
        .expected_exceptions
        .clone()
        .unwrap_or_default();

    let passed = expected.iter().any(|exception| match decoded {
        // No signed bytes, so no fault in them.
        None => false,
        Some(Err(error)) => decode_error_is_expected(exception, error, &test_case.tx_bytes),
        Some(Ok(tx)) => match exception {
            TransactionExpectedException::InvalidSignatureVrs => tx.sender(&NativeCrypto).is_err(),
            TransactionExpectedException::InvalidChainId => tx
                .chain_id()
                .is_some_and(|chain_id| chain_id != U256::one()),
            _ => false,
        },
    });

    PostCheckResult {
        fork: test_case.fork,
        vector: test_case.vector,
        passed,
        exception_diff: (!passed).then_some((expected, None)),
        ..Default::default()
    }
}

/// Whether `error`, which a test case's `tx_bytes` fail to decode with, is the `exception` its
/// fixture expects.
///
/// Any such failure is an invalid RLP value. Otherwise the field the decoder rejected tells the
/// exceptions apart (see [`rejected_field`]). A signature is at fault only when it is that
/// field: a frame transaction has none, so failing to decode is never an invalid signature of
/// it. A fee overflows, and a field of a frame transaction exceeds its width, only by an integer
/// too wide for its type, not by one that is malformed, cut short or missing. The decoder says so
/// itself of a frame transaction's fee, of 2**128 or more.
fn decode_error_is_expected(
    exception: &TransactionExpectedException,
    error: &RLPDecodeError,
    tx_bytes: &[u8],
) -> bool {
    if *exception == TransactionExpectedException::RlpInvalidValue {
        return true;
    }
    let Some(field) = rejected_field(error) else {
        return false;
    };
    let is_frame = tx_bytes.first() == Some(&(TxType::Frame as u8));
    // Of any integer but a frame transaction's fee, the decoder has the same error when it is too
    // wide for its type and when it is cut short, missing or of a wrong fixed length: the bytes
    // tell which it is.
    let reason = if is_frame && ["max_fee", "max_priority_fee_per_gas"].contains(&field) {
        "exceeds 128 bits".to_string()
    } else {
        RLPDecodeError::InvalidLength.to_string()
    };
    let too_wide = error.to_string().ends_with(&format!(": {reason}"))
        && rejected_integer(tx_bytes, field)
            .is_some_and(|(integer, width)| is_wider_than(integer, width));
    match exception {
        TransactionExpectedException::InvalidSignatureVrs => [
            "signature_y_parity",
            "signature_r",
            "signature_s",
            "v",
            "r",
            "s",
        ]
        .contains(&field),
        TransactionExpectedException::GasPriceOverflow => {
            too_wide && ["max_fee", "max_fee_per_gas", "gas_price"].contains(&field)
        }
        TransactionExpectedException::PriorityOverflow => {
            too_wide && field == "max_priority_fee_per_gas"
        }
        TransactionExpectedException::Type6InvalidFrameFormat => {
            is_frame && ["frames", "nonce_keys", "nonce"].contains(&field)
        }
        // Whichever integer it is, the ones in its lists included.
        TransactionExpectedException::Type6FieldWidthExceeded => is_frame && too_wide,
        _ => false,
    }
}

/// The field a decoder rejected, which its `error` names: `Error decoding field '<name>' of
/// type ...`. In a list of structs that is the list, and the rest of the error names the field
/// of the struct.
fn rejected_field(error: &RLPDecodeError) -> Option<&str> {
    let RLPDecodeError::Custom(message) = error else {
        return None;
    };
    let (field, _) = message
        .strip_prefix("Error decoding field '")?
        .split_once('\'')?;
    Some(field)
}

/// The RLP of the integer that keeps `field` of the transaction in `tx_bytes` from decoding,
/// the field itself or the first in it that does not decode, and the width of its type in
/// bytes. `None` when that is no integer, or when it, or a list it is in, is cut short or
/// missing.
///
/// The types are the protocol's: a fee is a `uint256`, also one ethrex reads as 64 bits, and a
/// `uint128` in a frame transaction.
fn rejected_integer<'a>(tx_bytes: &'a [u8], field: &str) -> Option<(&'a [u8], usize)> {
    let (tx_type, typed) = tx_bytes.split_first()?;
    let integer = match (TxType::from_u8(*tx_type), field) {
        // A legacy transaction has no type: its bytes are the list itself.
        (None, "gas_price") => (item(tx_bytes, 1)?, 32),
        (Some(TxType::EIP2930), "gas_price") => (item(typed, 2)?, 32),
        (Some(TxType::EIP1559 | TxType::EIP4844 | TxType::EIP7702), "max_priority_fee_per_gas") => {
            (item(typed, 2)?, 32)
        }
        (Some(TxType::EIP1559 | TxType::EIP4844 | TxType::EIP7702), "max_fee_per_gas") => {
            (item(typed, 3)?, 32)
        }
        (Some(TxType::Frame), "chain_id") => (item(typed, 0)?, 32),
        (Some(TxType::Frame), "nonce_keys") => {
            let (key, _) = first_undecodable::<U256>(item(typed, 1)?)?;
            (key, 32)
        }
        (Some(TxType::Frame), "nonce") => (item(typed, 2)?, 8),
        (Some(TxType::Frame), "frames") => {
            let (frame, error) = first_undecodable::<Frame>(item(typed, 4)?)?;
            match rejected_field(&error)? {
                "mode" => (item(frame, 0)?, 8),
                "flags" => (item(frame, 1)?, 8),
                // The execution gas limit, then the state gas limit.
                "limits" => {
                    let (limit, _) = first_undecodable::<u64>(item(frame, 3)?)?;
                    (limit, 8)
                }
                "value" => (item(frame, 4)?, 32),
                _ => return None,
            }
        }
        // The two fees of a frame transaction are a list of their own.
        (Some(TxType::Frame), "max_fee") => (item(item(typed, 5)?, 0)?, 16),
        (Some(TxType::Frame), "max_priority_fee_per_gas") => (item(item(typed, 5)?, 1)?, 16),
        _ => return None,
    };
    Some(integer)
}

/// Whether `rlp` is an integer of more than `width` bytes, whole and in its canonical form,
/// without a leading zero.
fn is_wider_than(rlp: &[u8], width: usize) -> bool {
    decode_bytes(rlp).is_ok_and(|(bytes, _)| bytes.len() > width && bytes.first() != Some(&0))
}

/// The items of an RLP list, `None` when it is cut short or an RLP string.
fn items(list: &[u8]) -> Option<&[u8]> {
    let (is_list, items, _) = decode_rlp_item(list).ok()?;
    is_list.then_some(items)
}

/// The RLP of the item at `position` of an RLP list.
fn item(list: &[u8], position: usize) -> Option<&[u8]> {
    let mut items = items(list)?;
    for _ in 0..position {
        (_, items) = get_item_with_prefix(items).ok()?;
    }
    let (item, _) = get_item_with_prefix(items).ok()?;
    Some(item)
}

/// The RLP of the first item of an RLP list that does not decode as a `T`, and why it does not.
fn first_undecodable<T: RLPDecode>(list: &[u8]) -> Option<(&[u8], RLPDecodeError)> {
    let mut items = items(list)?;
    loop {
        let (item, rest) = get_item_with_prefix(items).ok()?;
        if let Err(error) = T::decode(item) {
            return Some((item, error));
        }
        items = rest;
    }
}

/// Gets the enviroment needed to prepare the VM for `tx`, the transaction of `test_case` (see
/// [`get_tx_from_test_case`]). An EIP-8141 frame transaction's sender, limits, nonce, fees and
/// blobs are those it encodes, as in block execution; another transaction's come from the
/// fixture's fields.
pub fn get_vm_env_for_test(
    test_env: Env,
    test_case: &TestCase,
    tx: &Transaction,
) -> Result<Environment, RunnerError> {
    // The blob schedule comes from the fork's chain config, as block execution
    // derives it (`EVMConfig::new_from_chain_config`), so forks that inherit a
    // BPO schedule (Amsterdam inherits BPO2's) get it.
    let blob_schedule = get_chain_config_from_fork(&test_case.fork)
        .get_fork_blob_schedule(test_env.current_timestamp.try_into().unwrap_or(u64::MAX))
        .unwrap_or_else(|| EVMConfig::canonical_values(test_case.fork));
    let config = EVMConfig::new(test_case.fork, blob_schedule);
    let block_excess_blob_gas = test_env
        .current_excess_blob_gas
        .map(|excess| header_u64("currentExcessBlobGas", excess))
        .transpose()?;
    let base_blob_fee_per_gas = get_base_fee_per_blob_gas(block_excess_blob_gas, &config)
        .map_err(|e| RunnerError::Custom(format!("Failed to get blob base fee: {e}")))?;
    let base_blob_fee_overflow = base_blob_fee_per_gas.is_none();
    let base_blob_fee_per_gas = base_blob_fee_per_gas.unwrap_or(U256::MAX);
    let base_fee_per_gas = test_env.current_base_fee.unwrap_or_default();
    let gas_price = match tx {
        // As in block execution: the price the `max_fee` budget pays at the block's base
        // fees. A budget below the requirement leaves the transaction invalid, which the
        // VM reports before any frame can read the price.
        Transaction::FrameTransaction(tx) => tx
            .fee_budget(base_fee_per_gas, base_blob_fee_per_gas)
            .map_or(base_fee_per_gas, |budget| budget.gas_price),
        _ => effective_gas_price(&test_env, test_case)?,
    };
    let mut env = Environment {
        origin: test_case.sender,
        gas_limit: test_case.gas,
        config,
        block_number: header_u64("currentNumber", test_env.current_number)?,
        coinbase: test_env.current_coinbase,
        timestamp: header_u64("currentTimestamp", test_env.current_timestamp)?,
        prev_randao: test_env.current_random,
        difficulty: test_env.current_difficulty,
        slot_number: test_env.slot_number.unwrap_or_default(),
        chain_id: U256::from(1),
        base_fee_per_gas,
        base_blob_fee_per_gas,
        base_blob_fee_overflow,
        gas_price,
        block_excess_blob_gas,
        block_blob_gas_used: None,
        tx_blob_hashes: test_case.blob_versioned_hashes.clone(),
        tx_max_priority_fee_per_gas: test_case.max_priority_fee_per_gas,
        tx_max_fee_per_gas: test_case.max_fee_per_gas,
        tx_max_fee_per_blob_gas: test_case.max_fee_per_blob_gas,
        tx_nonce: test_case.nonce,
        block_gas_limit: test_env.current_gas_limit,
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
    if let Transaction::FrameTransaction(frame_tx) = tx {
        env.origin = frame_tx.sender;
        env.gas_limit = tx.gas_limit();
        env.tx_nonce = tx.nonce();
        env.tx_blob_hashes = tx.blob_versioned_hashes();
        env.tx_max_priority_fee_per_gas = tx.max_priority_fee();
        env.tx_max_fee_per_gas = tx.max_fee_per_gas();
        env.tx_max_fee_per_blob_gas = tx.max_fee_per_blob_gas();
    }
    Ok(env)
}

/// Constructs the transaction that will be executed in a specific test case, whose
/// [`decode_txbytes`] is `decoded`: a frame transaction runs as decoded, whatever the
/// fixture's `transaction` fields hold.
pub(crate) async fn get_tx_from_test_case(
    test_case: &TestCase,
    decoded: Option<DecodedTx>,
) -> Result<Transaction, RunnerError> {
    // Transaction-validation tests (no `secretKey`) carry the already-signed transaction —
    // including its deliberately invalid signature — only in `tx_bytes`. Run it as decoded
    // instead of rebuilding and re-signing from the `transaction` fields. A fixture with
    // neither names only its `sender`; like geth, run it unsigned from that sender (the VM
    // takes the sender from the environment, not from the signature).
    if let Some(decoded) = decoded
        && (is_frame_tx(test_case) || test_case.secret_key.is_none())
    {
        return decoded
            .map_err(|e| RunnerError::Custom(format!("failed to decode txbytes: {e:?}")));
    }

    let mut tx = tx_from_fields(test_case)?;
    // Sign transaction using sender's private key; signature-validation tests are handled
    // by `check_signature_only`.
    let Some(secret_key) = test_case.secret_key else {
        return Ok(tx);
    };
    let sk = SecretKey::from_slice(secret_key.as_bytes())
        .map_err(|e| RunnerError::Custom(format!("invalid secretKey: {e}")))?;
    let signer = Signer::Local(LocalSigner::new(sk));
    tx.sign_inplace(&signer)
        .await
        .expect("Signing shouldn't fail");
    Ok(tx)
}

/// The unsigned transaction the fixture's `transaction` fields describe, as geth's state-test
/// runner builds its message from them (it uses `txbytes` only to recover and check the sender).
/// The VM takes the sender from the environment, so the signature does not affect execution.
pub fn tx_from_fields(test_case: &TestCase) -> Result<Transaction, RunnerError> {
    let value = test_case.value;
    let data = test_case.data.clone();
    let nonce = test_case.nonce;
    let to = test_case.to.clone();
    let chain_id = 1; // It's actually in the test config but it's always 1 I believe.
    let fee = |field: &str, value: Option<U256>| header_u64(field, required(field, value)?);
    let access_list = test_case
        .access_list
        .iter()
        .map(|list_item| (list_item.address, list_item.storage_keys.clone()))
        .collect();

    let tx = if let Some(list) = &test_case.authorization_list {
        Transaction::EIP7702Transaction(EIP7702Transaction {
            to: match to {
                TxKind::Call(to) => to,
                TxKind::Create => return Err(RunnerError::EIP7702ShouldNotBeCreateType),
            },
            value,
            data,
            access_list,
            authorization_list: list
                .iter()
                .map(|auth_tuple| auth_tuple.clone().into_authorization_tuple())
                .collect(),
            chain_id,
            nonce,
            max_priority_fee_per_gas: fee(
                "maxPriorityFeePerGas",
                test_case.max_priority_fee_per_gas,
            )?,
            max_fee_per_gas: fee("maxFeePerGas", test_case.max_fee_per_gas)?,
            gas_limit: test_case.gas,
            ..Default::default()
        })
    } else if let Some(max_fee_per_blob_gas) = test_case.max_fee_per_blob_gas {
        Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: fee(
                "maxPriorityFeePerGas",
                test_case.max_priority_fee_per_gas,
            )?,
            max_fee_per_gas: fee("maxFeePerGas", test_case.max_fee_per_gas)?,
            gas: test_case.gas,
            to: match to {
                TxKind::Call(to) => to,
                TxKind::Create => return Err(RunnerError::EIP7702ShouldNotBeCreateType), //TODO: See what to do with this. Maybe we want to get rid of the error and skip the test.
            },
            value,
            data,
            access_list,
            max_fee_per_blob_gas,
            blob_versioned_hashes: test_case.blob_versioned_hashes.clone(),
            ..Default::default()
        })
    } else if test_case.max_priority_fee_per_gas.is_some() && test_case.max_fee_per_gas.is_some() {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: fee(
                "maxPriorityFeePerGas",
                test_case.max_priority_fee_per_gas,
            )?,
            max_fee_per_gas: fee("maxFeePerGas", test_case.max_fee_per_gas)?,
            gas_limit: test_case.gas,
            to,
            value,
            data,
            access_list,
            ..Default::default()
        })
    } else if !test_case.access_list.is_empty() {
        // TODO: This will work, ideally Vec<something> should be Option<Vec<something>> so that we can tell if the field exists or not...
        Transaction::EIP2930Transaction(EIP2930Transaction {
            chain_id,
            nonce,
            gas_price: required("gasPrice", test_case.gas_price)?,
            gas_limit: test_case.gas,
            to,
            value,
            data,
            access_list,
            ..Default::default()
        })
    } else {
        Transaction::LegacyTransaction(LegacyTransaction {
            nonce,
            gas_price: required("gasPrice", test_case.gas_price)?,
            gas: test_case.gas,
            to,
            value,
            data,
            ..Default::default()
        })
    };
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_fixtures::{
        SENDER, frame_fixture, frame_tx, rlp_list, txbytes, undecodable_frame_txs,
    };
    use ethrex_common::{Address, Bytes, H256, types::FrameTransaction};
    use ethrex_rlp::{encode::RLPEncode, structs::Encoder};

    /// A frame transaction and the environment it runs in are both those its `txbytes` encode,
    /// with a `secretKey` beside them, which could sign the fixture's fields, or without.
    #[tokio::test]
    async fn a_frame_transaction_and_its_environment_come_from_its_txbytes() {
        let test = frame_fixture("Hegota");
        let encoded = FrameTransaction {
            nonce: 5,
            blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
            ..frame_tx()
        };
        for secret_key in [None, Some(H256::repeat_byte(0x46))] {
            let mut case = test.test_cases[0].clone();
            case.tx_bytes = txbytes(encoded.clone());
            case.secret_key = secret_key;
            // What the fixture's fields say is not what runs.
            case.sender = Address::repeat_byte(0x99);
            case.gas = 1;

            let decoded = decode_txbytes(&case);
            assert!(!needs_txbytes_validation(&case, decoded.as_ref()));
            let tx = get_tx_from_test_case(&case, decoded).await.unwrap();
            assert_eq!(tx, Transaction::FrameTransaction(encoded.clone()));
            let env = get_vm_env_for_test(test.env, &case, &tx).unwrap();
            assert_eq!(env.origin, SENDER);
            assert_eq!(env.gas_limit, tx.gas_limit());
            assert_eq!(env.tx_nonce, 5);
            assert_eq!(env.tx_blob_hashes, encoded.blob_versioned_hashes);
            assert_eq!(env.gas_price, U256::from(8));
        }
    }

    /// `txbytes` of a frame transaction that do not decode are judged as such, and never give
    /// way to a transaction built from the fixture's fields.
    #[tokio::test]
    async fn an_undecodable_frame_transaction_stays_one() {
        for secret_key in [None, Some(H256::repeat_byte(0x46))] {
            let mut case = frame_fixture("Hegota").test_cases.remove(0);
            case.secret_key = secret_key;
            case.tx_bytes.truncate(2);
            let decoded = decode_txbytes(&case);
            assert!(matches!(decoded, Some(Err(_))), "{decoded:?}");
            assert!(needs_txbytes_validation(&case, decoded.as_ref()));
            // It has the fault of bytes that hold no transaction, and no other: it has no
            // signature to be invalid.
            for (expected, passes) in [
                (TransactionExpectedException::RlpInvalidValue, true),
                (TransactionExpectedException::InvalidSignatureVrs, false),
                (TransactionExpectedException::InvalidChainId, false),
                (TransactionExpectedException::NonceIsMax, false),
            ] {
                let what = format!("{expected:?}");
                case.post.expected_exceptions = Some(vec![expected]);
                assert_eq!(
                    validate_from_txbytes(&case, decoded.as_ref()).passed,
                    passes,
                    "{what}"
                );
            }
            let error = get_tx_from_test_case(&case, decoded)
                .await
                .expect_err("nothing to run");
            assert!(
                matches!(&error, RunnerError::Custom(reason) if reason.contains("txbytes")),
                "{error:?}"
            );
        }
    }

    /// The steps after decoding judge and run the transaction they are handed, and never
    /// decode the `txbytes` again: the ones here are cut short once decoded.
    #[tokio::test]
    async fn txbytes_are_decoded_once() {
        let mut case = frame_fixture("Hegota").test_cases.remove(0);
        case.tx_bytes = txbytes(FrameTransaction {
            chain_id: U256::from(2),
            ..frame_tx()
        });
        let decoded = decode_txbytes(&case);
        case.tx_bytes.truncate(2);
        assert!(!needs_txbytes_validation(&case, decoded.as_ref()));
        case.post.expected_exceptions = Some(vec![TransactionExpectedException::InvalidChainId]);
        assert!(needs_txbytes_validation(&case, decoded.as_ref()));
        assert!(validate_from_txbytes(&case, decoded.as_ref()).passed);
        let tx = get_tx_from_test_case(&case, decoded).await.unwrap();
        assert_eq!(tx.chain_id(), Some(U256::from(2)));
    }

    /// A case without `txbytes` has no fault in them, whichever it expects.
    #[test]
    fn a_case_without_txbytes_has_no_fault_in_them() {
        let mut case = frame_fixture("Hegota").test_cases.remove(0);
        case.tx_bytes = Bytes::new();
        let decoded = decode_txbytes(&case);
        assert!(decoded.is_none());
        case.post.expected_exceptions = Some(vec![
            TransactionExpectedException::InvalidSignatureVrs,
            TransactionExpectedException::InvalidChainId,
            TransactionExpectedException::RlpInvalidValue,
        ]);
        assert!(!validate_from_txbytes(&case, decoded.as_ref()).passed);
    }

    /// An RLP string of `len` bytes: past a field's width, it fails to decode as that field.
    fn wide_integer(len: usize) -> Bytes {
        vec![0xff; len].into()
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

    /// The `txbytes` of a frame transaction with these RLP nonce keys, nonce, frames and fees.
    fn frame_payload(nonce_keys: &[u8], nonce: &[u8], frames: &[u8], fees: &[u8]) -> Vec<u8> {
        let mut payload = vec![TxType::Frame as u8];
        Encoder::new(&mut payload)
            .encode_field(&1u64) // chain_id
            .encode_raw(nonce_keys)
            .encode_raw(nonce)
            .encode_field(&Address::zero()) // sender
            .encode_raw(frames)
            .encode_raw(fees)
            .encode_field(&Vec::<H256>::new()) // blob_versioned_hashes
            .finish();
        payload
    }

    /// A frame transaction that does not decode for a field too wide for its type is the
    /// exception that names the field, or the width, and no other.
    #[test]
    fn a_field_too_wide_to_decode_is_the_exception_that_names_it() {
        use TransactionExpectedException::*;
        let no_keys = Vec::<U256>::new().encode_to_vec();
        let nonce = 0u64.encode_to_vec();
        let frames = frames_with_gas_limit(0u64);
        let fees = (U256::zero(), U256::zero()).encode_to_vec();
        // The well-formed payload decodes, so each failure below comes from the field it widens.
        let well_formed = frame_payload(&no_keys, &nonce, &frames, &fees);
        assert!(Transaction::decode_canonical(&well_formed).is_ok());

        let wide_key = vec![wide_integer(33)].encode_to_vec();
        let wide_nonce = wide_integer(9).encode_to_vec();
        let wide_gas = frames_with_gas_limit(wide_integer(9));
        let wide_max_fee = (wide_integer(17), U256::zero()).encode_to_vec();
        let wide_priority_fee = (U256::zero(), wide_integer(17)).encode_to_vec();
        for (payload, named) in [
            (
                frame_payload(&wide_key, &nonce, &frames, &fees),
                Type6InvalidFrameFormat,
            ),
            (
                frame_payload(&no_keys, &wide_nonce, &frames, &fees),
                Type6InvalidFrameFormat,
            ),
            (
                frame_payload(&no_keys, &nonce, &wide_gas, &fees),
                Type6InvalidFrameFormat,
            ),
            (
                frame_payload(&no_keys, &nonce, &frames, &wide_max_fee),
                GasPriceOverflow,
            ),
            (
                frame_payload(&no_keys, &nonce, &frames, &wide_priority_fee),
                PriorityOverflow,
            ),
        ] {
            let error = Transaction::decode_canonical(&payload).expect_err("a field too wide");
            for exception in [
                Type6InvalidFrameFormat,
                Type6InvalidFrameExecution,
                GasPriceOverflow,
                PriorityOverflow,
                InvalidSignatureVrs,
                InvalidChainId,
                InsufficientMaxFeePerGas,
                Unsupported("TransactionException.NOT_A_LISTED_EXCEPTION".to_string()),
            ] {
                assert_eq!(
                    decode_error_is_expected(&exception, &error, &payload),
                    exception == named,
                    "{exception:?} against {error:?}"
                );
            }
            for exception in [Type6FieldWidthExceeded, RlpInvalidValue] {
                assert!(
                    decode_error_is_expected(&exception, &error, &payload),
                    "{exception:?} against {error:?}"
                );
            }
        }

        // A payload cut short is an invalid value, and too wide in no field.
        for payload in [&[0x06][..], &[0x06, 0xc0]] {
            let error = Transaction::decode_canonical(payload).expect_err("cut short");
            assert!(decode_error_is_expected(&RlpInvalidValue, &error, payload));
            for exception in [
                Type6InvalidFrameFormat,
                Type6FieldWidthExceeded,
                GasPriceOverflow,
                PriorityOverflow,
                InvalidSignatureVrs,
            ] {
                assert!(
                    !decode_error_is_expected(&exception, &error, payload),
                    "{exception:?} against {error:?}"
                );
            }
        }
    }

    /// A frame transaction exceeds the width of a field only by an integer too wide for its
    /// type, in one of its lists or outside them. A field missing, cut short, malformed or of a
    /// wrong fixed length keeps it from decoding too, and is an invalid value alone.
    #[test]
    fn only_an_integer_too_wide_for_its_type_exceeds_a_field_width() {
        use TransactionExpectedException::*;
        for (fault, tx_bytes, is_wide) in undecodable_frame_txs() {
            let mut case = frame_fixture("Hegota").test_cases.remove(0);
            case.tx_bytes = tx_bytes;
            let decoded = decode_txbytes(&case);
            assert!(matches!(decoded, Some(Err(_))), "{fault}: {decoded:?}");
            assert!(needs_txbytes_validation(&case, decoded.as_ref()), "{fault}");
            for (exception, passes) in [(Type6FieldWidthExceeded, is_wide), (RlpInvalidValue, true)]
            {
                let what = format!("{exception:?} of {fault}: {decoded:?}");
                case.post.expected_exceptions = Some(vec![exception]);
                assert_eq!(
                    validate_from_txbytes(&case, decoded.as_ref()).passed,
                    passes,
                    "{what}"
                );
            }
        }
    }

    /// A fee overflows only as an integer past the bytes of its type, 16 in a frame transaction
    /// and 32 in any other: one with a leading zero, whether it fits the type or not, one in no
    /// minimal form, a list, one cut short and one missing do not decode either, and are invalid
    /// values alone. So is one that fits the type and not the 64 bits ethrex reads some fees as.
    #[test]
    fn only_a_fee_too_wide_for_its_type_overflows() {
        use TransactionExpectedException::*;
        let zero = 0u64.encode_to_vec();
        let no_items = rlp_list(&[]);
        let frames = frames_with_gas_limit(0u64);
        let frame_fields = [
            &zero,
            &no_items,
            &zero,
            &Address::zero().encode_to_vec(),
            &frames,
        ]
        .map(Clone::clone);
        // The `txbytes` of a transaction of `tx_type` whose items are `fields`, or, for a frame
        // transaction, whose fees are.
        let encoded = |tx_type: TxType, fields: &[Vec<u8>]| match tx_type {
            TxType::Legacy => rlp_list(fields),
            TxType::Frame => {
                let fields = [&frame_fields[..], &[rlp_list(fields)]].concat();
                [vec![tx_type as u8], rlp_list(&fields)].concat()
            }
            _ => [vec![tx_type as u8], rlp_list(fields)].concat(),
        };
        // Each type's fees, by how many items come before them, with the bytes ethrex reads and
        // those of the fee's type.
        for (tx_type, before, read, width, overflow) in [
            (TxType::Legacy, 1, 32, 32, GasPriceOverflow),
            (TxType::EIP2930, 2, 32, 32, GasPriceOverflow),
            (TxType::EIP1559, 2, 8, 32, PriorityOverflow),
            (TxType::EIP1559, 3, 8, 32, GasPriceOverflow),
            (TxType::EIP4844, 2, 8, 32, PriorityOverflow),
            (TxType::EIP4844, 3, 8, 32, GasPriceOverflow),
            (TxType::EIP7702, 2, 8, 32, PriorityOverflow),
            (TxType::EIP7702, 3, 8, 32, GasPriceOverflow),
            (TxType::Frame, 0, 16, 16, GasPriceOverflow),
            (TxType::Frame, 1, 16, 16, PriorityOverflow),
        ] {
            let leading_zero = |len: usize| {
                let mut bytes = vec![0xff; len];
                bytes[0] = 0;
                Bytes::from(bytes).encode_to_vec()
            };
            // One byte short of what its prefix announces.
            let mut cut_short = wide_integer(width + 1).encode_to_vec();
            cut_short.pop();
            // The narrowest and the widest that fit the type and not what ethrex reads.
            let unread = [read + 1, width]
                .into_iter()
                .filter(|_| read < width)
                .map(|len| wide_integer(len).encode_to_vec());
            for (fee, is_wide) in [
                (wide_integer(width + 1).encode_to_vec(), true),
                (wide_integer(33).encode_to_vec(), true),
                (wide_integer(62).encode_to_vec(), true),
                (leading_zero(2), false),
                (leading_zero(width), false),
                (leading_zero(width + 1), false),
                (vec![0x81, 0x01], false),
                (rlp_list(&[]), false),
                (rlp_list(&[wide_integer(width + 1).encode_to_vec()]), false),
                (cut_short, false),
                (vec![], false),
            ]
            .into_iter()
            .chain(unread.map(|fee| (fee, false)))
            {
                let mut fields = vec![zero.clone(); before];
                fields.push(fee);
                let tx_bytes = encoded(tx_type, &fields);
                let error = Transaction::decode_canonical(&tx_bytes).expect_err("no such fee");
                for (exception, expected) in [
                    (GasPriceOverflow, is_wide && overflow == GasPriceOverflow),
                    (PriorityOverflow, is_wide && overflow == PriorityOverflow),
                    (Type6FieldWidthExceeded, is_wide && tx_type == TxType::Frame),
                    (RlpInvalidValue, true),
                ] {
                    assert_eq!(
                        decode_error_is_expected(&exception, &error, &tx_bytes),
                        expected,
                        "{exception:?} of {tx_type:?} {tx_bytes:02x?}: {error:?}"
                    );
                }
            }
        }
    }

    /// Another type's transaction fails to decode as an invalid signature only for a
    /// signature field, here an `r` of 33 bytes.
    #[test]
    fn only_an_undecodable_signature_is_an_invalid_one() {
        let encoded = |chain_id: Bytes, r: Bytes| {
            let mut payload = vec![TxType::EIP1559 as u8];
            Encoder::new(&mut payload)
                .encode_field(&chain_id)
                .encode_field(&0u64) // nonce
                .encode_field(&0u64) // max_priority_fee_per_gas
                .encode_field(&0u64) // max_fee_per_gas
                .encode_field(&0u64) // gas_limit
                .encode_field(&Address::zero()) // to
                .encode_field(&U256::zero()) // value
                .encode_field(&Bytes::new()) // data
                .encode_field(&Vec::<(Address, Vec<H256>)>::new()) // access_list
                .encode_field(&0u64) // signature_y_parity
                .encode_field(&r)
                .encode_field(&U256::one()) // s
                .finish();
            payload
        };
        let one = Bytes::from_static(&[1]);
        assert!(Transaction::decode_canonical(&encoded(one.clone(), one.clone())).is_ok());
        for (payload, invalid_signature) in [
            (encoded(one.clone(), wide_integer(33)), true),
            (encoded(wide_integer(9), one), false),
        ] {
            let error = Transaction::decode_canonical(&payload).expect_err("undecodable");
            for (exception, expected) in [
                (
                    TransactionExpectedException::InvalidSignatureVrs,
                    invalid_signature,
                ),
                (TransactionExpectedException::RlpInvalidValue, true),
                (TransactionExpectedException::Type6FieldWidthExceeded, false),
            ] {
                assert_eq!(
                    decode_error_is_expected(&exception, &error, &payload),
                    expected,
                    "{exception:?} against {error:?}"
                );
            }
        }
    }

    /// A fixture without the fees its transaction needs, or with one too wide for it, is in
    /// error rather than a panic.
    #[test]
    fn missing_or_too_wide_fees_are_errors() {
        let test = frame_fixture("Hegota");
        let mut case = test.test_cases[0].clone();
        case.tx_bytes = Bytes::new();
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction::default());
        let env = |case: &TestCase| get_vm_env_for_test(test.env, case, &tx);
        assert!(tx_from_fields(&case).is_err());
        assert!(env(&case).is_err());

        case.max_fee_per_gas = Some(U256::MAX);
        case.max_priority_fee_per_gas = Some(U256::MAX);
        assert!(tx_from_fields(&case).is_err());
        assert_eq!(env(&case).unwrap().gas_price, U256::MAX);

        case.max_fee_per_gas = Some(100.into());
        case.max_priority_fee_per_gas = Some(2.into());
        assert!(tx_from_fields(&case).is_ok());
        assert_eq!(env(&case).unwrap().gas_price, U256::from(9));
    }
}
