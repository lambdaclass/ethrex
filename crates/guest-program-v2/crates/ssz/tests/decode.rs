//! The decoder against the rules whose failure gives the 43-byte sentinel (the spec's
//! `SszContainer.decode_bytes` raising inside `deserialize_stateless_input`), each on a minimal
//! hand-built input, and against the spec's verdicts in `tests/data/ssz-vectors.tsv`. The two
//! rules about the schema id in front of the SSZ body are `crates/stateless`'s to test.

mod support;

use ssz::{DecodeError, PayloadFork, decode_stateless_input};
use support::{Layout, SCHEMA_ID, Shape, read_offset, spec_vectors, write_offset};

/// Fixed-part sizes: StatelessInput, NewPayloadRequest, ExecutionPayload, ExecutionRequests,
/// ExecutionWitness.
const FIXED: [usize; 5] = [16, 44, 540, 20, 12];

/// Offsets inside the ExecutionPayload's fixed part.
const EXTRA_DATA_OFFSET: usize = 436;
const TRANSACTIONS_OFFSET: usize = 504;
const WITHDRAWALS_OFFSET: usize = 508;
const BLOCK_ACCESS_LIST_OFFSET: usize = 528;

fn decode(body: &[u8]) -> Result<(), DecodeError> {
    decode_stateless_input(body).map(|_| ())
}

/// One element in every list, so every offset and bound is exercised.
fn rich() -> Shape {
    Shape {
        extra_data: vec![1, 2, 3],
        transactions: vec![vec![0xaa; 40], vec![0xbb; 7]],
        withdrawals: vec![vec![1; 44]],
        block_access_list: vec![0xcc; 5],
        versioned_hashes: vec![vec![2; 32]],
        deposits: vec![vec![3; 192]],
        withdrawal_requests: vec![vec![4; 76]],
        consolidations: vec![vec![5; 116]],
        builder_deposits: vec![vec![6; 184]],
        builder_exits: vec![vec![7; 68]],
        state: vec![vec![8; 70], vec![9; 3]],
        codes: vec![vec![10; 33]],
        headers: vec![vec![11; 20], vec![12; 30]],
        chain_id: 7,
        ..Shape::default()
    }
}

#[test]
fn minimal_and_rich_inputs_decode_to_their_fields() {
    let minimal = Shape::default().body();
    assert_eq!(minimal.len(), 16 + 44 + 540 + 20 + 12);
    let decoded = decode_stateless_input(&minimal).unwrap();
    assert_eq!(decoded.chain_id, 1);
    assert!(decoded.witness.headers.is_empty());

    let shape = rich();
    let body = shape.body();
    let decoded = decode_stateless_input(&body).unwrap();
    let payload = &decoded.new_payload_request.execution_payload;
    assert_eq!(decoded.chain_id, 7);
    assert_eq!(payload.extra_data, [1, 2, 3]);
    assert_eq!(payload.transactions.len(), 2);
    assert_eq!(payload.transactions.get(1), Some(&[0xbb; 7][..]));
    assert_eq!(payload.withdrawals.get(0), Some(&[1; 44]));
    assert_eq!(payload.block_access_list, [0xcc; 5]);
    assert_eq!(payload.gas_limit, 30_000_000);
    assert_eq!(payload.base_fee_per_gas.0, [0x0707_0707_0707_0707; 4]);
    let requests = &decoded.new_payload_request.execution_requests;
    assert_eq!(requests.builder_exits.get(0), Some(&[7; 68]));
    assert_eq!(decoded.witness.state.len(), 2);
    assert_eq!(decoded.witness.codes.get(0), Some(&[10; 33][..]));
    assert_eq!(decoded.witness.headers.get(1), Some(&[12; 30][..]));
    assert_eq!(Shape::from_view(&decoded).body(), body);
}

#[test]
fn body_shorter_than_the_fixed_part() {
    let body = rich().body();
    for length in 0..16 {
        assert_eq!(
            decode(&body[..length]),
            Err(DecodeError::Truncated),
            "{length}"
        );
    }
}

#[test]
fn truncation_that_breaks_an_offset() {
    let body = rich().body();
    let layout = Layout::of(&body);
    // The fixture's truncated_ssz_body: the body ends where the witness should start.
    assert_eq!(decode(&body[..layout.witness]), Err(DecodeError::Truncated));
    // Inside the payload: the witness offset now points past the end.
    assert_eq!(
        decode(&body[..layout.execution_payload + 100]),
        Err(DecodeError::OffsetOutOfOrder)
    );
    // Inside the witness's own fixed part.
    assert_eq!(
        decode(&body[..layout.witness + 11]),
        Err(DecodeError::Truncated)
    );
}

#[test]
fn first_offset_not_the_fixed_part_size() {
    let body = rich().body();
    let layout = Layout::of(&body);
    let first_offsets = [
        0,
        layout.new_payload_request,
        layout.execution_payload + EXTRA_DATA_OFFSET,
        layout.execution_requests,
        layout.witness,
    ];
    for (position, fixed) in first_offsets.into_iter().zip(FIXED) {
        assert_eq!(read_offset(&body, position), fixed);
        for wrong in [fixed - 1, fixed + 1, fixed + 4, 0] {
            let mut mutated = body.clone();
            write_offset(&mut mutated, position, wrong);
            assert_eq!(
                decode(&mutated),
                Err(DecodeError::FirstOffset),
                "fixed part {fixed}, offset {wrong}"
            );
        }
    }
}

