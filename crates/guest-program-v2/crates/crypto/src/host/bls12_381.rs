//! The seven EIP-2537 operations on blst, with the input checks of the spec's
//! `vm/precompiled_contracts/bls12_381/`: canonical 64-byte field elements, points on the
//! curve with all-zero bytes for infinity, subgroup checks for MSM and pairing inputs only,
//! scalars taken whole (not reduced).

use alloc::vec::Vec;

use blst::{
    blst_bendian_from_fp, blst_final_exp, blst_fp, blst_fp_from_bendian, blst_fp2, blst_fp12,
    blst_fp12_is_one, blst_fp12_mul, blst_fp12_one, blst_map_to_g1, blst_map_to_g2,
    blst_miller_loop, blst_p1, blst_p1_add_or_double, blst_p1_affine, blst_p1_affine_in_g1,
    blst_p1_affine_is_inf, blst_p1_affine_on_curve, blst_p1_from_affine, blst_p1_mult,
    blst_p1_to_affine, blst_p2, blst_p2_add_or_double, blst_p2_affine, blst_p2_affine_in_g2,
    blst_p2_affine_is_inf, blst_p2_affine_on_curve, blst_p2_from_affine, blst_p2_mult,
    blst_p2_to_affine,
};

use crate::bls_encoding::pack;

/// The base field modulus, big-endian.
const MODULUS: [u8; 48] = [
    0x1a, 0x01, 0x11, 0xea, 0x39, 0x7f, 0xe6, 0x9a, 0x4b, 0x1b, 0xa7, 0xb6, 0x43, 0x4b, 0xac, 0xd7,
    0x64, 0x77, 0x4b, 0x84, 0xf3, 0x85, 0x12, 0xbf, 0x67, 0x30, 0xd2, 0xa0, 0xf6, 0xb0, 0xf6, 0x24,
    0x1e, 0xab, 0xff, 0xfe, 0xb1, 0x53, 0xff, 0xff, 0xb9, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xaa, 0xab,
];

fn fp_from_bytes(bytes: &[u8]) -> Option<blst_fp> {
    let padded: &[u8; 64] = bytes.try_into().ok()?;
    let value: [u8; 48] = pack(padded)?;
    if value >= MODULUS {
        return None;
    }
    let mut fp = blst_fp::default();
    // SAFETY: `value` is 48 readable bytes and `fp` is a valid output.
    unsafe { blst_fp_from_bendian(&mut fp, value.as_ptr()) };
    Some(fp)
}

fn fp_to_bytes(fp: &blst_fp, out: &mut [u8]) {
    let mut value = [0u8; 48];
    // SAFETY: `value` has room for 48 bytes and `fp` is a valid field element.
    unsafe { blst_bendian_from_fp(value.as_mut_ptr(), fp) };
    if let Some(tail) = out.get_mut(16..64) {
        tail.copy_from_slice(&value);
    }
}

fn fp2_from_bytes(bytes: &[u8]) -> Option<blst_fp2> {
    let (c0, c1) = bytes.split_at_checked(64)?;
    Some(blst_fp2 {
        fp: [fp_from_bytes(c0)?, fp_from_bytes(c1)?],
    })
}

/// `bytes_to_g1`, with the subgroup check when `subgroup` is set.
fn g1_from_bytes(bytes: &[u8], subgroup: bool) -> Option<blst_p1_affine> {
    let (x, y) = bytes.split_at_checked(64)?;
    let point = blst_p1_affine {
        x: fp_from_bytes(x)?,
        y: fp_from_bytes(y)?,
    };
    // SAFETY: `point` is a valid affine point; blst reads it only.
    let valid =
        unsafe { blst_p1_affine_on_curve(&point) && (!subgroup || blst_p1_affine_in_g1(&point)) };
    valid.then_some(point)
}

