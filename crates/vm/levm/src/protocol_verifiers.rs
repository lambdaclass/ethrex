//! # EIP-8141 protocol verifiers
//!
//! The three claim-only verifiers a proof frame can target: `SECP256K1_VERIFIER`,
//! `P256_VERIFIER` and `LEANSPHINCS_VERIFIER`. They are addresses, not precompiles:
//! only a proof frame targeting one evaluates it, natively, and every message call
//! to one halts. Each takes `key (32 bytes) || msg (32 bytes) || proof` and holds
//! the claim when `proof` shows that the signer `key` names signed `msg`.

use ethrex_common::{
    Address,
    types::{
        FRAME_TX_LEANSPHINCS_VERIFIER, FRAME_TX_P256_VERIFIER, FRAME_TX_SECP256K1_VERIFIER,
        LEANSPHINCS_VERIFIER_GAS, P256_VERIFIER_GAS, SECP256K1_VERIFIER_GAS,
    },
};
use ethrex_crypto::Crypto;

/// secp256k1 group order `n`.
const SECP256K1_N: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];
/// secp256k1 `n / 2`.
const SECP256K1_N_HALF: [u8; 32] = [
    0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0x5d, 0x57, 0x6e, 0x73, 0x57, 0xa4, 0x50, 0x1d, 0xdf, 0xe9, 0x2f, 0x46, 0x68, 0x1b, 0x20, 0xa0,
];
/// P-256 (secp256r1) group order `n`.
const SECP256R1_N: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2, 0xfc, 0x63, 0x25, 0x51,
];
/// P-256 (secp256r1) `n / 2`.
const SECP256R1_N_HALF: [u8; 32] = [
    0x7f, 0xff, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xde, 0x73, 0x7d, 0x56, 0xd3, 0x8b, 0xcf, 0x42, 0x79, 0xdc, 0xe5, 0x61, 0x7e, 0x31, 0x92, 0xa8,
];

/// Length of a secp256k1 proof: `v (1 byte) || r (32 bytes) || s (32 bytes)`.
const SECP256K1_PROOF_LENGTH: usize = 65;
/// Length of a P-256 proof: `r || s || qx || qy`, 32 bytes each.
const P256_PROOF_LENGTH: usize = 128;
/// Length of a leanSPHINCS public key.
const LEANSPHINCS_PUBLIC_KEY_LENGTH: usize = 36;
/// Length of a leanSPHINCS signature.
const LEANSPHINCS_SIGNATURE_LENGTH: usize = 5646;
/// Length of a leanSPHINCS proof: the public key, then the signature.
const LEANSPHINCS_PROOF_LENGTH: usize =
    LEANSPHINCS_PUBLIC_KEY_LENGTH + LEANSPHINCS_SIGNATURE_LENGTH;
/// Length of the claim the input opens with: `key || msg`.
const CLAIM_LENGTH: usize = 64;

/// True when the big-endian 32-byte scalar is in `(0, upper)`.
fn scalar_below(scalar: &[u8], upper: &[u8; 32]) -> bool {
    scalar.iter().any(|&b| b != 0) && scalar < &upper[..]
}

/// True when the big-endian 32-byte scalar is in `(0, upper]`.
fn scalar_at_most(scalar: &[u8], upper: &[u8; 32]) -> bool {
    scalar.iter().any(|&b| b != 0) && scalar <= &upper[..]
}

/// Whether `key` is `address` left-padded to 32 bytes.
fn key_is_address(key: &[u8], address: &[u8]) -> bool {
    key.len() == 32
        && address.len() == 20
        && key.iter().take(12).all(|&b| b == 0)
        && key.get(12..) == Some(address)
}

/// The gas cost of the protocol verifier at `address`, or `None` when `address`
/// is not one.
pub fn protocol_verifier_gas(address: &Address) -> Option<u64> {
    if *address == FRAME_TX_SECP256K1_VERIFIER {
        Some(SECP256K1_VERIFIER_GAS)
    } else if *address == FRAME_TX_P256_VERIFIER {
        Some(P256_VERIFIER_GAS)
    } else if *address == FRAME_TX_LEANSPHINCS_VERIFIER {
        Some(LEANSPHINCS_VERIFIER_GAS)
    } else {
        None
    }
}

/// Evaluate the protocol verifier at `address` on `input`, `key || msg || proof`.
/// Returns whether the claim holds; an address that is not a protocol verifier
/// holds no claim.
pub fn verify_protocol_claim(address: &Address, input: &[u8], crypto: &dyn Crypto) -> bool {
    if *address == FRAME_TX_SECP256K1_VERIFIER {
        secp256k1_verifier(input, crypto)
    } else if *address == FRAME_TX_P256_VERIFIER {
        p256_verifier(input, crypto)
    } else if *address == FRAME_TX_LEANSPHINCS_VERIFIER {
        leansphincs_verifier(input, crypto)
    } else {
        false
    }
}

