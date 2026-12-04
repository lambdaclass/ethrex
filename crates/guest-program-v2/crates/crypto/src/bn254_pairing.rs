//! The BN254 pairing check (EIP-197, `alt_bn128_pairing_check`): every pair's points checked,
//! the pairs with no point at infinity through one optimal ate Miller loop, and one final
//! exponentiation ([`crate::bn254_final_exp`]), all on ZisK's in-place Fp2 operations.
//!
//! A pair is a G1 point, ECADD's 64-byte encoding ([`bn254_g1::decode`]), then a G2 point: x and
//! y in Fp2, each imaginary part first, 32 bytes big-endian per part; (0, 0) is the point at
//! infinity. Any other must have every part below p, lie on the twist y² = x³ + 3/ξ, which
//! ziskos's `is_on_curve_twist_bn254_c` decides, and be in the order-r subgroup
//! ([`bn254_g2::in_g2`]). Any invalid point fails the whole call, as in the spec, whether or not
//! its pair is skipped.
//!
//! The Miller loop runs over 6x + 2 in signed digits, affine on the twist, every pair at once: one
//! squaring of the accumulator per digit, then each pair's line. A line through T and T or T and
//! Q, untwisted into Fp12 and divided by y_P, is 1 + (λ·x′ + (λ·x_T − y_T)·y′·v)·w, with λ the
//! twist's slope, x′ = −x_P/y_P and y′ = 1/y_P: a factor in Fp, which the final exponentiation
//! sends to 1, as it does the vertical lines a signed digit leaves out. The loop closes with the
//! lines to ψ(Q) and −ψ²(Q), ψ the twist's Frobenius.
//!
//! A slope's denominator is never zero for checked points: T = [k]Q with 1 ≤ k < 6x + 2 ≪ r and
//! Q of prime order r, so T is never the point at infinity, never of order 2 (2·y_T ≠ 0) and
//! never ±Q when Q is added (2k ≠ ±1 mod r); ψ acts on G2 as [p], p ≡ 6x² (mod r), and
//! 6x + 2 ∓ 6x² and 6x + 2 + 6x² ± p² (p² ≡ −(36x³ + 18x² + 6x + 1)) are nonzero and smaller than
//! r, so neither closing line meets T's x. So each slope's inverse is asked of ziskos's hint for a
//! nonzero element, and checked ([`bn254_final_exp::inverse`]).
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use alloc::vec::Vec;

use crate::BN254_PAIR_LEN;
use crate::bn254_final_exp::{
    self as tower, Fp2, Fp6, Fp12, GAMMA, MINUS_ONE, ONE, THREE, ZERO, ZERO6, ZERO12, add,
    add_v_times, add6, double, inverse, mul, square, sub,
};
use crate::bn254_g1;
use crate::bn254_g2::{self, G2};

/// 6x + 2 in signed binary digits (non-adjacent form), least significant first: bit i of
/// `LOOP_POSITIVE` or `LOOP_NEGATIVE` is a digit +1 or −1 at 2^i. 22 nonzero digits, the top one
/// at 2^65, against 26 in the spec's encoding (py_ecc's `pseudo_binary_encoding`).
const LOOP_POSITIVE: u128 = 0x2_2002_0042_0080_4028;
const LOOP_NEGATIVE: u128 = 0x8288_9008_420A_0480;
/// The top digit's position: the loop starts with T = Q there.
const LOOP_TOP: u32 = 65;

/// One pair's state in the Miller loop.
struct Pair {
    /// −x_P/y_P and 1/y_P, Fp2 elements with a zero imaginary part.
    xp: Fp2,
    yp: Fp2,
    q: G2,
    /// −y_Q, for the negative digits.
    minus_qy: Fp2,
    t: G2,
}

