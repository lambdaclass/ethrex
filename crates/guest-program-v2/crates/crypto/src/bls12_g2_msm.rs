//! BLS12_G2MSM (EIP-2537) in place on the twist, as `Σ [k_i]Q_i` by a cheaper chain than
//! zisklib's one double-and-add per point:
//! - GLS: on G2, `ψ(Q) = [x]Q` with `x = -0xd201000000010000` (p ≡ x mod r), and `r < |x|^4`, so a
//!   scalar reduced mod r is `Σ d_j |x|^j` with four digits below 2^64, and
//!   `[k]Q = Σ [d_j](-ψ)^j(Q)`: four points with 64-bit scalars for each point with a 255-bit one;
//! - then one shared run of 64 doublings: interleaved width-4 NAF over each point's odd multiples
//!   for few pairs (Straus), signed buckets by window for many (Pippenger).
//!
//! Every input point is checked as EIP-2537 asks: canonical coordinates, on the twist
//! ([`crate::bls12_twist::on_twist`]) and in G2 ([`crate::bls12_pairing::in_g2`], ψ(Q) = [x]Q);
//! the point at infinity is skipped before any check. Additions and doublings are
//! [`crate::bls12_twist`]'s in-place
//! affine steps, complete: equal points double, opposite ones give infinity, and every sum carries
//! its own infinity flag. Each step's inverse is ziskos's hint, checked.
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use alloc::vec::Vec;

use crate::bls12_381_tower::{Fp2, ZERO, mul};
use crate::bls12_pairing;
use crate::bls12_twist::{G2, add_to, double_in_place, on_twist};
use crate::modexp384::mul_add_mod;

/// A base-field element, little-endian limbs.
type Fp = [u64; 6];

/// All zero: the encoding's point at infinity.
const INFINITY: G2 = [ZERO; 2];
const P: Fp = [
    0xB9FE_FFFF_FFFF_AAAB,
    0x1EAB_FFFE_B153_FFFF,
    0x6730_D2A0_F6B0_F624,
    0x6477_4B84_F385_12BF,
    0x4B1B_A7B6_434B_ACD7,
    0x1A01_11EA_397F_E69A,
];
/// The order of G2.
const R: [u64; 4] = [
    0xFFFF_FFFF_0000_0001,
    0x53BD_A402_FFFE_5BFE,
    0x3339_D808_09A1_D805,
    0x73ED_A753_299D_7D48,
];
/// `|x|`, the curve parameter's magnitude.
const X_ABS: u64 = 0xD201_0000_0001_0000;
/// `ψ(x, y) = (conj(x)·PSI_C1, conj(y)·PSI_C2)` and `ψ²(x, y) = (x·PSI2_C1, -y)`, zisklib's
/// `psi_twist_bls12_381` and `psi2_twist_bls12_381`.
pub(crate) const PSI_C1: Fp2 = [
    0,
    0,
    0,
    0,
    0,
    0,
    0x8BFD_0000_0000_AAAD,
    0x4094_27EB_4F49_FFFD,
    0x897D_2965_0FB8_5F9B,
    0xAA0D_857D_8975_9AD4,
    0xEC02_4086_63D4_DE85,
    0x1A01_11EA_397F_E699,
];
pub(crate) const PSI_C2: Fp2 = [
    0xF1EE_7B04_121B_DEA2,
    0x3044_66CF_3E67_FA0A,
    0xEF39_6489_F61E_B45E,
    0x1C3D_EDD9_30B1_CF60,
    0xE2E9_C448_D77A_2CD9,
    0x1352_03E6_0180_A68E,
    0xC810_84FB_EDE3_CC09,
    0xEE67_992F_72EC_05F4,
    0x77F7_6E17_0092_41C5,
    0x4839_5DAB_C2D3_435E,
    0x6831_E36D_6BD1_7FFE,
    0x06AF_0E04_37FF_400B,
];
pub(crate) const PSI2_C1: Fp2 = [
    0x8BFD_0000_0000_AAAC,
    0x4094_27EB_4F49_FFFD,
    0x897D_2965_0FB8_5F9B,
    0xAA0D_857D_8975_9AD4,
    0xEC02_4086_63D4_DE85,
    0x1A01_11EA_397F_E699,
    0,
    0,
    0,
    0,
    0,
    0,
];

/// The EIP-2537 lengths: a 64-byte field element (16 zero bytes, 48 big-endian), a 256-byte G2
/// point, and the point with its 32-byte scalar.
const FIELD: usize = 64;
const POINT: usize = 256;
const PAIR: usize = crate::BLS12_G2_MSM_PAIR_LEN;

/// From this many pairs on, buckets cost less than interleaved NAF: measured under ziskemu on
/// random pairs, NAF is cheaper by 4.0 to 7.0M a call from 1 to 8 pairs, and buckets by 2.0M at
/// 10, 37M at 32 and 115M at 64.
const BUCKETS_FROM: usize = 10;

