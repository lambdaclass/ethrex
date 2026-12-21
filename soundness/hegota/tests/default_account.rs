//! EIP-8141 default code: delegation to the default code, keyed accounts, the
//! account key, the one-byte operation selectors, and the set-key, set-delegate and
//! vouch operations (invariants `KEY-*`, `VCH-003`).

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{FrameMode, key_storage_words},
};
use ethrex_levm::errors::{TxValidationError, VMError};
use ethrex_soundness_hegota::*;

/// A contract verifier that accepts every claim.
const ACCEPTING_VERIFIER: Address = Address::repeat_byte(0x7E);
/// A contract the sender may delegate to.
const WALLET: Address = Address::repeat_byte(0x3A);

fn set_key_data(verifier: Address, key: &[u8]) -> Bytes {
    Bytes::from([&[SET_KEY_SELECTOR][..], verifier.as_bytes(), key].concat())
}

fn set_delegate_data(delegate: Address) -> Bytes {
    Bytes::from([&[SET_DELEGATE_SELECTOR][..], delegate.as_bytes()].concat())
}

/// The storage words of a keyed account holding `key` under `verifier`.
fn key_words(verifier: Address, key: &[u8]) -> Vec<(H256, U256)> {
    key_storage_words(verifier, key)
        .expect("a key of 32 to 64 bytes")
        .into_iter()
        .enumerate()
        .map(|(index, word)| {
            (
                key_slot(index as u64),
                U256::from_big_endian(word.as_bytes()),
            )
        })
        .collect()
}

