//! Trie nodes built by hand for the witness tests.

// Each test target that includes this module uses a different part of it.
#![allow(dead_code)]

use crypto::{Crypto, HostCrypto};
use primitives::B256;
use primitives::rlp::{write_bytes, write_list_header};
use trie::WitnessIndex;

pub fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_bytes(&mut out, bytes);
    out
}

/// An RLP list of already encoded items.
pub fn list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload: usize = items.iter().map(Vec::len).sum();
    let mut out = Vec::new();
    write_list_header(&mut out, payload);
    items.iter().for_each(|item| out.extend(item));
    out
}

/// `nibble_list_to_compact`.
pub fn compact(nibbles: &[u8], leaf: bool) -> Vec<u8> {
    let flag = if leaf { 2 } else { 0 };
    let mut out = Vec::new();
    let rest = if nibbles.len() % 2 == 1 {
        out.push(16 * (flag + 1) + nibbles[0]);
        &nibbles[1..]
    } else {
        out.push(16 * flag);
        nibbles
    };
    out.extend(rest.chunks(2).map(|pair| 16 * pair[0] + pair[1]));
    out
}

pub fn nibbles(key: &[u8]) -> Vec<u8> {
    key.iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .collect()
}

pub fn leaf(path: &[u8], value: &[u8]) -> Vec<u8> {
    list(&[string(&compact(path, true)), string(value)])
}

/// A branch with the given slots (each an encoded item) and value.
pub fn branch(slots: &[(usize, Vec<u8>)], value: &[u8]) -> Vec<u8> {
    let mut items = vec![string(&[]); 16];
    for (slot, item) in slots {
        items[*slot] = item.clone();
    }
    items.push(string(value));
    list(&items)
}

pub fn keccak(bytes: &[u8]) -> B256 {
    HostCrypto.keccak256(bytes)
}

/// The item that references `node` by its hash.
pub fn reference(node: &[u8]) -> Vec<u8> {
    string(&keccak(node).0)
}

pub fn index<'a>(state: &'a [Vec<u8>], codes: &'a [Vec<u8>]) -> WitnessIndex<'a> {
    WitnessIndex::build(
        state.iter().map(Vec::as_slice),
        codes.iter().map(Vec::as_slice),
        &HostCrypto,
    )
}

/// A chain of `depth` branches, each referencing the next by hash in slot 0 and an absent node
/// in slot 1: the witness entries, root first.
pub fn reference_chain(depth: usize) -> Vec<Vec<u8>> {
    let absent = string(&keccak(b"absent").0);
    let mut entries = Vec::with_capacity(depth);
    let mut child = absent.clone();
    for _ in 0..depth {
        let node = branch(&[(0, child), (1, absent.clone())], &[]);
        child = reference(&node);
        entries.push(node);
    }
    entries.reverse();
    entries
}
