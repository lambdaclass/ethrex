//! EIP-8141 calldata floor (invariant `FLR-*`).

use bytes::Bytes;
use ethrex_common::{
    Address, U256,
    types::{
        FRAME_TX_FLOOR_GAS_PER_BYTE, FRAME_TX_INTRINSIC_COST, Frame, FrameMode, FrameTransaction,
        PROOF_FLOOR_GAS_PER_BYTE,
    },
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0xF1);
/// A contract verifier: any code that does not revert proves a claim.
const CONTRACT_VERIFIER: Address = Address::repeat_byte(0xC7);

/// The bytes after the `2 + k + m` claim bytes of a proof frame that targets one
/// of the two protocol verifiers, read from the raw data; none for any other frame
/// and none when `claim_length` fails: lengths missing or outside 32 to 64, data
/// shorter than the claim, or a zero key.
fn proof_bytes(frame: &Frame) -> u64 {
    let protocol = frame.target == FRAME_TX_SECP256K1_VERIFIER
        || frame.target == FRAME_TX_LEANSPHINCS_VERIFIER;
    if frame.mode != u8::from(FrameMode::Proof) || !protocol {
        return 0;
    }
    let (Some(&k), Some(&m)) = (frame.data.first(), frame.data.get(1)) else {
        return 0;
    };
    let (k, m) = (usize::from(k), usize::from(m));
    let claim = 2 + k + m;
    let nonzero_key = frame
        .data
        .get(2..2 + k)
        .is_some_and(|key| key.iter().any(|byte| *byte != 0));
    if !(32..=64).contains(&k) || !(32..=64).contains(&m) || !nonzero_key {
        return 0;
    }
    frame.data.len().saturating_sub(claim) as u64
}

/// The bytes `frame_floor_gas` counts for a frame's fields other than `data`, the
/// sizes of their types in a `BasicFrame`: 1 each for `mode` and `flags`, 20 for
/// `target`, 8 for each limit and 32 for `value`.
const FIELD_BYTES: u64 = 70;

/// EIP-8141 `frame_floor_gas`, from its definition:
/// `64 * (70 + len(data) - proof_bytes) + 48 * proof_bytes`.
fn frame_floor(frame: &Frame) -> u64 {
    let data = frame.data.len() as u64;
    let proof = proof_bytes(frame);
    64 * (FIELD_BYTES + data - proof) + 48 * proof
}

/// EIP-8141 `calldata_floor_gas`, from its definition.
fn floor(tx: &FrameTransaction) -> u64 {
    12_000 + tx.frames.iter().map(frame_floor).sum::<u64>()
}

/// The 70 field bytes and every data byte of `frame` at 64.
fn full_rate(frame: &Frame) -> u64 {
    64 * (FIELD_BYTES + frame.data.len() as u64)
}

