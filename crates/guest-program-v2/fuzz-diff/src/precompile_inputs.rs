//! Call data for the 18 precompiles of Amsterdam, shaped around the edges their implementations
//! branch on: lengths at and around every length check and hash block, encodings at and past
//! the field moduli, points off the curve and off the subgroup, infinity on either side, scalars
//! at the group orders and the GLV split, and true pairing products, which a random input never
//! is.
//!
//! The BN254, MODEXP and BLS12-381 generators are ported from the differential fuzzers of
//! github.com/lambdaclass/ethrex (`test/tests/crypto/difffuzz_bn254.rs`, `difffuzz_crypto.rs`,
//! `difffuzz_bls_crypto.rs` and `test/tests/levm/difffuzz_bls.rs`). Their reference models stay
//! behind: here the three oracles are the reference. Added to them: MODEXP inversion triples,
//! `base^(p-2) mod p` for the primes of BN254, secp256k1, P-256 and BLS12-381 and near misses,
//! common shapes of MODEXP calls; and the edges of ECRECOVER, P256VERIFY, BLAKE2F, POINT_EVALUATION
//! and the hashes.
//!
//! The point pools are built once from a fixed seed, so a case stays a function of its own
//! stream; each case draws from them and multiplies by scalars of its own.

use std::sync::OnceLock;

use ark_bn254::{Fq, Fq2, Fr, G1Affine, G1Projective, G2Affine};
use ark_ec::scalar_mul::glv::GLVConfig;
use ark_ec::{AffineRepr, CurveGroup};
use ark_ff::{AdditiveGroup, BigInt, BigInteger, PrimeField, Zero};
use blst::{
    blst_bendian_from_fp, blst_fp, blst_fp_add, blst_fp_from_bendian, blst_fp_mul, blst_fp_sqr,
    blst_fp_sqrt, blst_fp2, blst_fp2_add, blst_fp2_mul, blst_fp2_sqr, blst_fp2_sqrt, blst_p1,
    blst_p1_affine, blst_p1_affine_in_g1, blst_p1_cneg, blst_p1_from_affine, blst_p1_generator,
    blst_p1_mult, blst_p1_to_affine, blst_p2, blst_p2_affine, blst_p2_affine_in_g2,
    blst_p2_from_affine, blst_p2_generator, blst_p2_mult, blst_p2_to_affine,
};
use evm::precompiles::Precompile;

use crate::case::SECP256K1N;
use crate::rng::Rng;

/// The call data of one call to `precompile`.
pub fn input(rng: &mut Rng, precompile: Precompile) -> Vec<u8> {
    let mut data = match precompile {
        Precompile::Ecrecover => ecrecover(rng),
        Precompile::Sha256 | Precompile::Ripemd160 | Precompile::Identity => hashed(rng),
        Precompile::Modexp => modexp(rng),
        Precompile::Bn254Add => [bn254_g1(rng), bn254_g1(rng)].concat(),
        Precompile::Bn254Mul => [&bn254_g1(rng)[..], &bn254_scalar(rng)].concat(),
        Precompile::Bn254Pairing => bn254_pairing(rng),
        Precompile::Blake2f => blake2f(rng),
        Precompile::PointEvaluation => point_evaluation(rng),
        Precompile::Bls12G1Add => [bls_g1(rng), bls_g1(rng)].concat(),
        Precompile::Bls12G1Msm => bls_msm(rng, false),
        Precompile::Bls12G2Add => [bls_g2(rng), bls_g2(rng)].concat(),
        Precompile::Bls12G2Msm => bls_msm(rng, true),
        Precompile::Bls12Pairing => bls_pairing(rng),
        Precompile::Bls12MapFpToG1 => bls_fp(rng).to_vec(),
        Precompile::Bls12MapFp2ToG2 => [bls_fp(rng), bls_fp(rng)].concat(),
        Precompile::P256Verify => p256verify(rng),
    };
    // Now and then the wrong length: cut short (BN254 and ECRECOVER read zeros past the end;
    // everything else checks the length), or longer.
    match rng.below(100) {
        0 | 1 if !data.is_empty() => data.truncate(rng.index(data.len())),
        2 => {
            let extra = rng.range(1, 64) as usize;
            data.extend(rng.bytes(extra));
        }
        _ => {}
    }
    data
}

fn word(value: u64) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}

fn flip_bits(rng: &mut Rng, data: &mut [u8]) {
    if data.is_empty() {
        return;
    }
    for _ in 0..rng.range(1, 3) {
        let at = rng.index(data.len());
        data[at] ^= 1 << rng.below(8);
    }
}

/// `value + addend` over 32 big-endian bytes, `None` past 2^256.
fn add_be(value: &[u8; 32], addend: &[u8; 32]) -> Option<[u8; 32]> {
    let mut sum = [0u8; 32];
    let mut carry = 0u16;
    for index in (0..32).rev() {
        let total = u16::from(value[index]) + u16::from(addend[index]) + carry;
        sum[index] = total as u8;
        carry = total >> 8;
    }
    (carry == 0).then_some(sum)
}

// ------------------------------------------------------------------ ECRECOVER, hashes, BLAKE2F

const SIGNING_KEYS: [[u8; 32]; 3] = [[0x11; 32], [0x5a; 32], [0xc3; 32]];

/// `hash ‖ v ‖ r ‖ s`: a valid signature, then one of its fields at an edge. High `s` stays
/// valid for the precompile.
fn ecrecover(rng: &mut Rng) -> Vec<u8> {
    let hash = rng.word();
    let key = k256::ecdsa::SigningKey::from_slice(rng.pick(&SIGNING_KEYS))
        .expect("a valid secp256k1 key");
    let (signature, recovery) = key.sign_prehash_recoverable(&hash);
    let bytes = signature.to_bytes();
    let mut r = [0u8; 32];
    let mut s = [0u8; 32];
    r.copy_from_slice(&bytes[..32]);
    s.copy_from_slice(&bytes[32..]);
    let mut v = word(27 + u64::from(recovery.is_y_odd()));
    let order = primitives::U256::from_be_bytes(&SECP256K1N);
    match rng.below(14) {
        0..=4 => {}
        5 => {
            s = order
                .wrapping_sub(primitives::U256::from_be_bytes(&s))
                .to_be_bytes();
            v[31] ^= 27 ^ 28;
        }
        6 => v = word(*rng.pick(&[0, 1, 26, 29, 35, 255])),
        7 => v[rng.index(31)] = 1,
        8 => r = [0; 32],
        9 => s = [0; 32],
        10 => r = add_be(&SECP256K1N, &word(rng.below(3))).unwrap_or([0xff; 32]),
        11 => s = add_be(&SECP256K1N, &word(rng.below(3))).unwrap_or([0xff; 32]),
        12 => r = rng.word(),
        _ => flip_bits(rng, &mut s),
    }
    [&hash[..], &v, &r, &s].concat()
}

