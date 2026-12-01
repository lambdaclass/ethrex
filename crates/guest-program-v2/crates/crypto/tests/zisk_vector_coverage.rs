//! `src/zisk.rs` compiles only for ZisK, so its one exerciser is the `crypto-test` guest run
//! under ziskemu on the calls `examples/emit-vectors.rs` writes, compared byte for byte with the
//! host arm. This checks that the same call set (`support::crypto_test_calls`, the function the
//! example writes) reaches every branch of `ZiskCrypto`: every trait method, every input check
//! it makes before calling ziskos, and a failing verdict of each verifier. A call is classified
//! by its bytes (op, lengths, BLS padding bytes) and the host arm's output, never by its label,
//! and the host's output on each check branch is asserted, so a vector cannot count for a branch
//! it does not take.

mod support;

use std::collections::BTreeSet;

use ark_bn254::{Fq, Fq2, G2Affine};
use ark_ff::{BigInt, PrimeField};

use crypto::host::bigint;
use crypto::ops::{DIGESTED, OK, OUTPUT_MAX, Op, REJECTED, run};
use crypto::{
    BLS12_G1_MSM_PAIR_LEN, BLS12_G2_MSM_PAIR_LEN, BLS12_PAIR_LEN, BN254_PAIR_LEN, Crypto,
    HostCrypto, KECCAK_EMPTY, MODEXP_MAX_LEN,
};

/// Branches of `ZiskCrypto` beyond one call of each method.
const CHECK_BRANCHES: [&str; 180] = [
    "keccak256 of no data",
    "keccak256 shorter than a block",
    "keccak256 of a whole block on our sponge",
    "keccak256 whose padding is a block of its own, on our sponge",
    "keccak256 with both padding bits in one byte, on our sponge",
    "keccak256 on the library's routine",
    "keccak256 on the library's routine with a block after the first",
    "keccak256 on the library's routine whose padding is a block of its own",
    "keccak256 on the library's routine with both padding bits in one byte",
    "bn254 pairing of no pair",
    "bn254 pairing length not a multiple of 192",
    "bn254 pairing with a G2 point on the twist outside the subgroup",
    "bn254 pairing of one pair of finite points",
    "bn254 pairing of one pair with a point at infinity",
    "bn254 pairing of one pair of two points at infinity",
    "bn254 pairing of one pair with an invalid point",
    "bn254 pairing of several pairs that pair to 1",
    "bn254 pairing of several pairs that do not pair to 1",
    "bn254 pairing of several pairs, some with a point at infinity",
    "bn254 pairing of several pairs, each with a point at infinity",
    "bn254 pairing of several pairs with an invalid point",
    "bn254 pairing of several pairs with an invalid point after a valid pair",
    "secp256r1 verify with a key coordinate at or above p",
    "bls12 g1 msm of no pair",
    "bls12 g1 msm length not a multiple of 160",
    "bls12 g2 msm of no pair",
    "bls12 g2 msm length not a multiple of 288",
    "bls12 pairing of no pair",
    "bls12 pairing length not a multiple of 384",
    "bls12 pairing of one pair of finite points",
    "bls12 pairing of one pair with a point at infinity",
    "bls12 pairing of one pair of two points at infinity",
    "bls12 pairing of one pair with an invalid point",
    "modexp with an empty modulus",
    "modexp with an operand over MODEXP_MAX_LEN",
    "modexp with a zero modulus",
    "modexp with a modulus of 1",
    "modexp on arith256_mod",
    "modexp on arith256_mod with a base over 32 bytes",
    "modexp on arith256_mod bit by bit",
    "modexp on arith256_mod in 2-bit windows",
    "modexp on arith256_mod in 4-bit windows",
    "modexp on arith384_mod",
    "modexp on arith384_mod with a base over 48 bytes",
    "modexp on arith384_mod bit by bit",
    "modexp on arith384_mod in 2-bit windows",
    "modexp on arith384_mod in 4-bit windows",
    "modexp on arith256_mod with a base of one chunk below the modulus",
    "modexp on arith256_mod with a base of one chunk not below the modulus",
    "modexp on arith384_mod with a base of one chunk below the modulus",
    "modexp on arith384_mod with a base of one chunk not below the modulus",
    "modexp below 2^384 with a zero exponent",
    "modexp below 2^384 with a base of 0 or 1",
    "modexp below 2^384 with an exponent of 1",
    "modexp on the long path",
    "modexp on the long path with an even modulus",
    "modexp on the long path with a base to reduce",
    "modexp on the long path bit by bit",
    "modexp on the long path in 2-bit windows",
    "modexp on the long path in 4-bit windows",
    "modexp on the long path whose power reaches zero",
    "modexp on the long path with a zero exponent",
    "modexp on the long path by Montgomery products written out for two words",
    "modexp on the long path by Montgomery products on more than two words",
    "modexp on the long path by hinted divisions in windows",
    "blake2f with no round",
    "blake2f with fewer rounds than one group of ten",
    "blake2f with whole groups of ten only",
    "blake2f with whole groups of ten and a remainder",
    "secp256k1 recover with recovery id above 1",
    "secp256k1 recover that fails",
    "secp256k1 recover with u1 = 0",
    "secp256k1 recover with s = r",
    "secp256k1 recover with R = ±G",
    "secp256k1 recover with R = ±2^128 G",
    "secp256k1 recover to the point at infinity",
    "secp256r1 verify that fails",
    "kzg proof that fails",
    "kzg with a commitment that does not decode",
    "kzg with a commitment outside G1",
    "kzg with z at or above r",
    "kzg with y at or above r",
    "kzg with a proof that does not decode",
    "kzg with a proof outside G1",
    "kzg with y = 0",
    "kzg with z = 0",
    "kzg with the commitment at infinity and y nonzero",
    "kzg with the proof at infinity",
    "kzg with C - [y]G1 at infinity",
    "kzg with C - [y]G1 = [z]pi",
    "kzg with C - [y]G1 + [z]pi at infinity and the proof finite",
    "kzg with the proof at infinity and C - [y]G1 + [z]pi finite",
    "kzg with both G1 points at infinity",
    "kzg proof that verifies with both G1 points finite",
    "bls12 g1 add with a padding byte set",
    "bls12 g2 add with a padding byte set",
    "bls12 g1 msm with a padding byte set",
    "bls12 g2 msm with a padding byte set",
    "bls12 g2 msm by interleaved NAF",
    "bls12 g2 msm by buckets",
    "bls12 g2 msm with a point at infinity among finite ones",
    "bls12 g2 msm with a finite point and a scalar of 0 mod r",
    "bls12 g2 msm with a repeated finite point by interleaved NAF",
    "bls12 g2 msm with a repeated finite point by buckets",
    "bls12 g2 msm with opposite finite points by interleaved NAF",
    "bls12 g2 msm with opposite finite points by buckets",
    "bls12 g2 msm summing finite terms to infinity by interleaved NAF",
    "bls12 g2 msm summing finite terms to infinity by buckets",
    "bls12 g2 msm of more than one chunk",
    "bls12 g2 msm summing chunks to infinity",
    "bls12 g2 msm with an element at or above p",
    "bls12 g2 msm with a point off the twist",
    "bls12 g2 msm with a point outside G2",
    "bls12 g2 msm with a point outside G2 whose test meets a zero denominator",
    "bn254 add with a coordinate at or above p",
    "bn254 add with a point off the curve",
    "bn254 add of two points at infinity",
    "bn254 add with one point at infinity",
    "bn254 add of a point to itself",
    "bn254 add of opposite points",
    "bn254 add of distinct finite points",
    "bn254 mul with a coordinate at or above p",
    "bn254 mul with a point off the curve",
    "bn254 mul of the point at infinity",
    "bn254 mul of a finite point to infinity",
    "bn254 mul of a finite point",
    "bls12 pairing with a padding byte set in G1",
    "bls12 pairing with a padding byte set in G2",
    "bls12 pairing with an element at or above p",
    "bls12 pairing with a G1 point off the curve",
    "bls12 pairing with a G1 point outside G1",
    "bls12 pairing with a G2 point off the twist",
    "bls12 pairing with a G2 point outside G2",
    "bls12 pairing with a G1 point whose chain meets T = ±P",
    "bls12 pairing with a G2 point outside G2 checked on its own",
    "bls12 pairing with a G2 point outside G2 in the loop",
    "bls12 pairing with a G2 point whose chain meets a zero denominator on its own",
    "bls12 pairing with a G2 point whose chain meets a zero denominator in the loop",
    "bls12 pairing with an invalid point in a skipped pair",
    "bls12 pairing of several pairs, every one skipped",
    "bls12 pairing of several finite pairs that verifies",
    "bls12 pairing of several finite pairs that fails",
    "bls12 map fp to g1 with a padding byte set",
    "bls12 map fp2 to g2 with a padding byte set",
    "bls12 g2 add with an element at or above p",
    "bls12 g2 add with a point off the twist",
    "bls12 g2 add of two points at infinity",
    "bls12 g2 add with one point at infinity",
    "bls12 g2 add of a point to itself",
    "bls12 g2 add of opposite points",
    "bls12 g2 add of distinct points",
    "bls12 map fp2 to g2 with an element at or above p",
    "bls12 map fp2 to g2 at a root of the exceptional denominator",
    "bls12 map fp2 to g2 where g(x1) is a square",
    "bls12 map fp2 to g2 where g(x1) is not a square",
    "bls12 map fp to g1 with an element at or above p",
    "bls12 map fp to g1 at a root of the exceptional denominator",
    "bls12 map fp to g1 where g(x1) is a square",
    "bls12 map fp to g1 where g(x1) is not a square",
    "output longer than 256 bytes",
    "output at most 256 bytes",
    "keccak256_parts of no part",
    "keccak256_parts shorter than a block",
    "keccak256_parts with a block after the first, read in place",
    "keccak256_parts with an empty part",
    "keccak256_parts with a part completing a pending block",
    "keccak256_parts with a whole block read in place",
    "keccak256_parts with a whole block copied before it is read",
    "keccak256_parts whose padding is a block of its own",
    "keccak256_parts with both padding bits in one byte",
    "sha256 whose padding is a block of its own",
    "sha256 whose padding fits after the tail",
    "sha256 whose tail needs one more block for the padding",
    "sha256_parts of no part",
    "sha256_parts with an empty part",
    "sha256_parts with a part completing a pending block",
    "sha256_parts with a whole block read in place",
    "sha256_parts with a whole block copied before it is read",
    "sha256_parts whose padding is a block of its own",
    "sha256_parts whose length needs one more block",
];

