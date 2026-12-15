//! Every cryptographic primitive the guest needs, behind one trait.
//!
//! The ZisK arm (`zisk`, cfg `all(target_os = "zkvm", target_vendor = "zisk")`) calls ziskos's
//! `zkvm_*` accelerators, declared by `zkvm-interface` and linked by `bin/zisk`. The host arm
//! (`host`, feature `host`) runs the same primitives on host-only test-oracle crates (see
//! `Cargo.toml`) and on code written from the execution spec where no such crate covers one.
//! Inputs are the precompiles' own encodings; gas, input lengths and the call-level checks
//! (ECRECOVER's `v`, the low-s rule for transactions) belong to the callers.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

use core::mem::MaybeUninit;

pub use primitives::{Address, B256};

#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod blake2b_round;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bls12_381_tower;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bls12_g1;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bls12_g2_msm;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bls12_pairing;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bls12_twist;
pub mod bls_encoding;
#[cfg(all(test, feature = "host"))]
mod difftest;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bn254_final_exp;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bn254_g1;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bn254_g2;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod bn254_pairing;
pub mod keccak_memo;
pub mod keccakf_cache;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod kzg;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod kzg_lines;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod modexp384;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod modexp_long;
pub mod ops;
pub mod parts;
pub mod profile;
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod secp256k1;

#[cfg(feature = "host")]
pub mod host;
#[cfg(feature = "host")]
pub use host::HostCrypto;

#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
pub mod zisk;
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
pub use zisk::ZiskCrypto;

/// A keccak-f[1600] sponge state, its 25 lanes: what [`Crypto::keccak256_keeping`] keeps after a
/// message's leading blocks and [`Crypto::keccak256_resumed`] resumes from.
pub type KeccakState = [u64; 25];

/// keccak256 of the empty string.
pub const KECCAK_EMPTY: B256 = B256([
    0xc5, 0xd2, 0x46, 0x01, 0x86, 0xf7, 0x23, 0x3c, 0x92, 0x7e, 0x7d, 0xb2, 0xdc, 0xc7, 0x03, 0xc0,
    0xe5, 0x00, 0xb6, 0x53, 0xca, 0x82, 0x27, 0x3b, 0x7b, 0xfa, 0xd8, 0x04, 0x5d, 0x85, 0xa4, 0x70,
]);

/// EIP-7823: MODEXP rejects a base, exponent or modulus longer than this. ziskos's modexp
/// relies on it too: its exponent hint holds at most 8,192 bits and its big division at most
/// 386 parameter words, which a 1,024-byte modulus squared just fits.
pub const MODEXP_MAX_LEN: usize = 1024;

pub const BN254_PAIR_LEN: usize = 192;
pub const BLS12_G1_MSM_PAIR_LEN: usize = 160;
pub const BLS12_G2_MSM_PAIR_LEN: usize = 288;
pub const BLS12_PAIR_LEN: usize = 384;

/// One method per primitive. `None` and `false` mean the input was rejected (not canonical,
/// not on the curve, not in the subgroup, a wrong length); every implementation rejects
/// exactly what the execution spec rejects, so callers map `None` to the precompile's failure.
pub trait Crypto {
    fn keccak256(&self, data: &[u8]) -> B256;

    /// `keccak256` for the KECCAK256 opcode, whose short inputs a block may hash again and
    /// again; the same as [`Crypto::keccak256`] unless an implementation memoizes them.
    fn keccak256_opcode(&self, data: &[u8]) -> B256 {
        self.keccak256(data)
    }

    /// `keccak256` of the concatenation of `parts`, each read where it lies: for an item too
    /// large to copy into one buffer, such as a transaction inside its trie leaf.
    fn keccak256_parts(&self, parts: &[&[u8]]) -> B256;

    /// `keccak256(data)`, writing into `kept[j]` the sponge state after `data`'s first `j + 1`
    /// whole 136-byte blocks, for every `j` below `kept.len()` and `data.len() / 136`; also returns
    /// how many states it wrote. The default writes none.
    fn keccak256_keeping(&self, data: &[u8], _kept: &mut [KeccakState]) -> (B256, usize) {
        (self.keccak256(data), 0)
    }

