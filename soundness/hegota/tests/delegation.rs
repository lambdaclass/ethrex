//! EIP-7851 `SETSELFDELEGATE` during construction: the construction context, the
//! pending-delegation journal, the indicator deposit, both execution paths, and
//! no code change in a public validation prefix (invariants `DEL-*`, `MPL-001`);
//! and EIP-7702's empty code for a delegation to an active precompile, in a frame
//! and in a message call (`DEL-008`, `DEL-009`).

use bytes::Bytes;
use ethrex_common::{
    Address, U256,
    types::{FrameValidationError, TxKind},
};
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0x5E);
const FACTORY: Address = Address::repeat_byte(0xFA);
const LIBRARY: Address = Address::repeat_byte(0x1B);
const DELEGATE: Address = Address::repeat_byte(0xDE);
const OTHER_DELEGATE: Address = Address::repeat_byte(0xD2);
const BENEFICIARY: Address = Address::repeat_byte(0xBE);
const ORIGIN: Address = Address::repeat_byte(0x0A);

/// Run `[VERIFY(sender), DEFAULT(FACTORY, initcode)]`, the factory creating the
/// initcode's account with `CREATE2`. Returns the created address, the state and
/// the deploy frame's receipt.
fn deploy(
    initcode: &[u8],
    extra: &[(Address, Seed)],
) -> (
    Address,
    ethrex_levm::db::gen_db::GeneralizedDatabase,
    (u8, u64, u64),
) {
    let tx = frame_tx(
        SENDER,
        vec![
            verify(SENDER, 3),
            default_frame(FACTORY, Bytes::copy_from_slice(initcode)),
        ],
    );
    let mut accounts = vec![
        (SENDER, Seed::with_code(approve_code(3))),
        (FACTORY, Seed::with_code(create2_factory_code())),
        (LIBRARY, Seed::with_code(setselfdelegate_code(DELEGATE))),
    ];
    accounts.extend_from_slice(extra);
    let mut db = state(&accounts);
    let report = run(&mut db, &tx).expect("valid transaction");
    (
        create2_address(FACTORY, U256::zero(), initcode),
        db,
        receipt(&report, 1),
    )
}

/// Initcode reaching the library through `opcode`, then returning nothing.
fn library_initcode(opcode: u8) -> Vec<u8> {
    let mut code = call_code(opcode, LIBRARY);
    code.push(0x00);
    code
}

#[test]
fn constructor_delegatecall_and_callcode_keep_authority() {
    // In the initcode itself, and in a library the initcode enters with
    // DELEGATECALL or CALLCODE, the account being created is the authority.
    for (name, initcode) in [
        ("initcode", setselfdelegate_code(DELEGATE)),
        ("DELEGATECALL", library_initcode(0xF4)),
        ("CALLCODE", library_initcode(0xF2)),
    ] {
        let (created, db, _) = deploy(&initcode, &[]);
        assert_eq!(
            code(&db, created),
            ecdsa_disabled_indicator(DELEGATE),
            "DEL-001 {name}: the account under construction lost its authority"
        );
        assert_eq!(nonce(&db, created), 1);
    }
    // A CALL enters the library as itself, an existing account without a
    // delegation: its SETSELFDELEGATE halts and nothing is pending.
    let (created, db, _) = deploy(&library_initcode(0xF1), &[]);
    assert!(code(&db, created).is_empty());
    assert_eq!(nonce(&db, created), 1, "the creation itself succeeds");
}

#[test]
fn constructor_pending_indicator_rejects_runtime_bytes() {
    // With an indicator pending, returning code fails the creation.
    let mut initcode = call_code(0xF4, LIBRARY);
    initcode.extend_from_slice(&[0x60, 0x01, 0x5F, 0xF3]); // RETURN(0, 1)
    let (created, db, _) = deploy(&initcode, &[]);
    assert!(
        code(&db, created).is_empty(),
        "DEL-002 returned code and a pending indicator both survived"
    );
    assert_eq!(
        nonce(&db, created),
        0,
        "DEL-002 the failed creation left an account"
    );
    // Returned code starting with 0xef is rejected as always: only the pending
    // indicator is exempt from EIP-3541.
    let (created, db, _) = deploy(
        &initcode_returning(&ecdsa_disabled_indicator(DELEGATE)),
        &[],
    );
    assert!(code(&db, created).is_empty());
    assert_eq!(nonce(&db, created), 0);
}