/// SHA256, RIPEMD160 and IDENTITY input: at and around the 32-byte words gas counts and the
/// 64-byte blocks both hashes compress, where the padding fits or spills into a block of its
/// own (55 and 56 bytes into a block).
fn hashed(rng: &mut Rng) -> Vec<u8> {
    let length = match rng.below(4) {
        0 => *rng.pick(&[
            0usize, 1, 31, 32, 33, 55, 56, 63, 64, 65, 119, 120, 127, 128, 129,
        ]),
        1 => 64 * rng.range(1, 8) as usize + *rng.pick(&[0usize, 55, 56, 63]),
        2 => rng.below(1_200) as usize,
        _ => rng.below(100) as usize,
    };
    let mut data = rng.bytes(length);
    if rng.chance(10) {
        data.fill(*rng.pick(&[0x00, 0xff, 0x80]));
    }
    data
}

/// EIP-152's 213 bytes: rounds (big-endian), state, message, offsets and the final flag. The
/// flag must be 0 or 1; the rounds run from none to more than any gas pays for.
fn blake2f(rng: &mut Rng) -> Vec<u8> {
    let rounds: u32 = match rng.below(10) {
        0 => 0,
        1 => 1,
        2..=4 => 12,
        5 | 6 => rng.below(2_000) as u32,
        7 => rng.range(2_000, 200_000) as u32,
        8 => rng.range(1 << 24, u64::from(u32::MAX)) as u32,
        _ => u32::MAX,
    };
    let mut data = rounds.to_be_bytes().to_vec();
    data.extend(rng.bytes(208));
    data.push(match rng.below(10) {
        0..=3 => 0,
        4..=7 => 1,
        8 => 2,
        _ => rng.next_u64() as u8,
    });
    data
}

// ------------------------------------------------------------------ MODEXP

/// A big-endian value of `len` bytes with a structured shape (ported).
fn shaped(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut value = rng.bytes(len);
    if len == 0 {
        return value;
    }
    match rng.below(10) {
        0 => value.fill(0),
        1 => value.fill(0xff),
        2 => {
            // A small value padded with leading zeros to the full length.
            value.fill(0);
            value[len - 1] = rng.next_u64() as u8;
            if len >= 2 {
                value[len - 2] = rng.next_u64() as u8;
            }
        }
        3 => {
            // 2^k - 1, 2^k or 2^k + 1.
            value.fill(0);
            let k = rng.index(8 * len);
            value[len - 1 - k / 8] = 1 << (k % 8);
            match rng.below(3) {
                0 => {
                    let below = crypto::host::bigint::from_be_bytes(&value);
                    let one = crypto::host::bigint::from_u64(1);
                    let (_, minus) = sub(&below, &one);
                    value = crypto::host::bigint::to_be_bytes(&minus, len);
                }
                1 => value[len - 1] |= 1,
                _ => {}
            }
        }
        4 => {
            // Leading zero bytes inside the declared length.
            let zeros = rng.index(len + 1);
            value[..zeros].fill(0);
        }
        _ => {}
    }
    value
}

/// `a - b` for `a >= b`, as little-endian limbs (the borrow flag and the difference).
fn sub(a: &[u64], b: &[u64]) -> (bool, Vec<u64>) {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = false;
    for (index, limb) in a.iter().enumerate() {
        let other = b.get(index).copied().unwrap_or(0);
        let (value, first) = limb.overflowing_sub(other);
        let (value, second) = value.overflowing_sub(u64::from(borrow));
        borrow = first || second;
        out.push(value);
    }
    (borrow, out)
}

fn big_from_u64s(value: &[u64], length: usize) -> Vec<u8> {
    crypto::host::bigint::to_be_bytes(value, length)
}

/// Primes whose inverses, `base^(p-2) mod p`, are common shapes of MODEXP calls: BN254's r and
/// p, secp256k1's p and n, P-256's p and n, BLS12-381's r.
const INVERSE_MODULI: [&str; 7] = [
    "30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001",
    "30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47",
    "fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f",
    "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141",
    "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
    "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
    "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001",
];

/// MODEXP's call data: three 32-byte lengths and the operands.
fn modexp(rng: &mut Rng) -> Vec<u8> {
    let (base, exponent, modulus) = if rng.chance(35) {
        inversion(rng)
    } else {
        modexp_operands(rng)
    };
    let mut lengths = [
        base.len() as u64,
        exponent.len() as u64,
        modulus.len() as u64,
    ];
    let mut data = Vec::new();
    // EIP-198 lengths that differ from the bytes given: the call data is read with zeros past
    // its end, and past EIP-7823's 1,024 bytes the call halts.
    let mut declared = [word(lengths[0]), word(lengths[1]), word(lengths[2])];
    if rng.chance(12) {
        let which = rng.index(3);
        lengths[which] = match rng.below(6) {
            0 => lengths[which].saturating_sub(1),
            1 => lengths[which] + 1,
            2 => 1024,
            3 => 1025,
            4 => rng.below(2_000),
            _ => lengths[which] + 32,
        };
        declared[which] = word(lengths[which]);
        if rng.chance(15) {
            declared[which] = rng.word();
        }
    }
    for length in declared {
        data.extend_from_slice(&length);
    }
    data.extend(base);
    data.extend(exponent);
    data.extend(modulus);
    data
}

