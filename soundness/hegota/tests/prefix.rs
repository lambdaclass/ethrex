//! The validation prefix the public mempool admits (EIP-8141 §Mempool): its
//! structural rules and budgets (invariants `MPL-011`, `MPL-012`), and the trace
//! rules of the sender's `VERIFY` frame, the only frame the mempool traces: no
//! balance, code, chain or block read (`MPL-013`), no call but a `STATICCALL` to a
//! precompile the pure context permits, with `GAS` only right before one
//! (`MPL-014`), and no read of a frame's execution gas usage (`MPL-015`).

use bytes::Bytes;
use ethrex_common::{
    Address,
    types::{
        APPROVE_EXECUTION, APPROVE_PAYMENT, ATOMIC_BATCH_FLAG, FRAME_TX_EXPIRY_VERIFIER,
        FRAME_TX_EXPIRY_VERIFIER_CODE, FRAME_TX_MAX_VERIFY_GAS, FRAME_TX_MAX_VERIFY_STATE_GAS,
        Frame, FrameMode, FrameTransaction, FrameValidationError, ValidationPrefix,
    },
};
use ethrex_levm::validation_observer::FrameSimViolation;
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0x5E);
const SPONSOR: Address = Address::repeat_byte(0x5B);
const CONTRACT_VERIFIER: Address = Address::repeat_byte(0x7C);

/// An expiry verifier frame with `deadline`.
fn expiry(deadline: u64) -> Frame {
    frame(
        FrameMode::Verify,
        0,
        Some(FRAME_TX_EXPIRY_VERIFIER),
        deadline.to_be_bytes().to_vec(),
        10_000,
        0,
    )
}

/// `[secp256k1 proof, VERIFY(sender, 0x3), SENDER]`.
fn public_tx() -> FrameTransaction {
    let (_, signer) = secp_key(0x11);
    frame_tx(
        SENDER,
        vec![
            secp_proof(signer),
            self_verify(),
            sender_frame(None, Bytes::new()),
        ],
    )
}

#[test]
fn only_a_self_paying_prefix_is_public() {
    let tx = public_tx();
    assert_eq!(
        tx.validation_prefix(),
        Ok(ValidationPrefix {
            verify_index: 1,
            expiry_index: None,
        })
    );
    let shaped = |shape: &dyn Fn(&mut FrameTransaction)| {
        let mut tx = public_tx();
        shape(&mut tx);
        tx.validation_prefix()
    };
    // The sender's VERIFY frame alone, an explicit target, a leanSPHINCS proof and
    // an expiry verifier frame after the proofs are all public.
    assert!(
        shaped(&|tx| {
            tx.frames.remove(0);
        })
        .is_ok()
    );
    assert!(shaped(&|tx| tx.frames[1].target = Some(SENDER)).is_ok());
    assert!(shaped(&|tx| tx.frames.insert(1, lean_proof(&lean_key(0x22).1))).is_ok());
    assert_eq!(
        shaped(&|tx| tx.frames.insert(1, expiry(u64::MAX))),
        Ok(ValidationPrefix {
            verify_index: 2,
            expiry_index: Some(1),
        })
    );

    // A proof frame at a contract verifier, or at the sender through a null target.
    assert_eq!(
        shaped(&|tx| tx.frames[0].target = Some(CONTRACT_VERIFIER)),
        Err(FrameValidationError::ProofFrameNotProtocolVerifier { frame_index: 0 }),
        "MPL-011 a proof frame at a contract verifier opened a public prefix"
    );
    assert_eq!(
        shaped(&|tx| tx.frames[0].target = None),
        Err(FrameValidationError::ProofFrameNotProtocolVerifier { frame_index: 0 }),
        "MPL-011 a proof frame at the sender opened a public prefix"
    );
    // A deploy frame, or a SENDER frame, where the sender's VERIFY frame belongs.
    assert_eq!(
        shaped(&|tx| tx
            .frames
            .insert(1, default_frame(Some(SPONSOR), Bytes::new()))),
        Err(FrameValidationError::UnexpectedPrefixFrame { frame_index: 1 }),
        "MPL-011 a deploy frame opened a public prefix"
    );
    assert_eq!(
        shaped(&|tx| {
            tx.frames.remove(1);
        }),
        Err(FrameValidationError::UnexpectedPrefixFrame { frame_index: 1 })
    );
    // Split approval, an atomic batch flag, or a sponsor's VERIFY frame.
    for flags in [
        APPROVE_EXECUTION,
        APPROVE_PAYMENT,
        APPROVE_EXECUTION_AND_PAYMENT | ATOMIC_BATCH_FLAG,
    ] {
        assert_eq!(
            shaped(&|tx| tx.frames[1].flags = flags),
            Err(FrameValidationError::VerifyFlagsNotExecutionAndPayment {
                frame_index: 1,
                flags,
            }),
            "MPL-011 a VERIFY frame with flags {flags:#04x} opened a public prefix"
        );
    }
    assert_eq!(
        shaped(&|tx| tx.frames[1].target = Some(SPONSOR)),
        Err(FrameValidationError::VerifyTargetNotSender { frame_index: 1 }),
        "MPL-011 a sponsor's VERIFY frame opened a public prefix"
    );
    // No VERIFY frame after the prefix, an expiry verifier frame included.
    for late in [expiry(u64::MAX), verify(Some(SPONSOR), 1)] {
        assert_eq!(
            shaped(&|tx| tx.frames.push(late.clone())),
            Err(FrameValidationError::VerifyFrameAfterPrefix { frame_index: 3 }),
            "MPL-011 a VERIFY frame followed a public prefix"
        );
    }
    assert_eq!(
        shaped(&|tx| tx.frames.truncate(1)),
        Err(FrameValidationError::MissingSenderVerify)
    );
}