/// P-256's base field modulus, big-endian.
const P256_P: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

/// Whether a 128-byte BN254 G2 encoding (imaginary parts first) is a point on the twist that
/// is not in the order-r subgroup, decided with arkworks, independently of the arm under test.
fn twist_point_outside_subgroup(encoded: &[u8]) -> bool {
    let coordinates: Option<Vec<Fq>> = encoded
        .as_chunks::<32>()
        .0
        .iter()
        .map(|bytes| {
            let mut limbs = [0u64; 4];
            for (limb, word) in limbs.iter_mut().rev().zip(bytes.as_chunks::<8>().0) {
                *limb = u64::from_be_bytes(*word);
            }
            Fq::from_bigint(BigInt(limbs))
        })
        .collect();
    let Some([x_imaginary, x_real, y_imaginary, y_real]) =
        coordinates.and_then(|coordinates| <[Fq; 4]>::try_from(coordinates).ok())
    else {
        return false;
    };
    let point =
        G2Affine::new_unchecked(Fq2::new(x_real, x_imaginary), Fq2::new(y_real, y_imaginary));
    point.is_on_curve() && !point.is_in_correct_subgroup_assuming_on_curve()
}

/// The parts of a `*Parts` call (`crypto::ops::encode_parts`), each with the offset of its
/// first byte in the whole call: after the op byte, 7 zero bytes, then per part a u32
/// big-endian length, a pad length, the pad and the part.
fn parts_of(call: &[u8]) -> Vec<(usize, &[u8])> {
    let mut parts = Vec::new();
    let mut at = 8;
    while let Some(head) = call.get(at..at + 5) {
        let length = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        let start = at + 5 + usize::from(head[4]);
        parts.push((start, &call[start..start + length]));
        at = start + length;
    }
    assert_eq!(at, call.len(), "a parts call with a broken length");
    parts
}

/// Whether any 64-byte field element in `elements` has one of its 16 leading bytes set.
fn padding_set(elements: &[u8]) -> bool {
    elements
        .as_chunks::<64>()
        .0
        .iter()
        .any(|element| element[..16].iter().any(|byte| *byte != 0))
}

/// The secp256k1 recovery branches of `src/secp256k1.rs` a call of `msg ‖ r ‖ s ‖ id` with id at
/// most 1 takes, from its bytes and the host arm's output.
fn recovery_branches(arguments: &[u8], output: &[u8], take: &mut impl FnMut(&str, Option<&[u8]>)) {
    use k256::elliptic_curve::sec1::ToSec1Point;
    use k256::{ProjectivePoint, Scalar};

    let (msg, rest) = arguments.split_at(32);
    let (r, rest) = rest.split_at(32);
    let (s, id) = rest.split_at(32);
    let n =
        primitives::hex::decode("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141")
            .expect("hex");
    let x_of =
        |point: ProjectivePoint| point.to_affine().to_sec1_point(false).as_bytes()[1..33].to_vec();
    let two_128 = {
        let value = Scalar::from(1u64 << 32);
        let value = value * value;
        value * value
    };
    if output == [REJECTED] {
        take("secp256k1 recover that fails", None);
        // With r and s in range, a rejection is r off the curve or a sum at infinity; a key for
        // another message tells them apart.
        let in_range = |value: &[u8]| value.iter().any(|b| *b != 0) && value < &n[..];
        let mut other = arguments.to_vec();
        other[31] ^= 1;
        let mut other_sig = [0u8; 64];
        other_sig.copy_from_slice(&other[32..96]);
        let other_key = HostCrypto.secp256k1_recover(
            &crypto::B256(other[..32].try_into().expect("32 bytes")),
            &other_sig,
            id[0],
        );
        if in_range(r) && in_range(s) && other_key.is_some() {
            take("secp256k1 recover to the point at infinity", None);
        }
        return;
    }
    if msg.iter().all(|b| *b == 0) || msg == &n[..] {
        take("secp256k1 recover with u1 = 0", None);
    }
    if r == s {
        take("secp256k1 recover with s = r", None);
    }
    if r == x_of(ProjectivePoint::GENERATOR) {
        take("secp256k1 recover with R = ±G", None);
    }
    if r == x_of(ProjectivePoint::GENERATOR * two_128) {
        take("secp256k1 recover with R = ±2^128 G", None);
    }
}

