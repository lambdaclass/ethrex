//! Dispatcher equivalence for the Hegota instructions, the pure context, the
//! resolution of a frame's target, EIP-8163 `EXTENSION`, and a bounded exhaustive
//! check of frame sequences (invariants `DSP-*`, `EXT-001`, `SM-*`).

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{ATOMIC_BATCH_FLAG, Frame, FrameMode, FrameTransaction},
};
use ethrex_levm::{
    db::gen_db::GeneralizedDatabase,
    errors::{ExecutionReport, TxValidationError, VMError},
};
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0x5E);
const SPONSOR: Address = Address::repeat_byte(0x5B);
const BENEFICIARY: Address = Address::repeat_byte(0xBE);
const VERIFIER: Address = Address::repeat_byte(0x7E);

/// Everything a run can be observed by: the result, the receipts, the gas, the
/// logs, the block access list and the state of `watched`.
#[derive(Debug, PartialEq)]
struct Outcome {
    result: String,
    receipts: Vec<(u8, u64, u64, usize)>,
    gas: Option<(u64, u64, u64)>,
    payer: Option<Address>,
    logs: usize,
    accounts: Vec<(Address, U256, u64, Bytes, Vec<U256>)>,
    bal: String,
}

fn observe(
    seed: &[(Address, Seed)],
    tx: &FrameTransaction,
    dispatch: Dispatch,
    watched: &[Address],
) -> Outcome {
    let mut db = state(seed);
    let result = run_with(&mut db, tx, dispatch);
    let (result_text, receipts, gas, payer, logs) = match &result {
        Ok(report) => (
            format!("{:?}", report.result),
            report
                .frame_results
                .as_ref()
                .map(|results| results.iter().map(|r| (r.0, r.1, r.2, r.3.len())).collect())
                .unwrap_or_default(),
            Some((report.gas_used, report.gas_spent, report.gas_refunded)),
            report.payer_address,
            report.logs.len(),
        ),
        Err(err) => (format!("{err:?}"), Vec::new(), None, None, 0),
    };
    let accounts = watched
        .iter()
        .map(|address| {
            (
                *address,
                balance(&db, *address),
                nonce(&db, *address),
                code(&db, *address),
                (0..4)
                    .map(|key| slot(&db, *address, H256::from_low_u64_be(key)))
                    .collect(),
            )
        })
        .collect();
    let bal = format!("{:?}", bal(&mut db));
    Outcome {
        result: result_text,
        receipts,
        gas,
        payer,
        logs,
        accounts,
        bal,
    }
}

/// Runs `tx` with the runtime dispatcher and with the canonical traced loop and
/// requires the two to be indistinguishable.
fn same_under_both(
    seed: &[(Address, Seed)],
    tx: &FrameTransaction,
    watched: &[Address],
) -> Outcome {
    let runtime = observe(seed, tx, Dispatch::Runtime, watched);
    let traced = observe(seed, tx, Dispatch::Traced, watched);
    assert_eq!(
        runtime,
        traced,
        "DSP-001 the {} dispatcher diverged from the canonical loop",
        dispatcher()
    );
    runtime
}

