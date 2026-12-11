//! # EIP-8141 protocol verifiers
//!
//! The two claim-only verifiers a proof frame can target: `SECP256K1_VERIFIER` and
//! `LEANSPHINCS_VERIFIER`. They are addresses, not precompiles:
//! only a proof frame targeting one evaluates it, natively, and every message call
//! to one halts. Each takes `key (32 bytes) || msg (32 bytes) || proof` and holds
//! the claim when `proof` shows that the signer `key` names signed `msg`.

use ethrex_common::{
    Address,
    types::{
        FRAME_TX_LEANSPHINCS_VERIFIER, FRAME_TX_SECP256K1_VERIFIER, LEANSPHINCS_VERIFIER_GAS,
        SECP256K1_VERIFIER_GAS,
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

/// Length of a secp256k1 proof: `v (1 byte) || r (32 bytes) || s (32 bytes)`.
const SECP256K1_PROOF_LENGTH: usize = 65;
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

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{FRAME_TX_PROTOCOL_VERIFIERS, is_protocol_verifier};
    use ethrex_crypto::NativeCrypto;

    #[test]
    fn only_the_secp256k1_and_leansphincs_verifiers_are_protocol_verifiers() {
        assert_eq!(
            FRAME_TX_PROTOCOL_VERIFIERS,
            [
                Address::from_low_u64_be(0x81a1),
                Address::from_low_u64_be(0x81a3)
            ]
        );
        assert_eq!(
            protocol_verifier_gas(&FRAME_TX_SECP256K1_VERIFIER),
            Some(SECP256K1_VERIFIER_GAS)
        );
        assert_eq!(
            protocol_verifier_gas(&FRAME_TX_LEANSPHINCS_VERIFIER),
            Some(LEANSPHINCS_VERIFIER_GAS)
        );
    }

    #[test]
    fn the_address_between_the_protocol_verifiers_is_an_ordinary_address() {
        let address = Address::from_low_u64_be(0x81a2);
        assert!(!is_protocol_verifier(&address));
        assert_eq!(protocol_verifier_gas(&address), None);
        // No input holds a claim there, whatever its length.
        for length in [
            0,
            CLAIM_LENGTH,
            CLAIM_LENGTH + SECP256K1_PROOF_LENGTH,
            192,
            CLAIM_LENGTH + LEANSPHINCS_PROOF_LENGTH,
        ] {
            assert!(!verify_protocol_claim(
                &address,
                &vec![0x01; length],
                &NativeCrypto
            ));
        }
    }

    /// The leanSPHINCS verifier input `key || msg || pk || signature`, with
    /// `key = keccak256(pk)` so that the claim reaches the signature check.
    #[cfg(feature = "leansphincs")]
    fn leansphincs_input(
        pk: &[u8; LEANSPHINCS_PUBLIC_KEY_LENGTH],
        signature: &[u8; LEANSPHINCS_SIGNATURE_LENGTH],
    ) -> Vec<u8> {
        let mut input = ethrex_crypto::keccak::keccak_hash(pk).to_vec();
        input.extend_from_slice(&[0x33; 32]);
        input.extend_from_slice(pk);
        input.extend_from_slice(signature);
        input
    }

    /// Every byte string of the right lengths decodes as a public key and a
    /// signature, so all-zero and all-0xff ones reach the signature check, which
    /// must reject them rather than fail.
    #[cfg(feature = "leansphincs")]
    #[test]
    fn leansphincs_verifier_rejects_degenerate_proofs() {
        let pk: [u8; LEANSPHINCS_PUBLIC_KEY_LENGTH] = core::array::from_fn(|i| i.to_le_bytes()[0]);
        let signature: [u8; LEANSPHINCS_SIGNATURE_LENGTH] =
            core::array::from_fn(|i| i.to_le_bytes()[0]);
        let cases = [
            ("zero signature", pk, [0x00; LEANSPHINCS_SIGNATURE_LENGTH]),
            ("max signature", pk, [0xff; LEANSPHINCS_SIGNATURE_LENGTH]),
            (
                "zero public key",
                [0x00; LEANSPHINCS_PUBLIC_KEY_LENGTH],
                signature,
            ),
            (
                "max public key",
                [0xff; LEANSPHINCS_PUBLIC_KEY_LENGTH],
                signature,
            ),
        ];
        for (name, pk, signature) in cases {
            let input = leansphincs_input(&pk, &signature);
            assert_eq!(input.len(), CLAIM_LENGTH + LEANSPHINCS_PROOF_LENGTH);
            assert!(
                !verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &input, &NativeCrypto),
                "{name}"
            );
        }
    }
}