/// The ported operand shapes: moduli of up to 192 bytes across 64-bit limb boundaries, mostly
/// odd, a full-width modulus whose low limb is 1, bases at and around multiples of the modulus.
fn modexp_operands(rng: &mut Rng) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    use crypto::host::bigint::{from_be_bytes, from_u64, mul};
    let modulus_len = match rng.below(10) {
        0 => 0,
        1 => 129 + rng.below(64) as usize,
        2 => *rng.pick(&[1, 8, 16, 24, 31, 32, 33, 63, 64, 65, 95, 96, 97, 127, 128]),
        _ => 1 + rng.below(128) as usize,
    };
    let mut modulus = shaped(rng, modulus_len);
    if rng.below(8) == 0 {
        let full = *rng.pick(&[32usize, 64, 128]);
        modulus = rng.bytes(full);
        for limb in modulus.chunks_mut(8) {
            if limb.iter().all(|byte| *byte == 0) {
                limb[7] = 1;
            }
        }
        let n = modulus.len();
        modulus[n - 8..].copy_from_slice(&1u64.to_be_bytes());
        let base_len = rng.below(full as u64 + 1) as usize;
        let exponent_len = rng.below(64) as usize;
        return (shaped(rng, base_len), shaped(rng, exponent_len), modulus);
    }
    if modulus_len > 0 && rng.below(4) != 0 {
        modulus[modulus_len - 1] |= 1;
    }
    let value = from_be_bytes(&modulus);
    let base_len = match rng.below(4) {
        0 => modulus_len,
        1 => 0,
        _ => rng.below(200) as usize,
    };
    let mut base = shaped(rng, base_len);
    let large = value.len() > 1 || value.first().is_some_and(|limb| *limb > 2);
    if large && rng.below(5) == 0 {
        let one = from_u64(1);
        let multiple = match rng.below(4) {
            0 => sub(&value, &one).1,
            1 => value.clone(),
            2 => {
                let mut plus = value.clone();
                plus.push(0);
                let mut carry = 1u64;
                for limb in plus.iter_mut() {
                    let (sum, overflow) = limb.overflowing_add(carry);
                    *limb = sum;
                    carry = u64::from(overflow);
                }
                plus
            }
            _ => mul(&value, &from_u64(rng.range(2, 6))),
        };
        base = big_from_u64s(&multiple, modulus_len + 8);
    }
    let exponent_len = match rng.below(6) {
        0 => 0,
        1 => 1,
        _ => rng.below(64) as usize,
    };
    (base, shaped(rng, exponent_len), modulus)
}

/// `base^(p-2) mod p` for a prime of the curves, or a near miss: exponent `p - 1` or `p - 3`,
/// `p - 2` with one bit flipped, a base at a multiple of `p`, operands with leading zeros.
fn inversion(rng: &mut Rng) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    use crypto::host::bigint::{from_be_bytes, from_u64, mul};
    let prime_bytes = primitives::hex::decode(rng.pick(&INVERSE_MODULI)).unwrap_or_default();
    let prime = from_be_bytes(&prime_bytes);
    let minus = |by: u64| sub(&prime, &from_u64(by)).1;
    let mut exponent = big_from_u64s(&minus(2), 32);
    let mut base = rng.bytes(32);
    match rng.below(10) {
        0..=4 => {}
        5 => exponent = big_from_u64s(&minus(1), 32),
        6 => exponent = big_from_u64s(&minus(3), 32),
        7 => {
            let bit = rng.index(256);
            exponent[31 - bit / 8] ^= 1 << (bit % 8);
        }
        8 => {
            let multiple = mul(&prime, &from_u64(rng.range(0, 3)));
            base = big_from_u64s(&multiple, 33);
        }
        _ => base = big_from_u64s(&sub(&prime, &from_u64(1)).1, 32),
    }
    let mut modulus = prime_bytes;
    if rng.chance(15) {
        let zeros = rng.range(1, 4) as usize;
        let mut padded = vec![0u8; zeros];
        padded.extend(modulus);
        modulus = padded;
        let mut padded = vec![0u8; rng.range(0, 2) as usize];
        padded.extend(exponent);
        exponent = padded;
    }
    (base, exponent, modulus)
}

// ------------------------------------------------------------------ BN254 (ported)

fn be32(limbs: &BigInt<4>) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&limbs.to_bytes_be());
    out
}

fn fe32<F: PrimeField<BigInt = BigInt<4>>>(field: &F) -> [u8; 32] {
    be32(&field.into_bigint())
}

fn random_fr(rng: &mut Rng) -> Fr {
    Fr::from_be_bytes_mod_order(&rng.word())
}

fn random_fq(rng: &mut Rng) -> Fq {
    Fq::from_be_bytes_mod_order(&rng.word())
}

fn encode_g1(point: &G1Affine) -> [u8; 64] {
    let mut out = [0u8; 64];
    if !point.is_zero() {
        out[..32].copy_from_slice(&fe32(&point.x));
        out[32..].copy_from_slice(&fe32(&point.y));
    }
    out
}

/// G2 coordinates imaginary part first, as EIP-197 encodes them.
fn encode_g2(point: &G2Affine) -> [u8; 128] {
    let mut out = [0u8; 128];
    if !point.is_zero() {
        out[..32].copy_from_slice(&fe32(&point.x.c1));
        out[32..64].copy_from_slice(&fe32(&point.x.c0));
        out[64..96].copy_from_slice(&fe32(&point.y.c1));
        out[96..].copy_from_slice(&fe32(&point.y.c0));
    }
    out
}

/// `r * h / q` for the prime factors q = 10069 and q = 5864401 of the G2 cofactor h: a twist
/// point times one is outside the subgroup only by a component of order q.
const TORSION_SCALARS: [[u64; 8]; 2] = [
    [
        0x1dbb_fa43_015f_1659,
        0x88a0_ba93_34d5_d06e,
        0xc616_fa58_e5b7_2d72,
        0x8ec1_2d22_f654_1370,
        0x85dd_3e29_9a8f_ab26,
        0xf2ec_8020_adba_71a1,
        0xb0cf_b56a_567e_a5a2,
        0x0000_3b89_d84c_6eaa,
    ],
    [
        0xac3b_8251_8671_0dfd,
        0x9cc4_40ec_f042_4dfa,
        0x2306_6c21_490c_32db,
        0x7ab5_0d66_e032_2103,
        0xfe02_6954_6e82_65a2,
        0xa406_f5bb_d101_9d45,
        0x3511_a2a9_daae_b99c,
        0x0000_001a_2b77_49d0,
    ],
];

struct Bn254Pools {
    g1: Vec<G1Affine>,
    g2: Vec<G2Affine>,
    /// On the twist, outside the order-r subgroup.
    twist: Vec<G2Affine>,
    /// Outside the subgroup only by a small-order component.
    torsion: Vec<G2Affine>,
}

