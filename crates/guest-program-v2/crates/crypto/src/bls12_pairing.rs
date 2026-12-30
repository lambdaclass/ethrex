//! The BLS12-381 pairing check (EIP-2537, BLS12_PAIRING_CHECK): every pair's points checked,
//! the pairs with no point at infinity through one Miller loop, and one final exponentiation
//! ([`crate::bls12_381_tower`]), all on ZisK's in-place Fp2 operations.
//!
//! A pair is a G1 point, x ‖ y, then a G2 point, x ‖ y with each coordinate c0 ‖ c1. Every
//! element is 64 bytes big-endian, and one at p or above is rejected, its 16 leading bytes
//! included (`bytes_to_fq`). (0, 0) is the point at infinity. Any other point must lie on its
//! curve (ziskos's `is_on_curve_bls12_381_c`, and [`bls12_twist::on_twist`]) and in its order-r
//! subgroup, by the tests below. Any invalid point fails the whole call, as in the spec,
//! whether or not its pair is skipped; every failure is the same `None`, so the order the checks
//! run in does not show.
//!
//! G1 membership is σ(P) = [−x²]P, σ(x, y) = (β·x, y) with β a cube root of 1 ([`in_g1`]), [x²]P
//! being [|x|]([|x|]P) on ZisK's curve operations. The test is exact with no condition on the
//! cofactor: σ² + σ + 1 = 0, so σ + [x²] has degree x⁴ − x² + 1 = r, and it is separable, β not
//! being −x² mod p; so it sends exactly r points to O, and G1, on which σ acts as [−x²] for this
//! β, is r of them. The same steps as the twist's below never leave the curve operations' domain
//! for a point of G1: T = [k]P with 2 ≤ k < r at an addition, so T ≠ ±P, and E(Fp) has odd order
//! h1·r, so no point has y = 0 for a doubling to meet.
//!
//! The loop runs over |x|'s bits below the top one, affine on the twist, every pair at once: one
//! squaring of the accumulator per bit, each pair's tangent line, and at a set bit each pair's
//! line through Q; then the accumulator is conjugated, x being negative. A line, divided by
//! y_P/w³ (factors the final exponentiation sends to 1, [`crate::kzg`] says why), is
//! (λ·x_T − y_T)·y′ + λ·x′·v + v·w with λ the twist's slope, x′ = −x_P/y_P and y′ = 1/y_P.
//!
//! G2 membership is ψ(Q) = [x]Q, ψ the twist's Frobenius endomorphism, and the loop's T ends as
//! [|x|]Q, so a finite pair's test costs a comparison; a G2 point whose pair is skipped runs the
//! same steps without lines ([`in_g2`]). The test is exact: ψ satisfies ψ² − t·ψ + p = 0 with
//! t = x + 1, so ψ − [x] has degree x² − t·x + p = p − x = h1·r, h1 = (x − 1)²/3 being G1's
//! cofactor, and the twist's points it sends to O form a group whose order divides
//! gcd(h1·r, h2·r) = r, since gcd(h1, h2) = 1 and gcd(r, h2) = 1 for the twist's cofactor h2,
//! which the tests check in exact integers. That group holds G2, on which ψ acts as [p] and
//! p ≡ x (mod r), so it is G2: the twist's points of order r, which the spec's [r]Q = O accepts.
//!
//! A slope's denominator is never zero for a point of G2: T = [k]Q with 1 ≤ k ≤ |x| < r and Q of
//! prime order r, so T is never of order 2 (2·y_T ≠ 0), and never ±Q when Q is added, k being at
//! least 2 there and k + 1 below r. So a zero denominator means Q is not in G2, and the check
//! fails there; otherwise each slope's inverse is asked of ziskos's hint for a nonzero element,
//! and checked ([`tower::inverse`]). With every denominator nonzero, T is [k]Q exactly.
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use alloc::vec::Vec;

use crate::BLS12_PAIR_LEN;
use crate::bls12_381_tower::{
    self as tower, Fp2, Fp6, Fp12, GAMMA, MINUS_ONE, ONE, P, THREE, X_ABS, XI, ZERO, ZERO6, ZERO12,
    add, conjugate, double, inverse, mul, square, sub,
};
use crate::bls12_twist;

/// A G1 point, affine: x ‖ y in six limbs each, ziskos's `[u64; 12]`; (0, 0) is the point at
/// infinity.
pub(crate) type G1 = [u64; 12];
/// A G2 point, affine on the twist: x ‖ y, ziskos's `[u64; 24]`; (0, 0) is the point at infinity.
type G2 = [Fp2; 2];

/// One pair's state in the Miller loop.
struct Pair {
    /// [x′, y′], [`scaled`].
    p: [Fp2; 2],
    q: G2,
    t: G2,
}

/// `e(P1, Q1)·…·e(Pn, Qn) == 1` for the encoded pairs, or `None` when there is no pair, the
/// length is not a multiple of 384, or a point is invalid.
///
/// Out of line: inlined into `evm::precompiles::run`, it would reshape that function's frame and
/// dispatch for every precompile.
#[inline(never)]
pub(crate) fn pairing_check(pairs: &[u8]) -> Option<bool> {
    if !pairs.len().is_multiple_of(BLS12_PAIR_LEN) {
        return None;
    }
    let pairs = pairs.as_chunks::<BLS12_PAIR_LEN>().0;
    match pairs {
        [] => return None,
        [pair] => return one_pair(pair),
        _ => {}
    }
    let mut finite = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let (p, q) = decode(pair)?;
        if q == [ZERO; 2] {
            continue;
        }
        if p == [0; 12] {
            in_g2(&q).then_some(())?;
        } else {
            finite.push(Pair {
                p: scaled(&p),
                q,
                t: q,
            });
        }
    }
    if finite.is_empty() {
        return Some(true);
    }
    let mut f = ZERO12;
    miller_loop(&mut f, &mut finite).then_some(())?;
    let mut e = ZERO12;
    Some(tower::final_exponentiation(&mut e, &f) && tower::is_one(&e))
}

/// One pair, without a pairing: e(P, Q) is 1 exactly when P or Q is the point at infinity, the
/// pairing being non-degenerate on G1 and G2, both of prime order r. Two points at infinity,
/// every byte zero, leave nothing to check, and a word at a time that costs less than decoding
/// them.
fn one_pair(pair: &[u8; BLS12_PAIR_LEN]) -> Option<bool> {
    if pair
        .as_chunks::<8>()
        .0
        .iter()
        .all(|word| u64::from_ne_bytes(*word) == 0)
    {
        return Some(true);
    }
    let (p, q) = decode(pair)?;
    if q == [ZERO; 2] {
        return Some(true);
    }
    in_g2(&q).then_some(p == [0; 12])
}

/// A pair's points, G1 then G2: elements below p, then on the curve, and for G1 in the subgroup.
/// G2's subgroup is left to the loop or [`in_g2`].
fn decode(pair: &[u8; BLS12_PAIR_LEN]) -> Option<(G1, G2)> {
    let (g1, g2) = pair.split_at(128);
    let p = decode_g1(g1.try_into().ok()?)?;
    let q = decode_g2(g2.try_into().ok()?)?;
    Some((p, q))
}