#[test]
fn constructor_deposit_charges_exactly_twenty_three_bytes() {
    // The created account is new and its code is 23 bytes: the deposit of the
    // indicator costs what a 23-byte runtime costs.
    let new_account = 120 * CPSB;
    let (_, _, indicator) = deploy(&library_initcode(0xF4), &[]);
    assert_eq!(indicator.0, 1);
    assert_eq!(
        indicator.2,
        new_account + INDICATOR_STATE_GAS,
        "DEL-003 the indicator deposit was not charged as 23 bytes of code"
    );
    let (_, _, runtime) = deploy(&initcode_returning(&[0x5B; 23]), &[]);
    assert_eq!(runtime.2, new_account + INDICATOR_STATE_GAS);
}

#[test]
fn nested_creation_consumes_only_own_pending_indicator() {
    // The outer initcode leaves an indicator pending for itself, then creates a
    // second account whose initcode does the same; each creation deposits its
    // own indicator.
    const INNER_LIBRARY: Address = Address::repeat_byte(0x2B);
    let inner = library_initcode_at(INNER_LIBRARY);
    let mut outer = call_code(0xF4, LIBRARY);
    let len = u8::try_from(inner.len()).expect("short");
    let tail_len = 13u8;
    let offset = u8::try_from(outer.len()).expect("short") + tail_len;
    outer.extend_from_slice(&[
        0x60, len, 0x60, offset, 0x5F, 0x39, // CODECOPY(0, offset, len)
        0x60, len, 0x5F, 0x5F, 0xF0, 0x50, // CREATE(0, 0, len); POP
        0x00,
    ]);
    assert_eq!(usize::from(offset), outer.len());
    outer.extend_from_slice(&inner);
    let (outer_address, db, _) = deploy(
        &outer,
        &[(
            INNER_LIBRARY,
            Seed::with_code(setselfdelegate_code(OTHER_DELEGATE)),
        )],
    );
    let inner_address = create_address(outer_address, 1);
    assert_eq!(
        code(&db, inner_address),
        ecdsa_disabled_indicator(OTHER_DELEGATE)
    );
    assert_eq!(
        code(&db, outer_address),
        ecdsa_disabled_indicator(DELEGATE),
        "DEL-004 the inner creation consumed the outer creation's indicator"
    );
}

fn library_initcode_at(library: Address) -> Vec<u8> {
    let mut code = call_code(0xF4, library);
    code.push(0x00);
    code
}

/// The contract a plain transaction calls: it creates an account whose
/// constructor delegates it to `DELEGATE`, then calls it with one byte (the
/// delegate re-delegates it to `OTHER_DELEGATE`) and with two bytes (the delegate
/// sweeps it with SENDALL).
fn create_then_redelegate_then_sweep() -> (Vec<u8>, Vec<u8>) {
    let initcode = library_initcode(0xF4);
    let len = u8::try_from(initcode.len()).expect("short");
    let mut code = vec![0x60, len, 0x60, 0x00, 0x5F, 0x39]; // CODECOPY(0, offset, len)
    code.extend_from_slice(&[0x60, len, 0x5F, 0x5F, 0xF0]); // CREATE → [c]
    for size in [1u8, 2] {
        // CALL(gas, c, 0, 0, size, 0, 0); POP
        code.extend_from_slice(&[0x5F, 0x5F, 0x60, size, 0x5F, 0x5F, 0x85, 0x5A, 0xF1, 0x50]);
    }
    code.push(0x00);
    let offset = u8::try_from(code.len()).expect("short");
    code[3] = offset;
    code.extend_from_slice(&initcode);
    // The delegate: one byte of data re-delegates, anything else sweeps.
    let mut delegate = vec![0x36, 0x60, 0x01, 0x14, 0x15, 0x60, 0x00, 0x57];
    delegate.extend_from_slice(&setselfdelegate_code(OTHER_DELEGATE));
    let sweep_at = u8::try_from(delegate.len()).expect("short");
    delegate[6] = sweep_at;
    delegate.push(0x5B);
    delegate.push(0x73);
    delegate.extend_from_slice(BENEFICIARY.as_bytes());
    delegate.push(0xFF);
    (code, delegate)
}