fn random_twist(rng: &mut Rng) -> G2Affine {
    loop {
        let x = Fq2::new(random_fq(rng), random_fq(rng));
        if let Some(point) = G2Affine::get_point_from_x_unchecked(x, rng.chance(50))
            && !point.is_in_correct_subgroup_assuming_on_curve()
        {
            return point;
        }
    }
}

fn bn254_pools() -> &'static Bn254Pools {
    static POOLS: OnceLock<Bn254Pools> = OnceLock::new();
    POOLS.get_or_init(|| {
        let mut rng = Rng::for_case(0xb254, 0, 0);
        let rng = &mut rng;
        let mut g1: Vec<G1Affine> = (0..24)
            .map(|_| (G1Affine::generator() * random_fr(rng)).into_affine())
            .collect();
        for k in 1..=6u64 {
            g1.push((G1Affine::generator() * Fr::from(k)).into_affine());
        }
        // x = 0 is on the curve: 3 is a square mod p.
        if let Some(point) = G1Affine::get_point_from_x_unchecked(Fq::zero(), true) {
            g1.push(point);
            g1.push(-point);
        }
        let g2: Vec<G2Affine> = (0..8)
            .map(|_| (G2Affine::generator() * random_fr(rng)).into_affine())
            .collect();
        let twist: Vec<G2Affine> = (0..8).map(|_| random_twist(rng)).collect();
        let mut torsion = Vec::new();
        while torsion.len() < 8 {
            let small = random_twist(rng).mul_bigint(TORSION_SCALARS[rng.index(2)]);
            if small.is_zero() {
                continue;
            }
            let subgroup = (G2Affine::generator() * random_fr(rng)).into_affine();
            torsion.push(match rng.below(3) {
                0 => small.into_affine(),
                1 => (small + subgroup).into_affine(),
                _ => (small.double() - subgroup).into_affine(),
            });
        }
        Bn254Pools {
            g1,
            g2,
            twist,
            torsion,
        }
    })
}

/// p and p - 1, big-endian.
fn bn254_p() -> [u8; 32] {
    be32(&Fq::MODULUS)
}

fn bn254_g1(rng: &mut Rng) -> [u8; 64] {
    let pools = bn254_pools();
    let point = *rng.pick(&pools.g1);
    let half = rng.index(2) * 32;
    let mut encoded = encode_g1(&point);
    match rng.below(100) {
        0..=34 => {}
        35..=42 => encoded = [0; 64],
        43..=50 => encoded = encode_g1(&-point),
        51..=55 => encoded = encode_g1(&G1Affine::generator()),
        56..=63 => {
            let scaled = (point * random_fr(rng)).into_affine();
            encoded = encode_g1(&scaled);
        }
        // Off the curve, or rarely another valid point.
        64..=69 => {
            let value: [u8; 32] = encoded[half..half + 32].try_into().unwrap_or([0; 32]);
            if let Some(value) = add_be(&value, &word(rng.range(1, 3))) {
                encoded[half..half + 32].copy_from_slice(&value);
            }
        }
        // The same residue, but at or above p: rejected.
        70..=75 => {
            let value: [u8; 32] = encoded[half..half + 32].try_into().unwrap_or([0; 32]);
            if let Some(value) = add_be(&value, &bn254_p()) {
                encoded[half..half + 32].copy_from_slice(&value);
            }
        }
        76..=79 => {
            let mut p = bn254_p();
            if rng.chance(50) {
                p[31] -= 1;
            }
            encoded[half..half + 32].copy_from_slice(&p);
        }
        80..=84 => encoded.copy_from_slice(&rng.bytes(64)),
        85..=88 => encoded[half..half + 32].fill(0),
        89..=93 => flip_bits(rng, &mut encoded),
        94 | 95 => encoded = [0xff; 64],
        _ => {
            let small = Fr::from(rng.range(1, 64));
            encoded = encode_g1(&(G1Affine::generator() * small).into_affine());
        }
    }
    encoded
}

fn bn254_scalar(rng: &mut Rng) -> [u8; 32] {
    let r = Fr::MODULUS;
    match rng.below(100) {
        0..=4 => word(rng.below(4)),
        // Uniform bit length, so short scalars are as common as long ones.
        5..=39 => {
            let bits = rng.range(1, 256) as usize;
            let mut value = rng.word();
            let clear = 256 - bits;
            for byte in value.iter_mut().take(clear / 8) {
                *byte = 0;
            }
            value[clear / 8] &= 0xff >> (clear % 8);
            value[clear / 8] |= 0x80 >> (clear % 8);
            value
        }
        40..=49 => {
            let picks = [
                0x7fff, 0x8000, 0xffff, 0x1_0000, 0x1_0001, 0x1_ffff, 0x2_0000,
            ];
            if rng.chance(70) {
                word(*rng.pick(&picks))
            } else {
                word(rng.next_u64() & ((1 << rng.range(15, 17)) - 1))
            }
        }
        // Multiples of r, plus or minus a little: reduced mod r.
        50..=64 => {
            let mut value = r;
            for _ in 0..rng.below(5) {
                if value.add_with_carry(&r) {
                    return rng.word();
                }
            }
            let delta = BigInt::<4>::from(if rng.chance(50) {
                rng.below(4)
            } else {
                rng.next_u64() & 0xffff
            });
            let overflow = if rng.chance(50) {
                value.add_with_carry(&delta)
            } else {
                value.sub_with_borrow(&delta)
            };
            if overflow { rng.word() } else { be32(&value) }
        }
        // Around the GLV half size and the top bits.
        65..=74 => {
            let bit = *rng.pick(&[126u32, 127, 128, 129, 253, 254, 255]);
            let mut value = BigInt::<4>::zero();
            value.0[(bit / 64) as usize] = 1 << (bit % 64);
            let delta = BigInt::<4>::from(rng.below(3));
            if rng.chance(50) {
                value.add_with_carry(&delta);
            } else {
                value.sub_with_borrow(&delta);
            }
            be32(&value)
        }
        // Near the GLV eigenvalue: a + b * lambda with small or half-size a and b.
        75..=84 => {
            let lambda = <ark_bn254::g1::Config as GLVConfig>::LAMBDA;
            let part = |rng: &mut Rng| -> Fr {
                let value = if rng.chance(50) {
                    rng.below(8)
                } else {
                    rng.next_u64()
                };
                let field = Fr::from(value);
                if rng.chance(30) {
                    field * Fr::from(1u128 << 64)
                } else {
                    field
                }
            };
            let (a, b) = (part(rng), part(rng));
            let k = if rng.chance(50) {
                a + b * lambda
            } else {
                a - b * lambda
            };
            let mut value = k.into_bigint();
            if rng.chance(25) {
                let _ = value.add_with_carry(&r);
            }
            be32(&value)
        }
        85..=94 => rng.word(),
        _ => [0xff; 32],
    }
}