    /// [`Crypto::keccak256`] of a witness entry, written to `out` and returned. An entry is hashed
    /// once, so no memo is looked up or filled, and the hash is written where the caller keeps it
    /// (the entry's key) instead of being returned by value and copied there.
    fn keccak256_entry<'o>(&self, data: &[u8], out: &'o mut MaybeUninit<B256>) -> &'o mut B256 {
        out.write(self.keccak256(data))
    }

    /// [`Crypto::keccak256_keeping`] of a witness entry, its hash written to `out` as in
    /// [`Crypto::keccak256_entry`]: returns the written hash and how many states it wrote.
    fn keccak256_keeping_entry<'o>(
        &self,
        data: &[u8],
        kept: &mut [KeccakState],
        out: &'o mut MaybeUninit<B256>,
    ) -> (&'o mut B256, usize) {
        let (hash, count) = self.keccak256_keeping(data, kept);
        (out.write(hash), count)
    }

    /// `keccak256(data)`, where `kept` holds the states [`Crypto::keccak256_keeping`] wrote for
    /// `original`: resumed from the state after the leading whole blocks `data` and `original`
    /// share, which it compares itself, so a resume never rests on the caller's bookkeeping; hashed
    /// whole when they share none. The default always hashes whole.
    fn keccak256_resumed(&self, data: &[u8], _original: &[u8], _kept: &[KeccakState]) -> B256 {
        self.keccak256(data)
    }

    /// `keccak256(original[..136 * blocks] ‖ rest)`, where `kept` holds the states
    /// [`Crypto::keccak256_keeping`] wrote for `original`: a message whose first `blocks` whole
    /// blocks are `original`'s, resumed from the state they left (`kept[blocks - 1]`) with
    /// nothing compared, since the message's leading blocks are `original`'s by definition. The
    /// default hashes the two parts.
    fn keccak256_resumed_after(
        &self,
        original: &[u8],
        blocks: usize,
        rest: &[u8],
        _kept: &[KeccakState],
    ) -> B256 {
        let prefix = original
            .get(..blocks.saturating_mul(parts::KECCAK_RATE))
            .unwrap_or(original);
        self.keccak256_parts(&[prefix, rest])
    }

    fn sha256(&self, data: &[u8]) -> B256;

    /// `sha256` of the concatenation of `parts`, each read where it lies.
    fn sha256_parts(&self, parts: &[&[u8]]) -> B256;

    /// `sha256` of one 64-byte block, its bytes the little-endian bytes of `block`'s words: two
    /// merkle siblings side by side. The digest comes back the same way, so a parent can take
    /// its children's place. `constants` is [`parts::Sha256PairConstants::NEW`], read where
    /// the caller keeps it.
    fn sha256_pair(&self, block: &[u64; 8], _constants: &parts::Sha256PairConstants) -> [u64; 4] {
        let mut bytes = [0u8; 64];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(block) {
            *chunk = word.to_le_bytes();
        }
        let hash = self.sha256(&bytes);
        let mut digest = [0u64; 4];
        for (word, chunk) in digest.iter_mut().zip(hash.0.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*chunk);
        }
        digest
    }

    fn ripemd160(&self, data: &[u8]) -> [u8; 20];

    /// The address of the key that signed `msg` with `sig = r ‖ s` and y parity `recovery_id`
    /// (0 or 1), or `None` when `r` or `s` is outside `[1, n)`, `recovery_id > 1`, `r` is no
    /// curve x-coordinate, or the key is the point at infinity. A high `s` is accepted: the
    /// ECRECOVER precompile allows it and transactions check it themselves.
    fn secp256k1_recover(&self, msg: &B256, sig: &[u8; 64], recovery_id: u8) -> Option<Address>;

    /// P256VERIFY's verdict for `sig = r ‖ s` and the uncompressed key `x ‖ y`, with every
    /// range and curve check of the precompile.
    fn secp256r1_verify(&self, msg: &B256, sig: &[u8; 64], public_key: &[u8; 64]) -> bool;

    /// `base^exponent mod modulus` as `modulus.len()` big-endian bytes (all zero for a zero
    /// modulus) into `out`, which the caller allocates: on ZisK everything the call allocates
    /// is released when it returns, so its result cannot be allocated inside it. False, `out`
    /// unspecified, when an operand is longer than [`MODEXP_MAX_LEN`] or `out` is not
    /// `modulus.len()` bytes.
    fn modexp(&self, base: &[u8], exponent: &[u8], modulus: &[u8], out: &mut [u8]) -> bool;

    fn bn254_g1_add(&self, p1: &[u8; 64], p2: &[u8; 64]) -> Option<[u8; 64]>;

    /// The scalar is any 256-bit value, unreduced.
    fn bn254_g1_mul(&self, point: &[u8; 64], scalar: &[u8; 32]) -> Option<[u8; 64]>;

    /// `pairs` is a concatenation of [`BN254_PAIR_LEN`]-byte G1 ‖ G2 pairs (G2 coordinates
    /// imaginary part first); the empty input pairs to `true`.
    fn bn254_pairing_check(&self, pairs: &[u8]) -> Option<bool>;

    /// BLAKE2b's compression function F with a caller-chosen round count (EIP-152).
    fn blake2f(&self, rounds: u32, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], last: bool);

    /// Whether the KZG proof shows `p(z) = y` for the committed polynomial. Every parse
    /// failure (a non-canonical `z` or `y`, a commitment or proof that is no G1 point in the
    /// subgroup) is `false`, which the point-evaluation precompile treats like a failed proof.
    fn kzg_point_evaluation(
        &self,
        commitment: &[u8; 48],
        z: &[u8; 32],
        y: &[u8; 32],
        proof: &[u8; 48],
    ) -> bool;

    /// EIP-2537 encodings throughout: 64-byte field elements, 128-byte G1 and 256-byte G2.
    fn bls12_g1_add(&self, p1: &[u8; 128], p2: &[u8; 128]) -> Option<[u8; 128]>;

    /// `pairs` is a non-empty concatenation of [`BLS12_G1_MSM_PAIR_LEN`]-byte point ‖ scalar
    /// pairs.
    fn bls12_g1_msm(&self, pairs: &[u8]) -> Option<[u8; 128]>;

    fn bls12_g2_add(&self, p1: &[u8; 256], p2: &[u8; 256]) -> Option<[u8; 256]>;

    /// `pairs` is a non-empty concatenation of [`BLS12_G2_MSM_PAIR_LEN`]-byte pairs.
    fn bls12_g2_msm(&self, pairs: &[u8]) -> Option<[u8; 256]>;

    /// `pairs` is a non-empty concatenation of [`BLS12_PAIR_LEN`]-byte G1 ‖ G2 pairs.
    fn bls12_pairing_check(&self, pairs: &[u8]) -> Option<bool>;

    fn bls12_map_fp_to_g1(&self, fp: &[u8; 64]) -> Option<[u8; 128]>;

    fn bls12_map_fp2_to_g2(&self, fp2: &[u8; 128]) -> Option<[u8; 256]>;
}
