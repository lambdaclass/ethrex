//! EIP-8141 replay protection, the payment nonce, `SELFDESTRUCT` in frames and the
//! rollback of calls, frames and atomic batches (invariants `NON-*`, `RBK-*`).

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{ATOMIC_BATCH_FLAG, FrameMode},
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

#[test]
fn selfdestruct_reverts_before_static_stack_and_gas() {
    const CALLER_CONTRACT: Address = Address::repeat_byte(0xCC);
    const SELF_DESTRUCTOR: Address = Address::repeat_byte(0xD5);
    const SENDER: Address = Address::repeat_byte(0x5E);
    // SELFDESTRUCT with an empty stack: only a revert that precedes the stack
    // read returns the forwarded gas; a stack underflow would consume it.
    for opcode in [0xF1u8, 0xF2, 0xF4, 0xFA] {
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
                Seed::with_code(metered_call(opcode, SELF_DESTRUCTOR)),
            ),
            (SELF_DESTRUCTOR, Seed::with_code(vec![0xFF])),
        ]);
        let report = run(&mut db, &tx).expect("valid transaction");
        assert_eq!(receipt(&report, 1).0, 1, "the caller frame succeeds");
        assert_eq!(slot(&db, CALLER_CONTRACT, H256::zero()), U256::zero());
        let spent = slot(&db, CALLER_CONTRACT, H256::from_low_u64_be(1));
        assert!(
            spent < U256::from(50_000),
            "RBK-001 SELFDESTRUCT under {opcode:#04x} consumed the forwarded gas ({spent})"
        );
        assert_eq!(
            slot(&db, CALLER_CONTRACT, H256::from_low_u64_be(2)),
            U256::zero()
        );
        assert_eq!(code(&db, SELF_DESTRUCTOR), Bytes::from_static(&[0xFF]));
    }
    // At the top of a frame, with a beneficiary: the frame fails, keeping the
    // gas it did not use, and nothing moves, is deleted or is accessed.
    let mut destructor = vec![0x73];
    destructor.extend_from_slice(BENEFICIARY.as_bytes());
    destructor.push(0xFF);
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 3),
            default_frame(Some(SELF_DESTRUCTOR), Bytes::new()),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (SELF_DESTRUCTOR, Seed::with_code(destructor.clone())),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    let (status, execution, state_gas) = receipt(&report, 1);
    assert_eq!(status, 0);
    assert_eq!(execution, COLD_ACCOUNT + 3, "access and PUSH20 only");
    assert_eq!(state_gas, 0);
    assert_eq!(balance(&db, SELF_DESTRUCTOR), U256::from(RICH));
    assert_eq!(code(&db, SELF_DESTRUCTOR), Bytes::from(destructor));
    assert!(
        !bal_lists(&bal(&mut db), BENEFICIARY),
        "the beneficiary was accessed"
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
    // EIP-8141 #12776: the first frame of an atomic batch warms an account and a
    // slot, clears a slot and logs; the batch's last frame then fails. Whether it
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
