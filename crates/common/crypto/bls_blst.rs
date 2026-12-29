//! blst-backed BLS12-381 (EIP-2537) operations used by [`crate::NativeCrypto`].
//!
//! The portable default implementations of these operations live on the
//! [`crate::Crypto`] trait and use the pure-Rust `bls12_381` crate. That path
//! normalizes points to affine via an exponentiation-based field inversion
//! (Fermat), which dominates the cost of the cheap G1ADD/G2ADD precompiles and
//! makes them performance outliers. `blst` uses an assembly-optimized
//! binary-GCD inversion, so we route the native (non-zkVM) path through it here.
//!
//! Inputs are unpadded big-endian coordinates (48 bytes per field element), the
//! same form the precompile layer already produces after stripping EIP-2537
//! padding. The validation semantics follow EIP-2537: canonical field check,
//! on-curve check, subgroup checks where required, and point-at-infinity
//! handling.

use blst::{
    BLST_ERROR, blst_bendian_from_fp, blst_final_exp, blst_fp, blst_fp_add, blst_fp_eucl_inverse,
    blst_fp_from_bendian, blst_fp_mul, blst_fp_mul_by_3, blst_fp_sqr, blst_fp_sub, blst_fp2,
    blst_fp2_add, blst_fp2_cneg, blst_fp2_eucl_inverse, blst_fp2_mul, blst_fp2_mul_by_3,
    blst_fp2_sqr, blst_fp2_sub, blst_fp12, blst_fp12_is_one, blst_map_to_g1, blst_map_to_g2,
    blst_miller_loop_n, blst_p1, blst_p1_add_or_double_affine, blst_p1_affine,
    blst_p1_affine_in_g1, blst_p1_affine_is_inf, blst_p1_affine_on_curve, blst_p1_cneg,
    blst_p1_from_affine, blst_p1_generator, blst_p1_mult, blst_p1_to_affine, blst_p1_uncompress,
    blst_p1s_mult_pippenger, blst_p1s_mult_pippenger_scratch_sizeof, blst_p2, blst_p2_affine,
    blst_p2_affine_generator, blst_p2_affine_in_g2, blst_p2_affine_is_inf, blst_p2_affine_on_curve,
    blst_p2_from_affine, blst_p2_mult, blst_p2_to_affine, blst_p2_uncompress,
    blst_p2s_mult_pippenger, blst_p2s_mult_pippenger_scratch_sizeof, blst_scalar,
    blst_scalar_fr_check, blst_scalar_from_be_bytes, blst_scalar_from_bendian,
};
use std::sync::OnceLock;

use crate::provider::CryptoError;

/// Length of a serialized field element (big-endian, unpadded).
const FP_LENGTH: usize = 48;
/// Bit width of a scalar reduced modulo the BLS12-381 subgroup order `r`.
/// Since `r = 0x73eda753...00000001 < 2^255`, bit 255 is always zero after
/// [`read_scalar_mod_r`], avoiding processing a known-zero top bit across
/// Pippenger windows.
const SCALAR_BITS: usize = 255;

/// The BLS12-381 base field modulus `p`, big-endian, non-Montgomery form.
/// Used to reject non-canonical field elements (`blst_fp_from_bendian` does not).
const MODULUS_REPR: [u8; FP_LENGTH] = [
    0x1a, 0x01, 0x11, 0xea, 0x39, 0x7f, 0xe6, 0x9a, 0x4b, 0x1b, 0xa7, 0xb6, 0x43, 0x4b, 0xac, 0xd7,
    0x64, 0x77, 0x4b, 0x84, 0xf3, 0x85, 0x12, 0xbf, 0x67, 0x30, 0xd2, 0xa0, 0xf6, 0xb0, 0xf6, 0x24,
    0x1e, 0xab, 0xff, 0xfe, 0xb1, 0x53, 0xff, 0xff, 0xb9, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xaa, 0xab,
];

// ── low-level blst wrappers ────────────────────────────────────────────────

#[inline]
fn p1_to_affine(p: &blst_p1) -> blst_p1_affine {
    let mut out = blst_p1_affine::default();
    // SAFETY: both operands are valid, initialized blst values.
    unsafe { blst_p1_to_affine(&mut out, p) };
    out
}

#[inline]
fn p1_from_affine(p: &blst_p1_affine) -> blst_p1 {
    let mut out = blst_p1::default();
    // SAFETY: both operands are valid, initialized blst values.
    unsafe { blst_p1_from_affine(&mut out, p) };
    out
}

#[inline]
fn p2_to_affine(p: &blst_p2) -> blst_p2_affine {
    let mut out = blst_p2_affine::default();
    // SAFETY: both operands are valid, initialized blst values.
    unsafe { blst_p2_to_affine(&mut out, p) };
    out
}

#[inline]
fn p2_from_affine(p: &blst_p2_affine) -> blst_p2 {
    let mut out = blst_p2::default();
    // SAFETY: both operands are valid, initialized blst values.
    unsafe { blst_p2_from_affine(&mut out, p) };
    out
}

#[inline]
fn fp_is_zero(a: &blst_fp) -> bool {
    a.l == [0u64; 6]
}

#[inline]
fn fp_eq(a: &blst_fp, b: &blst_fp) -> bool {
    a.l == b.l
}

#[inline]
fn fp2_is_zero(a: &blst_fp2) -> bool {
    fp_is_zero(&a.fp[0]) && fp_is_zero(&a.fp[1])
}

#[inline]
fn fp2_eq(a: &blst_fp2, b: &blst_fp2) -> bool {
    fp_eq(&a.fp[0], &b.fp[0]) && fp_eq(&a.fp[1], &b.fp[1])
}

/// Direct affine G1 addition on `E(Fp): y^2 = x^3 + 4` using blst's assembly binary-GCD
/// inversion (`blst_fp_eucl_inverse`). Avoids the Jacobian round-trip overhead (2M + 1S + 1I
/// for distinct points and 2M + 2S + 1I for doubling, vs 11M + 4S + 1I via Jacobian).
///
/// Works for every on-curve point (including non-subgroup points per EIP-2537), handles
/// infinity `(0, 0)`, `P + (-P) = inf`, and `P == Q` doubling without ever inverting zero.
#[inline]
fn p1_add_affine(a: &blst_p1_affine, b: &blst_p1_affine) -> blst_p1_affine {
    if fp_is_zero(&a.x) && fp_is_zero(&a.y) {
        return *b;
    }
    if fp_is_zero(&b.x) && fp_is_zero(&b.y) {
        return *a;
    }

    let mut lambda = blst_fp::default();
    let mut x3 = blst_fp::default();
    let mut y3 = blst_fp::default();

    // SAFETY: all operands are valid, initialized blst_fp values; denominators passed to
    // `blst_fp_eucl_inverse` are guaranteed non-zero by the branch guards.
    unsafe {
        if fp_eq(&a.x, &b.x) {
            if !fp_eq(&a.y, &b.y) || fp_is_zero(&a.y) {
                return blst_p1_affine::default();
            }
            // Doubling: lambda = 3 * a.x^2 / (2 * a.y)
            let mut x_sq = blst_fp::default();
            let mut num = blst_fp::default();
            let mut den = blst_fp::default();
            let mut inv = blst_fp::default();
            blst_fp_sqr(&mut x_sq, &a.x);
            blst_fp_mul_by_3(&mut num, &x_sq);
            blst_fp_add(&mut den, &a.y, &a.y);
            blst_fp_eucl_inverse(&mut inv, &den);
            blst_fp_mul(&mut lambda, &num, &inv);
        } else {
            // Distinct x: lambda = (b.y - a.y) / (b.x - a.x)
            let mut dx = blst_fp::default();
            let mut dy = blst_fp::default();
            let mut inv = blst_fp::default();
            blst_fp_sub(&mut dx, &b.x, &a.x);
            blst_fp_sub(&mut dy, &b.y, &a.y);
            blst_fp_eucl_inverse(&mut inv, &dx);
            blst_fp_mul(&mut lambda, &dy, &inv);
        }

        // x3 = lambda^2 - a.x - b.x
        let mut lambda_sq = blst_fp::default();
        let mut t = blst_fp::default();
        blst_fp_sqr(&mut lambda_sq, &lambda);
        blst_fp_sub(&mut t, &lambda_sq, &a.x);
        blst_fp_sub(&mut x3, &t, &b.x);

        // y3 = lambda * (a.x - x3) - a.y
        let mut diff = blst_fp::default();
        let mut prod = blst_fp::default();
        blst_fp_sub(&mut diff, &a.x, &x3);
        blst_fp_mul(&mut prod, &lambda, &diff);
        blst_fp_sub(&mut y3, &prod, &a.y);
    }

    blst_p1_affine { x: x3, y: y3 }
}