/// `e(P1, Q1)·…·e(Pn, Qn) == 1` for the encoded pairs, or `None` when the length is not a
/// multiple of 192 or a point is invalid.
///
/// Out of line: inlined into `evm::precompiles::run`, it would reshape that function's frame and
/// dispatch for every precompile.
#[inline(never)]
pub(crate) fn pairing_check(pairs: &[u8]) -> Option<bool> {
    if !pairs.len().is_multiple_of(BN254_PAIR_LEN) {
        return None;
    }
    let pairs = pairs.as_chunks::<BN254_PAIR_LEN>().0;
    match pairs {
        [] => return Some(true),
        [pair] => return one_pair(pair),
        _ => {}
    }
    let mut finite = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let (g1, g2) = pair.split_at(64);
        let p = bn254_g1::decode(g1.try_into().ok()?)?;
        let q = decode_g2(g2.try_into().ok()?)?;
        if p != bn254_g1::INFINITY && q != [ZERO; 2] {
            finite.push(prepared(&p, &q));
        }
    }
    if finite.is_empty() {
        return Some(true);
    }
    let mut f = ZERO12;
    miller_loop(&mut f, &mut finite);
    let mut e = ZERO12;
    Some(tower::final_exponentiation(&mut e, &f) && tower::is_one(&e))
}

/// One pair, without a pairing: e(P, Q) is 1 exactly when P or Q is the point at infinity, the
/// pairing being non-degenerate on G1 and G2, both of prime order r. Two points at infinity,
/// every byte zero, leave nothing to check, and a word at a time that costs less than decoding
/// them.
fn one_pair(pair: &[u8; BN254_PAIR_LEN]) -> Option<bool> {
    if pair
        .as_chunks::<8>()
        .0
        .iter()
        .all(|word| u64::from_ne_bytes(*word) == 0)
    {
        return Some(true);
    }
    let (g1, g2) = pair.split_at(64);
    let p = bn254_g1::decode(g1.try_into().ok()?)?;
    let q = decode_g2(g2.try_into().ok()?)?;
    Some(p == bn254_g1::INFINITY || q == [ZERO; 2])
}

/// A G2 point from its 128 bytes, or `None` when a part is p or more, or the point is neither
/// (0, 0) nor on the twist and in G2.
fn decode_g2(encoded: &[u8; 128]) -> Option<G2> {
    let parts = encoded.as_chunks::<32>().0;
    let mut point = [ZERO; 2];
    // Imaginary part first in the encoding, real part first in an element.
    for (coordinate, halves) in point.iter_mut().zip(parts.as_chunks::<2>().0) {
        for (limbs, part) in coordinate
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(halves.iter().rev())
        {
            *limbs = bn254_g1::limbs(part);
            if !bn254_g1::below_p(limbs) {
                return None;
            }
        }
    }
    if point == [ZERO; 2] {
        return Some(point);
    }
    // SAFETY: 16 readable limbs.
    let on_twist = unsafe { syscall::is_on_curve_twist_bn254_c(point.as_ptr().cast()) == 1 };
    // On the twist, canonical and finite, as the membership test requires.
    (on_twist && bn254_g2::in_g2(&point)).then_some(point)
}

/// A finite pair's loop state: x′ = −x_P/y_P and y′ = 1/y_P (y_P ≠ 0, G1 having no point of
/// order 2), and T = Q.
fn prepared(p: &bn254_g1::Point, q: &G2) -> Pair {
    let mut yp = ZERO;
    yp[..4].copy_from_slice(&p.y);
    let yp = inverse(&yp);
    let mut xp = ZERO;
    xp[..4].copy_from_slice(&p.x);
    mul(&mut xp, &yp);
    mul(&mut xp, &MINUS_ONE);
    let mut minus_qy = q[1];
    mul(&mut minus_qy, &MINUS_ONE);
    Pair {
        xp,
        yp,
        q: *q,
        minus_qy,
        t: *q,
    }
}