/// A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, holding `key` under `verifier`.
fn keyed(verifier: Address, key: &[u8]) -> Seed {
    let mut seed = Seed::with_code(ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
    for (slot, value) in key_words(verifier, key) {
        seed = seed.slot(slot, value);
    }
    seed
}

/// A keyed account whose key is the secp256k1 key of its own address, so a
/// secp256k1 proof frame of `account` proves it.
fn keyed_by_own_secp_key(account: Address) -> Seed {
    keyed(FRAME_TX_SECP256K1_VERIFIER, H256::from(account).as_bytes())
}

/// A proof frame at the accepting contract verifier claiming `key` over the
/// 32-byte signature hash.
fn accepted_claim(key: &[u8]) -> ethrex_common::types::Frame {
    proof_frame(ACCEPTING_VERIFIER, &claim(key, &[0u8; 32]), &[], 50_000)
}

fn accepting_verifier() -> (Address, Seed) {
    (
        ACCEPTING_VERIFIER,
        Seed::with_code(Bytes::from_static(&[0x00])),
    )
}

fn storage_reads(
    bal: &ethrex_common::types::block_access_list::BlockAccessList,
    address: Address,
) -> Vec<U256> {
    bal.accounts()
        .iter()
        .find(|changes| changes.address == address)
        .map(|changes| {
            let mut slots = changes.storage_reads.clone();
            slots.extend(changes.storage_changes.iter().map(|change| change.slot));
            slots.sort();
            slots
        })
        .unwrap_or_default()
}

fn key_slot_word(index: u64) -> U256 {
    U256::from_big_endian(key_slot(index).as_bytes())
}

#[test]
fn native_default_dispatch_never_accesses_delegate() {
    // A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, runs the default code without
    // following its indicator: its VERIFY frame approves on the key in its storage,
    // paying only the sender's warm access and the reads of its two key words, and
    // `DEFAULT_ACCOUNT` is neither read, warmed nor recorded.
    let (secret, sender) = secp_key(0x71);
    let mut tx = frame_tx(sender, vec![secp_proof(sender), verify(None, 3)]);
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut db = state(&[(sender, keyed_by_own_secp_key(sender))]);
    let report = run(&mut db, &tx).unwrap_or_else(|err| {
        panic!("KEY-001 the default code did not run for a keyed account: {err:?}")
    });
    assert_eq!(
        receipt(&report, 1),
        (1, WARM + 2 * COLD_SLOT, 0),
        "KEY-001 the frame paid for more than its target and its key"
    );
    assert!(
        !bal_lists(&bal(&mut db), DEFAULT_ACCOUNT),
        "KEY-001 DEFAULT_ACCOUNT was recorded"
    );

    // An ordinary call to the same account follows the indicator: it pays for
    // `DEFAULT_ACCOUNT` and records it, and runs the empty code found there.
    const CALLER: Address = Address::repeat_byte(0xCA);
    let mut tx = frame_tx(
        sender,
        vec![
            secp_proof(sender),
            verify(None, 3),
            default_frame(Some(CALLER), Bytes::new()),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut caller = call_code(0xF1, sender);
    caller.push(0x00);
    let mut db = state(&[
        (sender, keyed_by_own_secp_key(sender)),
        (CALLER, Seed::with_code(caller)),
    ]);
    run(&mut db, &tx).expect("valid transaction");
    assert!(bal_lists(&bal(&mut db), DEFAULT_ACCOUNT));
}

#[test]
fn an_eip7702_delegation_to_the_default_account_is_an_ordinary_delegation() {
    // `0xef0100 || DEFAULT_ACCOUNT` does not run the default code. A VERIFY frame at
    // such a sender follows the delegation to the empty code at `DEFAULT_ACCOUNT`,
    // which approves nothing, so even a valid secp256k1 claim of the sender, whose
    // ECDSA key is still on, leaves the transaction without a payer.
    let (secret, sender) = secp_key(0x72);
    let mut tx = frame_tx(sender, vec![secp_proof(sender), verify(None, 3)]);
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut db = state(&[(sender, Seed::with_code(eip7702_indicator(DEFAULT_ACCOUNT)))]);
    let result = run(&mut db, &tx);
    assert!(
        is_invalid(&result),
        "KEY-009 a VERIFY frame at 0xef0100 || DEFAULT_ACCOUNT approved: {result:?}"
    );

    // A frame at such an account pays for the delegate's access and records it, as
    // for any delegation to an address without code, and runs empty code: data that
    // would select the set-delegate operation changes nothing.
    const DELEGATING: Address = Address::repeat_byte(0xD7);
    let tx = frame_tx(
        SENDER,
        vec![
            verify(None, 3),
            default_frame(Some(DELEGATING), set_delegate_data(WALLET)),
        ],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (
            DELEGATING,
            Seed::with_code(eip7702_indicator(DEFAULT_ACCOUNT)),
        ),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(
        receipt(&report, 1),
        (1, COLD_ACCOUNT + COLD_ACCOUNT, 0),
        "KEY-009 the frame did not pay for DEFAULT_ACCOUNT as a delegate"
    );
    assert!(
        bal_lists(&bal(&mut db), DEFAULT_ACCOUNT),
        "KEY-009 DEFAULT_ACCOUNT was not recorded as a delegate"
    );
    assert_eq!(code(&db, DELEGATING), eip7702_indicator(DEFAULT_ACCOUNT));
}

#[test]
fn operations_are_selected_by_the_first_data_byte() {
    // A keyed account's SENDER frames at itself: the first byte of the data selects
    // the operation, 0x00 set-delegate, 0x01 set-key and 0x02 vouch, and each of
    // them reverts on data of another length before reading the key. Any other
    // first byte, an ABI selector among them, and empty data run empty code, which
    // pays only the sender's warm access and changes nothing.
    let (secret, sender) = secp_key(0x74);
    let abi_selector: Vec<u8> = [0xca, 0x5e, 0xb5, 0xe1]
        .into_iter()
        .chain(WALLET.as_bytes().iter().copied())
        .collect();
    let cases: [(&str, Vec<u8>, u8); 7] = [
        (
            "the set-delegate selector alone",
            vec![SET_DELEGATE_SELECTOR],
            0,
        ),
        ("the set-key selector alone", vec![SET_KEY_SELECTOR], 0),
        ("the vouch selector alone", vec![VOUCH_SELECTOR], 0),
        (
            "the first byte past the selectors",
            [&[VOUCH_SELECTOR + 1][..], &[0u8; 64]].concat(),
            1,
        ),
        ("a first byte of 0xff", vec![0xff; 65], 1),
        ("an ABI selector", abi_selector, 1),
        ("empty data", Vec::new(), 1),
    ];
    let mut frames = vec![secp_proof(sender), verify(None, 3)];
    frames.extend(
        cases
            .iter()
            .map(|(_, data, _)| sender_frame(None, Bytes::from(data.clone()))),
    );
    let mut tx = frame_tx(sender, frames);
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut db = state(&[(sender, keyed_by_own_secp_key(sender))]);
    let report = run(&mut db, &tx).expect("valid transaction");
    for (index, (case, _, status)) in cases.iter().enumerate() {
        assert_eq!(
            receipt(&report, index + 2),
            (*status, WARM, 0),
            "KEY-010 {case}"
        );
    }
    assert_eq!(code(&db, sender), ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
}

#[test]
fn proof_frame_never_runs_default_code() {
    // A verifier cannot be an account delegated to the default code.
    for indicator in [
        eip7702_indicator(DEFAULT_ACCOUNT),
        ecdsa_disabled_indicator(DEFAULT_ACCOUNT),
    ] {
        const VERIFIER: Address = Address::repeat_byte(0x81);
        const SENDER: Address = Address::repeat_byte(0x5E);
        let tx = frame_tx(
            SENDER,
            vec![
                proof_frame(VERIFIER, &claim(&[1u8; 32], &[0u8; 32]), &[], 50_000),
                verify(None, 3),
            ],
        );
        let mut db = state(&[
            (SENDER, Seed::with_code(approve_code(3))),
            (VERIFIER, Seed::with_code(indicator)),
        ]);
        let result = run(&mut db, &tx);
        assert!(
            matches!(&result, Err(VMError::TxValidation(e)) if matches!(e.as_ref(), TxValidationError::InvalidFrameProof)),
            "KEY-008 a verifier delegated to the default code proved a claim: {result:?}"
        );
    }
}

#[test]
fn key_rotation_requires_current_and_new_proofs() {
    // The sender delegates to a wallet that approves both scopes, then, in a
    // SENDER frame, writes a key of the secp256k1 account `victim` into its key
    // storage and switches itself to `0xef0101 || DEFAULT_ACCOUNT`. The set-key
    // operation that follows must prove that stored key as well as the new one.
    const SENDER: Address = Address::repeat_byte(0x5E);
    let (victim_secret, victim) = secp_key(0x72);
    let (lean_secret, pk) = lean_key(0x73);
    let words = key_words(FRAME_TX_SECP256K1_VERIFIER, H256::from(victim).as_bytes());
    // Empty data: APPROVE(0, 0, 3). Otherwise: store the victim's key words, then
    // SETSELFDELEGATE(DEFAULT_ACCOUNT).
    let mut wallet = vec![0x36, 0x15, 0x60, 0x00, 0x57]; // if size == 0 jump approve
    for (slot, value) in &words {
        wallet.extend_from_slice(&push32(*value));
        wallet.extend_from_slice(&push32(U256::from_big_endian(slot.as_bytes())));
        wallet.push(0x55);
    }
    wallet.extend_from_slice(&setselfdelegate_code(DEFAULT_ACCOUNT));
    let approve_at = u8::try_from(wallet.len()).expect("short code");
    wallet.extend_from_slice(&[0x5B, 0x60, 0x03, 0x5F, 0x5F, 0xAA]);
    wallet[3] = approve_at;

    let build = |with_current_key: bool| {
        let mut frames = vec![lean_proof(&pk)];
        if with_current_key {
            frames.push(secp_proof(victim));
        }
        frames.extend([
            verify(None, 3),
            sender_frame(None, Bytes::from_static(&[0x01])),
            sender_frame(None, set_key_data(FRAME_TX_LEANSPHINCS_VERIFIER, &pk)),
        ]);
        let mut tx = frame_tx(SENDER, frames);
        sign(
            &mut tx,
            &Signers {
                secp: vec![victim_secret],
                lean: vec![lean_secret],
            },
        );
        tx
    };
    let accounts = [
        (SENDER, Seed::with_code(ecdsa_disabled_indicator(WALLET))),
        (WALLET, Seed::with_code(wallet)),
    ];

    // Only the new key proven: the set-key frame reverts and the stored key stays.
    let tx = build(false);
    let mut db = state(&accounts);
    let report = run(&mut db, &tx).expect("valid transaction");
    let set_key_frame = tx.frames.len() - 1;
    assert_eq!(
        receipt(&report, set_key_frame - 1).0,
        1,
        "the wallet switched"
    );
    assert_eq!(code(&db, SENDER), ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
    assert_eq!(
        receipt(&report, set_key_frame).0,
        0,
        "KEY-002 the key rotated without a proof of the current key"
    );
    for (slot, value) in &words {
        assert_eq!(slot_of(&db, SENDER, *slot), *value);
    }

    // Both proven: the key rotates.
    let tx = build(true);
    let mut db = state(&accounts);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(receipt(&report, tx.frames.len() - 1).0, 1);
    for (slot, value) in key_words(FRAME_TX_LEANSPHINCS_VERIFIER, &pk) {
        assert_eq!(slot_of(&db, SENDER, slot), value);
    }
}

fn slot_of(db: &ethrex_levm::db::gen_db::GeneralizedDatabase, address: Address, key: H256) -> U256 {
    slot(db, address, key)
}

#[test]
fn key_layout_boundary_and_unused_third_word() {
    const SENDER: Address = Address::repeat_byte(0x5E);
    for (length, words) in [(32usize, 2u64), (43, 2), (44, 3), (64, 3)] {
        let key = vec![0xA5u8; length];
        // A stale third word must never be read for a two-word key.
        let seed = if words == 2 {
            keyed(ACCEPTING_VERIFIER, &key).slot(key_slot(2), U256::MAX)
        } else {
            keyed(ACCEPTING_VERIFIER, &key)
        };
        let tx = frame_tx(SENDER, vec![accepted_claim(&key), verify(None, 3)]);
        let mut db = state(&[(SENDER, seed), accepting_verifier()]);
        let report = run(&mut db, &tx)
            .unwrap_or_else(|err| panic!("a {length}-byte stored key was not proven: {err:?}"));
        assert_eq!(
            receipt(&report, 1).1,
            WARM + words * COLD_SLOT,
            "KEY-003 a {length}-byte key read the wrong number of words"
        );
        let expected: Vec<U256> = (0..words).map(key_slot_word).collect();
        assert_eq!(
            storage_reads(&bal(&mut db), SENDER),
            expected,
            "KEY-003 a {length}-byte key recorded the wrong slots"
        );
    }

    // A stored length outside 32 to 64 reverts, even for a sender whose address
    // the transaction proves: a keyed account never falls back to ECDSA.
    let (secret, sender) = secp_key(0x74);
    for bad_length in [0u8, 31, 65, 255] {
        let mut first = [0u8; 32];
        first[..20].copy_from_slice(FRAME_TX_SECP256K1_VERIFIER.as_bytes());
        first[20] = bad_length;
        let seed = Seed::with_code(ecdsa_disabled_indicator(DEFAULT_ACCOUNT))
            .slot(key_slot(0), U256::from_big_endian(&first));
        let mut tx = frame_tx(sender, vec![secp_proof(sender), verify(None, 3)]);
        sign(
            &mut tx,
            &Signers {
                secp: vec![secret],
                lean: vec![],
            },
        );
        let mut db = state(&[(sender, seed)]);
        let result = run(&mut db, &tx);
        assert!(is_invalid(&result), "length {bad_length}: got {result:?}");
    }

    // Rotating a three-word key to a two-word one leaves the third word alone.
    let old_key = vec![0x6Bu8; 64];
    let (lean_secret, pk) = lean_key(0x75);
    let mut tx = frame_tx(
        SENDER,
        vec![
            accepted_claim(&old_key),
            lean_proof(&pk),
            verify(None, 3),
            sender_frame(None, set_key_data(FRAME_TX_LEANSPHINCS_VERIFIER, &pk)),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![],
            lean: vec![lean_secret],
        },
    );
    let old_third = key_words(ACCEPTING_VERIFIER, &old_key)[2].1;
    let mut db = state(&[
        (SENDER, keyed(ACCEPTING_VERIFIER, &old_key)),
        accepting_verifier(),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(receipt(&report, 3).0, 1);
    for (slot, value) in key_words(FRAME_TX_LEANSPHINCS_VERIFIER, &pk) {
        assert_eq!(slot_of(&db, SENDER, slot), value);
    }
    assert_eq!(
        slot_of(&db, SENDER, key_slot(2)),
        old_third,
        "KEY-003 the unused third word was cleared"
    );
}

/// `[secp256k1 proof, leanSPHINCS proof, VERIFY, SENDER set-key]` from the
/// secp256k1 account of `seed`, whose code is `sender_code`: the set-key frame's
/// receipt.
fn set_key_receipt(seed: u8, sender_code: Bytes) -> (u8, u64, u64) {
    let (secret, sender) = secp_key(seed);
    let (lean_secret, pk) = lean_key(seed);
    let mut tx = frame_tx(
        sender,
        vec![
            secp_proof(sender),
            lean_proof(&pk),
            verify(None, 3),
            sender_frame(None, set_key_data(FRAME_TX_LEANSPHINCS_VERIFIER, &pk)),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![lean_secret],
        },
    );
    let mut db = state(&[(sender, Seed::with_code(sender_code))]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(code(&db, sender), ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
    for (slot, value) in key_words(FRAME_TX_LEANSPHINCS_VERIFIER, &pk) {
        assert_eq!(slot_of(&db, sender, slot), value);
    }
    receipt(&report, 3)
}

#[test]
fn enabled_indicator_has_no_code_growth_charge() {
    // Two cold slots set from zero: access, write and state gas each.
    let words = 2 * (COLD_SLOT + STORAGE_WRITE);
    // A set-key operation from no code: the indicator write and its 23 bytes.
    assert_eq!(
        set_key_receipt(0x81, Bytes::new()),
        (
            1,
            WARM + SETSELFDELEGATE_WRITE_GAS + words,
            INDICATOR_STATE_GAS + 2 * SLOT_STATE_GAS
        )
    );
    // A set-delegate operation from a keyed account replaces its indicator: after
    // the reads of its two key words, the write, but no code growth.
    let (secret, sender) = secp_key(0x82);
    let mut tx = frame_tx(
        sender,
        vec![
            secp_proof(sender),
            verify(None, 3),
            sender_frame(None, set_delegate_data(WALLET)),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut db = state(&[(sender, keyed_by_own_secp_key(sender))]);
    let report = run(&mut db, &tx).expect("valid transaction");
    // The VERIFY frame warmed both key words, so the operation reads them warm.
    assert_eq!(
        receipt(&report, 2),
        (1, WARM + 2 * WARM + SETSELFDELEGATE_WRITE_GAS, 0),
        "KEY-004 replacing a keyed account's indicator was charged as code growth"
    );
    assert_eq!(code(&db, sender), ecdsa_disabled_indicator(WALLET));
}

#[test]
fn native_sstore_obeys_stipend_and_read_order() {
    // A keyed account sets its key to the key it holds: the two reads warm both
    // slots in the VERIFY frame, so the set-key frame pays its warm access, two
    // warm reads and two no-op writes of 100 gas each. Each write first needs
    // more than the 2,300-gas stipend left.
    const SENDER: Address = Address::repeat_byte(0x5E);
    let (lean_secret, pk) = lean_key(0x91);
    let run_with_budget = |budget: u64| {
        let mut set_key = sender_frame(None, set_key_data(FRAME_TX_LEANSPHINCS_VERIFIER, &pk));
        set_key.gas_limit = budget;
        let mut tx = frame_tx(SENDER, vec![lean_proof(&pk), verify(None, 3), set_key]);
        sign(
            &mut tx,
            &Signers {
                secp: vec![],
                lean: vec![lean_secret],
            },
        );
        let mut db = state(&[(SENDER, keyed(FRAME_TX_LEANSPHINCS_VERIFIER, &pk))]);
        receipt(&run(&mut db, &tx).expect("valid transaction"), 2)
    };
    // Reads at 100 each, then the last write starts with exactly 2,301 left.
    let minimum = WARM + 2 * WARM + WARM + 2_301;
    assert_eq!(run_with_budget(minimum), (1, WARM + 4 * WARM, 0));
    assert_eq!(
        run_with_budget(minimum - 1),
        (0, minimum - 1, 0),
        "KEY-005 an SSTORE ran with only the stipend left"
    );
}

#[test]
fn failed_key_word_restores_first_and_indicator() {
    // From no code to a three-word key: the indicator, then three cold slots set
    // from zero. One gas short of the third write, or with only the 2,300-gas
    // stipend left when it starts, which halts with that gas unspent, the frame
    // halts: its whole budget is consumed, and the indicator and the words
    // already written are undone.
    let (secret, sender) = secp_key(0x93);
    let key = vec![0x44u8; 64];
    let full = WARM + SETSELFDELEGATE_WRITE_GAS + 3 * (COLD_SLOT + STORAGE_WRITE);
    let at_stipend = full - (COLD_SLOT + STORAGE_WRITE) + 2_300;
    for (budget, holds) in [(full, true), (full - 1, false), (at_stipend, false)] {
        let mut set_key = sender_frame(None, set_key_data(ACCEPTING_VERIFIER, &key));
        set_key.gas_limit = budget;
        let mut tx = frame_tx(
            sender,
            vec![
                secp_proof(sender),
                accepted_claim(&key),
                verify(None, 3),
                set_key,
            ],
        );
        sign(
            &mut tx,
            &Signers {
                secp: vec![secret],
                lean: vec![],
            },
        );
        let mut db = state(&[(sender, Seed::funded()), accepting_verifier()]);
        let report = run(&mut db, &tx).expect("valid transaction");
        if holds {
            assert_eq!(
                receipt(&report, 3),
                (1, full, INDICATOR_STATE_GAS + 3 * SLOT_STATE_GAS)
            );
            assert_eq!(code(&db, sender), ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
        } else {
            assert_eq!(
                receipt(&report, 3),
                (0, budget, 0),
                "KEY-006 a halted set-key frame was not charged its budget"
            );
            assert!(
                code(&db, sender).is_empty(),
                "KEY-006 the indicator survived"
            );
            for index in 0..3 {
                assert_eq!(slot_of(&db, sender, key_slot(index)), U256::zero());
            }
        }
    }
}

#[test]
fn set_delegate_rejects_default_account() {
    let (secret, sender) = secp_key(0x95);
    let run_set_delegate = |delegate: Address, sender_code: Bytes, extra: Vec<(H256, U256)>| {
        let mut tx = frame_tx(
            sender,
            vec![
                secp_proof(sender),
                verify(None, 3),
                sender_frame(None, set_delegate_data(delegate)),
            ],
        );
        sign(
            &mut tx,
            &Signers {
                secp: vec![secret],
                lean: vec![],
            },
        );
        let mut seed = Seed::with_code(sender_code);
        for (slot, value) in extra {
            seed = seed.slot(slot, value);
        }
        let mut db = state(&[(sender, seed)]);
        let report = run(&mut db, &tx).expect("valid transaction");
        (receipt(&report, 2), code(&db, sender), db)
    };
    for rejected in [DEFAULT_ACCOUNT, Address::zero()] {
        let (frame, code_after, _) = run_set_delegate(rejected, Bytes::new(), vec![]);
        assert_eq!(frame.0, 0, "KEY-007 set-delegate accepted {rejected:?}");
        assert!(
            code_after.is_empty(),
            "KEY-007 set-delegate wrote {rejected:?}"
        );
    }
    // From no code: the write and the 23 bytes, no access of the delegate.
    let (frame, code_after, mut db) = run_set_delegate(WALLET, Bytes::new(), vec![]);
    assert_eq!(
        frame,
        (1, WARM + SETSELFDELEGATE_WRITE_GAS, INDICATOR_STATE_GAS)
    );
    assert_eq!(code_after, ecdsa_disabled_indicator(WALLET));
    assert!(!bal_lists(&bal(&mut db), WALLET));
    // From a keyed account: no code growth, and its key storage stays.
    let stored = key_words(FRAME_TX_SECP256K1_VERIFIER, H256::from(sender).as_bytes());
    let (frame, code_after, db) = run_set_delegate(
        WALLET,
        ecdsa_disabled_indicator(DEFAULT_ACCOUNT),
        stored.clone(),
    );
    assert_eq!(frame, (1, WARM + 2 * WARM + SETSELFDELEGATE_WRITE_GAS, 0));
    assert_eq!(code_after, ecdsa_disabled_indicator(WALLET));
    for (slot, value) in stored {
        assert_eq!(slot_of(&db, sender, slot), value);
    }
    // A keyed account cannot name DEFAULT_ACCOUNT either.
    let (frame, code_after, _) = run_set_delegate(
        DEFAULT_ACCOUNT,
        ecdsa_disabled_indicator(DEFAULT_ACCOUNT),
        key_words(FRAME_TX_SECP256K1_VERIFIER, H256::from(sender).as_bytes()),
    );
    assert_eq!(
        frame.0, 0,
        "KEY-007 a keyed account delegated to DEFAULT_ACCOUNT"
    );
    assert_eq!(code_after, ecdsa_disabled_indicator(DEFAULT_ACCOUNT));
}

const SENDER: Address = Address::repeat_byte(0x5E);
/// A sponsor paying from its default code.
const SPONSOR: Address = Address::repeat_byte(0x5B);

#[test]
fn keyed_sponsor_key_reads_are_tracked_dependencies() {
    // A sponsor whose default code reads its key from storage: the mempool admits
    // those reads, though storage other than the sender's is off limits, and
    // records every key slot as a dependency of the transaction.
    for (length, words) in [(40usize, 2u64), (64, 3)] {
        let key = vec![0x5Au8; length];
        let tx = frame_tx(
            SENDER,
            vec![
                accepted_claim(&key),
                verify(None, 2),
                frame(
                    FrameMode::Verify,
                    1,
                    Some(SPONSOR),
                    Bytes::new(),
                    100_000,
                    500_000,
                ),
            ],
        );
        let seed = [
            (SENDER, Seed::with_code(approve_code(2))),
            (SPONSOR, keyed(ACCEPTING_VERIFIER, &key)),
            accepting_verifier(),
        ];
        let mut db = state(&seed);
        let simulation = simulate_prefix(&mut db, &tx);
        assert_eq!(
            simulation.violation, None,
            "MPL-002 a keyed sponsor's key read was refused"
        );
        let result = simulation.result.expect("the simulation runs");
        assert!(
            !result.any_revert && result.payer_address == Some(SPONSOR),
            "MPL-002 the keyed sponsor did not pay"
        );
        let expected: Vec<(Address, H256)> = (0..words).map(|i| (SPONSOR, key_slot(i))).collect();
        assert_eq!(
            simulation.key_slots, expected,
            "MPL-002 the sponsor's key slots are the transaction's dependencies"
        );
        // Once the sponsor rotates its key, the same prefix fails.
        let rotated = [
            (SENDER, Seed::with_code(approve_code(2))),
            (SPONSOR, keyed(ACCEPTING_VERIFIER, &[0x6Bu8; 40])),
            accepting_verifier(),
        ];
        let mut db = state(&rotated);
        let simulation = simulate_prefix(&mut db, &tx);
        assert!(
            simulation.result.expect("the simulation runs").any_revert,
            "MPL-002 a rotated key still verified"
        );
    }
}