/// Direct affine G2 addition on `E'(Fp2): y^2 = x^3 + 4(1 + u)` using blst's assembly
/// binary-GCD inversion (`blst_fp2_eucl_inverse`). Avoids the Jacobian round-trip overhead
/// (saving 9 Fp2 muls + 3 Fp2 squarings per addition).
///
/// Works for every on-curve point (including non-subgroup points per EIP-2537), handles
/// infinity `(0, 0)`, `P + (-P) = inf`, and `P == Q` doubling without ever inverting zero.
#[inline]
fn p2_add_affine(a: &blst_p2_affine, b: &blst_p2_affine) -> blst_p2_affine {
    if fp2_is_zero(&a.x) && fp2_is_zero(&a.y) {
        return *b;
    }
    if fp2_is_zero(&b.x) && fp2_is_zero(&b.y) {
        return *a;
    }

    let mut lambda = blst_fp2::default();
    let mut x3 = blst_fp2::default();
    let mut y3 = blst_fp2::default();

    // SAFETY: all operands are valid, initialized blst_fp2 values; denominators passed to
    // `blst_fp2_eucl_inverse` are guaranteed non-zero by the branch guards.
    unsafe {
        if fp2_eq(&a.x, &b.x) {
            if !fp2_eq(&a.y, &b.y) || fp2_is_zero(&a.y) {
                return blst_p2_affine::default();
            }
            // Doubling: lambda = 3 * a.x^2 / (2 * a.y)
            let mut x_sq = blst_fp2::default();
            let mut num = blst_fp2::default();
            let mut den = blst_fp2::default();
            let mut inv = blst_fp2::default();
            blst_fp2_sqr(&mut x_sq, &a.x);
            blst_fp2_mul_by_3(&mut num, &x_sq);
            blst_fp2_add(&mut den, &a.y, &a.y);
            blst_fp2_eucl_inverse(&mut inv, &den);
            blst_fp2_mul(&mut lambda, &num, &inv);
        } else {
            // Distinct x: lambda = (b.y - a.y) / (b.x - a.x)
            let mut dx = blst_fp2::default();
            let mut dy = blst_fp2::default();
            let mut inv = blst_fp2::default();
            blst_fp2_sub(&mut dx, &b.x, &a.x);
            blst_fp2_sub(&mut dy, &b.y, &a.y);
            blst_fp2_eucl_inverse(&mut inv, &dx);
            blst_fp2_mul(&mut lambda, &dy, &inv);
        }

        // x3 = lambda^2 - a.x - b.x
        let mut lambda_sq = blst_fp2::default();
        let mut t = blst_fp2::default();
        blst_fp2_sqr(&mut lambda_sq, &lambda);
        blst_fp2_sub(&mut t, &lambda_sq, &a.x);
        blst_fp2_sub(&mut x3, &t, &b.x);

        // y3 = lambda * (a.x - x3) - a.y
        let mut diff = blst_fp2::default();
        let mut prod = blst_fp2::default();
        blst_fp2_sub(&mut diff, &a.x, &x3);
        blst_fp2_mul(&mut prod, &lambda, &diff);
        blst_fp2_sub(&mut y3, &prod, &a.y);
    }

    blst_p2_affine { x: x3, y: y3 }
}

/// Scalar multiplication for a reduced mod-`r` little-endian 32-byte scalar (`< 2^255`).
#[inline]
fn p1_scalar_mul_reduced(p: &blst_p1_affine, scalar_le: &[u8; 32]) -> blst_p1_affine {
    if scalar_le[0] == 1 && scalar_le[1..].iter().all(|&b| b == 0) {
        return *p;
    }
    let p_jac = p1_from_affine(p);
    let mut out = blst_p1::default();
    // SAFETY: `scalar_le` is 32 bytes and reduced mod `r < 2^255`, so `SCALAR_BITS` (255) covers
    // every set bit.
    unsafe { blst_p1_mult(&mut out, &p_jac, scalar_le.as_ptr(), SCALAR_BITS) };
    p1_to_affine(&out)
}

/// Scalar multiplication for a reduced mod-`r` little-endian 32-byte scalar (`< 2^255`).
#[inline]
fn p2_scalar_mul_reduced(p: &blst_p2_affine, scalar_le: &[u8; 32]) -> blst_p2_affine {
    if scalar_le[0] == 1 && scalar_le[1..].iter().all(|&b| b == 0) {
        return *p;
    }
    let p_jac = p2_from_affine(p);
    let mut out = blst_p2::default();
    // SAFETY: `scalar_le` is 32 bytes and reduced mod `r < 2^255`, so `SCALAR_BITS` (255) covers
    // every set bit.
    unsafe { blst_p2_mult(&mut out, &p_jac, scalar_le.as_ptr(), SCALAR_BITS) };
    p2_to_affine(&out)
}

// Pippenger MSM, called single-threaded.
//
// blst's safe `MultiPoint::mult` wrapper forks every call across blst's global
// thread pool. Inside the (already serial) EVM precompile path that fork/join is
// pure overhead: it adds per-call latency and its workers contend with the
// node's many runnable threads, which makes MSM *slower* than the serial path
// for the small point counts EIP-2537 MSMs reach. So we call blst's C
// `..._mult_pippenger` entry directly with our own scratch, keeping the fast
// serial Pippenger without spawning any threads.
//
// `points` is a non-empty slice and `scalars` holds `points.len()` consecutive
// 32-byte little-endian scalars (`SCALAR_BITS` wide). blst's array arguments are
// null-terminated lists of pointers to contiguous arrays.

#[inline]
fn p1_msm(points: &[blst_p1_affine], scalars: &[u8]) -> blst_p1 {
    let npoints = points.len();
    let p: [*const blst_p1_affine; 2] = [points.as_ptr(), core::ptr::null()];
    let s: [*const u8; 2] = [scalars.as_ptr(), core::ptr::null()];
    let mut out = blst_p1::default();
    // SAFETY: `npoints >= 2` (the single-point and empty cases are handled by
    // the caller), `scalars` is `npoints * 32` bytes, and scratch is sized by
    // blst's own helper. The helper returns a byte count; `div_ceil(8)` rounds
    // up to whole `u64` limbs so the buffer is never undersized on a target
    // where the count isn't a multiple of 8.
    unsafe {
        let mut scratch = vec![0u64; blst_p1s_mult_pippenger_scratch_sizeof(npoints).div_ceil(8)];
        blst_p1s_mult_pippenger(
            &mut out,
            p.as_ptr(),
            npoints,
            s.as_ptr(),
            SCALAR_BITS,
            scratch.as_mut_ptr(),
        );
    }
    out
}

