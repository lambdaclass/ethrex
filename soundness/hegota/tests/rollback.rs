//! EIP-8141 replay protection, the payment nonce, EIP-4758 `SENDALL` in plain and
//! frame transactions and the rollback of calls, frames and atomic batches
//! (invariants `NON-*`, `RBK-*`).

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{ATOMIC_BATCH_FLAG, Fork, FrameMode, TxKind},
};
use ethrex_levm::errors::{TxValidationError, VMError};
use ethrex_soundness_hegota::*;

const SPONSOR: Address = Address::repeat_byte(0x5B);
const TARGET: Address = Address::repeat_byte(0x7A);
const BENEFICIARY: Address = Address::repeat_byte(0xBE);

fn is_nonce_mismatch(result: &Result<ethrex_levm::errors::ExecutionReport, VMError>) -> bool {
    matches!(result, Err(VMError::TxValidation(e)) if matches!(e.as_ref(), TxValidationError::NonceMismatch { .. }))
}

fn is_invalid_frame_tx(result: &Result<ethrex_levm::errors::ExecutionReport, VMError>) -> bool {
    matches!(result, Err(VMError::TxValidation(e)) if matches!(e.as_ref(), TxValidationError::InvalidFrameTransaction))
}

#[test]
fn created_sender_cannot_replay_sponsored_transaction() {
    // A sender with no account and no code, its execution approved by the default
    // code on its secp256k1 claim, its fees paid by a sponsor. The payment creates
    // it at nonce 1, so the same transaction never runs again.
    let (secret, sender) = secp_key(0x61);
    let mut tx = frame_tx(
        sender,
        vec![
            secp_proof(sender),
            verify(None, 2),
            frame(
                FrameMode::Verify,
                1,
                Some(SPONSOR),
                Bytes::new(),
                100_000,
                1_000_000,
            ),
            sender_frame(Some(TARGET), Bytes::new()),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut db = state(&[(SPONSOR, Seed::with_code(approve_code(1)))]);
    assert_eq!(nonce(&db, sender), 0);
    let report = run(&mut db, &tx).expect("the sponsored transaction is valid");
    assert_eq!(report.payer_address, Some(SPONSOR));
    assert_eq!(
        nonce(&db, sender),
        1,
        "NON-001 the payment did not take the sender's nonce"
    );
    // A second copy, in the same block or any later one, fails the nonce check.
    let replay = run(&mut db, &tx);
    assert!(
        is_nonce_mismatch(&replay),
        "NON-001 a sponsored transaction replayed: {replay:?}"
    );
    assert_eq!(nonce(&db, sender), 1);
}

#[test]
fn selfpaid_created_sender_retains_nonce_two() {
    // The sender is the counterfactual address of a wallet a deploy frame creates:
    // the creation takes its nonce from 0 to 1, its own payment from 1 to 2.
    const FACTORY: Address = Address::repeat_byte(0xFA);
    let initcode = initcode_returning(&approve_code(3));
    let sender = create2_address(FACTORY, U256::zero(), &initcode);
    let tx = frame_tx(
        sender,
        vec![
            default_frame(Some(FACTORY), Bytes::from(initcode)),
            verify(None, 3),
        ],
    );
    let mut db = state(&[(FACTORY, Seed::with_code(create2_factory_code()))]);
    // The wallet pays for itself, so it must hold the fee before it exists: a
    // balance with no code and no nonce.
    let mut db_funded = state(&[
        (FACTORY, Seed::with_code(create2_factory_code())),
        (sender, Seed::funded()),
    ]);
    let report = run(&mut db_funded, &tx).expect("the self-paid deployment is valid");
    assert_eq!(report.payer_address, Some(sender));
    assert_eq!(
        nonce(&db_funded, sender),
        2,
        "NON-002 creation and payment are two nonce steps"
    );
    assert_eq!(code(&db_funded, sender), approve_code(3));
    let replay = run(&mut db_funded, &tx);
    assert!(
        is_nonce_mismatch(&replay),
        "NON-002 a self-paid transaction replayed: {replay:?}"
    );
    // Without the funds there is no payer: invalid, and nothing is left behind.
    let result = run(&mut db, &tx);
    assert!(is_invalid_frame_tx(&result), "got {result:?}");
    assert_eq!(nonce(&db, sender), 0);
    assert!(code(&db, sender).is_empty());
}

#[test]
fn payment_nonce_ceiling_never_wraps() {
    // The sender's code approves execution on empty data and runs CREATE
    // otherwise, which raises its nonce from 2**64 - 2 to 2**64 - 1 after
    // execution was approved. The sponsor's payment approval then has no nonce to
    // take: it halts exceptionally before any effect, and the transaction is
    // invalid.
    const SENDER: Address = Address::repeat_byte(0x5E);
    let sender_code = Bytes::from(vec![
        0x36, 0x15, 0x60, 0x0A, 0x57, // if CALLDATASIZE == 0 jump to approve
        0x5F, 0x5F, 0x5F, 0xF0, 0x00, // CREATE(0, 0, 0); STOP
        0x5B, 0x60, 0x02, 0x5F, 0x5F, 0xAA, // JUMPDEST; APPROVE(0, 0, 2)
    ]);
    let mut tx = frame_tx(
        SENDER,
        vec![
            verify(None, 2),
            sender_frame(None, Bytes::from_static(&[0x01])),
            frame(
                FrameMode::Verify,
                1,
                Some(SPONSOR),
                Bytes::new(),
                100_000,
                1_000_000,
            ),
        ],
    );
    tx.nonce = u64::MAX - 1;
    let accounts = [
        (SENDER, Seed::with_code(sender_code).nonce(u64::MAX - 1)),
        (SPONSOR, Seed::with_code(approve_code(1))),
    ];
    let mut db = state(&accounts);
    let result = run(&mut db, &tx);
    assert!(
        is_invalid_frame_tx(&result),
        "NON-003 a payment at the nonce ceiling was not a clean rejection: {result:?}"
    );
    assert_eq!(nonce(&db, SENDER), u64::MAX - 1, "NON-003 nonce changed");
    assert_eq!(
        balance(&db, SPONSOR),
        U256::from(RICH),
        "NON-003 escrow kept"
    );
    // One below the ceiling, the same transaction pays and ends at the ceiling.
    let mut tx = tx;
    tx.nonce = u64::MAX - 2;
    let mut db = state(&[
        (
            SENDER,
            Seed::with_code(Bytes::from(vec![
                0x36, 0x15, 0x60, 0x0A, 0x57, 0x5F, 0x5F, 0x5F, 0xF0, 0x00, 0x5B, 0x60, 0x02, 0x5F,
                0x5F, 0xAA,
            ]))
            .nonce(u64::MAX - 2),
        ),
        (SPONSOR, Seed::with_code(approve_code(1))),
    ]);
    run(&mut db, &tx).expect("one below the ceiling the payment is representable");
    assert_eq!(nonce(&db, SENDER), u64::MAX);
}

/// Code at `CALLER_CONTRACT`: `GAS`; call `callee` with 50,000 gas through
/// `opcode`; `GAS`; store the call's result in slot 0 and the gas between the
/// two `GAS` reads in slot 1, then `RETURNDATASIZE` in slot 2.
fn metered_call(opcode: u8, callee: Address) -> Bytes {
    let mut code = vec![0x5A, 0x5F, 0x5F, 0x5F, 0x5F];
    if matches!(opcode, 0xF1 | 0xF2) {
        code.push(0x5F);
    }
    code.push(0x73);
    code.extend_from_slice(callee.as_bytes());
    code.extend_from_slice(&[0x62, 0x00, 0xC3, 0x50]); // PUSH3 50_000
    code.extend_from_slice(&[
        opcode, 0x5A, // CALL*; GAS
        0x90, 0x60, 0x00, 0x55, // SSTORE(0, result)
        0x90, 0x03, 0x60, 0x01, 0x55, // SSTORE(1, before - after)
        0x3D, 0x60, 0x02, 0x55, // SSTORE(2, RETURNDATASIZE)
        0x00,
    ]);
    Bytes::from(code)
}

/// `prelude`, then initcode returning `runtime` as the created account's code.
fn initcode_after(prelude: &[u8], runtime: &[u8]) -> Vec<u8> {
    let length = u8::try_from(runtime.len()).expect("a short runtime");
    let offset = u8::try_from(prelude.len() + 11).expect("a short prelude");
    let mut code = prelude.to_vec();
    // PUSH1 len; DUP1; PUSH1 offset; PUSH0; CODECOPY; PUSH0; RETURN; then runtime
    code.extend_from_slice(&[0x60, length, 0x80, 0x60, offset, 0x5F, 0x39, 0x5F, 0xF3]);
    code.extend_from_slice(&[0x00, 0x00]);
    code.extend_from_slice(runtime);
    code
}

/// `PUSH20 beneficiary; SENDALL`.
fn sendall_to(beneficiary: Address) -> Vec<u8> {
    let mut code = vec![0x73];
    code.extend_from_slice(beneficiary.as_bytes());
    code.push(0xFF);
    code
}

/// A factory: create the account its calldata initializes, with `value` wei,
/// through `CREATE`, or `CREATE2` with salt 0 when `salted`; then call it with
/// `data_len` bytes of data.
fn create_then_call(salted: bool, value: u8, data_len: u8) -> Bytes {
    let mut code = vec![0x36, 0x5F, 0x5F, 0x37]; // CALLDATACOPY(0, 0, CALLDATASIZE)
    if salted {
        code.extend_from_slice(&[0x5F, 0x36, 0x5F, 0x60, value, 0xF5]); // CREATE2
    } else {
        code.extend_from_slice(&[0x36, 0x5F, 0x60, value, 0xF0]); // CREATE
    }
    // CALL(GAS, created, 0, 0, data_len, 0, 0); STOP
    code.extend_from_slice(&[
        0x5F, 0x5F, 0x60, data_len, 0x5F, 0x5F, 0x85, 0x5A, 0xF1, 0x00,
    ]);
    Bytes::from(code)
}

/// The number of logs frame `index` emitted.
fn frame_logs(report: &ethrex_levm::errors::ExecutionReport, index: usize) -> usize {
    report
        .frame_results
        .as_ref()
        .and_then(|results| results.get(index))
        .expect("a receipt per frame")
        .3
        .len()
}

#[test]
fn sendall_deletes_no_account_created_in_the_transaction() {
    // EIP-4758: from Hegota SENDALL moves the whole balance to the beneficiary
    // and halts, and deletes nothing, not even an account created earlier in the
    // same transaction.
    const FACTORY: Address = Address::repeat_byte(0xFA);
    const ORIGIN: Address = Address::repeat_byte(0x0A);
    const SWEPT: u8 = 7;
    // A plain transaction: the factory creates a child with 7 wei, whose
    // constructor writes slot 0 and deploys `PUSH20 BENEFICIARY; SENDALL`, then
    // calls it. Before Hegota, EIP-6780 still clears the child.
    let runtime = sendall_to(BENEFICIARY);
    let initcode = initcode_after(&[0x60, 0x01, 0x5F, 0x55], &runtime);
    let child = create_address(FACTORY, 1);
    for fork in [Fork::Hegota, Fork::Amsterdam, Fork::Cancun] {
        for fresh in [false, true] {
            let mut db = state(&[
                (ORIGIN, Seed::funded()),
                (
                    FACTORY,
                    Seed::with_code(create_then_call(false, SWEPT, 0)).nonce(1),
                ),
            ]);
            let report = run_plain_at(
                &mut db,
                fork,
                ORIGIN,
                TxKind::Call(FACTORY),
                initcode.clone(),
                fresh,
            )
            .expect("valid transaction");
            assert!(report.is_success(), "{fork:?}: {:?}", report.result);
            let kept = (
                nonce(&db, child),
                code(&db, child),
                slot(&db, child, H256::zero()),
            );
            if fork >= Fork::Hegota {
                assert_eq!(
                    kept,
                    (1, Bytes::from(runtime.clone()), U256::one()),
                    "RBK-001 fresh={fresh}: SENDALL deleted an account created in the transaction"
                );
            } else {
                assert_eq!(
                    kept,
                    (0, Bytes::new(), U256::zero()),
                    "RBK-001 {fork:?} fresh={fresh}: EIP-6780 kept the account"
                );
            }
            assert_eq!(
                (balance(&db, child), balance(&db, BENEFICIARY)),
                (U256::zero(), U256::from(SWEPT)),
                "RBK-001 {fork:?} fresh={fresh}: the sweep"
            );
        }
    }

    // A sponsored frame transaction at nonce 0 deploys its own sender, which
    // holds 7 wei in advance and sweeps them: from the deploy frame that creates
    // it, from its constructor, or from a SENDER frame. The sender keeps the
    // nonce its creation and the payment gave it, 2, so the same transaction
    // fails the nonce check from then on, in the same block or any later one.
    const CREATE2_FACTORY: Address = Address::repeat_byte(0xF2);
    const DEPLOYER: Address = Address::repeat_byte(0xD1);
    const KILLER: Address = Address::repeat_byte(0xD5);
    // Empty data: APPROVE(0, 0, 2). Any data: SENDALL to the beneficiary.
    let mut sweeping_wallet = vec![0x36, 0x15, 0x60, 0x1B, 0x57];
    sweeping_wallet.extend_from_slice(&sendall_to(BENEFICIARY));
    sweeping_wallet.extend_from_slice(&[0x5B, 0x60, 0x02, 0x5F, 0x5F, 0xAA]);
    assert_eq!(sweeping_wallet[0x1B], 0x5B);
    // DELEGATECALL(GAS, KILLER, 0, 0, 0, 0); POP: the killer sweeps the account
    // under construction.
    let mut delegate_to_killer = vec![0x5F, 0x5F, 0x5F, 0x5F, 0x73];
    delegate_to_killer.extend_from_slice(KILLER.as_bytes());
    delegate_to_killer.extend_from_slice(&[0x5A, 0xF4, 0x50]);
    let approver = approve_code(2).to_vec();
    let variants = [
        (
            "SENDER frame",
            CREATE2_FACTORY,
            &[][..],
            &sweeping_wallet,
            true,
        ),
        ("deploy frame", DEPLOYER, &[][..], &sweeping_wallet, false),
        (
            "constructor",
            CREATE2_FACTORY,
            &delegate_to_killer[..],
            &approver,
            false,
        ),
    ];
    for (place, deployer, prelude, runtime, sweeps_in_sender_frame) in variants {
        let initcode = initcode_after(prelude, runtime);
        let sender = create2_address(deployer, U256::zero(), &initcode);
        let mut frames = vec![
            default_frame(Some(deployer), Bytes::from(initcode)),
            verify(None, 2),
            frame(
                FrameMode::Verify,
                1,
                Some(SPONSOR),
                Bytes::new(),
                100_000,
                1_000_000,
            ),
        ];
        if sweeps_in_sender_frame {
            frames.push(sender_frame(None, Bytes::from_static(&[0x01])));
        }
        let tx = frame_tx(sender, frames);
        let mut db = state(&[
            (sender, Seed::default().balance(U256::from(SWEPT))),
            (CREATE2_FACTORY, Seed::with_code(create2_factory_code())),
            (DEPLOYER, Seed::with_code(create_then_call(true, 0, 1))),
            (KILLER, Seed::with_code(sendall_to(BENEFICIARY))),
            (SPONSOR, Seed::with_code(approve_code(1))),
        ]);
        let report = run(&mut db, &tx).expect("the sponsored transaction is valid");
        assert_eq!(report.payer_address, Some(SPONSOR));
        assert_eq!(
            (nonce(&db, sender), code(&db, sender)),
            (2, Bytes::from(runtime.clone())),
            "RBK-001 {place}: SENDALL deleted the sender the transaction deployed"
        );
        assert_eq!(
            (balance(&db, sender), balance(&db, BENEFICIARY)),
            (U256::zero(), U256::from(SWEPT)),
            "RBK-001 {place}: the sweep"
        );
        let replay = run(&mut db, &tx);
        assert!(
            is_nonce_mismatch(&replay),
            "RBK-001 {place}: a sponsored transaction that sweeps the sender it deploys replayed: {replay:?}"
        );
        assert_eq!(nonce(&db, sender), 2);
    }
}

#[test]
fn sendall_runs_in_frames_and_halts_in_static_contexts() {
    const SENDER: Address = Address::repeat_byte(0x5E);
    const VICTIM: Address = Address::repeat_byte(0xD5);
    const CALLER_CONTRACT: Address = Address::repeat_byte(0xCC);
    const VERIFIER: Address = Address::repeat_byte(0x7E);
    // At the top of a DEFAULT and of a SENDER frame: the frame succeeds, paying
    // the cold access to its target and to the beneficiary, the balance moves
    // with one transfer log, and the code and storage stay. The INVALID after
    // SENDALL never runs.
    let mut victim = sendall_to(BENEFICIARY);
    victim.push(0xFE);
    for (mode, body) in [
        ("DEFAULT", default_frame(Some(VICTIM), Bytes::new())),
        ("SENDER", sender_frame(Some(VICTIM), Bytes::new())),
    ] {
        let tx = frame_tx(SENDER, vec![verify(None, 3), body]);
        let mut db = state(&[
            (SENDER, Seed::with_code(approve_code(3))),
            (
                VICTIM,
                Seed::with_code(victim.clone()).slot(H256::zero(), U256::one()),
            ),
            (BENEFICIARY, Seed::funded()),
        ]);
        let report = run(&mut db, &tx).expect("valid transaction");
        assert_eq!(
            (receipt(&report, 1), frame_logs(&report, 1)),
            ((1, COLD_ACCOUNT + 3 + SENDALL_BASE + COLD_ACCOUNT, 0), 1),
            "RBK-008 SENDALL at the top of a {mode} frame"
        );
        assert_eq!(
            (balance(&db, VICTIM), balance(&db, BENEFICIARY)),
            (U256::zero(), U256::from(RICH) * 2),
            "RBK-008 {mode}: the sweep"
        );
        assert_eq!(
            (code(&db, VICTIM), slot(&db, VICTIM, H256::zero())),
            (Bytes::from(victim.clone()), U256::one()),
            "RBK-008 {mode}: SENDALL changed the code or the storage"
        );
    }

    // To itself: nothing moves, no transfer is logged, and the frame halts
    // successfully.
    let to_itself = vec![0x30, 0xFF, 0xFE]; // ADDRESS; SENDALL; INVALID
    let tx = frame_tx(
        SENDER,
        vec![verify(None, 3), default_frame(Some(VICTIM), Bytes::new())],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (VICTIM, Seed::with_code(to_itself.clone())),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(
        (receipt(&report, 1), frame_logs(&report, 1)),
        ((1, COLD_ACCOUNT + 2 + SENDALL_BASE, 0), 0),
        "RBK-008 SENDALL to itself"
    );
    assert_eq!(
        (balance(&db, VICTIM), code(&db, VICTIM)),
        (U256::from(RICH), Bytes::from(to_itself)),
        "RBK-008 SENDALL to itself burned the balance or changed the code"
    );

    // To a protocol verifier: SENDALL makes no message call, so the verifier
    // does not run and nothing halts. The sweep pays the cold access to the
    // verifier and the creation of its account, and the balance arrives. A
    // later transaction proves a claim with that verifier as before.
    let (secret, signer) = secp_key(0x58);
    let tx = frame_tx(
        SENDER,
        vec![verify(None, 3), default_frame(Some(VICTIM), Bytes::new())],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (
            VICTIM,
            Seed::with_code(sendall_to(FRAME_TX_SECP256K1_VERIFIER)).balance(U256::from(5)),
        ),
        (signer, Seed::with_code(approve_code(3))),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(
        receipt(&report, 1),
        (
            1,
            COLD_ACCOUNT + 3 + SENDALL_BASE + COLD_ACCOUNT + ACCOUNT_WRITE,
            NEW_ACCOUNT_STATE_GAS
        ),
        "RBK-008 SENDALL to a protocol verifier"
    );
    assert_eq!(balance(&db, FRAME_TX_SECP256K1_VERIFIER), U256::from(5));
    assert!(bal_lists(&bal(&mut db), FRAME_TX_SECP256K1_VERIFIER));
    let mut proving = frame_tx(signer, vec![secp_proof(signer), verify(None, 3)]);
    sign(
        &mut proving,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    run(&mut db, &proving).expect("RBK-008 the funded verifier still proves the claim");

    // Under STATICCALL the sweep halts exceptionally and consumes the gas
    // forwarded to it, and nothing moves; under CALL it succeeds.
    for (opcode, result, consumed) in [(0xFAu8, 0u64, true), (0xF1, 1, false)] {
        let tx = frame_tx(
            SENDER,
            vec![
                verify(None, 3),
                default_frame(Some(CALLER_CONTRACT), Bytes::new()),
            ],
        );
        let mut db = state(&[
            (SENDER, Seed::with_code(approve_code(3))),
            (
                CALLER_CONTRACT,
                Seed::with_code(metered_call(opcode, VICTIM)),
            ),
            (VICTIM, Seed::with_code(sendall_to(BENEFICIARY))),
        ]);
        let report = run(&mut db, &tx).expect("valid transaction");
        assert_eq!(receipt(&report, 1).0, 1, "the caller frame succeeds");
        let spent = slot(&db, CALLER_CONTRACT, H256::from_low_u64_be(1));
        assert_eq!(
            (
                slot(&db, CALLER_CONTRACT, H256::zero()),
                spent >= U256::from(50_000),
                balance(&db, VICTIM).is_zero(),
            ),
            (U256::from(result), consumed, !consumed),
            "RBK-008 SENDALL under {opcode:#04x}"
        );
    }

    // A contract verifier runs in the pure context, which is static: the sweep
    // halts it, so the claim never holds, and nothing moves.
    let tx = frame_tx(
        SENDER,
        vec![
            proof_frame(VERIFIER, &claim(&[1u8; 32], &[0u8; 32]), &[], 60_000),
            verify(None, 3),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (VERIFIER, Seed::with_code(sendall_to(BENEFICIARY))),
    ]);
    let result = run(&mut db, &tx);
    assert!(
        format!("{result:?}").contains("InvalidFrameProof"),
        "RBK-008 SENDALL ran in a contract verifier's pure context: {result:?}"
    );
    assert_eq!(
        (balance(&db, VERIFIER), balance(&db, BENEFICIARY)),
        (U256::from(RICH), U256::zero())
    );
}

#[test]
fn exceptional_halt_restores_nested_approval() {
    // Frame 2 runs the sponsor's code, which approves payment two calls deep and
    // then halts exceptionally in the middle call. The halt takes the approval
    // with it, so frame 3, the sponsor's own VERIFY frame, can still approve.
    const SENDER: Address = Address::repeat_byte(0x5E);
    // Empty data: APPROVE(0, 0, 1). One byte: call itself with two bytes of data,
    // then STOP. Two bytes: call itself with no data, then INVALID.
    let sponsor = vec![
        0x36, 0x80, 0x15, 0x60, 0x22, 0x57, // 0x00: size; if size == 0 jump 0x22
        0x60, 0x01, 0x14, 0x60, 0x16, 0x57, // 0x06: if size == 1 jump 0x16
        0x5F, 0x5F, 0x5F, 0x5F, 0x5F, 0x30, 0x5A, 0xF1, 0x50, 0xFE, // 0x0C: middle
        0x5B, 0x5F, 0x5F, 0x60, 0x02, 0x5F, 0x5F, 0x30, 0x5A, 0xF1, 0x50, 0x00, // 0x16: outer
        0x5B, 0x50, 0x60, 0x01, 0x5F, 0x5F, 0xAA, // 0x22: approve payment
    ];
    assert_eq!((sponsor[0x16], sponsor[0x22]), (0x5B, 0x5B));
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 2),
            frame(
                FrameMode::Default,
                1,
                Some(SPONSOR),
                Bytes::from_static(&[0x01]),
                300_000,
                1_000_000,
            ),
            frame(
                FrameMode::Verify,
                1,
                Some(SPONSOR),
                Bytes::new(),
                100_000,
                1_000_000,
            ),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(2))),
        (SPONSOR, Seed::with_code(sponsor)),
    ]);
    let report = run(&mut db, &tx);
    let report = report.unwrap_or_else(|err| {
        panic!("RBK-002 an exceptionally halted call kept its child's approval: {err:?}")
    });
    assert_eq!(
        receipt(&report, 1).0,
        1,
        "the outer call survives its halted child"
    );
    assert_eq!(report.payer_address, Some(SPONSOR));
}