/// The branches of `src/bls12_g2_msm.rs` an accepted call of whole G2 MSM pairs takes, from its
/// bytes and the host arm's output: the path, interleaved NAF below 10 pairs and buckets from 10
/// on, chunks of 512 pairs, and the sums its additions meet. Two valid finite points with the same x and different
/// encodings are opposite.
fn g2_msm_branches(arguments: &[u8], output: &[u8], take: &mut impl FnMut(&str, Option<&[u8]>)) {
    let pairs: Vec<&[u8]> = arguments.chunks_exact(BLS12_G2_MSM_PAIR_LEN).collect();
    let path = if pairs.len() < 10 {
        "by interleaved NAF"
    } else {
        "by buckets"
    };
    take(&format!("bls12 g2 msm {path}"), None);
    let r = bigint::from_be_bytes(
        &primitives::hex::decode(
            "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001",
        )
        .expect("hex"),
    );
    let finite: Vec<(&[u8], bool)> = pairs
        .iter()
        .filter(|pair| pair[..256].iter().any(|byte| *byte != 0))
        .map(|pair| {
            let scalar = bigint::from_be_bytes(&pair[256..]);
            (&pair[..256], !bigint::rem(&scalar, &r).is_empty())
        })
        .collect();
    if !finite.is_empty() && finite.len() < pairs.len() {
        take(
            "bls12 g2 msm with a point at infinity among finite ones",
            None,
        );
    }
    if finite.iter().any(|(_, nonzero)| !nonzero) {
        take(
            "bls12 g2 msm with a finite point and a scalar of 0 mod r",
            None,
        );
    }
    for (index, (point, _)) in finite.iter().enumerate() {
        for (other, _) in finite.iter().skip(index + 1) {
            if point == other {
                take(
                    &format!("bls12 g2 msm with a repeated finite point {path}"),
                    None,
                );
            } else if point[..128] == other[..128] {
                take(
                    &format!("bls12 g2 msm with opposite finite points {path}"),
                    None,
                );
            }
        }
    }
    // A G2 point is digested (`crypto::ops::run`).
    let infinity = [
        &[OK | DIGESTED][..],
        &256u32.to_le_bytes(),
        &HostCrypto.sha256(&[0; 256]).0,
    ]
    .concat();
    if output == infinity && finite.iter().any(|(_, nonzero)| *nonzero) {
        take(
            &format!("bls12 g2 msm summing finite terms to infinity {path}"),
            None,
        );
    }
    if pairs.len() > 512 {
        take("bls12 g2 msm of more than one chunk", None);
        if output == infinity && finite.iter().any(|(_, nonzero)| *nonzero) {
            take("bls12 g2 msm summing chunks to infinity", None);
        }
    }
}

/// The branches of `src/bn254_g1.rs` an ECADD or ECMUL call takes, from its bytes and the host
/// arm's output. A rejected point has a coordinate at or above p or is off the curve; on an
/// accepted call, two finite points with the same x are the same point or opposite ones.
fn bn254_branches(
    op: Op,
    arguments: &[u8],
    output: &[u8],
    take: &mut impl FnMut(&str, Option<&[u8]>),
) {
    let p =
        primitives::hex::decode("30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47")
            .expect("hex");
    let (name, points) = match op {
        Op::Bn254Add => ("bn254 add", &arguments[..128]),
        _ => ("bn254 mul", &arguments[..64]),
    };
    let points: Vec<&[u8]> = points.chunks_exact(64).collect();
    if output == [REJECTED] {
        let non_canonical = points.iter().any(|point| {
            point
                .chunks_exact(32)
                .any(|coordinate| coordinate >= &p[..])
        });
        if non_canonical {
            take(&format!("{name} with a coordinate at or above p"), None);
        } else {
            take(&format!("{name} with a point off the curve"), None);
        }
        return;
    }
    let at_infinity = |point: &[u8]| point.iter().all(|byte| *byte == 0);
    if op == Op::Bn254Add {
        let (a, b) = (points[0], points[1]);
        match (at_infinity(a), at_infinity(b)) {
            (true, true) => take("bn254 add of two points at infinity", None),
            (true, false) | (false, true) => take("bn254 add with one point at infinity", None),
            _ if a == b => take("bn254 add of a point to itself", None),
            _ if a[..32] == b[..32] => take("bn254 add of opposite points", None),
            _ => take("bn254 add of distinct finite points", None),
        }
    } else if at_infinity(points[0]) {
        take("bn254 mul of the point at infinity", None);
    } else if output.get(1..).is_some_and(at_infinity) {
        take("bn254 mul of a finite point to infinity", None);
    } else {
        take("bn254 mul of a finite point", None);
    }
}

/// The branches of `src/bls12_pairing.rs` a call of whole 384-byte pairs takes, from its bytes with
/// blst, independently of the arm under test, and the host arm's output, in the arm's order: each
/// pair decoded in turn (elements below p, G1 on the curve and in G1, G2 on the twist) with a G2
/// point outside G2 caught there when its pair is skipped or alone, then the loop's own G2 test
/// for the pairs it runs; and with every point valid, the pairs the loop runs.
fn bls12_pairing_branches(
    arguments: &[u8],
    output: &[u8],
    take: &mut impl FnMut(&str, Option<&[u8]>),
) {
    use blst::{
        blst_fp, blst_fp_from_bendian, blst_fp2, blst_p1_affine, blst_p1_affine_in_g1,
        blst_p1_affine_on_curve, blst_p2_affine, blst_p2_affine_in_g2, blst_p2_affine_on_curve,
    };

    let rejected: Option<&[u8]> = Some(&[REJECTED]);
    let p = primitives::hex::decode(
        "1a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaab",
    )
    .expect("hex");
    // An element's 64 bytes as blst's, or `None` at p or above (a padding byte has its own
    // branch).
    let element = |bytes: &[u8]| -> Option<blst_fp> {
        if bytes[..16].iter().any(|byte| *byte != 0) || bytes[16..] >= p[..] {
            return None;
        }
        let mut out = blst_fp::default();
        // SAFETY: 48 readable bytes and a writable element.
        unsafe { blst_fp_from_bendian(&mut out, bytes[16..].as_ptr()) };
        Some(out)
    };
    let zero = |bytes: &[u8]| bytes.iter().all(|byte| *byte == 0);
    let pairs: Vec<&[u8]> = arguments.chunks_exact(BLS12_PAIR_LEN).collect();
    let mut finite = 0;
    // The first G2 point outside G2 among the pairs the loop runs.
    let mut outside_in_loop = None;
    for pair in &pairs {
        let (g1, g2) = pair.split_at(128);
        let elements: Option<Vec<blst_fp>> = pair.chunks_exact(64).map(element).collect();
        let decoded = 'check: {
            let Some(elements) = elements else {
                let padded = pair
                    .chunks_exact(64)
                    .any(|bytes| bytes[..16].iter().any(|b| *b != 0));
                break 'check Err((!padded).then_some("an element at or above p"));
            };
            if !zero(g1) {
                let point = blst_p1_affine {
                    x: elements[0],
                    y: elements[1],
                };
                // SAFETY: a live point.
                if !unsafe { blst_p1_affine_on_curve(&point) } {
                    break 'check Err(Some("a G1 point off the curve"));
                }
                // SAFETY: a live point.
                if !unsafe { blst_p1_affine_in_g1(&point) } {
                    if g1_chain_meets_collision(&point) {
                        take(
                            "bls12 pairing with a G1 point whose chain meets T = ±P",
                            rejected,
                        );
                    }
                    break 'check Err(Some("a G1 point outside G1"));
                }
            }
            let point = blst_p2_affine {
                x: blst_fp2 {
                    fp: [elements[2], elements[3]],
                },
                y: blst_fp2 {
                    fp: [elements[4], elements[5]],
                },
            };
            // SAFETY: a live point.
            if !zero(g2) && !unsafe { blst_p2_affine_on_curve(&point) } {
                break 'check Err(Some("a G2 point off the twist"));
            }
            Ok(point)
        };
        let q = match decoded {
            Ok(q) => q,
            Err(kind) => {
                if let Some(kind) = kind {
                    take(&format!("bls12 pairing with {kind}"), rejected);
                }
                if pairs.len() > 1 && (zero(g1) || zero(g2)) {
                    take(
                        "bls12 pairing with an invalid point in a skipped pair",
                        rejected,
                    );
                }
                return;
            }
        };
        if zero(g2) {
            continue;
        }
        // SAFETY: a live point.
        let in_g2 = unsafe { blst_p2_affine_in_g2(&q) };
        if pairs.len() == 1 || zero(g1) {
            if !in_g2 {
                take("bls12 pairing with a G2 point outside G2", rejected);
                take(
                    "bls12 pairing with a G2 point outside G2 checked on its own",
                    rejected,
                );
                if chain_meets_zero_denominator(&q) {
                    take(
                        "bls12 pairing with a G2 point whose chain meets a zero denominator on its own",
                        rejected,
                    );
                }
                if pairs.len() > 1 {
                    take(
                        "bls12 pairing with an invalid point in a skipped pair",
                        rejected,
                    );
                }
                return;
            }
            continue;
        }
        finite += 1;
        if !in_g2 && outside_in_loop.is_none() {
            outside_in_loop = Some(q);
        }
    }
    if let Some(q) = outside_in_loop {
        take("bls12 pairing with a G2 point outside G2", rejected);
        take(
            "bls12 pairing with a G2 point outside G2 in the loop",
            rejected,
        );
        if chain_meets_zero_denominator(&q) {
            take(
                "bls12 pairing with a G2 point whose chain meets a zero denominator in the loop",
                rejected,
            );
        }
        return;
    }
    if pairs.len() < 2 {
        return;
    }
    match (finite, output) {
        (0, _) => take(
            "bls12 pairing of several pairs, every one skipped",
            Some(&[OK, 1]),
        ),
        (_, [OK, 1]) => take("bls12 pairing of several finite pairs that verifies", None),
        (_, [OK, 0]) => take("bls12 pairing of several finite pairs that fails", None),
        _ => {}
    }
}