/// Pairs summed at a time: a call's pairs go through the method a chunk at a time and the
/// chunks' sums are added, so the scratch is the same size whatever the call's. Measured under
/// ziskemu against one chunk for the whole call, chunks of 512 cost under 0.05% more up to 512
/// pairs, 3.6% at 1,024 and 7.5% at 1,371, about the most one transaction's 2^24 gas buys;
/// chunks of 128 cost 4.8%, 11.8% and 19.9% there.
const CHUNK: usize = 512;
/// The widest bucket window [`window_bits`] picks, enough for a chunk's terms.
const MAX_WIDTH: usize = 9;

/// The most each of the scratch's buffers holds: a chunk's terms, the terms of a call below
/// [`BUCKETS_FROM`] pairs, their digits at the narrowest window, and the widest window's buckets.
const TERMS: usize = 4 * CHUNK;
const TABLES: usize = 4 * (BUCKETS_FROM - 1);
const DIGITS: usize = TERMS * (64 / 2 + 1);
const BUCKETS: usize = 1 << (MAX_WIDTH - 1);

/// What a call works in, kept from call to call: the guest's heap never frees, so a call
/// allocating its own would leave it behind on every call. Each buffer is allocated once, at its
/// most, on the first call, and never grows: 625,956 bytes in all.
pub(crate) struct Scratch {
    /// The GLS points and their 64-bit scalars.
    terms: Vec<(G2, u64)>,
    /// Straus: each term's `P, 3P, 5P, 7P` and width-4 NAF.
    tables: Vec<[G2; 4]>,
    naf: Vec<[i8; NAF_POSITIONS]>,
    /// Pippenger: each term's signed digits, `windows` apart, and one window's buckets.
    digits: Vec<i16>,
    buckets: Vec<Option<G2>>,
}

impl Scratch {
    /// Allocates nothing, so a run that makes no call pays nothing for it.
    pub(crate) const fn new() -> Self {
        Self {
            terms: Vec::new(),
            tables: Vec::new(),
            naf: Vec::new(),
            digits: Vec::new(),
            buckets: Vec::new(),
        }
    }
}

/// Empties `buffer` with room for `most` items: one allocation of exactly that on the first
/// call, none after, since no call needs more.
fn empty<T>(buffer: &mut Vec<T>, most: usize) {
    buffer.clear();
    buffer.reserve_exact(most);
}

/// `Σ [k_i]Q_i` over the EIP-2537 pairs, encoded; `None` when the input is not a non-empty whole
/// number of pairs, a padding byte is set, or a point is not canonical, on the twist and in G2.
pub(crate) fn msm(pairs: &[u8], scratch: &mut Scratch) -> Option<[u8; POINT]> {
    let (pairs, rest) = pairs.as_chunks::<PAIR>();
    if pairs.is_empty() || !rest.is_empty() {
        return None;
    }
    let mut sum = None;
    for chunk in pairs.chunks(CHUNK) {
        if let Some(partial) = chunk_sum(chunk, scratch)? {
            add(&mut sum, &partial);
        }
    }
    Some(encode(&sum.unwrap_or(INFINITY)))
}

/// The sum of at most [`CHUNK`] pairs, `Some(None)` for the point at infinity; `None` when a
/// pair is invalid.
// Out of line: inlined into `msm` it costs about 1.2% more steps on a 128-pair call.
#[inline(never)]
fn chunk_sum(pairs: &[[u8; PAIR]], scratch: &mut Scratch) -> Option<Option<G2>> {
    let terms = &mut scratch.terms;
    empty(terms, TERMS);
    for pair in pairs {
        let (encoded, scalar) = pair.split_first_chunk::<POINT>()?;
        let point = decode(encoded)?;
        if point == INFINITY {
            continue;
        }
        if !in_g2(&point) {
            return None;
        }
        let digits = gls_digits(&reduce(scalar));
        if digits == [0; 4] {
            continue;
        }
        for (image, digit) in images(&point).into_iter().zip(digits) {
            if digit != 0 {
                terms.push((image, digit));
            }
        }
    }
    Some(if pairs.len() < BUCKETS_FROM {
        straus(scratch)
    } else {
        pippenger(scratch)
    })
}

/// Whether a canonical point other than infinity is on the twist and in G2; the subgroup test
/// assumes the point is on the twist.
fn in_g2(point: &G2) -> bool {
    on_twist(point) && bls12_pairing::in_g2(point)
}

/// `k mod r` for a 32-byte big-endian scalar.
fn reduce(scalar: &[u8]) -> [u64; 4] {
    let mut k = [0u64; 4];
    for (limb, chunk) in k.iter_mut().zip(scalar.as_chunks::<8>().0.iter().rev()) {
        *limb = u64::from_be_bytes(*chunk);
    }
    mul_add_mod(&k, &[1, 0, 0, 0], &[0; 4], &R)
}

