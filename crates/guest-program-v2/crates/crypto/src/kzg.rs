//! The KZG check of the POINT_EVALUATION precompile (EIP-4844, `verify_kzg_proof` in
//! `ethereum/crypto/kzg.py`): the commitment C, then z, then y, then the proof π are parsed as
//! the spec orders it, any failure being `false`, which the precompile turns into its error;
//! then the pairing equation, on ZisK's in-place BLS12-381 Fp2 operations
//! ([`crate::bls12_381_tower`]).
//!
//! - C and π: 48-byte compressed G1 points, ziskos's `decompress_bls12_381_c` (the compression
//!   bit set; the infinity encoding 0xc0 then 47 zero bytes and no other; x below p; a square
//!   root, checked, for y, by sign) and, for a finite point, the G1 test of
//!   [`bls12_pairing::in_g1`]: the spec's `validate_kzg_g1`.
//! - z and y: 32 bytes big-endian, below the BLS modulus r (`bytes_to_bls_field`).
//!
//! The spec's equation is e(C − [y]G1, −G2)·e(π, [τ]G2 − [z]G2) = 1. By bilinearity,
//! e(π, [τ − z]G2) = e(π, [τ]G2)·e([z]π, −G2), so it is e(C − [y]G1 + [z]π, −G2)·e(π, [τ]G2) = 1:
//! both G2 points are constants, whose Miller-loop lines are tables ([`crate::kzg_lines`]), and
//! the loop evaluates them at the two G1 points alone. The G1 side is two scalar
//! multiplications and two additions on ziskos's `scalar_mul_bls12_381_c` and `add_bls12_381_c`.
//! A G1 point at infinity pairs to 1 with anything. The pairing is non-degenerate on G1 × G2 and
//! neither G2 point is at infinity, so with one G1 point at infinity the equation holds exactly
//! when the other is at infinity too, and the loop runs only for two finite points.
//!
//! A line through T and T or T and Q, untwisted into Fp12 (E′: y² = x³ + 4ξ, an M-type twist,
//! untwisted by (x, y) ↦ (x/w², y/w³)), is y_P − (λ/w)·x_P + (λ·x_T − y_T)/w³; times w³/y_P,
//! factors in Fp4 and Fp that the final exponentiation sends to 1, it is
//! (λ·x_T − y_T)·y′ + λ·x′·v + v·w with x′ = −x_P/y_P and y′ = 1/y_P. x is negative, so the loop
//! over |x| ends conjugated. The final exponentiation cubes the value, which leaves 1 alone, r
//! being coprime to 3.
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use crate::bls12_381_tower::{self as tower, Fp2, Fp12, ONE, P, X_ABS, ZERO12, mul};
use crate::bls12_pairing::{self, G1};
use crate::kzg_lines::{Lines, NEG_G2_LINES, TAU_G2_LINES};

const INFINITY: G1 = [0; 12];

/// The group order r, BLS_MODULUS.
const R: [u64; 4] = [
    0xFFFF_FFFF_0000_0001,
    0x53BD_A402_FFFE_5BFE,
    0x3339_D808_09A1_D805,
    0x73ED_A753_299D_7D48,
];

/// G1's generator.
static G1_GENERATOR: G1 = [
    0xFB3A_F00A_DB22_C6BB,
    0x6C55_E83F_F97A_1AEF,
    0xA14E_3A3F_171B_AC58,
    0xC368_8C4F_9774_B905,
    0x2695_638C_4FA9_AC0F,
    0x17F1_D3A7_3197_D794,
    0x0CAA_2329_46C5_E7E1,
    0xD03C_C744_A288_8AE4,
    0x00DB_18CB_2C04_B3ED,
    0xFCF5_E095_D5D0_0AF6,
    0xA09E_30ED_741D_8AE4,
    0x08B3_F481_E3AA_A0F1,
];