#[test]
fn calldata_floor_discounts_only_protocol_verifier_proofs() {
    assert_eq!(
        (
            FRAME_TX_INTRINSIC_COST,
            FRAME_TX_FLOOR_GAS_PER_BYTE,
            PROOF_FLOOR_GAS_PER_BYTE
        ),
        (12_000, 64, 48),
        "FLR-001 the floor constants moved"
    );

    // The proofs of the two protocol verifiers are floored at 48 per byte; their
    // claims, the rest of their data and their fields at 64.
    let secp = secp_proof(SENDER);
    let (_, pk) = lean_key(0x91);
    let lean = lean_proof(&pk);
    assert_eq!(
        full_rate(&secp) - secp.floor_gas(),
        65 * 16,
        "FLR-001 a secp256k1 proof frame is not floored 1,040 below the full rate"
    );
    assert_eq!(
        full_rate(&lean) - lean.floor_gas(),
        6_772 * 16,
        "FLR-001 a leanSPHINCS proof frame is not floored 108,352 below the full rate"
    );
    assert_eq!(
        (secp.floor_gas(), lean.floor_gas()),
        (frame_floor(&secp), frame_floor(&lean)),
        "FLR-001 a protocol verifier's frame floor"
    );

    // The same proof checked by a contract verifier or by the sender, or the same
    // data in a frame of another mode at a protocol verifier, stays at 64.
    let mut full = vec![
        Frame {
            target: CONTRACT_VERIFIER,
            ..secp.clone()
        },
        Frame {
            target: CONTRACT_VERIFIER,
            ..lean.clone()
        },
        Frame {
            target: SENDER,
            ..secp.clone()
        },
    ];
    for mode in [FrameMode::Default, FrameMode::Verify, FrameMode::Sender] {
        for proof in [&secp, &lean] {
            full.push(Frame {
                mode: u8::from(mode),
                ..proof.clone()
            });
        }
    }
    // A claim that does not decode has no proof bytes.
    full.push(Frame {
        data: Bytes::from(vec![64u8, 64, 0x01, 0x02]),
        ..secp
    });
    for frame in &full {
        assert_eq!(
            frame.floor_gas(),
            full_rate(frame),
            "FLR-001 a frame other than a protocol verifier's proof frame was discounted: {:?} at {:?}",
            frame.mode,
            frame.target
        );
    }

    // The transaction's floor is the intrinsic cost plus every frame's floor.
    let mut frames = vec![secp, lean, verify(SENDER, 3)];
    frames.extend(full);
    let tx = frame_tx(SENDER, frames);
    assert_eq!(
        tx.calldata_floor_total(),
        floor(&tx),
        "FLR-001 calldata_floor_gas"
    );

    // A leanSPHINCS proof frame: its 6,772-byte signature at 48 makes the floor
    // bind over the standard cost, and the transaction is charged exactly the floor.
    let (lean_secret, pk) = lean_key(0x92);
    let mut tx = frame_tx(SENDER, vec![lean_proof(&pk), verify(SENDER, 3)]);
    sign(
        &mut tx,
        &Signers {
            secp: vec![],
            lean: vec![lean_secret],
        },
    );
    let mut db = state(&[(SENDER, Seed::with_code(approve_code(3)))]);
    let report = run(&mut db, &tx).expect("FLR-001 a leanSPHINCS-proved transaction is valid");
    assert_eq!(
        (report.gas_used, report.gas_spent),
        (floor(&tx), floor(&tx)),
        "FLR-001 a leanSPHINCS transaction is not charged its floor"
    );

    // A secp256k1 proof frame and 2,000 zero bytes of data, which cost 4 gas each on
    // the standard side and 64 at the floor.
    let (secret, signer) = secp_key(0x93);
    let mut tx = frame_tx(
        signer,
        vec![
            secp_proof(signer),
            verify(signer, 3),
            default_frame(Address::repeat_byte(0xD0), vec![0u8; 2_000]),
        ],
    );
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut db = state(&[(signer, Seed::funded())]);
    let report = run(&mut db, &tx).expect("FLR-001 a secp256k1-proved transaction is valid");
    assert_eq!(
        (report.gas_used, report.gas_spent),
        (floor(&tx), floor(&tx)),
        "FLR-001 a secp256k1 transaction is not charged its floor"
    );
}

#[test]
fn the_floor_counts_a_frames_fields_at_70_bytes_whatever_their_encoding() {
    // A frame's fields other than its data count at the 70 bytes of their types,
    // whatever their values and however they encode: frames without data floor at
    // 70 bytes with a zero value and limits and with full-width ones, at a target
    // and at another.
    let narrow = sender_frame(SENDER, Bytes::new());
    let frames = [
        Frame {
            value: U256::zero(),
            gas_limit: 0,
            state_gas_limit: 0,
            ..narrow.clone()
        },
        Frame {
            value: U256::MAX,
            gas_limit: u64::MAX,
            state_gas_limit: u64::MAX,
            ..narrow.clone()
        },
        Frame {
            target: Address::repeat_byte(0xD0),
            ..narrow.clone()
        },
        verify(SENDER, 3),
    ];
    let lengths: Vec<usize> = frames
        .iter()
        .map(|frame| frame.encode_to_vec().len())
        .collect();
    assert!(
        lengths.iter().any(|length| *length != lengths[0]),
        "FLR-002 the frames encode alike: {lengths:?}"
    );
    for frame in &frames {
        assert_eq!(
            frame.floor_gas(),
            64 * FIELD_BYTES,
            "FLR-002 a frame without data encoded in {} bytes is not floored at its 70 field bytes",
            frame.encode_to_vec().len()
        );
    }
    // Each data byte adds one floor byte, whatever its value and however the data's
    // length encodes.
    for length in [1usize, 55, 56, 1_024] {
        for byte in [0x00u8, 0x7f, 0x80] {
            let frame = Frame {
                data: Bytes::from(vec![byte; length]),
                ..narrow.clone()
            };
            assert_eq!(
                frame.floor_gas(),
                64 * (FIELD_BYTES + length as u64),
                "FLR-002 {length} data bytes of {byte:#04x}"
            );
        }
    }
    let tx = frame_tx(SENDER, frames.to_vec());
    assert_eq!(
        tx.calldata_floor_total(),
        FRAME_TX_INTRINSIC_COST + 4 * 64 * FIELD_BYTES,
        "FLR-002 calldata_floor_gas of four frames without data"
    );
}