fn bn254_g2(rng: &mut Rng) -> [u8; 128] {
    let pools = bn254_pools();
    let point = *rng.pick(&pools.g2);
    let mut encoded = encode_g2(&point);
    let quarter = rng.index(4) * 32;
    match rng.below(100) {
        0..=59 => {}
        60..=67 => encoded = [0; 128],
        68..=72 => encoded = encode_g2(rng.pick(&pools.twist)),
        73..=77 => encoded = encode_g2(rng.pick(&pools.torsion)),
        78..=82 => {
            let value: [u8; 32] = encoded[quarter..quarter + 32].try_into().unwrap_or([0; 32]);
            if let Some(value) = add_be(&value, &word(1)) {
                encoded[quarter..quarter + 32].copy_from_slice(&value);
            }
        }
        83..=86 => {
            let value: [u8; 32] = encoded[quarter..quarter + 32].try_into().unwrap_or([0; 32]);
            if let Some(value) = add_be(&value, &bn254_p()) {
                encoded[quarter..quarter + 32].copy_from_slice(&value);
            }
        }
        // Real and imaginary parts swapped.
        87..=90 => {
            let swapped = [
                &encoded[32..64],
                &encoded[..32],
                &encoded[96..128],
                &encoded[64..96],
            ]
            .concat();
            encoded.copy_from_slice(&swapped);
        }
        91..=95 => encoded.copy_from_slice(&rng.bytes(128)),
        _ => flip_bits(rng, &mut encoded),
    }
    encoded
}

/// A true product `prod_i e(a_i P_i, b_i Q) * e(-(sum_i a_i b_i P_i), Q) = 1` with 2 to 9
/// effective pairs and infinity pairs among them, now and then with one point replaced, or
/// random pairs.
fn bn254_pairing(rng: &mut Rng) -> Vec<u8> {
    let pools = bn254_pools();
    let mut pairs: Vec<([u8; 64], [u8; 128])> = Vec::new();
    if rng.chance(45) {
        let q = *rng.pick(&pools.g2);
        let k = rng.range(2, 9) as usize;
        let mut sum = G1Projective::zero();
        for _ in 0..k - 1 {
            let p = *rng.pick(&pools.g1);
            let (a, b) = (random_fr(rng), random_fr(rng));
            pairs.push((
                encode_g1(&(p * a).into_affine()),
                encode_g2(&(q * b).into_affine()),
            ));
            sum += p * (a * b);
        }
        pairs.push((encode_g1(&(-sum).into_affine()), encode_g2(&q)));
        for _ in 0..rng.below(3) {
            let pair = if rng.chance(50) {
                ([0u8; 64], encode_g2(rng.pick(&pools.g2)))
            } else {
                (encode_g1(rng.pick(&pools.g1)), [0u8; 128])
            };
            let at = rng.index(pairs.len() + 1);
            pairs.insert(at, pair);
        }
        if rng.chance(20) {
            let at = rng.index(pairs.len());
            if rng.chance(50) {
                pairs[at].0 = bn254_g1(rng);
            } else {
                pairs[at].1 = bn254_g2(rng);
            }
        }
    } else {
        let count = match rng.below(100) {
            0..=4 => 0,
            5..=85 => rng.range(1, 4),
            _ => rng.range(1, 8),
        };
        for _ in 0..count {
            pairs.push((bn254_g1(rng), bn254_g2(rng)));
        }
    }
    pairs
        .iter()
        .flat_map(|(g1, g2)| g1.iter().chain(g2.iter()).copied())
        .collect()
}

// ------------------------------------------------------------------ POINT_EVALUATION

/// The scalar field's modulus, big-endian.
const BLS_MODULUS: [u8; 32] = [
    0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1, 0xd8, 0x05,
    0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01,
];

/// A KZG commitment, the evaluation point z, the value y and the proof.
type KzgTuple = ([u8; 48], [u8; 32], [u8; 32], [u8; 48]);

/// Valid tuples from a few random blobs.
fn kzg_pool() -> &'static Vec<KzgTuple> {
    static POOL: OnceLock<Vec<KzgTuple>> = OnceLock::new();
    POOL.get_or_init(|| {
        let settings = c_kzg::ethereum_kzg_settings(0);
        let mut rng = Rng::for_case(0x4844, 0, 0);
        let mut pool = Vec::new();
        for blob_index in 0..3 {
            let mut bytes = rng.bytes(c_kzg::BYTES_PER_BLOB);
            for element in bytes.chunks_mut(32) {
                element[0] = 0;
            }
            if blob_index == 0 {
                bytes.fill(0);
            }
            let Ok(blob) = c_kzg::Blob::from_bytes(&bytes) else {
                continue;
            };
            let Ok(commitment) = settings.blob_to_kzg_commitment(&blob) else {
                continue;
            };
            for _ in 0..3 {
                let mut z = rng.word();
                z[0] = 0;
                let Ok((proof, y)) = settings.compute_kzg_proof(&blob, &c_kzg::Bytes32::new(z))
                else {
                    continue;
                };
                pool.push((*commitment.to_bytes(), z, *y, *proof.to_bytes()));
            }
        }
        pool
    })
}