/// Whether π proves that the polynomial committed to by C takes the value y at z.
///
/// Out of line: inlined into `evm::precompiles::run`, it would reshape that function's frame and
/// dispatch for every precompile.
#[inline(never)]
pub(crate) fn verify(commitment: &[u8; 48], z: &[u8; 32], y: &[u8; 32], proof: &[u8; 48]) -> bool {
    let Some(c) = point(commitment) else {
        return false;
    };
    let Some(z) = scalar(z) else {
        return false;
    };
    let Some(y) = scalar(y) else {
        return false;
    };
    let Some(pi) = point(proof) else {
        return false;
    };
    // C − [y]G1 + [z]π
    let mut left = c;
    if y != [0; 4] {
        left = sum(&left, &negated(&product(&G1_GENERATOR, &y)));
    }
    if z != [0; 4] {
        left = sum(&left, &product(&pi, &z));
    }
    // A pair with its G1 point at infinity pairs to 1. The pairing is non-degenerate on G1 × G2
    // and neither G2 point is at infinity, so the other pair alone pairs to 1 exactly when its
    // G1 point is at infinity too.
    if left == INFINITY || pi == INFINITY {
        return left == pi;
    }
    let evaluations = [
        Evaluation::at(&left, &NEG_G2_LINES),
        Evaluation::at(&pi, &TAU_G2_LINES),
    ];
    let mut f = ZERO12;
    miller_loop(&mut f, &evaluations);
    let mut e = ZERO12;
    tower::final_exponentiation(&mut e, &f) && tower::is_one(&e)
}

/// A compressed G1 point in G1, or `None` when the encoding is not one or the point is not in
/// the order-r subgroup. The point at infinity is [`INFINITY`].
fn point(bytes: &[u8; 48]) -> Option<G1> {
    let mut out = INFINITY;
    // SAFETY: 48 readable bytes and 12 writable limbs.
    match unsafe { syscall::decompress_bls12_381_c(bytes.as_ptr(), out.as_mut_ptr()) } {
        0 => bls12_pairing::in_g1(&out).then_some(out),
        1 => Some(INFINITY),
        _ => None,
    }
}

/// 32 big-endian bytes as little-endian limbs, or `None` at r or above.
fn scalar(bytes: &[u8; 32]) -> Option<[u64; 4]> {
    let mut limbs = [0u64; 4];
    for (limb, word) in limbs.iter_mut().zip(bytes.as_chunks::<8>().0.iter().rev()) {
        *limb = u64::from_be_bytes(*word);
    }
    for (limb, modulus) in limbs.iter().zip(R).rev() {
        if *limb != modulus {
            return (*limb < modulus).then_some(limbs);
        }
    }
    None
}

/// −p = (x, p − y), y being nonzero for a finite point of G1, which has no point of order 2.
/// −[y]G1 rather than [r − y]G1: ziskos's scalar multiplication returns [1]P and [2]P without its
/// loop, a shortcut r − y never takes.
fn negated(point: &G1) -> G1 {
    if *point == INFINITY {
        return INFINITY;
    }
    let mut out = *point;
    let mut borrow = false;
    for (limb, modulus) in out[6..].iter_mut().zip(P) {
        let (difference, first) = modulus.overflowing_sub(*limb);
        let (difference, second) = difference.overflowing_sub(u64::from(borrow));
        *limb = difference;
        borrow = first || second;
    }
    out
}

/// a + b, either possibly the point at infinity.
fn sum(a: &G1, b: &G1) -> G1 {
    if *a == INFINITY {
        return *b;
    }
    if *b == INFINITY {
        return *a;
    }
    let mut out = INFINITY;
    // SAFETY: two finite points of G1 with canonical coordinates, and 12 writable limbs; the
    // function doubles equal points and writes (0, 0) for opposite ones.
    unsafe { syscall::add_bls12_381_c(a.as_ptr(), b.as_ptr(), out.as_mut_ptr()) };
    out
}

/// [k]p for p possibly the point at infinity and 0 < k < r.
fn product(p: &G1, k: &[u64; 4]) -> G1 {
    if *p == INFINITY {
        return INFINITY;
    }
    let mut out = INFINITY;
    // SAFETY: a finite point of G1 with canonical coordinates, 4 scalar limbs and 12 writable
    // limbs; the function writes (0, 0) for the point at infinity.
    unsafe { syscall::scalar_mul_bls12_381_c(p.as_ptr(), k.as_ptr(), out.as_mut_ptr()) };
    out
}