#[test]
fn failed_batch_tail_is_skipped_without_a_checkpoint() {
    // A failed batch of three skips its last two frames, which neither run nor
    // open a checkpoint; the transaction goes on to a frame outside the batch and
    // to a second batch, which commits.
    const SENDER: Address = Address::repeat_byte(0x5E);
    const WRITER: Address = Address::repeat_byte(0x57);
    let revert = Bytes::from_static(&[0x5F, 0x5F, 0xFD]);
    let writer = Bytes::from_static(&[0x60, 0x01, 0x5F, 0x55, 0x00]);
    let batched = |target: Address| {
        let mut f = default_frame(Some(target), Bytes::new());
        f.flags = ATOMIC_BATCH_FLAG;
        f
    };
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 3),
            batched(TARGET),
            batched(WRITER),
            default_frame(Some(WRITER), Bytes::new()),
            batched(WRITER),
            default_frame(Some(WRITER), Bytes::new()),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (TARGET, Seed::with_code(revert)),
        (WRITER, Seed::with_code(writer)),
    ]);
    let report = run(&mut db, &tx);
    let report = report.unwrap_or_else(|err| {
        panic!("RBK-004 skipping a batch tail disturbed the frame checkpoints: {err:?}")
    });
    let statuses: Vec<u8> = (0..6).map(|i| receipt(&report, i).0).collect();
    assert_eq!(
        statuses,
        vec![1, 0, 2, 2, 1, 1],
        "RBK-004 the frame statuses around a failed batch"
    );
    for skipped in [2, 3] {
        assert_eq!(
            receipt(&report, skipped),
            (2, 0, 0),
            "RBK-004 frame {skipped} of a failed batch was not skipped"
        );
    }
    assert_eq!(
        slot(&db, WRITER, H256::zero()),
        U256::one(),
        "RBK-004 the writes after the failed batch"
    );
}