/// The product of the pairs' Miller functions f_{6x+2,Q}(P), times their closing lines, into `f`.
fn miller_loop(f: &mut Fp12, pairs: &mut [Pair]) {
    let mut buffers = [ZERO12, ZERO12];
    buffers[0][0][0] = ONE;
    let [first, second] = &mut buffers;
    let (mut acc, mut spare) = (first, second);
    let mut line = [ZERO; 2];
    for digit in (0..LOOP_TOP).rev() {
        tower::square12(spare, acc);
        core::mem::swap(&mut acc, &mut spare);
        for pair in pairs.iter_mut() {
            double_step(pair, &mut line);
            multiply_by_line(acc, &line);
        }
        let (positive, negative) = (
            (LOOP_POSITIVE >> digit) & 1 == 1,
            (LOOP_NEGATIVE >> digit) & 1 == 1,
        );
        if positive || negative {
            for pair in pairs.iter_mut() {
                let q = [pair.q[0], if negative { pair.minus_qy } else { pair.q[1] }];
                add_step(pair, &q, &mut line, true);
                multiply_by_line(acc, &line);
            }
        }
    }
    for pair in pairs.iter_mut() {
        // ψ(Q) = (conj(x_Q)·ξ^((p−1)/3), conj(y_Q)·ξ^((p−1)/2))
        let mut q1 = pair.q;
        for (coordinate, gamma) in q1.iter_mut().zip([&GAMMA[0][1], &GAMMA[0][2]]) {
            tower::conjugate(coordinate);
            mul(coordinate, gamma);
        }
        add_step(pair, &q1, &mut line, true);
        multiply_by_line(acc, &line);
        // −ψ²(Q) = (x_Q·ξ^((p²−1)/3), −y_Q·ξ^((p²−1)/2)), and ξ^((p²−1)/2) = −1
        let mut q2 = pair.q;
        mul(&mut q2[0], &GAMMA[1][1]);
        add_step(pair, &q2, &mut line, false);
        multiply_by_line(acc, &line);
    }
    *f = *acc;
}

/// The line tangent at T, as [λ·x′, (λ·x_T − y_T)·y′], and T doubled: λ = 3·x_T²/(2·y_T),
/// x = λ² − 2·x_T, y = λ·(x_T − x) − y_T = (λ·x_T − y_T) − λ·x.
fn double_step(pair: &mut Pair, line: &mut [Fp2; 2]) {
    let [x, y] = &mut pair.t;
    let mut lambda = *y;
    double(&mut lambda);
    let scale = inverse(&lambda);
    lambda = *x;
    square(&mut lambda);
    mul(&mut lambda, &THREE);
    mul(&mut lambda, &scale);
    line_and_step(lambda, x, y, &pair.xp, &pair.yp, line, Next::Double);
}

/// The line through T and `q`, and, when `update`, T + q: λ = (y_q − y_T)/(x_q − x_T),
/// x = λ² − x_T − x_q, y = (λ·x_T − y_T) − λ·x.
fn add_step(pair: &mut Pair, q: &G2, line: &mut [Fp2; 2], update: bool) {
    let [x, y] = &mut pair.t;
    let mut denominator = q[0];
    sub(&mut denominator, x);
    let scale = inverse(&denominator);
    let mut lambda = q[1];
    sub(&mut lambda, y);
    mul(&mut lambda, &scale);
    let next = if update { Next::Add(&q[0]) } else { Next::Stay };
    line_and_step(lambda, x, y, &pair.xp, &pair.yp, line, next);
}

/// What becomes of T after its line.
enum Next<'a> {
    /// T doubled, the line being its tangent.
    Double,
    /// T plus the point of this x.
    Add(&'a Fp2),
    /// Nothing: the loop's last line.
    Stay,
}

/// The line of slope `lambda` through T = (x, y) into `line`, then T as `next` says.
fn line_and_step(
    lambda: Fp2,
    x: &mut Fp2,
    y: &mut Fp2,
    xp: &Fp2,
    yp: &Fp2,
    line: &mut [Fp2; 2],
    next: Next,
) {
    let [b0, b1] = line;
    *b0 = lambda;
    mul(b0, xp);
    // s = λ·x_T − y_T, the line's v·w coefficient before the scale and the new y's first term.
    let mut s = lambda;
    mul(&mut s, x);
    sub(&mut s, y);
    *b1 = s;
    mul(b1, yp);
    let subtrahend = match next {
        Next::Stay => return,
        Next::Add(x_q) => {
            let mut sum = *x;
            add(&mut sum, x_q);
            sum
        }
        Next::Double => {
            let mut twice = *x;
            double(&mut twice);
            twice
        }
    };
    let mut new_x = lambda;
    square(&mut new_x);
    sub(&mut new_x, &subtrahend);
    let mut new_y = lambda;
    mul(&mut new_y, &new_x);
    *y = s;
    sub(y, &new_y);
    *x = new_x;
}