/// `SECP256K1_VERIFIER`: `key` is the signer's address left-padded to 32 bytes and
/// `proof` is `v || r || s`, with `v` the bare recovery id (0 or 1), `0 < r < n`
/// and `0 < s <= n / 2`, so each signature has one encoding.
#[expect(
    clippy::indexing_slicing,
    reason = "the input length is checked before each fixed-offset slice"
)]
fn secp256k1_verifier(input: &[u8], crypto: &dyn Crypto) -> bool {
    if input.len() != CLAIM_LENGTH + SECP256K1_PROOF_LENGTH {
        return false;
    }
    let (key, msg, v, r, s) = (
        &input[0..32],
        &input[32..64],
        input[64],
        &input[65..97],
        &input[97..129],
    );
    if v > 1 || !scalar_below(r, &SECP256K1_N) || !scalar_at_most(s, &SECP256K1_N_HALF) {
        return false;
    }
    let Ok(msg) = <[u8; 32]>::try_from(msg) else {
        return false;
    };
    let mut signature = [0u8; 64];
    signature[..32].copy_from_slice(r);
    signature[32..].copy_from_slice(s);
    let Ok(public_key_hash) = crypto.secp256k1_ecrecover(&signature, v, &msg) else {
        return false;
    };
    key_is_address(key, &public_key_hash[12..32])
}

/// `P256_VERIFIER`: `key` is `keccak256(qx || qy)[12:]` left-padded to 32 bytes
/// and `proof` is `r || s || qx || qy`, with `0 < r < n` and `0 < s <= n / 2`.
#[expect(
    clippy::indexing_slicing,
    reason = "the input length is checked before each fixed-offset slice"
)]
fn p256_verifier(input: &[u8], crypto: &dyn Crypto) -> bool {
    if input.len() != CLAIM_LENGTH + P256_PROOF_LENGTH {
        return false;
    }
    let (key, msg, r, s, public_key) = (
        &input[0..32],
        &input[32..64],
        &input[64..96],
        &input[96..128],
        &input[128..192],
    );
    // P256VERIFY accepts a high `s`, so the low-`s` rule that gives each signature
    // one encoding is checked here.
    if !scalar_below(r, &SECP256R1_N) || !scalar_at_most(s, &SECP256R1_N_HALF) {
        return false;
    }
    let public_key_hash = ethrex_crypto::keccak::keccak_hash(public_key);
    if !key_is_address(key, &public_key_hash[12..32]) {
        return false;
    }
    let (Ok(msg), Ok(public_key)) = (<[u8; 32]>::try_from(msg), <[u8; 64]>::try_from(public_key))
    else {
        return false;
    };
    let mut signature = [0u8; 64];
    signature[..32].copy_from_slice(r);
    signature[32..].copy_from_slice(s);
    crypto.secp256r1_verify(&msg, &signature, &public_key)
}

/// `LEANSPHINCS_VERIFIER`: `key` is `keccak256(pk)` and `proof` is
/// `pk (36 bytes) || signature (5646 bytes)`, where `pk` is the public key
/// `PK.seed || PK.root`. The signature signs the 36-byte message `msg || 0x00000000`.
/// Without the native verifier linked in, no claim holds.
#[expect(
    clippy::indexing_slicing,
    reason = "the input length is checked before each fixed-offset slice"
)]
fn leansphincs_verifier(input: &[u8], crypto: &dyn Crypto) -> bool {
    if input.len() != CLAIM_LENGTH + LEANSPHINCS_PROOF_LENGTH {
        return false;
    }
    let pk_end = CLAIM_LENGTH + LEANSPHINCS_PUBLIC_KEY_LENGTH;
    let (key, msg, pk, signature) = (
        &input[0..32],
        &input[32..CLAIM_LENGTH],
        &input[CLAIM_LENGTH..pk_end],
        &input[pk_end..],
    );
    if crypto.keccak256(pk) != key {
        return false;
    }
    let mut signed_msg = [0u8; 36];
    signed_msg[..32].copy_from_slice(msg);
    #[cfg(feature = "leansphincs")]
    {
        let Ok(pk) = <&[u8; LEANSPHINCS_PUBLIC_KEY_LENGTH]>::try_from(pk) else {
            return false;
        };
        ethrex_crypto::leansphincs::leansphincs_verify(pk, &signed_msg, signature)
    }
    #[cfg(not(feature = "leansphincs"))]
    {
        let _ = (signed_msg, signature);
        false
    }
}
