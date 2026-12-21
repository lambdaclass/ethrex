//! # EIP-8141 protocol verifiers
//!
//! The two claim-only verifiers a proof frame can target: `SECP256K1_VERIFIER` and
//! `LEANSPHINCS_VERIFIER`. They are addresses, not precompiles:
//! only a proof frame targeting one evaluates it, natively, and every message call
//! to one halts. Each takes the resolved claim, `k || m || key || msg`, followed by
//! the proof, and holds the claim when `proof` shows that the signer `key` names
//! signed `msg`. Each accepts exactly one claim header and one input length.

use ethrex_common::{
    Address,
    types::{
        FRAME_TX_LEANSPHINCS_VERIFIER, FRAME_TX_SECP256K1_VERIFIER, LEANSPHINCS_VERIFIER_GAS,
        SECP256K1_VERIFIER_GAS,
    },
};
use ethrex_crypto::Crypto;

use crate::errors::VMError;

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

/// The claim header `SECP256K1_VERIFIER` accepts: a 32-byte key (the signer's
/// address, left-padded) and a 32-byte message.
const SECP256K1_CLAIM_HEADER: [u8; 2] = [32, 32];
/// Length of a secp256k1 proof: `v (1 byte) || r (32 bytes) || s (32 bytes)`.
const SECP256K1_PROOF_LENGTH: usize = 65;
/// Length of the whole `SECP256K1_VERIFIER` input: `2 + 32 + 32 + 65`.
pub const SECP256K1_VERIFIER_INPUT_LENGTH: usize = 2 + 32 + 32 + SECP256K1_PROOF_LENGTH;
/// Length of a leanSPHINCS public key, `PK.seed (20 bytes) || PK.root (20 bytes)`.
const LEANSPHINCS_PUBLIC_KEY_LENGTH: usize = 40;
/// Length of the message a leanSPHINCS signature signs.
const LEANSPHINCS_MESSAGE_LENGTH: usize = 40;
/// Length of a leanSPHINCS signature.
const LEANSPHINCS_SIGNATURE_LENGTH: usize = 6772;
/// The claim header `LEANSPHINCS_VERIFIER` accepts: the 40-byte public key as
/// `key` and a 40-byte message.
const LEANSPHINCS_CLAIM_HEADER: [u8; 2] = [40, 40];
/// Where the message starts in a `LEANSPHINCS_VERIFIER` input.
const LEANSPHINCS_MESSAGE_START: usize = 2 + LEANSPHINCS_PUBLIC_KEY_LENGTH;
/// Where the signature starts in a `LEANSPHINCS_VERIFIER` input.
const LEANSPHINCS_SIGNATURE_START: usize = LEANSPHINCS_MESSAGE_START + LEANSPHINCS_MESSAGE_LENGTH;
/// Length of the whole `LEANSPHINCS_VERIFIER` input: `2 + 40 + 40 + 6772`.
pub const LEANSPHINCS_VERIFIER_INPUT_LENGTH: usize =
    2 + LEANSPHINCS_PUBLIC_KEY_LENGTH + LEANSPHINCS_MESSAGE_LENGTH + LEANSPHINCS_SIGNATURE_LENGTH;

// The wire sizes above are consensus constants, and must match the verifier
// library linked in for them.
#[cfg(feature = "leansphincs")]
const _: () = {
    assert!(
        LEANSPHINCS_PUBLIC_KEY_LENGTH == ethrex_crypto::leansphincs::LEANSPHINCS_PUBLIC_KEY_SIZE
    );
    assert!(LEANSPHINCS_MESSAGE_LENGTH == ethrex_crypto::leansphincs::LEANSPHINCS_MESSAGE_SIZE);
    assert!(LEANSPHINCS_SIGNATURE_LENGTH == ethrex_crypto::leansphincs::LEANSPHINCS_SIGNATURE_SIZE);
};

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