#[inline]
fn p2_msm(points: &[blst_p2_affine], scalars: &[u8]) -> blst_p2 {
    let npoints = points.len();
    let p: [*const blst_p2_affine; 2] = [points.as_ptr(), core::ptr::null()];
    let s: [*const u8; 2] = [scalars.as_ptr(), core::ptr::null()];
    let mut out = blst_p2::default();
    // SAFETY: `npoints >= 2` (the single-point and empty cases are handled by
    // the caller), `scalars` is `npoints * 32` bytes, and scratch is sized by
    // blst's own helper. The helper returns a byte count; `div_ceil(8)` rounds
    // up to whole `u64` limbs so the buffer is never undersized on a target
    // where the count isn't a multiple of 8.
    unsafe {
        let mut scratch = vec![0u64; blst_p2s_mult_pippenger_scratch_sizeof(npoints).div_ceil(8)];
        blst_p2s_mult_pippenger(
            &mut out,
            p.as_ptr(),
            npoints,
            s.as_ptr(),
            SCALAR_BITS,
            scratch.as_mut_ptr(),
        );
    }
    out
}

// ── parsing / serialization ────────────────────────────────────────────────

/// Reads a canonical big-endian field element. Rejects values `>= p`, which
/// `blst_fp_from_bendian` would otherwise accept silently.
#[inline]
fn read_fp(input: &[u8; FP_LENGTH]) -> Result<blst_fp, CryptoError> {
    if *input >= MODULUS_REPR {
        return Err(CryptoError::InvalidInput("fp coordinate >= field modulus"));
    }
    let mut fp = blst_fp::default();
    // SAFETY: `input` is exactly FP_LENGTH bytes and `fp` is a valid blst value.
    unsafe { blst_fp_from_bendian(&mut fp, input.as_ptr()) };
    Ok(fp)
}

#[inline]
fn read_fp2(c0: &[u8; FP_LENGTH], c1: &[u8; FP_LENGTH]) -> Result<blst_fp2, CryptoError> {
    Ok(blst_fp2 {
        fp: [read_fp(c0)?, read_fp(c1)?],
    })
}

/// Parses a G1 point from affine coordinates and checks it lies on the curve.
fn decode_g1_on_curve(x: &[u8; 48], y: &[u8; 48]) -> Result<blst_p1_affine, CryptoError> {
    let point = blst_p1_affine {
        x: read_fp(x)?,
        y: read_fp(y)?,
    };
    // SAFETY: `point` is initialized. The infinity encoding (0, 0) is on-curve.
    if unsafe { !blst_p1_affine_on_curve(&point) } {
        return Err(CryptoError::InvalidPoint("G1 point not on curve"));
    }
    Ok(point)
}

/// Parses a G1 point and additionally enforces the subgroup check (required for
/// MSM and pairings per EIP-2537).
fn read_g1_subgroup(x: &[u8; 48], y: &[u8; 48]) -> Result<blst_p1_affine, CryptoError> {
    let point = decode_g1_on_curve(x, y)?;
    // SAFETY: `point` is initialized and on-curve.
    if unsafe { !blst_p1_affine_in_g1(&point) } {
        return Err(CryptoError::InvalidPoint("G1 point not in subgroup"));
    }
    Ok(point)
}

fn decode_g2_on_curve(
    x0: &[u8; 48],
    x1: &[u8; 48],
    y0: &[u8; 48],
    y1: &[u8; 48],
) -> Result<blst_p2_affine, CryptoError> {
    let point = blst_p2_affine {
        x: read_fp2(x0, x1)?,
        y: read_fp2(y0, y1)?,
    };
    // SAFETY: `point` is initialized. The infinity encoding (0, 0) is on-curve.
    if unsafe { !blst_p2_affine_on_curve(&point) } {
        return Err(CryptoError::InvalidPoint("G2 point not on curve"));
    }
    Ok(point)
}

fn read_g2_subgroup(
    x0: &[u8; 48],
    x1: &[u8; 48],
    y0: &[u8; 48],
    y1: &[u8; 48],
) -> Result<blst_p2_affine, CryptoError> {
    let point = decode_g2_on_curve(x0, x1, y0, y1)?;
    // SAFETY: `point` is initialized and on-curve.
    if unsafe { !blst_p2_affine_in_g2(&point) } {
        return Err(CryptoError::InvalidPoint("G2 point not in subgroup"));
    }
    Ok(point)
}

/// Test-only: loads a 32-byte big-endian scalar without reducing modulo the
/// subgroup order. The production MSM path uses [`read_scalar_mod_r`].
#[cfg(test)]
#[inline]
fn read_scalar(bytes: &[u8; 32]) -> blst_scalar {
    let mut out = blst_scalar::default();
    // SAFETY: `bytes` is exactly 32 bytes and `out` is a valid blst value.
    unsafe { blst_scalar_from_bendian(&mut out, bytes.as_ptr()) };
    out
}

/// Reduces a 32-byte big-endian scalar modulo the subgroup order r, returning
/// `None` when the reduced scalar is zero.
///
/// For a point in the prime-order subgroup (order r), `s·P == (s mod r)·P`, so
/// reducing is byte-identical to the EIP-2537 result while collapsing scalars
/// that are multiples of r (e.g. the group order itself) to zero — those
/// contribute the identity and can be skipped, avoiding a full ~255-bit scalar
/// multiplication. `blst_scalar_from_be_bytes` performs the reduction (unlike
/// `blst_scalar_from_bendian`) and returns `false` iff the reduced value is
/// zero, which is exactly the skip signal we want.
#[inline]
fn read_scalar_mod_r(bytes: &[u8; 32]) -> Option<blst_scalar> {
    let mut out = blst_scalar::default();
    // SAFETY: `bytes` is exactly 32 bytes and `out` is a valid blst value.
    let nonzero = unsafe { blst_scalar_from_be_bytes(&mut out, bytes.as_ptr(), 32) };
    nonzero.then_some(out)
}

#[inline]
fn fp_to_bytes(out: &mut [u8; FP_LENGTH], fp: &blst_fp) {
    // SAFETY: `out` is FP_LENGTH bytes and `fp` is a valid blst value.
    unsafe { blst_bendian_from_fp(out.as_mut_ptr(), fp) };
}

fn encode_g1(point: &blst_p1_affine) -> [u8; 96] {
    let mut out = [0u8; 96];
    let (x, y) = out.split_at_mut(FP_LENGTH);
    fp_to_bytes(x.try_into().expect("48 bytes"), &point.x);
    fp_to_bytes(y.try_into().expect("48 bytes"), &point.y);
    out
}

fn encode_g2(point: &blst_p2_affine) -> [u8; 192] {
    let mut out = [0u8; 192];
    fp_to_bytes(
        (&mut out[0..48]).try_into().expect("48 bytes"),
        &point.x.fp[0],
    );
    fp_to_bytes(
        (&mut out[48..96]).try_into().expect("48 bytes"),
        &point.x.fp[1],
    );
    fp_to_bytes(
        (&mut out[96..144]).try_into().expect("48 bytes"),
        &point.y.fp[0],
    );
    fp_to_bytes(
        (&mut out[144..192]).try_into().expect("48 bytes"),
        &point.y.fp[1],
    );
    out
}

#[inline]
fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

// ── public operations (consumed by NativeCrypto) ───────────────────────────

/// G1 addition. No subgroup check, per EIP-2537.
pub fn g1_add(a: ([u8; 48], [u8; 48]), b: ([u8; 48], [u8; 48])) -> Result<[u8; 96], CryptoError> {
    let pa = decode_g1_on_curve(&a.0, &a.1)?;
    let pb = decode_g1_on_curve(&b.0, &b.1)?;
    Ok(encode_g1(&p1_add_affine(&pa, &pb)))
}

/// G2 addition. No subgroup check, per EIP-2537.
pub fn g2_add(
    a: ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    b: ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
) -> Result<[u8; 192], CryptoError> {
    let pa = decode_g2_on_curve(&a.0, &a.1, &a.2, &a.3)?;
    let pb = decode_g2_on_curve(&b.0, &b.1, &b.2, &b.3)?;
    Ok(encode_g2(&p2_add_affine(&pa, &pb)))
}