/// `f *= 1 + (b0 + b1·v)·w` = (f0 + v·f1·b) + (f1 + f0·b)·w, with b = b0 + b1·v.
fn multiply_by_line(f: &mut Fp12, line: &[Fp2; 2]) {
    let mut t = ZERO6;
    sparse_mul6(&mut t, &f[1], line);
    let mut u = ZERO6;
    sparse_mul6(&mut u, &f[0], line);
    add_v_times(&mut f[0], &t, false);
    add6(&mut f[1], &u);
}

/// `c = a·(b0 + b1·v)` in Fp6: (a0·b0 + ξ·a2·b1) + (a0·b1 + a1·b0)·v + (a1·b1 + a2·b0)·v².
fn sparse_mul6(c: &mut Fp6, a: &Fp6, b: &[Fp2; 2]) {
    let mut t: Fp2;
    c[0] = a[2];
    mul(&mut c[0], &b[1]);
    mul(&mut c[0], &tower::XI);
    t = a[0];
    mul(&mut t, &b[0]);
    add(&mut c[0], &t);
    c[1] = a[0];
    mul(&mut c[1], &b[1]);
    t = a[1];
    mul(&mut t, &b[0]);
    add(&mut c[1], &t);
    c[2] = a[1];
    mul(&mut c[2], &b[1]);
    t = a[2];
    mul(&mut t, &b[0]);
    add(&mut c[2], &t);
}

/// ziskos's C symbols, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// 1 when the 16 limbs at `p` are a point on the twist, or (0, 0).
        pub fn is_on_curve_twist_bn254_c(p: *const u64) -> u8;
    }
}

/// The check through arkworks.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
mod syscall {
    use ark_bn254::G2Affine;
    use ark_ff::Zero;

    use super::G2;
    use crate::bn254_final_exp::syscall::fq2;

    fn affine(p: *const u64) -> G2Affine {
        // SAFETY: the callers pass 16 readable limbs.
        let point = unsafe { &*p.cast::<G2>() };
        G2Affine::new_unchecked(fq2(&point[0]), fq2(&point[1]))
    }

    pub unsafe fn is_on_curve_twist_bn254_c(p: *const u64) -> u8 {
        let point = affine(p);
        u8::from(point.x.is_zero() && point.y.is_zero() || point.is_on_curve())
    }
}

#[cfg(test)]
mod tests {
    use ark_bn254::{Bn254, Fr, G1Affine, G1Projective, G2Affine, G2Projective};
    use ark_ec::pairing::Pairing;
    use ark_ec::{AffineRepr, CurveGroup, PrimeGroup};
    use ark_ff::{BigInteger, Field, PrimeField};

    use super::*;
    use crate::bn254_final_exp::syscall::{INVERSES, OPERATIONS, limbs};
    use crate::bn254_final_exp::tests::{X, final_exponent, next, to_ark};
    use crate::{Crypto, HostCrypto};

    fn scalar(state: &mut u64) -> Fr {
        let mut bytes = [0u8; 32];
        for chunk in bytes.as_chunks_mut::<8>().0 {
            *chunk = next(state).to_le_bytes();
        }
        Fr::from_le_bytes_mod_order(&bytes)
    }

    fn be(value: &impl PrimeField) -> [u8; 32] {
        value
            .into_bigint()
            .to_bytes_be()
            .try_into()
            .expect("32 bytes")
    }

    fn encode_g1(p: &G1Affine) -> [u8; 64] {
        let mut out = [0u8; 64];
        if let Some((x, y)) = p.xy() {
            out[..32].copy_from_slice(&be(&x));
            out[32..].copy_from_slice(&be(&y));
        }
        out
    }