#[test]
fn the_public_prefix_budgets_count_its_proof_and_expiry_frames() {
    // [proof, expiry, VERIFY, SENDER] declaring exactly MAX_VERIFY_GAS and
    // MAX_VERIFY_STATE_GAS over its first three frames.
    let at_the_cap = || {
        let mut tx = public_tx();
        tx.frames.insert(1, expiry(u64::MAX));
        let other = tx.frames[0].gas_limit + tx.frames[1].gas_limit;
        tx.frames[2].gas_limit = FRAME_TX_MAX_VERIFY_GAS - other;
        tx.frames[2].state_gas_limit = FRAME_TX_MAX_VERIFY_STATE_GAS - 1;
        tx.frames[0].state_gas_limit = 1;
        // The body declares far more, which does not count.
        tx.frames[3].gas_limit = 10 * FRAME_TX_MAX_VERIFY_GAS;
        tx.frames[3].state_gas_limit = 10 * FRAME_TX_MAX_VERIFY_STATE_GAS;
        tx
    };
    assert!(at_the_cap().validation_prefix().is_ok());
    // One more unit of execution gas in any prefix frame, the proof frame
    // included, is over the cap.
    for index in 0..3 {
        let mut tx = at_the_cap();
        tx.frames[index].gas_limit += 1;
        assert_eq!(
            tx.validation_prefix(),
            Err(FrameValidationError::VerifyGasBudgetExceeded {
                actual: FRAME_TX_MAX_VERIFY_GAS + 1,
                limit: FRAME_TX_MAX_VERIFY_GAS,
            }),
            "MPL-012 frame {index} declared execution gas past MAX_VERIFY_GAS"
        );
    }
    for index in [0, 2] {
        let mut tx = at_the_cap();
        tx.frames[index].state_gas_limit += 1;
        assert_eq!(
            tx.validation_prefix(),
            Err(FrameValidationError::VerifyStateBudgetExceeded {
                actual: FRAME_TX_MAX_VERIFY_STATE_GAS + 1,
                limit: FRAME_TX_MAX_VERIFY_STATE_GAS,
            }),
            "MPL-012 frame {index} declared state gas past MAX_VERIFY_STATE_GAS"
        );
    }
}

/// Simulates `[expiry verifier frame, VERIFY]` of a sender running `code` before
/// it approves both scopes, and returns the first trace violation.
fn violation_of(code: &[u8]) -> Option<FrameSimViolation> {
    let mut code = code.to_vec();
    code.extend_from_slice(&approve_code(APPROVE_EXECUTION_AND_PAYMENT));
    let (_, signer) = secp_key(0x11);
    let tx = frame_tx(
        SENDER,
        vec![secp_proof(signer), expiry(u64::MAX), self_verify()],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(code)),
        (
            FRAME_TX_EXPIRY_VERIFIER,
            Seed::with_code(FRAME_TX_EXPIRY_VERIFIER_CODE.to_vec()),
        ),
    ]);
    let simulation = simulate_prefix(&mut db, &tx);
    simulation.violation
}

/// `opcode` with `inputs` zero operands, its `outputs` results popped.
fn executing(opcode: u8, inputs: usize, outputs: usize) -> Vec<u8> {
    let mut code = vec![0x5F; inputs];
    code.push(opcode);
    code.extend(std::iter::repeat_n(0x50, outputs));
    code
}

