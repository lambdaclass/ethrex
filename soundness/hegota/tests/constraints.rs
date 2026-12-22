//! EIP-8141 constraints on a frame transaction's gas and fees (invariants `GAS-001`,
//! `FEE-001`, `FEE-002`).

use bytes::Bytes;
use ethrex_common::{
    Address, U256,
    types::{FRAME_TX_MAX_TOTAL_GAS_LIMIT, FrameMode, FrameTransaction, Transaction},
};
use ethrex_levm::errors::{TxValidationError, VMError};
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0x5E);

/// `[VERIFY(sender), SENDER(sender) with state_budget]`, from a sender that approves
/// both scopes.
fn with_state_budget(state_budget: u64) -> FrameTransaction {
    frame_tx(
        SENDER,
        vec![
            verify(SENDER, 3),
            frame(
                FrameMode::Sender,
                0,
                SENDER,
                Bytes::new(),
                100_000,
                state_budget,
            ),
        ],
    )
}

fn rejected_for_the_gas_cap(
    result: &Result<ethrex_levm::errors::ExecutionReport, VMError>,
) -> bool {
    matches!(result, Err(VMError::TxValidation(e)) if matches!(e.as_ref(), TxValidationError::TxMaxGasLimitExceeded { .. }))
}

#[test]
fn max_gas_is_capped_at_the_total_gas_limit() {
    // The state budget that takes `max_gas` to exactly TX_MAX_TOTAL_GAS_LIMIT. Its
    // encoding has the same four bytes as the probe's, so the calldata floor, which
    // prices the encoded frames, does not move.
    let probe = with_state_budget(u64::from(u32::MAX));
    let budget = probe.frames[1].state_gas_limit + FRAME_TX_MAX_TOTAL_GAS_LIMIT - probe.max_gas();
    let at_cap = with_state_budget(budget);
    assert_eq!(at_cap.max_gas(), FRAME_TX_MAX_TOTAL_GAS_LIMIT);
    assert_eq!(
        at_cap.validate_static_constraints(),
        Ok(()),
        "GAS-001 max_gas at TX_MAX_TOTAL_GAS_LIMIT was rejected"
    );
    let mut db = state(&[(SENDER, Seed::with_code(approve_code(3)))]);
    run(&mut db, &at_cap).unwrap_or_else(|err| {
        panic!("GAS-001 max_gas at TX_MAX_TOTAL_GAS_LIMIT did not execute: {err:?}")
    });

    // One more gas, and every way to reach past the cap, is invalid.
    let one_above = with_state_budget(budget + 1);
    assert_eq!(one_above.max_gas(), FRAME_TX_MAX_TOTAL_GAS_LIMIT + 1);
    for (case, tx) in [
        ("one above the cap", one_above),
        ("a state budget of 2**64 - 1", with_state_budget(u64::MAX)),
        (
            "state budgets summing past 2**64",
            frame_tx(
                SENDER,
                vec![
                    verify(SENDER, 3),
                    frame(FrameMode::Sender, 0, SENDER, Bytes::new(), 0, u64::MAX),
                    frame(FrameMode::Sender, 0, SENDER, Bytes::new(), 0, 2),
                ],
            ),
        ),
    ] {
        assert!(
            tx.validate_static_constraints().is_err(),
            "GAS-001 {case}: the static constraints held"
        );
        let mut db = state(&[(SENDER, Seed::with_code(approve_code(3)))]);
        let result = run(&mut db, &tx);
        assert!(
            rejected_for_the_gas_cap(&result),
            "GAS-001 {case}: not rejected for the gas cap: {result:?}"
        );
    }
}

#[test]
fn fee_fields_are_below_two_to_the_128() {
    let below = U256::from(u128::MAX);
    let at_bound = below + U256::one();
    // A payer rich enough for a `max_fee` of 2**128 - 1.
    let rich = Seed::with_code(approve_code(3)).balance(at_bound);
    let mut tx = frame_tx(SENDER, vec![verify(SENDER, 3)]);
    tx.max_fee = below;
    tx.max_priority_fee_per_gas = below;
    let mut db = state(&[(SENDER, rich.clone())]);
    run(&mut db, &tx)
        .unwrap_or_else(|err| panic!("FEE-001 fee fields of 2**128 - 1 were rejected: {err:?}"));

    for (field, max_fee, max_priority_fee_per_gas) in [
        ("max_fee", at_bound, U256::one()),
        ("max_priority_fee_per_gas", below, at_bound),
        ("both", U256::MAX, U256::MAX),
    ] {
        let mut tx = frame_tx(SENDER, vec![verify(SENDER, 3)]);
        tx.max_fee = max_fee;
        tx.max_priority_fee_per_gas = max_priority_fee_per_gas;
        assert!(
            tx.validate_static_constraints().is_err(),
            "FEE-001 {field} at 2**128 held the static constraints"
        );
        let mut db = state(&[(SENDER, rich.clone())]);
        let result = run(&mut db, &tx);
        assert!(
            matches!(&result, Err(VMError::TxValidation(e)) if matches!(e.as_ref(), TxValidationError::InvalidFrameTransactionFormat(_))),
            "FEE-001 {field} at 2**128 was not a format rejection: {result:?}"
        );
    }
}

#[test]
fn fee_fields_of_two_to_the_128_do_not_decode() {
    let below = U256::from(u128::MAX);
    let at_bound = below + U256::one();
    let decode = |max_fee, max_priority_fee_per_gas| {
        let mut tx = frame_tx(SENDER, vec![verify(SENDER, 3)]);
        tx.max_fee = max_fee;
        tx.max_priority_fee_per_gas = max_priority_fee_per_gas;
        let encoded = Transaction::FrameTransaction(tx.clone()).encode_canonical_to_vec();
        (
            Transaction::FrameTransaction(tx),
            Transaction::decode_canonical(&encoded),
        )
    };
    let (tx, decoded) = decode(below, below);
    assert_eq!(
        decoded,
        Ok(tx),
        "FEE-002 fee fields of 2**128 - 1 did not decode to themselves"
    );

    // The error names the field that is out of bounds, the first of the two if both are.
    for (field, max_fee, max_priority_fee_per_gas) in [
        ("max_fee", at_bound, U256::one()),
        ("max_priority_fee_per_gas", below, at_bound),
        ("max_fee", U256::MAX, U256::MAX),
    ] {
        let (_, decoded) = decode(max_fee, max_priority_fee_per_gas);
        let error = decoded.map_err(|error| error.to_string());
        assert!(
            matches!(&error, Err(error) if error.starts_with(&format!("Error decoding field '{field}' "))),
            "FEE-002 {field} of 2**128 or more was not rejected by the decoder: {error:?}"
        );
    }
}