fn g2_from_bytes(bytes: &[u8], subgroup: bool) -> Option<blst_p2_affine> {
    let (x, y) = bytes.split_at_checked(128)?;
    let point = blst_p2_affine {
        x: fp2_from_bytes(x)?,
        y: fp2_from_bytes(y)?,
    };
    // SAFETY: as for G1.
    let valid =
        unsafe { blst_p2_affine_on_curve(&point) && (!subgroup || blst_p2_affine_in_g2(&point)) };
    valid.then_some(point)
}

fn g1_to_bytes(point: &blst_p1) -> [u8; 128] {
    let mut affine = blst_p1_affine::default();
    // SAFETY: both are valid; infinity converts to all-zero coordinates.
    unsafe { blst_p1_to_affine(&mut affine, point) };
    let mut bytes = [0u8; 128];
    let (x, y) = bytes.split_at_mut(64);
    fp_to_bytes(&affine.x, x);
    fp_to_bytes(&affine.y, y);
    bytes
}

fn g2_to_bytes(point: &blst_p2) -> [u8; 256] {
    let mut affine = blst_p2_affine::default();
    // SAFETY: as for G1.
    unsafe { blst_p2_to_affine(&mut affine, point) };
    let mut bytes = [0u8; 256];
    for (out, fp) in bytes.as_chunks_mut::<64>().0.iter_mut().zip([
        &affine.x.fp[0],
        &affine.x.fp[1],
        &affine.y.fp[0],
        &affine.y.fp[1],
    ]) {
        fp_to_bytes(fp, out);
    }
    bytes
}

fn p1(affine: &blst_p1_affine) -> blst_p1 {
    let mut point = blst_p1::default();
    // SAFETY: both are valid.
    unsafe { blst_p1_from_affine(&mut point, affine) };
    point
}

fn p2(affine: &blst_p2_affine) -> blst_p2 {
    let mut point = blst_p2::default();
    // SAFETY: both are valid.
    unsafe { blst_p2_from_affine(&mut point, affine) };
    point
}

/// The scalar in the little-endian byte order `blst_p*_mult` reads.
fn scalar_le(bytes: &[u8]) -> Option<[u8; 32]> {
    let mut scalar: [u8; 32] = bytes.try_into().ok()?;
    scalar.reverse();
    Some(scalar)
}

pub fn g1_add(a: &[u8; 128], b: &[u8; 128]) -> Option<[u8; 128]> {
    let (a, b) = (p1(&g1_from_bytes(a, false)?), p1(&g1_from_bytes(b, false)?));
    let mut sum = blst_p1::default();
    // SAFETY: all three are valid points.
    unsafe { blst_p1_add_or_double(&mut sum, &a, &b) };
    Some(g1_to_bytes(&sum))
}

pub fn g2_add(a: &[u8; 256], b: &[u8; 256]) -> Option<[u8; 256]> {
    let (a, b) = (p2(&g2_from_bytes(a, false)?), p2(&g2_from_bytes(b, false)?));
    let mut sum = blst_p2::default();
    // SAFETY: all three are valid points.
    unsafe { blst_p2_add_or_double(&mut sum, &a, &b) };
    Some(g2_to_bytes(&sum))
}

pub fn g1_msm(pairs: &[u8]) -> Option<[u8; 128]> {
    if pairs.is_empty() || !pairs.len().is_multiple_of(crate::BLS12_G1_MSM_PAIR_LEN) {
        return None;
    }
    let mut sum = blst_p1::default();
    for pair in pairs.as_chunks::<{ crate::BLS12_G1_MSM_PAIR_LEN }>().0 {
        let (point, scalar) = pair.split_at(128);
        let point = p1(&g1_from_bytes(point, true)?);
        let scalar = scalar_le(scalar)?;
        let mut product = blst_p1::default();
        // SAFETY: `scalar` holds the 256 bits blst reads; the points are valid.
        unsafe {
            blst_p1_mult(&mut product, &point, scalar.as_ptr(), 256);
            let partial = sum;
            blst_p1_add_or_double(&mut sum, &partial, &product);
        }
    }
    Some(g1_to_bytes(&sum))
}