#[test]
fn ordinary_delegation_survives_sendall_of_a_created_account() {
    // The created account is re-delegated and then swept with SENDALL in the same
    // transaction: the pending indicator is written at the end of the top-level
    // frame, and SENDALL deletes nothing (EIP-4758), so the account keeps the new
    // indicator and its nonce.
    const CREATOR: Address = Address::repeat_byte(0xC1);
    let (creator, delegate) = create_then_redelegate_then_sweep();
    for fresh in [false, true] {
        let mut db = state(&[
            (ORIGIN, Seed::funded()),
            (CREATOR, Seed::with_code(creator.clone()).nonce(1)),
            (LIBRARY, Seed::with_code(setselfdelegate_code(DELEGATE))),
            (DELEGATE, Seed::with_code(delegate.clone())),
        ]);
        let report = run_plain(&mut db, ORIGIN, TxKind::Call(CREATOR), Bytes::new(), fresh)
            .expect("valid transaction");
        assert!(report.is_success(), "fresh={fresh}: {:?}", report.result);
        let created = create_address(CREATOR, 1);
        assert_eq!(
            (code(&db, created), nonce(&db, created)),
            (ecdsa_disabled_indicator(OTHER_DELEGATE), 1),
            "DEL-005 fresh={fresh}: the pending indicator was lost or SENDALL deleted the account"
        );
    }
}

#[test]
fn fresh_execution_commits_delegation_like_execute() {
    // An existing delegated account re-delegates itself in a plain transaction,
    // and a creation transaction's initcode delegates the account it creates:
    // `execute` and `execute_fresh` end in the same state.
    const ACCOUNT: Address = Address::repeat_byte(0xAC);
    for fresh in [false, true] {
        let mut db = state(&[
            (ORIGIN, Seed::funded()),
            (ACCOUNT, Seed::with_code(ecdsa_disabled_indicator(DELEGATE))),
            (
                DELEGATE,
                Seed::with_code(setselfdelegate_code(OTHER_DELEGATE)),
            ),
        ]);
        let report = run_plain(&mut db, ORIGIN, TxKind::Call(ACCOUNT), Bytes::new(), fresh)
            .expect("valid transaction");
        assert!(report.is_success());
        assert_eq!(
            code(&db, ACCOUNT),
            ecdsa_disabled_indicator(OTHER_DELEGATE),
            "DEL-006 fresh={fresh}: the pending indicator was not written"
        );

        let mut db = state(&[(ORIGIN, Seed::funded())]);
        let report = run_plain(
            &mut db,
            ORIGIN,
            TxKind::Create,
            Bytes::from(setselfdelegate_code(DELEGATE)),
            fresh,
        )
        .expect("valid transaction");
        assert!(report.is_success());
        assert_eq!(
            code(&db, create_address(ORIGIN, 0)),
            ecdsa_disabled_indicator(DELEGATE),
            "DEL-006 fresh={fresh}: the creation transaction did not deposit the indicator"
        );
    }
}