#[test]
fn reverted_storage_is_cold_but_bal_read_remains() {
    // Frame 1 reads slot 5 of the sender and reverts: the read stays in the block
    // access list, but the slot's warmth goes with the frame, so frame 2 pays a
    // cold read again.
    const SENDER: Address = Address::repeat_byte(0x5E);
    // Empty data: APPROVE(0, 0, 3). One byte: SLOAD(5), then REVERT. Otherwise:
    // store in slot 9 the gas from one GAS to the next around an SLOAD(5).
    let full = vec![
        0x36, 0x80, 0x15, 0x60, 0x18, 0x57, // 0x00: if size == 0 jump 0x18
        0x60, 0x01, 0x14, 0x60, 0x1F, 0x57, // 0x06: if size == 1 jump 0x1F
        0x5A, 0x60, 0x05, 0x54, 0x50, 0x5A, 0x90, 0x03, 0x60, 0x09, 0x55, 0x00, // 0x0C
        0x5B, 0x50, 0x60, 0x03, 0x5F, 0x5F, 0xAA, // 0x18: approve
        0x5B, 0x60, 0x05, 0x54, 0x50, 0x5F, 0x5F, 0xFD, // 0x1F: read and revert
    ];
    assert_eq!((full[0x18], full[0x1F]), (0x5B, 0x5B));
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 3),
            sender_frame(None, Bytes::from_static(&[0x01])),
            sender_frame(None, Bytes::from_static(&[0x01, 0x02])),
        ],
    );
    let mut db = state(&[(
        SENDER,
        Seed::with_code(full).slot(H256::from_low_u64_be(5), U256::from(7)),
    )]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(receipt(&report, 1).0, 0, "frame 1 reverts");
    assert_eq!(receipt(&report, 2).0, 1, "frame 2 measures");
    // GAS(2) PUSH1(3) SLOAD POP(2) GAS(2) between the two reads.
    assert_eq!(
        slot(&db, SENDER, H256::from_low_u64_be(9)),
        U256::from(3 + COLD_SLOT + 2 + 2),
        "RBK-005 a reverted frame left its slot warm"
    );
    let bal = bal(&mut db);
    let sender_changes = bal
        .accounts()
        .iter()
        .find(|changes| changes.address == SENDER)
        .expect("the sender is in the block access list");
    let read_or_written = sender_changes.storage_reads.contains(&U256::from(5))
        || sender_changes
            .storage_changes
            .iter()
            .any(|change| change.slot == U256::from(5));
    assert!(
        read_or_written,
        "RBK-005 the reverted read left the block access list"
    );
}

