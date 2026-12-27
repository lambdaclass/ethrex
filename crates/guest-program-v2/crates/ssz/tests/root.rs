//! `hash_tree_root(NewPayloadRequest)` against the spec's (remerkleable 0.1.31) on the vectors
//! of `tests/data/ssz-vectors.tsv`: empty and full progressive levels for every list, byte
//! lists across the 1/5/21/85-chunk level boundaries, every request type, maximal fields.

mod support;

use crypto::HostCrypto;
use ssz::{decode_stateless_input, new_payload_request_root};
use support::{Shape, spec_vectors};

#[test]
fn roots_match_the_spec() {
    let mut checked = 0;
    for vector in spec_vectors().iter().filter(|v| !v.is_sentinel()) {
        let decoded = decode_stateless_input(&vector.input[2..]).unwrap();
        let root = new_payload_request_root(&decoded.new_payload_request, &HostCrypto);
        assert_eq!(root.0[..], vector.output[..32], "{}", vector.name);
        checked += 1;
    }
    assert!(checked >= 40, "only {checked} roots checked");
}

#[test]
fn witness_and_chain_id_do_not_enter_the_root() {
    let shape = Shape {
        transactions: vec![vec![1; 10]],
        ..Shape::default()
    };
    let root_of = |shape: &Shape| {
        let body = shape.body();
        let decoded = decode_stateless_input(&body).unwrap();
        new_payload_request_root(&decoded.new_payload_request, &HostCrypto)
    };
    let base = root_of(&shape);
    let other_witness = Shape {
        headers: vec![vec![2; 5]],
        state: vec![vec![3; 7]],
        chain_id: 99,
        ..shape.clone()
    };
    assert_eq!(root_of(&other_witness), base);
    let other_payload = Shape {
        transactions: vec![vec![1; 11]],
        ..shape
    };
    assert_ne!(root_of(&other_payload), base);
}