/// `versioned_hash ‖ z ‖ y ‖ commitment ‖ proof`: a valid proof, then one field broken.
fn point_evaluation(rng: &mut Rng) -> Vec<u8> {
    use crypto::Crypto;
    let pool = kzg_pool();
    let (mut commitment, mut z, mut y, mut proof) = *rng.pick(pool);
    let mut version = 0x01u8;
    match rng.below(14) {
        0..=5 => {}
        6 => version = *rng.pick(&[0x00, 0x02, 0xff]),
        7 => flip_bits(rng, &mut proof),
        8 => flip_bits(rng, &mut commitment),
        9 => flip_bits(rng, &mut y),
        10 => z = add_be(&BLS_MODULUS, &word(rng.below(2))).unwrap_or(z),
        11 => y = add_be(&BLS_MODULUS, &word(rng.below(2))).unwrap_or(y),
        12 => (commitment, proof) = ([0u8; 48], [0u8; 48]),
        _ => {
            // Infinity in compressed form: the flag bits and zeros.
            commitment = [0; 48];
            commitment[0] = 0xc0;
            proof = commitment;
        }
    }
    let mut hash = crypto::HostCrypto.sha256(&commitment).0;
    hash[0] = version;
    if rng.chance(5) {
        flip_bits(rng, &mut hash[1..]);
    }
    [&hash[..], &z, &y, &commitment, &proof].concat()
}

// ------------------------------------------------------------------ BLS12-381 (ported)

const BLS_P: [u8; 48] = [
    0x1a, 0x01, 0x11, 0xea, 0x39, 0x7f, 0xe6, 0x9a, 0x4b, 0x1b, 0xa7, 0xb6, 0x43, 0x4b, 0xac, 0xd7,
    0x64, 0x77, 0x4b, 0x84, 0xf3, 0x85, 0x12, 0xbf, 0x67, 0x30, 0xd2, 0xa0, 0xf6, 0xb0, 0xf6, 0x24,
    0x1e, 0xab, 0xff, 0xfe, 0xb1, 0x53, 0xff, 0xff, 0xb9, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xaa, 0xab,
];

/// The group order r, big-endian.
const BLS_R: [u8; 32] = BLS_MODULUS;

fn fp_bytes(fp: &blst_fp) -> [u8; 64] {
    let mut out = [0u8; 64];
    // SAFETY: 48 writable bytes and a valid field element.
    unsafe { blst_bendian_from_fp(out[16..].as_mut_ptr(), fp) };
    out
}

/// A field element from 48 random bytes, reduced by clearing the top bits until below p.
fn random_fp(rng: &mut Rng) -> blst_fp {
    let mut bytes = [0u8; 48];
    bytes.copy_from_slice(&rng.bytes(48));
    bytes[0] &= 0x0f;
    let mut fp = blst_fp::default();
    // SAFETY: 48 readable bytes; below p after the mask.
    unsafe { blst_fp_from_bendian(&mut fp, bytes.as_ptr()) };
    fp
}

fn g1_bytes(point: &blst_p1) -> [u8; 128] {
    let mut affine = blst_p1_affine::default();
    // SAFETY: valid points; infinity converts to zero coordinates.
    unsafe { blst_p1_to_affine(&mut affine, point) };
    [fp_bytes(&affine.x), fp_bytes(&affine.y)]
        .concat()
        .try_into()
        .unwrap_or([0; 128])
}

fn g2_bytes(point: &blst_p2) -> [u8; 256] {
    let mut affine = blst_p2_affine::default();
    // SAFETY: as for G1.
    unsafe { blst_p2_to_affine(&mut affine, point) };
    [
        fp_bytes(&affine.x.fp[0]),
        fp_bytes(&affine.x.fp[1]),
        fp_bytes(&affine.y.fp[0]),
        fp_bytes(&affine.y.fp[1]),
    ]
    .concat()
    .try_into()
    .unwrap_or([0; 256])
}

fn g1_times(point: &blst_p1, scalar: &[u8; 32]) -> blst_p1 {
    let mut little = *scalar;
    little.reverse();
    let mut out = blst_p1::default();
    // SAFETY: a valid point and 256 bits of scalar, little-endian.
    unsafe { blst_p1_mult(&mut out, point, little.as_ptr(), 256) };
    out
}

fn g2_times(point: &blst_p2, scalar: &[u8; 32]) -> blst_p2 {
    let mut little = *scalar;
    little.reverse();
    let mut out = blst_p2::default();
    // SAFETY: as for G1.
    unsafe { blst_p2_mult(&mut out, point, little.as_ptr(), 256) };
    out
}

fn g1_generator() -> blst_p1 {
    // SAFETY: blst's static generator.
    unsafe { *blst_p1_generator() }
}

fn g2_generator() -> blst_p2 {
    // SAFETY: as for G1.
    unsafe { *blst_p2_generator() }
}

/// A point on `y^2 = x^3 + 4` outside the order-r subgroup, from random x.
fn g1_off_subgroup(rng: &mut Rng) -> blst_p1 {
    let four = {
        let mut bytes = [0u8; 48];
        bytes[47] = 4;
        let mut fp = blst_fp::default();
        // SAFETY: 48 readable bytes.
        unsafe { blst_fp_from_bendian(&mut fp, bytes.as_ptr()) };
        fp
    };
    loop {
        let x = random_fp(rng);
        let (mut x2, mut x3, mut rhs, mut y) = (
            blst_fp::default(),
            blst_fp::default(),
            blst_fp::default(),
            blst_fp::default(),
        );
        // SAFETY: valid field elements throughout.
        let found = unsafe {
            blst_fp_sqr(&mut x2, &x);
            blst_fp_mul(&mut x3, &x2, &x);
            blst_fp_add(&mut rhs, &x3, &four);
            blst_fp_sqrt(&mut y, &rhs)
        };
        let affine = blst_p1_affine { x, y };
        // SAFETY: a valid affine point.
        if found && !unsafe { blst_p1_affine_in_g1(&affine) } {
            let mut point = blst_p1::default();
            // SAFETY: as above.
            unsafe { blst_p1_from_affine(&mut point, &affine) };
            return point;
        }
    }
}

/// A point on the twist `y^2 = x^3 + 4(1 + u)` outside the subgroup, from random x.
fn g2_off_subgroup(rng: &mut Rng) -> blst_p2 {
    let four = {
        let mut bytes = [0u8; 48];
        bytes[47] = 4;
        let mut fp = blst_fp::default();
        // SAFETY: 48 readable bytes.
        unsafe { blst_fp_from_bendian(&mut fp, bytes.as_ptr()) };
        fp
    };
    let b = blst_fp2 { fp: [four, four] };
    loop {
        let x = blst_fp2 {
            fp: [random_fp(rng), random_fp(rng)],
        };
        let (mut x2, mut x3, mut rhs, mut y) = (
            blst_fp2::default(),
            blst_fp2::default(),
            blst_fp2::default(),
            blst_fp2::default(),
        );
        // SAFETY: valid field elements throughout.
        let found = unsafe {
            blst_fp2_sqr(&mut x2, &x);
            blst_fp2_mul(&mut x3, &x2, &x);
            blst_fp2_add(&mut rhs, &x3, &b);
            blst_fp2_sqrt(&mut y, &rhs)
        };
        let affine = blst_p2_affine { x, y };
        // SAFETY: a valid affine point.
        if found && !unsafe { blst_p2_affine_in_g2(&affine) } {
            let mut point = blst_p2::default();
            // SAFETY: as above.
            unsafe { blst_p2_from_affine(&mut point, &affine) };
            return point;
        }
    }
}