#[test]
fn invalid_late_verify_restores_entire_transaction() {
    // Execution is approved and a SENDER frame writes storage and logs before the
    // sponsor's VERIFY frame fails: the transaction is invalid and leaves nothing,
    // not even a block access list entry.
    const SENDER: Address = Address::repeat_byte(0x5E);
    const WRITER: Address = Address::repeat_byte(0x57);
    let writer = Bytes::from_static(&[0x60, 0x01, 0x5F, 0x55, 0x5F, 0x5F, 0xA0, 0x00]);
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 2),
            sender_frame(Some(WRITER), Bytes::new()),
            frame(
                FrameMode::Verify,
                1,
                Some(SPONSOR),
                Bytes::new(),
                100_000,
                1_000_000,
            ),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(2))),
        (WRITER, Seed::with_code(writer)),
        (
            SPONSOR,
            Seed::with_code(Bytes::from_static(&[0x5F, 0x5F, 0xFD])),
        ),
    ]);
    let result = run(&mut db, &tx);
    assert!(is_invalid_frame_tx(&result), "got {result:?}");
    assert_eq!(slot(&db, WRITER, H256::zero()), U256::zero());
    assert_eq!(nonce(&db, SENDER), 0);
    let bal = bal(&mut db);
    assert!(
        bal.accounts().is_empty(),
        "RBK-006 an invalid transaction left block access list entries: {:?}",
        bal.accounts().iter().map(|a| a.address).collect::<Vec<_>>()
    );
}