/// The first invalid pair of a rejected G2 MSM call of whole pairs, in `src/bls12_g2_msm.rs`'s
/// order (each point decoded, skipped at infinity, then on the twist and in G2), from its bytes with
/// blst; a padding byte has its own branch.
fn g2_msm_rejections(arguments: &[u8], take: &mut impl FnMut(&str, Option<&[u8]>)) {
    use blst::{blst_fp2, blst_p2_affine, blst_p2_affine_in_g2, blst_p2_affine_on_curve};

    let rejected: Option<&[u8]> = Some(&[REJECTED]);
    for pair in arguments.chunks_exact(BLS12_G2_MSM_PAIR_LEN) {
        let encoded = &pair[..256];
        if padding_set(encoded) {
            return;
        }
        let elements: Option<Vec<_>> = encoded.chunks_exact(64).map(bls12_element).collect();
        let Some(elements) = elements else {
            return take("bls12 g2 msm with an element at or above p", rejected);
        };
        if encoded.iter().all(|byte| *byte == 0) {
            continue;
        }
        let point = blst_p2_affine {
            x: blst_fp2 {
                fp: [elements[0], elements[1]],
            },
            y: blst_fp2 {
                fp: [elements[2], elements[3]],
            },
        };
        // SAFETY: a live point.
        if !unsafe { blst_p2_affine_on_curve(&point) } {
            return take("bls12 g2 msm with a point off the twist", rejected);
        }
        // SAFETY: a live point.
        if !unsafe { blst_p2_affine_in_g2(&point) } {
            take("bls12 g2 msm with a point outside G2", rejected);
            if chain_meets_zero_denominator(&point) {
                take(
                    "bls12 g2 msm with a point outside G2 whose test meets a zero denominator",
                    rejected,
                );
            }
            return;
        }
    }
}

/// Whether `src/bls12_pairing.rs`'s G1 test meets T = ±P, through blst: [|x|]P by doubling at each
/// bit below the top and adding P at a set bit, then [|x|] of that, where an addition with the same
/// x as the point added stops it.
fn g1_chain_meets_collision(p: &blst::blst_p1_affine) -> bool {
    use blst::{
        blst_p1, blst_p1_add_or_double_affine, blst_p1_affine, blst_p1_double, blst_p1_from_affine,
        blst_p1_to_affine,
    };

    let affine = |t: &blst_p1| {
        let mut out = blst_p1_affine::default();
        // SAFETY: live points.
        unsafe { blst_p1_to_affine(&mut out, t) };
        out
    };
    let mut base = *p;
    for _ in 0..2 {
        let mut t = blst_p1::default();
        // SAFETY: live points.
        unsafe { blst_p1_from_affine(&mut t, &base) };
        for bit in (0..63).rev() {
            let doubled = t;
            // SAFETY: live points.
            unsafe { blst_p1_double(&mut t, &doubled) };
            if (0xd201_0000_0001_0000u64 >> bit) & 1 == 1 {
                if affine(&t).x == base.x {
                    return true;
                }
                let partial = t;
                // SAFETY: live points.
                unsafe { blst_p1_add_or_double_affine(&mut t, &partial, &base) };
            }
        }
        base = affine(&t);
    }
    false
}

/// Whether the chain over |x| = 0xd201000000010000 from Q meets a zero denominator, through
/// blst: T = [k]Q doubled at each bit below the top, then Q added at a set bit, where x_T = x_Q
/// makes the chord's denominator zero and y_T = 0 the tangent's.
fn chain_meets_zero_denominator(q: &blst::blst_p2_affine) -> bool {
    use blst::{
        blst_fp2, blst_p2, blst_p2_add_or_double_affine, blst_p2_affine, blst_p2_double,
        blst_p2_from_affine, blst_p2_to_affine,
    };

    let affine = |t: &blst_p2| {
        let mut out = blst_p2_affine::default();
        // SAFETY: live points.
        unsafe { blst_p2_to_affine(&mut out, t) };
        out
    };
    let mut t = blst_p2::default();
    // SAFETY: live points.
    unsafe { blst_p2_from_affine(&mut t, q) };
    for bit in (0..63).rev() {
        if affine(&t).y == blst_fp2::default() {
            return true;
        }
        let doubled = t;
        // SAFETY: live points.
        unsafe { blst_p2_double(&mut t, &doubled) };
        if (0xd201_0000_0001_0000u64 >> bit) & 1 == 1 {
            if affine(&t).x == q.x {
                return true;
            }
            let partial = t;
            // SAFETY: live points.
            unsafe { blst_p2_add_or_double_affine(&mut t, &partial, q) };
        }
    }
    false
}

/// An element's 64 bytes as blst's, or `None` at p or above (a padding byte has its own branch).
fn bls12_element(bytes: &[u8]) -> Option<blst::blst_fp> {
    let p = primitives::hex::decode(
        "1a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaab",
    )
    .expect("hex");
    if bytes[16..] >= p[..] {
        return None;
    }
    let mut out = blst::blst_fp::default();
    // SAFETY: 48 readable bytes and a writable element.
    unsafe { blst::blst_fp_from_bendian(&mut out, bytes[16..].as_ptr()) };
    Some(out)
}

/// The branches of `src/bls12_twist.rs`'s G2 addition a call without padding takes, from its
/// bytes with blst: an element at or above p, a point off the twist, then which sum.
fn g2_add_branches(arguments: &[u8], take: &mut impl FnMut(&str, Option<&[u8]>)) {
    use blst::{blst_fp2, blst_p2_affine, blst_p2_affine_on_curve};

    let rejected: Option<&[u8]> = Some(&[REJECTED]);
    let mut points = Vec::new();
    for encoded in arguments.chunks_exact(256) {
        let elements: Option<Vec<_>> = encoded.chunks_exact(64).map(bls12_element).collect();
        let Some(elements) = elements else {
            return take("bls12 g2 add with an element at or above p", rejected);
        };
        let point = blst_p2_affine {
            x: blst_fp2 {
                fp: [elements[0], elements[1]],
            },
            y: blst_fp2 {
                fp: [elements[2], elements[3]],
            },
        };
        let at_infinity = encoded.iter().all(|byte| *byte == 0);
        // SAFETY: a live point.
        if !at_infinity && !unsafe { blst_p2_affine_on_curve(&point) } {
            return take("bls12 g2 add with a point off the twist", rejected);
        }
        points.push((encoded, at_infinity));
    }
    let [(a, a_infinite), (b, b_infinite)] = points[..] else {
        return;
    };
    let branch = match (a_infinite, b_infinite) {
        (true, true) => "bls12 g2 add of two points at infinity",
        (true, false) | (false, true) => "bls12 g2 add with one point at infinity",
        _ if a == b => "bls12 g2 add of a point to itself",
        _ if a[..128] == b[..128] => "bls12 g2 add of opposite points",
        _ => "bls12 g2 add of distinct points",
    };
    take(branch, None);
}