#[test]
fn hegota_tco_slow_ops_match_canonical() {
    // Frames that reach every Hegota instruction, through the runtime dispatcher
    // (the tail-call one by default) and through the canonical loop.
    const PROBE: Address = Address::repeat_byte(0xB0);
    const DESTRUCTOR: Address = Address::repeat_byte(0xD5);
    const DELEGATED: Address = Address::repeat_byte(0xDA);
    const DELEGATE: Address = Address::repeat_byte(0xDE);
    let (secret, signer) = secp_key(0x42);
    let mut probe = vec![
        0x60, 0x09, 0xB0, 0x5F, 0x55, // SSTORE(0, TXPARAM(9))
        0x60, 0x08, 0x60, 0x00, 0xB3, 0x60, 0x01, 0x55, // SSTORE(1, FRAMEPARAM(8, 0))
        0x60, 0x02, 0x60, 0x00, 0xB1, 0x60, 0x02, 0x55, // SSTORE(2, FRAMEDATALOAD(0, 2))
    ];
    // HASCLAIM of the proven secp256k1 claim, stored in slot 3.
    probe.extend_from_slice(&mstore_bytes(&claim(
        H256::from(signer).as_bytes(),
        &[0u8; 32],
    )));
    probe.extend_from_slice(&push32(U256::from(66)));
    probe.extend_from_slice(&push32(U256::zero()));
    probe.extend_from_slice(&push32(U256::from_big_endian(
        H256::from(FRAME_TX_SECP256K1_VERIFIER).as_bytes(),
    )));
    probe.extend_from_slice(&[0xB4, 0x60, 0x03, 0x55]);
    // A CALL into SENDALL, then EXTENSION, which halts the frame.
    probe.extend_from_slice(&call_code(0xF1, DESTRUCTOR));
    probe.push(0x00);
    let mut destructor = vec![0x73];
    destructor.extend_from_slice(BENEFICIARY.as_bytes());
    destructor.push(0xFF);
    let mut tx = frame_tx(
        SENDER,
        vec![
            secp_proof(signer),
            verify(None, 3),
            default_frame(Some(PROBE), Bytes::from_static(&[0xAB; 40])),
            sender_frame(Some(DELEGATED), Bytes::new()),
            default_frame(Some(DESTRUCTOR), Bytes::new()),
            default_frame(Some(Address::repeat_byte(0xAE)), Bytes::new()),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let seed = [
        (SENDER, Seed::with_code(approve_code(3))),
        (PROBE, Seed::with_code(probe)),
        (DESTRUCTOR, Seed::with_code(destructor)),
        (
            DELEGATED,
            Seed::with_code(ecdsa_disabled_indicator(DELEGATE)),
        ),
        (DELEGATE, Seed::with_code(setselfdelegate_code(BENEFICIARY))),
        (Address::repeat_byte(0xAE), Seed::with_code(vec![0xAE])),
    ];
    let outcome = same_under_both(
        &seed,
        &tx,
        &[SENDER, PROBE, DESTRUCTOR, DELEGATED, BENEFICIARY],
    );
    let statuses: Vec<u8> = outcome.receipts.iter().map(|r| r.0).collect();
    assert_eq!(
        statuses,
        vec![1, 1, 1, 1, 1, 0],
        "DSP-001 Hegota instruction semantics under the {} dispatcher",
        dispatcher()
    );
}

#[test]
fn proof_context_never_executes_compiled_environment_reads() {
    // A contract verifier runs in the pure context, whichever dispatcher the
    // node uses: reading its own address, the origin, the caller, the gas price,
    // a block field or storage is an exceptional halt, so the claim never holds.
    for (name, code) in [
        ("ADDRESS", vec![0x30, 0x50, 0x00]),
        ("ORIGIN", vec![0x32, 0x50, 0x00]),
        ("CALLER", vec![0x33, 0x50, 0x00]),
        ("GASPRICE", vec![0x3A, 0x50, 0x00]),
        ("TIMESTAMP", vec![0x42, 0x50, 0x00]),
        ("SLOAD", vec![0x5F, 0x54, 0x50, 0x00]),
        ("TLOAD", vec![0x5F, 0x5C, 0x50, 0x00]),
    ] {
        let tx = frame_tx(
            SENDER,
            vec![
                proof_frame(VERIFIER, &claim(&[1u8; 32], &[0u8; 32]), &[], 60_000),
                verify(None, 3),
            ],
        );
        let seed = [
            (SENDER, Seed::with_code(approve_code(3))),
            (VERIFIER, Seed::with_code(code)),
        ];
        let runtime = observe(&seed, &tx, Dispatch::Runtime, &[SENDER]);
        assert!(
            runtime.result.contains("InvalidFrameProof"),
            "DSP-002 {name} ran in the pure context under the {} dispatcher: {}",
            dispatcher(),
            runtime.result
        );
        same_under_both(&seed, &tx, &[SENDER]);
    }
    // The pure computation it is allowed still holds.
    let tx = frame_tx(
        SENDER,
        vec![
            proof_frame(VERIFIER, &claim(&[1u8; 32], &[0u8; 32]), &[], 60_000),
            verify(None, 3),
        ],
    );
    let seed = [
        (SENDER, Seed::with_code(approve_code(3))),
        (
            VERIFIER,
            Seed::with_code(vec![0x36, 0x5F, 0x35, 0x01, 0x50, 0x00]),
        ),
    ];
    let outcome = same_under_both(&seed, &tx, &[SENDER]);
    assert!(outcome.gas.is_some(), "{}", outcome.result);
}

/// A named code shape around one opcode byte, and the status it must end with.
type OpcodePattern = (&'static str, fn(u8) -> Vec<u8>, u8);

#[test]
fn extension_matches_invalid_and_preserves_jumpdest() {
    // EIP-8163: EXTENSION (0xae) is a one-byte instruction that halts exactly as
    // INVALID (0xfe) does: it takes no immediate, so it never hides a JUMPDEST,
    // and inside PUSH data it is data.
    let patterns: [OpcodePattern; 6] = [
        ("reachable", |x| vec![x], 0),
        ("unreachable", |x| vec![0x00, x], 1),
        (
            "jumpdest after it",
            |x| vec![0x60, 0x04, 0x56, x, 0x5B, 0x00],
            1,
        ),
        ("truncated PUSH data", |x| vec![0x61, x], 1),
        (
            "jump into PUSH data",
            |x| vec![0x60, 0x05, 0x56, 0x62, x, 0x5B, 0x00, 0x00],
            0,
        ),
        (
            "ae5b at the end",
            |x| vec![0x60, 0x04, 0x56, 0x00, x, 0x5B],
            0,
        ),
    ];
    const TARGET: Address = Address::repeat_byte(0x7A);
    for (name, pattern, expected) in patterns {
        let mut receipts = Vec::new();
        for opcode in [0xAEu8, 0xFE] {
            let tx = frame_tx(
                SENDER,
                vec![verify(None, 3), default_frame(Some(TARGET), Bytes::new())],
            );
            let seed = [
                (SENDER, Seed::with_code(approve_code(3))),
                (TARGET, Seed::with_code(pattern(opcode))),
            ];
            let outcome = same_under_both(&seed, &tx, &[TARGET]);
            receipts.push(outcome.receipts[1]);
        }
        assert_eq!(
            receipts[0], receipts[1],
            "EXT-001 {name}: EXTENSION and INVALID diverged"
        );
        assert_eq!(receipts[0].0, expected, "EXT-001 {name}: EXTENSION status");
        if expected == 0 {
            assert_eq!(
                receipts[0].1, 500_000,
                "EXT-001 {name}: a halt consumes the frame"
            );
        }
    }
}

// ==================== Bounded exhaustive frame sequences ====================

/// Frame bodies the bounded check draws from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Body {
    /// Writes slot 0, logs, and stops.
    Writes,
    /// Writes slot 1, then reverts.
    Reverts,
    /// Writes slot 2, then halts exceptionally.
    Halts,
    /// Sweeps its balance to the beneficiary with SENDALL, which halts the frame
    /// successfully.
    Sweeps,
}

const BODIES: [Body; 4] = [Body::Writes, Body::Reverts, Body::Halts, Body::Sweeps];

fn body_address(body: Body) -> Address {
    match body {
        Body::Writes => Address::repeat_byte(0xA1),
        Body::Reverts => Address::repeat_byte(0xA2),
        Body::Halts => Address::repeat_byte(0xA3),
        Body::Sweeps => Address::repeat_byte(0xA4),
    }
}

fn body_code(body: Body) -> Vec<u8> {
    match body {
        Body::Writes => vec![0x60, 0x01, 0x5F, 0x55, 0x5F, 0x5F, 0xA0, 0x00],
        Body::Reverts => vec![0x60, 0x01, 0x60, 0x01, 0x55, 0x5F, 0x5F, 0xFD],
        Body::Halts => vec![0x60, 0x01, 0x60, 0x02, 0x55, 0xFE],
        Body::Sweeps => {
            let mut code = vec![0x73];
            code.extend_from_slice(BENEFICIARY.as_bytes());
            code.push(0xFF);
            code
        }
    }
}

/// One body frame: what it runs, as which mode, and whether it is batched with
/// the frame after it.
#[derive(Clone, Copy, Debug)]
struct Step {
    body: Body,
    mode: FrameMode,
    batched: bool,
}

fn steps() -> Vec<Step> {
    let mut all = Vec::new();
    for body in BODIES {
        for mode in [FrameMode::Default, FrameMode::Sender] {
            for batched in [false, true] {
                all.push(Step {
                    body,
                    mode,
                    batched,
                });
            }
        }
    }
    all
}

fn body_frame(step: Step) -> Frame {
    let mut frame = frame(
        step.mode,
        if step.batched { ATOMIC_BATCH_FLAG } else { 0 },
        Some(body_address(step.body)),
        Bytes::new(),
        100_000,
        500_000,
    );
    frame.value = U256::zero();
    frame
}

/// Checks one transaction: the two dispatchers agree, and the invariants of
/// replay protection, single payment and rollback hold.
fn check_sequence(sequence: &[Step], late_payment: bool, sponsor_pays: bool) -> bool {
    let mut frames = vec![verify(None, 2)];
    let pay = frame(
        FrameMode::Verify,
        1,
        Some(SPONSOR),
        Bytes::new(),
        100_000,
        500_000,
    );
    if !late_payment {
        frames.push(pay.clone());
    }
    frames.extend(sequence.iter().copied().map(body_frame));
    if late_payment {
        frames.push(pay);
    }
    let tx = frame_tx(SENDER, frames);
    let sponsor_code = if sponsor_pays {
        approve_code(1)
    } else {
        Bytes::from_static(&[0x5F, 0x5F, 0xFD])
    };
    let mut seed = vec![
        (SENDER, Seed::with_code(approve_code(2)).nonce(5)),
        (SPONSOR, Seed::with_code(sponsor_code)),
    ];
    for body in BODIES {
        seed.push((body_address(body), Seed::with_code(body_code(body))));
    }
    let mut watched = vec![SENDER, SPONSOR, BENEFICIARY];
    watched.extend(BODIES.iter().map(|body| body_address(*body)));
    let mut tx = tx;
    tx.nonce = 5;
    let outcome = same_under_both(&seed, &tx, &watched);
    let account = |address: Address| {
        outcome
            .accounts
            .iter()
            .find(|account| account.0 == address)
            .expect("watched")
    };

    // Valid exactly when the sponsor approves payment and the static rules
    // hold: the atomic batch flag needs a following frame that is not VERIFY,
    // so a batched last body is invalid, whether the transaction ends there or
    // the late pay frame follows it.
    let expected_valid = sponsor_pays && !sequence.last().is_some_and(|step| step.batched);
    assert_eq!(
        outcome.gas.is_some(),
        expected_valid,
        "SM-001 the transaction's validity: {}",
        outcome.result
    );
    if outcome.gas.is_none() {
        // Invalid: nothing changes, nothing is recorded.
        let mut db = state(&seed);
        let initial: Vec<_> = watched
            .iter()
            .map(|a| {
                (
                    balance(&db, *a),
                    nonce(&db, *a),
                    slot(&db, *a, H256::zero()),
                )
            })
            .collect();
        let after: Vec<_> = outcome
            .accounts
            .iter()
            .map(|a| (a.1, a.2, a.4[0]))
            .collect();
        assert_eq!(
            initial, after,
            "SM-001 an invalid transaction changed state"
        );
        assert_eq!(outcome.bal, format!("{:?}", bal(&mut db)));
        return false;
    }
    // Valid: exactly one payment, by the sponsor, took the sender's nonce once.
    assert_eq!(outcome.payer, Some(SPONSOR), "SM-001 the payer");
    assert_eq!(
        account(SENDER).2,
        6,
        "SM-001 the sender's nonce moved by one"
    );

    // Receipts, against a model of the writer's slot 0 and of the sweeper's
    // balance: a Writes frame succeeds and is charged a slot's state gas when it
    // finds the slot still zero; a Sweeps frame succeeds and, when it finds its
    // balance still there, moves it to the beneficiary, which it creates, with
    // one transfer log; a Reverts or a Halts frame fails and skips the rest of its
    // batch. A batch with a failing body keeps its frames' status but loses their
    // effects, state gas and logs included, and leaves the slot and the balance
    // as it found them.
    let first_body = outcome.receipts.len() - sequence.len() - usize::from(late_payment);
    let receipts = &outcome.receipts[first_body..first_body + sequence.len()];
    let mut slot_set = false;
    let mut swept = false;
    let mut expected_writes = 0usize;
    let mut index = 0;
    while index < sequence.len() {
        let mut end = index;
        while sequence[end].batched && end + 1 < sequence.len() {
            end += 1;
        }
        let batch = index..=end;
        let failed = batch
            .clone()
            .any(|i| matches!(sequence[i].body, Body::Reverts | Body::Halts));
        let mut slot_set_in_batch = slot_set;
        let mut swept_in_batch = swept;
        let mut skipping = false;
        for i in batch {
            let receipt = receipts[i];
            if skipping {
                assert_eq!(receipt, (2, 0, 0, 0), "SM-001 a skipped frame ran");
                continue;
            }
            match sequence[i].body {
                Body::Writes => {
                    let state_gas = if slot_set_in_batch { 0 } else { SLOT_STATE_GAS };
                    slot_set_in_batch = true;
                    if failed {
                        assert_eq!(
                            (receipt.0, receipt.2, receipt.3),
                            (1, 0, 0),
                            "SM-001 an unrolled write kept its state gas or log"
                        );
                    } else {
                        expected_writes += 1;
                        assert_eq!(
                            (receipt.0, receipt.2, receipt.3),
                            (1, state_gas, 1),
                            "SM-001 a surviving write's status, state gas or log"
                        );
                    }
                }
                Body::Sweeps => {
                    let moves = !swept_in_batch;
                    swept_in_batch = true;
                    let (state_gas, logs) = if moves && !failed {
                        (NEW_ACCOUNT_STATE_GAS, 1)
                    } else {
                        (0, 0)
                    };
                    assert_eq!(
                        (receipt.0, receipt.2, receipt.3),
                        (1, state_gas, logs),
                        "SM-001 a sweep's status, state gas or log"
                    );
                    assert!(receipt.1 < 100_000, "SM-001 a sweep consumed its frame");
                }
                Body::Reverts => {
                    assert_eq!(
                        (receipt.0, receipt.2, receipt.3),
                        (0, 0, 0),
                        "SM-001 a reverted frame's status, state gas or logs"
                    );
                    assert!(receipt.1 < 100_000, "SM-001 a revert kept its unused gas");
                    skipping = end > i;
                }
                Body::Halts => {
                    assert_eq!(receipt, (0, 100_000, 0, 0), "SM-001 a halt");
                    skipping = end > i;
                }
            }
        }
        if !failed {
            slot_set = slot_set_in_batch;
            swept = swept_in_batch;
        }
        index = end + 1;
    }
    let writer = account(body_address(Body::Writes));
    assert_eq!(
        writer.4[0],
        U256::from(u8::from(expected_writes > 0)),
        "SM-001 the surviving writes"
    );
    assert_eq!(
        (
            account(BENEFICIARY).1,
            account(body_address(Body::Sweeps)).1
        ),
        if swept {
            (U256::from(RICH), U256::zero())
        } else {
            (U256::zero(), U256::from(RICH))
        },
        "SM-001 the surviving sweep"
    );
    assert_eq!(
        outcome.logs,
        expected_writes + usize::from(swept),
        "SM-001 the surviving logs"
    );
    for body in [Body::Reverts, Body::Halts] {
        assert!(
            account(body_address(body)).4.iter().all(U256::is_zero),
            "SM-001 a failed frame's write survived"
        );
    }
    true
}

#[test]
fn bounded_frame_sequences_keep_replay_payment_rollback_and_dispatch() {
    let steps = steps();
    let mut valid = 0usize;
    let mut checked = 0usize;
    // Every sequence of up to three body frames, each paid early or late, by a
    // sponsor that approves or refuses.
    for length in 1..=3usize {
        let mut indices = vec![0usize; length];
        loop {
            let sequence: Vec<Step> = indices.iter().map(|&i| steps[i]).collect();
            for late_payment in [false, true] {
                for sponsor_pays in [true, false] {
                    if check_sequence(&sequence, late_payment, sponsor_pays) {
                        valid += 1;
                    }
                    checked += 1;
                }
            }
            let mut position = 0;
            loop {
                if position == length {
                    break;
                }
                indices[position] += 1;
                if indices[position] < steps.len() {
                    break;
                }
                indices[position] = 0;
                position += 1;
            }
            if position == length {
                break;
            }
        }
    }
    assert_eq!(checked, 4 * (16 + 16 * 16 + 16 * 16 * 16));
    // Valid: the sponsor pays, early or late, and the last body is one of the 8
    // unbatched steps.
    assert_eq!(
        valid,
        2 * 8 * (1 + 16 + 16 * 16),
        "SM-001 the number of valid transactions"
    );
}

#[test]
fn a_report_is_never_produced_for_an_unpaid_transaction() {
    // The smallest unpaid transaction is invalid with the dedicated error.
    let tx = frame_tx(SENDER, vec![verify(None, 2)]);
    let mut db = state(&[(SENDER, Seed::with_code(approve_code(2)))]);
    let result: Result<ExecutionReport, VMError> = run(&mut db, &tx);
    assert!(
        matches!(&result, Err(VMError::TxValidation(e)) if matches!(e.as_ref(), TxValidationError::InvalidFrameTransaction)),
        "SM-002 an unpaid transaction was not invalid: {result:?}"
    );
    let _: &GeneralizedDatabase = &db;
}

// ==================== Frame target resolution ====================

#[test]
fn active_precompile_frame_ignores_a_delegation_indicator() {
    // An active precompile is dispatched before any code is resolved: a
    // delegation indicator stored at its address is not followed. The frame runs
    // the precompile at its own address, pays its warm access and the
    // precompile's price, and never charges, reads or records the delegate, which
    // the state here does not even hold.
    const DELEGATE: Address = Address::repeat_byte(0xDE);
    let identity = Address::from_low_u64_be(4);
    // A precompile is warm, and the identity precompile costs 15 plus 3 per word.
    let expected_gas = WARM + 15 + 3;
    for (delegation, indicator) in [
        ("EIP-7702", eip7702_indicator(DELEGATE)),
        ("EIP-7851", ecdsa_disabled_indicator(DELEGATE)),
    ] {
        let tx = frame_tx(
            SENDER,
            vec![
                verify(None, 3),
                default_frame(Some(identity), Bytes::from_static(b"hegota")),
            ],
        );
        let mut db = state_missing(
            &[
                (SENDER, Seed::with_code(approve_code(3))),
                (identity, Seed::with_code(indicator)),
            ],
            &[DELEGATE],
        );
        let report = run(&mut db, &tx).unwrap_or_else(|err| {
            panic!("DSP-003 {delegation}: the precompile frame read the delegate: {err:?}")
        });
        assert_eq!(
            receipt(&report, 1),
            (1, expected_gas, 0),
            "DSP-003 {delegation}: the frame did not run the precompile at its own address"
        );
        assert!(
            !bal_lists(&bal(&mut db), DELEGATE),
            "DSP-003 {delegation}: the delegate was recorded"
        );
    }
}

#[test]
fn top_level_frame_pays_for_a_delegate_before_reading_it() {
    // A frame whose budget covers its target's access but not the access of the
    // delegate the target's indicator names halts, consuming its budget, without
    // warming, reading or recording the delegate: on a state that omits the
    // delegate, as an execution witness omits an account no one paid to reach,
    // the transaction still executes. One more gas pays for the delegate, whose
    // code then runs.
    const DELEGATED: Address = Address::repeat_byte(0xDA);
    const DELEGATE: Address = Address::repeat_byte(0xDE);
    // Both accounts are cold: the target's access, then the delegate's.
    let paid = COLD_ACCOUNT + COLD_ACCOUNT;
    for (delegation, indicator) in [
        ("EIP-7702", eip7702_indicator(DELEGATE)),
        ("EIP-7851", ecdsa_disabled_indicator(DELEGATE)),
    ] {
        for budget in [COLD_ACCOUNT, paid - 1] {
            let tx = frame_tx(
                SENDER,
                vec![
                    verify(None, 3),
                    frame(
                        FrameMode::Default,
                        0,
                        Some(DELEGATED),
                        Bytes::new(),
                        budget,
                        0,
                    ),
                ],
            );
            let mut db = state_missing(
                &[
                    (SENDER, Seed::with_code(approve_code(3))),
                    (DELEGATED, Seed::with_code(indicator.clone())),
                ],
                &[DELEGATE],
            );
            let report = run(&mut db, &tx).unwrap_or_else(|err| {
                panic!("DSP-004 {delegation}, budget {budget}: the frame read the delegate it did not pay for: {err:?}")
            });
            assert_eq!(
                receipt(&report, 1),
                (0, budget, 0),
                "DSP-004 {delegation}, budget {budget}: the frame did not halt on the delegate's access"
            );
            let bal = bal(&mut db);
            assert!(
                bal_lists(&bal, DELEGATED),
                "DSP-004 {delegation}: the paid target was not recorded"
            );
            assert!(
                !bal_lists(&bal, DELEGATE),
                "DSP-004 {delegation}, budget {budget}: the unpaid delegate was recorded"
            );
        }

        // Paid: the delegate is read and recorded, and its code runs.
        let tx = frame_tx(
            SENDER,
            vec![
                verify(None, 3),
                frame(
                    FrameMode::Default,
                    0,
                    Some(DELEGATED),
                    Bytes::new(),
                    paid,
                    0,
                ),
            ],
        );
        let mut db = state(&[
            (SENDER, Seed::with_code(approve_code(3))),
            (DELEGATED, Seed::with_code(indicator)),
            (DELEGATE, Seed::with_code(Bytes::from_static(&[0x00]))),
        ]);
        let report = run(&mut db, &tx).expect("DSP-004 a valid transaction");
        assert_eq!(
            receipt(&report, 1),
            (1, paid, 0),
            "DSP-004 {delegation}: the paid delegation did not run the delegate's code"
        );
        assert!(
            bal_lists(&bal(&mut db), DELEGATE),
            "DSP-004 {delegation}: the paid delegate was not recorded"
        );
    }
}
