//! EIP-8141 calldata floor over frames.
//!
//! `calldata_floor_gas = FRAME_TX_INTRINSIC_COST + sum(frame_floor_gas(frame))`, where
//! `frame_floor_gas` prices 70 bytes for the frame's other fields, the sizes of
//! their types in a `BasicFrame`, and every byte of its `data` at
//! `FLOOR_GAS_PER_BYTE`, except the proof of a proof frame that targets a protocol
//! verifier, which it prices at `PROOF_FLOOR_GAS_PER_BYTE`. The per-frame and value
//! transfer costs stay on the standard side only. How the fields encode on the
//! wire does not change the floor.

use bytes::Bytes;
use ethrex_common::types::{
    FRAME_TX_FLOOR_GAS_PER_BYTE, FRAME_TX_INTRINSIC_COST, FRAME_TX_LEANSPHINCS_VERIFIER,
    FRAME_TX_MAX_GAS_LIMIT, FRAME_TX_PER_FRAME_COST, FRAME_TX_SECP256K1_VERIFIER, Frame, FrameMode,
    FrameTransaction, PROOF_FLOOR_GAS_PER_BYTE, TX_VALUE_COST,
};
use ethrex_common::{Address, H256, U256};
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;

// ---------------------------------------------------------------------------
// An RLP length oracle written from the RLP specification, independent of the
// encoder under test.
// ---------------------------------------------------------------------------

/// Length of the prefix of a list, or of a string that does not encode as itself.
fn prefix_len(payload_len: usize) -> usize {
    if payload_len <= 55 {
        1
    } else {
        let width = (usize::BITS - payload_len.leading_zeros()).div_ceil(8);
        1 + width as usize
    }
}

fn string_len(len: usize, first_byte: Option<u8>) -> usize {
    match (len, first_byte) {
        (1, Some(byte)) if byte < 0x80 => 1,
        _ => prefix_len(len) + len,
    }
}

fn bytes_len(bytes: &[u8]) -> usize {
    string_len(bytes.len(), bytes.first().copied())
}

fn integer_len(value: U256) -> usize {
    let be = value.to_big_endian();
    let first = be.iter().position(|byte| *byte != 0).unwrap_or(be.len());
    bytes_len(&be[first..])
}

fn list_len(payload_len: usize) -> usize {
    prefix_len(payload_len) + payload_len
}