fn decode_g1(encoded: &[u8; 128]) -> Option<G1> {
    let mut point = [0; 12];
    for (limbs, bytes) in point
        .as_chunks_mut::<6>()
        .0
        .iter_mut()
        .zip(encoded.as_chunks::<64>().0)
    {
        *limbs = element(bytes)?;
    }
    if point == [0; 12] {
        return Some(point);
    }
    // SAFETY: 12 readable limbs.
    let on_curve = unsafe { syscall::is_on_curve_bls12_381_c(point.as_ptr()) } == 1;
    (on_curve && in_g1(&point)).then_some(point)
}

/// β = 0x5f19…fffe, the cube root of 1 in Fp for which σ(x, y) = (β·x, y) acts on G1 as [−x²],
/// with a zero imaginary part; the tests derive it.
static BETA: Fp2 = [
    0x2E01_FFFF_FFFE_FFFE,
    0xDE17_D813_620A_0002,
    0xDDB3_A93B_E6F8_9688,
    0xBA69_C607_6A0F_77EA,
    0x5F19_672F_DF76_CE51,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
];

/// Whether a finite point P on the curve, canonical, is in G1: σ(P) = −[x²]P, checked as
/// β·x_P = x and y_P + y = 0 against [x²]P = (x, y).
pub(crate) fn in_g1(p: &G1) -> bool {
    let Some(times_x) = times_abs_x(p) else {
        return false;
    };
    let Some(times_x_squared) = times_abs_x(&times_x) else {
        return false;
    };
    let mut x = ZERO;
    x[..6].copy_from_slice(&p[..6]);
    mul(&mut x, &BETA);
    if x[..6] != times_x_squared[..6] {
        return false;
    }
    let mut y = ZERO;
    y[..6].copy_from_slice(&p[6..]);
    let mut other = ZERO;
    other[..6].copy_from_slice(&times_x_squared[6..]);
    add(&mut y, &other);
    y == ZERO
}

/// [|x|]P for a finite P on the curve, or `None` at an addition with T = ±P, outside the curve
/// operations' domain, which only a point outside G1 reaches. A doubling never meets y_T = 0: no
/// point of E(Fp), whose order is odd, has it.
fn times_abs_x(p: &G1) -> Option<G1> {
    let mut t = *p;
    for bit in (0..u64::BITS - 1).rev() {
        curve_double(&mut t);
        if (X_ABS >> bit) & 1 == 1 {
            if t[..6] == p[..6] {
                return None;
            }
            curve_add(&mut t, p);
        }
    }
    Some(t)
}

/// `t = 2t` by ZisK's curve doubling, for a finite t on the curve with canonical coordinates; its
/// y is never 0, E(Fp) having odd order.
pub(crate) fn curve_double(t: &mut G1) {
    // SAFETY: 12 live limbs, as the operation requires.
    unsafe { syscall::syscall_bls12_381_curve_dbl(t.as_mut_ptr()) };
}

/// `t += p` by ZisK's curve addition, for finite t and p on the curve with canonical coordinates
/// and different x.
pub(crate) fn curve_add(t: &mut G1, p: &G1) {
    // SAFETY: 12 live limbs each, as the operation requires.
    unsafe { syscall::syscall_bls12_381_curve_add(t.as_mut_ptr(), p.as_ptr()) };
}

fn decode_g2(encoded: &[u8; 256]) -> Option<G2> {
    let mut point = [ZERO; 2];
    for (limbs, bytes) in point
        .as_flattened_mut()
        .as_chunks_mut::<6>()
        .0
        .iter_mut()
        .zip(encoded.as_chunks::<64>().0)
    {
        *limbs = element(bytes)?;
    }
    if point == [ZERO; 2] {
        return Some(point);
    }
    bls12_twist::on_twist(&point).then_some(point)
}

/// A base-field element from its 64 big-endian bytes, as little-endian limbs, or `None` at p or
/// above: any of the 16 leading bytes set, or the rest not below p.
pub(crate) fn element(bytes: &[u8; 64]) -> Option<[u64; 6]> {
    let (padding, value) = bytes.split_at(16);
    if padding.iter().any(|byte| *byte != 0) {
        return None;
    }
    let mut limbs = [0; 6];
    for (limb, word) in limbs.iter_mut().zip(value.as_chunks::<8>().0.iter().rev()) {
        *limb = u64::from_be_bytes(*word);
    }
    for (limb, modulus) in limbs.iter().zip(P).rev() {
        if *limb != modulus {
            return (*limb < modulus).then_some(limbs);
        }
    }
    None
}

/// [x′, y′] = [−x_P/y_P, 1/y_P] for a finite P of G1, as Fp2 elements with a zero imaginary part
/// (y_P ≠ 0, G1 having no point of order 2): the line's terms at P once divided by y_P.
pub(crate) fn scaled(p: &G1) -> [Fp2; 2] {
    let mut yp = ZERO;
    yp[..6].copy_from_slice(&p[6..]);
    let yp = inverse(&yp);
    let mut xp = ZERO;
    xp[..6].copy_from_slice(&p[..6]);
    mul(&mut xp, &yp);
    mul(&mut xp, &MINUS_ONE);
    [xp, yp]
}

/// The product of the pairs' Miller functions f_{x,Q}(P) into `f`, and whether every Q is in
/// G2: false at a zero denominator or a failed ψ test.
fn miller_loop(f: &mut Fp12, pairs: &mut [Pair]) -> bool {
    let mut buffers = [ZERO12, ZERO12];
    buffers[0][0][0] = ONE;
    let [first, second] = &mut buffers;
    let (mut acc, mut spare) = (first, second);
    let mut line = [ZERO; 2];
    for bit in (0..u64::BITS - 1).rev() {
        tower::square12(spare, acc);
        core::mem::swap(&mut acc, &mut spare);
        for pair in pairs.iter_mut() {
            let Some(lambda) = tangent(&pair.t) else {
                return false;
            };
            let x_t = pair.t[0];
            step(&mut pair.t, &lambda, &x_t, Some(&pair.p), &mut line);
            multiply_by_line(acc, &line[0], &line[1]);
        }
        if (X_ABS >> bit) & 1 == 1 {
            for pair in pairs.iter_mut() {
                let Some(lambda) = chord(&pair.t, &pair.q) else {
                    return false;
                };
                step(&mut pair.t, &lambda, &pair.q[0], Some(&pair.p), &mut line);
                multiply_by_line(acc, &line[0], &line[1]);
            }
        }
    }
    *f = *acc;
    tower::conjugate12(f);
    pairs.iter().all(|pair| psi_is_minus(&pair.q, &pair.t))
}

/// Whether a finite point Q on the twist is in G2: [|x|]Q by the loop's own steps, without lines,
/// then the ψ test.
pub(crate) fn in_g2(q: &G2) -> bool {
    let mut t = *q;
    let mut line = [ZERO; 2];
    for bit in (0..u64::BITS - 1).rev() {
        let Some(lambda) = tangent(&t) else {
            return false;
        };
        let x_t = t[0];
        step(&mut t, &lambda, &x_t, None, &mut line);
        if (X_ABS >> bit) & 1 == 1 {
            let Some(lambda) = chord(&t, q) else {
                return false;
            };
            step(&mut t, &lambda, &q[0], None, &mut line);
        }
    }
    psi_is_minus(q, &t)
}

