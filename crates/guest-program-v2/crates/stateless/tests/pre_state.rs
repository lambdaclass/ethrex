//! The state trie is decoded after the parent-hash check, where the spec's first account read
//! decodes it: a missing root node stops the input at the state-root lookup, a malformed node a
//! read reaches at trie decoding (`_resolve`), and a trie that decodes reaches execution.

mod common;

use common::*;
use crypto::{Crypto, HostCrypto};
use primitives::rlp::{write_bytes, write_list_header};
use stateless::Stage;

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

/// A leaf of at least 32 bytes one nibble below a root branch.
fn leaf(nibble: u8) -> Vec<u8> {
    let mut path = vec![0x30 | nibble];
    path.extend([0x11 * nibble; 31]);
    list(&[string(&path), string(&[0x5a; 40])])
}

/// A branch over the leaves of slots 1 and 2, with `extra` in slot 3.
fn root_branch(extra: Vec<u8>) -> Vec<u8> {
    let mut items = vec![string(&[]); 17];
    items[1] = string(&HostCrypto.keccak256(&leaf(1)).0);
    items[2] = string(&HostCrypto.keccak256(&leaf(2)).0);
    items[3] = extra;
    list(&items)
}

/// A passing input whose parent commits to `state_root` and whose witness holds `state`.
fn with_state(state_root: [u8; 32], state: Vec<Vec<u8>>) -> Shape {
    let mut shape = passing_input();
    let parent = TestHeader::amsterdam().set(STATE_ROOT, state_root.to_vec());
    shape.headers = chain(vec![TestHeader::amsterdam(), parent]);
    shape.parent_hash = HostCrypto.keccak256(shape.headers.last().unwrap()).0;
    shape.state = state;
    seal(&mut shape);
    shape
}

#[test]
fn an_empty_parent_state_needs_no_witness_node() {
    let (output, stage) = run(&with_state(trie::EMPTY_TRIE_ROOT.0, vec![]));
    assert_eq!(stage, Stage::Execution);
    assert_eq!(output[32], 0, "execution does not exist yet");
}

#[test]
fn a_missing_state_root_node_stops_at_the_state_root_lookup() {
    let root = root_branch(string(&[]));
    let (output, stage) = run(&with_state(HostCrypto.keccak256(&root).0, vec![leaf(1)]));
    assert_eq!(stage, Stage::StateRootLookup);
    assert_eq!(output[32], 0);
    assert_eq!(output[41..], [0x01, 0x15]);
}

#[test]
fn a_decodable_state_trie_reaches_execution() {
    let root = root_branch(string(&[]));
    let state = vec![leaf(2), root.clone(), leaf(1), root.clone()];
    assert_eq!(
        run(&with_state(HostCrypto.keccak256(&root).0, state)).1,
        Stage::Execution
    );
    // Absent children are placeholders, not errors, until a read walks them.
    let state = vec![root.clone()];
    assert_eq!(
        run(&with_state(HostCrypto.keccak256(&root).0, state)).1,
        Stage::Execution
    );
}

#[test]
fn a_malformed_node_off_every_read_path_stops_at_trie_decoding() {
    // The first system call reads the beacon roots contract, whose secured key starts with
    // nibble 3: that read reaches the malformed node in slot 3.
    let three_items = list(&[string(&[1]), string(&[2]), string(&[3])]);
    let root = root_branch(string(&HostCrypto.keccak256(&three_items).0));
    let state_root = HostCrypto.keccak256(&root).0;
    let state = vec![root.clone(), leaf(1), leaf(2), three_items.clone()];
    let (output, stage) = run(&with_state(state_root, state));
    assert_eq!(stage, Stage::TrieDecode);
    assert_eq!(output[32], 0);
    // Absent from the witness, the same reference is a placeholder.
    let state = vec![root.clone(), leaf(1), leaf(2)];
    assert_eq!(run(&with_state(state_root, state)).1, Stage::Execution);
    // A malformed root.
    assert_eq!(
        run(&with_state(
            HostCrypto.keccak256(&three_items).0,
            vec![three_items]
        ))
        .1,
        Stage::TrieDecode
    );
}

#[test]
fn the_parent_hash_check_comes_before_the_state_trie() {
    let mut shape = with_state([0x99; 32], vec![]);
    shape.parent_hash = [0x01; 32];
    seal(&mut shape);
    assert_eq!(run(&shape).1, Stage::ParentHash);
}