/// The encoded length of `[mode, flags, target, [execution, state], value, data]`.
fn expected_frame_len(frame: &Frame) -> usize {
    // A 20-byte string.
    let target = 21;
    let limits =
        list_len(integer_len(frame.gas_limit.into()) + integer_len(frame.state_gas_limit.into()));
    list_len(
        integer_len(frame.mode.into())
            + integer_len(frame.flags.into())
            + target
            + limits
            + integer_len(frame.value)
            + bytes_len(&frame.data),
    )
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

const SENDER: Address = Address::repeat_byte(0xAB);

/// A DEFAULT frame at the sender with no gas, no value and no data. Its fields
/// other than `data` take 27 bytes: one each for mode, flags and value, 21 for the
/// target and three for the limits list.
fn empty_default_frame() -> Frame {
    Frame {
        mode: FrameMode::Default as u8,
        flags: 0,
        target: SENDER,
        gas_limit: 0,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::new(),
    }
}

/// The non-data fields of `empty_default_frame`.
const EMPTY_FRAME_FIELDS_LEN: usize = 27;

fn frame_with_data(data: Vec<u8>) -> Frame {
    Frame {
        data: Bytes::from(data),
        ..empty_default_frame()
    }
}

fn self_verify_frame() -> Frame {
    Frame {
        mode: FrameMode::Verify as u8,
        flags: 0x03,
        target: SENDER,
        gas_limit: 10_000,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::new(),
    }
}

fn sender_frame(target: Address, value: U256) -> Frame {
    Frame {
        mode: FrameMode::Sender as u8,
        flags: 0,
        target,
        gas_limit: 0,
        state_gas_limit: 0,
        value,
        data: Bytes::new(),
    }
}

/// A secp256k1 proof frame: the 66-byte claim followed by `proof_len` bytes.
fn proof_frame(proof_len: usize) -> Frame {
    let mut data = vec![32u8, 32];
    data.extend_from_slice(H256::from(SENDER).as_bytes());
    data.extend_from_slice(&[0u8; 32]);
    data.extend(std::iter::repeat_n(0x5A, proof_len));
    Frame {
        mode: FrameMode::Proof as u8,
        flags: 0,
        target: FRAME_TX_SECP256K1_VERIFIER,
        gas_limit: 3_100,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(data),
    }
}

/// A leanSPHINCS proof frame: the 82-byte claim of a 40-byte key and a 40-byte
/// message, followed by the 6,772-byte signature.
fn lean_proof_frame() -> Frame {
    let mut data = vec![40u8, 40];
    data.extend_from_slice(&[0x11; 40]);
    data.extend_from_slice(&[0u8; 40]);
    data.extend(std::iter::repeat_n(0x5A, 6_772));
    Frame {
        mode: FrameMode::Proof as u8,
        flags: 0,
        target: FRAME_TX_LEANSPHINCS_VERIFIER,
        gas_limit: 23_600,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(data),
    }
}

/// The 70 bytes the floor counts for a frame's fields other than its `data`: 1 each
/// for `mode` and `flags`, 20 for `target`, 8 for each limit and 32 for `value`.
const FIELD_BYTES: u64 = 1 + 1 + 20 + 8 + 8 + 32;

/// `frame` at the full `FLOOR_GAS_PER_BYTE`: its 70 field bytes and all its data.
fn full_rate(frame: &Frame) -> u64 {
    FRAME_TX_FLOOR_GAS_PER_BYTE * (FIELD_BYTES + frame.data.len() as u64)
}

fn tx_with_frames(frames: Vec<Frame>) -> FrameTransaction {
    FrameTransaction {
        chain_id: 1,
        nonce: 0,
        sender: SENDER,
        frames,
        max_fee: U256::from(10u64).pow(U256::from(18u64)),
        max_priority_fee_per_gas: U256::one(),
        ..Default::default()
    }
}

/// The bytes after the claim `2 + k + m` of a proof frame's data at a protocol
/// verifier, read from the raw data; zero for every other frame. The claims of
/// these tests are well formed.
fn proof_bytes_by_definition(frame: &Frame) -> usize {
    let protocol_verifier = frame.target == FRAME_TX_SECP256K1_VERIFIER
        || frame.target == FRAME_TX_LEANSPHINCS_VERIFIER;
    if frame.mode != FrameMode::Proof as u8 || !protocol_verifier {
        return 0;
    }
    let claim_len = 2 + usize::from(frame.data[0]) + usize::from(frame.data[1]);
    frame.data.len() - claim_len
}

/// The floor from its definition: 70 bytes and the data of every frame at 64,
/// but the proof of a protocol verifier at 48.
fn floor_by_definition(tx: &FrameTransaction) -> u64 {
    let frames_floor: u64 = tx
        .frames
        .iter()
        .map(|frame| {
            let proof_bytes = proof_bytes_by_definition(frame) as u64;
            64 * (FIELD_BYTES + frame.data.len() as u64 - proof_bytes) + 48 * proof_bytes
        })
        .sum();
    FRAME_TX_INTRINSIC_COST + frames_floor
}

/// The longest run of `0x01` bytes whose frame payload, with the other fields of
/// `empty_default_frame`, is exactly `payload_len` bytes.
fn data_len_for_frame_payload(payload_len: usize) -> usize {
    (2..payload_len)
        .rev()
        .find(|len| EMPTY_FRAME_FIELDS_LEN + string_len(*len, Some(0x01)) == payload_len)
        .expect("a data length fills the payload")
}

// ---------------------------------------------------------------------------

#[test]
fn floor_gas_per_byte_is_the_floor_price_of_a_non_zero_byte() {
    // TOTAL_COST_FLOOR_PER_TOKEN (16) times the 4 tokens of a non-zero byte.
    assert_eq!(FRAME_TX_FLOOR_GAS_PER_BYTE, 64);
}

#[test]
fn proof_floor_gas_per_byte_is_48() {
    assert_eq!(PROOF_FLOOR_GAS_PER_BYTE, 48);
    assert_eq!(FRAME_TX_INTRINSIC_COST, 9_000);
}

#[test]
fn frame_length_is_its_encoded_length_at_every_rlp_edge() {
    let mut frames = Vec::new();

    // Data on both sides of every string prefix edge, and the single bytes that
    // encode as themselves or behind a prefix.
    for len in [0, 2, 55, 56, 255, 256, 65_535, 65_536] {
        frames.push(frame_with_data(vec![0x01; len]));
    }
    for byte in [0x00, 0x7f, 0x80, 0xff] {
        frames.push(frame_with_data(vec![byte]));
    }

    // The frame's own list payload on both sides of every list prefix edge.
    for payload_len in [55, 56, 255, 256, 65_535, 65_536] {
        let frame = frame_with_data(vec![0x01; data_len_for_frame_payload(payload_len)]);
        assert_eq!(
            frame.encode_to_vec().len(),
            prefix_len(payload_len) + payload_len,
            "frame payload of {payload_len} bytes"
        );
        frames.push(frame);
    }

    // Integers on both sides of every width edge, in each integer field.
    let integer_edges: [u64; 8] = [0, 0x7f, 0x80, 0xff, 0x100, 0xffff, 0x1_0000, u64::MAX];
    for value in integer_edges {
        frames.push(Frame {
            gas_limit: value,
            ..empty_default_frame()
        });
        frames.push(Frame {
            state_gas_limit: value,
            ..empty_default_frame()
        });
        frames.push(Frame {
            value: U256::from(value),
            ..sender_frame(SENDER, U256::zero())
        });
    }
    frames.push(sender_frame(SENDER, U256::one() << 255));
    frames.push(sender_frame(SENDER, U256::MAX));

    // Every mode, the flags in use, and a frame with and without a target.
    for mode in [FrameMode::Default, FrameMode::Verify, FrameMode::Sender] {
        for flags in [0x00, 0x03, 0x04] {
            frames.push(Frame {
                mode: mode as u8,
                flags,
                target: Address::from_low_u64_be(0x100),
                ..empty_default_frame()
            });
        }
    }

    // Proof frames carry their proof in full: a secp256k1 signature, a
    // leanSPHINCS-sized one, and data on both sides of the 255/256 prefix edge.
    frames.push(proof_frame(65));
    frames.push(proof_frame(6_772));
    frames.push(proof_frame(255 - 66));
    frames.push(proof_frame(256 - 66));

    for frame in &frames {
        let encoded = frame.encode_to_vec();
        assert_eq!(frame.length(), encoded.len(), "{frame:?}");
        assert_eq!(expected_frame_len(frame), encoded.len(), "{frame:?}");
        assert_eq!(&Frame::decode(&encoded).expect("decodes"), frame);
    }
}

#[test]
fn a_frame_without_data_floors_at_its_70_field_bytes() {
    // EIP-8141 §Floor over frames: a SENDER frame with empty data, `tx.sender` as
    // target and a 32-byte value encodes to 62 bytes, and the floor counts its
    // fields at the 70 bytes of their types.
    let frame = sender_frame(SENDER, U256::MAX);
    assert_eq!(frame.encode_to_vec().len(), 62);
    assert_eq!(FIELD_BYTES, 70);
    assert_eq!(frame.floor_gas(), 70 * 64);
    let tx = tx_with_frames(vec![frame]);
    assert_eq!(tx.calldata_floor_total(), FRAME_TX_INTRINSIC_COST + 70 * 64);
}

#[test]
fn the_floor_does_not_move_with_how_the_fields_encode() {
    // Every integer field on both sides of every RLP width edge, and every mode and
    // flag in use: the encodings differ in length, the floor of a frame without data
    // does not.
    let mut frames = Vec::new();
    let integer_edges: [u64; 8] = [0, 0x7f, 0x80, 0xff, 0x100, 0xffff, 0x1_0000, u64::MAX];
    for value in integer_edges {
        frames.push(Frame {
            gas_limit: value,
            ..empty_default_frame()
        });
        frames.push(Frame {
            state_gas_limit: value,
            ..empty_default_frame()
        });
        frames.push(Frame {
            value: U256::from(value),
            ..sender_frame(SENDER, U256::zero())
        });
    }
    frames.push(sender_frame(SENDER, U256::MAX));
    for mode in [FrameMode::Default, FrameMode::Verify, FrameMode::Sender] {
        for flags in [0x00, 0x03, 0x04] {
            frames.push(Frame {
                mode: mode as u8,
                flags,
                target: Address::from_low_u64_be(0x100),
                ..empty_default_frame()
            });
        }
    }
    let encoded_lengths: std::collections::BTreeSet<usize> = frames
        .iter()
        .map(|frame| frame.encode_to_vec().len())
        .collect();
    assert!(encoded_lengths.len() > 1, "the encodings differ in length");
    for frame in &frames {
        assert_eq!(frame.floor_gas(), 70 * 64, "{frame:?}");
    }
    // Data on both sides of every RLP string prefix edge, and single bytes that
    // encode as themselves or behind a prefix: one floor byte per data byte.
    for len in [0usize, 1, 2, 55, 56, 255, 256, 65_535, 65_536] {
        for byte in [0x00u8, 0x7f, 0x80, 0xff] {
            let frame = frame_with_data(vec![byte; len]);
            assert_eq!(
                frame.floor_gas(),
                64 * (70 + len as u64),
                "{len} x {byte:#x}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Calldata floor
// ---------------------------------------------------------------------------

#[test]
fn calldata_floor_is_the_intrinsic_cost_plus_70_bytes_and_the_data_of_every_frame() {
    let tx = tx_with_frames(vec![
        proof_frame(65),
        self_verify_frame(),
        sender_frame(Address::from_low_u64_be(0x100), U256::from(1_000)),
        frame_with_data(vec![0x00; 56]),
        frame_with_data(vec![0x80]),
    ]);
    assert_eq!(tx.calldata_floor_total(), floor_by_definition(&tx));
    // 5 frames of 70 field bytes, 131 + 0 + 0 + 56 + 1 data bytes, 65 of them a
    // secp256k1 proof.
    assert_eq!(
        tx.calldata_floor_total(),
        FRAME_TX_INTRINSIC_COST + 64 * (5 * 70 + 188 - 65) + 48 * 65
    );
}

#[test]
fn blob_versioned_hashes_are_not_priced_at_the_floor() {
    let without = tx_with_frames(vec![self_verify_frame(), frame_with_data(vec![0x01; 100])]);
    let mut with = without.clone();
    with.blob_versioned_hashes = vec![H256::repeat_byte(0x01); 6];
    assert_eq!(with.calldata_floor_total(), without.calldata_floor_total());
}

#[test]
fn frames_with_empty_data_reach_the_floor_through_their_fields() {
    // EIP-8141 §Floor over frames: frames with no data still cost their 70 field
    // bytes. 63 SENDER frames paying the sender a full word, behind the frame that
    // approves them, have no data cost at all.
    let mut frames = vec![self_verify_frame()];
    frames.extend((0..63).map(|_| sender_frame(SENDER, U256::MAX)));
    let tx = tx_with_frames(frames);
    assert!(tx.validate_static_constraints().is_ok());

    assert_eq!(tx.data_cost(), 0);
    assert_eq!(tx.calldata_floor_total(), floor_by_definition(&tx));
    assert_eq!(
        tx.calldata_floor_total(),
        FRAME_TX_INTRINSIC_COST + 64 * 70 * 64
    );
    assert!(tx.calldata_floor_total() > tx.standard_gas_limit());
    assert_eq!(tx.max_gas(), tx.calldata_floor_total());
}

#[test]
fn the_proof_of_a_protocol_verifier_is_floored_at_48_per_byte() {
    // secp256k1: the 70 field bytes and the 66-byte claim at 64, the 65-byte proof
    // at 48.
    let secp = proof_frame(65);
    assert_eq!(secp.floor_gas(), 64 * (70 + 66) + 48 * 65);
    assert_eq!(full_rate(&secp) - secp.floor_gas(), 1_040);

    // leanSPHINCS: the 70 field bytes and the 82-byte claim at 64, the 6,772-byte
    // signature at 48.
    let lean = lean_proof_frame();
    assert_eq!(lean.floor_gas(), 64 * (70 + 82) + 48 * 6_772);
    assert_eq!(full_rate(&lean) - lean.floor_gas(), 108_352);

    let tx = tx_with_frames(vec![secp, lean, self_verify_frame()]);
    assert_eq!(tx.calldata_floor_total(), floor_by_definition(&tx));
    let full: u64 = tx.frames.iter().map(full_rate).sum();
    assert_eq!(
        FRAME_TX_INTRINSIC_COST + full - tx.calldata_floor_total(),
        1_040 + 108_352
    );
}

#[test]
fn only_protocol_verifier_proofs_are_discounted() {
    let secp = proof_frame(65);
    // The same data proved by a contract verifier, by the sender, or carried by a
    // frame of another mode at the verifier's address: every byte at 64.
    let contract_verifier = Frame {
        target: Address::from_low_u64_be(0x81a2),
        ..secp.clone()
    };
    let sender_verifier = Frame {
        target: SENDER,
        ..secp.clone()
    };
    let mut others = vec![contract_verifier, sender_verifier];
    for mode in [FrameMode::Default, FrameMode::Verify, FrameMode::Sender] {
        for target in [FRAME_TX_SECP256K1_VERIFIER, FRAME_TX_LEANSPHINCS_VERIFIER] {
            others.push(Frame {
                mode: mode as u8,
                target,
                ..secp.clone()
            });
        }
    }
    for frame in &others {
        assert_eq!(frame.floor_gas(), full_rate(frame), "{frame:?}");
    }
    let tx = tx_with_frames(others);
    assert_eq!(tx.calldata_floor_total(), floor_by_definition(&tx));
    let full: u64 = tx.frames.iter().map(full_rate).sum();
    assert_eq!(tx.calldata_floor_total(), FRAME_TX_INTRINSIC_COST + full);
}

#[test]
fn a_long_claim_is_floored_at_the_full_rate() {
    // A claim of a 64-byte key and a 64-byte message: its 130 bytes stay at 64,
    // only the 10 proof bytes after it are discounted.
    let mut data = vec![64u8, 64];
    data.extend_from_slice(&[0x22; 64]);
    data.extend_from_slice(&[0x33; 64]);
    data.extend_from_slice(&[0x44; 10]);
    let frame = Frame {
        data: Bytes::from(data),
        ..proof_frame(0)
    };
    assert_eq!(frame.floor_gas(), 64 * (70 + 130) + 48 * 10);
    // A proof frame with an empty proof has nothing to discount.
    let bare = proof_frame(0);
    assert_eq!(bare.floor_gas(), full_rate(&bare));
}

#[test]
fn a_malformed_claim_is_floored_at_the_full_rate() {
    // Data shorter than its claim, a key length out of range, a zero key and data
    // without the two length bytes: no claim length, so no proof bytes, and no
    // underflow. Static validation rejects every one of these transactions.
    let mut short = vec![64u8, 64];
    short.extend_from_slice(&[0x55; 20]);
    let mut wide_key = vec![65u8, 32];
    wide_key.extend_from_slice(&[0x55; 200]);
    let mut zero_key = vec![32u8, 32];
    zero_key.extend_from_slice(&[0u8; 64]);
    zero_key.extend_from_slice(&[0x55; 65]);
    for data in [short, wide_key, zero_key, vec![32u8], Vec::new()] {
        let frame = Frame {
            data: Bytes::from(data),
            ..proof_frame(0)
        };
        assert_eq!(frame.floor_gas(), full_rate(&frame), "{frame:?}");
    }
}

#[test]
fn the_floor_leaves_out_the_value_transfer_cost() {
    // Both frames move the same value: only the transfer to another account owes
    // TX_VALUE_COST, and only on the standard side.
    let paying_other = tx_with_frames(vec![sender_frame(
        Address::from_low_u64_be(0x100),
        U256::one(),
    )]);
    let paying_sender = tx_with_frames(vec![sender_frame(SENDER, U256::one())]);

    assert_eq!(paying_other.value_transfer_gas(), TX_VALUE_COST);
    assert_eq!(
        paying_other.intrinsic_gas() - paying_sender.intrinsic_gas(),
        TX_VALUE_COST
    );
    assert_eq!(
        paying_other.calldata_floor_total(),
        paying_sender.calldata_floor_total()
    );
    assert_eq!(
        paying_other.calldata_floor_total(),
        FRAME_TX_INTRINSIC_COST + 70 * FRAME_TX_FLOOR_GAS_PER_BYTE
    );
}

#[test]
fn the_floor_leaves_out_the_per_frame_cost() {
    // Each empty DEFAULT frame adds its 70 field bytes at the floor and
    // FRAME_TX_PER_FRAME_COST on the standard side.
    for count in 1..=3u64 {
        let tx = tx_with_frames(vec![empty_default_frame(); count as usize]);
        assert_eq!(
            tx.calldata_floor_total(),
            FRAME_TX_INTRINSIC_COST + count * 70 * FRAME_TX_FLOOR_GAS_PER_BYTE
        );
        assert_eq!(
            tx.intrinsic_gas(),
            FRAME_TX_INTRINSIC_COST + count * FRAME_TX_PER_FRAME_COST
        );
    }
}

#[test]
fn max_gas_adds_the_state_budgets_to_a_binding_floor() {
    // 1,000 zero bytes in a frame with only a state budget: the frame floors at
    // 64 * 1,070 = 68,480, the transaction at 77,480, under the standard limit of
    // 513,475, but `max_gas` adds the state budget to the floor as well.
    let tx = tx_with_frames(vec![Frame {
        state_gas_limit: 500_000,
        ..frame_with_data(vec![0x00; 1_000])
    }]);
    assert_eq!(tx.calldata_floor_total(), 77_480);
    assert_eq!(tx.standard_gas_limit(), 513_475);
    assert_eq!(tx.max_gas(), 577_480);
}

#[test]
fn the_fee_budget_covers_max_gas_over_a_binding_floor() {
    let mut exact = tx_with_frames(vec![Frame {
        state_gas_limit: 500_000,
        ..frame_with_data(vec![0x00; 1_000])
    }]);
    assert_eq!(exact.max_gas(), 577_480);
    let base_fee = U256::from(7u64);
    let required = U256::from(577_480u64) * base_fee;

    exact.max_fee = required;
    exact.max_priority_fee_per_gas = U256::zero();
    let budget = exact
        .fee_budget(base_fee, U256::zero())
        .expect("max_fee covers max_gas at the base fee");
    assert_eq!(budget.max_cost, required);

    let mut short = exact;
    short.max_fee = required - 1;
    assert!(short.fee_budget(base_fee, U256::zero()).is_none());
}

#[test]
fn the_transaction_cap_bounds_the_floor_at_its_byte_boundary() {
    // EIP-7825 caps the execution reservation, which the floor binds here: one
    // frame of zero bytes costs 4 gas per byte on the standard side and 64 at the
    // floor. 70 field bytes and 261,933 data bytes floor at 16,777,192, under
    // 2**24; one more data byte floors at 16,777,256, over it.
    let max_bytes =
        (FRAME_TX_MAX_GAS_LIMIT - FRAME_TX_INTRINSIC_COST) / FRAME_TX_FLOOR_GAS_PER_BYTE;
    assert_eq!(max_bytes, 262_003);
    let max_data = (max_bytes - FIELD_BYTES) as usize;
    assert_eq!(max_data, 261_933);

    let at_cap = tx_with_frames(vec![frame_with_data(vec![0x00; max_data])]);
    assert_eq!(at_cap.calldata_floor_total(), 16_777_192);
    assert_eq!(
        at_cap.execution_reservation(),
        at_cap.calldata_floor_total()
    );
    assert!(at_cap.validate_static_constraints().is_ok());

    let over_cap = tx_with_frames(vec![frame_with_data(vec![0x00; max_data + 1])]);
    assert_eq!(over_cap.calldata_floor_total(), 16_777_256);
    let err = over_cap
        .validate_static_constraints()
        .expect_err("the floor exceeds TX_MAX_GAS_LIMIT");
    assert!(err.contains("exceeds TX_MAX_GAS_LIMIT"), "{err}");
}