/// ψ(Q) = −T for T = [|x|]Q, that is ψ(Q) = [x]Q. On the twist ψ(x, y) =
/// (conj(x)·ξ^(−(p−1)/3), conj(y)·ξ^(−(p−1)/2)), so the test is conj(x_Q) = x_T·ξ^((p−1)/3) and
/// conj(y_Q) + y_T·ξ^((p−1)/2) = 0, on canonical results and with no inverse.
fn psi_is_minus(q: &G2, t: &G2) -> bool {
    let mut x = q[0];
    conjugate(&mut x);
    let mut x_t = t[0];
    mul(&mut x_t, &GAMMA[0][1]);
    if x != x_t {
        return false;
    }
    let mut y = q[1];
    conjugate(&mut y);
    let mut y_t = t[1];
    mul(&mut y_t, &GAMMA[0][2]);
    add(&mut y, &y_t);
    y == ZERO
}

/// T's tangent slope 3·x_T²/(2·y_T), or `None` when y_T = 0, T being of order 2.
pub(crate) fn tangent(t: &G2) -> Option<Fp2> {
    let [x, y] = t;
    if *y == ZERO {
        return None;
    }
    let mut lambda = *y;
    double(&mut lambda);
    let scale = inverse(&lambda);
    lambda = *x;
    square(&mut lambda);
    mul(&mut lambda, &THREE);
    mul(&mut lambda, &scale);
    Some(lambda)
}

/// The slope (y_Q − y_T)/(x_Q − x_T) of the chord through T and Q, or `None` when x_T = x_Q, T
/// being ±Q.
pub(crate) fn chord(t: &G2, q: &G2) -> Option<Fp2> {
    let mut denominator = q[0];
    sub(&mut denominator, &t[0]);
    if denominator == ZERO {
        return None;
    }
    let scale = inverse(&denominator);
    let mut lambda = q[1];
    sub(&mut lambda, &t[1]);
    mul(&mut lambda, &scale);
    Some(lambda)
}

/// With `at` P's [x′, y′], the line of slope `lambda` through T at P into `line`, as
/// [c0, c1] = [(λ·x_T − y_T)·y′, λ·x′]. Then T moves to the line's third point negated, with
/// `x_other` the other point's x (T's own for a tangent): x = λ² − x_T − x_other,
/// y = λ·(x_T − x) − y_T = (λ·x_T − y_T) − λ·x.
pub(crate) fn step(
    t: &mut G2,
    lambda: &Fp2,
    x_other: &Fp2,
    at: Option<&[Fp2; 2]>,
    line: &mut [Fp2; 2],
) {
    let [x, y] = t;
    let mut s = *lambda;
    mul(&mut s, x);
    sub(&mut s, y);
    if let Some([xp, yp]) = at {
        line[1] = *lambda;
        mul(&mut line[1], xp);
        line[0] = s;
        mul(&mut line[0], yp);
    }
    let mut new_x = *lambda;
    square(&mut new_x);
    sub(&mut new_x, x);
    sub(&mut new_x, x_other);
    let mut new_y = *lambda;
    mul(&mut new_y, &new_x);
    *y = s;
    sub(y, &new_y);
    *x = new_x;
}

/// `f *= c0 + c1·v + v·w`, a line at P:
/// (f0 + f1·w)·(L0 + v·w) = (f0·L0 + v²·f1) + (f1·L0 + v·f0)·w, L0 = c0 + c1·v.
pub(crate) fn multiply_by_line(f: &mut Fp12, c0: &Fp2, c1: &Fp2) {
    let old0 = f[0];
    let mut t = ZERO6;
    sparse_mul6(&mut t, &f[0], c0, c1);
    let mut u = ZERO6;
    sparse_mul6(&mut u, &f[1], c0, c1);
    // f0 = f0·L0 + v²·f1, v²·(a0 + a1·v + a2·v²) = ξ·a1 + ξ·a2·v + a0·v²
    let mut x = f[1][1];
    mul(&mut x, &XI);
    add(&mut t[0], &x);
    x = f[1][2];
    mul(&mut x, &XI);
    add(&mut t[1], &x);
    add(&mut t[2], &f[1][0]);
    // f1 = f1·L0 + v·f0, v·(a0 + a1·v + a2·v²) = ξ·a2 + a0·v + a1·v²
    x = old0[2];
    mul(&mut x, &XI);
    add(&mut u[0], &x);
    add(&mut u[1], &old0[0]);
    add(&mut u[2], &old0[1]);
    *f = [t, u];
}

/// `c = a·(b0 + b1·v)` in Fp6: (a0·b0 + ξ·a2·b1) + (a0·b1 + a1·b0)·v + (a1·b1 + a2·b0)·v².
fn sparse_mul6(c: &mut Fp6, a: &Fp6, b0: &Fp2, b1: &Fp2) {
    let mut t: Fp2;
    c[0] = a[2];
    mul(&mut c[0], b1);
    mul(&mut c[0], &XI);
    t = a[0];
    mul(&mut t, b0);
    add(&mut c[0], &t);
    c[1] = a[0];
    mul(&mut c[1], b1);
    t = a[1];
    mul(&mut t, b0);
    add(&mut c[1], &t);
    c[2] = a[1];
    mul(&mut c[2], b1);
    t = a[2];
    mul(&mut t, b0);
    add(&mut c[2], &t);
}

/// ziskos's C symbols, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// 1 when the 12 limbs at `p` are a point on the curve.
        pub fn is_on_curve_bls12_381_c(p: *const u64) -> u8;
        /// `p1 += p2`.
        pub fn syscall_bls12_381_curve_add(p1: *mut u64, p2: *const u64);
        pub fn syscall_bls12_381_curve_dbl(p: *mut u64);
    }
}

/// The three through blst, with their preconditions asserted.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
pub(crate) mod syscall {
    use blst::{
        blst_p1, blst_p1_add_or_double_affine, blst_p1_affine, blst_p1_affine_on_curve,
        blst_p1_double, blst_p1_from_affine, blst_p1_to_affine,
    };

    use super::{G1, P};
    use crate::bls12_381_tower::syscall::{fp, fp_limbs};

    pub(crate) fn g1(p: &G1) -> blst_p1_affine {
        blst_p1_affine {
            x: fp(p[..6].try_into().expect("6 limbs")),
            y: fp(p[6..].try_into().expect("6 limbs")),
        }
    }

    pub unsafe fn is_on_curve_bls12_381_c(p: *const u64) -> u8 {
        // SAFETY: the caller passes 12 readable limbs.
        let point = g1(unsafe { &*p.cast::<G1>() });
        // SAFETY: a live point.
        u8::from(unsafe { blst_p1_affine_on_curve(&point) })
    }

    /// A finite point on the curve with canonical coordinates, as both operations require.
    fn finite(limbs: &G1) -> blst_p1_affine {
        assert!(*limbs != [0; 12], "a finite point");
        for half in limbs.as_chunks::<6>().0 {
            let below = half
                .iter()
                .zip(P)
                .rev()
                .find(|(limb, modulus)| **limb != *modulus)
                .is_some_and(|(limb, modulus)| *limb < modulus);
            assert!(below, "canonical coordinates");
        }
        let point = g1(limbs);
        // SAFETY: a live point.
        assert!(
            unsafe { blst_p1_affine_on_curve(&point) },
            "a point on the curve"
        );
        point
    }