    fn encode_g2(q: &G2Affine) -> [u8; 128] {
        let mut out = [0u8; 128];
        if let Some((x, y)) = q.xy() {
            for (chunk, part) in out
                .as_chunks_mut::<32>()
                .0
                .iter_mut()
                .zip([x.c1, x.c0, y.c1, y.c0])
            {
                *chunk = be(&part);
            }
        }
        out
    }

    fn g2_of(q: &G2Affine) -> G2 {
        let (x, y) = q.xy().expect("a finite point");
        [limbs(x), limbs(y)]
    }

    fn g1(k: &Fr) -> G1Affine {
        (G1Projective::generator() * *k).into_affine()
    }

    fn g2(k: &Fr) -> G2Affine {
        (G2Projective::generator() * *k).into_affine()
    }

    /// p as 32 big-endian bytes.
    fn modulus_bytes() -> Vec<u8> {
        tower::P
            .iter()
            .rev()
            .flat_map(|limb| limb.to_be_bytes())
            .collect()
    }

    fn pair(p: &G1Affine, q: &G2Affine) -> Vec<u8> {
        [&encode_g1(p)[..], &encode_g2(q)[..]].concat()
    }

    #[test]
    fn the_loop_digits_are_six_x_plus_two_in_non_adjacent_form() {
        let six_x_plus_two = 6 * u128::from(X) + 2;
        assert_eq!(LOOP_POSITIVE - LOOP_NEGATIVE, six_x_plus_two);
        assert_eq!(LOOP_POSITIVE & LOOP_NEGATIVE, 0);
        let digits = LOOP_POSITIVE | LOOP_NEGATIVE;
        assert_eq!(digits & (digits >> 1), 0, "no two adjacent nonzero digits");
        assert_eq!(127 - digits.leading_zeros(), LOOP_TOP);
        assert_eq!((LOOP_POSITIVE >> LOOP_TOP) & 1, 1, "T starts at Q");
        assert_eq!(digits.count_ones(), 22);
    }

    /// ψ, the twist's Frobenius, is [p] on G2, so the closing points are [p]Q and −[p²]Q.
    #[test]
    fn the_twist_frobenius_is_p_on_g2() {
        let mut state = 11;
        let p = Fr::from_le_bytes_mod_order(
            &tower::P
                .iter()
                .flat_map(|limb| limb.to_le_bytes())
                .collect::<Vec<_>>(),
        );
        for _ in 0..8 {
            let q = g2(&scalar(&mut state));
            let mut q1 = g2_of(&q);
            for (coordinate, gamma) in q1.iter_mut().zip([&GAMMA[0][1], &GAMMA[0][2]]) {
                tower::conjugate(coordinate);
                mul(coordinate, gamma);
            }
            assert_eq!(q1, g2_of(&(q * p).into_affine()), "ψ(Q) = [p]Q");
            let mut q2 = g2_of(&q);
            mul(&mut q2[0], &GAMMA[1][1]);
            assert_eq!(
                q2,
                g2_of(&(-(q * (p * p))).into_affine()),
                "−ψ²(Q) = −[p²]Q"
            );
        }
    }

    /// Our Miller loop's output for the pairs, raised to (p¹² − 1)/r by our final exponentiation.
    fn reduced(ps: &[G1Affine], qs: &[G2Affine]) -> ark_bn254::Fq12 {
        let mut pairs: Vec<Pair> = ps
            .iter()
            .zip(qs)
            .map(|(p, q)| {
                let encoded = encode_g1(p);
                prepared(&bn254_g1::decode(&encoded).expect("valid"), &g2_of(q))
            })
            .collect();
        let mut f = ZERO12;
        miller_loop(&mut f, &mut pairs);
        let mut e = ZERO12;
        assert!(tower::final_exponentiation(&mut e, &f));
        to_ark(&e)
    }

