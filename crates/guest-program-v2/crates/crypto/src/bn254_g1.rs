//! ECADD and ECMUL (EIP-196) on ZisK's raw BN254 operations, an alternative path kept with its
//! tests and not linked (the guest calls ZisK's library routines): the points' codec and checks,
//! the sum on `syscall_bn254_curve_add` and `syscall_bn254_curve_dbl`, the product on zisklib's
//! `scalar_mul_bn254_c`. `zkvm_bn254_g1_add` and `zkvm_bn254_g1_mul` decode byte by byte and
//! check the curve with four products, which cost more than the addition itself.
//!
//! A point is two 32-byte big-endian coordinates, (0, 0) being the point at infinity; any other
//! must have both coordinates below p and satisfy y² = x³ + 3, or the call fails. The curve's
//! group has prime order (BN254's G1 is all of it), so no point on it has y = 0, and two finite
//! points with the same x are equal or opposite.
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use crate::modexp384::mul_add_mod;

type Fp = [u64; 4];

/// An affine point, little-endian limbs: ziskos's `SyscallPoint256`. All zero is the point at
/// infinity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct Point {
    pub(crate) x: Fp,
    pub(crate) y: Fp,
}

pub(crate) const INFINITY: Point = Point {
    x: [0; 4],
    y: [0; 4],
};

/// The base field's modulus.
const P: Fp = [
    0x3C20_8C16_D87C_FD47,
    0x9781_6A91_6871_CA8D,
    0xB850_45B6_8181_585D,
    0x3064_4E72_E131_A029,
];

/// ECADD of two encoded points; `None` when either is not a valid point.
///
/// Out of line, as is `mul`: inlined into `evm::precompiles::run`, the two reshape its frame and
/// dispatch, and every ECRECOVER call costs about 350 more under ziskemu.
#[inline(never)]
pub(crate) fn add(p1: &[u8; 64], p2: &[u8; 64]) -> Option<[u8; 64]> {
    let a = decode(p1)?;
    let b = decode(p2)?;
    let sum = if a == INFINITY {
        b
    } else if b == INFINITY {
        a
    } else {
        sum_of_finite(a, &b)
    };
    Some(encode(&sum))
}

/// `a + b` for two valid finite points.
fn sum_of_finite(mut a: Point, b: &Point) -> Point {
    if a.x != b.x {
        // SAFETY: two finite points on the curve with different x.
        unsafe { syscall::syscall_bn254_curve_add(&mut a, b) };
        a
    } else if a.y == b.y {
        // SAFETY: a finite point on the curve, whose y is not 0.
        unsafe { syscall::syscall_bn254_curve_dbl(&mut a) };
        a
    } else {
        INFINITY
    }
}

/// ECMUL of an encoded point by a 32-byte big-endian scalar, unreduced; `None` when the point
/// is not valid, whatever the scalar.
#[inline(never)]
pub(crate) fn mul(point: &[u8; 64], scalar: &[u8; 32]) -> Option<[u8; 64]> {
    let point = decode(point)?;
    if point == INFINITY {
        return Some([0; 64]);
    }
    let k = limbs(scalar);
    let mut product = INFINITY;
    // SAFETY: a finite point on the curve with canonical coordinates, 4 scalar limbs and a
    // separate output of 8.
    let at_infinity = unsafe {
        syscall::scalar_mul_bn254_c(
            (&raw const point).cast::<u64>(),
            k.as_ptr(),
            (&raw mut product).cast::<u64>(),
        )
    };
    Some(if at_infinity == 1 {
        [0; 64]
    } else {
        encode(&product)
    })
}

/// A point from its encoding: `None` when a coordinate is p or more, or the point is neither
/// (0, 0) nor on the curve.
pub(crate) fn decode(encoded: &[u8; 64]) -> Option<Point> {
    let (x, y) = encoded.split_at(32);
    let point = Point {
        x: limbs(x.try_into().ok()?),
        y: limbs(y.try_into().ok()?),
    };
    if !below_p(&point.x) || !below_p(&point.y) {
        return None;
    }
    (point == INFINITY || on_curve(&point)).then_some(point)
}

/// y² = x³ + 3, in three products: y·y, x·x and x²·x + 3.
fn on_curve(point: &Point) -> bool {
    let y_squared = mul_add_mod(&point.y, &point.y, &[0; 4], &P);
    let x_squared = mul_add_mod(&point.x, &point.x, &[0; 4], &P);
    y_squared == mul_add_mod(&x_squared, &point.x, &[3, 0, 0, 0], &P)
}

pub(crate) fn below_p(value: &Fp) -> bool {
    for (limb, modulus) in value.iter().zip(P).rev() {
        if *limb != modulus {
            return *limb < modulus;
        }
    }
    false
}