#[test]
fn the_last_of_several_pending_delegations_is_written() {
    // A delegated account re-delegates itself twice in one transaction, through
    // two calls that both run its current delegate: the last pending indicator
    // is the one written at the end of the top-level frame, in `execute` as in
    // `execute_fresh`.
    const ACCOUNT: Address = Address::repeat_byte(0xAC);
    const ROUTER: Address = Address::repeat_byte(0x70);
    const THIRD_DELEGATE: Address = Address::repeat_byte(0xD3);
    // The delegate: one byte of data delegates to OTHER_DELEGATE, any other
    // length to THIRD_DELEGATE.
    let mut delegate = vec![0x36, 0x60, 0x01, 0x14, 0x15, 0x60, 0x00, 0x57];
    delegate.extend_from_slice(&setselfdelegate_code(OTHER_DELEGATE));
    delegate.push(0x00);
    delegate[6] = u8::try_from(delegate.len()).expect("short");
    delegate.push(0x5B);
    delegate.extend_from_slice(&setselfdelegate_code(THIRD_DELEGATE));
    delegate.push(0x00);
    // The router calls the account with one byte of data, then with two.
    let mut router = Vec::new();
    for size in [1u8, 2] {
        // CALL(gas, ACCOUNT, 0, 0, size, 0, 0); POP
        router.extend_from_slice(&[0x5F, 0x5F, 0x60, size, 0x5F, 0x5F, 0x73]);
        router.extend_from_slice(ACCOUNT.as_bytes());
        router.extend_from_slice(&[0x5A, 0xF1, 0x50]);
    }
    router.push(0x00);
    for fresh in [false, true] {
        let mut db = state(&[
            (ORIGIN, Seed::funded()),
            (ROUTER, Seed::with_code(router.clone())),
            (ACCOUNT, Seed::with_code(ecdsa_disabled_indicator(DELEGATE))),
            (DELEGATE, Seed::with_code(delegate.clone())),
        ]);
        let report = run_plain(&mut db, ORIGIN, TxKind::Call(ROUTER), Bytes::new(), fresh)
            .expect("valid transaction");
        assert!(report.is_success(), "fresh={fresh}: {:?}", report.result);
        assert_eq!(
            code(&db, ACCOUNT),
            ecdsa_disabled_indicator(THIRD_DELEGATE),
            "DEL-007 fresh={fresh}: an earlier pending indicator replaced the last"
        );
    }
}

#[test]
fn a_public_validation_prefix_never_changes_code() {
    // EIP-7851 §Public Mempool bans SETSELFDELEGATE in the simulated validation
    // prefix, so validation cannot change code other pending transactions depend
    // on, except in an EIP-8141 deploy frame. The public prefix has no deploy frame,
    // and the only account code it runs is the sender's VERIFY frame, a static
    // context, where SETSELFDELEGATE halts: a sender whose delegate re-delegates it
    // fails its prefix and keeps its code.
    const REDELEGATING: Address = Address::repeat_byte(0xE1);
    const WALLET: Address = Address::repeat_byte(0x3A);
    let tx = frame_tx(SENDER, vec![self_verify(SENDER)]);
    let mut db = state(&[
        (
            SENDER,
            Seed::with_code(ecdsa_disabled_indicator(REDELEGATING)),
        ),
        (REDELEGATING, Seed::with_code(setselfdelegate_code(WALLET))),
        (WALLET, Seed::with_code(approve_code(3))),
    ]);
    let simulation = simulate_prefix(&mut db, &tx);
    let result = simulation.result.expect("the simulation runs");
    assert_eq!(
        result.failed_frame,
        Some(0),
        "MPL-001 SETSELFDELEGATE ran in the sender's VERIFY frame"
    );
    assert_eq!(result.payer_address, None);
    assert_eq!(
        code(&db, SENDER),
        ecdsa_disabled_indicator(REDELEGATING),
        "MPL-001 the sender's code changed during its validation prefix"
    );

    // A deploy frame, where EIP-7851 made its exception, is outside the public
    // prefix: the sender's VERIFY frame must come first.
    let initcode = library_initcode(0xF4);
    let deployed = create2_address(FACTORY, U256::zero(), &initcode);
    let deploying = frame_tx(
        deployed,
        vec![
            default_frame(FACTORY, Bytes::from(initcode)),
            verify(deployed, 3),
        ],
    );
    assert_eq!(
        deploying.validation_prefix(),
        Err(FrameValidationError::UnexpectedPrefixFrame { frame_index: 0 }),
        "MPL-001 a deploy frame opened a public validation prefix"
    );
}

