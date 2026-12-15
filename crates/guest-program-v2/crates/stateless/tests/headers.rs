//! The witness header chain (`stateless.py:validate_headers`) and the integer widths of
//! `blocks.py:Header`: every header decodes with each field's type width, used or not, and a
//! parent field the guest computes with must fit 256 bits (a deliberate divergence from the
//! spec's unbounded `Uint`).

mod common;

use common::*;
use stateless::Stage;
use stateless::header::decode_header;

fn stage_with_ancestor(ancestor: TestHeader) -> Stage {
    run(&passing_shape(vec![ancestor, TestHeader::amsterdam()])).1
}

fn stage_with_parent(parent: TestHeader) -> ([u8; 43], Stage) {
    run(&passing_shape(vec![TestHeader::amsterdam(), parent]))
}

#[test]
fn passing_input_reaches_execution() {
    let shape = passing_input();
    let (output, stage) = run(&shape);
    assert_eq!(stage, Stage::Execution);
    assert_eq!(output[32], 0, "execution does not exist yet");
    assert_eq!(output[33..41], 1u64.to_le_bytes());
    assert_eq!(output[41..], [0x01, 0x15]);
}

#[test]
fn header_width_ancestor_with_a_40_byte_gas_limit_decodes() {
    let ancestor = TestHeader::amsterdam().set(GAS_LIMIT, vec![0xff; 40]);
    let encoded = ancestor.encode();
    let header = decode_header(&encoded).unwrap();
    assert_eq!(header.gas_limit.digits(), &[0xff; 40]);
    assert_eq!(header.gas_limit.to_u256(), None);
    // `Uint` is unbounded: the ancestor is never computed with, so the chain passes.
    assert_eq!(stage_with_ancestor(ancestor), Stage::Execution);
}

#[test]
fn header_width_9_byte_slot_number_makes_the_header_undecodable() {
    let ancestor = TestHeader::amsterdam().set(SLOT_NUMBER, vec![0x01; 9]);
    assert!(decode_header(&ancestor.encode()).is_err());
    assert_eq!(stage_with_ancestor(ancestor), Stage::Headers);
}

#[test]
fn header_width_9_byte_blob_gas_used_makes_the_header_undecodable() {
    for header in [TestHeader::amsterdam(), TestHeader::bpo5()] {
        let ancestor = header.set(BLOB_GAS_USED, vec![0x01; 9]);
        assert!(decode_header(&ancestor.encode()).is_err());
        assert_eq!(stage_with_ancestor(ancestor), Stage::Headers);
    }
}

#[test]
fn header_width_9_byte_excess_blob_gas_makes_the_header_undecodable() {
    for header in [TestHeader::amsterdam(), TestHeader::bpo5()] {
        let ancestor = header.set(EXCESS_BLOB_GAS, vec![0x01; 9]);
        assert!(decode_header(&ancestor.encode()).is_err());
        assert_eq!(stage_with_ancestor(ancestor), Stage::Headers);
    }
}

#[test]
fn header_width_33_byte_timestamp_makes_the_header_undecodable() {
    for header in [TestHeader::amsterdam(), TestHeader::bpo5()] {
        let ancestor = header.set(TIMESTAMP, vec![0x01; 33]);
        assert!(decode_header(&ancestor.encode()).is_err());
        assert_eq!(stage_with_ancestor(ancestor), Stage::Headers);
    }
}

#[test]
fn header_width_widest_values_of_bounded_fields_decode() {
    let header = TestHeader::amsterdam()
        .set(TIMESTAMP, vec![0xff; 32])
        .set(BLOB_GAS_USED, vec![0xff; 8])
        .set(EXCESS_BLOB_GAS, vec![0xff; 8])
        .set(SLOT_NUMBER, vec![0xff; 8]);
    let encoded = header.encode();
    let decoded = decode_header(&encoded).unwrap();
    assert_eq!(decoded.timestamp, primitives::U256::MAX);
    assert_eq!(decoded.blob_gas_used, u64::MAX);
    assert_eq!(decoded.excess_blob_gas, u64::MAX);
    assert_eq!(stage_with_ancestor(header), Stage::Execution);
}

#[test]
fn header_width_257_bit_parent_base_fee_returns_false() {
    // The deliberate divergence: the spec computes with the unbounded value and could accept a
    // payload whose base fee fell below 2^256 from it; the guest refuses the parent at header
    // validation.
    let mut wide = vec![0x01];
    wide.extend([0; 32]);
    let parent = TestHeader::amsterdam().set(BASE_FEE_PER_GAS, wide);
    let (output, stage) = stage_with_parent(parent);
    assert_eq!(stage, Stage::HeaderValidation);
    assert_eq!(output[32], 0);
}