/// 32 big-endian bytes as little-endian limbs, a word at a time.
pub(crate) fn limbs(bytes: &[u8; 32]) -> Fp {
    let mut out = [0u64; 4];
    for (limb, word) in out.iter_mut().zip(bytes.as_chunks::<8>().0.iter().rev()) {
        *limb = u64::from_be_bytes(*word);
    }
    out
}

fn encode(point: &Point) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (coordinate, value) in out
        .as_chunks_mut::<32>()
        .0
        .iter_mut()
        .zip([&point.x, &point.y])
    {
        for (word, limb) in coordinate
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(value.iter().rev())
        {
            *word = limb.to_be_bytes();
        }
    }
    out
}

/// ziskos's C symbols, linked by `bin/zisk`, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// `p1 = p1 + p2`.
        pub fn syscall_bn254_curve_add(p1: *mut super::Point, p2: *const super::Point);
        pub fn syscall_bn254_curve_dbl(point: *mut super::Point);
        /// `[k]P` (k reduced inside) into `result` for a finite point on the curve with
        /// canonical coordinates; 1 when it is the point at infinity.
        pub fn scalar_mul_bn254_c(p: *const u64, k: *const u64, result: *mut u64) -> u8;
    }
}

/// What the ZisK operations compute, through the host arm, so the ZisK arm runs on the host in
/// tests. The models assert the operations' preconditions, so a test fails where ziskemu would
/// compute garbage.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
mod syscall {
    use super::{INFINITY, Point, decode, encode};
    use crate::{Crypto, HostCrypto};

    fn valid(point: &Point) -> Point {
        assert!(
            *point != INFINITY,
            "a BN254 operation on the point at infinity"
        );
        decode(&encode(point)).expect("a canonical point on the curve")
    }

    pub unsafe fn syscall_bn254_curve_add(sum: *mut Point, addend: *const Point) {
        // SAFETY: the caller passes two live points.
        let (p1, p2) = unsafe { (valid(&*sum), valid(&*addend)) };
        assert!(
            p1.x != p2.x,
            "bn254_curve_add of two points with the same x"
        );
        let total = HostCrypto
            .bn254_g1_add(&encode(&p1), &encode(&p2))
            .expect("valid points");
        // SAFETY: as above.
        unsafe { *sum = decode(&total).expect("a valid sum") };
    }

    pub unsafe fn syscall_bn254_curve_dbl(point: *mut Point) {
        // SAFETY: the caller passes a live point.
        let p = valid(unsafe { &*point });
        let sum = HostCrypto
            .bn254_g1_add(&encode(&p), &encode(&p))
            .expect("a valid point");
        // SAFETY: as above.
        unsafe { *point = decode(&sum).expect("a valid double") };
    }

    pub unsafe fn scalar_mul_bn254_c(p: *const u64, k: *const u64, result: *mut u64) -> u8 {
        // SAFETY: the caller passes 8 point limbs and 4 scalar limbs.
        let (p, k) = unsafe { (valid(&*p.cast::<Point>()), *k.cast::<[u64; 4]>()) };
        let mut scalar = [0u8; 32];
        for (word, limb) in scalar.as_chunks_mut::<8>().0.iter_mut().zip(k.iter().rev()) {
            *word = limb.to_be_bytes();
        }
        let product = HostCrypto
            .bn254_g1_mul(&encode(&p), &scalar)
            .expect("a valid point");
        let product = decode(&product).expect("a valid product");
        // SAFETY: the caller passes 8 writable limbs.
        unsafe { *result.cast::<Point>() = product };
        u8::from(product == INFINITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Crypto, HostCrypto};

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn scalar(limbs: [u64; 4]) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (word, limb) in out
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(limbs.iter().rev())
        {
            *word = limb.to_be_bytes();
        }
        out
    }

    fn random_scalar(state: &mut u64) -> [u8; 32] {
        scalar([next(state), next(state), next(state), next(state)])
    }

    /// The generator (1, 2).
    fn generator() -> [u8; 64] {
        let mut out = [0u8; 64];
        out[31] = 1;
        out[63] = 2;
        out
    }

    /// `[k]G` through the host arm.
    fn multiple(k: &[u8; 32]) -> [u8; 64] {
        HostCrypto
            .bn254_g1_mul(&generator(), k)
            .expect("a valid point")
    }

    fn negated(point: &[u8; 64]) -> [u8; 64] {
        if *point == [0; 64] {
            return *point;
        }
        let mut y = [0u64; 4];
        let mut borrow = false;
        let value = limbs(point[32..].try_into().expect("32 bytes"));
        for ((out, modulus), limb) in y.iter_mut().zip(P).zip(value) {
            let (difference, first) = modulus.overflowing_sub(limb);
            let (difference, second) = difference.overflowing_sub(u64::from(borrow));
            *out = difference;
            borrow = first || second;
        }
        let mut out = *point;
        out[32..].copy_from_slice(&encode(&Point { x: [0; 4], y })[32..]);
        out
    }