/// The base-|x| digits of `k < r`, least significant first: `k = Σ d_j |x|^j`, each below 2^64
/// since `r < |x|^4`.
fn gls_digits(k: &[u64; 4]) -> [u64; 4] {
    let divisor = u128::from(X_ABS);
    let mut rest = *k;
    let mut digits = [0u64; 4];
    for digit in digits.iter_mut().take(3) {
        let mut remainder = 0u128;
        for limb in rest.iter_mut().rev() {
            let current = (remainder << 64) | u128::from(*limb);
            *limb = (current / divisor) as u64;
            remainder = current % divisor;
        }
        *digit = remainder as u64;
    }
    digits[3] = rest[0];
    digits
}

/// `(-ψ)^j(Q)` for j from 0 to 3 and a finite `Q`. With `ψ(Q) = (x', y')` and
/// `ψ²(x, y) = (x·PSI2_C1, -y)`: `-ψ(Q) = (x', -y')`, `ψ²(Q) = (x·PSI2_C1, -y)` and
/// `-ψ³(Q) = -ψ²(ψ(Q)) = (x'·PSI2_C1, y')`.
fn images(q: &G2) -> [G2; 4] {
    let psi_q = psi(q);
    [*q, negate(&psi_q), negate(&scale_x(q)), scale_x(&psi_q)]
}

/// `ψ(Q) = (conj(x)·PSI_C1, conj(y)·PSI_C2)` for a finite `Q`.
fn psi(point: &G2) -> G2 {
    let mut image = *point;
    for (coordinate, constant) in image.iter_mut().zip([&PSI_C1, &PSI_C2]) {
        negate_fp(&mut coordinate[6..]);
        mul(coordinate, constant);
    }
    image
}

/// `(x·PSI2_C1, y)`, which is `-ψ²(Q)`.
fn scale_x(point: &G2) -> G2 {
    let mut image = *point;
    mul(&mut image[0], &PSI2_C1);
    image
}

/// `-Q` for a finite `Q`.
fn negate(point: &G2) -> G2 {
    let mut out = *point;
    for half in out[1].as_chunks_mut::<6>().0 {
        negate_fp(half);
    }
    out
}

/// `a = -a mod p` for the six limbs of an `a < p`.
fn negate_fp(a: &mut [u64]) {
    if a.iter().all(|limb| *limb == 0) {
        return;
    }
    let mut borrow = false;
    for (limb, modulus) in a.iter_mut().zip(P) {
        let (difference, first) = modulus.overflowing_sub(*limb);
        let (difference, second) = difference.overflowing_sub(u64::from(borrow));
        *limb = difference;
        borrow = first || second;
    }
}

/// `sum += p` for a finite `p`, with `None` for the point at infinity.
fn add(sum: &mut Option<G2>, p: &G2) {
    add_to(sum, p);
}

fn double(sum: &mut Option<G2>) {
    // The sum stays at infinity through a call's leading zero positions, and the check costs less
    // than the call: 918 steps a one-point call without it.
    if sum.is_some() {
        double_in_place(sum);
    }
}

/// The positions of a width-4 NAF of a 64-bit scalar, one more than its bits for a final carry.
const NAF_POSITIONS: usize = 65;

/// Interleaved width-4 NAF: each term's `P, 3P, 5P, 7P` and one run over the positions.
fn straus(scratch: &mut Scratch) -> Option<G2> {
    let Scratch {
        terms, tables, naf, ..
    } = scratch;
    empty(tables, TABLES);
    tables.extend(terms.iter().map(|(point, _)| odd_multiples(point)));
    empty(naf, TABLES);
    naf.extend(terms.iter().map(|(_, k)| naf4(*k)));
    let mut sum = None;
    for position in (0..NAF_POSITIONS).rev() {
        double(&mut sum);
        for (table, digits) in tables.iter().zip(naf.iter()) {
            let digit = digits[position];
            if digit != 0 {
                let entry = &table[usize::from(digit.unsigned_abs() >> 1) & 3];
                if digit > 0 {
                    add(&mut sum, entry);
                } else {
                    add(&mut sum, &negate(entry));
                }
            }
        }
    }
    sum
}

/// `P, 3P, 5P, 7P` for a point of G2 other than infinity: none of them is infinity and no two
/// share an x, since G2 has prime order r > 14.
fn odd_multiples(point: &G2) -> [G2; 4] {
    let mut twice = Some(*point);
    double(&mut twice);
    let twice = twice.unwrap_or(INFINITY);
    let mut table = [*point; 4];
    let mut next = Some(*point);
    for entry in table.iter_mut().skip(1) {
        add(&mut next, &twice);
        *entry = next.unwrap_or(INFINITY);
    }
    table
}