/// G1 multi-scalar multiplication. Each point is subgroup-checked; terms that
/// contribute nothing to the sum (zero scalar, or a point at infinity) are
/// skipped after validation rather than fed through a full scalar multiplication.
#[allow(clippy::type_complexity)]
pub fn g1_msm(pairs: &[(([u8; 48], [u8; 48]), [u8; 32])]) -> Result<[u8; 96], CryptoError> {
    let mut points = Vec::with_capacity(pairs.len());
    let mut scalar_bytes = Vec::with_capacity(pairs.len().saturating_mul(32));

    for ((x, y), raw_scalar) in pairs {
        let point = decode_g1_on_curve(x, y)?;
        // A point at infinity is the identity: it lies in every subgroup and
        // contributes nothing to the sum, so skip it — and its subgroup check,
        // which it would trivially pass — avoiding a full 255-bit scalar mul.
        // SAFETY: `point` is initialized and on-curve.
        if unsafe { blst_p1_affine_is_inf(&point) } {
            continue;
        }
        // Every other point must lie in the prime-order subgroup, even when
        // paired with a zero scalar (EIP-2537 input validation is unconditional).
        // SAFETY: `point` is initialized and on-curve.
        if unsafe { !blst_p1_affine_in_g1(&point) } {
            return Err(CryptoError::InvalidPoint("G1 point not in subgroup"));
        }
        // Reduce the scalar modulo the subgroup order r. The point above is
        // subgroup-checked (order r), so s·P == (s mod r)·P and reducing is
        // byte-identical to the spec. A scalar that is a multiple of r (e.g.
        // the group order) reduces to zero and contributes the identity, so it
        // is skipped here instead of running a full ~255-bit scalar mul.
        let Some(scalar) = read_scalar_mod_r(raw_scalar) else {
            continue;
        };
        points.push(point);
        scalar_bytes.extend_from_slice(&scalar.b);
    }

    if points.is_empty() {
        return Ok([0u8; 96]);
    }
    if points.len() == 1 {
        let scalar: &[u8; 32] = scalar_bytes[..32].try_into().expect("32 bytes");
        return Ok(encode_g1(&p1_scalar_mul_reduced(&points[0], scalar)));
    }

    let result = p1_to_affine(&p1_msm(&points, &scalar_bytes));
    Ok(encode_g1(&result))
}

/// G2 multi-scalar multiplication. Each point is subgroup-checked; terms that
/// contribute nothing to the sum (zero scalar, or a point at infinity) are
/// skipped after validation rather than fed through a full scalar multiplication.
#[allow(clippy::type_complexity)]
pub fn g2_msm(
    pairs: &[(([u8; 48], [u8; 48], [u8; 48], [u8; 48]), [u8; 32])],
) -> Result<[u8; 192], CryptoError> {
    let mut points = Vec::with_capacity(pairs.len());
    let mut scalar_bytes = Vec::with_capacity(pairs.len().saturating_mul(32));

    for ((x0, x1, y0, y1), raw_scalar) in pairs {
        let point = decode_g2_on_curve(x0, x1, y0, y1)?;
        // A point at infinity is the identity: it lies in every subgroup and
        // contributes nothing to the sum, so skip it — and its subgroup check,
        // which it would trivially pass — avoiding a full 255-bit scalar mul.
        // SAFETY: `point` is initialized and on-curve.
        if unsafe { blst_p2_affine_is_inf(&point) } {
            continue;
        }
        // Every other point must lie in the prime-order subgroup, even when
        // paired with a zero scalar (EIP-2537 input validation is unconditional).
        // SAFETY: `point` is initialized and on-curve.
        if unsafe { !blst_p2_affine_in_g2(&point) } {
            return Err(CryptoError::InvalidPoint("G2 point not in subgroup"));
        }
        // Reduce the scalar modulo the subgroup order r. The point above is
        // subgroup-checked (order r), so s·P == (s mod r)·P and reducing is
        // byte-identical to the spec. A scalar that is a multiple of r (e.g.
        // the group order) reduces to zero and contributes the identity, so it
        // is skipped here instead of running a full ~255-bit scalar mul.
        let Some(scalar) = read_scalar_mod_r(raw_scalar) else {
            continue;
        };
        points.push(point);
        scalar_bytes.extend_from_slice(&scalar.b);
    }

    if points.is_empty() {
        return Ok([0u8; 192]);
    }
    if points.len() == 1 {
        let scalar: &[u8; 32] = scalar_bytes[..32].try_into().expect("32 bytes");
        return Ok(encode_g2(&p2_scalar_mul_reduced(&points[0], scalar)));
    }

    let result = p2_to_affine(&p2_msm(&points, &scalar_bytes));
    Ok(encode_g2(&result))
}

/// Pairing check. Both points of each pair are subgroup-checked; pairs with a
/// point at infinity are no-ops and skipped after validating the other point.
#[allow(clippy::type_complexity)]
pub fn pairing_check(
    pairs: &[(
        ([u8; 48], [u8; 48]),
        ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
    )],
) -> Result<bool, CryptoError> {
    let mut parsed = Vec::with_capacity(pairs.len());

    for ((g1x, g1y), (g2x0, g2x1, g2y0, g2y1)) in pairs {
        let g1_inf = is_zero(g1x) && is_zero(g1y);
        let g2_inf = is_zero(g2x0) && is_zero(g2x1) && is_zero(g2y0) && is_zero(g2y1);

        if g1_inf || g2_inf {
            // A pair with an infinity point contributes the identity, but the
            // other (non-infinity) point must still pass validation.
            if !g1_inf {
                read_g1_subgroup(g1x, g1y)?;
            }
            if !g2_inf {
                read_g2_subgroup(g2x0, g2x1, g2y0, g2y1)?;
            }
            continue;
        }

        let g1 = read_g1_subgroup(g1x, g1y)?;
        let g2 = read_g2_subgroup(g2x0, g2x1, g2y0, g2y1)?;
        parsed.push((g1, g2));
    }

    if parsed.is_empty() {
        return Ok(true);
    }

    // acc = prod miller_loop(g1_i, g2_i); pairing holds iff final_exp(acc) == 1.
    // The multi-pair Miller loop shares the Fp12 squarings across all pairs
    // instead of running one full loop per pair and multiplying the results.
    let g2_ptrs: Vec<*const blst_p2_affine> = parsed.iter().map(|(_, g2)| g2 as *const _).collect();
    let g1_ptrs: Vec<*const blst_p1_affine> = parsed.iter().map(|(g1, _)| g1 as *const _).collect();
    let mut acc = blst_fp12::default();
    // SAFETY: both pointer arrays hold `parsed.len()` pointers to initialized
    // affine points that outlive the call; blst takes the (g2, g1) order.
    unsafe { blst_miller_loop_n(&mut acc, g2_ptrs.as_ptr(), g1_ptrs.as_ptr(), parsed.len()) };

    let mut result = blst_fp12::default();
    // SAFETY: `acc` and `result` are initialized blst values.
    unsafe { blst_final_exp(&mut result, &acc) };
    // SAFETY: `result` is an initialized blst value.
    Ok(unsafe { blst_fp12_is_one(&result) })
}

/// Maps a field element to a G1 point (EIP-2537 map_fp_to_g1).
pub fn fp_to_g1(fp: &[u8; 48]) -> Result<[u8; 96], CryptoError> {
    let fp = read_fp(fp)?;
    let mut p = blst_p1::default();
    // SAFETY: `p` and `fp` are valid blst values; the optional aug argument is null.
    unsafe { blst_map_to_g1(&mut p, &fp, core::ptr::null()) };
    Ok(encode_g1(&p1_to_affine(&p)))
}