/// A finite G1 point ready for the loop: x′ = −x_P/y_P and y′ = 1/y_P as Fp2 elements with a
/// zero imaginary part (y_P ≠ 0, G1 having no point of order 2), and its G2 point's lines.
struct Evaluation {
    xp: Fp2,
    yp: Fp2,
    lines: &'static Lines,
}

impl Evaluation {
    fn at(p: &G1, lines: &'static Lines) -> Self {
        let [xp, yp] = bls12_pairing::scaled(p);
        Self { xp, yp, lines }
    }
}

/// The product of the pairs' Miller functions f_{x,Q}(P) into `f`: over |x|'s bits below the top
/// one, a squaring, every pair's tangent line and, at a set bit, every pair's line through Q;
/// then conjugated, x being negative.
fn miller_loop(f: &mut Fp12, evaluations: &[Evaluation; 2]) {
    let mut buffers = [ZERO12, ZERO12];
    buffers[0][0][0] = ONE;
    let [first, second] = &mut buffers;
    let (mut acc, mut spare) = (first, second);
    let mut step = 0;
    for bit in (0..u64::BITS - 1).rev() {
        tower::square12(spare, acc);
        core::mem::swap(&mut acc, &mut spare);
        for evaluation in evaluations {
            multiply_by_line(acc, evaluation, step);
        }
        step += 1;
        if (X_ABS >> bit) & 1 == 1 {
            for evaluation in evaluations {
                multiply_by_line(acc, evaluation, step);
            }
            step += 1;
        }
    }
    *f = *acc;
    tower::conjugate12(f);
}

/// `f *= c0 + c1·v + v·w` with c0 = (λ·x_T − y_T)·y′ and c1 = λ·x′, the step's line at P.
fn multiply_by_line(f: &mut Fp12, evaluation: &Evaluation, step: usize) {
    let [lambda, offset] = &evaluation.lines[step];
    let mut c0 = *offset;
    mul(&mut c0, &evaluation.yp);
    let mut c1 = *lambda;
    mul(&mut c1, &evaluation.xp);
    bls12_pairing::multiply_by_line(f, &c0, &c1);
}

/// ziskos's C symbols, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// 0 for a finite point written to `result`, 1 for the point at infinity, 2 for an
        /// encoding that is neither.
        pub fn decompress_bls12_381_c(input: *const u8, result: *mut u64) -> u8;
        /// p1 + p2 into `result`, (0, 0) for the point at infinity; both finite.
        pub fn add_bls12_381_c(p1: *const u64, p2: *const u64, result: *mut u64) -> u8;
        /// [k]p into `result`, (0, 0) for the point at infinity; p finite.
        pub fn scalar_mul_bls12_381_c(p: *const u64, k: *const u64, result: *mut u64) -> u8;
    }
}

/// The three through blst, with ziskos's encoding rules spelled out where blst's differ, and
/// their preconditions asserted.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
pub(crate) mod syscall {
    use blst::{
        BLST_ERROR, blst_p1, blst_p1_add_or_double_affine, blst_p1_affine, blst_p1_affine_on_curve,
        blst_p1_from_affine, blst_p1_mult, blst_p1_to_affine, blst_p1_uncompress,
    };

    use super::{G1, INFINITY};
    use crate::bls12_381_tower::syscall::{fp, fp_limbs};

    pub(crate) fn affine(p: &G1) -> blst_p1_affine {
        assert!(*p != INFINITY, "a finite point");
        blst_p1_affine {
            x: fp(p[..6].try_into().expect("6 limbs")),
            y: fp(p[6..].try_into().expect("6 limbs")),
        }
    }

    pub(crate) fn limbs(p: &blst_p1_affine) -> G1 {
        let mut out = INFINITY;
        out[..6].copy_from_slice(&fp_limbs(&p.x));
        out[6..].copy_from_slice(&fp_limbs(&p.y));
        out
    }

    fn finite(p: &G1) -> blst_p1_affine {
        let point = affine(p);
        // SAFETY: a live point.
        assert!(
            unsafe { blst_p1_affine_on_curve(&point) },
            "a point on the curve"
        );
        point
    }