/// Width-4 NAF of `k`: odd digits from -7 to 7, each followed by at least three zeros, summing to
/// `k`.
fn naf4(k: u64) -> [i8; NAF_POSITIONS] {
    let mut digits = [0i8; NAF_POSITIONS];
    let mut rest = u128::from(k);
    let mut position = 0usize;
    while rest != 0 {
        let zeros = rest.trailing_zeros() as usize;
        rest >>= zeros;
        position += zeros;
        let window = (rest & 15) as i8;
        let digit = if window >= 8 { window - 16 } else { window };
        rest = if digit < 0 {
            (rest >> 4) + 1
        } else {
            rest >> 4
        };
        if let Some(slot) = digits.get_mut(position) {
            *slot = digit;
        }
        position += 4;
    }
    digits
}

/// Buckets by window of `c` bits with signed digits in `(-2^(c-1), 2^(c-1)]`: per window, each
/// term into the bucket of its digit's magnitude, negated for a negative digit, then the buckets
/// summed by weight through a running sum.
fn pippenger(scratch: &mut Scratch) -> Option<G2> {
    let Scratch {
        terms,
        digits,
        buckets,
        ..
    } = scratch;
    let width = window_bits(terms.len());
    let windows = windows(width);
    empty(digits, DIGITS);
    for (_, k) in terms.iter() {
        signed_digits(*k, width, windows, digits);
    }
    empty(buckets, BUCKETS);
    buckets.resize(1 << (width - 1), None);
    let mut sum = None;
    for window in (0..windows).rev() {
        for _ in 0..width {
            double(&mut sum);
        }
        buckets.fill(None);
        for ((point, _), digit) in terms
            .iter()
            .zip(digits.iter().skip(window).step_by(windows))
        {
            if *digit == 0 {
                continue;
            }
            let Some(bucket) = buckets.get_mut(usize::from(digit.unsigned_abs()) - 1) else {
                continue;
            };
            if *digit > 0 {
                add(bucket, point);
            } else {
                add(bucket, &negate(point));
            }
        }
        let mut running = None;
        let mut total = None;
        for bucket in buckets.iter().rev() {
            if let Some(point) = bucket {
                add(&mut running, point);
            }
            if let Some(point) = running {
                add(&mut total, &point);
            }
        }
        if let Some(point) = total {
            add(&mut sum, &point);
        }
    }
    sum
}

/// The windows of `width` bits a 64-bit scalar's signed digits take: one past `64 / width` for
/// the carry of the top window when `width` divides 64, and the top window's own bits otherwise,
/// which stay at most `2^(width-1)` with the carry, so no carry leaves it.
fn windows(width: usize) -> usize {
    64 / width + 1
}

/// The window width with the fewest additions for `n` terms: `windows · (n + 2^width)`.
fn window_bits(n: usize) -> usize {
    (2..=MAX_WIDTH)
        .min_by_key(|width| windows(*width) * (n + (1 << width)))
        .unwrap_or(6)
}

/// Appends `k` as `windows` signed digits of `width` bits, least significant first.
fn signed_digits(k: u64, width: usize, windows: usize, out: &mut Vec<i16>) {
    let mask = (1u64 << width) - 1;
    let half = 1i32 << (width - 1);
    let mut carry = 0i32;
    for window in 0..windows {
        let shift = u32::try_from(width * window).unwrap_or(u32::MAX);
        let chunk = (k.checked_shr(shift).unwrap_or(0) & mask) as i32 + carry;
        carry = i32::from(chunk > half);
        out.push((chunk - (carry << width)) as i16);
    }
}

/// An EIP-2537 G2 point as limbs: `None` when a padding byte is set or a coordinate is not below
/// p.
fn decode(encoded: &[u8; POINT]) -> Option<G2> {
    let mut point = INFINITY;
    for (limbs, field) in point
        .as_flattened_mut()
        .as_chunks_mut::<6>()
        .0
        .iter_mut()
        .zip(encoded.as_chunks::<FIELD>().0)
    {
        let (padding, value) = field.split_at(FIELD - 48);
        if padding.iter().any(|byte| *byte != 0) {
            return None;
        }
        for (limb, chunk) in limbs.iter_mut().zip(value.as_chunks::<8>().0.iter().rev()) {
            *limb = u64::from_be_bytes(*chunk);
        }
        if !below_p(limbs) {
            return None;
        }
    }
    Some(point)
}

fn below_p(a: &Fp) -> bool {
    for (limb, modulus) in a.iter().zip(P).rev() {
        if *limb != modulus {
            return *limb < modulus;
        }
    }
    false
}

