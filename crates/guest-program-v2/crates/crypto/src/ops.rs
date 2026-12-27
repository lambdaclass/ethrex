//! The `crypto-test` call format: one primitive call per input, decoded by the same code in
//! the host emitter (`examples/emit-vectors.rs`) and in the ZisK guest, so the guest's output
//! can be compared byte for byte with the host arm's.
//!
//! Input: an op byte, then the primitive's arguments. Output: a status byte, then the result.
//! ZisK publishes at most [`OUTPUT_MAX`] bytes, so a result that does not fit after the status
//! byte (G2 points, long MODEXP moduli) is replaced by its length (u32 little-endian) and its
//! sha256, and the status gets [`DIGESTED`]. Keccak runs twice and returns both hashes, so the
//! second call exercises the repeat cache's hit path.

use alloc::vec::Vec;

use crate::{B256, Crypto};

pub const OUTPUT_MAX: usize = 256;

pub const REJECTED: u8 = 0;
pub const OK: u8 = 1;
/// An unknown op or arguments of the wrong length: the vector itself is broken.
pub const MALFORMED: u8 = 2;
pub const DIGESTED: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    /// data → keccak256(data) ‖ keccak256(data)
    Keccak256 = 1,
    /// data → sha256(data)
    Sha256 = 2,
    /// data → ripemd160(data)
    Ripemd160 = 3,
    /// msg (32) ‖ r ‖ s (64) ‖ recovery id (1) → address
    Secp256k1Recover = 4,
    /// msg (32) ‖ r ‖ s (64) ‖ x ‖ y (64) → 0 or 1
    Secp256r1Verify = 5,
    /// base length ‖ exponent length ‖ modulus length (u32 big-endian each) ‖ the three
    /// operands → base^exponent mod modulus
    Modexp = 6,
    /// p1 (64) ‖ p2 (64) → p1 + p2
    Bn254Add = 7,
    /// point (64) ‖ scalar (32) → scalar × point
    Bn254Mul = 8,
    /// pairs → 0 or 1
    Bn254Pairing = 9,
    /// EIP-152's 213 bytes: rounds (u32 big-endian) ‖ h ‖ m ‖ t ‖ final flag (0 or 1) → h
    Blake2f = 10,
    /// commitment (48) ‖ z (32) ‖ y (32) ‖ proof (48) → 0 or 1
    KzgPointEvaluation = 11,
    /// p1 (128) ‖ p2 (128) → p1 + p2
    Bls12G1Add = 12,
    /// pairs → G1 point
    Bls12G1Msm = 13,
    /// p1 (256) ‖ p2 (256) → p1 + p2
    Bls12G2Add = 14,
    /// pairs → G2 point
    Bls12G2Msm = 15,
    /// pairs → 0 or 1
    Bls12Pairing = 16,
    /// field element (64) → G1 point
    Bls12MapFpToG1 = 17,
    /// field element (128) → G2 point
    Bls12MapFp2ToG2 = 18,
    /// parts in the layout of [`encode_parts`] → keccak256 of their concatenation
    Keccak256Parts = 19,
    /// parts in the layout of [`encode_parts`] → sha256 of their concatenation
    Sha256Parts = 20,
}

impl Op {
    pub const ALL: [Op; 20] = [
        Op::Keccak256,
        Op::Sha256,
        Op::Ripemd160,
        Op::Secp256k1Recover,
        Op::Secp256r1Verify,
        Op::Modexp,
        Op::Bn254Add,
        Op::Bn254Mul,
        Op::Bn254Pairing,
        Op::Blake2f,
        Op::KzgPointEvaluation,
        Op::Bls12G1Add,
        Op::Bls12G1Msm,
        Op::Bls12G2Add,
        Op::Bls12G2Msm,
        Op::Bls12Pairing,
        Op::Bls12MapFpToG1,
        Op::Bls12MapFp2ToG2,
        Op::Keccak256Parts,
        Op::Sha256Parts,
    ];