/// The branches of the maps to G2 and G1 (`src/bls12_twist.rs`, `src/bls12_g1.rs`) a call
/// without padding takes, from its bytes with blst: an element at or above p, then the SWU map's
/// exceptional denominator Z²u⁴ + Zu² = 0, or whether g(x1) is a square.
fn map_branches(op: Op, arguments: &[u8], take: &mut impl FnMut(&str, Option<&[u8]>)) {
    use blst::{
        blst_fp, blst_fp_add, blst_fp_from_bendian, blst_fp_from_uint64, blst_fp_inverse,
        blst_fp_mul, blst_fp_sqrt, blst_fp2, blst_fp2_add, blst_fp2_inverse, blst_fp2_mul,
        blst_fp2_sqrt,
    };

    let rejected: Option<&[u8]> = Some(&[REJECTED]);
    let name = if op == Op::Bls12MapFp2ToG2 {
        "bls12 map fp2 to g2"
    } else {
        "bls12 map fp to g1"
    };
    let elements: Option<Vec<blst_fp>> = arguments.chunks_exact(64).map(bls12_element).collect();
    let Some(elements) = elements else {
        return take(&format!("{name} with an element at or above p"), rejected);
    };
    let small = |value: u64| {
        let mut out = blst_fp::default();
        // SAFETY: 6 readable limbs and a writable element.
        unsafe { blst_fp_from_uint64(&mut out, [value, 0, 0, 0, 0, 0].as_ptr()) };
        out
    };
    let square = if op == Op::Bls12MapFp2ToG2 {
        let minus = |value: u64| {
            let mut out = blst_fp::default();
            // SAFETY: live elements.
            unsafe { blst::blst_fp_cneg(&mut out, &small(value), true) };
            out
        };
        let (a, b, z) = (
            blst_fp2 {
                fp: [small(0), small(240)],
            },
            blst_fp2 {
                fp: [small(1012), small(1012)],
            },
            blst_fp2 {
                fp: [minus(2), minus(1)],
            },
        );
        let u = blst_fp2 {
            fp: [elements[0], elements[1]],
        };
        let mul = |a: &blst_fp2, b: &blst_fp2| {
            let mut out = blst_fp2::default();
            // SAFETY: live elements.
            unsafe { blst_fp2_mul(&mut out, a, b) };
            out
        };
        let sum = |a: &blst_fp2, b: &blst_fp2| {
            let mut out = blst_fp2::default();
            // SAFETY: live elements.
            unsafe { blst_fp2_add(&mut out, a, b) };
            out
        };
        let z_u2 = mul(&z, &mul(&u, &u));
        let denominator = sum(&mul(&z_u2, &z_u2), &z_u2);
        if denominator == blst_fp2::default() {
            return take(
                &format!("{name} at a root of the exceptional denominator"),
                None,
            );
        }
        let mut inverse = blst_fp2::default();
        let mut inverse_a = blst_fp2::default();
        let mut root = blst_fp2::default();
        // SAFETY: live elements.
        unsafe {
            blst_fp2_inverse(&mut inverse, &denominator);
            blst_fp2_inverse(&mut inverse_a, &a);
        }
        let one = blst_fp2 {
            fp: [small(1), small(0)],
        };
        let mut minus_b = blst_fp2::default();
        // SAFETY: live elements.
        unsafe { blst::blst_fp2_cneg(&mut minus_b, &b, true) };
        let x1 = mul(&mul(&minus_b, &inverse_a), &sum(&one, &inverse));
        let gx1 = sum(&mul(&sum(&mul(&x1, &x1), &a), &x1), &b);
        // SAFETY: live elements.
        unsafe { blst_fp2_sqrt(&mut root, &gx1) }
    } else {
        let constant = |hex: &str| {
            let bytes = primitives::hex::decode(hex).expect("hex");
            let mut out = blst_fp::default();
            // SAFETY: 48 readable bytes and a writable element.
            unsafe { blst_fp_from_bendian(&mut out, bytes.as_ptr()) };
            out
        };
        let a = constant(
            "00144698a3b8e9433d693a02c96d4982b0ea985383ee66a8d8e8981aefd881ac98936f8da0e0f97f5cf428082d584c1d",
        );
        let b = constant(
            "12e2908d11688030018b12e8753eee3b2016c1f0f24f4070a0b9c14fcef35ef55a23215a316ceaa5d1cc48e98e172be0",
        );
        let u = elements[0];
        let mul = |a: &blst_fp, b: &blst_fp| {
            let mut out = blst_fp::default();
            // SAFETY: live elements.
            unsafe { blst_fp_mul(&mut out, a, b) };
            out
        };
        let sum = |a: &blst_fp, b: &blst_fp| {
            let mut out = blst_fp::default();
            // SAFETY: live elements.
            unsafe { blst_fp_add(&mut out, a, b) };
            out
        };
        let z_u2 = mul(&small(11), &mul(&u, &u));
        let denominator = sum(&mul(&z_u2, &z_u2), &z_u2);
        if denominator == blst_fp::default() {
            return take(
                &format!("{name} at a root of the exceptional denominator"),
                None,
            );
        }
        let mut inverse = blst_fp::default();
        let mut inverse_a = blst_fp::default();
        let mut minus_b = blst_fp::default();
        let mut root = blst_fp::default();
        // SAFETY: live elements.
        unsafe {
            blst_fp_inverse(&mut inverse, &denominator);
            blst_fp_inverse(&mut inverse_a, &a);
            blst::blst_fp_cneg(&mut minus_b, &b, true);
        }
        let x1 = mul(&mul(&minus_b, &inverse_a), &sum(&small(1), &inverse));
        let gx1 = sum(&mul(&sum(&mul(&x1, &x1), &a), &x1), &b);
        // SAFETY: live elements.
        unsafe { blst_fp_sqrt(&mut root, &gx1) }
    };
    let branch = if square {
        "where g(x1) is a square"
    } else {
        "where g(x1) is not a square"
    };
    take(&format!("{name} {branch}"), None);
}