    fn to_affine(p: &blst_p1) -> G1 {
        let mut out = blst_p1_affine::default();
        // SAFETY: live points.
        unsafe { blst_p1_to_affine(&mut out, p) };
        if out == blst_p1_affine::default() {
            INFINITY
        } else {
            limbs(&out)
        }
    }

    pub unsafe fn decompress_bls12_381_c(input: *const u8, result: *mut u64) -> u8 {
        // SAFETY: the caller passes 48 readable bytes.
        let bytes = unsafe { &*input.cast::<[u8; 48]>() };
        let flags = bytes[0];
        if flags & 0x80 == 0 {
            return 2;
        }
        if flags & 0x40 != 0 {
            return if flags & 0x3f == 0 && bytes[1..].iter().all(|byte| *byte == 0) {
                1
            } else {
                2
            };
        }
        let mut point = blst_p1_affine::default();
        // SAFETY: as above, and a writable point. blst also rejects x at or above p and an x
        // with no point, as ziskos does. It flags (0, ±2) as outside G1 but writes it; ziskos
        // decodes it and leaves it to the subgroup check.
        match unsafe { blst_p1_uncompress(&mut point, bytes.as_ptr()) } {
            BLST_ERROR::BLST_SUCCESS | BLST_ERROR::BLST_POINT_NOT_IN_GROUP => {}
            _ => return 2,
        }
        // SAFETY: the caller passes 12 writable limbs.
        unsafe { *result.cast::<G1>() = limbs(&point) };
        0
    }

    pub unsafe fn add_bls12_381_c(p1: *const u64, p2: *const u64, result: *mut u64) -> u8 {
        // SAFETY: the caller passes 12 readable limbs twice.
        let (a, b) = unsafe { (finite(&*p1.cast::<G1>()), finite(&*p2.cast::<G1>())) };
        let mut projective = blst_p1::default();
        let mut sum = blst_p1::default();
        // SAFETY: live points.
        unsafe {
            blst_p1_from_affine(&mut projective, &a);
            blst_p1_add_or_double_affine(&mut sum, &projective, &b);
        }
        let out = to_affine(&sum);
        // SAFETY: the caller passes 12 writable limbs.
        unsafe { *result.cast::<G1>() = out };
        u8::from(out == INFINITY)
    }

