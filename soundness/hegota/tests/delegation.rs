//! EIP-7851 `SETSELFDELEGATE` during construction: the construction context, the
//! pending-delegation journal, the indicator deposit, both execution paths and the
//! mempool exception (invariants `DEL-*`, `MPL-001`).

use bytes::Bytes;
use ethrex_common::{Address, U256, types::TxKind};
use ethrex_levm::validation_observer::FrameSimViolation;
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
            verify(None, 3),
            default_frame(Some(FACTORY), Bytes::copy_from_slice(initcode)),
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
/// self-destructs it).
fn create_then_redelegate_then_destroy() -> (Vec<u8>, Vec<u8>) {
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
    // The delegate: one byte of data re-delegates, anything else self-destructs.
    let mut delegate = vec![0x36, 0x60, 0x01, 0x14, 0x15, 0x60, 0x00, 0x57];
    delegate.extend_from_slice(&setselfdelegate_code(OTHER_DELEGATE));
    let destroy_at = u8::try_from(delegate.len()).expect("short");
    delegate[6] = destroy_at;
    delegate.push(0x5B);
    delegate.push(0x73);
    delegate.extend_from_slice(BENEFICIARY.as_bytes());
    delegate.push(0xFF);
    (code, delegate)
}

#[test]
fn ordinary_delegation_commits_before_6780_deletion() {
    // The created account is re-delegated and then self-destructed in the same
    // transaction: the pending indicator is written at the end of the top-level
    // frame, before EIP-6780 deletes the account, so the account is gone.
    const CREATOR: Address = Address::repeat_byte(0xC1);
    let (creator, delegate) = create_then_redelegate_then_destroy();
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
        assert!(
            code(&db, created).is_empty(),
            "DEL-005 fresh={fresh}: the indicator outlived the EIP-6780 deletion"
        );
        assert_eq!(nonce(&db, created), 0);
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
fn deploy_exception_requires_sender_under_construction() {
    const WALLET: Address = Address::repeat_byte(0x3A);
    const SECOND_LIBRARY: Address = Address::repeat_byte(0x2C);
    // The sender is the counterfactual account the deploy frame creates; its
    // constructor delegates it to a wallet that approves both scopes.
    let simulate = |initcode: Vec<u8>, extra: Vec<(Address, Seed)>| {
        let sender = create2_address(FACTORY, U256::zero(), &initcode);
        let tx = frame_tx(
            sender,
            vec![
                default_frame(Some(FACTORY), Bytes::from(initcode)),
                verify(None, 3),
            ],
        );
        let mut accounts = vec![
            (sender, Seed::funded()),
            (FACTORY, Seed::with_code(create2_factory_code())),
            (LIBRARY, Seed::with_code(setselfdelegate_code(WALLET))),
            (WALLET, Seed::with_code(approve_code(3))),
        ];
        accounts.extend(extra);
        let mut db = state(&accounts);
        let simulation = simulate_prefix(&mut db, &tx);
        (
            simulation.result.expect("the simulation runs"),
            simulation.violation,
        )
    };
    // The sender's own constructor: admitted.
    let (result, violation) = simulate(library_initcode(0xF4), vec![]);
    assert_eq!(violation, None, "the sender's construction was banned");
    assert!(!result.any_revert && result.payer_address.is_some());

    // Another account under construction in the deploy frame: banned.
    let inner = library_initcode_at(SECOND_LIBRARY);
    let len = u8::try_from(inner.len()).expect("short");
    let mut initcode = call_code(0xF4, LIBRARY);
    let offset = u8::try_from(initcode.len() + 13).expect("short");
    initcode.extend_from_slice(&[
        0x60, len, 0x60, offset, 0x5F, 0x39, 0x60, len, 0x5F, 0x5F, 0xF0, 0x50, 0x00,
    ]);
    initcode.extend_from_slice(&inner);
    let (_, violation) = simulate(
        initcode,
        vec![(
            SECOND_LIBRARY,
            Seed::with_code(setselfdelegate_code(WALLET)),
        )],
    );
    assert_eq!(
        violation,
        Some(FrameSimViolation::BannedOpcode(0xA7)),
        "MPL-001 a construction other than the sender's was admitted"
    );

    // Outside the deploy frame the sender cannot change its code either: its
    // VERIFY frame runs a delegate that re-delegates it.
    const REDELEGATING: Address = Address::repeat_byte(0xE1);
    let tx = frame_tx(SENDER, vec![verify(None, 3)]);
    let mut db = state(&[
        (
            SENDER,
            Seed::with_code(ecdsa_disabled_indicator(REDELEGATING)),
        ),
        (REDELEGATING, Seed::with_code(setselfdelegate_code(WALLET))),
    ]);
    assert_eq!(
        simulate_prefix(&mut db, &tx).violation,
        Some(FrameSimViolation::BannedOpcode(0xA7)),
        "MPL-001 the sender changed its code outside the deploy frame"
    );
}