/// Evaluate the protocol verifier at `address` on `input`, the resolved claim
/// followed by the proof. Returns whether the claim holds; an address that is not
/// a protocol verifier holds no claim.
///
/// Fails instead of answering when `input` is a well-formed leanSPHINCS claim and
/// proof and this build does not link the leanSPHINCS verifier: such a build
/// cannot tell a valid proof from an invalid one, and must not reject a valid one.
pub fn verify_protocol_claim(
    address: &Address,
    input: &[u8],
    crypto: &dyn Crypto,
) -> Result<bool, VMError> {
    if *address == FRAME_TX_SECP256K1_VERIFIER {
        Ok(secp256k1_verifier(input, crypto))
    } else if *address == FRAME_TX_LEANSPHINCS_VERIFIER {
        leansphincs_verifier(input)
    } else {
        Ok(false)
    }
}

/// `SECP256K1_VERIFIER`: the input is `0x2020 || key || msg || v || r || s`, 131
/// bytes. `key` is the signer's address left-padded to 32 bytes, `v` the bare
/// recovery id (0 or 1), `0 < r < n` and `0 < s <= n / 2`, so each signature has
/// one encoding.
fn secp256k1_verifier(input: &[u8], crypto: &dyn Crypto) -> bool {
    if input.len() != SECP256K1_VERIFIER_INPUT_LENGTH
        || input.get(..2) != Some(&SECP256K1_CLAIM_HEADER[..])
    {
        return false;
    }
    let (Some(key), Some(msg), Some(&v), Some(r), Some(s)) = (
        input.get(2..34),
        input.get(34..66),
        input.get(66),
        input.get(67..99),
        input.get(99..131),
    ) else {
        return false;
    };
    if v > 1 || !scalar_below(r, &SECP256K1_N) || !scalar_at_most(s, &SECP256K1_N_HALF) {
        return false;
    }
    let Ok(msg) = <[u8; 32]>::try_from(msg) else {
        return false;
    };
    let mut signature = [0u8; 64];
    let (r_half, s_half) = signature.split_at_mut(32);
    r_half.copy_from_slice(r);
    s_half.copy_from_slice(s);
    let Ok(public_key_hash) = crypto.secp256k1_ecrecover(&signature, v, &msg) else {
        return false;
    };
    public_key_hash
        .get(12..32)
        .is_some_and(|address| key_is_address(key, address))
}