#[test]
fn offsets_decreasing_or_out_of_scope() {
    let body = rich().body();
    let layout = Layout::of(&body);
    let payload = layout.execution_payload;

    let mut decreasing = body.clone();
    let transactions = read_offset(&body, payload + TRANSACTIONS_OFFSET);
    write_offset(
        &mut decreasing,
        payload + WITHDRAWALS_OFFSET,
        transactions - 1,
    );
    assert_eq!(decode(&decreasing), Err(DecodeError::OffsetOutOfOrder));

    let mut past_scope = body.clone();
    write_offset(&mut past_scope, 4, body.len() + 1);
    assert_eq!(decode(&past_scope), Err(DecodeError::OffsetOutOfOrder));

    // The payload ends where the versioned hashes start; the last payload offset may not
    // point past it.
    let payload_size = read_offset(&body, layout.new_payload_request + 4) - FIXED[1];
    let mut past_payload = body.clone();
    write_offset(
        &mut past_payload,
        payload + BLOCK_ACCESS_LIST_OFFSET,
        payload_size + 1,
    );
    assert_eq!(decode(&past_payload), Err(DecodeError::OffsetOutOfOrder));

    // List offsets: the first one is the offset table's size.
    let transactions_list = payload + transactions;
    for (first, error) in [
        (9, DecodeError::ListFirstOffset),
        (6, DecodeError::ListFirstOffset),
        (4096, DecodeError::OffsetOutOfOrder),
    ] {
        let mut mutated = body.clone();
        write_offset(&mut mutated, transactions_list, first);
        assert_eq!(decode(&mutated), Err(error), "first list offset {first}");
    }
    let mut element_backwards = body.clone();
    write_offset(&mut element_backwards, transactions_list + 4, 7);
    assert_eq!(
        decode(&element_backwards),
        Err(DecodeError::OffsetOutOfOrder)
    );
}

#[test]
fn non_canonical_encodings() {
    let body = rich().body();
    let layout = Layout::of(&body);

    // The fixture's shifted_ssz_offsets: both top-level offsets one past, one byte appended.
    let mut shifted = body.clone();
    write_offset(&mut shifted, 0, layout.new_payload_request + 1);
    write_offset(&mut shifted, 4, layout.witness + 1);
    shifted.push(0xff);
    assert_eq!(decode(&shifted), Err(DecodeError::FirstOffset));

    // A list whose first offset is zero would hold no elements but still has bytes.
    let headers = layout.witness + read_offset(&body, layout.witness + 8);
    let mut zero_count = body.clone();
    write_offset(&mut zero_count, headers, 0);
    assert_eq!(decode(&zero_count), Err(DecodeError::ListFirstOffset));
}

type SetBytes = fn(&mut Shape, usize);

#[test]
fn byte_list_limits() {
    let cases: [(SetBytes, usize); 4] = [
        (|shape, n| shape.state = vec![vec![1; n]], 1024),
        (|shape, n| shape.codes = vec![vec![2; n]], 65536),
        (|shape, n| shape.headers = vec![vec![3; n]], 1024),
        (|shape, n| shape.extra_data = vec![4; n], 32),
    ];
    for (set, limit) in cases {
        let mut at_limit = rich();
        set(&mut at_limit, limit);
        assert_eq!(decode(&at_limit.body()), Ok(()), "{limit}");
        let mut over = rich();
        set(&mut over, limit + 1);
        assert_eq!(
            decode(&over.body()),
            Err(DecodeError::ByteListTooLong),
            "{limit}"
        );
    }
}

#[test]
fn at_most_256_headers() {
    let mut shape = rich();
    shape.headers = vec![vec![1]; 256];
    assert_eq!(decode(&shape.body()), Ok(()));
    shape.headers.push(vec![1]);
    assert_eq!(decode(&shape.body()), Err(DecodeError::TooManyElements));
    // State and code lists have no count limit.
    shape.headers.clear();
    shape.state = vec![vec![1]; 300];
    shape.codes = vec![vec![1]; 300];
    assert_eq!(decode(&shape.body()), Ok(()));
}

#[test]
fn at_most_4096_versioned_hashes_on_0x1501() {
    // Amsterdam's `List[Bytes32, 4096]`; eth-act's 0x1401 request has a progressive list, which
    // has no limit.
    let body = |fork, count: usize| {
        let mut input = ssz::encode::Input::empty(fork);
        input.versioned_hashes = (0..count).map(|index| [index as u8; 32]).collect();
        input.body()
    };
    let hashes = |fork, count| {
        ssz::decode_stateless_input_as(&body(fork, count), fork)
            .map(|input| input.new_payload_request.versioned_hashes.len())
    };
    assert_eq!(hashes(PayloadFork::Gloas, 4096), Ok(4096));
    assert_eq!(
        hashes(PayloadFork::Gloas, 4097),
        Err(DecodeError::TooManyElements)
    );
    assert_eq!(hashes(PayloadFork::ElectraFulu, 4097), Ok(4097));
}