/// The branches of `src/kzg.rs` a call of `C ‖ z ‖ y ‖ π` takes, in its order, from its bytes
/// with blst, independently of the arm under test, and the host arm's output.
fn kzg_branches(arguments: &[u8], output: &[u8], take: &mut impl FnMut(&str, Option<&[u8]>)) {
    use blst::{
        BLST_ERROR, blst_p1, blst_p1_add_or_double, blst_p1_affine, blst_p1_affine_in_g1,
        blst_p1_affine_is_inf, blst_p1_cneg, blst_p1_from_affine, blst_p1_generator,
        blst_p1_is_equal, blst_p1_is_inf, blst_p1_mult, blst_p1_uncompress,
    };

    let fails: Option<&[u8]> = Some(&[OK, 0]);
    if output == [OK, 0] {
        take("kzg proof that fails", None);
    }
    // The point a 48-byte encoding decodes to, or `Err` with the branch's name when it does not
    // decode or is outside G1.
    let point = |bytes: &[u8], name: &str| -> Result<blst_p1, String> {
        let mut affine = blst_p1_affine::default();
        let mut point = blst_p1::default();
        // SAFETY: 48 readable bytes and writable points. blst flags (0, ±2) as outside G1 but
        // decodes it, as ziskos does.
        unsafe {
            if !matches!(
                blst_p1_uncompress(&mut affine, bytes.as_ptr()),
                BLST_ERROR::BLST_SUCCESS | BLST_ERROR::BLST_POINT_NOT_IN_GROUP
            ) {
                return Err(format!("kzg with a {name} that does not decode"));
            }
            if !blst_p1_affine_is_inf(&affine) && !blst_p1_affine_in_g1(&affine) {
                return Err(format!("kzg with a {name} outside G1"));
            }
            blst_p1_from_affine(&mut point, &affine);
        }
        Ok(point)
    };
    let r =
        primitives::hex::decode("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001")
            .expect("hex");
    let (commitment, rest) = arguments.split_at(48);
    let (z, rest) = rest.split_at(32);
    let (y, proof) = rest.split_at(32);
    let c = match point(commitment, "commitment") {
        Ok(c) => c,
        Err(branch) => return take(&branch, fails),
    };
    if z >= &r[..] {
        return take("kzg with z at or above r", fails);
    }
    if y >= &r[..] {
        return take("kzg with y at or above r", fails);
    }
    let pi = match point(proof, "proof") {
        Ok(pi) => pi,
        Err(branch) => return take(&branch, fails),
    };
    let times = |point: &blst_p1, k: &[u8]| -> blst_p1 {
        let mut little_endian = k.to_vec();
        little_endian.reverse();
        let mut out = blst_p1::default();
        // SAFETY: a live point and 32 scalar bytes.
        unsafe { blst_p1_mult(&mut out, point, little_endian.as_ptr(), 256) };
        out
    };
    let plus = |a: &blst_p1, b: &blst_p1| -> blst_p1 {
        let mut out = blst_p1::default();
        // SAFETY: live points.
        unsafe { blst_p1_add_or_double(&mut out, a, b) };
        out
    };
    // SAFETY: live points.
    let at_infinity = |point: &blst_p1| unsafe { blst_p1_is_inf(point) };
    let zero = |scalar: &[u8]| scalar.iter().all(|byte| *byte == 0);
    if zero(y) {
        take("kzg with y = 0", None);
    }
    if zero(z) {
        take("kzg with z = 0", None);
    }
    if at_infinity(&c) && !zero(y) {
        take("kzg with the commitment at infinity and y nonzero", None);
    }
    if at_infinity(&pi) {
        take("kzg with the proof at infinity", None);
    }
    // SAFETY: blst's generator is a static point.
    let mut minus_y = times(unsafe { &*blst_p1_generator() }, y);
    // SAFETY: a live point.
    unsafe { blst_p1_cneg(&mut minus_y, true) };
    let c_minus_y = plus(&c, &minus_y);
    let z_pi = times(&pi, z);
    if !at_infinity(&c) && !zero(y) && at_infinity(&c_minus_y) {
        take("kzg with C - [y]G1 at infinity", None);
    }
    // SAFETY: live points.
    if !at_infinity(&z_pi) && unsafe { blst_p1_is_equal(&c_minus_y, &z_pi) } {
        take("kzg with C - [y]G1 = [z]pi", None);
    }
    let left = plus(&c_minus_y, &z_pi);
    match (at_infinity(&left), at_infinity(&pi)) {
        (true, false) => take(
            "kzg with C - [y]G1 + [z]pi at infinity and the proof finite",
            fails,
        ),
        (false, true) => take(
            "kzg with the proof at infinity and C - [y]G1 + [z]pi finite",
            fails,
        ),
        (true, true) => take("kzg with both G1 points at infinity", Some(&[OK, 1])),
        (false, false) if output == [OK, 1] => {
            take("kzg proof that verifies with both G1 points finite", None)
        }
        _ => {}
    }
}