    /// The order of the group.
    const R: [u64; 4] = [
        0x43E1_F593_F000_0001,
        0x2833_E848_79B9_7091,
        0xB850_45B6_8181_585D,
        0x3064_4E72_E131_A029,
    ];

    /// Encodings that are not points: a coordinate at or above p (one a valid point's x plus p),
    /// and points off the curve, among them (0, y) for y ≠ 0 and a finite point with y = 0.
    fn invalid(point: &[u8; 64]) -> Vec<[u8; 64]> {
        let mut out = Vec::new();
        let p_bytes = encode(&Point { x: P, y: P });
        let mut x_at_p = *point;
        x_at_p[..32].copy_from_slice(&p_bytes[..32]);
        let mut y_at_p = *point;
        y_at_p[32..].copy_from_slice(&p_bytes[32..]);
        let mut all_ones = *point;
        all_ones[..32].fill(0xff);
        out.extend([x_at_p, y_at_p, all_ones]);
        // x + p and y + p, below 2^256 since p < 2^255: the same point, not reduced.
        for half in [0, 32] {
            let value = limbs(point[half..half + 32].try_into().expect("32 bytes"));
            let mut lifted = [0u64; 4];
            let mut carry = false;
            for ((out, limb), modulus) in lifted.iter_mut().zip(value).zip(P) {
                let (sum, first) = limb.overflowing_add(modulus);
                let (sum, second) = sum.overflowing_add(u64::from(carry));
                *out = sum;
                carry = first || second;
            }
            assert!(!carry);
            let mut unreduced = *point;
            unreduced[half..half + 32].copy_from_slice(
                &encode(&Point {
                    x: lifted,
                    y: [0; 4],
                })[..32],
            );
            out.push(unreduced);
        }
        let mut off = *point;
        off[63] ^= 1;
        let mut zero_x = [0u8; 64];
        zero_x[63] = 1;
        let mut zero_y = *point;
        zero_y[32..].fill(0);
        out.extend([off, zero_x, zero_y]);
        out
    }

    #[test]
    fn add_matches_the_host_arm() {
        let mut state = 0x31_u64;
        let mut points = vec![generator(), [0; 64]];
        points.extend((0..12).map(|_| multiple(&random_scalar(&mut state))));
        let opposite = negated(&points[2]);
        points.push(opposite);
        for a in &points {
            for b in points.iter().chain([a, &negated(a)]) {
                let expected = HostCrypto.bn254_g1_add(a, b);
                assert!(expected.is_some());
                assert_eq!(add(a, b), expected);
            }
        }
        // P + P doubles, P + (-P) is the point at infinity.
        let p = points[3];
        assert_eq!(add(&p, &p), HostCrypto.bn254_g1_add(&p, &p));
        assert_eq!(add(&p, &negated(&p)), Some([0; 64]));
        for bad in invalid(&p) {
            for other in [p, [0; 64]] {
                assert_eq!(HostCrypto.bn254_g1_add(&bad, &other), None);
                assert_eq!(add(&bad, &other), None);
                assert_eq!(add(&other, &bad), None);
            }
        }
    }

    #[test]
    fn mul_matches_the_host_arm() {
        let mut state = 0x47_u64;
        let mut r_minus_one = R;
        r_minus_one[0] -= 1;
        let mut r_plus_one = R;
        r_plus_one[0] += 1;
        let mut scalars = vec![
            scalar([0; 4]),
            scalar([1, 0, 0, 0]),
            scalar([2, 0, 0, 0]),
            scalar(r_minus_one),
            scalar(R),
            scalar(r_plus_one),
            [0xff; 32],
        ];
        scalars.extend((0..8).map(|_| random_scalar(&mut state)));
        let mut points = vec![generator(), [0; 64]];
        points.extend((0..4).map(|_| multiple(&random_scalar(&mut state))));
        for point in &points {
            for k in &scalars {
                let expected = HostCrypto.bn254_g1_mul(point, k);
                assert!(expected.is_some());
                assert_eq!(mul(point, k), expected, "{point:x?} {k:x?}");
            }
        }
        for bad in invalid(&points[2]) {
            for k in &scalars {
                assert_eq!(HostCrypto.bn254_g1_mul(&bad, k), None);
                assert_eq!(mul(&bad, k), None);
            }
        }
    }

    #[test]
    fn decode_and_encode_round_trip() {
        let mut state = 0x5_u64;
        for _ in 0..50 {
            let point = multiple(&random_scalar(&mut state));
            let decoded = decode(&point).expect("a valid point");
            assert_eq!(encode(&decoded), point);
        }
        assert_eq!(decode(&[0; 64]), Some(INFINITY));
    }
}