struct BlsPools {
    g1: Vec<blst_p1>,
    g2: Vec<blst_p2>,
    g1_off_subgroup: Vec<blst_p1>,
    g2_off_subgroup: Vec<blst_p2>,
}

fn bls_pools() -> &'static BlsPools {
    static POOLS: OnceLock<BlsPools> = OnceLock::new();
    POOLS.get_or_init(|| {
        let mut rng = Rng::for_case(0xb15, 0, 0);
        let rng = &mut rng;
        BlsPools {
            g1: (0..16)
                .map(|_| g1_times(&g1_generator(), &rng.word()))
                .collect(),
            g2: (0..8)
                .map(|_| g2_times(&g2_generator(), &rng.word()))
                .collect(),
            g1_off_subgroup: (0..8).map(|_| g1_off_subgroup(rng)).collect(),
            g2_off_subgroup: (0..8).map(|_| g2_off_subgroup(rng)).collect(),
        }
    })
}

/// Adds p to the 48-byte value inside a 64-byte field element: the same residue, out of range.
fn add_p(field: &mut [u8]) {
    let mut carry = 0u16;
    for index in (0..48).rev() {
        let total = u16::from(field[16 + index]) + u16::from(BLS_P[index]) + carry;
        field[16 + index] = total as u8;
        carry = total >> 8;
    }
    if carry > 0 {
        field[15] = 1;
    }
}

fn corrupt(rng: &mut Rng, point: &mut [u8]) {
    let field = 64 * rng.index(point.len() / 64);
    match rng.below(5) {
        // Off the curve, almost surely.
        0 => point[field + 63] ^= 1,
        1 => add_p(&mut point[field..field + 64]),
        // A padding byte set.
        2 => point[field + rng.index(16)] = 1,
        3 => point[field + 16..field + 64].copy_from_slice(&rng.bytes(48)),
        _ => {
            let at = rng.index(point.len());
            point[at] ^= 1 << rng.below(8);
        }
    }
}

fn bls_g1(rng: &mut Rng) -> Vec<u8> {
    let pools = bls_pools();
    match rng.below(100) {
        0..=59 => g1_bytes(rng.pick(&pools.g1)).to_vec(),
        60..=69 => vec![0u8; 128],
        70..=79 => g1_bytes(rng.pick(&pools.g1_off_subgroup)).to_vec(),
        80..=84 => g1_bytes(&g1_generator()).to_vec(),
        _ => {
            let mut encoded = g1_bytes(rng.pick(&pools.g1)).to_vec();
            corrupt(rng, &mut encoded);
            encoded
        }
    }
}

fn bls_g2(rng: &mut Rng) -> Vec<u8> {
    let pools = bls_pools();
    match rng.below(100) {
        0..=59 => g2_bytes(rng.pick(&pools.g2)).to_vec(),
        60..=69 => vec![0u8; 256],
        70..=79 => g2_bytes(rng.pick(&pools.g2_off_subgroup)).to_vec(),
        80..=84 => {
            // c0 and c1 swapped.
            let encoded = g2_bytes(rng.pick(&pools.g2));
            [
                &encoded[64..128],
                &encoded[..64],
                &encoded[192..256],
                &encoded[128..192],
            ]
            .concat()
        }
        _ => {
            let mut encoded = g2_bytes(rng.pick(&pools.g2)).to_vec();
            corrupt(rng, &mut encoded);
            encoded
        }
    }
}

/// An MSM scalar: taken whole, so at and past the group order too.
fn bls_scalar(rng: &mut Rng) -> [u8; 32] {
    match rng.below(10) {
        0 => [0; 32],
        1 => word(1),
        2 => BLS_R,
        3 => add_be(&BLS_R, &word(1)).unwrap_or([0xff; 32]),
        4 => {
            let mut below = BLS_R;
            below[31] = 0;
            below
        }
        5 => [0xff; 32],
        _ => rng.word(),
    }
}

fn bls_msm(rng: &mut Rng, g2: bool) -> Vec<u8> {
    let pairs = match rng.below(10) {
        0..=5 => rng.range(1, 4),
        6..=8 => rng.range(4, 16),
        _ => rng.range(120, 132),
    };
    let mut data = Vec::new();
    for _ in 0..pairs {
        if g2 {
            data.extend(bls_g2(rng));
        } else {
            data.extend(bls_g1(rng));
        }
        data.extend(bls_scalar(rng));
    }
    if rng.chance(3) {
        data.clear();
    }
    data
}

/// `e(aP, bQ) * e(-(ab)P, Q) = 1` with infinity pairs among them and now and then one point
/// replaced, or random pairs.
fn bls_pairing(rng: &mut Rng) -> Vec<u8> {
    let pools = bls_pools();
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    if rng.chance(45) {
        let p = *rng.pick(&pools.g1);
        let q = *rng.pick(&pools.g2);
        let a = rng.word();
        let b = rng.word();
        let a_p = g1_times(&p, &a);
        let b_q = g2_times(&q, &b);
        // -(ab)P as -(b(aP)).
        let mut minus = g1_times(&a_p, &b);
        // SAFETY: a valid point.
        unsafe { blst_p1_cneg(&mut minus, true) };
        pairs.push((g1_bytes(&a_p).to_vec(), g2_bytes(&b_q).to_vec()));
        pairs.push((g1_bytes(&minus).to_vec(), g2_bytes(&q).to_vec()));
        for _ in 0..rng.below(3) {
            let pair = if rng.chance(50) {
                (vec![0u8; 128], g2_bytes(rng.pick(&pools.g2)).to_vec())
            } else {
                (g1_bytes(rng.pick(&pools.g1)).to_vec(), vec![0u8; 256])
            };
            let at = rng.index(pairs.len() + 1);
            pairs.insert(at, pair);
        }
        if rng.chance(20) {
            let at = rng.index(pairs.len());
            if rng.chance(50) {
                pairs[at].0 = bls_g1(rng);
            } else {
                pairs[at].1 = bls_g2(rng);
            }
        }
    } else {
        for _ in 0..rng.range(1, 5) {
            pairs.push((bls_g1(rng), bls_g2(rng)));
        }
    }
    let mut data: Vec<u8> = pairs
        .into_iter()
        .flat_map(|(a, b)| [a, b].concat())
        .collect();
    if rng.chance(3) {
        data.clear();
    }
    data
}