/// The identity precompile, active at Hegota.
fn identity() -> Address {
    Address::from_low_u64_be(4)
}

/// `SSTORE(0, 1)`: what code stored at the precompile would do, had it run.
const STORE_ONE: [u8; 5] = [0x60, 0x01, 0x5F, 0x55, 0x00];

#[test]
fn a_frame_through_a_delegation_to_a_precompile_runs_empty_code() {
    // EIP-7702 §Precompiles: a delegation to an active precompile is followed to
    // empty code, whatever code the precompile's address holds. A sender delegating
    // to a precompile holding code that approves both scopes therefore does not
    // approve, while the same code approves through a delegation to a contract.
    const WALLET: Address = Address::repeat_byte(0x3A);
    for indicator in [eip7702_indicator, ecdsa_disabled_indicator] {
        let tx = frame_tx(SENDER, vec![verify(SENDER, 3)]);
        let mut db = state(&[
            (SENDER, Seed::with_code(indicator(WALLET))),
            (WALLET, Seed::with_code(approve_code(3))),
        ]);
        let report = run(&mut db, &tx).expect("a sender approving through its delegate");
        assert!(report.is_success(), "{:?}", report.result);

        let mut db = state(&[
            (SENDER, Seed::with_code(indicator(identity()))),
            (identity(), Seed::with_code(approve_code(3))),
        ]);
        let result = run(&mut db, &tx);
        assert!(
            is_invalid(&result),
            "DEL-008 a sender approved through code stored at a precompile: {result:?}"
        );
    }

    // A SENDER frame to an account delegating to the precompile runs nothing either.
    const ACCOUNT: Address = Address::repeat_byte(0xAC);
    let tx = frame_tx(
        SENDER,
        vec![verify(SENDER, 3), sender_frame(ACCOUNT, Bytes::new())],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (ACCOUNT, Seed::with_code(eip7702_indicator(identity()))),
        (identity(), Seed::with_code(STORE_ONE.to_vec())),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(receipt(&report, 1).0, 1, "{:?}", report.result);
    assert_eq!(
        slot(&db, ACCOUNT, ethrex_common::H256::zero()),
        U256::zero(),
        "DEL-008 a frame ran code stored at a precompile it reached through a delegation"
    );
}

#[test]
fn a_message_call_through_a_delegation_to_a_precompile_runs_empty_code() {
    // EIP-7702 §Precompiles: CALL, CALLCODE, DELEGATECALL and STATICCALL to an
    // account delegating to an active precompile run empty code, whatever code the
    // precompile's address holds; the call itself succeeds.
    const CALLER: Address = Address::repeat_byte(0xCA);
    const ACCOUNT: Address = Address::repeat_byte(0xAC);
    for opcode in [0xF1, 0xF2, 0xF4] {
        let mut caller = call_code(opcode, ACCOUNT);
        caller.push(0x00);
        let mut db = state(&[
            (ORIGIN, Seed::funded()),
            (CALLER, Seed::with_code(caller)),
            (ACCOUNT, Seed::with_code(eip7702_indicator(identity()))),
            (identity(), Seed::with_code(STORE_ONE.to_vec())),
        ]);
        let report = run_plain(&mut db, ORIGIN, TxKind::Call(CALLER), Bytes::new(), false)
            .expect("valid transaction");
        assert!(report.is_success(), "{opcode:#x}: {:?}", report.result);
        for account in [CALLER, ACCOUNT] {
            assert_eq!(
                slot(&db, account, ethrex_common::H256::zero()),
                U256::zero(),
                "DEL-009 {opcode:#x} ran code stored at a precompile, writing {account:?}"
            );
        }
    }
}