    pub fn from_byte(byte: u8) -> Option<Op> {
        Op::ALL.into_iter().find(|op| *op as u8 == byte)
    }

    pub fn name(self) -> &'static str {
        match self {
            Op::Keccak256 => "keccak256",
            Op::Sha256 => "sha256",
            Op::Ripemd160 => "ripemd160",
            Op::Secp256k1Recover => "secp256k1_recover",
            Op::Secp256r1Verify => "secp256r1_verify",
            Op::Modexp => "modexp",
            Op::Bn254Add => "bn254_add",
            Op::Bn254Mul => "bn254_mul",
            Op::Bn254Pairing => "bn254_pairing",
            Op::Blake2f => "blake2f",
            Op::KzgPointEvaluation => "kzg_point_evaluation",
            Op::Bls12G1Add => "bls12_g1add",
            Op::Bls12G1Msm => "bls12_g1msm",
            Op::Bls12G2Add => "bls12_g2add",
            Op::Bls12G2Msm => "bls12_g2msm",
            Op::Bls12Pairing => "bls12_pairing",
            Op::Bls12MapFpToG1 => "bls12_map_fp_to_g1",
            Op::Bls12MapFp2ToG2 => "bls12_map_fp2_to_g2",
            Op::Keccak256Parts => "keccak256_parts",
            Op::Sha256Parts => "sha256_parts",
        }
    }
}

/// `op ‖ arguments`, the input [`run`] decodes.
pub fn encode(op: Op, arguments: &[u8]) -> Vec<u8> {
    let mut input = Vec::with_capacity(1 + arguments.len());
    input.push(op as u8);
    input.extend_from_slice(arguments);
    input
}

