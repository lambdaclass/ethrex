//! No input reaches a panic once decoding succeeds: byte flips and truncations of an input
//! that passes every check before execution, so the mutations land in the header chain, the
//! transactions, the withdrawals, the requests and the payload fields the checks read.

mod common;

use common::*;
use crypto::{Crypto, HostCrypto};
use primitives::hex;
use primitives::rlp::{write_bytes, write_list_header};
use ssz::SENTINEL;
use stateless::Stage;
use trie::{StateError, WitnessIndex, WitnessState};

fn deep_shape() -> Shape {
    let blob = hex::decode(&format!(
        "03f8670101010a825208940102030405060708090a0b0c0d0e0f10111213148080c003f842a001{}a001{}010102",
        "aa".repeat(31),
        "bb".repeat(31)
    ))
    .unwrap();
    let legacy = hex::decode("cb010a8252088005801b0102").unwrap();
    let mut shape = passing_shape(vec![
        TestHeader::bpo5(),
        TestHeader::amsterdam(),
        TestHeader::amsterdam(),
    ]);
    shape.transactions = vec![legacy, blob];
    shape.versioned_hashes = vec![
        [vec![1], vec![0xaa; 31]].concat(),
        [vec![1], vec![0xbb; 31]].concat(),
    ];
    shape.withdrawals = vec![[vec![1; 8], vec![2; 8], vec![3; 20], vec![4; 8]].concat()];
    shape.consolidations = vec![vec![5; 116]];
    shape.extra_data = b"x".to_vec();
    seal(&mut shape);
    shape
}

#[test]
fn deep_input_reaches_execution() {
    assert_eq!(run(&deep_shape()).1, Stage::Execution);
}

#[test]
fn no_panic_on_mutations_past_decoding() {
    let input = deep_shape().input();
    let mut stages = std::collections::BTreeSet::new();
    let mut check = |mutated: &[u8]| {
        let (output, stage) = stateless::run_with_stage(mutated, &crypto::HostCrypto);
        if output == SENTINEL {
            assert_eq!(stage, Stage::Decode);
        } else {
            assert_eq!(output[32], 0);
            assert_eq!(output[41..], [0x01, 0x15]);
        }
        stages.insert(stage);
    };
    for length in (0..=input.len()).step_by(7) {
        check(&input[..length]);
    }
    for position in 0..input.len() {
        for flip in [0x01, 0x80, 0xff] {
            let mut mutated = input.clone();
            mutated[position] ^= flip;
            check(&mutated);
        }
    }
    // The flips reach every check before execution.
    for stage in [
        Stage::Decode,
        Stage::Headers,
        Stage::BlockHash,
        Stage::Execution,
    ] {
        assert!(stages.contains(&stage), "no mutation stopped at {stage:?}");
    }
}

fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_bytes(&mut out, bytes);
    out
}

fn list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload: usize = items.iter().map(Vec::len).sum();
    let mut out = Vec::new();
    write_list_header(&mut out, payload);
    items.iter().for_each(|item| out.extend(item));
    out
}

/// A secured state trie that decodes, with every node kind the decoder handles: a root branch
/// with a leaf and an extension by hash and an absent child; the extension's branch, at depth 8,
/// holds inline leaves at depth 9, the shallowest a secured leaf fits under 32 bytes. With
/// `root_value` and `inner_value`, the 17th items of the root and of the inner branch. The root
/// first.
fn secured_state_entries(root_value: Vec<u8>, inner_value: Vec<u8>) -> Vec<Vec<u8>> {
    // 63 nibbles at depth 1.
    let mut path = vec![0x31];
    path.extend([0x11; 31]);
    let leaf = list(&[string(&path), string(&[0x5a; 40])]);
    // 55 nibbles at depth 9.
    let inline = |first: u8, value: &[u8]| {
        let mut path = vec![0x30 | first];
        path.extend([0x22; 27]);
        list(&[string(&path), string(value)])
    };
    let mut inner = vec![string(&[]); 17];
    inner[2] = inline(0x2, b"x");
    inner[7] = inline(0x7, b"y");
    assert!(inner[2].len() < 32);
    inner[16] = inner_value;
    let inner = list(&inner);
    // 7 nibbles at depth 1, so its branch lies at depth 8.
    let extension = list(&[
        string(&[0x12, 0x34, 0x56, 0x78]),
        string(&HostCrypto.keccak256(&inner).0),
    ]);
    let mut root = vec![string(&[]); 17];
    root[1] = string(&HostCrypto.keccak256(&leaf).0);
    root[2] = string(&HostCrypto.keccak256(&extension).0);
    root[4] = string(&HostCrypto.keccak256(b"absent").0);
    root[16] = root_value;
    vec![list(&root), leaf, extension, inner]
}