/// Maps an Fp2 element to a G2 point (EIP-2537 map_fp2_to_g2).
pub fn fp2_to_g2(fp2: ([u8; 48], [u8; 48])) -> Result<[u8; 192], CryptoError> {
    let fp2 = read_fp2(&fp2.0, &fp2.1)?;
    let mut p = blst_p2::default();
    // SAFETY: `p` and `fp2` are valid blst values; the optional aug argument is null.
    unsafe { blst_map_to_g2(&mut p, &fp2, core::ptr::null()) };
    Ok(encode_g2(&p2_to_affine(&p)))
}

// ── EIP-4844 KZG point evaluation (blst) ───────────────────────────────────

/// BLS12-381 scalar field modulus `r` (big-endian), per EIP-4844 `BLS_MODULUS`.
const BLS_SCALAR_MODULUS_BE: [u8; 32] =
    hex_literal::hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001");

/// Canonical Ethereum Mainnet EIP-4844 trusted setup `[τ]₂` (`g2_monomial[1]`), compressed.
const KZG_G2_TAU_COMPRESSED: [u8; 96] = hex_literal::hex!(
    "b5bfd7dd8cdeb128843bc287230af38926187075cbfbefa81009a2ce615ac53d"
    "2914e5870cb452d2afaaab24f3499f72185cbfee53492714734429b7b38608e2"
    "3926c911cceceac9a36851477ba4c60b087041de621000edc98edada20c1def2"
);

// blst.h specifies 68 Fp6 coefficients per fixed G2 point.
type MillerLines = [blst::blst_fp6; 68];

struct KzgG2Setup {
    tau: MillerLines,
    neg_generator: MillerLines,
}

fn miller_lines(q: &blst_p2_affine) -> MillerLines {
    let mut lines = [blst::blst_fp6::default(); 68];
    // SAFETY: q is initialized and the output has the size required by blst.
    unsafe { blst::blst_precompute_lines(lines.as_mut_ptr(), q) };
    lines
}

fn kzg_g1_table() -> &'static [blst_p1_affine] {
    static TABLE: OnceLock<Vec<blst_p1_affine>> = OnceLock::new();
    TABLE.get_or_init(|| {
        // Row i holds [1..=15] * 16^i * G1. Batch-normalize once (~90 KiB retained).
        let mut points = Vec::with_capacity(64 * 15);
        // SAFETY: start with the static generator. Each addition reads initialized
        // points and writes a distinct result. The pointer list and destination
        // both have exactly points.len() entries and stay live during conversion.
        unsafe {
            let mut base = *blst_p1_generator();
            for _ in 0..64 {
                let mut point = base;
                for _ in 1..16 {
                    points.push(point);
                    let mut next = blst_p1::default();
                    blst::blst_p1_add_or_double(&mut next, &point, &base);
                    point = next;
                }
                base = point;
            }
            let ptrs: Vec<_> = points.iter().map(std::ptr::from_ref).collect();
            let mut out = vec![blst_p1_affine::default(); points.len()];
            blst::blst_p1s_to_affine(out.as_mut_ptr(), ptrs.as_ptr(), points.len());
            out
        }
    })
}

/// Fixed-base multiplication for the public KZG evaluation only. The lookup
/// pattern depends on y and must never be used for private scalars.
fn kzg_y_g1(y_le: &[u8; 32]) -> blst_p1 {
    let table = kzg_g1_table();
    let mut sum = blst_p1::default();
    let digits = y_le.iter().flat_map(|b| [b & 15, b >> 4]);
    for (row, digit) in table.as_chunks::<15>().0.iter().zip(digits) {
        if digit != 0 {
            let mut next = blst_p1::default();
            // SAFETY: sum starts at infinity and all table entries are valid G1 points.
            unsafe { blst_p1_add_or_double_affine(&mut next, &sum, &row[usize::from(digit) - 1]) };
            sum = next;
        }
    }
    sum
}

fn kzg_g2_setup() -> &'static KzgG2Setup {
    static SETUP: OnceLock<KzgG2Setup> = OnceLock::new();
    SETUP.get_or_init(|| {
        let mut tau_affine = blst_p2_affine::default();
        // SAFETY: `KZG_G2_TAU_COMPRESSED` is a valid 96-byte compressed G2 point from the
        // canonical Ethereum EIP-4844 ceremony; `blst_p2_affine_generator()` returns a static
        // valid generator pointer.
        let neg_g2_gen = unsafe {
            let err = blst_p2_uncompress(&mut tau_affine, KZG_G2_TAU_COMPRESSED.as_ptr());
            assert_eq!(err, BLST_ERROR::BLST_SUCCESS);
            assert!(blst_p2_affine_in_g2(&tau_affine));
            let mut neg = *blst_p2_affine_generator();
            blst_fp2_cneg(&mut neg.y, &neg.y, true);
            neg
        };
        KzgG2Setup {
            tau: miller_lines(&tau_affine),
            neg_generator: miller_lines(&neg_g2_gen),
        }
    })
}

/// Eagerly initializes the EIP-4844 fixed-base and pairing tables, avoiding any
/// lazy first-call cost during `POINT_EVALUATION` precompile execution.
pub fn warm_up_point_evaluation() {
    std::hint::black_box(kzg_g2_setup());
    std::hint::black_box(kzg_g1_table());
}