#[test]
fn halting_and_reverting_frames_differ_only_in_gas() {
    // EIP-8141 #12776: a frame that halts exceptionally loses its state, logs,
    // refunds, warmth and approvals exactly as a reverting one, and is charged
    // its whole budget instead of what it used. The frame clears a slot that
    // holds 1, so it earns a refund: the control that stops keeps it, with the
    // cleared slot and the log.
    const SENDER: Address = Address::repeat_byte(0x5E);
    const WRITER: Address = Address::repeat_byte(0x57);
    let run_tail = |tail: &[u8]| {
        // SSTORE(0, 0) over a 1; LOG0; then the tail.
        let mut code = vec![0x5F, 0x5F, 0x55, 0x5F, 0x5F, 0xA0];
        code.extend_from_slice(tail);
        let tx = frame_tx(
            SENDER,
            vec![verify(None, 3), sender_frame(Some(WRITER), Bytes::new())],
        );
        let mut db = state(&[
            (SENDER, Seed::with_code(approve_code(3))),
            (
                WRITER,
                Seed::with_code(code).slot(H256::zero(), U256::one()),
            ),
        ]);
        let report = run(&mut db, &tx).expect("valid transaction");
        (report, db)
    };

    let (report, db) = run_tail(&[0x00]);
    assert_eq!(receipt(&report, 1).0, 1, "RBK-003 the control frame failed");
    assert!(
        report.gas_refunded > 0,
        "RBK-003 the control earned no refund to lose"
    );
    assert_eq!(report.logs.len(), 1, "RBK-003 the control lost its log");
    assert_eq!(slot(&db, WRITER, H256::zero()), U256::zero());

    for (tail, halts) in [(&[0x5Fu8, 0x5F, 0xFD][..], false), (&[0xFE][..], true)] {
        let (report, db) = run_tail(tail);
        let tail = tail[tail.len() - 1];
        let (status, execution, state_gas) = receipt(&report, 1);
        assert_eq!(status, 0, "RBK-003 tail {tail:#04x}: the frame succeeded");
        assert_eq!(state_gas, 0, "RBK-003 tail {tail:#04x}: state gas kept");
        assert!(
            report.logs.is_empty(),
            "RBK-003 tail {tail:#04x}: logs kept"
        );
        assert_eq!(
            report.gas_refunded, 0,
            "RBK-003 tail {tail:#04x}: refund kept"
        );
        assert_eq!(
            slot(&db, WRITER, H256::zero()),
            U256::one(),
            "RBK-003 tail {tail:#04x}: storage kept"
        );
        assert_eq!(
            execution == 500_000,
            halts,
            "RBK-003 tail {tail:#04x}: only a halt consumes the whole budget"
        );
    }
}

