//! A batch that re-encodes a decoded node to its witness bytes takes the node's entry hash
//! instead of hashing it again; a node whose re-encoding differs, a written value or a lenient
//! encoding, is hashed.

mod support;

use std::cell::Cell;

use crypto::{Crypto, HostCrypto};
use primitives::{Address, B256};
use support::{branch, index, keccak, list, reference, string};
use trie::{TrieKind, Tries};

/// [`HostCrypto`], counting its keccaks.
#[derive(Default)]
struct Counting {
    keccaks: Cell<usize>,
}

impl Crypto for Counting {
    fn keccak256(&self, data: &[u8]) -> B256 {
        self.keccaks.set(self.keccaks.get() + 1);
        HostCrypto.keccak256(data)
    }
    fn keccak256_parts(&self, parts: &[&[u8]]) -> B256 {
        self.keccaks.set(self.keccaks.get() + 1);
        HostCrypto.keccak256_parts(parts)
    }
    fn sha256(&self, data: &[u8]) -> B256 {
        HostCrypto.sha256(data)
    }
    fn sha256_parts(&self, parts: &[&[u8]]) -> B256 {
        HostCrypto.sha256_parts(parts)
    }
    fn ripemd160(&self, data: &[u8]) -> [u8; 20] {
        HostCrypto.ripemd160(data)
    }
    fn secp256k1_recover(&self, msg: &B256, sig: &[u8; 64], recovery_id: u8) -> Option<Address> {
        HostCrypto.secp256k1_recover(msg, sig, recovery_id)
    }
    fn secp256r1_verify(&self, msg: &B256, sig: &[u8; 64], public_key: &[u8; 64]) -> bool {
        HostCrypto.secp256r1_verify(msg, sig, public_key)
    }
    fn modexp(&self, base: &[u8], exponent: &[u8], modulus: &[u8], out: &mut [u8]) -> bool {
        HostCrypto.modexp(base, exponent, modulus, out)
    }
    fn bn254_g1_add(&self, p1: &[u8; 64], p2: &[u8; 64]) -> Option<[u8; 64]> {
        HostCrypto.bn254_g1_add(p1, p2)
    }
    fn bn254_g1_mul(&self, point: &[u8; 64], scalar: &[u8; 32]) -> Option<[u8; 64]> {
        HostCrypto.bn254_g1_mul(point, scalar)
    }
    fn bn254_pairing_check(&self, pairs: &[u8]) -> Option<bool> {
        HostCrypto.bn254_pairing_check(pairs)
    }
    fn blake2f(&self, rounds: u32, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], last: bool) {
        HostCrypto.blake2f(rounds, h, m, t, last)
    }
    fn kzg_point_evaluation(
        &self,
        commitment: &[u8; 48],
        z: &[u8; 32],
        y: &[u8; 32],
        proof: &[u8; 48],
    ) -> bool {
        HostCrypto.kzg_point_evaluation(commitment, z, y, proof)
    }
    fn bls12_g1_add(&self, p1: &[u8; 128], p2: &[u8; 128]) -> Option<[u8; 128]> {
        HostCrypto.bls12_g1_add(p1, p2)
    }
    fn bls12_g1_msm(&self, pairs: &[u8]) -> Option<[u8; 128]> {
        HostCrypto.bls12_g1_msm(pairs)
    }
    fn bls12_g2_add(&self, p1: &[u8; 256], p2: &[u8; 256]) -> Option<[u8; 256]> {
        HostCrypto.bls12_g2_add(p1, p2)
    }
    fn bls12_g2_msm(&self, pairs: &[u8]) -> Option<[u8; 256]> {
        HostCrypto.bls12_g2_msm(pairs)
    }
    fn bls12_pairing_check(&self, pairs: &[u8]) -> Option<bool> {
        HostCrypto.bls12_pairing_check(pairs)
    }
    fn bls12_map_fp_to_g1(&self, fp: &[u8; 64]) -> Option<[u8; 128]> {
        HostCrypto.bls12_map_fp_to_g1(fp)
    }
    fn bls12_map_fp2_to_g2(&self, fp2: &[u8; 128]) -> Option<[u8; 256]> {
        HostCrypto.bls12_map_fp2_to_g2(fp2)
    }
}

const VALUE: [u8; 40] = [0x0f; 40];
const OTHER: [u8; 40] = [0x0d; 40];

/// A plain trie of keys 0x10 and 0x20 under a root branch, each a leaf of 32 bytes or more
/// referenced by hash, holding the one-nibble path [0] (the odd leaf flag, byte 0x30): its
/// witness entries and root. `first_flag` is the first leaf's compact byte.
fn trie(first_flag: u8) -> (Vec<Vec<u8>>, B256) {
    let first = list(&[string(&[first_flag]), string(&VALUE)]);
    let second = list(&[string(&[0x30]), string(&OTHER)]);
    let root = branch(&[(1, reference(&first)), (2, reference(&second))], &[]);
    let hash = keccak(&root);
    (vec![root, first, second], hash)
}

/// The root after `writes` and the keccaks it took.
fn run(entries: &[Vec<u8>], root: &B256, writes: &[(&[u8], &[u8])]) -> (B256, usize) {
    let mut tries = Tries::new(index(entries, &[]), TrieKind::Plain);
    let crypto = Counting::default();
    let new_root = tries
        .root_after_writes(root, false, writes, &crypto)
        .expect("a root");
    (new_root, crypto.keccaks.get())
}

#[test]
fn an_equal_value_write_over_a_canonical_path_hashes_no_node() {
    let (entries, root) = trie(0x30);
    assert_eq!(run(&entries, &root, &[(&[0x10], &VALUE)]), (root, 0));
}

#[test]
fn a_changed_value_hashes_its_path() {
    let (entries, root) = trie(0x30);
    let changed = [0x0e; 40];
    let first = list(&[string(&[0x30]), string(&changed)]);
    let second = list(&[string(&[0x30]), string(&OTHER)]);
    let expected = branch(&[(1, reference(&first)), (2, reference(&second))], &[]);
    // The written leaf and the root.
    assert_eq!(
        run(&entries, &root, &[(&[0x10], &changed)]),
        (keccak(&expected), 2)
    );
}

#[test]
fn an_equal_value_write_over_a_lenient_leaf_hashes_its_canonical_encoding() {
    // A hex-prefix bit the spec ignores, set: the leaf re-encodes canonically, so its bytes and
    // the root's change although no value did, and both are hashed.
    let (entries, root) = trie(0x30 | 0x40);
    let (_, canonical_root) = trie(0x30);
    assert_ne!(root, canonical_root);
    assert_eq!(
        run(&entries, &root, &[(&[0x10], &VALUE)]),
        (canonical_root, 2)
    );
}