/// A field element for the maps: below p, at or past it, or with a padding byte set.
fn bls_fp(rng: &mut Rng) -> [u8; 64] {
    let mut element = fp_bytes(&random_fp(rng));
    match rng.below(10) {
        0 => add_p(&mut element),
        1 => element[16..].copy_from_slice(&BLS_P),
        2 => element[rng.index(16)] = 1,
        3 => element = [0; 64],
        _ => {}
    }
    element
}

// ------------------------------------------------------------------ P256VERIFY

/// `hash ‖ r ‖ s ‖ qx ‖ qy`: a valid signature, then one field at an edge.
fn p256verify(rng: &mut Rng) -> Vec<u8> {
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    const N: &str = "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551";
    const P: &str = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
    let hash = rng.word();
    let key =
        p256::ecdsa::SigningKey::from_slice(rng.pick(&SIGNING_KEYS)).expect("a valid P-256 key");
    let signature: p256::ecdsa::Signature =
        key.sign_prehash(&hash).expect("a signature of any hash");
    let bytes = signature.to_bytes();
    let point = key.verifying_key().to_sec1_point(false);
    let public = point.as_bytes();
    let mut r: [u8; 32] = bytes[..32].try_into().unwrap_or([0; 32]);
    let mut s: [u8; 32] = bytes[32..].try_into().unwrap_or([0; 32]);
    let mut x: [u8; 32] = public[1..33].try_into().unwrap_or([0; 32]);
    let mut y: [u8; 32] = public[33..65].try_into().unwrap_or([0; 32]);
    let n: [u8; 32] = primitives::hex::decode(N)
        .and_then(|bytes| bytes.try_into().ok())
        .unwrap_or([0; 32]);
    let p: [u8; 32] = primitives::hex::decode(P)
        .and_then(|bytes| bytes.try_into().ok())
        .unwrap_or([0; 32]);
    match rng.below(14) {
        0..=4 => {}
        5 => r = [0; 32],
        6 => s = [0; 32],
        7 => r = add_be(&n, &word(rng.below(2))).unwrap_or([0xff; 32]),
        8 => s = add_be(&n, &word(rng.below(2))).unwrap_or([0xff; 32]),
        9 => x = add_be(&p, &word(rng.below(2))).unwrap_or([0xff; 32]),
        10 => (x, y) = ([0; 32], [0; 32]),
        11 => flip_bits(rng, &mut y),
        12 => flip_bits(rng, &mut s),
        // The high s: P-256 has no low-s rule.
        _ => {
            s = primitives::U256::from_be_bytes(&n)
                .wrapping_sub(primitives::U256::from_be_bytes(&s))
                .to_be_bytes();
        }
    }
    [&hash[..], &r, &s, &x, &y].concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::{Crypto, HostCrypto};

    /// Each precompile's generated inputs reach both its success and its failure, so the cases
    /// the target builds around them test both; the hashes and IDENTITY fail only on gas.
    #[test]
    fn inputs_reach_success_and_failure_of_every_precompile() {
        let mut rng = Rng::for_case(5, 0, 0);
        for precompile in Precompile::ALL {
            let (mut succeeded, mut failed) = (0, 0);
            for _ in 0..60 {
                let data = input(&mut rng, precompile);
                // A transaction's most: BLAKE2F's largest round counts stay unpaid.
                let mut gas = 1u64 << 24;
                let mut output = [0u8; evm::precompiles::OUTPUT_MAX];
                match evm::precompiles::run(precompile, &data, &mut gas, &HostCrypto, &mut output) {
                    Ok(evm::precompiles::Output::Buffer(0)) => failed += 1,
                    Ok(_) => succeeded += 1,
                    Err(_) => failed += 1,
                }
            }
            let fails = !matches!(
                precompile,
                Precompile::Sha256 | Precompile::Ripemd160 | Precompile::Identity
            );
            assert!(
                succeeded > 5 && (failed > 3 || !fails),
                "{precompile:?}: {succeeded} / {failed}"
            );
        }
    }

    #[test]
    fn the_pools_hold_what_they_claim() {
        let bn254 = bn254_pools();
        assert!(
            bn254
                .g2
                .iter()
                .all(|point| point.is_in_correct_subgroup_assuming_on_curve())
        );
        for point in bn254.twist.iter().chain(&bn254.torsion) {
            assert!(point.is_on_curve() && !point.is_in_correct_subgroup_assuming_on_curve());
        }
        let bls = bls_pools();
        for point in &bls.g1_off_subgroup {
            let mut affine = blst_p1_affine::default();
            // SAFETY: valid points.
            unsafe { blst_p1_to_affine(&mut affine, point) };
            assert!(!unsafe { blst_p1_affine_in_g1(&affine) });
        }
        // A KZG tuple from the pool verifies.
        let (commitment, z, y, proof) = kzg_pool()[1];
        assert!(HostCrypto.kzg_point_evaluation(&commitment, &z, &y, &proof));
    }

    #[test]
    fn true_pairing_products_pair_to_one() {
        let mut rng = Rng::for_case(6, 0, 0);
        let (mut bn254_true, mut bls_true) = (0, 0);
        for _ in 0..40 {
            let data = bn254_pairing(&mut rng);
            if HostCrypto.bn254_pairing_check(&data) == Some(true) && !data.is_empty() {
                bn254_true += 1;
            }
            let data = bls_pairing(&mut rng);
            if !data.is_empty() && HostCrypto.bls12_pairing_check(&data) == Some(true) {
                bls_true += 1;
            }
        }
        assert!(bn254_true > 8 && bls_true > 8, "{bn254_true} {bls_true}");
    }
}