#[test]
fn an_atomic_batch_unrolled_by_a_halt_restores_warmth_like_a_revert() {
    // EIP-8141: the first frame of an atomic batch warms an account and a slot,
    // clears a slot and logs; the batch's last frame then fails. Whether it
    // reverts, halts on an invalid instruction or runs out of gas, the batch is
    // unrolled alike: a later frame finds the account and the slot cold again and
    // the cleared slot restored, the transaction keeps no log, and only the
    // failing frame's gas differs.
    const SENDER: Address = Address::repeat_byte(0x5E);
    const WRITER: Address = Address::repeat_byte(0x57);
    const FAILER: Address = Address::repeat_byte(0xFA);
    const WARMED: Address = Address::repeat_byte(0xAB);
    // On empty data: BALANCE(WARMED); SLOAD(7); SSTORE(0, 0) over a 1; LOG0; STOP.
    // Otherwise: the gas of BALANCE(WARMED) and of SLOAD(7), each with the PUSH,
    // POP and GAS around it, in slots 0x10 and 0x11.
    let mut writer = vec![0x36, 0x60, 0x00, 0x57]; // if CALLDATASIZE jump measure
    writer.push(0x73);
    writer.extend_from_slice(WARMED.as_bytes());
    writer.extend_from_slice(&[0x31, 0x50, 0x60, 0x07, 0x54, 0x50]);
    writer.extend_from_slice(&[0x5F, 0x5F, 0x55, 0x5F, 0x5F, 0xA0, 0x00]);
    let measure = u8::try_from(writer.len()).expect("short code");
    writer[2] = measure;
    writer.extend_from_slice(&[0x5B, 0x5A, 0x73]);
    writer.extend_from_slice(WARMED.as_bytes());
    writer.extend_from_slice(&[0x31, 0x50, 0x5A, 0x90, 0x03, 0x60, 0x10, 0x55]);
    writer.extend_from_slice(&[
        0x5A, 0x60, 0x07, 0x54, 0x50, 0x5A, 0x90, 0x03, 0x60, 0x11, 0x55,
    ]);
    writer.push(0x00);
    // The PUSH, POP and GAS around each measured instruction.
    const AROUND: u64 = 7;
    const BATCH_BUDGET: u64 = 100_000;

    let run_with_failer = |failer: Vec<u8>, failer_budget: u64| {
        let tx = frame_tx(
            SENDER,
            vec![
                verify(None, 3),
                frame(
                    FrameMode::Sender,
                    ATOMIC_BATCH_FLAG,
                    Some(WRITER),
                    Bytes::new(),
                    BATCH_BUDGET,
                    1_000_000,
                ),
                frame(
                    FrameMode::Sender,
                    0,
                    Some(FAILER),
                    Bytes::new(),
                    failer_budget,
                    0,
                ),
                sender_frame(Some(WRITER), Bytes::from_static(&[0x01])),
            ],
        );
        let mut db = state(&[
            (SENDER, Seed::with_code(approve_code(3))),
            (
                WRITER,
                Seed::with_code(writer.clone()).slot(H256::zero(), U256::one()),
            ),
            (FAILER, Seed::with_code(failer)),
            (WARMED, Seed::funded()),
        ]);
        let report = run(&mut db, &tx).expect("a valid transaction");
        let measured = (
            slot(&db, WRITER, H256::from_low_u64_be(0x10)),
            slot(&db, WRITER, H256::from_low_u64_be(0x11)),
        );
        (report, db, measured)
    };

    // The control: the batch succeeds and the account and the slot stay warm.
    let (report, db, measured) = run_with_failer(vec![0x00], 100_000);
    assert_eq!(receipt(&report, 2).0, 1);
    assert_eq!(
        measured,
        (U256::from(WARM + AROUND), U256::from(WARM + AROUND))
    );
    assert_eq!(slot(&db, WRITER, H256::zero()), U256::zero());
    assert_eq!(report.logs.len(), 1);

    let (reverted, _, reverted_measured) = run_with_failer(vec![0x5F, 0x5F, 0xFD], 100_000);
    for (how, failer, budget) in [
        ("an invalid instruction", vec![0xFE], 100_000),
        // JUMPDEST; PUSH0; JUMP: loops until the budget runs out.
        ("running out of gas", vec![0x5B, 0x5F, 0x56], 30_000),
    ] {
        let (report, mut db, measured) = run_with_failer(failer, budget);
        assert_eq!(
            receipt(&report, 2),
            (0, budget, 0),
            "RBK-007 {how}: the failing frame did not halt with its whole budget"
        );
        assert_eq!(
            measured,
            (
                U256::from(COLD_ACCOUNT + AROUND),
                U256::from(COLD_SLOT + AROUND)
            ),
            "RBK-007 {how}: an unrolled batch left its warmth"
        );
        assert_eq!(
            measured, reverted_measured,
            "RBK-007 {how}: a halt and a revert left different warmth"
        );
        assert_eq!(
            slot(&db, WRITER, H256::zero()),
            U256::one(),
            "RBK-007 {how}: the batch's storage write stayed"
        );
        assert!(report.logs.is_empty(), "RBK-007 {how}: a log stayed");
        // The batch's first frame keeps its status and execution gas, with no
        // state gas, as after a revert; the frames outside the batch match.
        for index in [0, 1, 3] {
            assert_eq!(
                receipt(&report, index),
                receipt(&reverted, index),
                "RBK-007 {how}: frame {index} differs from the reverted batch"
            );
        }
        assert_eq!(receipt(&report, 1).2, 0);
        assert!(
            bal_lists(&bal(&mut db), WARMED),
            "RBK-007 {how}: the read of the warmed account left the block access list"
        );
    }
}
