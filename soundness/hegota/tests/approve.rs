//! EIP-8141 `APPROVE` in a static context (invariant `APR-001`).

use bytes::Bytes;
use ethrex_common::{Address, H256, U256, types::FrameMode};
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0x5E);
/// The account a frame approves payment for, the frame's resolved target.
const SPONSOR: Address = Address::repeat_byte(0x5B);
/// An account whose code approves payment unconditionally.
const OTHER: Address = Address::repeat_byte(0x0E);
/// The gas each static call forwards.
const FORWARDED: u64 = 50_000;

/// On non-empty call data: `APPROVE(0, 0, inner_scope)`. On empty call data:
/// `STATICCALL` `callee` with `FORWARDED` gas and one byte of call data, then, when
/// `store`, store its result in slot 0 and the gas it took in slot 1, then `tail`.
fn static_call_code(callee: Address, inner_scope: u8, store: bool, tail: &[u8]) -> Bytes {
    let mut code = vec![0x36, 0x15, 0x60, 0x00, 0x57]; // if CALLDATASIZE == 0 jump outer
    code.extend_from_slice(&[0x60, inner_scope, 0x5F, 0x5F, 0xAA]); // APPROVE(0, 0, scope)
    let outer = u8::try_from(code.len()).expect("short code");
    code[3] = outer;
    code.push(0x5B); // JUMPDEST
    code.extend_from_slice(&[0x60, 0x01, 0x5F, 0x53]); // MSTORE8(0, 1)
    code.push(0x5A); // GAS
    code.extend_from_slice(&[0x5F, 0x5F, 0x60, 0x01, 0x5F]); // retLen, retOffset, argsLen, argsOffset
    code.push(0x73);
    code.extend_from_slice(callee.as_bytes());
    code.extend_from_slice(&[0x62, 0x00, 0xC3, 0x50]); // PUSH3 50_000
    code.push(0xFA); // STATICCALL
    code.push(0x5A); // GAS
    if store {
        code.extend_from_slice(&[0x90, 0x60, 0x00, 0x55]); // SSTORE(0, result)
        code.extend_from_slice(&[0x90, 0x03, 0x60, 0x01, 0x55]); // SSTORE(1, before - after)
    } else {
        code.extend_from_slice(&[0x50, 0x50, 0x50]);
    }
    code.extend_from_slice(tail);
    Bytes::from(code)
}

/// `APPROVE(0, 0, scope)`, the tail that ends a frame by approving.
fn approve_tail(scope: u8) -> Vec<u8> {
    vec![0x60, scope, 0x5F, 0x5F, 0xAA]
}

fn call_result(db: &ethrex_levm::db::gen_db::GeneralizedDatabase, at: Address) -> (U256, U256) {
    (
        slot(db, at, H256::zero()),
        slot(db, at, H256::from_low_u64_be(1)),
    )
}

#[test]
fn approve_halts_in_a_static_context_outside_verify_frames() {
    // A DEFAULT frame at the sponsor, allowed to approve payment, calls the sponsor
    // itself with STATICCALL, where APPROVE would set the payer: it halts instead,
    // consuming the gas the call forwarded. The frame then approves payment itself,
    // outside the static call.
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 2),
            // The state budget pays for the slot the frame sets.
            frame(
                FrameMode::Default,
                1,
                Some(SPONSOR),
                Bytes::new(),
                200_000,
                200_000,
            ),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(2))),
        (
            SPONSOR,
            Seed::with_code(static_call_code(SPONSOR, 1, true, &approve_tail(1))),
        ),
    ]);
    let report = run(&mut db, &tx).unwrap_or_else(|err| {
        panic!("APR-001 an APPROVE in a static call of a DEFAULT frame took effect: {err:?}")
    });
    assert_eq!(report.payer_address, Some(SPONSOR));
    let (result, gas) = call_result(&db, SPONSOR);
    assert_eq!(result, U256::zero(), "APR-001 the static APPROVE succeeded");
    assert!(
        gas >= U256::from(FORWARDED),
        "APR-001 the static APPROVE did not halt: the call took {gas}"
    );

    // The same from a static call into another account, whose APPROVE does not run
    // at the frame's resolved target and would only revert: it halts too.
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(2))),
        (
            SPONSOR,
            Seed::with_code(static_call_code(OTHER, 1, true, &approve_tail(1))),
        ),
        (OTHER, Seed::with_code(approve_code(1))),
    ]);
    let report = run(&mut db, &tx).expect("a valid transaction");
    assert_eq!(report.payer_address, Some(SPONSOR));
    let (result, gas) = call_result(&db, SPONSOR);
    assert_eq!(result, U256::zero());
    assert!(
        gas >= U256::from(FORWARDED),
        "APR-001 an APPROVE at another account in a static call reverted instead of halting: the call took {gas}"
    );

    // In a SENDER frame: the frame's target calls itself with STATICCALL.
    const METER: Address = Address::repeat_byte(0x3E);
    let tx = frame_tx(
        SENDER,
        vec![verify(None, 3), sender_frame(Some(METER), Bytes::new())],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (
            METER,
            Seed::with_code(static_call_code(METER, 1, true, &[0x00])),
        ),
    ]);
    let report = run(&mut db, &tx).expect("a valid transaction");
    assert_eq!(receipt(&report, 1).0, 1, "the SENDER frame continues");
    let (result, gas) = call_result(&db, METER);
    assert_eq!(result, U256::zero());
    assert!(
        gas >= U256::from(FORWARDED),
        "APR-001 an APPROVE in a static call of a SENDER frame did not halt: the call took {gas}"
    );

    // Outside a static context APPROVE runs in a SENDER frame: the sender approves
    // execution in its VERIFY frame and payment in a SENDER frame.
    let sender_code = Bytes::from(vec![
        0x36, 0x15, 0x60, 0x0A, 0x57, // if CALLDATASIZE == 0 jump to execution
        0x60, 0x01, 0x5F, 0x5F, 0xAA, // APPROVE(0, 0, 1)
        0x5B, 0x60, 0x02, 0x5F, 0x5F, 0xAA, // JUMPDEST; APPROVE(0, 0, 2)
    ]);
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 2),
            frame(
                FrameMode::Sender,
                1,
                None,
                Bytes::from_static(&[0x01]),
                200_000,
                0,
            ),
        ],
    );
    let mut db = state(&[(SENDER, Seed::with_code(sender_code))]);
    let report = run(&mut db, &tx).expect("APR-001 APPROVE in a SENDER frame was refused");
    assert_eq!(report.payer_address, Some(SENDER));

    // A VERIFY frame is static and may approve, also from a static call to its
    // resolved target.
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 2),
            frame(
                FrameMode::Verify,
                1,
                Some(SPONSOR),
                Bytes::new(),
                200_000,
                0,
            ),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(2))),
        (
            SPONSOR,
            Seed::with_code(static_call_code(SPONSOR, 1, false, &[0x00])),
        ),
    ]);
    let report = run(&mut db, &tx).unwrap_or_else(|err| {
        panic!("APR-001 an APPROVE in a static call of a VERIFY frame was refused: {err:?}")
    });
    assert_eq!(report.payer_address, Some(SPONSOR));
}
