//! `stateless::run` end to end: the schema-id sentinels (an input under 2 bytes, an unknown schema
//! id), the spec's full outputs on the vectors of `crates/ssz/tests/data/ssz-vectors.tsv`, and no
//! panic on mutated inputs.

#[path = "../../ssz/tests/support/mod.rs"]
mod support;

use crypto::HostCrypto;
use primitives::hex;
use ssz::SENTINEL;
use support::{Shape, spec_vectors};

fn run(input: &[u8]) -> [u8; 43] {
    stateless::run(input, &HostCrypto)
}

#[test]
fn input_shorter_than_the_schema_id() {
    assert_eq!(run(&[]), SENTINEL);
    assert_eq!(run(&[0x15]), SENTINEL);
}

#[test]
fn schema_id_other_than_amsterdam() {
    let body = Shape::default().body();
    assert_ne!(run(&[&[0x15, 0x01], &body[..]].concat()), SENTINEL);
    // Other revision, other fork, byte-swapped, zero.
    for schema in [
        [0x15, 0x02],
        [0x16, 0x01],
        [0x15, 0x00],
        [0x01, 0x15],
        [0x00, 0x00],
    ] {
        let input = [&schema[..], &body[..]].concat();
        assert_eq!(run(&input), SENTINEL, "{}", hex::encode(&schema));
    }
}

/// 0x1401 bodies decode as BPO2's Electra/Fulu shape (eth-act's `StatelessInputElectraFulu`), whose
/// payload's fixed part is 528 bytes, so an Amsterdam body under it is the sentinel
/// (`tests/bpo2.rs` has the rest).
#[test]
fn amsterdam_body_under_the_bpo2_schema_id_is_the_sentinel() {
    let input = [&[0x14, 0x01][..], &Shape::default().body()].concat();
    assert_eq!(run(&input), SENTINEL);
}

#[test]
fn decode_failure_gives_the_sentinel() {
    let input = Shape::default().input();
    assert_eq!(run(&input[..2]), SENTINEL);
    assert_eq!(run(&input[..input.len() - 13]), SENTINEL);
}

#[test]
fn decoded_input_gives_root_false_chain_id_and_schema_id() {
    let vector = spec_vectors()
        .into_iter()
        .find(|vector| vector.name == "valid-mixed")
        .unwrap();
    let output = run(&vector.input);
    // run_stateless_guest's output for this input at tests-zkevm@v21.0.7:
    // the root, validation false, chain id 7 and schema id 0x1501, both little-endian.
    assert_eq!(
        hex::encode(&output),
        "e08aad884ef74c1d257ed046f9ac9d402da10b8bd176798996bc8489d1a5ac19\
         00\
         0700000000000000\
         0115"
    );
    assert_eq!(output[32], 0);
    assert_eq!(output[33..41], 7u64.to_le_bytes());
    assert_eq!(output[41..], [0x01, 0x15]);
}

#[test]
fn outputs_match_the_spec() {
    let vectors = spec_vectors();
    for vector in &vectors {
        assert_eq!(run(&vector.input)[..], vector.output[..], "{}", vector.name);
    }
    let sentinels = vectors.iter().filter(|v| v.is_sentinel()).count();
    assert!(sentinels >= 50, "{sentinels} sentinel vectors");
    assert!(vectors.len() - sentinels >= 40);
}

#[test]
fn no_panic_on_truncated_or_corrupted_inputs() {
    let vector = spec_vectors()
        .into_iter()
        .find(|vector| vector.name == "valid-mixed")
        .unwrap();
    let input = vector.input;
    let check = |mutated: &[u8]| {
        let output = run(mutated);
        if output != SENTINEL {
            assert_eq!(output[32], 0);
            assert_eq!(output[41..], [0x01, 0x15]);
        }
    };
    for length in 0..=input.len() {
        check(&input[..length]);
    }
    for position in 0..input.len() {
        for flip in [0x01, 0x80, 0xff] {
            let mut mutated = input.clone();
            mutated[position] ^= flip;
            check(&mutated);
        }
    }
    let mut extended = input.clone();
    extended.extend([0xff; 64]);
    check(&extended);
}