#[test]
fn the_senders_verify_frame_reads_no_balance_code_chain_or_block() {
    // The expiry verifier frame before it runs TIMESTAMP untraced, and a frame that
    // reads its own context, its own storage and transient storage breaks no rule.
    let allowed = [
        0x30, 0x50, // ADDRESS POP
        0x33, 0x50, // CALLER POP
        0x34, 0x50, // CALLVALUE POP
        0x46, 0x50, // CHAINID POP
        0x5F, 0x54, 0x50, // SLOAD(0) POP
        0x5F, 0x5C, 0x50, // TLOAD(0) POP
    ];
    assert_eq!(violation_of(&allowed), None);
    for (opcode, inputs, outputs) in [
        (0x31, 1, 1), // BALANCE
        (0x47, 0, 1), // SELFBALANCE
        (0x3B, 1, 1), // EXTCODESIZE
        (0x3C, 4, 0), // EXTCODECOPY
        (0x3F, 1, 1), // EXTCODEHASH
        (0x3A, 0, 1), // GASPRICE
        (0x40, 1, 1), // BLOCKHASH
        (0x41, 0, 1), // COINBASE
        (0x42, 0, 1), // TIMESTAMP
        (0x43, 0, 1), // NUMBER
        (0x44, 0, 1), // PREVRANDAO
        (0x45, 0, 1), // GASLIMIT
        (0x48, 0, 1), // BASEFEE
        (0x4A, 0, 1), // BLOBBASEFEE
        (0x4B, 0, 1), // SLOTNUM
        (0xF1, 7, 1), // CALL
        (0xF2, 7, 1), // CALLCODE
        (0xF4, 6, 1), // DELEGATECALL
    ] {
        assert_eq!(
            violation_of(&executing(opcode, inputs, outputs)),
            Some(FrameSimViolation::BannedOpcode(opcode)),
            "MPL-013 opcode {opcode:#04x} ran unbanned in the sender's VERIFY frame"
        );
    }
}

/// `STATICCALL(gas, callee, 0, 0, 0, 0); POP`, its gas pushed by `gas`.
fn static_call(callee: Address, gas: &[u8]) -> Vec<u8> {
    let mut code = vec![0x5F, 0x5F, 0x5F, 0x5F, 0x73];
    code.extend_from_slice(callee.as_bytes());
    code.extend_from_slice(gas);
    code.extend_from_slice(&[0xFA, 0x50]);
    code
}

#[test]
fn the_senders_verify_frame_calls_only_pure_precompiles() {
    const GAS: &[u8] = &[0x5A];
    const PUSH_GAS: &[u8] = &[0x61, 0x10, 0x00];
    let precompile = Address::from_low_u64_be;
    // SHA-256 and the identity precompile, their gas from GAS or a constant.
    assert_eq!(violation_of(&static_call(precompile(0x02), GAS)), None);
    assert_eq!(violation_of(&static_call(precompile(0x04), PUSH_GAS)), None);
    // ecrecover reads the code of the account it recovers (EIP-8151), and a
    // protocol verifier or a contract is no precompile.
    for callee in [
        precompile(0x01),
        FRAME_TX_SECP256K1_VERIFIER,
        CONTRACT_VERIFIER,
    ] {
        assert_eq!(
            violation_of(&static_call(callee, PUSH_GAS)),
            Some(FrameSimViolation::StaticCallOutsidePureContext(callee)),
            "MPL-014 the sender's VERIFY frame called {callee:?}"
        );
    }
    // GAS anywhere but right before such a call, the last instruction included.
    assert_eq!(
        violation_of(&[0x5A, 0x50]),
        Some(FrameSimViolation::BannedOpcode(0x5A)),
        "MPL-014 GAS ran away from a STATICCALL"
    );
    assert_eq!(
        violation_of_without_approval(&[0x5A]),
        Some(FrameSimViolation::BannedOpcode(0x5A)),
        "MPL-014 GAS ended the sender's VERIFY frame unbanned"
    );
}

/// Like [`violation_of`], for a sender whose whole code is `code`.
fn violation_of_without_approval(code: &[u8]) -> Option<FrameSimViolation> {
    let (_, signer) = secp_key(0x11);
    let tx = frame_tx(SENDER, vec![secp_proof(signer), self_verify()]);
    let mut db = state(&[(SENDER, Seed::with_code(code.to_vec()))]);
    simulate_prefix(&mut db, &tx).violation
}

#[test]
fn the_senders_verify_frame_reads_no_frame_execution_gas() {
    // FRAMEPARAM(param, 0) of the completed proof frame at index 0.
    let frameparam = |param: u8| vec![0x60, param, 0x5F, 0xB3, 0x50];
    assert_eq!(
        violation_of(&frameparam(0x0A)),
        Some(FrameSimViolation::ExecutionGasUsedRead),
        "MPL-015 the sender's VERIFY frame read a frame's execution gas usage"
    );
    // Its state gas usage and its other parameters remain readable.
    for param in [0x00, 0x01, 0x05, 0x09, 0x0B] {
        assert_eq!(violation_of(&frameparam(param)), None, "param {param:#04x}");
    }
}