    /// The reduced pairing, exactly: ours equals arkworks' Miller loop raised to (p¹² − 1)/r, the
    /// lines differing only by factors in Fp and Fp6, which the exponent sends to 1. One to three
    /// pairs a case, random multiples of the generators, after edge cases: the generators
    /// themselves, their negations, the scalars 1, 2, r − 1 and r − 2, and repeated pairs.
    /// BN254_PAIRING_CASES sets the number of random cases for a long run.
    #[test]
    fn the_reduced_pairing_matches_arkworks() {
        let cases: usize = std::env::var("BN254_PAIRING_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(16);
        let exponent = final_exponent();
        let theirs = |ps: &[G1Affine], qs: &[G2Affine]| {
            Bn254::multi_miller_loop(ps.to_vec(), qs.to_vec())
                .0
                .pow(&exponent)
        };
        let (one, two) = (Fr::ONE, Fr::from(2u64));
        let mut edges: Vec<(Vec<G1Affine>, Vec<G2Affine>)> = Vec::new();
        for (a, b) in [
            (one, one),
            (two, one),
            (one, two),
            (-one, one),
            (one, -one),
            (-two, -one),
        ] {
            edges.push((vec![g1(&a)], vec![g2(&b)]));
        }
        edges.push((vec![g1(&one), g1(&-one)], vec![g2(&one), g2(&one)]));
        edges.push((vec![g1(&two); 3], vec![g2(&-two); 3]));
        for (ps, qs) in &edges {
            assert_eq!(reduced(ps, qs), theirs(ps, qs), "edge case");
        }
        let mut state = 12;
        for case in 0..cases {
            let count = 1 + case % 3;
            let (ps, qs): (Vec<_>, Vec<_>) = (0..count)
                .map(|_| (g1(&scalar(&mut state)), g2(&scalar(&mut state))))
                .unzip();
            assert_eq!(reduced(&ps, &qs), theirs(&ps, &qs), "case {case}");
        }
    }

    /// e(aP, bQ) = e(P, Q)^(ab), e(P, Q)^r = 1, and e(P, Q) ≠ 1: bilinear, of order r and
    /// non-degenerate.
    #[test]
    fn the_pairing_is_bilinear_and_non_degenerate() {
        let mut state = 16;
        let base = reduced(&[g1(&Fr::ONE)], &[g2(&Fr::ONE)]);
        assert_ne!(base, ark_bn254::Fq12::ONE, "non-degenerate");
        assert_eq!(base.pow(Fr::MODULUS), ark_bn254::Fq12::ONE, "of order r");
        for _ in 0..8 {
            let (a, b) = (scalar(&mut state), scalar(&mut state));
            assert_eq!(
                reduced(&[g1(&a)], &[g2(&b)]),
                base.pow((a * b).into_bigint())
            );
            assert_eq!(
                reduced(&[g1(&a), g1(&b)], &[g2(&b), g2(&a)]),
                base.pow((a * b + a * b).into_bigint()),
                "the product of two pairs"
            );
        }
    }

    /// Checks built true or false, with points at infinity mixed in, against the host arm.
    #[test]
    fn checks_match_the_host_arm() {
        let mut state = 13;
        let infinity1 = G1Affine::zero();
        let infinity2 = G2Affine::zero();
        for round in 0..24 {
            let (a, b) = (scalar(&mut state), scalar(&mut state));
            // e(aP, bQ)·e(−abP, Q) = 1
            let mut input = pair(&g1(&a), &g2(&b));
            input.extend(pair(&g1(&-(a * b)), &g2(&Fr::ONE)));
            if round % 3 == 1 {
                input.extend(pair(&infinity1, &g2(&a)));
                input.extend(pair(&g1(&b), &infinity2));
            }
            let mut wrong = input.clone();
            // e(aP, bQ)·e(−abP, Q)·e(P, Q) = e(P, Q) ≠ 1
            wrong.extend(pair(&g1(&Fr::ONE), &g2(&Fr::ONE)));
            for (data, expected) in [(&input, true), (&wrong, false)] {
                assert_eq!(HostCrypto.bn254_pairing_check(data), Some(expected));
                assert_eq!(pairing_check(data), Some(expected), "round {round}");
            }
        }
    }

    #[test]
    fn invalid_points_and_lengths_fail_the_call() {
        let mut state = 14;
        let valid = pair(&g1(&scalar(&mut state)), &g2(&scalar(&mut state)));
        let mut cases: Vec<Vec<u8>> = Vec::new();
        // A G1 coordinate of p, a G1 point off the curve.
        let mut bad = valid.clone();
        bad[..32].copy_from_slice(&modulus_bytes());
        cases.push(bad);
        let mut bad = valid.clone();
        bad[63] ^= 1;
        cases.push(bad);
        // A G2 part of p in each position, and a G2 point off the twist.
        for part in 0..4 {
            let mut bad = valid.clone();
            let at = 64 + 32 * part;
            bad[at..at + 32].copy_from_slice(&modulus_bytes());
            cases.push(bad);
        }
        let mut bad = valid.clone();
        bad[191] ^= 1;
        cases.push(bad);
        for case in &cases {
            assert_eq!(HostCrypto.bn254_pairing_check(case), None);
            assert_eq!(pairing_check(case), None, "one pair");
            // An invalid point fails the call after a valid pair, and before one.
            let after = [&valid[..], &case[..]].concat();
            let before = [&case[..], &valid[..]].concat();
            assert_eq!(pairing_check(&after), None);
            assert_eq!(pairing_check(&before), None);
        }
        assert_eq!(pairing_check(&valid[..191]), None);
        assert_eq!(pairing_check(&[]), Some(true));
        assert_eq!(pairing_check(&[0; BN254_PAIR_LEN]), Some(true));
        assert_eq!(pairing_check(&[0; 2 * BN254_PAIR_LEN]), Some(true));
        // G1 at infinity is no pass for an invalid G2 point, and the reverse.
        let mut g2_off_twist = [0u8; BN254_PAIR_LEN];
        g2_off_twist[64..].copy_from_slice(&valid[64..]);
        g2_off_twist[191] ^= 1;
        assert_eq!(pairing_check(&g2_off_twist), None);
        let mut g1_off_curve = [0u8; BN254_PAIR_LEN];
        g1_off_curve[..64].copy_from_slice(&valid[..64]);
        g1_off_curve[63] ^= 1;
        assert_eq!(pairing_check(&g1_off_curve), None);
        assert_eq!(pairing_check(&valid), Some(false), "one finite pair");
    }

    /// A G2 point on the twist outside G2: the cofactor's multiples are not in it, found by
    /// increasing x until the curve has a point there.
    #[test]
    fn a_twist_point_outside_g2_fails_the_call() {
        let mut x = ark_bn254::Fq2::new(ark_bn254::Fq::from(1u64), ark_bn254::Fq::from(1u64));
        let point = loop {
            if let Some(point) = G2Affine::get_point_from_x_unchecked(x, false)
                && !point.is_in_correct_subgroup_assuming_on_curve()
            {
                break point;
            }
            x += ark_bn254::Fq2::ONE;
        };
        let mut input = pair(&g1(&Fr::ONE), &point);
        assert_eq!(HostCrypto.bn254_pairing_check(&input), None);
        assert_eq!(pairing_check(&input), None);
        input.extend(pair(&g1(&Fr::ONE), &g2(&Fr::ONE)));
        assert_eq!(pairing_check(&input), None);
    }

    #[test]
    fn a_pairing_check_counts_its_operations() {
        let mut state = 15;
        let input = [
            pair(&g1(&scalar(&mut state)), &g2(&scalar(&mut state))),
            pair(&g1(&scalar(&mut state)), &g2(&scalar(&mut state))),
        ]
        .concat();
        OPERATIONS.with(|count| count.set(0));
        INVERSES.with(|count| count.set(0));
        assert_eq!(pairing_check(&input), Some(false));
        let (operations, inverses) = (
            OPERATIONS.with(core::cell::Cell::get),
            INVERSES.with(core::cell::Cell::get),
        );
        println!("two pairs: {operations} Fp2 operations, {inverses} inverse hints");
        // Per pair: the G2 membership test's 89 (62 doublings and 23 additions in [x]Q, then
        // four steps), one for 1/y_P, 65 doublings, 21 additions and the two closing lines; then
        // the final exponentiation's 70.
        assert_eq!(inverses, 2 * (89 + 1 + 65 + 21 + 2) + 70);
    }
}