fn state_entries() -> Vec<Vec<u8>> {
    secured_state_entries(string(&[]), string(&[]))
}

/// Two shapes the spec rejects: a list as the root's 17th item (`_decode_witness_node`) and a
/// value in a secured trie's branch (`_check_secured_path`), each failing the trie's decode
/// when the root holds it; below the root, either fails only where an operation reaches it.
#[test]
fn a_list_value_and_a_secured_branch_value_fail_the_state_trie_decode() {
    for (name, entries) in [
        (
            "a list as the 17th item",
            secured_state_entries(list(&[string(b"z")]), string(&[])),
        ),
        (
            "a value in the root branch",
            secured_state_entries(string(b"value"), string(&[])),
        ),
    ] {
        let root = HostCrypto.keccak256(&entries[0]).0;
        let (output, stage) = run(&with_state(root, entries));
        assert_eq!(stage, Stage::TrieDecode, "{name}");
        assert_ne!(output, SENTINEL, "{name}");
        assert_eq!(output[32], 0, "{name}");
    }
}

/// The passing input whose parent commits to `state_root` and whose witness holds `state`.
fn with_state(state_root: [u8; 32], state: Vec<Vec<u8>>) -> Shape {
    let mut shape = passing_input();
    let parent = TestHeader::amsterdam().set(STATE_ROOT, state_root.to_vec());
    shape.headers = chain(vec![TestHeader::amsterdam(), parent]);
    shape.parent_hash = HostCrypto.keccak256(shape.headers.last().unwrap()).0;
    shape.state = state;
    seal(&mut shape);
    shape
}

/// splitmix64, so the seeded mutations are the same on every run.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[test]
fn no_panic_on_mutated_witness_state_entries() {
    let entries = state_entries();
    let root = HostCrypto.keccak256(&entries[0]).0;
    assert_eq!(run(&with_state(root, entries.clone())).1, Stage::Execution);
    let mut stages = std::collections::BTreeMap::new();
    // Each mutant replaces one entry and, unless it is a swap, becomes the state root, so the
    // decoder reads its bytes and follows its references into the other entries.
    let mut check = |index: usize, mutant: Vec<u8>, as_root: bool| {
        let mut state = entries.clone();
        state[index] = mutant.clone();
        let state_root = if as_root {
            HostCrypto.keccak256(&mutant).0
        } else {
            root
        };
        let (output, stage) = run(&with_state(state_root, state.clone()));
        assert_ne!(output, SENTINEL);
        assert_eq!(output[32], 0);
        assert_eq!(output[41..], [0x01, 0x15]);
        let index = WitnessIndex::build(
            state.iter().map(Vec::as_slice),
            [].iter().copied(),
            &HostCrypto,
        );
        let expected =
            match WitnessState::new(index, primitives::B256(state_root)).decode_state_trie() {
                Ok(_) => Stage::Execution,
                Err(StateError::MissingStateRoot) => Stage::StateRootLookup,
                Err(_) => Stage::TrieDecode,
            };
        assert_eq!(stage, expected, "{}", hex::encode(&mutant));
        *stages.entry(stage).or_insert(0usize) += 1;
    };
    let mut seed = 0x5eed_0005_u64;
    for (index, entry) in entries.iter().enumerate() {
        for position in 0..entry.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut mutant = entry.clone();
                mutant[position] ^= flip;
                check(index, mutant, true);
            }
        }
        for length in 0..entry.len() {
            check(index, entry[..length].to_vec(), true);
        }
        // Length headers one off either way, in short and long form, and a trailing byte.
        for position in [0, 1] {
            for delta in [1u8, 0xff] {
                let mut mutant = entry.clone();
                mutant[position] = mutant[position].wrapping_add(delta);
                check(index, mutant, true);
            }
        }
        let mut longer = entry.clone();
        longer.push(0x80);
        check(index, longer, true);
        for _ in 0..32 {
            let mut mutant = entry.clone();
            for _ in 0..1 + next(&mut seed) % 3 {
                let position = (next(&mut seed) as usize) % mutant.len();
                mutant[position] = next(&mut seed) as u8;
            }
            check(index, mutant, true);
        }
        for (other, replacement) in entries.iter().enumerate() {
            if other != index {
                check(index, replacement.clone(), false);
            }
        }
    }
    for stage in [Stage::StateRootLookup, Stage::TrieDecode, Stage::Execution] {
        assert!(
            stages.get(&stage).is_some_and(|count| *count > 0),
            "{stages:?}"
        );
    }
}