pub fn g2_msm(pairs: &[u8]) -> Option<[u8; 256]> {
    if pairs.is_empty() || !pairs.len().is_multiple_of(crate::BLS12_G2_MSM_PAIR_LEN) {
        return None;
    }
    let mut sum = blst_p2::default();
    for pair in pairs.as_chunks::<{ crate::BLS12_G2_MSM_PAIR_LEN }>().0 {
        let (point, scalar) = pair.split_at(256);
        let point = p2(&g2_from_bytes(point, true)?);
        let scalar = scalar_le(scalar)?;
        let mut product = blst_p2::default();
        // SAFETY: as for G1.
        unsafe {
            blst_p2_mult(&mut product, &point, scalar.as_ptr(), 256);
            let partial = sum;
            blst_p2_add_or_double(&mut sum, &partial, &product);
        }
    }
    Some(g2_to_bytes(&sum))
}

pub fn pairing_check(pairs: &[u8]) -> Option<bool> {
    if pairs.is_empty() || !pairs.len().is_multiple_of(crate::BLS12_PAIR_LEN) {
        return None;
    }
    let mut points = Vec::new();
    for pair in pairs.as_chunks::<{ crate::BLS12_PAIR_LEN }>().0 {
        let (g1, g2) = pair.split_at(128);
        points.push((g1_from_bytes(g1, true)?, g2_from_bytes(g2, true)?));
    }
    // SAFETY: blst_fp12_one points at a static constant.
    let mut product: blst_fp12 = unsafe { *blst_fp12_one() };
    for (p, q) in &points {
        // A pair with infinity contributes the identity; blst's Miller loop is not defined
        // on it.
        // SAFETY: the points are valid and on their curves.
        if unsafe { blst_p1_affine_is_inf(p) || blst_p2_affine_is_inf(q) } {
            continue;
        }
        let mut miller = blst_fp12::default();
        // SAFETY: valid points and outputs.
        unsafe {
            blst_miller_loop(&mut miller, q, p);
            let partial = product;
            blst_fp12_mul(&mut product, &partial, &miller);
        }
    }
    let mut result = blst_fp12::default();
    // SAFETY: valid input and output.
    Some(unsafe {
        blst_final_exp(&mut result, &product);
        blst_fp12_is_one(&result)
    })
}

pub fn map_fp_to_g1(fp: &[u8; 64]) -> Option<[u8; 128]> {
    let fp = fp_from_bytes(fp)?;
    let mut point = blst_p1::default();
    // SAFETY: a null second element asks for the plain map; blst clears the cofactor.
    unsafe { blst_map_to_g1(&mut point, &fp, core::ptr::null()) };
    Some(g1_to_bytes(&point))
}

pub fn map_fp2_to_g2(fp2: &[u8; 128]) -> Option<[u8; 256]> {
    let fp2 = fp2_from_bytes(fp2)?;
    let mut point = blst_p2::default();
    // SAFETY: as for G1.
    unsafe { blst_map_to_g2(&mut point, &fp2, core::ptr::null()) };
    Some(g2_to_bytes(&point))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_elements_at_or_above_the_modulus_are_rejected() {
        let mut element = [0u8; 64];
        element[16..].copy_from_slice(&MODULUS);
        assert!(fp_from_bytes(&element).is_none());
        element[63] -= 1;
        assert!(fp_from_bytes(&element).is_some());
        element[0] = 1;
        assert!(fp_from_bytes(&element).is_none());
    }

    #[test]
    fn infinity_is_the_identity_for_addition() {
        assert_eq!(g1_add(&[0; 128], &[0; 128]), Some([0; 128]));
        assert_eq!(g2_add(&[0; 256], &[0; 256]), Some([0; 256]));
        assert_eq!(pairing_check(&[0; 384]), Some(true));
        assert_eq!(pairing_check(&[]), None);
        assert_eq!(g1_msm(&[]), None);
    }
}