    pub unsafe fn scalar_mul_bls12_381_c(p: *const u64, k: *const u64, result: *mut u64) -> u8 {
        // SAFETY: the caller passes 12 readable limbs and 4 scalar limbs.
        let (point, k) = unsafe { (finite(&*p.cast::<G1>()), *k.cast::<[u64; 4]>()) };
        let mut bytes = [0u8; 32];
        for (chunk, limb) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(k) {
            *chunk = limb.to_le_bytes();
        }
        let mut projective = blst_p1::default();
        let mut product = blst_p1::default();
        // SAFETY: live points and 32 scalar bytes.
        unsafe {
            blst_p1_from_affine(&mut projective, &point);
            blst_p1_mult(&mut product, &projective, bytes.as_ptr(), 256);
        }
        let out = to_affine(&product);
        // SAFETY: the caller passes 12 writable limbs.
        unsafe { *result.cast::<G1>() = out };
        u8::from(out == INFINITY)
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use blst::{
        BLST_ERROR, blst_fp_cneg, blst_fp12, blst_fp12_mul, blst_miller_loop, blst_p1,
        blst_p1_add_or_double_affine, blst_p1_affine, blst_p1_affine_compress,
        blst_p1_affine_generator, blst_p1_from_affine, blst_p1_mult, blst_p1_to_affine,
        blst_p1_uncompress, blst_p2, blst_p2_add_or_double_affine, blst_p2_affine,
        blst_p2_from_affine, blst_p2_mult, blst_p2_to_affine,
    };

    use super::syscall::limbs as g1_limbs;
    use super::*;
    use crate::bls12_381_tower::syscall::{INVERSES, OPERATIONS};
    use crate::bls12_381_tower::tests::{blst_pow, final_exponent, from_blst, next};
    use crate::host::bigint;
    use crate::kzg_lines::tests::{minus_g2, tau_g2};
    use crate::{Crypto, HostCrypto};

    fn random_scalar(state: &mut u64) -> [u8; 32] {
        let mut limbs = [next(state), next(state), next(state), next(state)];
        limbs[3] &= (1 << 62) - 1;
        let mut bytes = [0u8; 32];
        for (chunk, limb) in bytes
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(limbs.iter().rev())
        {
            *chunk = limb.to_be_bytes();
        }
        bytes
    }

    fn le(bytes: &[u8; 32]) -> [u8; 32] {
        let mut out = *bytes;
        out.reverse();
        out
    }

    /// [k]G1, through blst.
    fn g1_times(k: &[u8; 32]) -> blst_p1_affine {
        let mut projective = blst_p1::default();
        let mut product = blst_p1::default();
        let mut out = blst_p1_affine::default();
        // SAFETY: live points and 32 scalar bytes.
        unsafe {
            blst_p1_from_affine(&mut projective, blst_p1_affine_generator());
            blst_p1_mult(&mut product, &projective, le(k).as_ptr(), 256);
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

    fn g1_negated(p: &blst_p1_affine) -> blst_p1_affine {
        let mut out = *p;
        // SAFETY: live elements.
        unsafe { blst_fp_cneg(&mut out.y, &p.y, true) };
        out
    }

    fn g1_mul(p: &blst_p1_affine, k: &[u8; 32]) -> blst_p1_affine {
        let mut projective = blst_p1::default();
        let mut product = blst_p1::default();
        let mut out = blst_p1_affine::default();
        // SAFETY: live points and 32 scalar bytes.
        unsafe {
            blst_p1_from_affine(&mut projective, p);
            blst_p1_mult(&mut product, &projective, le(k).as_ptr(), 256);
            blst_p1_to_affine(&mut out, &product);
        }
        out
    }

    fn g2_mul(q: &blst_p2_affine, k: &[u8; 32]) -> blst_p2_affine {
        let mut projective = blst_p2::default();
        let mut product = blst_p2::default();
        let mut out = blst_p2_affine::default();
        // SAFETY: live points and 32 scalar bytes.
        unsafe {
            blst_p2_from_affine(&mut projective, q);
            blst_p2_mult(&mut product, &projective, le(k).as_ptr(), 256);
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

    fn miller(q: &blst_p2_affine, p: &blst_p1_affine) -> blst_fp12 {
        let mut out = blst_fp12::default();
        // SAFETY: live points.
        unsafe { blst_miller_loop(&mut out, q, p) };
        out
    }

    fn times(a: &blst_fp12, b: &blst_fp12) -> blst_fp12 {
        let mut out = blst_fp12::default();
        // SAFETY: live elements.
        unsafe { blst_fp12_mul(&mut out, a, b) };
        out
    }

    /// Any point on the curve, in or outside G1; blst flags (0, ±2) but decodes it.
    fn uncompressed(bytes: &[u8; 48]) -> blst_p1_affine {
        let mut out = blst_p1_affine::default();
        // SAFETY: 48 readable bytes and a writable point.
        let status = unsafe { blst_p1_uncompress(&mut out, bytes.as_ptr()) };
        assert!(matches!(
            status,
            BLST_ERROR::BLST_SUCCESS | BLST_ERROR::BLST_POINT_NOT_IN_GROUP
        ));
        out
    }

    fn compressed(p: &blst_p1_affine) -> [u8; 48] {
        let mut out = [0u8; 48];
        // SAFETY: 48 writable bytes and a live point.
        unsafe { blst_p1_affine_compress(out.as_mut_ptr(), p) };
        out
    }

    /// The rearrangement, on blst's pairings alone: for any C and π in G1 and any y and z,
    /// e(C − [y]G1, −G2)·e(π, [τ]G2 − [z]G2) and e(C − [y]G1 + [z]π, −G2)·e(π, [τ]G2) are the
    /// same element once exponentiated.
    #[test]
    fn the_rearranged_equation_is_the_spec_one() {
        let exponent = final_exponent();
        let mut state = 31;
        for _ in 0..4 {
            let (c, pi) = (
                g1_times(&random_scalar(&mut state)),
                g1_times(&random_scalar(&mut state)),
            );
            let (y, z) = (random_scalar(&mut state), random_scalar(&mut state));
            let c_minus_y = g1_add(&c, &g1_negated(&g1_times(&y)));
            let tau_minus_z = g2_add(&tau_g2(), &g2_mul(&minus_g2(), &z));
            let spec = times(&miller(&minus_g2(), &c_minus_y), &miller(&tau_minus_z, &pi));
            let left = g1_add(&c_minus_y, &g1_mul(&pi, &z));
            let ours = times(&miller(&minus_g2(), &left), &miller(&tau_g2(), &pi));
            assert_eq!(
                from_blst(&blst_pow(&spec, &exponent)),
                from_blst(&blst_pow(&ours, &exponent))
            );
        }
    }

    /// The loop on the tables against blst's Miller loop for the same points, both raised to
    /// 3·(p¹² − 1)/r: the reduced pairings, cubed, equal limb for limb.
    #[test]
    fn the_table_loop_is_the_pairing() {
        let exponent = bigint::mul(&final_exponent(), &[3]);
        let mut state = 32;
        for _ in 0..3 {
            let (p1, p2) = (
                g1_times(&random_scalar(&mut state)),
                g1_times(&random_scalar(&mut state)),
            );
            let evaluations = [
                Evaluation::at(&g1_limbs(&p1), &NEG_G2_LINES),
                Evaluation::at(&g1_limbs(&p2), &TAU_G2_LINES),
            ];
            let mut f = ZERO12;
            miller_loop(&mut f, &evaluations);
            let mut ours = ZERO12;
            assert!(tower::final_exponentiation(&mut ours, &f));
            let theirs = times(&miller(&minus_g2(), &p1), &miller(&tau_g2(), &p2));
            assert_eq!(ours, from_blst(&blst_pow(&theirs, &exponent)));
        }
    }

    /// A blob of random field elements, its commitment, and a proof at a random z with its y,
    /// through c-kzg.
    fn random_proof(state: &mut u64) -> ([u8; 48], [u8; 32], [u8; 32], [u8; 48]) {
        let settings = c_kzg::ethereum_kzg_settings(0);
        let mut bytes = vec![0u8; c_kzg::BYTES_PER_BLOB];
        for element in bytes.chunks_mut(32) {
            element.copy_from_slice(&random_scalar(state));
        }
        let blob = c_kzg::Blob::from_bytes(&bytes).expect("a blob");
        let commitment = settings
            .blob_to_kzg_commitment(&blob)
            .expect("a commitment");
        let z = random_scalar(state);
        let (proof, y) = settings
            .compute_kzg_proof(&blob, &c_kzg::Bytes32::new(z))
            .expect("a proof");
        (*commitment.to_bytes(), z, *y, *proof.to_bytes())
    }

    fn both(commitment: &[u8; 48], z: &[u8; 32], y: &[u8; 32], proof: &[u8; 48]) -> bool {
        let expected = HostCrypto.kzg_point_evaluation(commitment, z, y, proof);
        assert_eq!(
            verify(commitment, z, y, proof),
            expected,
            "{commitment:?} {z:?} {y:?} {proof:?}"
        );
        expected
    }

    /// Valid proofs from random blobs, and each corrupted: y and z moved by one, the proof of
    /// another point, commitment and proof swapped. KZG_CASES sets the count for a long run.
    #[test]
    fn verification_matches_c_kzg() {
        let cases: usize = std::env::var("KZG_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(8);
        let mut state = 33;
        let mut previous = None;
        for _ in 0..cases {
            let (commitment, z, y, proof) = random_proof(&mut state);
            assert!(both(&commitment, &z, &y, &proof));
            let mut moved = y;
            moved[31] ^= 1;
            assert!(!both(&commitment, &z, &moved, &proof));
            let mut moved = z;
            moved[31] ^= 1;
            assert!(!both(&commitment, &moved, &y, &proof));
            assert!(!both(&proof, &z, &y, &commitment));
            if let Some(other) = previous {
                both(&commitment, &z, &y, &other);
            }
            previous = Some(proof);
        }
    }

    /// The parse failures and the points at infinity, each against c-kzg.
    #[test]
    fn edge_inputs_match_c_kzg() {
        let mut state = 34;
        let (commitment, z, y, proof) = random_proof(&mut state);
        let mut infinity = [0u8; 48];
        infinity[0] = 0xc0;
        // The zero polynomial: commitment and proof at infinity, y = 0 at any z.
        assert!(both(&infinity, &z, &[0; 32], &infinity));
        assert!(!both(&infinity, &z, &[1; 32], &infinity));
        assert!(!both(&commitment, &z, &y, &infinity));
        // z and y at and above r, at r − 1 and at 0.
        let r: [u8; 32] = {
            let mut out = [0u8; 32];
            for (chunk, limb) in out.as_chunks_mut::<8>().0.iter_mut().zip(R.iter().rev()) {
                *chunk = limb.to_be_bytes();
            }
            out
        };
        let mut r_minus_one = r;
        r_minus_one[31] -= 1;
        for value in [r, [0xff; 32], r_minus_one, [0; 32]] {
            both(&commitment, &value, &y, &proof);
            both(&commitment, &z, &value, &proof);
        }
        // Encodings: no compression bit, infinity with a sign bit or a nonzero byte, x at p,
        // x = 0 without the infinity bit (the point (0, 2), of order 3), an x with no point, a
        // point outside G1.
        let mut cases = Vec::new();
        let mut bad = commitment;
        bad[0] &= 0x7f;
        cases.push(bad);
        let mut bad = infinity;
        bad[0] |= 0x20;
        cases.push(bad);
        let mut bad = infinity;
        bad[47] = 1;
        cases.push(bad);
        let mut at_p = [0u8; 48];
        for (chunk, limb) in at_p
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(tower::P.iter().rev())
        {
            *chunk = limb.to_be_bytes();
        }
        at_p[0] |= 0x80;
        cases.push(at_p);
        let mut zero_x = [0u8; 48];
        zero_x[0] = 0x80;
        cases.push(zero_x);
        // x = 1, 2, … until one has a point (outside G1, its cofactor being large) and one
        // has none.
        let (mut on_curve, mut off_curve) = (None, None);
        for x in 1u8..=255 {
            let mut encoded = [0u8; 48];
            encoded[0] = 0x80;
            encoded[47] = x;
            let mut out = INFINITY;
            // SAFETY: 48 readable bytes and 12 writable limbs.
            match unsafe { syscall::decompress_bls12_381_c(encoded.as_ptr(), out.as_mut_ptr()) } {
                0 if on_curve.is_none() => on_curve = Some(encoded),
                2 if off_curve.is_none() => off_curve = Some(encoded),
                _ => {}
            }
        }
        cases.push(on_curve.expect("an x with a point"));
        cases.push(off_curve.expect("an x with none"));
        // A valid commitment and a valid proof, each plus the point of order 3: the pairing does
        // not see it, so only the subgroup checks reject them.
        let order_three = uncompressed(&zero_x);
        let shifted = |bytes: &[u8; 48]| compressed(&g1_add(&uncompressed(bytes), &order_three));
        cases.push(shifted(&commitment));
        assert!(!both(&commitment, &z, &y, &shifted(&proof)));
        for bad in &cases {
            assert!(!both(bad, &z, &y, &proof));
            assert!(!both(&commitment, &z, &y, bad));
        }
    }

    #[test]
    fn a_verification_counts_its_operations() {
        let (commitment, z, y, proof) = random_proof(&mut 35);
        OPERATIONS.with(|count| count.set(0));
        INVERSES.with(|count| count.set(0));
        assert!(verify(&commitment, &z, &y, &proof));
        let (operations, inverses) = (OPERATIONS.with(Cell::get), INVERSES.with(Cell::get));
        println!("{operations} Fp2 operations, {inverses} inverse hints");
        assert_eq!(operations, 19_059);
        // 1/y_P for each of the two points, then the final exponentiation's 31.
        assert_eq!(inverses, 2 + 31);
    }
}