/// The branches a call takes, from its bytes and the host arm's output.
fn branches(call: &[u8], output: &[u8]) -> Vec<String> {
    let (op, arguments) = match call.split_first() {
        Some((byte, arguments)) => (Op::from_byte(*byte).expect("a known op"), arguments),
        None => panic!("an empty call"),
    };
    assert_ne!(output, [crypto::ops::MALFORMED], "a malformed {op:?} call");
    let mut taken = vec![format!("method {}", op.name())];
    let mut take = |branch: &str, expected: Option<&[u8]>| {
        if let Some(expected) = expected {
            assert_eq!(output, expected, "{op:?} call taking `{branch}`");
        }
        taken.push(branch.to_string());
    };
    let rejected: Option<&[u8]> = Some(&[REJECTED]);

    // One pair takes the validation-only path (`bn254_one_pair`, `bls12_one_pair`), or none at
    // all for two points at infinity. Two finite valid points never pair to 1, and a point at
    // infinity always does.
    let one_pair = match op {
        Op::Bn254Pairing => Some(("bn254", BN254_PAIR_LEN, 64)),
        Op::Bls12Pairing => Some(("bls12", BLS12_PAIR_LEN, 128)),
        _ => None,
    };
    if let Some((curve, length, g1_length)) = one_pair
        && arguments.len() == length
    {
        let (g1, g2) = arguments.split_at(g1_length);
        let (g1_infinite, g2_infinite) = (
            g1.iter().all(|byte| *byte == 0),
            g2.iter().all(|byte| *byte == 0),
        );
        if g1_infinite && g2_infinite {
            take(
                &format!("{curve} pairing of one pair of two points at infinity"),
                Some(&[OK, 1][..]),
            );
        } else if output == [REJECTED] {
            take(
                &format!("{curve} pairing of one pair with an invalid point"),
                None,
            );
        } else if g1_infinite || g2_infinite {
            take(
                &format!("{curve} pairing of one pair with a point at infinity"),
                Some(&[OK, 1][..]),
            );
        } else {
            take(
                &format!("{curve} pairing of one pair of finite points"),
                Some(&[OK, 0][..]),
            );
        }
    }

    // Several pairs take the Miller loop over the finite ones (`src/bn254_pairing.rs`), or none
    // when every pair has a point at infinity.
    if op == Op::Bn254Pairing
        && arguments.len() > BN254_PAIR_LEN
        && arguments.len().is_multiple_of(BN254_PAIR_LEN)
    {
        let pairs = arguments.as_chunks::<BN254_PAIR_LEN>().0;
        let at_infinity = |pair: &[u8; BN254_PAIR_LEN]| {
            pair[..64].iter().all(|byte| *byte == 0) || pair[64..].iter().all(|byte| *byte == 0)
        };
        let skipped = pairs.iter().filter(|pair| at_infinity(pair)).count();
        if output == [REJECTED] {
            take("bn254 pairing of several pairs with an invalid point", None);
            if HostCrypto.bn254_pairing_check(&pairs[0]).is_some() {
                take(
                    "bn254 pairing of several pairs with an invalid point after a valid pair",
                    None,
                );
            }
        } else if skipped == pairs.len() {
            take(
                "bn254 pairing of several pairs, each with a point at infinity",
                Some(&[OK, 1][..]),
            );
        } else {
            if skipped > 0 {
                take(
                    "bn254 pairing of several pairs, some with a point at infinity",
                    None,
                );
            }
            if output == [OK, 1] {
                take("bn254 pairing of several pairs that pair to 1", None);
            } else {
                take(
                    "bn254 pairing of several pairs that do not pair to 1",
                    Some(&[OK, 0][..]),
                );
            }
        }
    }

    match op {
        Op::Keccak256 if arguments.is_empty() => {
            let expected = [&[OK][..], &KECCAK_EMPTY.0, &KECCAK_EMPTY.0].concat();
            take("keccak256 of no data", Some(expected.as_slice()));
        }
        Op::Keccak256 => {
            let hash = HostCrypto.keccak256(arguments);
            let expected = [&[OK][..], &hash.0, &hash.0].concat();
            take("method keccak256", Some(expected.as_slice()));
            // Below 192 bytes (`KECCAK_ROUTINE_MIN_LEN` in src/zisk.rs) our sponge
            // (`parts::keccak256`) copies the first block into its zero state and XORs the padded
            // tail after it; from there on the ZisK library's routine absorbs. The data sits at
            // offset 1 of the call, an address 1 mod 8 on ZisK, and a block is 136 bytes, so the
            // routine reads every block after the first misaligned.
            let padding = match arguments.len() % 136 {
                0 => "whose padding is a block of its own",
                135 => "with both padding bits in one byte",
                _ => "",
            };
            if arguments.len() < 192 {
                if arguments.len() < 136 {
                    take("keccak256 shorter than a block", None);
                } else {
                    take("keccak256 of a whole block on our sponge", None);
                }
                if !padding.is_empty() {
                    take(&format!("keccak256 {padding}, on our sponge"), None);
                }
            } else {
                take("keccak256 on the library's routine", None);
                if arguments.len() >= 2 * 136 {
                    take(
                        "keccak256 on the library's routine with a block after the first",
                        None,
                    );
                }
                if !padding.is_empty() {
                    take(
                        &format!("keccak256 on the library's routine {padding}"),
                        None,
                    );
                }
            }
        }
        Op::Bn254Pairing if arguments.is_empty() => {
            take("bn254 pairing of no pair", Some(&[OK, 1][..]))
        }
        Op::Bn254Pairing if !arguments.len().is_multiple_of(BN254_PAIR_LEN) => {
            take("bn254 pairing length not a multiple of 192", rejected)
        }
        Op::Bn254Pairing => {
            let outside = arguments
                .as_chunks::<BN254_PAIR_LEN>()
                .0
                .iter()
                .any(|pair| twist_point_outside_subgroup(&pair[64..]));
            if outside {
                take(
                    "bn254 pairing with a G2 point on the twist outside the subgroup",
                    rejected,
                );
            }
        }
        Op::Bls12G1Msm | Op::Bls12G2Msm | Op::Bls12Pairing => {
            let (name, pair) = match op {
                Op::Bls12G1Msm => ("bls12 g1 msm", BLS12_G1_MSM_PAIR_LEN),
                Op::Bls12G2Msm => ("bls12 g2 msm", BLS12_G2_MSM_PAIR_LEN),
                _ => ("bls12 pairing", BLS12_PAIR_LEN),
            };
            if arguments.is_empty() {
                take(&format!("{name} of no pair"), rejected);
            } else if !arguments.len().is_multiple_of(pair) {
                take(&format!("{name} length not a multiple of {pair}"), rejected);
            } else {
                let point_end = match op {
                    Op::Bls12G1Msm => 128,
                    _ => 256,
                };
                for bytes in arguments.chunks_exact(pair) {
                    if op == Op::Bls12Pairing {
                        if padding_set(&bytes[..128]) {
                            take("bls12 pairing with a padding byte set in G1", rejected);
                        }
                        if padding_set(&bytes[128..]) {
                            take("bls12 pairing with a padding byte set in G2", rejected);
                        }
                    } else if padding_set(&bytes[..point_end]) {
                        take(&format!("{name} with a padding byte set"), rejected);
                    }
                }
                if op == Op::Bls12G2Msm && output != [REJECTED] {
                    g2_msm_branches(arguments, output, &mut take);
                }
                if op == Op::Bls12G2Msm && output == [REJECTED] {
                    g2_msm_rejections(arguments, &mut take);
                }
                if op == Op::Bls12Pairing {
                    bls12_pairing_branches(arguments, output, &mut take);
                }
            }
        }
        Op::Modexp => {
            let length = |at: usize| {
                usize::try_from(u32::from_be_bytes(
                    arguments[at..at + 4].try_into().unwrap(),
                ))
                .unwrap()
            };
            let lengths = [length(0), length(4), length(8)];
            if lengths.iter().any(|length| *length > MODEXP_MAX_LEN) {
                take("modexp with an operand over MODEXP_MAX_LEN", rejected);
            } else if lengths[2] == 0 {
                take("modexp with an empty modulus", Some(&[OK][..]));
            } else {
                // The path follows the modulus without its leading zeros (`modexp384`): four
                // limbs on arith256_mod up to 32 bytes, six on arith384_mod up to 48, then the
                // power by the exponent's bit length.
                let base = &arguments[12..12 + lengths[0]];
                let exponent = &arguments[12 + lengths[0]..12 + lengths[0] + lengths[1]];
                let modulus = &arguments[12 + lengths[0] + lengths[1]..];
                let significant: Vec<u8> = modulus
                    .iter()
                    .copied()
                    .skip_while(|byte| *byte == 0)
                    .collect();
                match significant.len() {
                    0 => take("modexp with a zero modulus", None),
                    1 if significant == [1] => take("modexp with a modulus of 1", None),
                    width @ 1..=48 => {
                        let (syscall, limb_bytes) = if width <= 32 {
                            ("arith256_mod", 32)
                        } else {
                            ("arith384_mod", 48)
                        };
                        take(&format!("modexp on {syscall}"), None);
                        if lengths[0] > limb_bytes {
                            take(
                                &format!("modexp on {syscall} with a base over {limb_bytes} bytes"),
                                None,
                            );
                        }
                        let reduced = bigint::rem(
                            &bigint::from_be_bytes(base),
                            &bigint::from_be_bytes(modulus),
                        );
                        let bits = bigint::bit_length(&bigint::from_be_bytes(exponent));
                        // The base is reduced only once the power runs, and a base of at most one
                        // chunk only when it is not already below the modulus.
                        if bits > 0 && significant != [1] && lengths[0] <= limb_bytes {
                            let below = bigint::compare(
                                &bigint::from_be_bytes(base),
                                &bigint::from_be_bytes(modulus),
                            ) == std::cmp::Ordering::Less;
                            take(
                                &format!(
                                    "modexp on {syscall} with a base of one chunk {} the modulus",
                                    if below { "below" } else { "not below" }
                                ),
                                None,
                            );
                        }
                        if bits == 0 {
                            take("modexp below 2^384 with a zero exponent", None);
                        } else if reduced.is_empty() || reduced == [1] {
                            take("modexp below 2^384 with a base of 0 or 1", None);
                        } else if bits == 1 {
                            take("modexp below 2^384 with an exponent of 1", None);
                        } else {
                            let power = match bits {
                                ..16 => "bit by bit",
                                16..85 => "in 2-bit windows",
                                _ => "in 4-bit windows",
                            };
                            take(&format!("modexp on {syscall} {power}"), None);
                        }
                    }
                    _ => {
                        // The long path (`modexp_long`): any parity, the base reduced when it is
                        // not below the modulus, then the power by the exponent's bit length.
                        take("modexp on the long path", None);
                        if significant.last().is_some_and(|byte| byte % 2 == 0) {
                            take("modexp on the long path with an even modulus", None);
                        }
                        let bits = bigint::bit_length(&bigint::from_be_bytes(exponent));
                        if bits == 0 {
                            take("modexp on the long path with a zero exponent", None);
                        } else {
                            let base_value = bigint::from_be_bytes(base);
                            let modulus_value = bigint::from_be_bytes(modulus);
                            if bigint::compare(&base_value, &modulus_value)
                                != std::cmp::Ordering::Less
                            {
                                take("modexp on the long path with a base to reduce", None);
                            }
                            let reduced = bigint::rem(&base_value, &modulus_value);
                            if reduced.len() > 1 || reduced.first().is_some_and(|limb| *limb > 1) {
                                let power = match bits {
                                    ..16 => "bit by bit",
                                    16..85 => "in 2-bit windows",
                                    _ => "in 4-bit windows",
                                };
                                take(&format!("modexp on the long path {power}"), None);
                                // From 16 exponent bits an odd modulus takes Montgomery products
                                // (`modexp_routed`): written out for two words
                                // (`Montgomery::multiply2`), in loops above
                                // (`Montgomery::multiply`). An even modulus keeps a hinted
                                // division per product.
                                let words = significant.len().div_ceil(32);
                                let odd = significant.last().is_some_and(|byte| byte % 2 == 1);
                                if bits >= 16 && odd && words == 2 {
                                    take(
                                        "modexp on the long path by Montgomery products written out for two words",
                                        None,
                                    );
                                } else if bits >= 16 && odd {
                                    take(
                                        "modexp on the long path by Montgomery products on more than two words",
                                        None,
                                    );
                                } else if bits >= 16 {
                                    take(
                                        "modexp on the long path by hinted divisions in windows",
                                        None,
                                    );
                                }
                                if output
                                    .get(1..)
                                    .is_some_and(|bytes| bytes.iter().all(|b| *b == 0))
                                    && output.first() == Some(&OK)
                                {
                                    take("modexp on the long path whose power reaches zero", None);
                                }
                            }
                        }
                    }
                }
            }
        }
        Op::Blake2f => {
            // The ZisK arm runs whole groups of ten rounds, then the remainder
            // (`blake2b_round`).
            let rounds = u32::from_be_bytes(arguments[..4].try_into().unwrap());
            match (rounds / 10, rounds % 10) {
                (0, 0) => take("blake2f with no round", None),
                (0, _) => take("blake2f with fewer rounds than one group of ten", None),
                (_, 0) => take("blake2f with whole groups of ten only", None),
                _ => take("blake2f with whole groups of ten and a remainder", None),
            }
        }
        Op::Secp256k1Recover if arguments.last().is_some_and(|id| *id > 1) => {
            take("secp256k1 recover with recovery id above 1", rejected)
        }
        Op::Secp256k1Recover => recovery_branches(arguments, output, &mut take),
        Op::Bn254Add | Op::Bn254Mul => bn254_branches(op, arguments, output, &mut take),
        Op::Secp256r1Verify => {
            let coordinate_at_or_above_p = arguments.len() == 160
                && [&arguments[96..128], &arguments[128..160]]
                    .iter()
                    .any(|coordinate| *coordinate >= &P256_P[..]);
            if coordinate_at_or_above_p {
                take(
                    "secp256r1 verify with a key coordinate at or above p",
                    Some(&[OK, 0][..]),
                );
            }
            if output == [OK, 0] {
                take("secp256r1 verify that fails", None);
            }
        }
        Op::KzgPointEvaluation => kzg_branches(arguments, output, &mut take),
        Op::Bls12G1Add if padding_set(arguments) => {
            take("bls12 g1 add with a padding byte set", rejected)
        }
        Op::Bls12G2Add if padding_set(arguments) => {
            take("bls12 g2 add with a padding byte set", rejected)
        }
        Op::Bls12MapFpToG1 if padding_set(arguments) => {
            take("bls12 map fp to g1 with a padding byte set", rejected)
        }
        Op::Bls12MapFp2ToG2 if padding_set(arguments) => {
            take("bls12 map fp2 to g2 with a padding byte set", rejected)
        }
        Op::Bls12G2Add => g2_add_branches(arguments, &mut take),
        Op::Bls12MapFp2ToG2 | Op::Bls12MapFpToG1 => map_branches(op, arguments, &mut take),
        Op::Sha256 => {
            // ZisK's routine (`zkvm_sha256`, src/zisk.rs) pads the tail after the last whole
            // block: within the tail's block below 56 bytes, over one more block from 56 to 63,
            // and in a block of its own after a multiple of 64 (no data included).
            let tail = match arguments.len() % 64 {
                0 => "whose padding is a block of its own",
                1..=55 => "whose padding fits after the tail",
                _ => "whose tail needs one more block for the padding",
            };
            take(&format!("sha256 {tail}"), None);
        }
        Op::Keccak256Parts | Op::Sha256Parts => {
            let placed = parts_of(call);
            let parts: Vec<&[u8]> = placed.iter().map(|(_, part)| *part).collect();
            let joined = parts.concat();
            let (name, block, hash) = if op == Op::Keccak256Parts {
                ("keccak256_parts", 136, HostCrypto.keccak256(&joined))
            } else {
                ("sha256_parts", 64, HostCrypto.sha256(&joined))
            };
            let expected = [&[OK][..], &hash.0].concat();
            take(&format!("method {name}"), Some(expected.as_slice()));
            if parts.is_empty() {
                take(&format!("{name} of no part"), None);
            }
            // The pending buffer hands keccak's sponge only 8-aligned blocks, so every block
            // after the first is XORed where it lies.
            if op == Op::Keccak256Parts {
                if joined.len() < block {
                    take("keccak256_parts shorter than a block", None);
                } else if joined.len() >= 2 * block {
                    take(
                        "keccak256_parts with a block after the first, read in place",
                        None,
                    );
                }
            }
            if parts.iter().any(|part| part.is_empty()) {
                take(&format!("{name} with an empty part"), None);
            }
            // Where each part starts and ends in the message, as the sponge sees it: bytes
            // wait in the pending block until it fills, then whole blocks go straight in when
            // their address is 8-aligned and through the pending buffer otherwise. ziskos hands
            // the guest its input at INPUT_ADDR + INPUT_INITIAL_OFFSET + 8, an 8-aligned address
            // (`zisklib/lib/zkvm_io.rs`, `zkvm_standard_input`), and the crypto-test guest hashes
            // the parts where they lie in it, so a byte's offset in the call mod 8 is its
            // address mod 8 on ZisK.
            let mut at = 0usize;
            for (offset, part) in &placed {
                let end = at + part.len();
                let pending = at % block;
                let completes = pending > 0 && end >= at - pending + block;
                if completes {
                    take(
                        &format!("{name} with a part completing a pending block"),
                        None,
                    );
                }
                let first_full = if pending > 0 {
                    at - pending + block
                } else {
                    at
                };
                if end >= first_full + block {
                    // Blocks are multiples of 8 bytes, so every whole block of a part has the
                    // alignment of its first.
                    if (offset + first_full - at).is_multiple_of(8) {
                        take(&format!("{name} with a whole block read in place"), None);
                    } else {
                        take(
                            &format!("{name} with a whole block copied before it is read"),
                            None,
                        );
                    }
                }
                at = end;
            }
            if joined.len().is_multiple_of(block) {
                take(&format!("{name} whose padding is a block of its own"), None);
            }
            if op == Op::Keccak256Parts && joined.len() % block == block - 1 {
                take(&format!("{name} with both padding bits in one byte"), None);
            }
            if op == Op::Sha256Parts && joined.len() % block > block - 9 {
                take(&format!("{name} whose length needs one more block"), None);
            }
        }
        _ => {}
    }

    assert!(
        output.len() <= OUTPUT_MAX,
        "{op:?} output of {} bytes",
        output.len()
    );
    if output.first().is_some_and(|status| status & DIGESTED != 0) {
        take("output longer than 256 bytes", None);
    } else {
        take("output at most 256 bytes", None);
    }
    taken
}

#[test]
fn crypto_test_vectors_reach_every_zisk_crypto_branch() {
    let calls = support::crypto_test_calls();
    let mut covered = BTreeSet::new();
    for (_, _, call) in &calls {
        covered.extend(branches(call, &run(&HostCrypto, call)));
    }
    let required: Vec<String> = Op::ALL
        .iter()
        .map(|op| format!("method {}", op.name()))
        .chain(CHECK_BRANCHES.iter().map(|branch| branch.to_string()))
        .collect();
    let missing: Vec<&String> = required
        .iter()
        .filter(|branch| !covered.contains(*branch))
        .collect();
    assert!(
        missing.is_empty(),
        "{} crypto-test calls miss these ZisK arm branches: {missing:?}",
        calls.len()
    );
}

#[test]
fn padding_is_read_per_field_element() {
    let mut point = [0u8; 128];
    assert!(!padding_set(&point));
    point[64 + 15] = 1;
    assert!(padding_set(&point));
    point[64 + 15] = 0;
    point[64 + 16] = 1;
    assert!(!padding_set(&point));
}