fn encode(point: &G2) -> [u8; POINT] {
    let mut out = [0u8; POINT];
    for (field, limbs) in out
        .as_chunks_mut::<FIELD>()
        .0
        .iter_mut()
        .zip(point.as_flattened().as_chunks::<6>().0)
    {
        for (chunk, limb) in field[FIELD - 48..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(limbs.iter().rev())
        {
            *chunk = limb.to_be_bytes();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Crypto, HostCrypto};

    /// The G2 generator, EIP-2537 encoded.
    fn generator() -> [u8; POINT] {
        point_from_hex([
            "024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8",
            "13e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e",
            "0ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801",
            "0606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be",
        ])
    }

    /// A point on the twist outside G2, from EEST's `bls_g2mul_g2_not_in_correct_subgroup`.
    fn outside_g2() -> [u8; POINT] {
        point_from_hex([
            "197bfd0342bbc8bee2beced2f173e1a87be576379b343e93232d6cef98d84b1d696e5612ff283ce2cfdccb2cfb65fa0c",
            "184e811f55e6f9d84d77d2f79102fd7ea7422f4759df5bf7f6331d550245e3f1bcf6a30e3b29110d85e0ca16f9f6ae7a",
            "0f10e1eb3c1e53d2ad9cf2d398b2dc22c5842fab0a74b174f691a7e914975da3564d835cd7d2982815b8ac57f507348f",
            "0767d1c453890f1b9110fda82f5815c27281aba3f026ee868e4176a0654feea41a96575e0c4d58a14dbfbcc05b5010b1",
        ])
    }

    fn point_from_hex(coordinates: [&str; 4]) -> [u8; POINT] {
        let mut out = [0u8; POINT];
        for (field, hex) in out.as_chunks_mut::<FIELD>().0.iter_mut().zip(coordinates) {
            field[16..].copy_from_slice(&primitives::hex::decode(hex).expect("hex"));
        }
        out
    }

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn random_limbs(state: &mut u64) -> [u64; 4] {
        [next(state), next(state), next(state), next(state)]
    }

    fn scalar_bytes(limbs: [u64; 4]) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (chunk, limb) in out
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(limbs.iter().rev())
        {
            *chunk = limb.to_be_bytes();
        }
        out
    }

    /// `[k]G` through the host arm.
    fn multiple(k: [u64; 4]) -> [u8; POINT] {
        let mut pair = [0u8; PAIR];
        pair[..POINT].copy_from_slice(&generator());
        pair[POINT..].copy_from_slice(&scalar_bytes(k));
        HostCrypto.bls12_g2_msm(&pair).expect("a valid pair")
    }

    fn limbs(point: &[u8; POINT]) -> G2 {
        decode(point).expect("canonical")
    }

    fn pairs(entries: &[([u8; POINT], [u8; 32])]) -> Vec<u8> {
        entries
            .iter()
            .flat_map(|(point, scalar)| point.iter().chain(scalar).copied())
            .collect()
    }

    /// Both arms on one input, the ZisK arm with its scratch fresh and with `scratch` as an
    /// earlier call left it.
    fn check(input: &[u8], scratch: &mut Scratch) -> Option<[u8; POINT]> {
        let expected = HostCrypto.bls12_g2_msm(input);
        assert_eq!(msm(input, &mut Scratch::new()), expected);
        assert_eq!(msm(input, scratch), expected);
        expected
    }

    fn edge_scalars() -> [[u64; 4]; 6] {
        let mut r_minus_one = R;
        r_minus_one[0] -= 1;
        let mut r_plus_one = R;
        r_plus_one[0] += 1;
        [
            [0; 4],
            [1, 0, 0, 0],
            r_minus_one,
            R,
            r_plus_one,
            [u64::MAX; 4],
        ]
    }

    #[test]
    fn psi_acts_as_x_and_the_images_are_its_negated_powers() {
        let g = limbs(&generator());
        assert!(in_g2(&g));
        let mut state = 0x9_u64;
        let mut samples = vec![[1, 0, 0, 0]];
        samples.extend((0..6).map(|_| random_limbs(&mut state)));
        for k in samples {
            let q = limbs(&multiple(k));
            // ψ(Q) = [x]Q = -[|x|]Q.
            let x_q = limbs(&multiple(mul_add_mod(&k, &[X_ABS, 0, 0, 0], &[0; 4], &R)));
            assert_eq!(psi(&q), negate(&x_q));
            let images = images(&q);
            assert_eq!(images[0], q);
            for j in 0..3 {
                assert_eq!(images[j + 1], negate(&psi(&images[j])), "image {}", j + 1);
            }
        }
    }

    #[test]
    fn gls_digits_recombine_to_the_scalar() {
        let mut state = 0x7_u64;
        let mut cases = vec![[X_ABS, 0, 0, 0], [0, 1, 0, 0]];
        cases.extend(edge_scalars().map(|k| mul_add_mod(&k, &[1, 0, 0, 0], &[0; 4], &R)));
        cases.extend((0..2000).map(|_| {
            let k = random_limbs(&mut state);
            mul_add_mod(&k, &[1, 0, 0, 0], &[0; 4], &R)
        }));
        for k in cases {
            let digits = gls_digits(&k);
            assert!(digits.iter().take(3).all(|d| *d < X_ABS), "{k:x?}");
            // Horner over |x|; every partial value is below r, so no reduction happens.
            let mut value = [0u64; 4];
            for digit in digits.iter().rev() {
                value = mul_add_mod(
                    &value,
                    &[X_ABS, 0, 0, 0],
                    &[*digit, 0, 0, 0],
                    &[u64::MAX; 4],
                );
            }
            assert_eq!(value, k, "{k:x?}");
        }
    }

    #[test]
    fn naf4_and_signed_digits_sum_to_the_scalar() {
        let mut state = 0x5_u64;
        let mut cases = vec![
            0u64,
            1,
            7,
            8,
            9,
            15,
            16,
            u64::MAX,
            1 << 63,
            0x5555_5555_5555_5555,
        ];
        cases.extend((0..5000).map(|_| next(&mut state)));
        for k in cases {
            let naf = naf4(k);
            let mut total = 0i128;
            let mut last: Option<usize> = None;
            for (position, digit) in naf.iter().enumerate() {
                if *digit != 0 {
                    assert!(digit % 2 != 0 && (-7..=7).contains(digit), "{k:#x}");
                    if let Some(previous) = last {
                        assert!(position - previous >= 4, "{k:#x}");
                    }
                    last = Some(position);
                    total += i128::from(*digit) << position;
                }
            }
            assert_eq!(total, i128::from(k));
            for width in 2..=12 {
                let mut digits = Vec::new();
                signed_digits(k, width, windows(width), &mut digits);
                assert_eq!(digits.len(), windows(width));
                let half = 1i16 << (width - 1);
                assert!(digits.iter().all(|d| *d > -half && *d <= half), "{k:#x}");
                let sum: i128 = digits
                    .iter()
                    .enumerate()
                    .map(|(window, digit)| i128::from(*digit) << (width * window))
                    .sum();
                assert_eq!(sum, i128::from(k), "{k:#x} width {width}");
            }
        }
    }

    /// Random points and scalars on both sides of [`BUCKETS_FROM`], then the same with edge
    /// scalars, a point at infinity, a repeated point and an opposite one; and sums at infinity.
    #[test]
    fn msm_matches_the_host_arm() {
        let mut state = 0x42_u64;
        let mut scratch = Scratch::new();
        for count in [
            1usize,
            2,
            3,
            6,
            8,
            BUCKETS_FROM - 1,
            BUCKETS_FROM,
            40,
            1,
            BUCKETS_FROM,
        ] {
            let mut entries: Vec<([u8; POINT], [u8; 32])> = (0..count)
                .map(|_| {
                    let point = multiple([next(&mut state), next(&mut state), 0, 0]);
                    (point, scalar_bytes(random_limbs(&mut state)))
                })
                .collect();
            let sum = check(&pairs(&entries), &mut scratch);
            assert!(sum.is_some_and(|sum| sum != [0; POINT]));
            for (entry, edge) in entries.iter_mut().zip(edge_scalars()) {
                entry.1 = scalar_bytes(edge);
            }
            let first = entries[0];
            let opposite = encode(&negate(&limbs(&first.0)));
            entries.push(([0; POINT], scalar_bytes([5, 0, 0, 0])));
            entries.push(first);
            entries.push((opposite, first.1));
            check(&pairs(&entries), &mut scratch);
            // Q·k + (-Q)·k for every pair: each bucket and the sum meet their negation.
            let cancelling: Vec<([u8; POINT], [u8; 32])> = entries
                .iter()
                .filter(|(point, _)| *point != [0; POINT])
                .flat_map(|(point, scalar)| {
                    [(*point, *scalar), (encode(&negate(&limbs(point))), *scalar)]
                })
                .collect();
            assert_eq!(check(&pairs(&cancelling), &mut scratch), Some([0; POINT]));
        }
    }

    fn random_entries(count: usize, state: &mut u64) -> Vec<([u8; POINT], [u8; 32])> {
        (0..count)
            .map(|_| {
                let point = multiple([next(state), next(state), 0, 0]);
                (point, scalar_bytes(random_limbs(state)))
            })
            .collect()
    }

    /// Calls of more than one chunk: on and around the boundaries, a last chunk short enough
    /// for NAF, chunks whose sums cancel, and a chunk summing to infinity before a finite one.
    #[test]
    fn chunks_sum_as_one_call() {
        let mut state = 0x77_u64;
        let mut scratch = Scratch::new();
        for count in [
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            CHUNK + BUCKETS_FROM,
            2 * CHUNK + 3,
        ] {
            let entries = random_entries(count, &mut state);
            let sum = check(&pairs(&entries), &mut scratch);
            assert!(sum.is_some_and(|sum| sum != [0; POINT]), "{count} pairs");
        }
        let entries = random_entries(CHUNK, &mut state);
        let opposites: Vec<([u8; POINT], [u8; 32])> = entries
            .iter()
            .map(|(point, scalar)| (encode(&negate(&limbs(point))), *scalar))
            .collect();
        let cancelling = [entries.clone(), opposites].concat();
        assert_eq!(check(&pairs(&cancelling), &mut scratch), Some([0; POINT]));
        let mut zero_first = entries.clone();
        for entry in &mut zero_first {
            entry.1 = scalar_bytes(R);
        }
        zero_first.extend(random_entries(3, &mut state));
        let sum = check(&pairs(&zero_first), &mut scratch);
        assert!(sum.is_some_and(|sum| sum != [0; POINT]));
    }

    /// The scratch never holds more than its bounds, whatever the calls' sizes.
    #[test]
    fn the_scratch_stays_within_its_bounds() {
        let mut state = 0x99_u64;
        let mut scratch = Scratch::new();
        for count in [1, BUCKETS_FROM - 1, BUCKETS_FROM, 3 * CHUNK + 5, 2, CHUNK] {
            let entries = random_entries(count, &mut state);
            check(&pairs(&entries), &mut scratch);
            assert!(scratch.terms.capacity() <= TERMS);
            assert!(scratch.tables.capacity() <= TABLES);
            assert!(scratch.naf.capacity() <= TABLES);
            assert!(scratch.digits.capacity() <= DIGITS);
            assert!(scratch.buckets.capacity() <= BUCKETS);
        }
        let bytes = TERMS * size_of::<(G2, u64)>()
            + TABLES * (size_of::<[G2; 4]>() + NAF_POSITIONS)
            + DIGITS * size_of::<i16>()
            + BUCKETS * size_of::<Option<G2>>();
        assert_eq!(bytes, 625_956);
    }

    /// Calls of 1 to 12 pairs (both sides of [`BUCKETS_FROM`]) of random G2 points with random,
    /// edge and small scalars, some pairs repeated, negated or at infinity, against the host arm.
    /// BLS12_G2_MSM_CASES sets the count for a long run.
    #[test]
    fn random_calls_match_the_host_arm() {
        let cases: usize = std::env::var("BLS12_G2_MSM_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(24);
        let mut state = 0x3_u64;
        let mut scratch = Scratch::new();
        let edges = edge_scalars();
        for case in 0..cases {
            let count = 1 + case % 12;
            let mut entries = random_entries(count, &mut state);
            for (index, entry) in entries.iter_mut().enumerate() {
                match next(&mut state) % 8 {
                    0 => entry.1 = scalar_bytes(edges[index % edges.len()]),
                    1 => entry.1 = scalar_bytes([next(&mut state) % 16, 0, 0, 0]),
                    2 => entry.0 = [0; POINT],
                    _ => {}
                }
            }
            if count > 1 && case % 3 == 0 {
                let first = entries[0];
                entries[count - 1] = match case % 2 {
                    0 => first,
                    _ => (encode(&negate(&limbs(&first.0))), first.1),
                };
            }
            check(&pairs(&entries), &mut scratch);
        }
    }

    /// A G2 point scaled by s = 2, (4x, 8y), lies on y² = x³ + 256ξ, off the twist, and still
    /// passes ψ(Q) = [x]Q, since the scaling commutes with ψ for s in Fp: the subgroup test is
    /// exact only on the twist, so the twist check must come first.
    #[test]
    fn the_twist_check_is_needed() {
        let g = limbs(&generator());
        let mut scaled = g;
        mul(&mut scaled[0], &[4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        mul(&mut scaled[1], &[8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(bls12_pairing::in_g2(&scaled));
        assert!(!on_twist(&scaled));
        assert!(!in_g2(&scaled));
        let mut scratch = Scratch::new();
        let k = scalar_bytes([7, 0, 0, 0]);
        assert_eq!(check(&pairs(&[(encode(&scaled), k)]), &mut scratch), None);
    }

    /// The twist's points of each small prime order dividing h2, alone and added to a G2 point,
    /// are rejected as the host arm rejects them, in a call of one pair and as the last of 12.
    #[test]
    fn points_outside_g2_are_rejected() {
        use blst::{
            BLST_ERROR, blst_p2, blst_p2_add_or_double_affine, blst_p2_affine, blst_p2_from_affine,
            blst_p2_mult, blst_p2_to_affine, blst_p2_uncompress,
        };

        use crate::bls12_381_tower::syscall::fp_limbs;
        use crate::host::bigint;

        let mul_by = |q: &blst_p2_affine, k: &[u64]| {
            let bytes: Vec<u8> = k.iter().flat_map(|limb| limb.to_le_bytes()).collect();
            let mut projective = blst_p2::default();
            let mut product = blst_p2::default();
            let mut out = blst_p2_affine::default();
            // SAFETY: live points and the scalar's bytes.
            unsafe {
                blst_p2_from_affine(&mut projective, q);
                blst_p2_mult(&mut product, &projective, bytes.as_ptr(), bytes.len() * 8);
                blst_p2_to_affine(&mut out, &product);
            }
            out
        };
        let encoded = |q: &blst_p2_affine| {
            let mut point = INFINITY;
            for (half, value) in point
                .as_flattened_mut()
                .as_chunks_mut::<6>()
                .0
                .iter_mut()
                .zip([&q.x.fp[0], &q.x.fp[1], &q.y.fp[0], &q.y.fp[1]])
            {
                *half = fp_limbs(value);
            }
            encode(&point)
        };
        let h2 = bigint::from_be_bytes(
            &primitives::hex::decode(
                "05d543a95414e7f1091d50792876a202cd91de4547085abaa68a205b2e5a7ddfa628f1cb4d9e82ef21537e293a6691ae1616ec6e786f0c70cf1c38e31c7238e5",
            )
            .expect("hex"),
        );
        let order = bigint::mul(&h2, &R);
        let mut twist_points = (5000u64..).filter_map(|x| {
            let mut bytes = [0u8; 96];
            bytes[0] = 0x80;
            bytes[88..].copy_from_slice(&x.to_be_bytes());
            let mut q = blst_p2_affine::default();
            // SAFETY: 96 readable bytes and a writable point.
            (unsafe { blst_p2_uncompress(&mut q, bytes.as_ptr()) } == BLST_ERROR::BLST_SUCCESS)
                .then_some(q)
        });
        let mut state = 0x13_u64;
        let mut scratch = Scratch::new();
        let k = scalar_bytes(random_limbs(&mut state));
        let mut rejected = 0;
        for prime in [13u64, 23, 2713, 11953, 262_069] {
            let mut cofactor = order.clone();
            loop {
                let (quotient, remainder) = bigint::div_rem(&cofactor, &[prime]);
                if remainder.iter().any(|limb| *limb != 0) {
                    break;
                }
                cofactor = quotient;
            }
            for _ in 0..3 {
                let Some(point) = twist_points.next() else {
                    break;
                };
                let mut small = mul_by(&point, &cofactor);
                if encoded(&small) == [0; POINT] {
                    continue;
                }
                while encoded(&mul_by(&small, &[prime])) != [0; POINT] {
                    small = mul_by(&small, &[prime]);
                }
                let g = limbs(&multiple(random_limbs(&mut state)));
                let mut projective = blst_p2::default();
                let mut sum = blst_p2::default();
                let mut shifted = blst_p2_affine::default();
                let g_affine = blst_p2_affine {
                    x: crate::bls12_381_tower::syscall::fp2(&g[0]),
                    y: crate::bls12_381_tower::syscall::fp2(&g[1]),
                };
                // SAFETY: live points.
                unsafe {
                    blst_p2_from_affine(&mut projective, &g_affine);
                    blst_p2_add_or_double_affine(&mut sum, &projective, &small);
                    blst_p2_to_affine(&mut shifted, &sum);
                }
                for bad in [encoded(&small), encoded(&shifted)] {
                    assert_eq!(check(&pairs(&[(bad, k)]), &mut scratch), None);
                    let mut entries = random_entries(11, &mut state);
                    entries.push((bad, k));
                    assert_eq!(check(&pairs(&entries), &mut scratch), None);
                    rejected += 1;
                }
            }
        }
        assert!(rejected >= 20, "{rejected} points");
    }

    #[test]
    fn invalid_inputs_are_rejected_wherever_they_are() {
        let mut state = 0x11_u64;
        let mut scratch = Scratch::new();
        let mut padded = generator();
        padded[0] = 1;
        let mut at_p = generator();
        at_p[16..64].copy_from_slice(
            &encode(&{
                let mut point = INFINITY;
                point[0][..6].copy_from_slice(&P);
                point
            })[16..64],
        );
        let mut off_twist = generator();
        off_twist[255] ^= 1;
        let k = scalar_bytes(random_limbs(&mut state));
        for invalid in [padded, at_p, off_twist, outside_g2()] {
            for count in [1, 2, BUCKETS_FROM, CHUNK + 1] {
                for at in [0, count - 1] {
                    let mut entries = vec![(generator(), k); count];
                    entries[at] = (invalid, k);
                    assert_eq!(check(&pairs(&entries), &mut scratch), None);
                    // A zero scalar does not spare an invalid point.
                    entries[at].1 = [0; 32];
                    assert_eq!(check(&pairs(&entries), &mut scratch), None);
                }
            }
        }
        for length in [0, 1, PAIR - 1, PAIR + 1, 2 * PAIR - 1] {
            assert_eq!(
                check(&vec![0; length], &mut scratch),
                None,
                "{length} bytes"
            );
        }
    }
}