type ListField = fn(&mut Shape) -> &mut Vec<Vec<u8>>;

fn fixed_size_lists() -> [(ListField, usize); 7] {
    [
        (|shape| &mut shape.withdrawals, 44),
        (|shape| &mut shape.versioned_hashes, 32),
        (|shape| &mut shape.deposits, 192),
        (|shape| &mut shape.withdrawal_requests, 76),
        (|shape| &mut shape.consolidations, 116),
        (|shape| &mut shape.builder_deposits, 184),
        (|shape| &mut shape.builder_exits, 68),
    ]
}

#[test]
fn fixed_size_lists_hold_whole_elements() {
    for (list, size) in fixed_size_lists() {
        for extra in [1, size - 1] {
            let mut shape = rich();
            list(&mut shape).push(vec![9; extra]);
            assert_eq!(
                decode(&shape.body()),
                Err(DecodeError::PartialElement),
                "element size {size}, {extra} extra bytes"
            );
        }
        let mut shape = rich();
        list(&mut shape).push(vec![9; size]);
        assert_eq!(decode(&shape.body()), Ok(()), "element size {size}");
    }
}

#[test]
fn fixed_size_element_with_the_wrong_scope() {
    // The only fixed-size containers in StatelessInput are list elements, so a wrong scope
    // is a lone element one byte short or long.
    for (list, size) in fixed_size_lists() {
        for scope in [size - 1, size + 1] {
            let mut shape = rich();
            *list(&mut shape) = vec![vec![9; scope]];
            assert_eq!(
                decode(&shape.body()),
                Err(DecodeError::PartialElement),
                "element size {size}, scope {scope}"
            );
        }
    }
}

#[test]
fn every_decoded_input_has_a_root() {
    // The spec computes the root outside its validation try block, so an exception there
    // is a sentinel. Here the root is a total function of a decoded input.
    let crypto = crypto::HostCrypto;
    for vector in spec_vectors().iter().filter(|v| !v.is_sentinel()) {
        let decoded = decode_stateless_input(&vector.input[2..]).unwrap();
        let root = ssz::new_payload_request_root(&decoded.new_payload_request, &crypto);
        assert_ne!(root, primitives::B256::ZERO, "{}", vector.name);
    }
}

#[test]
fn trailing_bytes_extend_the_last_header() {
    let shape = rich();
    let mut body = shape.body();
    body.push(0);
    let decoded = decode_stateless_input(&body).unwrap();
    assert_eq!(
        decoded.witness.headers.get(1),
        Some(&[[12; 30].as_slice(), &[0]].concat()[..])
    );

    let mut at_limit = rich();
    at_limit.headers[1] = vec![12; 1023];
    let mut body = at_limit.body();
    body.push(0);
    assert_eq!(decode(&body), Ok(()));
    body.push(0);
    assert_eq!(decode(&body), Err(DecodeError::ByteListTooLong));

    let mut no_headers = rich();
    no_headers.headers.clear();
    let body = no_headers.body();
    assert_eq!(
        decode(&[&body[..], &[0]].concat()),
        Err(DecodeError::Truncated)
    );
    let one_empty_header = [&body[..], &[4, 0, 0, 0]].concat();
    let decoded = decode_stateless_input(&one_empty_header).unwrap();
    assert_eq!(decoded.witness.headers.len(), 1);
    assert_eq!(decoded.witness.headers.get(0), Some(&[][..]));
    assert_eq!(
        decode(&[&body[..], &[8, 0, 0, 0]].concat()),
        Err(DecodeError::OffsetOutOfOrder)
    );
}

#[test]
fn spec_verdicts_match() {
    let vectors = spec_vectors();
    for vector in &vectors {
        let Some((schema, body)) = vector.input.split_first_chunk::<2>() else {
            assert!(vector.is_sentinel(), "{}", vector.name);
            continue;
        };
        if *schema != SCHEMA_ID {
            assert!(vector.is_sentinel(), "{}", vector.name);
            continue;
        }
        let decoded = decode_stateless_input(body);
        assert_eq!(
            decoded.is_ok(),
            !vector.is_sentinel(),
            "{}: {:?}",
            vector.name,
            decoded.err()
        );
    }
    assert!(
        vectors
            .iter()
            .filter(|v| v.name.starts_with("valid-"))
            .count()
            >= 30
    );
}

#[test]
fn spec_vectors_round_trip() {
    for vector in spec_vectors().iter().filter(|v| !v.is_sentinel()) {
        let body = &vector.input[2..];
        let decoded = decode_stateless_input(body).unwrap();
        assert_eq!(Shape::from_view(&decoded).body(), body, "{}", vector.name);
        assert_eq!(
            decoded.chain_id.to_le_bytes(),
            vector.output[33..41],
            "{}",
            vector.name
        );
    }
}