    fn store(out: *mut u64, point: &blst_p1) {
        let mut affine = blst_p1_affine::default();
        // SAFETY: live points.
        unsafe { blst_p1_to_affine(&mut affine, point) };
        let mut limbs = [0u64; 12];
        limbs[..6].copy_from_slice(&fp_limbs(&affine.x));
        limbs[6..].copy_from_slice(&fp_limbs(&affine.y));
        // SAFETY: the caller passes 12 writable limbs.
        unsafe { *out.cast::<G1>() = limbs };
    }

    pub(super) unsafe fn syscall_bls12_381_curve_add(p1: *mut u64, p2: *const u64) {
        // SAFETY: the caller passes live operands of 12 limbs each.
        let (a, b) = unsafe { (finite(&*p1.cast::<G1>()), finite(&*p2.cast::<G1>())) };
        assert!(a.x != b.x, "points with different x");
        let mut projective = blst_p1::default();
        let mut sum = blst_p1::default();
        // SAFETY: live points.
        unsafe {
            blst_p1_from_affine(&mut projective, &a);
            blst_p1_add_or_double_affine(&mut sum, &projective, &b);
        }
        store(p1, &sum);
    }

    pub unsafe fn syscall_bls12_381_curve_dbl(p: *mut u64) {
        // SAFETY: the caller passes 12 live limbs.
        let point = finite(unsafe { &*p.cast::<G1>() });
        assert!(point.y != blst::blst_fp::default(), "y ≠ 0");
        let mut projective = blst_p1::default();
        let mut doubled = blst_p1::default();
        // SAFETY: live points.
        unsafe {
            blst_p1_from_affine(&mut projective, &point);
            blst_p1_double(&mut doubled, &projective);
        }
        store(p, &doubled);
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use blst::{
        BLST_ERROR, blst_fp_cneg, blst_fp2_cneg, blst_fp2_inverse, blst_fp2_mul, blst_fp12,
        blst_fp12_mul, blst_fp12_one, blst_miller_loop, blst_p1, blst_p1_add_or_double_affine,
        blst_p1_affine, blst_p1_affine_generator, blst_p1_affine_in_g1, blst_p1_affine_is_inf,
        blst_p1_from_affine, blst_p1_mult, blst_p1_to_affine, blst_p1_uncompress, blst_p2,
        blst_p2_add_or_double_affine, blst_p2_affine, blst_p2_affine_generator,
        blst_p2_affine_in_g2, blst_p2_affine_is_inf, blst_p2_from_affine, blst_p2_mult,
        blst_p2_to_affine, blst_p2_uncompress,
    };

    use super::*;
    use crate::bls12_381_tower::syscall::{INVERSES, OPERATIONS, fp_limbs, limbs};
    use crate::bls12_381_tower::tests::{
        X, blst_pow, final_exponent, from_blst, modulus, natural_add, natural_pow, natural_sub,
        next, order, to_blst, trimmed,
    };
    use crate::host::bigint::{self, Natural};
    use crate::{Crypto, HostCrypto};

    /// A random scalar below 2^254 < r, little-endian bytes.
    fn scalar(state: &mut u64) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for chunk in bytes.as_chunks_mut::<8>().0 {
            *chunk = next(state).to_le_bytes();
        }
        bytes[31] &= 0x3f;
        bytes
    }

    fn g1_times(base: &blst_p1_affine, k: &[u8; 32]) -> blst_p1_affine {
        let mut projective = blst_p1::default();
        let mut product = blst_p1::default();
        let mut out = blst_p1_affine::default();
        // SAFETY: live points and 32 scalar bytes.
        unsafe {
            blst_p1_from_affine(&mut projective, base);
            blst_p1_mult(&mut product, &projective, k.as_ptr(), 256);
            blst_p1_to_affine(&mut out, &product);
        }
        out
    }

    fn g2_times(base: &blst_p2_affine, k: &[u8; 32]) -> blst_p2_affine {
        let mut projective = blst_p2::default();
        let mut product = blst_p2::default();
        let mut out = blst_p2_affine::default();
        // SAFETY: live points and 32 scalar bytes.
        unsafe {
            blst_p2_from_affine(&mut projective, base);
            blst_p2_mult(&mut product, &projective, k.as_ptr(), 256);
            blst_p2_to_affine(&mut out, &product);
        }
        out
    }

    fn random_g1(state: &mut u64) -> blst_p1_affine {
        // SAFETY: blst's generator is a static point.
        g1_times(unsafe { &*blst_p1_affine_generator() }, &scalar(state))
    }

    fn random_g2(state: &mut u64) -> blst_p2_affine {
        // SAFETY: blst's generator is a static point.
        g2_times(unsafe { &*blst_p2_affine_generator() }, &scalar(state))
    }

    fn negated_g2(q: &blst_p2_affine) -> blst_p2_affine {
        let mut out = *q;
        // SAFETY: live elements.
        unsafe { blst_fp2_cneg(&mut out.y, &q.y, true) };
        out
    }

    fn negated_g1(p: &blst_p1_affine) -> blst_p1_affine {
        let mut out = *p;
        // SAFETY: live elements.
        unsafe { blst_fp_cneg(&mut out.y, &p.y, true) };
        out
    }