/// Verifies an EIP-4844 KZG point evaluation proof directly via `blst`:
/// `e(C - [y]G1 + [z]proof, -G2) * e(proof, [τ]₂) == 1`.
///
/// Enforces canonical scalar bounds (`z < r`, `y < r`), Zcash compressed G1 decoding, and
/// prime-order G1 subgroup checks on both `commitment` and `proof`, matching `c-kzg` and
/// the EIP-4844 specification bit-for-bit.
pub fn verify_kzg_proof(
    z: &[u8; 32],
    y: &[u8; 32],
    commitment: &[u8; 48],
    proof: &[u8; 48],
) -> Result<(), CryptoError> {
    if *z >= BLS_SCALAR_MODULUS_BE || *y >= BLS_SCALAR_MODULUS_BE {
        return Err(CryptoError::InvalidInput("KZG scalar >= BLS modulus"));
    }

    // SAFETY: all input slices have exact fixed lengths (32 / 48 bytes) and all blst structs
    // are properly initialized before being passed by pointer.
    unsafe {
        let mut z_scalar = blst_scalar::default();
        let mut y_scalar = blst_scalar::default();
        blst_scalar_from_bendian(&mut z_scalar, z.as_ptr());
        blst_scalar_from_bendian(&mut y_scalar, y.as_ptr());
        if !blst_scalar_fr_check(&z_scalar) || !blst_scalar_fr_check(&y_scalar) {
            return Err(CryptoError::InvalidInput("KZG scalar >= BLS modulus"));
        }

        let mut c_aff = blst_p1_affine::default();
        if blst_p1_uncompress(&mut c_aff, commitment.as_ptr()) != BLST_ERROR::BLST_SUCCESS {
            return Err(CryptoError::InvalidPoint("invalid KZG commitment encoding"));
        }
        if !blst_p1_affine_in_g1(&c_aff) {
            return Err(CryptoError::InvalidPoint(
                "KZG commitment not in G1 subgroup",
            ));
        }

        let mut pi_aff = blst_p1_affine::default();
        if blst_p1_uncompress(&mut pi_aff, proof.as_ptr()) != BLST_ERROR::BLST_SUCCESS {
            return Err(CryptoError::InvalidPoint("invalid KZG proof encoding"));
        }
        if !blst_p1_affine_in_g1(&pi_aff) {
            return Err(CryptoError::InvalidPoint("KZG proof not in G1 subgroup"));
        }

        // By bilinearity move [z] from G2 to G1. Both G2 arguments are
        // now fixed: e(C - [y]G1 + [z]pi, -G2) * e(pi, [tau]G2) == 1.
        let mut p = if is_zero(y) {
            p1_from_affine(&c_aff)
        } else {
            let mut neg_y = kzg_y_g1(&y_scalar.b);
            blst_p1_cneg(&mut neg_y, true);
            let mut diff = blst_p1::default();
            blst_p1_add_or_double_affine(&mut diff, &neg_y, &c_aff);
            diff
        };

        // A validated infinity proof removes both terms containing pi.
        if blst_p1_affine_is_inf(&pi_aff) {
            return if blst::blst_p1_is_inf(&p) {
                Ok(())
            } else {
                Err(CryptoError::VerificationFailed)
            };
        }
        if !is_zero(z) {
            let mut z_pi = blst_p1::default();
            blst_p1_mult(
                &mut z_pi,
                &p1_from_affine(&pi_aff),
                z_scalar.b.as_ptr(),
                SCALAR_BITS,
            );
            let mut sum = blst_p1::default();
            blst::blst_p1_add_or_double(&mut sum, &p, &z_pi);
            p = sum;
        }
        // pi and [tau]G2 are nonzero subgroup points, so their pairing
        // cannot be one when the first pairing is the identity.
        if blst::blst_p1_is_inf(&p) {
            return Err(CryptoError::VerificationFailed);
        }

        let setup = kzg_g2_setup();
        let mut left = blst_fp12::default();
        let mut right = blst_fp12::default();
        blst::blst_miller_loop_lines(&mut left, setup.neg_generator.as_ptr(), &p1_to_affine(&p));
        blst::blst_miller_loop_lines(&mut right, setup.tau.as_ptr(), &pi_aff);
        let mut acc = blst_fp12::default();
        blst::blst_fp12_mul(&mut acc, &left, &right);
        let mut res = blst_fp12::default();
        blst_final_exp(&mut res, &acc);
        if blst_fp12_is_one(&res) {
            Ok(())
        } else {
            Err(CryptoError::VerificationFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blst::{
        blst_fp_cneg, blst_fp_sqrt, blst_fp2_sqrt, blst_p2_add_or_double_affine, blst_p2_generator,
    };

    #[test]
    fn kzg_fixed_base_matches_blst() {
        // Exercise every row, carries across byte boundaries, and dense scalars.
        for bit in 0..255 {
            let mut scalar = [0; 32];
            scalar[bit / 8] = 1 << (bit % 8);
            check_y(scalar);
        }
        check_y([0; 32]);
        check_y([0x55; 32]);
        let mut max = BLS_SCALAR_MODULUS_BE;
        max.reverse();
        max[0] -= 1;
        check_y(max);

        fn check_y(scalar: [u8; 32]) {
            let mut reference = blst_p1::default();
            // SAFETY: a static G1 generator and 32 bytes for a 255-bit scalar.
            unsafe {
                blst_p1_mult(
                    &mut reference,
                    blst_p1_generator(),
                    scalar.as_ptr(),
                    SCALAR_BITS,
                )
            };
            assert_eq!(p1_to_affine(&kzg_y_g1(&scalar)), p1_to_affine(&reference));
        }
    }

    fn scalar_bytes(seed: u64) -> [u8; 32] {
        let mut s = [0u8; 32];
        s[24..].copy_from_slice(&(seed | 1).to_be_bytes());
        s
    }

    fn g1_xy(seed: u64) -> ([u8; 48], [u8; 48]) {
        let g = p1_to_affine(unsafe { &*blst_p1_generator() });
        let s = read_scalar_mod_r(&scalar_bytes(seed)).unwrap();
        let p = p1_scalar_mul_reduced(&g, &s.b);
        let enc = encode_g1(&p);
        (
            enc[0..48].try_into().unwrap(),
            enc[48..96].try_into().unwrap(),
        )
    }

    fn g2_xy(seed: u64) -> ([u8; 48], [u8; 48], [u8; 48], [u8; 48]) {
        let g = p2_to_affine(unsafe { &*blst_p2_generator() });
        let s = read_scalar_mod_r(&scalar_bytes(seed)).unwrap();
        let p = p2_scalar_mul_reduced(&g, &s.b);
        let e = encode_g2(&p);
        (
            e[0..48].try_into().unwrap(),
            e[48..96].try_into().unwrap(),
            e[96..144].try_into().unwrap(),
            e[144..192].try_into().unwrap(),
        )
    }

    fn ref_p1_add(a: &blst_p1_affine, b: &blst_p1_affine) -> blst_p1_affine {
        let a_jac = p1_from_affine(a);
        let mut sum = blst_p1::default();
        unsafe { blst_p1_add_or_double_affine(&mut sum, &a_jac, b) };
        p1_to_affine(&sum)
    }

    fn ref_p2_add(a: &blst_p2_affine, b: &blst_p2_affine) -> blst_p2_affine {
        let a_jac = p2_from_affine(a);
        let mut sum = blst_p2::default();
        unsafe { blst_p2_add_or_double_affine(&mut sum, &a_jac, b) };
        p2_to_affine(&sum)
    }

    fn find_g1_non_subgroup_point(start_x: u8) -> blst_p1_affine {
        let mut four_be = [0u8; 48];
        four_be[47] = 4;
        let four = read_fp(&four_be).unwrap();
        for x_byte in start_x..=u8::MAX {
            let mut x_be = [0u8; 48];
            x_be[47] = x_byte;
            let x = read_fp(&x_be).unwrap();
            let mut rhs = blst_fp::default();
            let mut x2 = blst_fp::default();
            let mut x3 = blst_fp::default();
            let mut y = blst_fp::default();
            unsafe {
                blst_fp_sqr(&mut x2, &x);
                blst_fp_mul(&mut x3, &x2, &x);
                blst_fp_add(&mut rhs, &x3, &four);
                if blst_fp_sqrt(&mut y, &rhs) {
                    let pt = blst_p1_affine { x, y };
                    if blst_p1_affine_on_curve(&pt) && !blst_p1_affine_in_g1(&pt) {
                        return pt;
                    }
                }
            }
        }
        panic!("expected a non-subgroup on-curve G1 point");
    }

    fn find_g2_non_subgroup_point(start_x: u8) -> blst_p2_affine {
        let mut four_be = [0u8; 48];
        four_be[47] = 4;
        let b_coeff = read_fp2(&four_be, &four_be).unwrap();
        for x_byte in start_x..=u8::MAX {
            let mut x0_be = [0u8; 48];
            let mut x1_be = [0u8; 48];
            x0_be[47] = x_byte;
            x1_be[47] = x_byte.wrapping_add(1);
            let x = read_fp2(&x0_be, &x1_be).unwrap();
            let mut rhs = blst_fp2::default();
            let mut x2 = blst_fp2::default();
            let mut x3 = blst_fp2::default();
            let mut y = blst_fp2::default();
            unsafe {
                blst_fp2_sqr(&mut x2, &x);
                blst_fp2_mul(&mut x3, &x2, &x);
                blst_fp2_add(&mut rhs, &x3, &b_coeff);
                if blst_fp2_sqrt(&mut y, &rhs) {
                    let pt = blst_p2_affine { x, y };
                    if blst_p2_affine_on_curve(&pt) && !blst_p2_affine_in_g2(&pt) {
                        return pt;
                    }
                }
            }
        }
        panic!("expected a non-subgroup on-curve G2 point");
    }

    #[test]
    fn direct_affine_g1_add_matches_reference_including_non_subgroup_and_edge_cases() {
        let g = p1_to_affine(unsafe { &*blst_p1_generator() });
        let s3 = read_scalar_mod_r(&scalar_bytes(3)).unwrap();
        let p = p1_scalar_mul_reduced(&g, &s3.b);
        let mut neg_p = p;
        unsafe { blst_fp_cneg(&mut neg_p.y, &p.y, true) };
        let inf = blst_p1_affine::default();
        let ns1 = find_g1_non_subgroup_point(1);
        let ns2 = find_g1_non_subgroup_point(10);
        let mut neg_ns1 = ns1;
        unsafe { blst_fp_cneg(&mut neg_ns1.y, &ns1.y, true) };

        let cases = [
            (g, p),
            (p, p),
            (p, neg_p),
            (inf, p),
            (p, inf),
            (inf, inf),
            (ns1, ns2),
            (ns1, ns1),
            (ns1, neg_ns1),
            (ns1, g),
        ];
        for (a, b) in cases {
            assert_eq!(
                encode_g1(&p1_add_affine(&a, &b)),
                encode_g1(&ref_p1_add(&a, &b))
            );
        }
    }

    #[test]
    fn direct_affine_g2_add_matches_reference_including_non_subgroup_and_edge_cases() {
        let g = p2_to_affine(unsafe { &*blst_p2_generator() });
        let s3 = read_scalar_mod_r(&scalar_bytes(3)).unwrap();
        let p = p2_scalar_mul_reduced(&g, &s3.b);
        let mut neg_p = p;
        unsafe { blst_fp2_cneg(&mut neg_p.y, &p.y, true) };
        let inf = blst_p2_affine::default();
        let ns1 = find_g2_non_subgroup_point(1);
        let ns2 = find_g2_non_subgroup_point(10);
        let mut neg_ns1 = ns1;
        unsafe { blst_fp2_cneg(&mut neg_ns1.y, &ns1.y, true) };

        let cases = [
            (g, p),
            (p, p),
            (p, neg_p),
            (inf, p),
            (p, inf),
            (inf, inf),
            (ns1, ns2),
            (ns1, ns1),
            (ns1, neg_ns1),
            (ns1, g),
        ];
        for (a, b) in cases {
            assert_eq!(
                encode_g2(&p2_add_affine(&a, &b)),
                encode_g2(&ref_p2_add(&a, &b))
            );
        }
    }

    #[test]
    fn msm_handles_full_256bit_scalars_with_255bit_reduced_width() {
        let full_256 = [0xFFu8; 32];
        let one = {
            let mut s = [0u8; 32];
            s[31] = 1;
            s
        };
        let p1 = g1_xy(7);
        let p2 = g1_xy(11);

        // Single-point scalar == 1 fast path must return the point unchanged.
        let p1_enc = {
            let mut out = [0u8; 96];
            out[..48].copy_from_slice(&p1.0);
            out[48..].copy_from_slice(&p1.1);
            out
        };
        assert_eq!(g1_msm(&[(p1, one)]).unwrap(), p1_enc);

        // Full 256-bit scalar matches 256-bit unreduced blst_p1_mult.
        let single_g1 = g1_msm(&[(p1, full_256)]).unwrap();
        let p1_aff = decode_g1_on_curve(&p1.0, &p1.1).unwrap();
        let unreduced = read_scalar(&full_256);
        let mut expected_jac = blst_p1::default();
        let p1_jac = p1_from_affine(&p1_aff);
        unsafe { blst_p1_mult(&mut expected_jac, &p1_jac, unreduced.b.as_ptr(), 256) };
        assert_eq!(single_g1, encode_g1(&p1_to_affine(&expected_jac)));

        // Multi-point MSM with full 256-bit scalars matches sum of single-point muls.
        let msm_out = g1_msm(&[(p1, full_256), (p2, full_256)]).unwrap();
        let sum_out = g1_add(
            (
                single_g1[..48].try_into().unwrap(),
                single_g1[48..].try_into().unwrap(),
            ),
            {
                let single_p2 = g1_msm(&[(p2, full_256)]).unwrap();
                (
                    single_p2[..48].try_into().unwrap(),
                    single_p2[48..].try_into().unwrap(),
                )
            },
        )
        .unwrap();
        assert_eq!(msm_out, sum_out);

        // Same check on G2.
        let q1 = g2_xy(7);
        let q2 = g2_xy(11);
        let single_q1 = g2_msm(&[(q1, full_256)]).unwrap();
        let single_q2 = g2_msm(&[(q2, full_256)]).unwrap();
        let msm_g2 = g2_msm(&[(q1, full_256), (q2, full_256)]).unwrap();
        let sum_g2 = g2_add(
            (
                single_q1[0..48].try_into().unwrap(),
                single_q1[48..96].try_into().unwrap(),
                single_q1[96..144].try_into().unwrap(),
                single_q1[144..192].try_into().unwrap(),
            ),
            (
                single_q2[0..48].try_into().unwrap(),
                single_q2[48..96].try_into().unwrap(),
                single_q2[96..144].try_into().unwrap(),
                single_q2[144..192].try_into().unwrap(),
            ),
        )
        .unwrap();
        assert_eq!(msm_g2, sum_g2);
    }

    #[test]
    fn pippenger_64_point_msm_matches_256bit_reference_with_bit254_set() {
        // `r - 1` has bit 254 set (`0x73...00000000`), exercising the highest reduced bit
        // across blst's 64-point Pippenger path (above the small-input precomputed-window cutoff).
        const R_MINUS_1: [u8; 32] = [
            0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1,
            0xd8, 0x05, 0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff,
            0x00, 0x00, 0x00, 0x00,
        ];
        const R_PLUS_1: [u8; 32] = [
            0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1,
            0xd8, 0x05, 0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff,
            0x00, 0x00, 0x00, 0x02,
        ];
        let full_256 = [0xFFu8; 32];
        let make_scalar = |i: usize| -> [u8; 32] {
            match i % 5 {
                0 => R_MINUS_1,
                1 => full_256,
                2 => R_PLUS_1,
                3 => {
                    let mut s = R_MINUS_1;
                    s[31] = (i as u8).wrapping_add(1);
                    s[0] = 0x70;
                    s
                }
                _ => scalar_bytes((i as u64) * 37 + 1),
            }
        };

        // G1 64-point Pippenger vs sum of independent 256-bit blst_p1_mult.
        let mut g1_pairs = Vec::with_capacity(64);
        let mut expected_g1 = blst_p1_affine::default();
        for i in 0..64 {
            let pt = g1_xy((i as u64) + 1);
            let sc = make_scalar(i);
            g1_pairs.push((pt, sc));
            let aff = decode_g1_on_curve(&pt.0, &pt.1).unwrap();
            let unreduced = read_scalar(&sc);
            let mut prod = blst_p1::default();
            let jac = p1_from_affine(&aff);
            unsafe { blst_p1_mult(&mut prod, &jac, unreduced.b.as_ptr(), 256) };
            expected_g1 = ref_p1_add(&expected_g1, &p1_to_affine(&prod));
        }
        assert_eq!(g1_msm(&g1_pairs).unwrap(), encode_g1(&expected_g1));

        // G2 64-point Pippenger vs sum of independent 256-bit blst_p2_mult.
        let mut g2_pairs = Vec::with_capacity(64);
        let mut expected_g2 = blst_p2_affine::default();
        for i in 0..64 {
            let pt = g2_xy((i as u64) + 1);
            let sc = make_scalar(i);
            g2_pairs.push((pt, sc));
            let aff = decode_g2_on_curve(&pt.0, &pt.1, &pt.2, &pt.3).unwrap();
            let unreduced = read_scalar(&sc);
            let mut prod = blst_p2::default();
            let jac = p2_from_affine(&aff);
            unsafe { blst_p2_mult(&mut prod, &jac, unreduced.b.as_ptr(), 256) };
            expected_g2 = ref_p2_add(&expected_g2, &p2_to_affine(&prod));
        }
        assert_eq!(g2_msm(&g2_pairs).unwrap(), encode_g2(&expected_g2));
    }

    // Skipping an infinity point must not change the MSM result, and an all-zero
    // (infinity-only) MSM must return the identity.
    #[test]
    fn g1_msm_skips_infinity() {
        let p = g1_xy(3);
        let inf = ([0u8; 48], [0u8; 48]);
        let with_inf = g1_msm(&[(p, scalar_bytes(5)), (inf, scalar_bytes(9))]).unwrap();
        let without = g1_msm(&[(p, scalar_bytes(5))]).unwrap();
        assert_eq!(with_inf, without, "infinity term must contribute nothing");
        assert_eq!(g1_msm(&[(inf, scalar_bytes(9))]).unwrap(), [0u8; 96]);
    }

    #[test]
    fn g2_msm_skips_infinity() {
        let p = g2_xy(3);
        let inf = ([0u8; 48], [0u8; 48], [0u8; 48], [0u8; 48]);
        let with_inf = g2_msm(&[(p, scalar_bytes(5)), (inf, scalar_bytes(9))]).unwrap();
        let without = g2_msm(&[(p, scalar_bytes(5))]).unwrap();
        assert_eq!(with_inf, without, "infinity term must contribute nothing");
        assert_eq!(g2_msm(&[(inf, scalar_bytes(9))]).unwrap(), [0u8; 192]);
    }

    // A point multiplied by the subgroup order r is the identity; with the
    // output fed back (the uncachable pattern) the next input is infinity, which
    // must be handled correctly (returns identity, not an error).
    #[test]
    fn g1_msm_point_times_order_is_identity_then_infinity() {
        const R: [u8; 32] = [
            0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1,
            0xd8, 0x05, 0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff,
            0x00, 0x00, 0x00, 0x01,
        ];
        let out = g1_msm(&[(g1_xy(3), R)]).unwrap();
        assert_eq!(out, [0u8; 96], "P * r == identity");
        // feed identity back as the next point
        let inf = ([0u8; 48], [0u8; 48]);
        assert_eq!(g1_msm(&[(inf, R)]).unwrap(), [0u8; 96]);
    }

    fn parse_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
            .collect()
    }

    /// Cross-checks `bls_blst::verify_kzg_proof` against all 114 official EIP-4844 test vectors
    /// AND against `kzg-rs` / `c-kzg` (whichever are compiled in) across valid proofs, invalid
    /// proofs, point-at-infinity, `>= BLS_MODULUS` scalars, bad encodings, and non-subgroup G1.
    #[test]
    fn kzg_verify_blst_matches_official_vectors_and_reference_backends() {
        type KzgVector = (String, [u8; 48], [u8; 32], [u8; 32], [u8; 48], bool);
        let mut vectors: Vec<KzgVector> = Vec::new();

        // Load the full 114-vector EIP-4844 suite from the workspace.
        let tsv_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../guest-program-v2/crates/crypto/tests/data/kzg.tsv");
        let content = std::fs::read_to_string(&tsv_path).expect("read EIP-4844 kzg.tsv");
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            assert_eq!(parts.len(), 3, "unexpected kzg.tsv format: {line}");
            let raw = parse_hex(parts[1]);
            assert_eq!(raw.len(), 160);
            let commitment: [u8; 48] = raw[0..48].try_into().unwrap();
            let z: [u8; 32] = raw[48..80].try_into().unwrap();
            let y: [u8; 32] = raw[80..112].try_into().unwrap();
            let proof: [u8; 48] = raw[112..160].try_into().unwrap();
            let expected = match parts[2] {
                "01" => true,
                "00" => false,
                other => panic!("unexpected expected flag: {other}"),
            };
            vectors.push((parts[0].to_string(), commitment, z, y, proof, expected));
        }
        assert!(
            vectors.len() >= 100,
            "expected >= 100 official EIP-4844 vectors, got {}",
            vectors.len()
        );

        // Add synthetic edge cases: point-at-infinity, modulus boundaries, non-subgroup G1.
        let mut inf_g1 = [0u8; 48];
        inf_g1[0] = 0xc0;
        let mut inf_g1_bad_sign = [0u8; 48];
        inf_g1_bad_sign[0] = 0xe0;
        let zero32 = [0u8; 32];
        let mut one32 = [0u8; 32];
        one32[31] = 1;
        let mut r_plus_1 = BLS_SCALAR_MODULUS_BE;
        r_plus_1[31] = r_plus_1[31].wrapping_add(1);

        // Compress a genuine on-curve non-subgroup G1 point to verify subgroup rejection.
        let ns_pt = find_g1_non_subgroup_point(1);
        let mut ns_compressed = [0u8; 48];
        // SAFETY: `ns_pt` is an initialized on-curve affine G1 point; `ns_compressed` is 48 bytes.
        unsafe { blst::blst_p1_affine_compress(ns_compressed.as_mut_ptr(), &ns_pt) };

        vectors.push(("inf_zero_poly".into(), inf_g1, zero32, zero32, inf_g1, true));
        vectors.push((
            "inf_bad_sign_bit".into(),
            inf_g1_bad_sign,
            zero32,
            zero32,
            inf_g1,
            false,
        ));
        vectors.push((
            "z_eq_modulus".into(),
            inf_g1,
            BLS_SCALAR_MODULUS_BE,
            zero32,
            inf_g1,
            false,
        ));
        vectors.push((
            "y_eq_modulus".into(),
            inf_g1,
            zero32,
            BLS_SCALAR_MODULUS_BE,
            inf_g1,
            false,
        ));
        vectors.push((
            "z_gt_modulus".into(),
            inf_g1,
            r_plus_1,
            zero32,
            inf_g1,
            false,
        ));
        vectors.push((
            "y_max_u256".into(),
            inf_g1,
            zero32,
            [0xff; 32],
            inf_g1,
            false,
        ));
        vectors.push((
            "non_subgroup_commitment".into(),
            ns_compressed,
            one32,
            zero32,
            inf_g1,
            false,
        ));
        vectors.push((
            "non_subgroup_proof".into(),
            inf_g1,
            one32,
            zero32,
            ns_compressed,
            false,
        ));
        vectors.push((
            "p_inf_but_proof_non_inf".into(),
            inf_g1,
            one32,
            zero32,
            vectors[1].1, // valid non-infinity G1 point as proof when P == O
            false,
        ));

        for (name, commitment, z, y, proof, expected) in &vectors {
            let blst_ok = verify_kzg_proof(z, y, commitment, proof).is_ok();
            assert_eq!(
                blst_ok, *expected,
                "blst KZG mismatch on {name}: got {blst_ok}, expected {expected}"
            );

            #[cfg(feature = "kzg-rs")]
            {
                let kzg_rs_ok = matches!(
                    kzg_rs::KzgProof::verify_kzg_proof(
                        &kzg_rs::Bytes48(*commitment),
                        &kzg_rs::Bytes32(*z),
                        &kzg_rs::Bytes32(*y),
                        &kzg_rs::Bytes48(*proof),
                        &kzg_rs::get_kzg_settings(),
                    ),
                    Ok(true)
                );
                assert_eq!(
                    blst_ok, kzg_rs_ok,
                    "blst vs kzg-rs mismatch on {name}: blst={blst_ok}, kzg-rs={kzg_rs_ok}"
                );
            }

            #[cfg(feature = "c-kzg")]
            {
                let settings = c_kzg::ethereum_kzg_settings(crate::kzg::KZG_PRECOMPUTE);
                let c_kzg_ok = matches!(
                    settings.verify_kzg_proof(
                        &(*commitment).into(),
                        &(*z).into(),
                        &(*y).into(),
                        &(*proof).into(),
                    ),
                    Ok(true)
                );
                assert_eq!(
                    blst_ok, c_kzg_ok,
                    "blst vs c-kzg mismatch on {name}: blst={blst_ok}, c-kzg={c_kzg_ok}"
                );
            }
        }
    }
}