#[test]
fn header_width_257_bit_parent_gas_used_returns_false() {
    let mut wide = vec![0x01];
    wide.extend([0; 32]);
    let parent = TestHeader::amsterdam().set(GAS_USED, wide);
    assert_eq!(stage_with_parent(parent).1, Stage::HeaderValidation);
}

#[test]
fn header_width_leading_zero_integer_makes_the_header_undecodable() {
    for field in [
        NUMBER,
        GAS_LIMIT,
        GAS_USED,
        TIMESTAMP,
        BASE_FEE_PER_GAS,
        SLOT_NUMBER,
    ] {
        let header = TestHeader::amsterdam().set(field, vec![0x00, 0x01]);
        assert!(decode_header(&header.encode()).is_err(), "field {field}");
    }
}

#[test]
fn bpo5_and_amsterdam_shapes_decode_and_others_do_not() {
    let amsterdam_encoded = TestHeader::amsterdam().encode();
    let amsterdam = decode_header(&amsterdam_encoded).unwrap();
    let bpo5_encoded = TestHeader::bpo5().encode();
    let bpo5 = decode_header(&bpo5_encoded).unwrap();
    assert_eq!(amsterdam.state_root.0, [0x33; 32]);
    assert_eq!(bpo5.number.digits(), &[99]);
    assert_eq!(
        bpo5.base_fee_per_gas.to_u256(),
        Some(primitives::U256::from_u64(7))
    );
    let mut fields_22 = TestHeader::amsterdam();
    fields_22.fields.truncate(22);
    assert!(decode_header(&fields_22.encode()).is_err());
    let mut fields_24 = TestHeader::amsterdam();
    fields_24.fields.push(vec![]);
    assert!(decode_header(&fields_24.encode()).is_err());
    let mut fields_20 = TestHeader::bpo5();
    fields_20.fields.truncate(20);
    assert!(decode_header(&fields_20.encode()).is_err());
    let mut trailing = TestHeader::amsterdam().encode();
    trailing.push(0x00);
    assert!(decode_header(&trailing).is_err());
    // A BPO5 parent, as in the first block after the fork, carries the chain.
    assert_eq!(stage_with_parent(TestHeader::bpo5()).1, Stage::Execution);
}

#[test]
fn header_fields_of_the_wrong_size_or_kind_make_the_header_undecodable() {
    let short_hash = TestHeader::amsterdam().set(STATE_ROOT, vec![0x33; 31]);
    assert!(decode_header(&short_hash.encode()).is_err());
    let short_bloom = TestHeader::amsterdam().set(6, vec![0; 255]);
    assert!(decode_header(&short_bloom.encode()).is_err());
    let long_nonce = TestHeader::amsterdam().set(14, vec![0; 9]);
    assert!(decode_header(&long_nonce.encode()).is_err());
    // An extra-data list where a byte string belongs.
    let mut encoded = TestHeader::amsterdam().set(12, vec![]).encode();
    let at = encoded
        .windows(2)
        .position(|pair| pair == [0x80, 0xa0])
        .unwrap();
    encoded[at] = 0xc0;
    assert!(decode_header(&encoded).is_err());
}

#[test]
fn headers_must_be_contiguous_non_empty_and_end_at_the_parent() {
    let shape = passing_input();
    let mut reversed = shape.clone();
    reversed.headers.reverse();
    assert_eq!(run(&reversed).1, Stage::Headers);
    let mut empty = shape.clone();
    empty.headers.clear();
    assert_eq!(run(&empty).1, Stage::Headers);
    let mut duplicated = shape.clone();
    let last = duplicated.headers.last().unwrap().clone();
    duplicated.headers.push(last);
    assert_eq!(run(&duplicated).1, Stage::Headers);
    // A contiguous chain whose last header is not the payload's parent fails the parent-hash
    // link, the last check of validate_header.
    let mut other_parent = shape.clone();
    other_parent.headers = chain(vec![TestHeader::amsterdam()]);
    assert_eq!(run(&other_parent).1, Stage::ParentHash);
    // Any header in the chain may be the one that does not decode.
    let mut malformed = shape.clone();
    malformed.headers[0] = vec![0xff];
    assert_eq!(run(&malformed).1, Stage::Headers);
}

#[test]
fn many_headers_hash_and_link() {
    let headers: Vec<TestHeader> = (0..256).map(|_| TestHeader::amsterdam()).collect();
    assert_eq!(run(&passing_shape(headers)).1, Stage::Execution);
}