    fn element_bytes(limbs: &[u64; 6]) -> [u8; 64] {
        let mut out = [0u8; 64];
        for (chunk, limb) in out[16..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(limbs.iter().rev())
        {
            *chunk = limb.to_be_bytes();
        }
        out
    }

    /// A pair's 384 bytes; blst's point at infinity is (0, 0) in both groups.
    fn encoded(p: &blst_p1_affine, q: &blst_p2_affine) -> [u8; BLS12_PAIR_LEN] {
        let mut out = [0u8; BLS12_PAIR_LEN];
        let elements = [
            fp_limbs(&p.x),
            fp_limbs(&p.y),
            fp_limbs(&q.x.fp[0]),
            fp_limbs(&q.x.fp[1]),
            fp_limbs(&q.y.fp[0]),
            fp_limbs(&q.y.fp[1]),
        ];
        for (chunk, limbs) in out.as_chunks_mut::<64>().0.iter_mut().zip(&elements) {
            *chunk = element_bytes(limbs);
        }
        out
    }

    fn both(pairs: &[u8]) -> Option<bool> {
        let expected = HostCrypto.bls12_pairing_check(pairs);
        assert_eq!(pairing_check(pairs), expected, "{} bytes", pairs.len());
        expected
    }

    /// Two to four pairs: random ones, which never pair to 1, and ones that do by bilinearity,
    /// e([a]P, [b]Q)·e([b]P, −[a]Q) = 1, with a point at infinity now and then.
    /// BLS12_PAIRING_CASES sets the count for a long run.
    #[test]
    fn the_check_matches_blst() {
        let cases: usize = std::env::var("BLS12_PAIRING_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(6);
        let mut state = 41;
        for case in 0..cases {
            let mut pairs = Vec::new();
            for _ in 0..(case % 3) {
                pairs.extend(encoded(&random_g1(&mut state), &random_g2(&mut state)));
            }
            let (p, q) = (random_g1(&mut state), random_g2(&mut state));
            let (a, b) = (scalar(&mut state), scalar(&mut state));
            let mut balanced = Vec::new();
            balanced.extend(encoded(&g1_times(&p, &a), &g2_times(&q, &b)));
            balanced.extend(encoded(&g1_times(&p, &b), &negated_g2(&g2_times(&q, &a))));
            if case % 4 == 3 {
                balanced.extend(encoded(&random_g1(&mut state), &blst_p2_affine::default()));
            }
            assert_eq!(both(&balanced), Some(true));
            pairs.extend(&balanced[..BLS12_PAIR_LEN]);
            pairs.extend(encoded(&random_g1(&mut state), &random_g2(&mut state)));
            assert_eq!(both(&pairs), Some(false));
        }
    }

    fn reduced_pairing(pairs: &[(blst_p1_affine, blst_p2_affine)]) -> Fp12 {
        let mut prepared: Vec<Pair> = pairs
            .iter()
            .map(|(p, q)| {
                let mut point = [0u64; 12];
                point[..6].copy_from_slice(&fp_limbs(&p.x));
                point[6..].copy_from_slice(&fp_limbs(&p.y));
                let q = [limbs(&q.x), limbs(&q.y)];
                Pair {
                    p: scaled(&point),
                    q,
                    t: q,
                }
            })
            .collect();
        let mut f = ZERO12;
        miller_loop(&mut f, &mut prepared);
        let mut e = ZERO12;
        assert!(tower::final_exponentiation(&mut e, &f));
        e
    }

    /// The loop and the final exponentiation against blst's Miller loops raised to
    /// 3·(p¹² − 1)/r: the reduced pairing, cubed, equal limb for limb.
    #[test]
    fn the_loop_is_the_pairing() {
        let exponent = bigint::mul(&final_exponent(), &[3]);
        let mut state = 42;
        for count in 1..=3 {
            let pairs: Vec<_> = (0..count)
                .map(|_| (random_g1(&mut state), random_g2(&mut state)))
                .collect();
            // SAFETY: blst's one is a static element.
            let mut theirs = unsafe { *blst_fp12_one() };
            for (p, q) in &pairs {
                let mut miller = blst_fp12::default();
                // SAFETY: live points and elements.
                unsafe {
                    blst_miller_loop(&mut miller, q, p);
                    let partial = theirs;
                    blst_fp12_mul(&mut theirs, &partial, &miller);
                }
            }
            assert_eq!(
                reduced_pairing(&pairs),
                from_blst(&blst_pow(&theirs, &exponent))
            );
        }
    }

    /// e([a]P, Q) = e(P, Q)^a = e(P, [a]Q), and e(−P, Q) = e(P, Q)⁻¹, on our pairing alone.
    #[test]
    fn the_pairing_is_bilinear() {
        let mut state = 43;
        let (p, q) = (random_g1(&mut state), random_g2(&mut state));
        let a = scalar(&mut state);
        let mut exponent = [0u64; 4];
        for (limb, chunk) in exponent.iter_mut().zip(a.as_chunks::<8>().0) {
            *limb = u64::from_le_bytes(*chunk);
        }
        let base = reduced_pairing(&[(p, q)]);
        let powered = from_blst(&blst_pow(&to_blst(&base), &exponent));
        assert_eq!(reduced_pairing(&[(g1_times(&p, &a), q)]), powered);
        assert_eq!(reduced_pairing(&[(p, g2_times(&q, &a))]), powered);
        let mut inverse = base;
        tower::conjugate12(&mut inverse);
        assert_eq!(reduced_pairing(&[(negated_g1(&p), q)]), inverse);
    }

    /// The first small x with a point on the curve outside G1, and the first x_c0 (x_c1 = 0) with
    /// a point on the twist outside G2, through blst's decompression.
    fn outside_points() -> (blst_p1_affine, blst_p2_affine) {
        let mut g1 = None;
        let mut g2 = None;
        for x in 1u8..=255 {
            let mut bytes = [0u8; 48];
            bytes[0] = 0x80;
            bytes[47] = x;
            let mut point = blst_p1_affine::default();
            // SAFETY: 48 readable bytes and a writable point.
            if g1.is_none()
                && unsafe { blst_p1_uncompress(&mut point, bytes.as_ptr()) }
                    == BLST_ERROR::BLST_SUCCESS
                // SAFETY: a live point.
                && !unsafe { blst_p1_affine_in_g1(&point) }
            {
                g1 = Some(point);
            }
            let mut bytes = [0u8; 96];
            bytes[0] = 0x80;
            bytes[95] = x;
            let mut point = blst_p2_affine::default();
            // SAFETY: 96 readable bytes and a writable point.
            if g2.is_none()
                && unsafe { blst_p2_uncompress(&mut point, bytes.as_ptr()) }
                    == BLST_ERROR::BLST_SUCCESS
                // SAFETY: a live point.
                && !unsafe { blst_p2_affine_in_g2(&point) }
            {
                g2 = Some(point);
            }
        }
        (
            g1.expect("a point outside G1"),
            g2.expect("a point outside G2"),
        )
    }

    /// Lengths, every element at p and with a padding byte, points off their curves and outside
    /// their subgroups, each as the second pair and inside a pair the loop would skip, and the
    /// one-pair and all-skipped paths, each against blst.
    #[test]
    fn edge_inputs_match_blst() {
        let mut state = 44;
        let (p, q) = (random_g1(&mut state), random_g2(&mut state));
        let infinity = (blst_p1_affine::default(), blst_p2_affine::default());
        let valid = encoded(&p, &q);
        for length in [0, 1, 383, 385, 767] {
            assert_eq!(both(&vec![0u8; length]), None);
        }
        let mut bad = Vec::new();
        let modulus = element_bytes(&P);
        for element in 0..6 {
            let mut pair = valid;
            pair[element * 64..(element + 1) * 64].copy_from_slice(&modulus);
            bad.push(pair);
            let mut pair = valid;
            pair[element * 64 + 15] = 1;
            bad.push(pair);
        }
        let mut off_curve = valid;
        off_curve[127] ^= 1;
        bad.push(off_curve);
        let mut off_twist = valid;
        off_twist[383] ^= 1;
        bad.push(off_twist);
        let (outside_g1, outside_g2) = outside_points();
        bad.push(encoded(&outside_g1, &q));
        bad.push(encoded(&p, &outside_g2));
        for pair in &bad {
            assert_eq!(both(pair), None);
            assert_eq!(both(&[&valid[..], pair].concat()), None);
            // In a pair the loop would skip: the bad point's partner at infinity.
            let mut skipped = *pair;
            if pair[..128] == valid[..128] {
                skipped[..128].fill(0);
            } else {
                skipped[128..].fill(0);
            }
            assert_eq!(both(&[&valid[..], &skipped[..]].concat()), None);
        }
        // One pair: finite, with either point at infinity, both at infinity.
        assert_eq!(both(&valid), Some(false));
        assert_eq!(both(&encoded(&p, &infinity.1)), Some(true));
        assert_eq!(both(&encoded(&infinity.0, &q)), Some(true));
        assert_eq!(both(&encoded(&infinity.0, &infinity.1)), Some(true));
        // Every pair skipped.
        let skipped = [encoded(&p, &infinity.1), encoded(&infinity.0, &q)].concat();
        assert_eq!(both(&skipped), Some(true));
    }

    /// The twist's cofactor h2 = #E′(Fp2)/r, which the tests below derive.
    const H2: &str = "05d543a95414e7f1091d50792876a202cd91de4547085abaa68a205b2e5a7ddfa628f1cb4d9e82ef21537e293a6691ae1616ec6e786f0c70cf1c38e31c7238e5";

    /// Prime factors of h2 small enough for points of their order to be built from the twist's
    /// order; 13 and 23 divide it twice.
    const SMALL_PRIMES: [u64; 5] = [13, 23, 2713, 11953, 262_069];

    fn natural(hex: &str) -> Natural {
        trimmed(bigint::from_be_bytes(
            &primitives::hex::decode(hex).expect("hex"),
        ))
    }

    fn gcd(a: &[u64], b: &[u64]) -> Natural {
        let (mut a, mut b) = (trimmed(a.to_vec()), trimmed(b.to_vec()));
        while !b.is_empty() {
            let (_, remainder) = bigint::div_rem(&a, &b);
            a = b;
            b = trimmed(remainder);
        }
        a
    }

    /// |a − b|.
    fn distance(a: &[u64], b: &[u64]) -> Natural {
        if bigint::compare(a, b).is_ge() {
            natural_sub(a, b)
        } else {
            natural_sub(b, a)
        }
    }

    /// The twist's order, h2·r.
    fn twist_order() -> Natural {
        trimmed(bigint::mul(&natural(H2), &order()))
    }

    /// The exactness of ψ(Q) = [x]Q in exact integers, with t = x + 1 and x = −|x|:
    /// - p − x = p + |x| = h1·r with h1 = (|x| + 1)²/3, the degree of ψ − [x];
    /// - h2·r is a sextic twist's order over Fp2 and not E's: with t2 = t² − 2p, E's trace over
    ///   Fp2, the twists' traces τ satisfy (2τ ± t2)² = 3·(4p² − t2²), and E's own order is
    ///   p² + 1 − t2;
    /// - gcd(h1, h2) = 1 and gcd(r, h2) = 1.
    ///
    /// That h2·r is E′'s own order is checked in `the_twist_is_as_the_test_assumes`.
    #[test]
    fn the_g2_test_is_exact_by_its_numbers() {
        let (p, r) = (modulus(), order());
        let x = [X];
        let (h1, remainder) = bigint::div_rem(&natural_pow(&natural_add(&x, &[1]), 2), &[3]);
        assert!(remainder.is_empty(), "3 divides (|x| + 1)²");
        assert_eq!(
            natural_add(&p, &x),
            trimmed(bigint::mul(&h1, &r)),
            "p + |x| = h1·r"
        );
        // t = 1 − |x|, so t² = (|x| − 1)², and t2 = (|x| − 1)² − 2p = −T2 with T2 positive.
        let big_t2 = natural_sub(
            &bigint::mul(&p, &[2]),
            &natural_pow(&natural_sub(&x, &[1]), 2),
        );
        let p_squared_plus_one = natural_add(&natural_pow(&p, 2), &[1]);
        let n = twist_order();
        assert_ne!(
            n,
            natural_add(&p_squared_plus_one, &big_t2),
            "not E's own order"
        );
        // τ = p² + 1 − n and 2τ ± t2 = 2τ ∓ T2, in magnitude.
        let tau_ahead = bigint::compare(&p_squared_plus_one, &n).is_ge();
        let two_tau = bigint::mul(&distance(&p_squared_plus_one, &n), &[2]);
        let (plus, minus) = if tau_ahead {
            (distance(&two_tau, &big_t2), natural_add(&two_tau, &big_t2))
        } else {
            (natural_add(&two_tau, &big_t2), distance(&two_tau, &big_t2))
        };
        let right = bigint::mul(
            &natural_sub(
                &bigint::mul(&natural_pow(&p, 2), &[4]),
                &natural_pow(&big_t2, 2),
            ),
            &[3],
        );
        let right = trimmed(right);
        assert!(
            trimmed(natural_pow(&plus, 2)) == right || trimmed(natural_pow(&minus, 2)) == right,
            "h2·r is a sextic twist's order"
        );
        assert_eq!(gcd(&h1, &natural(H2)), vec![1], "gcd(h1, h2) = 1");
        assert_eq!(gcd(&r, &natural(H2)), vec![1], "gcd(r, h2) = 1");
        for prime in SMALL_PRIMES {
            let (_, remainder) = bigint::div_rem(&natural(H2), &[prime]);
            assert!(remainder.is_empty(), "{prime} divides h2");
        }
    }

    fn little_endian(value: &[u64]) -> Vec<u8> {
        value.iter().flat_map(|limb| limb.to_le_bytes()).collect()
    }

    fn g2_mul(q: &blst_p2_affine, k: &[u64]) -> blst_p2_affine {
        let bytes = little_endian(k);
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
    }

    fn g2_add(a: &blst_p2_affine, b: &blst_p2_affine) -> blst_p2_affine {
        let mut projective = blst_p2::default();
        let mut sum = blst_p2::default();
        let mut out = blst_p2_affine::default();
        // SAFETY: live points.
        unsafe {
            blst_p2_from_affine(&mut projective, a);
            blst_p2_add_or_double_affine(&mut sum, &projective, b);
            blst_p2_to_affine(&mut out, &sum);
        }
        out
    }

    fn at_infinity(q: &blst_p2_affine) -> bool {
        // SAFETY: a live point.
        unsafe { blst_p2_affine_is_inf(q) }
    }

    /// A twist point from x = (x_c0, 0) for x_c0 = 1, 2, …, skipping x with no point: nearly all
    /// are outside G2.
    fn twist_points(count: usize, mut x: u64) -> Vec<blst_p2_affine> {
        let mut points = Vec::new();
        while points.len() < count {
            x += 1;
            let mut bytes = [0u8; 96];
            bytes[0] = 0x80;
            bytes[88..].copy_from_slice(&x.to_be_bytes());
            let mut point = blst_p2_affine::default();
            // SAFETY: 96 readable bytes and a writable point.
            if unsafe { blst_p2_uncompress(&mut point, bytes.as_ptr()) } == BLST_ERROR::BLST_SUCCESS
            {
                points.push(point);
            }
        }
        points
    }

    /// ψ(Q) through blst: (conj(x)·ξ^(−(p−1)/3), conj(y)·ξ^(−(p−1)/2)).
    fn psi(q: &blst_p2_affine) -> blst_p2_affine {
        let map = |coordinate: &blst::blst_fp2, gamma: &Fp2| {
            let mut conjugated = *coordinate;
            // SAFETY: live elements.
            unsafe { blst_fp_cneg(&mut conjugated.fp[1], &coordinate.fp[1], true) };
            let mut inverse = blst::blst_fp2::default();
            let mut out = blst::blst_fp2::default();
            // SAFETY: live elements; γ is not zero.
            unsafe {
                blst_fp2_inverse(&mut inverse, &crate::bls12_381_tower::syscall::fp2(gamma));
                blst_fp2_mul(&mut out, &conjugated, &inverse);
            }
            out
        };
        blst_p2_affine {
            x: map(&q.x, &GAMMA[0][1]),
            y: map(&q.y, &GAMMA[0][2]),
        }
    }

    /// h2·r is E′'s order: E′ is a sextic twist of E over Fp2, so its order is one of the six
    /// p² + 1 − τ, τ ∈ {±t2, (±t2 ± 3f)/2} with 3f = |2τ′ − t2| from the twist relation that
    /// `the_g2_test_is_exact_by_its_numbers` checks; [h2·r]R = O on E′'s points, and every other
    /// candidate leaves some point finite. ψ satisfies ψ² − t·ψ + p = 0 on all of them,
    /// ψ² + [|x| − 1]·ψ + [p] = O, and ψ = [x] on G2.
    #[test]
    fn the_twist_is_as_the_test_assumes() {
        let n = twist_order();
        let p = modulus();
        for point in twist_points(8, 0) {
            assert!(at_infinity(&g2_mul(&point, &n)), "[h2·r]R = O");
            let left = g2_add(
                &g2_add(&psi(&psi(&point)), &g2_mul(&psi(&point), &[X - 1])),
                &g2_mul(&point, &p),
            );
            assert!(at_infinity(&left), "ψ² + (|x| − 1)·ψ + p = 0");
        }
        let mut state = 46;
        for _ in 0..4 {
            let q = random_g2(&mut state);
            assert!(
                at_infinity(&g2_add(&psi(&q), &g2_mul(&q, &[X]))),
                "ψ(Q) = −[|x|]Q"
            );
        }
        // The six candidates, as signed traces: t2 = −T2 and 3f = |2τ′ + T2|, τ′ = p² + 1 − n.
        let p_squared_plus_one = natural_add(&natural_pow(&p, 2), &[1]);
        let big_t2 = natural_sub(
            &bigint::mul(&p, &[2]),
            &natural_pow(&natural_sub(&[X], &[1]), 2),
        );
        let tau = signed(&p_squared_plus_one, &n);
        let three_f = sum(&double_of(&tau), &(false, big_t2.clone())).1;
        let mut candidates = Vec::new();
        for t2 in [(true, big_t2.clone()), (false, big_t2.clone())] {
            candidates.push(t2.clone());
            for f in [(false, three_f.clone()), (true, three_f.clone())] {
                let (negative, twice) = sum(&t2, &f);
                let (half, remainder) = bigint::div_rem(&twice, &[2]);
                assert!(remainder.is_empty(), "t2 ± 3f is even");
                candidates.push((negative, trimmed(half)));
            }
        }
        let points = twist_points(4, 1000);
        let mut matched = 0;
        for trace in &candidates {
            let order = sum(
                &(false, p_squared_plus_one.clone()),
                &(!trace.0, trace.1.clone()),
            );
            assert!(!order.0, "a positive order");
            if trimmed(order.1.clone()) == n {
                matched += 1;
            } else {
                assert!(
                    points
                        .iter()
                        .any(|point| !at_infinity(&g2_mul(point, &order.1))),
                    "another candidate leaves some point finite"
                );
            }
        }
        assert!(matched >= 1, "h2·r is a candidate");
    }

    /// a − b as a sign (true for negative) and a magnitude.
    fn signed(a: &[u64], b: &[u64]) -> (bool, Natural) {
        (bigint::compare(a, b).is_lt(), distance(a, b))
    }

    fn sum(a: &(bool, Natural), b: &(bool, Natural)) -> (bool, Natural) {
        if a.0 == b.0 {
            (a.0, natural_add(&a.1, &b.1))
        } else if bigint::compare(&a.1, &b.1).is_ge() {
            (a.0, natural_sub(&a.1, &b.1))
        } else {
            (b.0, natural_sub(&b.1, &a.1))
        }
    }

    fn double_of(a: &(bool, Natural)) -> (bool, Natural) {
        (a.0, trimmed(bigint::mul(&a.1, &[2])))
    }

    /// Points of order `prime` on the twist: [n/prime^a]R for prime^a ∥ n, then multiplied by
    /// `prime` while that stays finite, for a few twist points R.
    fn small_order_points(prime: u64) -> Vec<blst_p2_affine> {
        let mut cofactor = twist_order();
        loop {
            let (quotient, remainder) = bigint::div_rem(&cofactor, &[prime]);
            if !remainder.is_empty() {
                break;
            }
            cofactor = trimmed(quotient);
        }
        twist_points(4, 5000)
            .iter()
            .filter_map(|point| {
                let mut small = g2_mul(point, &cofactor);
                if at_infinity(&small) {
                    return None;
                }
                loop {
                    let next = g2_mul(&small, &[prime]);
                    if at_infinity(&next) {
                        return Some(small);
                    }
                    small = next;
                }
            })
            .collect()
    }

    fn limbs_of(q: &blst_p2_affine) -> G2 {
        [limbs(&q.x), limbs(&q.y)]
    }

    /// Whether the loop's chain over |x| meets a zero denominator for a point of prime order
    /// `order`: T = [k]Q, and a chord T + Q has one when k ≡ ±1 (mod order); a tangent never does,
    /// the order being odd.
    fn meets_zero_denominator(order: u64) -> bool {
        let mut k = 1u64;
        for bit in (0..u64::BITS - 1).rev() {
            k = 2 * k % order;
            if (X_ABS >> bit) & 1 == 1 {
                if k == 1 || k == order - 1 {
                    return true;
                }
                k = (k + 1) % order;
            }
        }
        false
    }

    /// The membership test against the spec's [r]Q = O and blst's own test: random twist points,
    /// G2 points, and points of each small prime order dividing h2, alone and added to a G2
    /// point, and every one negated. BLS12_G2_CASES sets the count of random twist points.
    #[test]
    fn membership_matches_the_order_check() {
        let cases: usize = std::env::var("BLS12_G2_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(64);
        let r = order();
        let mut state = 47;
        let mut points = twist_points(cases, 2000);
        points.extend((0..4).map(|_| random_g2(&mut state)));
        let mut zero_denominators = 0;
        for prime in SMALL_PRIMES {
            let small_points = small_order_points(prime);
            assert!(!small_points.is_empty(), "points of order {prime}");
            for small in small_points {
                if meets_zero_denominator(prime) {
                    zero_denominators += 1;
                }
                points.push(small);
                points.push(g2_add(&small, &random_g2(&mut state)));
            }
        }
        assert!(zero_denominators > 0, "some point meets a zero denominator");
        let negated: Vec<_> = points.iter().map(negated_g2).collect();
        points.extend(negated);
        for point in &points {
            let expected = at_infinity(&g2_mul(point, &r));
            // SAFETY: a live point.
            assert_eq!(expected, unsafe { blst_p2_affine_in_g2(point) });
            assert_eq!(in_g2(&limbs_of(point)), expected);
        }
    }

    /// The G1 test's exactness in exact integers: r = x⁴ − x² + 1, the degree of σ + [x²];
    /// β³ = 1 and β ≠ 1 mod p, so σ is an automorphism with σ² + σ + 1 = 0; β ≠ −x² mod p, so
    /// σ + [x²] is separable (it acts on the invariant differential as β + x²); and h1 = #E(Fp)/r
    /// is odd, so no point of E(Fp) has y = 0.
    #[test]
    fn the_g1_test_is_exact_by_its_numbers() {
        let (p, r) = (modulus(), order());
        let x_squared = natural_pow(&[X], 2);
        assert_eq!(
            natural_add(&natural_sub(&natural_pow(&[X], 4), &x_squared), &[1]),
            r,
            "r = x⁴ − x² + 1"
        );
        let beta = trimmed(BETA[..6].to_vec());
        let power = |exponent: &[u64]| {
            trimmed(bigint::from_be_bytes(&bigint::modexp(
                &bigint::to_be_bytes(&beta, 48),
                &bigint::to_be_bytes(exponent, 48),
                &bigint::to_be_bytes(&p, 48),
            )))
        };
        assert_eq!(power(&[3]), vec![1], "β³ = 1");
        assert_ne!(beta, vec![1], "β ≠ 1");
        assert_ne!(beta, natural_sub(&p, &x_squared), "β ≠ −x²");
        let (h1, remainder) = bigint::div_rem(&natural_pow(&natural_add(&[X], &[1]), 2), &[3]);
        assert!(remainder.is_empty());
        assert_eq!(h1[0] & 1, 1, "h1 is odd");
    }

    fn g1_mul(p: &blst_p1_affine, k: &[u64]) -> blst_p1_affine {
        let bytes = little_endian(k);
        let mut projective = blst_p1::default();
        let mut product = blst_p1::default();
        let mut out = blst_p1_affine::default();
        // SAFETY: live points and the scalar's bytes.
        unsafe {
            blst_p1_from_affine(&mut projective, p);
            blst_p1_mult(&mut product, &projective, bytes.as_ptr(), bytes.len() * 8);
            blst_p1_to_affine(&mut out, &product);
        }
        out
    }

    fn g1_add(a: &blst_p1_affine, b: &blst_p1_affine) -> blst_p1_affine {
        let mut projective = blst_p1::default();
        let mut sum = blst_p1::default();
        let mut out = blst_p1_affine::default();
        // SAFETY: live points.
        unsafe {
            blst_p1_from_affine(&mut projective, a);
            blst_p1_add_or_double_affine(&mut sum, &projective, b);
            blst_p1_to_affine(&mut out, &sum);
        }
        out
    }

    fn g1_at_infinity(p: &blst_p1_affine) -> bool {
        // SAFETY: a live point.
        unsafe { blst_p1_affine_is_inf(p) }
    }

    /// Curve points from x = start + 1, start + 2, …, skipping x with no point: nearly all are
    /// outside G1.
    fn curve_points(count: usize, mut x: u64) -> Vec<blst_p1_affine> {
        let mut points = Vec::new();
        while points.len() < count {
            x += 1;
            let mut bytes = [0u8; 48];
            bytes[0] = 0x80;
            bytes[40..].copy_from_slice(&x.to_be_bytes());
            let mut point = blst_p1_affine::default();
            // SAFETY: 48 readable bytes and a writable point.
            let status = unsafe { blst_p1_uncompress(&mut point, bytes.as_ptr()) };
            if matches!(
                status,
                BLST_ERROR::BLST_SUCCESS | BLST_ERROR::BLST_POINT_NOT_IN_GROUP
            ) {
                points.push(point);
            }
        }
        points
    }

    /// The prime factors of h1 = (|x| + 1)²/3 = 3·11²·10177²·859267²·52437899².
    const H1_PRIMES: [u64; 5] = [3, 11, 10_177, 859_267, 52_437_899];

    /// Points of order `prime` on the curve, as [`small_order_points`] builds them on the twist.
    fn small_order_curve_points(prime: u64) -> Vec<blst_p1_affine> {
        let (mut cofactor, _) = bigint::div_rem(&natural_pow(&natural_add(&[X], &[1]), 2), &[3]);
        cofactor = trimmed(bigint::mul(&cofactor, &order()));
        loop {
            let (quotient, remainder) = bigint::div_rem(&cofactor, &[prime]);
            if !remainder.is_empty() {
                break;
            }
            cofactor = trimmed(quotient);
        }
        curve_points(4, 7000)
            .iter()
            .filter_map(|point| {
                let mut small = g1_mul(point, &cofactor);
                if g1_at_infinity(&small) {
                    return None;
                }
                loop {
                    let next = g1_mul(&small, &[prime]);
                    if g1_at_infinity(&next) {
                        return Some(small);
                    }
                    small = next;
                }
            })
            .collect()
    }

    fn g1_limbs(p: &blst_p1_affine) -> G1 {
        let mut out = [0u64; 12];
        out[..6].copy_from_slice(&fp_limbs(&p.x));
        out[6..].copy_from_slice(&fp_limbs(&p.y));
        out
    }

    /// The G1 test against the spec's [r]P = O and blst's own test: curve points, G1 points, and
    /// points of each prime order dividing h1, alone and added to a G1 point, and every one
    /// negated; a point of order 3 meets T = ±P in the chain (2 ≡ −1 mod 3 at the first
    /// addition). BLS12_G1_CASES sets the count of curve points.
    #[test]
    fn g1_membership_matches_the_order_check() {
        let cases: usize = std::env::var("BLS12_G1_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(64);
        let r = order();
        let mut state = 48;
        let mut points = curve_points(cases, 3000);
        points.extend((0..4).map(|_| random_g1(&mut state)));
        let mut collisions = 0;
        for prime in H1_PRIMES {
            let small_points = small_order_curve_points(prime);
            assert!(!small_points.is_empty(), "points of order {prime}");
            for small in small_points {
                if meets_zero_denominator(prime) {
                    collisions += 1;
                }
                points.push(small);
                points.push(g1_add(&small, &random_g1(&mut state)));
            }
        }
        assert!(collisions > 0, "some point meets T = ±P");
        let negated: Vec<_> = points.iter().map(negated_g1).collect();
        points.extend(negated);
        for point in &points {
            let expected = g1_at_infinity(&g1_mul(point, &r));
            // SAFETY: a live point.
            assert_eq!(expected, unsafe { blst_p1_affine_in_g1(point) });
            assert_eq!(in_g1(&g1_limbs(point)), expected);
        }
    }

    #[test]
    fn a_check_counts_its_operations() {
        let mut state = 45;
        for count in [2usize, 3] {
            let pairs: Vec<u8> = (0..count)
                .flat_map(|_| encoded(&random_g1(&mut state), &random_g2(&mut state)))
                .collect();
            OPERATIONS.with(|cell| cell.set(0));
            INVERSES.with(|cell| cell.set(0));
            assert_eq!(pairing_check(&pairs), Some(false));
            let (operations, inverses) = (OPERATIONS.with(Cell::get), INVERSES.with(Cell::get));
            println!("{count} pairs: {operations} Fp2 operations, {inverses} inverse hints");
            assert_eq!(operations, 14_833 + count as u64 * 2_931);
            // Per pair 1/y_P and the 68 slopes; the final exponentiation's 31.
            assert_eq!(inverses, count as u64 * (1 + 68) + 31);
        }
    }
}