/// `LEANSPHINCS_VERIFIER`: the input is `0x2828 || pk || msg || signature`, 6854
/// bytes, where `pk` is the 40-byte public key `PK.seed || PK.root` and the
/// signature signs the 40-byte `msg` unchanged. An input of another header or
/// length holds no claim; a well-formed one fails a build without the native
/// verifier linked in.
fn leansphincs_verifier(input: &[u8]) -> Result<bool, VMError> {
    if input.len() != LEANSPHINCS_VERIFIER_INPUT_LENGTH
        || input.get(..2) != Some(&LEANSPHINCS_CLAIM_HEADER[..])
    {
        return Ok(false);
    }
    let (Some(pk), Some(msg), Some(signature)) = (
        input.get(2..LEANSPHINCS_MESSAGE_START),
        input.get(LEANSPHINCS_MESSAGE_START..LEANSPHINCS_SIGNATURE_START),
        input.get(LEANSPHINCS_SIGNATURE_START..),
    ) else {
        return Ok(false);
    };
    #[cfg(feature = "leansphincs")]
    {
        let (Ok(pk), Ok(msg)) = (
            <&[u8; LEANSPHINCS_PUBLIC_KEY_LENGTH]>::try_from(pk),
            <&[u8; LEANSPHINCS_MESSAGE_LENGTH]>::try_from(msg),
        ) else {
            return Ok(false);
        };
        Ok(ethrex_crypto::leansphincs::leansphincs_verify(
            pk, msg, signature,
        ))
    }
    #[cfg(not(feature = "leansphincs"))]
    {
        let _ = (pk, msg, signature);
        Err(VMError::from(crate::errors::InternalError::Custom(
            "this build cannot verify leanSPHINCS proofs: the leansphincs feature is off"
                .to_string(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{
        FRAME_TX_PROTOCOL_VERIFIERS, FrameTransaction, Transaction, is_protocol_verifier,
    };
    use ethrex_crypto::NativeCrypto;

    /// Known-answer claims and signatures for the two protocol verifiers, taken from
    /// the mixed signature vector proposed in EIPs#12932 (`mixed-signatures`): a
    /// transaction with a secp256k1 proof frame and a leanSPHINCS proof frame, both
    /// with a zero message, and the claims they prove, each message resolved to the
    /// signature hash its proof signs. That hash follows the signature hash rule the
    /// proofs were made under, which elided a proof to `[claim, len(proof)]`, so it is
    /// not this transaction's signature hash today and the transaction's own claims
    /// do not hold. The verifiers are checked on the given claims and the proofs
    /// alone: a verifier checks a claim against its proof, whatever rule gave the
    /// claim its message.
    const MIXED_SIGNATURES: &str =
        include_str!("../../../common/types/testdata/eip8141_mixed_signatures.json");

    fn hex_bytes(hex: &str) -> Vec<u8> {
        let hex = hex.strip_prefix("0x").unwrap();
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The hex strings of `field` of the mixed signature vector, in order: one for
    /// a string field, every element for an array.
    fn vector_field(field: &str) -> Vec<Vec<u8>> {
        let value = MIXED_SIGNATURES
            .split(&format!("\"{field}\": "))
            .nth(1)
            .unwrap();
        let value = if value.starts_with('[') {
            value.split(']').next().unwrap()
        } else {
            value.split(',').next().unwrap()
        };
        value
            .split('"')
            .filter(|item| item.starts_with("0x"))
            .map(hex_bytes)
            .collect()
    }

    /// The mixed signature vector's transaction: the secp256k1 proof frame first,
    /// the leanSPHINCS one second.
    fn mixed_signatures() -> FrameTransaction {
        let raw = vector_field("rawTransaction").remove(0);
        match Transaction::decode_canonical(&raw).unwrap() {
            Transaction::FrameTransaction(tx) => tx,
            _ => unreachable!("not a frame transaction"),
        }
    }

    /// The input the verifier of proof frame `index` receives: its resolved claim,
    /// then its proof.
    fn verifier_input(tx: &FrameTransaction, index: usize) -> Vec<u8> {
        let claim = vector_field("resolvedClaims").remove(index);
        let parts = tx.frames.get(index).unwrap().proof_parts().unwrap();
        // The claim's lengths and key are the frame's; only its message is resolved.
        assert_eq!(claim.get(..2), parts.claim.get(..2));
        assert!(claim.get(2..).unwrap().starts_with(parts.key));
        [claim.as_slice(), parts.proof].concat()
    }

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
            Some(3_000)
        );
        assert_eq!(
            protocol_verifier_gas(&FRAME_TX_LEANSPHINCS_VERIFIER),
            Some(23_500)
        );
        assert_eq!(SECP256K1_VERIFIER_INPUT_LENGTH, 131);
        assert_eq!(LEANSPHINCS_VERIFIER_INPUT_LENGTH, 6854);
    }

    #[test]
    fn the_address_between_the_protocol_verifiers_is_an_ordinary_address() {
        let address = Address::from_low_u64_be(0x81a2);
        assert!(!is_protocol_verifier(&address));
        assert_eq!(protocol_verifier_gas(&address), None);
        // No input holds a claim there, whatever its length.
        for length in [
            0,
            66,
            SECP256K1_VERIFIER_INPUT_LENGTH,
            192,
            LEANSPHINCS_VERIFIER_INPUT_LENGTH,
        ] {
            assert_eq!(
                verify_protocol_claim(&address, &vec![0x01; length], &NativeCrypto),
                Ok(false)
            );
        }
    }

    #[test]
    fn secp256k1_verifier_accepts_the_mixed_vector_and_nothing_near_it() {
        let tx = mixed_signatures();
        assert_eq!(tx.frames[0].target, Some(FRAME_TX_SECP256K1_VERIFIER));
        let input = verifier_input(&tx, 0);
        assert_eq!(input.len(), SECP256K1_VERIFIER_INPUT_LENGTH);
        assert_eq!(
            verify_protocol_claim(&FRAME_TX_SECP256K1_VERIFIER, &input, &NativeCrypto),
            Ok(true)
        );
        // Any other header, length, recovery id or message fails.
        for (at, value) in [(0, 33u8), (1, 40), (66, 27), (66, 2), (40, 0x55)] {
            let mut mutated = input.clone();
            mutated[at] = value;
            assert_eq!(
                verify_protocol_claim(&FRAME_TX_SECP256K1_VERIFIER, &mutated, &NativeCrypto),
                Ok(false),
                "byte {at} = {value}"
            );
        }
        assert_eq!(
            verify_protocol_claim(
                &FRAME_TX_SECP256K1_VERIFIER,
                &[&input[..], &[0]].concat(),
                &NativeCrypto
            ),
            Ok(false)
        );
        // High s is not canonical.
        let mut high_s = input.clone();
        high_s[99..131].copy_from_slice(&SECP256K1_N);
        assert_eq!(
            verify_protocol_claim(&FRAME_TX_SECP256K1_VERIFIER, &high_s, &NativeCrypto),
            Ok(false)
        );
        // The leanSPHINCS verifier does not take a secp256k1 claim.
        assert_eq!(
            verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &input, &NativeCrypto),
            Ok(false)
        );
    }

    #[test]
    fn leansphincs_verifier_takes_the_unpadded_40_byte_message() {
        let tx = mixed_signatures();
        assert_eq!(tx.frames[1].target, Some(FRAME_TX_LEANSPHINCS_VERIFIER));
        let input = verifier_input(&tx, 1);
        assert_eq!(input.len(), LEANSPHINCS_VERIFIER_INPUT_LENGTH);
        assert_eq!(input[..2], LEANSPHINCS_CLAIM_HEADER);
        // The frame's zero message stands for the 40-byte signature hash, which the
        // proof signs as it is, not padded: the 40 bytes after the key are that hash
        // and are all the message there is. The secp256k1 claim's 32-byte message is
        // the same hash cut to 32 bytes.
        let lean_frame = tx.frames.get(1).unwrap();
        assert_eq!(lean_frame.proof_parts().unwrap().msg, [0u8; 40].as_slice());
        let secp_claim = vector_field("resolvedClaims").remove(0);
        assert_eq!(secp_claim.len(), 66);
        assert_eq!(input.get(42..74), secp_claim.get(34..66));
        let holds = verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &input, &NativeCrypto);
        // The default build links the verifier, and the claim holds. A build
        // without it fails rather than call the valid proof invalid.
        #[cfg(feature = "leansphincs")]
        assert_eq!(holds, Ok(true));
        #[cfg(not(feature = "leansphincs"))]
        assert!(
            matches!(&holds, Err(VMError::Internal(_))),
            "a build without the verifier answered {holds:?}"
        );
        // Every header but `0x2828` and every other length fails.
        for header in [[40u8, 32], [32, 40], [36, 32], [40, 41]] {
            let mut mutated = input.clone();
            mutated[..2].copy_from_slice(&header);
            assert_eq!(
                verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &mutated, &NativeCrypto),
                Ok(false)
            );
        }
        assert_eq!(
            verify_protocol_claim(
                &FRAME_TX_LEANSPHINCS_VERIFIER,
                &input[..input.len() - 1],
                &NativeCrypto
            ),
            Ok(false)
        );
    }

    /// Every byte string of the right lengths decodes as a public key and a
    /// signature, so all-zero and all-0xff ones reach the signature check, which
    /// must reject them rather than fail. So must a one-bit change to the message
    /// or the signature of a valid input.
    #[cfg(feature = "leansphincs")]
    #[test]
    fn leansphincs_verifier_rejects_degenerate_and_mutated_proofs() {
        let tx = mixed_signatures();
        let input = verifier_input(&tx, 1);
        assert_eq!(
            verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &input, &NativeCrypto),
            Ok(true)
        );
        for at in [2, 41, 42, 81, 82, input.len() / 2, input.len() - 1] {
            let mut mutated = input.clone();
            mutated[at] ^= 1;
            assert_eq!(
                verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &mutated, &NativeCrypto),
                Ok(false),
                "bit flip at {at}"
            );
        }
        for fill in [0x00u8, 0xff] {
            let mut degenerate = input.clone();
            degenerate[82..].fill(fill);
            assert_eq!(
                verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &degenerate, &NativeCrypto),
                Ok(false)
            );
            let mut degenerate = input.clone();
            degenerate[2..42].fill(fill);
            assert_eq!(
                verify_protocol_claim(&FRAME_TX_LEANSPHINCS_VERIFIER, &degenerate, &NativeCrypto),
                Ok(false)
            );
        }
    }
}