/// Runs the call `input` encodes and returns the status byte and the result.
pub fn run<C: Crypto>(crypto: &C, input: &[u8]) -> Vec<u8> {
    match execute(crypto, input) {
        Outcome::Malformed => alloc::vec![MALFORMED],
        Outcome::Rejected => alloc::vec![REJECTED],
        Outcome::Result(result) if result.len() < OUTPUT_MAX => {
            let mut output = Vec::with_capacity(1 + result.len());
            output.push(OK);
            output.extend_from_slice(&result);
            output
        }
        Outcome::Result(result) => {
            let mut output = Vec::with_capacity(37);
            output.push(OK | DIGESTED);
            output.extend_from_slice(
                &u32::try_from(result.len())
                    .unwrap_or(u32::MAX)
                    .to_le_bytes(),
            );
            output.extend_from_slice(&crypto.sha256(&result).0);
            output
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Malformed,
    Rejected,
    Result(Vec<u8>),
}

impl From<Option<Vec<u8>>> for Outcome {
    fn from(result: Option<Vec<u8>>) -> Self {
        result.map_or(Outcome::Rejected, Outcome::Result)
    }
}

/// The call `input` encodes and its whole result, before [`run`] fits it into the output.
pub fn execute<C: Crypto>(crypto: &C, input: &[u8]) -> Outcome {
    let Some((&op_byte, arguments)) = input.split_first() else {
        return Outcome::Malformed;
    };
    match Op::from_byte(op_byte) {
        Some(op) => call(crypto, op, arguments),
        None => Outcome::Malformed,
    }
}

fn array<const N: usize>(bytes: &[u8]) -> Option<&[u8; N]> {
    bytes.try_into().ok()
}

fn call<C: Crypto>(crypto: &C, op: Op, arguments: &[u8]) -> Outcome {
    let verdict = |ok: bool| Outcome::Result(alloc::vec![u8::from(ok)]);
    match op {
        Op::Keccak256 => {
            let first = crypto.keccak256(arguments);
            let second = crypto.keccak256(arguments);
            Outcome::Result([first.0, second.0].concat())
        }
        Op::Sha256 => Outcome::Result(crypto.sha256(arguments).0.to_vec()),
        Op::Ripemd160 => Outcome::Result(crypto.ripemd160(arguments).to_vec()),
        Op::Secp256k1Recover => {
            let Some(fixed) = array::<97>(arguments) else {
                return Outcome::Malformed;
            };
            let (msg, rest) = fixed.split_at(32);
            let (sig, recovery_id) = rest.split_at(64);
            let (Some(msg), Some(sig), &[recovery_id]) =
                (B256::from_slice(msg), array::<64>(sig), recovery_id)
            else {
                return Outcome::Malformed;
            };
            let recovered = crypto.secp256k1_recover(&msg, sig, recovery_id);
            recovered.map(|address| address.0.to_vec()).into()
        }
        Op::Secp256r1Verify => {
            let Some(fixed) = array::<160>(arguments) else {
                return Outcome::Malformed;
            };
            let (msg, rest) = fixed.split_at(32);
            let (sig, key) = rest.split_at(64);
            match (B256::from_slice(msg), array::<64>(sig), array::<64>(key)) {
                (Some(msg), Some(sig), Some(key)) => {
                    verdict(crypto.secp256r1_verify(&msg, sig, key))
                }
                _ => Outcome::Malformed,
            }
        }
        Op::Modexp => {
            let Some((base, exponent, modulus)) = modexp_operands(arguments) else {
                return Outcome::Malformed;
            };
            let mut out = alloc::vec![0; modulus.len()];
            crypto
                .modexp(base, exponent, modulus, &mut out)
                .then_some(out)
                .into()
        }
        Op::Bn254Add => match array::<128>(arguments).map(|a| a.split_at(64)) {
            Some((p1, p2)) => match (array::<64>(p1), array::<64>(p2)) {
                (Some(p1), Some(p2)) => crypto.bn254_g1_add(p1, p2).map(|p| p.to_vec()).into(),
                _ => Outcome::Malformed,
            },
            None => Outcome::Malformed,
        },
        Op::Bn254Mul => match array::<96>(arguments).map(|a| a.split_at(64)) {
            Some((point, scalar)) => match (array::<64>(point), array::<32>(scalar)) {
                (Some(point), Some(scalar)) => crypto
                    .bn254_g1_mul(point, scalar)
                    .map(|p| p.to_vec())
                    .into(),
                _ => Outcome::Malformed,
            },
            None => Outcome::Malformed,
        },
        Op::Bn254Pairing => crypto
            .bn254_pairing_check(arguments)
            .map_or(Outcome::Rejected, verdict),
        Op::Blake2f => blake2f(crypto, arguments),
        Op::KzgPointEvaluation => {
            let Some(fixed) = array::<160>(arguments) else {
                return Outcome::Malformed;
            };
            let (commitment, rest) = fixed.split_at(48);
            let (z, rest) = rest.split_at(32);
            let (y, proof) = rest.split_at(32);
            match (
                array::<48>(commitment),
                array::<32>(z),
                array::<32>(y),
                array::<48>(proof),
            ) {
                (Some(commitment), Some(z), Some(y), Some(proof)) => {
                    verdict(crypto.kzg_point_evaluation(commitment, z, y, proof))
                }
                _ => Outcome::Malformed,
            }
        }
        Op::Bls12G1Add => match array::<256>(arguments).map(|a| a.split_at(128)) {
            Some((p1, p2)) => match (array::<128>(p1), array::<128>(p2)) {
                (Some(p1), Some(p2)) => crypto.bls12_g1_add(p1, p2).map(|p| p.to_vec()).into(),
                _ => Outcome::Malformed,
            },
            None => Outcome::Malformed,
        },
        Op::Bls12G1Msm => crypto.bls12_g1_msm(arguments).map(|p| p.to_vec()).into(),
        Op::Bls12G2Add => match array::<512>(arguments).map(|a| a.split_at(256)) {
            Some((p1, p2)) => match (array::<256>(p1), array::<256>(p2)) {
                (Some(p1), Some(p2)) => crypto.bls12_g2_add(p1, p2).map(|p| p.to_vec()).into(),
                _ => Outcome::Malformed,
            },
            None => Outcome::Malformed,
        },
        Op::Bls12G2Msm => crypto.bls12_g2_msm(arguments).map(|p| p.to_vec()).into(),
        Op::Bls12Pairing => crypto
            .bls12_pairing_check(arguments)
            .map_or(Outcome::Rejected, verdict),
        Op::Bls12MapFpToG1 => match array::<64>(arguments) {
            Some(fp) => crypto.bls12_map_fp_to_g1(fp).map(|p| p.to_vec()).into(),
            None => Outcome::Malformed,
        },
        Op::Bls12MapFp2ToG2 => match array::<128>(arguments) {
            Some(fp2) => crypto.bls12_map_fp2_to_g2(fp2).map(|p| p.to_vec()).into(),
            None => Outcome::Malformed,
        },
        Op::Keccak256Parts => match split_parts(arguments) {
            Some(parts) => Outcome::Result(crypto.keccak256_parts(&parts).0.to_vec()),
            None => Outcome::Malformed,
        },
        Op::Sha256Parts => match split_parts(arguments) {
            Some(parts) => Outcome::Result(crypto.sha256_parts(&parts).0.to_vec()),
            None => Outcome::Malformed,
        },
    }
}

/// Zero bytes after the op byte of a `*Parts` call, so its first part's length is 8-aligned.
const PARTS_HEADER: usize = 7;

/// The parts of a `*Parts` call ([`encode_parts`]), whose layout must fill `arguments`
/// exactly.
fn split_parts(arguments: &[u8]) -> Option<Vec<&[u8]>> {
    let (header, mut arguments) = arguments.split_at_checked(PARTS_HEADER)?;
    if header.iter().any(|byte| *byte != 0) {
        return None;
    }
    let mut parts = Vec::new();
    while !arguments.is_empty() {
        let (length, rest) = arguments.split_first_chunk::<4>()?;
        let (&pad, rest) = rest.split_first()?;
        if pad > 7 {
            return None;
        }
        let (_, rest) = rest.split_at_checked(usize::from(pad))?;
        let (part, rest) =
            rest.split_at_checked(usize::try_from(u32::from_be_bytes(*length)).ok()?)?;
        parts.push(part);
        arguments = rest;
    }
    Some(parts)
}

/// The whole input of a `*Parts` call: `op`, 7 zero bytes, then for each `(part, offset)` a
/// u32 big-endian length, a pad length of 0 to 7, that many zero bytes and the part, padded so
/// the part's first byte sits at `offset` mod 8 from the start of the input. ZisK hands the
/// guest its input 8-aligned and the guest hashes the parts where they lie, so `offset` is
/// the part's address mod 8 on ZisK, which decides whether the hash reads a block in place or
/// copies it first.
pub fn encode_parts(op: Op, parts: &[(&[u8], usize)]) -> Vec<u8> {
    let mut input = Vec::new();
    input.push(op as u8);
    input.resize(1 + PARTS_HEADER, 0);
    for (part, offset) in parts {
        input.extend_from_slice(&u32::try_from(part.len()).unwrap_or(u32::MAX).to_be_bytes());
        let start = input.len() + 1;
        let pad = (offset % 8 + 8 - start % 8) % 8;
        input.push(pad as u8);
        input.resize(input.len() + pad, 0);
        input.extend_from_slice(part);
    }
    input
}

/// `(base, exponent, modulus)` from three big-endian u32 lengths and the operands, which must
/// fill the rest of `arguments` exactly.
fn modexp_operands(arguments: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let (lengths, operands) = arguments.split_at_checked(12)?;
    let length = |at: usize| -> Option<usize> {
        let bytes: [u8; 4] = lengths.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(bytes)).ok()
    };
    let (base, rest) = operands.split_at_checked(length(0)?)?;
    let (exponent, modulus) = rest.split_at_checked(length(4)?)?;
    (modulus.len() == length(8)?).then_some((base, exponent, modulus))
}

fn blake2f<C: Crypto>(crypto: &C, arguments: &[u8]) -> Outcome {
    let Some(fixed) = array::<213>(arguments) else {
        return Outcome::Malformed;
    };
    let (rounds, rest) = fixed.split_at(4);
    let (h_bytes, rest) = rest.split_at(64);
    let (m_bytes, rest) = rest.split_at(128);
    let (t_bytes, flag) = rest.split_at(16);
    let last = match flag {
        [0] => false,
        [1] => true,
        _ => return Outcome::Malformed,
    };
    let Some(rounds) = array::<4>(rounds).map(|bytes| u32::from_be_bytes(*bytes)) else {
        return Outcome::Malformed;
    };
    let mut h = [0u64; 8];
    let mut m = [0u64; 16];
    let mut t = [0u64; 2];
    for (words, bytes) in [
        (&mut h[..], h_bytes),
        (&mut m[..], m_bytes),
        (&mut t[..], t_bytes),
    ] {
        for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*chunk);
        }
    }
    crypto.blake2f(rounds, &mut h, &m, &t, last);
    Outcome::Result(h.iter().flat_map(|word| word.to_le_bytes()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostCrypto;

    #[test]
    fn op_bytes_round_trip_and_unknown_ops_are_malformed() {
        for op in Op::ALL {
            assert_eq!(Op::from_byte(op as u8), Some(op));
        }
        assert_eq!(Op::from_byte(0), None);
        assert_eq!(Op::from_byte(21), None);
        assert_eq!(run(&HostCrypto, &[]), [MALFORMED]);
        assert_eq!(run(&HostCrypto, &[0]), [MALFORMED]);
        assert_eq!(run(&HostCrypto, &[200, 1, 2]), [MALFORMED]);
    }

    #[test]
    fn keccak_returns_both_hashes() {
        let output = run(&HostCrypto, &encode(Op::Keccak256, b""));
        assert_eq!(output[0], OK);
        assert_eq!(&output[1..33], &crate::KECCAK_EMPTY.0);
        assert_eq!(&output[33..65], &crate::KECCAK_EMPTY.0);
        assert_eq!(output.len(), 65);
    }

    #[test]
    fn wrong_argument_lengths_are_malformed() {
        for (op, length) in [
            (Op::Secp256k1Recover, 96),
            (Op::Secp256r1Verify, 161),
            (Op::Bn254Add, 127),
            (Op::Bn254Mul, 64),
            (Op::Blake2f, 212),
            (Op::KzgPointEvaluation, 192),
            (Op::Bls12G1Add, 255),
            (Op::Bls12G2Add, 511),
            (Op::Bls12MapFpToG1, 65),
            (Op::Bls12MapFp2ToG2, 127),
        ] {
            assert_eq!(
                run(&HostCrypto, &encode(op, &alloc::vec![0; length])),
                [MALFORMED],
                "{op:?}"
            );
        }
    }

    #[test]
    fn blake2f_rejects_a_final_flag_above_one() {
        let mut arguments = alloc::vec![0u8; 213];
        arguments[212] = 2;
        assert_eq!(
            run(&HostCrypto, &encode(Op::Blake2f, &arguments)),
            [MALFORMED]
        );
        arguments[212] = 1;
        assert_eq!(run(&HostCrypto, &encode(Op::Blake2f, &arguments))[0], OK);
    }

    #[test]
    fn modexp_lengths_must_cover_the_operands_exactly() {
        let call = |lengths: [u32; 3], operands: &[u8]| {
            let mut arguments: Vec<u8> = lengths.iter().flat_map(|l| l.to_be_bytes()).collect();
            arguments.extend_from_slice(operands);
            run(&HostCrypto, &encode(Op::Modexp, &arguments))
        };
        // 3^5 mod 7 = 5
        assert_eq!(call([1, 1, 1], &[3, 5, 7]), [OK, 5]);
        assert_eq!(call([1, 1, 1], &[3, 5]), [MALFORMED]);
        assert_eq!(call([1, 1, 1], &[3, 5, 7, 0]), [MALFORMED]);
        assert_eq!(call([u32::MAX, 1, 1], &[3, 5, 7]), [MALFORMED]);
        // Above EIP-7823's limit the primitive itself rejects the call.
        let long = alloc::vec![1u8; 1025 + 2];
        assert_eq!(call([1025, 1, 1], &long), [REJECTED]);
    }

    #[test]
    fn results_that_do_not_fit_are_digested() {
        // A 300-byte modulus: 300 result bytes do not fit after the status byte.
        let mut arguments: Vec<u8> = [1u32, 1, 300]
            .iter()
            .flat_map(|l| l.to_be_bytes())
            .collect();
        arguments.extend_from_slice(&[2, 1]);
        arguments.extend(core::iter::repeat_n(0xff, 300));
        let output = run(&HostCrypto, &encode(Op::Modexp, &arguments));
        let mut result = alloc::vec![0u8; 300];
        result[299] = 2;
        let mut expected = alloc::vec![OK | DIGESTED];
        expected.extend_from_slice(&300u32.to_le_bytes());
        expected.extend_from_slice(&HostCrypto.sha256(&result).0);
        assert_eq!(output, expected);
        assert!(output.len() <= OUTPUT_MAX);

        // 255 result bytes still fit.
        let mut arguments: Vec<u8> = [1u32, 1, 255]
            .iter()
            .flat_map(|l| l.to_be_bytes())
            .collect();
        arguments.extend_from_slice(&[2, 1]);
        arguments.extend(core::iter::repeat_n(0xff, 255));
        let output = run(&HostCrypto, &encode(Op::Modexp, &arguments));
        assert_eq!(output.len(), OUTPUT_MAX);
        assert_eq!(output[0], OK);
        assert_eq!(output[255], 2);
    }

    #[test]
    fn parts_calls_hash_the_concatenation_and_need_exact_lengths() {
        let parts: [(&[u8], usize); 3] = [(b"abc", 0), (b"", 5), (b"defgh", 3)];
        let keccak_call = encode_parts(Op::Keccak256Parts, &parts);
        let keccak = run(&HostCrypto, &keccak_call);
        assert_eq!(keccak[0], OK);
        assert_eq!(&keccak[1..], &HostCrypto.keccak256(b"abcdefgh").0);
        let sha = run(&HostCrypto, &encode_parts(Op::Sha256Parts, &parts));
        assert_eq!(&sha[1..], &HostCrypto.sha256(b"abcdefgh").0);
        assert_eq!(
            run(&HostCrypto, &encode_parts(Op::Sha256Parts, &[])),
            [&[OK][..], &HostCrypto.sha256(b"").0].concat()
        );
        for broken in [
            &keccak_call[..keccak_call.len() - 1],
            &keccak_call[..10],
            &keccak_call[..1],
        ] {
            assert_eq!(run(&HostCrypto, broken), [MALFORMED]);
        }
        let mut nonzero_header = keccak_call.clone();
        nonzero_header[3] = 1;
        assert_eq!(run(&HostCrypto, &nonzero_header), [MALFORMED]);
    }

    #[test]
    fn parts_land_at_the_offset_asked_for() {
        for offset in 0..16 {
            let call = encode_parts(Op::Sha256Parts, &[(b"xy", offset), (b"z", offset + 3)]);
            let at = call.windows(2).position(|pair| pair == b"xy").unwrap();
            assert_eq!(at % 8, offset % 8, "{offset}");
            let at = call.iter().rposition(|byte| *byte == b'z').unwrap();
            assert_eq!(at % 8, (offset + 3) % 8, "{offset}");
            assert_eq!(&run(&HostCrypto, &call)[1..], &HostCrypto.sha256(b"xyz").0);
        }
    }
}
