//! BN254 (alt_bn128) arithmetic behind the ECADD, ECMUL and ECPAIRING precompiles.
//!
//! On x86-64 with BMI2 and ADX, G1 addition (`ECADD`), G1 scalar multiplication
//! (`ECMUL`), G2 subgroup checks, and pairing (`ECPAIRING`) all run on the
//! branch-free Montgomery assembly tower of `fields` (`Fe<true>` / `Fe2<true>`).
//! On other targets or CPUs without BMI2/ADX, the same algorithms fall back
//! cleanly to `ark-bn254` (`ADX = false`).

mod fields;
mod pairing;

#[cfg(not(feature = "std"))]
use alloc::vec::Vec;
use ark_bn254::{Fq, Fq2, G1Affine, G2Affine};
use ark_ec::AffineRepr;
use ark_ff::{AdditiveGroup, BigInt, Field, PrimeField, Zero};

use crate::CryptoError;
use fields::{Fe, Fe2};

/// An affine G1 point over `Fe<ADX>`; `None` is the point at infinity, encoded as `(0, 0)`.
type G1<const ADX: bool> = Option<(Fe<ADX>, Fe<ADX>)>;

/// Curve coefficient `b` of `y^2 = x^3 + b`.
const COEFF_B: Fq = ark_ff::MontFp!("3");

/// BN254 scalar field order `r` (`Fr::MODULUS`).
const FR_MODULUS: [u64; 4] = [
    0x43e1_f593_f000_0001,
    0x2833_e848_79b9_7091,
    0xb850_45b6_8181_585d,
    0x3064_4e72_e131_a029,
];

/// Decodes a 32-byte big-endian field element, rejecting values `>= p`.
#[inline]
fn decode_fq(bytes: &[u8]) -> Option<Fq> {
    let limbs = be_bytes_to_limbs(bytes)?;
    Fq::from_bigint(BigInt(limbs))
}

#[inline]
fn be_bytes_to_limbs(bytes: &[u8]) -> Option<[u64; 4]> {
    let bytes: &[u8; 32] = bytes.try_into().ok()?;
    let mut limbs = [0u64; 4];
    for (i, limb) in limbs.iter_mut().enumerate() {
        let start = 24 - 8 * i;
        let mut chunk = [0u8; 8];
        chunk.copy_from_slice(&bytes[start..start + 8]);
        *limb = u64::from_be_bytes(chunk);
    }
    Some(limbs)
}

#[inline]
fn encode_limbs(limbs: [u64; 4], out: &mut [u8]) {
    for (i, limb) in limbs.iter().enumerate() {
        let start = 24 - 8 * i;
        out[start..start + 8].copy_from_slice(&limb.to_be_bytes());
    }
}

#[cfg(test)]
#[inline]
fn encode_fq(value: &Fq, out: &mut [u8]) {
    encode_limbs(value.into_bigint().0, out);
}

/// Reduces a 256-bit big-endian scalar modulo `FR_MODULUS` into little-endian limbs.
/// Since `FR_MODULUS > 2^253`, any 256-bit scalar is below `6 * r`, so at most five
/// subtractions suffice (zero when `scalar < r`).
#[inline]
fn reduce_scalar_mod_r(bytes: &[u8; 32]) -> [u64; 4] {
    let mut k = [
        u64::from_be_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
        ]),
        u64::from_be_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]),
        u64::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]),
        u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
    ];
    if k[3] >= FR_MODULUS[3] {
        loop {
            let mut diff = [0u64; 4];
            let mut borrow = false;
            for i in 0..4 {
                let (d1, b1) = k[i].overflowing_sub(FR_MODULUS[i]);
                let (d2, b2) = d1.overflowing_sub(u64::from(borrow));
                diff[i] = d2;
                borrow = b1 | b2;
            }
            if borrow {
                break;
            }
            k = diff;
        }
    }
    k
}

/// Decodes a 64-byte `x || y` point on `Fe<ADX>`, checking that it lies on the curve.
/// G1 has cofactor 1, so every point on the curve is in the subgroup.
fn decode_g1_on<const ADX: bool>(bytes: &[u8]) -> Result<G1<ADX>, CryptoError> {
    let (Some(x_bytes), Some(y_bytes)) = (bytes.get(..32), bytes.get(32..64)) else {
        return Err(CryptoError::InvalidInput("G1 point must be 64 bytes"));
    };
    let (Some(x_limbs), Some(y_limbs)) = (be_bytes_to_limbs(x_bytes), be_bytes_to_limbs(y_bytes))
    else {
        return Err(CryptoError::InvalidInput("G1 point must be 64 bytes"));
    };
    if x_limbs == [0; 4] && y_limbs == [0; 4] {
        return Ok(None);
    }
    let (Some(x), Some(y)) = (
        Fe::<ADX>::from_limbs_checked(x_limbs),
        Fe::<ADX>::from_limbs_checked(y_limbs),
    ) else {
        return Err(CryptoError::InvalidPoint(
            "G1 coordinate exceeds field modulus",
        ));
    };
    if y.square() != x.square() * x + Fe::from_ark(COEFF_B) {
        return Err(CryptoError::InvalidPoint("G1 point not on curve"));
    }
    Ok(Some((x, y)))
}

fn decode_g1(bytes: &[u8]) -> Result<Option<(Fq, Fq)>, CryptoError> {
    if fields::adx_supported() {
        Ok(decode_g1_on::<true>(bytes)?.map(|(x, y)| (x.to_ark(), y.to_ark())))
    } else {
        Ok(decode_g1_on::<false>(bytes)?.map(|(x, y)| (x.to_ark(), y.to_ark())))
    }
}

fn encode_g1_on<const ADX: bool>(point: &G1<ADX>) -> [u8; 64] {
    let mut out = [0u8; 64];
    if let Some((x, y)) = point {
        encode_limbs(x.to_limbs(), &mut out[..32]);
        encode_limbs(y.to_limbs(), &mut out[32..]);
    }
    out
}

/// ECADD: `p1 + p2` for 64-byte encoded points.
pub(crate) fn g1_add(p1: &[u8], p2: &[u8]) -> Result<[u8; 64], CryptoError> {
    if fields::adx_supported() {
        g1_add_on::<true>(p1, p2)
    } else {
        g1_add_on::<false>(p1, p2)
    }
}

fn g1_add_on<const ADX: bool>(p1: &[u8], p2: &[u8]) -> Result<[u8; 64], CryptoError> {
    let a = decode_g1_on::<ADX>(p1)?;
    let b = decode_g1_on::<ADX>(p2)?;
    Ok(encode_g1_on(&add_affine(a, b)))
}

/// ECMUL: `k * p` for a 64-byte encoded point and a 32-byte big-endian scalar.
pub(crate) fn g1_mul(point: &[u8], scalar: &[u8]) -> Result<[u8; 64], CryptoError> {
    let Some(scalar_slice) = scalar.get(..32) else {
        return Err(CryptoError::InvalidInput("scalar must be 32 bytes"));
    };
    let scalar_arr: &[u8; 32] = scalar_slice
        .try_into()
        .map_err(|_| CryptoError::InvalidInput("scalar must be 32 bytes"))?;
    #[cfg(all(feature = "std", not(target_os = "zkvm")))]
    if let Some(encoded) = point
        .get(..64)
        .and_then(|bytes| <&[u8; 64]>::try_from(bytes).ok())
    {
        return if fields::adx_supported() {
            fast::g1_mul::<true>(encoded, scalar_arr)
        } else {
            fast::g1_mul::<false>(encoded, scalar_arr)
        };
    }
    if fields::adx_supported() {
        g1_mul_on::<true>(point, scalar)
    } else {
        g1_mul_on::<false>(point, scalar)
    }
}

fn g1_mul_on<const ADX: bool>(point: &[u8], scalar: &[u8]) -> Result<[u8; 64], CryptoError> {
    let Some(scalar_slice) = scalar.get(..32) else {
        return Err(CryptoError::InvalidInput("scalar must be 32 bytes"));
    };
    let scalar_arr: &[u8; 32] = scalar_slice
        .try_into()
        .map_err(|_| CryptoError::InvalidInput("scalar must be 32 bytes"))?;
    let Some((x, y)) = decode_g1_on::<ADX>(point)? else {
        return Ok([0u8; 64]);
    };
    // The group order is prime, so multiplying by `k` equals multiplying by `k mod r`.
    let k = reduce_scalar_mod_r(scalar_arr);
    if k == [0; 4] {
        return Ok([0u8; 64]);
    }
    if k == [1, 0, 0, 0] {
        let mut out = [0u8; 64];
        out.copy_from_slice(&point[..64]);
        return Ok(out);
    }
    // GLV pays a fixed cost for its table of odd multiples (two field inversions in
    // all), which a short scalar does not win back: for k = 2 double-and-add takes
    // 0.95 us against 3.3 us. The two break even at about 19 bits for dense scalars
    // (the worst case for double-and-add), so the cut-off at 16 bits leaves a margin.
    if is_small_scalar(&k) {
        return Ok(encode_g1_on(&mul_double_and_add(x, y, &k)));
    }
    Ok(encode_g1_on(&mul_glv(x, y, &k)))
}

#[inline]
fn is_small_scalar(k: &[u64; 4]) -> bool {
    k[1] == 0 && k[2] == 0 && k[3] == 0 && k[0] < (1u64 << SMALL_SCALAR_BITS)
}

/// Scalars up to this many bits go through double-and-add instead of GLV.
const SMALL_SCALAR_BITS: u32 = 16;

/// ECPAIRING: `true` when the product of the pairings of all pairs is one.
/// Each pair is a 64-byte G1 point and a 128-byte G2 point (imaginary parts
/// first, as the precompile encodes them).
pub(crate) fn pairing_check(pairs: &[(&[u8], &[u8])]) -> Result<bool, CryptoError> {
    let mut points = Vec::with_capacity(pairs.len());
    for (g1_bytes, g2_bytes) in pairs {
        let g1 = decode_g1(g1_bytes)?;
        let g2 = decode_g2(g2_bytes)?;
        // A pair with the identity on either side contributes one.
        let Some((x, y)) = g1 else {
            continue;
        };
        if g2.is_zero() {
            continue;
        }
        points.push((G1Affine::new_unchecked(x, y), g2));
    }
    match points.len() {
        0 => Ok(true),
        // One pair of non-identity points never pairs to one: the pairing is
        // bilinear and non-degenerate on groups of prime order r, so with P = aG and
        // Q = bH for generators G and H, e(P, Q) = e(G, H)^(ab) != 1 when a and b are
        // nonzero mod r. Both points were validated above.
        1 => Ok(false),
        _ => Ok(pairing::pairing_is_one(&points)),
    }
}

/// Decodes a 128-byte G2 point and checks that it lies on the twist and in the
/// prime-order subgroup.
fn decode_g2(bytes: &[u8]) -> Result<G2Affine, CryptoError> {
    let mut coordinates = [Fq::ZERO; 4];
    for (i, coordinate) in coordinates.iter_mut().enumerate() {
        let Some(chunk) = bytes.get(32 * i..32 * (i + 1)) else {
            return Err(CryptoError::InvalidInput("G2 point must be 128 bytes"));
        };
        *coordinate = decode_fq(chunk).ok_or(CryptoError::InvalidPoint(
            "G2 coordinate exceeds field modulus",
        ))?;
    }
    let [x_im, x_re, y_im, y_re] = coordinates;
    if x_im.is_zero() && x_re.is_zero() && y_im.is_zero() && y_re.is_zero() {
        return Ok(G2Affine::identity());
    }
    let point = G2Affine::new_unchecked(Fq2::new(x_re, x_im), Fq2::new(y_re, y_im));
    if !point.is_on_curve() {
        return Err(CryptoError::InvalidPoint("G2 point not on curve"));
    }
    if !g2_in_subgroup(&point) {
        return Err(CryptoError::InvalidPoint("G2 point not in subgroup"));
    }
    Ok(point)
}

/// BN254 seed `x0` (the curve parameter `u`).
const SEED: u64 = 4_965_661_367_192_848_881;

/// `(u + 9)^((p - 1) / 3)` and `(u + 9)^((p - 1) / 2)`, the coefficients of the
/// untwist-Frobenius-twist endomorphism psi on E'(Fq2).
const PSI_X: Fq2 = Fq2::new(
    ark_ff::MontFp!(
        "21575463638280843010398324269430826099269044274347216827212613867836435027261"
    ),
    ark_ff::MontFp!(
        "10307601595873709700152284273816112264069230130616436755625194854815875713954"
    ),
);
const PSI_Y: Fq2 = Fq2::new(
    ark_ff::MontFp!("2821565182194536844548159561693502659359617185244120367078079554186484126554"),
    ark_ff::MontFp!("3505843767911556378687030309984248845540243509899259641013678093033130930403"),
);

/// A point of the twist E'(Fq2) in Jacobian coordinates `(X/Z^2, Y/Z^3)` on the
/// field tower of `fields`; `Z = 0` is the identity. The formulas and their
/// special cases are those of `ark-ec`'s short Weierstrass `Projective`.
#[derive(Clone, Copy)]
struct G2Jacobian<const ADX: bool> {
    x: Fe2<ADX>,
    y: Fe2<ADX>,
    z: Fe2<ADX>,
}

impl<const ADX: bool> G2Jacobian<ADX> {
    const IDENTITY: Self = Self {
        x: Fe2::ONE,
        y: Fe2::ONE,
        z: Fe2::ZERO,
    };

    fn is_identity(&self) -> bool {
        self.z == Fe2::ZERO
    }

    /// `2 * self` (dbl-2009-l with a = 0). The identity doubles to itself, since
    /// `Z3 = 2 Y1 Z1`.
    fn double(&self) -> Self {
        let a = self.x.square();
        let b = self.y.square();
        let c = b.square();
        let d = ((self.x + b).square() - a - c).double();
        let e = a.double() + a;
        let x = e.square() - d.double();
        let y = e * (d - x) - c.double().double().double();
        let z = (self.y * self.z).double();
        Self { x, y, z }
    }

    /// `self + (x2, y2)` for an affine point other than the identity
    /// (madd-2007-bl).
    fn add_affine(&self, x2: Fe2<ADX>, y2: Fe2<ADX>) -> Self {
        if self.is_identity() {
            return Self {
                x: x2,
                y: y2,
                z: Fe2::ONE,
            };
        }
        let z1z1 = self.z.square();
        let u2 = x2 * z1z1;
        let s2 = y2 * self.z * z1z1;
        if self.x == u2 {
            // The same point (double it) or its negation (the sum is the identity).
            return if self.y == s2 {
                self.double()
            } else {
                Self::IDENTITY
            };
        }
        let h = u2 - self.x;
        let i = h.square().double().double();
        let j = h * i;
        let r = (s2 - self.y).double();
        let v = self.x * i;
        let x = r.square() - j - v.double();
        let y = r * (v - x) - (self.y * j).double();
        let z = (self.z * h).double();
        Self { x, y, z }
    }

    /// `self + other` (add-2007-bl).
    fn add(&self, other: &Self) -> Self {
        if self.is_identity() {
            return *other;
        }
        if other.is_identity() {
            return *self;
        }
        let z1z1 = self.z.square();
        let z2z2 = other.z.square();
        let u1 = self.x * z2z2;
        let u2 = other.x * z1z1;
        let s1 = self.y * other.z * z2z2;
        let s2 = other.y * self.z * z1z1;
        if u1 == u2 {
            return if s1 == s2 {
                self.double()
            } else {
                Self::IDENTITY
            };
        }
        let h = u2 - u1;
        let i = h.double().square();
        let j = h * i;
        let r = (s2 - s1).double();
        let v = u1 * i;
        let x = r.square() - j - v.double();
        let y = r * (v - x) - (s1 * j).double();
        let z = ((self.z + other.z).square() - z1z1 - z2z2) * h;
        Self { x, y, z }
    }

    /// Whether both coordinates represent the same point.
    fn same_point(&self, other: &Self) -> bool {
        if self.is_identity() || other.is_identity() {
            return self.is_identity() && other.is_identity();
        }
        let z1z1 = self.z.square();
        let z2z2 = other.z.square();
        self.x * z2z2 == other.x * z1z1 && self.y * (other.z * z2z2) == other.y * (self.z * z1z1)
    }

    /// psi(x, y) = (conj(x) * PSI_X, conj(y) * PSI_Y), applied to Jacobian
    /// coordinates (conjugation is a field automorphism, so Z is conjugated too).
    fn psi(&self) -> Self {
        Self {
            x: self.x.conjugate() * Fe2::from_ark(PSI_X),
            y: self.y.conjugate() * Fe2::from_ark(PSI_Y),
            z: self.z.conjugate(),
        }
    }
}

/// G2 membership for a point already on the twist, using
/// `[x0 + 1]P + psi([x0]P) + psi^2([x0]P) == psi^3([2 x0]P)` ("Fast subgroup
/// membership testing for G1, G2 and GT on pairing-friendly curves", Dai, Lin,
/// Zhao and Zhou, 2022, section 5.1). It needs one 63-bit scalar
/// multiplication instead of the 127-bit `[6 x0^2]P` of the generic check.
fn g2_in_subgroup(point: &G2Affine) -> bool {
    if fields::adx_supported() {
        g2_in_subgroup_on::<true>(point)
    } else {
        g2_in_subgroup_on::<false>(point)
    }
}

fn g2_in_subgroup_on<const ADX: bool>(point: &G2Affine) -> bool {
    let p = G2Jacobian {
        x: Fe2::from_ark(point.x),
        y: Fe2::from_ark(point.y),
        z: Fe2::ONE,
    };
    let x0_p = mul_by_seed::<ADX>(point);
    let psi_x0_p = x0_p.psi();
    let psi2_x0_p = psi_x0_p.psi();
    let lhs = x0_p.add(&p).add(&psi_x0_p).add(&psi2_x0_p);
    let rhs = psi2_x0_p.psi().double();
    lhs.same_point(&rhs)
}

/// `x0` in non-adjacent form, most significant digit first (24 non-zero digits
/// against 28 set bits).
const SEED_NAF: [i8; 64] = seed_naf();

const fn seed_naf() -> [i8; 64] {
    let mut little_endian = [0i8; 64];
    let mut k = SEED;
    let mut len = 0;
    // x0 < 2^63, so k + 1 cannot overflow and the NAF has at most 64 digits.
    while k != 0 {
        let digit: i8 = if k & 1 == 0 {
            0
        } else if k & 3 == 3 {
            k += 1;
            -1
        } else {
            k -= 1;
            1
        };
        little_endian[len] = digit;
        len += 1;
        k >>= 1;
    }
    let mut digits = [0i8; 64];
    let mut i = 0;
    while i < len {
        digits[64 - len + i] = little_endian[len - 1 - i];
        i += 1;
    }
    digits
}

/// `[x0]P` for a point other than the identity, with signed digits and mixed
/// additions of the affine `P` or `-P`.
fn mul_by_seed<const ADX: bool>(point: &G2Affine) -> G2Jacobian<ADX> {
    let (x, y) = (Fe2::from_ark(point.x), Fe2::from_ark(point.y));
    let negated_y = -y;
    let mut acc = G2Jacobian::IDENTITY;
    for digit in SEED_NAF {
        acc = acc.double();
        match digit {
            1 => acc = acc.add_affine(x, y),
            -1 => acc = acc.add_affine(x, negated_y),
            _ => {}
        }
    }
    acc
}

/// Affine addition with a single field inversion.
fn add_affine<const ADX: bool>(a: G1<ADX>, b: G1<ADX>) -> G1<ADX> {
    let (x1, y1) = match a {
        Some(point) => point,
        None => return b,
    };
    let (x2, y2) = match b {
        Some(point) => point,
        None => return a,
    };
    if x1 == x2 {
        if y1 != y2 || y1.is_zero() {
            // `p + (-p)`: the result is the point at infinity.
            return None;
        }
        return double_affine(x1, y1);
    }
    let lambda = (y2 - y1) * (x2 - x1).inverse()?;
    let x3 = lambda.square() - x1 - x2;
    let y3 = lambda * (x1 - x3) - y1;
    Some((x3, y3))
}

fn double_affine<const ADX: bool>(x: Fe<ADX>, y: Fe<ADX>) -> G1<ADX> {
    let x_squared = x.square();
    let numerator = x_squared.double() + x_squared;
    let lambda = numerator * y.double().inverse()?;
    let x3 = lambda.square() - x.double();
    let y3 = lambda * (x - x3) - y;
    Some((x3, y3))
}

/// A point in Jacobian coordinates `(X, Y, Z)` representing `(X/Z^2, Y/Z^3)`;
/// `Z = 0` is the point at infinity.
#[derive(Clone, Copy)]
struct Jacobian<const ADX: bool> {
    x: Fe<ADX>,
    y: Fe<ADX>,
    z: Fe<ADX>,
}

impl<const ADX: bool> Jacobian<ADX> {
    const INFINITY: Self = Self {
        x: Fe::ONE,
        y: Fe::ONE,
        z: Fe::ZERO,
    };

    fn from_affine(x: Fe<ADX>, y: Fe<ADX>) -> Self {
        Self { x, y, z: Fe::ONE }
    }

    fn is_infinity(&self) -> bool {
        self.z.is_zero()
    }

    /// Doubling for `a = 0` curves (dbl-2009-l).
    fn double(&self) -> Self {
        if self.is_infinity() {
            return *self;
        }
        let a = self.x.square();
        let b = self.y.square();
        let c = b.square();
        let d = ((self.x + b).square() - a - c).double();
        let e = a.double() + a;
        let f = e.square();
        let x3 = f - d.double();
        let y3 = e * (d - x3) - c.double().double().double();
        let z3 = (self.y * self.z).double();
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    /// Mixed addition with an affine point (madd-2007-bl).
    fn add_affine(&self, x2: Fe<ADX>, y2: Fe<ADX>) -> Self {
        if self.is_infinity() {
            return Self::from_affine(x2, y2);
        }
        let z1z1 = self.z.square();
        let u2 = x2 * z1z1;
        let s2 = y2 * self.z * z1z1;
        let h = u2 - self.x;
        let r = (s2 - self.y).double();
        if h.is_zero() {
            if r.is_zero() {
                return self.double();
            }
            return Self::INFINITY;
        }
        let hh = h.square();
        let i = hh.double().double();
        let j = h * i;
        let v = self.x * i;
        let x3 = r.square() - j - v.double();
        let y3 = r * (v - x3) - (self.y * j).double();
        let z3 = (self.z * h).double();
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    /// Full Jacobian addition (add-2007-bl), used only to build the table.
    fn add(&self, other: &Self) -> Self {
        if self.is_infinity() {
            return *other;
        }
        if other.is_infinity() {
            return *self;
        }
        let z1z1 = self.z.square();
        let z2z2 = other.z.square();
        let u1 = self.x * z2z2;
        let u2 = other.x * z1z1;
        let s1 = self.y * other.z * z2z2;
        let s2 = other.y * self.z * z1z1;
        let h = u2 - u1;
        let r = (s2 - s1).double();
        if h.is_zero() {
            if r.is_zero() {
                return self.double();
            }
            return Self::INFINITY;
        }
        let i = h.double().square();
        let j = h * i;
        let v = u1 * i;
        let x3 = r.square() - j - v.double();
        let y3 = r * (v - x3) - (s1 * j).double();
        let z3 = ((self.z + other.z).square() - z1z1 - z2z2) * h;
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn to_affine(self) -> G1<ADX> {
        let z_inv = self.z.inverse()?;
        let z_inv_squared = z_inv.square();
        Some((self.x * z_inv_squared, self.y * z_inv_squared * z_inv))
    }
}

/// Window width of the wNAF recoding: digits are odd and in `(-2^(W-1), 2^(W-1))`.
const WNAF_WIDTH: u32 = 5;
/// Number of odd multiples `P, 3P, ..., (2^(W-1) - 1)P` in a table.
const TABLE_SIZE: usize = 1 << (WNAF_WIDTH - 2);
/// GLV halves of a BN254 scalar are below 2^128; wNAF adds at most one digit.
const MAX_WNAF_DIGITS: usize = 130;

/// Scalar multiplication with the GLV endomorphism and interleaved wNAF.
fn mul_glv<const ADX: bool>(x: Fe<ADX>, y: Fe<ADX>, k: &[u64; 4]) -> G1<ADX> {
    let table = odd_multiples::<ADX, TABLE_SIZE>(x, y);
    let beta = Fe::<ADX>::from_ark(GLV_BETA);
    let beta_xs = table.map(|(px, _)| beta * px);
    mul_glv_with_table::<ADX, WNAF_WIDTH, TABLE_SIZE>(k, &table, &beta_xs)
}

/// Scalar multiplication with the GLV endomorphism and width-`WIDTH` interleaved wNAF
/// over a precomputed table of odd multiples `[P, 3P, ...]` and their `beta * x` images.
fn mul_glv_with_table<const ADX: bool, const WIDTH: u32, const TABLE: usize>(
    k: &[u64; 4],
    table: &[(Fe<ADX>, Fe<ADX>); TABLE],
    beta_xs: &[Fe<ADX>; TABLE],
) -> G1<ADX> {
    let Some(((k1_positive, k1), (k2_positive, k2))) = glv_split(k) else {
        // Unreachable for these lattice constants; keep a correct fallback.
        let (x, y) = table[0];
        return mul_double_and_add(x, y, k);
    };

    let mut digits1 = [0i8; MAX_WNAF_DIGITS];
    let mut digits2 = [0i8; MAX_WNAF_DIGITS];
    let len1 = wnaf::<WIDTH>(k1, &mut digits1);
    let len2 = wnaf::<WIDTH>(k2, &mut digits2);

    let mut acc = Jacobian::<ADX>::INFINITY;
    for i in (0..len1.max(len2)).rev() {
        acc = acc.double();
        let d1 = digits1[i];
        if d1 != 0 {
            let (px, py) = table[usize::from(d1.unsigned_abs() >> 1)];
            let negate = (d1 < 0) == k1_positive;
            acc = acc.add_affine(px, if negate { -py } else { py });
        }
        let d2 = digits2[i];
        if d2 != 0 {
            let idx = usize::from(d2.unsigned_abs() >> 1);
            let py = table[idx].1;
            let negate = (d2 < 0) == k2_positive;
            // phi(x, y) = (beta * x, y) maps the table for P to the table for phi(P).
            acc = acc.add_affine(beta_xs[idx], if negate { -py } else { py });
        }
    }
    acc.to_affine()
}

/// Plain double-and-add, for short scalars and in case the GLV split ever exceeds 128 bits.
fn mul_double_and_add<const ADX: bool>(x: Fe<ADX>, y: Fe<ADX>, k: &[u64; 4]) -> G1<ADX> {
    let mut acc = Jacobian::<ADX>::INFINITY;
    let mut started = false;
    for &limb in k.iter().rev() {
        if !started {
            if limb == 0 {
                continue;
            }
            let top = 63 - limb.leading_zeros();
            started = true;
            acc = Jacobian::from_affine(x, y);
            for bit in (0..top).rev() {
                acc = acc.double();
                if (limb >> bit) & 1 == 1 {
                    acc = acc.add_affine(x, y);
                }
            }
        } else {
            for bit in (0..64).rev() {
                acc = acc.double();
                if (limb >> bit) & 1 == 1 {
                    acc = acc.add_affine(x, y);
                }
            }
        }
    }
    acc.to_affine()
}

/// Babai rounding constants for the GLV lattice of `ark_bn254::g1::Config`:
/// `floor(2^256 * |n22| / r)` and `floor(2^256 * n12 / r)`. Rounding error only
/// changes which lattice vector is subtracted, so `k = k1 + lambda * k2 (mod r)`
/// holds exactly and both halves stay below 2^128.
const GLV_G1: [u64; 3] = [0x5398_fd03_00ff_6565, 0x4cce_f014_a773_d2d2, 0x2];
const GLV_G2: [u64; 2] = [0xd91d_232e_c7e0_b3d7, 0x2];
/// `|n11|`, `n12` and `|n22|` of the same lattice basis.
const GLV_N11: u128 = 0x6f4d_8248_eeb8_59fc_8211_bbeb_7d4f_1128;
const GLV_N12: u128 = 0x89d3_2568_94d2_13e3;
const GLV_N22: u128 = 0x6f4d_8248_eeb8_59fd_0be4_e154_1221_250b;
/// The cube root of unity in `Fq` with `(beta * x, y) = lambda * (x, y)` for the
/// `lambda` this lattice is built for. Pinned here instead of read from arkworks, so
/// the two cannot drift apart if a later arkworks release picks the other root.
const GLV_BETA: Fq = ark_ff::MontFp!(
    "21888242871839275220042445260109153167277707414472061641714758635765020556616"
);

/// Splits `k < r` into signed halves `(positive, |k1|), (positive, |k2|)` with
/// `k = k1 + lambda * k2 (mod r)`.
fn glv_split(k: &[u64; 4]) -> Option<((bool, u128), (bool, u128))> {
    let c1 = mul_high_256(k, &GLV_G1)?;
    let c2 = mul_high_256(k, &GLV_G2)?;
    // k1 = k - c1 * |n11| - c2 * n12, k2 = c1 * n12 - c2 * |n22|, both
    // computed modulo 2^256 and read back as two's complement.
    let k1 = sub_256(&sub_256(k, &mul_128(c1, GLV_N11)), &mul_128(c2, GLV_N12));
    let k2 = sub_256(&mul_128(c1, GLV_N12), &mul_128(c2, GLV_N22));
    Some((signed_128(&k1)?, signed_128(&k2)?))
}

/// `(a * b) >> 256` for a 256-bit `a`, if it fits in 128 bits.
fn mul_high_256(a: &[u64; 4], b: &[u64]) -> Option<u128> {
    let mut product = [0u64; 8];
    for (i, &ai) in a.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &bj) in b.iter().enumerate() {
            let t = u128::from(ai) * u128::from(bj) + u128::from(product[i + j]) + carry;
            product[i + j] = t as u64;
            carry = t >> 64;
        }
        product[i + b.len()] = carry as u64;
    }
    if product[6] != 0 || product[7] != 0 {
        return None;
    }
    Some(u128::from(product[4]) | (u128::from(product[5]) << 64))
}

/// Full 256-bit product of two 128-bit values.
fn mul_128(a: u128, b: u128) -> [u64; 4] {
    let (a0, a1) = (a as u64, (a >> 64) as u64);
    let (b0, b1) = (b as u64, (b >> 64) as u64);
    let p00 = u128::from(a0) * u128::from(b0);
    let p01 = u128::from(a0) * u128::from(b1);
    let p10 = u128::from(a1) * u128::from(b0);
    let p11 = u128::from(a1) * u128::from(b1);
    let mid = (p00 >> 64) + (p01 & u128::from(u64::MAX)) + (p10 & u128::from(u64::MAX));
    let high = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);
    [p00 as u64, mid as u64, high as u64, (high >> 64) as u64]
}

fn sub_256(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    let mut out = [0u64; 4];
    let mut borrow = false;
    for i in 0..4 {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(u64::from(borrow));
        out[i] = d2;
        borrow = b1 || b2;
    }
    out
}

/// Reads a two's complement 256-bit value as `(non_negative, magnitude)` if
/// the magnitude fits in 128 bits.
fn signed_128(value: &[u64; 4]) -> Option<(bool, u128)> {
    let negative = value[3] >> 63 == 1;
    let magnitude = if negative {
        sub_256(&[0; 4], value)
    } else {
        *value
    };
    if magnitude[2] != 0 || magnitude[3] != 0 {
        return None;
    }
    Some((
        !negative,
        u128::from(magnitude[0]) | (u128::from(magnitude[1]) << 64),
    ))
}

/// Writes the width-`WIDTH` NAF of `k` (least significant digit first)
/// and returns the number of digits.
fn wnaf<const WIDTH: u32>(mut k: u128, digits: &mut [i8; MAX_WNAF_DIGITS]) -> usize {
    let window_size: u128 = 1 << WIDTH;
    let half: u128 = 1 << (WIDTH - 1);
    // `k` is below 2^128 but adding back a negative digit can carry into
    // bit 128, so track that carry separately.
    let mut carry = false;
    let mut len = 0;
    while k != 0 || carry {
        let digit = if k & 1 == 1 {
            let window = k & (window_size - 1);
            if window >= half {
                let (sum, overflow) = k.overflowing_add(window_size - window);
                k = sum;
                carry |= overflow;
                // `window - window_size` is in `(-2^(W-1), 0)`.
                let magnitude = i8::try_from(window_size - window);
                debug_assert!(magnitude.is_ok(), "wNAF digit does not fit in i8");
                -magnitude.unwrap_or(0)
            } else {
                k -= window;
                let digit = i8::try_from(window);
                debug_assert!(digit.is_ok(), "wNAF digit does not fit in i8");
                digit.unwrap_or(0)
            }
        } else {
            0
        };
        digits[len] = digit;
        len += 1;
        k >>= 1;
        if carry {
            k |= 1 << 127;
            carry = false;
        }
    }
    len
}

/// Affine `[P, 3P, 5P, ..., (2*TABLE - 1)P]`, normalized with a single
/// inversion (Montgomery's trick).
fn odd_multiples<const ADX: bool, const TABLE: usize>(
    x: Fe<ADX>,
    y: Fe<ADX>,
) -> [(Fe<ADX>, Fe<ADX>); TABLE] {
    let base = Jacobian::from_affine(x, y);
    let double = base.double();
    let mut jacobian = [base; TABLE];
    for i in 1..TABLE {
        jacobian[i] = jacobian[i - 1].add(&double);
    }

    // A multiple of P can only be infinity if P has small order, which the
    // prime-order group rules out; fall back to per-point conversion anyway.
    debug_assert!(
        !jacobian.iter().any(Jacobian::is_infinity),
        "odd multiple of a G1 point is infinity"
    );
    if jacobian.iter().any(Jacobian::is_infinity) {
        let mut table = [(x, y); TABLE];
        for (entry, point) in table.iter_mut().zip(jacobian.iter()) {
            if let Some(affine) = point.to_affine() {
                *entry = affine;
            }
        }
        return table;
    }

    let mut prefix = [Fe::ONE; TABLE];
    let mut running = Fe::ONE;
    for (i, point) in jacobian.iter().enumerate() {
        prefix[i] = running;
        running = running * point.z;
    }
    let inv = running.inverse();
    debug_assert!(inv.is_some(), "product of nonzero z coordinates is zero");
    let mut inv = inv.unwrap_or(Fe::ZERO);
    let mut table = [(x, y); TABLE];
    for i in (0..TABLE).rev() {
        let z_inv = inv * prefix[i];
        inv = inv * jacobian[i].z;
        let z_inv_squared = z_inv.square();
        table[i] = (
            jacobian[i].x * z_inv_squared,
            jacobian[i].y * z_inv_squared * z_inv,
        );
    }
    table
}

/// Host-only ECMUL accelerators: a fixed-base GLV table for the generator `(1, 2)` and a
/// 64-slot per-thread cache of odd-multiple tables for repeated G1 points.
#[cfg(all(feature = "std", not(target_os = "zkvm")))]
mod fast {
    use std::{cell::RefCell, sync::OnceLock};

    use super::*;

    /// The generator `(1, 2)`, encoded as ECMUL takes it. A coordinate must be below the
    /// field modulus, so this is its only encoding.
    pub(super) const GENERATOR_BYTES: [u8; 64] = {
        let mut bytes = [0u8; 64];
        bytes[31] = 1;
        bytes[63] = 2;
        bytes
    };

    /// Windows of the generator's table: a GLV half is below 2^128, and its signed base-256
    /// digits take one more than its 16 bytes, for the last carry.
    pub(super) const GENERATOR_WINDOWS: usize = 17;
    /// Multiples of each window's base the table holds: `1..=128`, the magnitudes of signed
    /// base-256 digits.
    const GENERATOR_MULTIPLES: usize = 128;

    /// `d * 256^i * G` at `[i][d - 1]`, affine, for `i < 17` and `d` from 1 to 128: 136 KiB.
    pub(super) type GeneratorTable = [[(Fq, Fq); GENERATOR_MULTIPLES]; GENERATOR_WINDOWS];

    static GENERATOR_TABLE: OnceLock<Option<Box<GeneratorTable>>> = OnceLock::new();

    /// The generator's table, built at the first call; `None` if it could not be built,
    /// which a prime-order group rules out.
    pub(super) fn generator_table() -> Option<&'static GeneratorTable> {
        GENERATOR_TABLE
            .get_or_init(|| {
                if fields::adx_supported() {
                    build_generator_table::<true>()
                } else {
                    build_generator_table::<false>()
                }
            })
            .as_deref()
    }

    /// Builds [`GeneratorTable`]: each window's 128 multiples of its base by repeated mixed
    /// additions, and 256 times the base, the next window's, all normalized together.
    fn build_generator_table<const ADX: bool>() -> Option<Box<GeneratorTable>> {
        let mut table = vec![[(Fq::ZERO, Fq::ZERO); GENERATOR_MULTIPLES]; GENERATOR_WINDOWS];
        let mut base = (Fe::<ADX>::ONE, Fe::<ADX>::from_ark(Fq::from(2u64)));
        for window in table.iter_mut() {
            let mut points = [Jacobian::<ADX>::INFINITY; GENERATOR_MULTIPLES + 1];
            let mut multiple = Jacobian::from_affine(base.0, base.1);
            for point in points.iter_mut().take(GENERATOR_MULTIPLES) {
                *point = multiple;
                // The first addition is of the base to itself, which doubles it.
                multiple = multiple.add_affine(base.0, base.1);
            }
            points[GENERATOR_MULTIPLES] = points[GENERATOR_MULTIPLES - 1].double();
            let affine = batch_to_affine(&points)?;
            for (entry, (x, y)) in window.iter_mut().zip(&affine) {
                *entry = (x.to_ark(), y.to_ark());
            }
            base = *affine.last()?;
        }
        table.into_boxed_slice().try_into().ok()
    }

    /// The affine coordinates of `points` with one field inversion (Montgomery's trick);
    /// `None` when one of them is the point at infinity.
    fn batch_to_affine<const ADX: bool>(
        points: &[Jacobian<ADX>],
    ) -> Option<Vec<(Fe<ADX>, Fe<ADX>)>> {
        let mut prefix = Vec::with_capacity(points.len());
        let mut running = Fe::<ADX>::ONE;
        for point in points {
            if point.is_infinity() {
                return None;
            }
            prefix.push(running);
            running = running * point.z;
        }
        let mut inv = running.inverse()?;
        let mut affine = vec![(Fe::<ADX>::ZERO, Fe::<ADX>::ZERO); points.len()];
        for i in (0..points.len()).rev() {
            let z_inv = inv * prefix[i];
            inv = inv * points[i].z;
            let z_inv_squared = z_inv.square();
            affine[i] = (
                points[i].x * z_inv_squared,
                points[i].y * z_inv_squared * z_inv,
            );
        }
        Some(affine)
    }

    /// The signed base-256 digits of `k`, least significant first: each in `[-127, 128]`,
    /// with `k = sum(d_i * 256^i)` exactly. A byte above 128 becomes itself minus 256 and
    /// carries one into the next; the last digit is the final carry, 0 or 1.
    pub(super) fn signed_base256_digits(k: u128) -> [i16; GENERATOR_WINDOWS] {
        let mut digits = [0i16; GENERATOR_WINDOWS];
        let mut carry = 0i16;
        for (i, digit) in digits.iter_mut().take(GENERATOR_WINDOWS - 1).enumerate() {
            let value = i16::from((k >> (8 * i)) as u8) + carry;
            if value > 128 {
                *digit = value - 256;
                carry = 1;
            } else {
                *digit = value;
                carry = 0;
            }
        }
        digits[GENERATOR_WINDOWS - 1] = carry;
        digits
    }

    /// `k * G` from [`GeneratorTable`] via GLV split and signed base-256 digits (no doublings).
    fn mul_generator<const ADX: bool>(table: &GeneratorTable, k: &[u64; 4]) -> G1<ADX> {
        let Some(((k1_positive, k1), (k2_positive, k2))) = glv_split(k) else {
            return mul_double_and_add(Fe::<ADX>::ONE, Fe::<ADX>::from_ark(Fq::from(2u64)), k);
        };
        let beta = Fe::<ADX>::from_ark(GLV_BETA);
        let mut acc = Jacobian::<ADX>::INFINITY;
        for (half, positive, endomorphism) in [(k1, k1_positive, false), (k2, k2_positive, true)] {
            for (window, digit) in table.iter().zip(signed_base256_digits(half)) {
                if digit == 0 {
                    continue;
                }
                let (x, y) = window[usize::from(digit.unsigned_abs()) - 1];
                let (x, y) = (Fe::<ADX>::from_ark(x), Fe::<ADX>::from_ark(y));
                let x = if endomorphism { beta * x } else { x };
                let negate = (digit < 0) == positive;
                acc = acc.add_affine(x, if negate { -y } else { y });
            }
        }
        acc.to_affine()
    }

    /// Width of the wNAF a cached point's table serves: one more than an uncached point's,
    /// since a table built once serves every later multiplication of the point.
    const CACHED_WNAF_WIDTH: u32 = 6;
    /// Odd multiples `P, 3P, ..., 31P` a cached point keeps.
    const CACHED_TABLE_SIZE: usize = 1 << (CACHED_WNAF_WIDTH - 2);
    /// Slots of each thread's cache of points.
    const CACHE_SLOTS: usize = 64;

    /// A point a thread multiplied, as it was encoded, with its table of odd multiples and
    /// that table's x-coordinates times beta (see [`mul_glv_with_table`]).
    #[derive(Clone, Copy)]
    struct CachedPoint {
        filled: bool,
        encoded: [u8; 64],
        multiples: [(Fq, Fq); CACHED_TABLE_SIZE],
        beta_xs: [Fq; CACHED_TABLE_SIZE],
    }

    impl CachedPoint {
        const EMPTY: Self = Self {
            filled: false,
            encoded: [0; 64],
            multiples: [(Fq::ZERO, Fq::ZERO); CACHED_TABLE_SIZE],
            beta_xs: [Fq::ZERO; CACHED_TABLE_SIZE],
        };
    }

    thread_local! {
        /// Each thread's points, one per slot (see [`slot_of`]); a point takes the slot of
        /// the one before it there.
        static POINT_CACHE: RefCell<Vec<CachedPoint>> =
            RefCell::new(vec![CachedPoint::EMPTY; CACHE_SLOTS]);
    }

    /// The slot of the point encoded as `encoded`: the low bytes of both coordinates,
    /// mixed. Points chosen to share a slot only evict each other, which costs time, never
    /// a wrong product: a slot serves only the exact encoding it holds.
    pub(super) fn slot_of(encoded: &[u8; 64]) -> usize {
        let mut x = [0u8; 8];
        let mut y = [0u8; 8];
        x.copy_from_slice(&encoded[24..32]);
        y.copy_from_slice(&encoded[56..64]);
        let mixed = (u64::from_be_bytes(x) ^ u64::from_be_bytes(y).rotate_left(29))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (mixed >> (64 - CACHE_SLOTS.trailing_zeros())) as usize
    }

    /// The tables of the point encoded as `encoded`, if this thread's cache holds it.
    #[allow(clippy::type_complexity)]
    fn cached_tables<const ADX: bool>(
        slot: usize,
        encoded: &[u8; 64],
    ) -> Option<(
        [(Fe<ADX>, Fe<ADX>); CACHED_TABLE_SIZE],
        [Fe<ADX>; CACHED_TABLE_SIZE],
    )> {
        POINT_CACHE
            .try_with(|cache| {
                let cache = cache.try_borrow().ok()?;
                let entry = cache.get(slot)?;
                (entry.filled && entry.encoded == *encoded).then(|| {
                    (
                        entry
                            .multiples
                            .map(|(x, y)| (Fe::<ADX>::from_ark(x), Fe::<ADX>::from_ark(y))),
                        entry.beta_xs.map(Fe::<ADX>::from_ark),
                    )
                })
            })
            .ok()
            .flatten()
    }

    /// Keeps the tables of the point encoded as `encoded`, a point on the curve other than
    /// the point at infinity, in this thread's cache, in place of the point in its slot.
    fn remember<const ADX: bool>(
        slot: usize,
        encoded: &[u8; 64],
        multiples: &[(Fe<ADX>, Fe<ADX>); CACHED_TABLE_SIZE],
        beta_xs: &[Fe<ADX>; CACHED_TABLE_SIZE],
    ) {
        let _ = POINT_CACHE.try_with(|cache| {
            if let Ok(mut cache) = cache.try_borrow_mut()
                && let Some(entry) = cache.get_mut(slot)
            {
                *entry = CachedPoint {
                    filled: true,
                    encoded: *encoded,
                    multiples: multiples.map(|(x, y)| (x.to_ark(), y.to_ark())),
                    beta_xs: beta_xs.map(Fe::to_ark),
                };
            }
        });
    }

    #[cfg(test)]
    pub(super) fn is_cached(encoded: &[u8; 64]) -> bool {
        cached_tables::<false>(slot_of(encoded), encoded).is_some()
    }

    /// [`super::g1_mul`] of `encoded` and 32-byte `scalar` on backend `ADX`.
    pub(super) fn g1_mul<const ADX: bool>(
        encoded: &[u8; 64],
        scalar: &[u8; 32],
    ) -> Result<[u8; 64], CryptoError> {
        if *encoded == GENERATOR_BYTES {
            let k = reduce_scalar_mod_r(scalar);
            if k == [0; 4] {
                return Ok([0u8; 64]);
            }
            if k == [1, 0, 0, 0] {
                return Ok(*encoded);
            }
            let product = match generator_table() {
                Some(table) => mul_generator::<ADX>(table, &k),
                None => mul_glv(Fe::<ADX>::ONE, Fe::<ADX>::from_ark(Fq::from(2u64)), &k),
            };
            return Ok(encode_g1_on(&product));
        }
        let slot = slot_of(encoded);
        if let Some((multiples, beta_xs)) = cached_tables::<ADX>(slot, encoded) {
            let k = reduce_scalar_mod_r(scalar);
            if k == [0; 4] {
                return Ok([0u8; 64]);
            }
            if k == [1, 0, 0, 0] {
                return Ok(*encoded);
            }
            return Ok(encode_g1_on(&mul_glv_with_table::<
                ADX,
                CACHED_WNAF_WIDTH,
                CACHED_TABLE_SIZE,
            >(&k, &multiples, &beta_xs)));
        }
        let Some((x, y)) = decode_g1_on::<ADX>(encoded)? else {
            return Ok([0u8; 64]);
        };
        let k = reduce_scalar_mod_r(scalar);
        if k == [0; 4] {
            return Ok([0u8; 64]);
        }
        if k == [1, 0, 0, 0] {
            return Ok(*encoded);
        }
        if is_small_scalar(&k) {
            return Ok(encode_g1_on(&mul_double_and_add(x, y, &k)));
        }
        let multiples = odd_multiples::<ADX, CACHED_TABLE_SIZE>(x, y);
        let beta = Fe::<ADX>::from_ark(GLV_BETA);
        let beta_xs = multiples.map(|(px, _)| beta * px);
        remember::<ADX>(slot, encoded, &multiples, &beta_xs);
        Ok(encode_g1_on(&mul_glv_with_table::<
            ADX,
            CACHED_WNAF_WIDTH,
            CACHED_TABLE_SIZE,
        >(&k, &multiples, &beta_xs)))
    }
}

/// Field inversion; `None` for zero.
fn inverse(value: &Fq) -> Option<Fq> {
    if value.is_zero() {
        return None;
    }
    let inv = Fq::from_bigint(BigInt(safegcd::inverse(value.into_bigint().0)));
    debug_assert!(inv.is_some_and(|inv| inv * value == Fq::ONE));
    inv
}

/// Variable-time modular inversion modulo the BN254 base field prime using
/// Bernstein-Yang divsteps in batches of 62 ("safegcd", with the variable-time
/// batching from "Fast constant-time gcd computation and modular inversion",
/// Bernstein and Yang, 2019). The input is a public precompile argument, so
/// variable time is fine, and it is several times faster than the binary
/// extended Euclidean algorithm.
mod safegcd {
    const M62: u64 = u64::MAX >> 2;

    /// The modulus as five signed 62-bit limbs.
    const MODULUS: [i64; 5] = to_signed62([
        0x3c20_8c16_d87c_fd47,
        0x9781_6a91_6871_ca8d,
        0xb850_45b6_8181_585d,
        0x3064_4e72_e131_a029,
    ]);

    /// `MODULUS^-1 mod 2^62`.
    const MODULUS_INV62: u64 = inverse_mod_2_64(0x3c20_8c16_d87c_fd47) & M62;

    const fn inverse_mod_2_64(value: u64) -> u64 {
        // Newton iteration doubles the number of correct low bits each step,
        // starting from 3 correct bits for any odd value.
        let mut inv = value;
        let mut i = 0;
        while i < 5 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(value.wrapping_mul(inv)));
            i += 1;
        }
        inv
    }
    const fn to_signed62(a: [u64; 4]) -> [i64; 5] {
        [
            (a[0] & M62) as i64,
            ((a[0] >> 62 | a[1] << 2) & M62) as i64,
            ((a[1] >> 60 | a[2] << 4) & M62) as i64,
            ((a[2] >> 58 | a[3] << 6) & M62) as i64,
            (a[3] >> 56) as i64,
        ]
    }
    fn from_signed62(v: [i64; 5]) -> [u64; 4] {
        let v = v.map(|limb| limb as u64);
        [
            v[0] | v[1] << 62,
            v[1] >> 2 | v[2] << 60,
            v[2] >> 4 | v[3] << 58,
            v[3] >> 6 | v[4] << 56,
        ]
    }

    /// The 2x2 transition matrix of 62 divsteps, scaled by 2^62.
    struct Transition {
        u: i64,
        v: i64,
        q: i64,
        r: i64,
    }

    /// Returns `value^-1 mod p` for `0 < value < p`, as little-endian limbs.
    pub(super) fn inverse(value: [u64; 4]) -> [u64; 4] {
        let mut d = [0i64; 5];
        let mut e = [1i64, 0, 0, 0, 0];
        let mut f = MODULUS;
        let mut g = to_signed62(value);
        let mut len = 5usize;
        // eta = -delta, with delta starting at 1.
        let mut eta: i64 = -1;

        loop {
            let (t, next_eta) = divsteps_62(eta, f[0], g[0]);
            eta = next_eta;
            update_de(&mut d, &mut e, &t);
            update_fg(len, &mut f, &mut g, &t);

            if g[0] == 0 && g[1..len].iter().all(|&limb| limb == 0) {
                break;
            }

            // Shrink the working length once the top limbs of f and g are
            // both just sign extension.
            let fn_ = f[len - 1];
            let gn = g[len - 1];
            let not_shrinkable = len < 2 || (fn_ ^ (fn_ >> 63)) != 0 || (gn ^ (gn >> 63)) != 0;
            if !not_shrinkable {
                f[len - 2] |= fn_.wrapping_shl(62);
                g[len - 2] |= gn.wrapping_shl(62);
                len -= 1;
            }
        }

        // g is zero and f is +-gcd = +-1; d holds +-value^-1.
        from_signed62(normalize(d, f[len - 1]))
    }

    /// Runs 62 divsteps on the low 62 bits of `f` and `g` (both odd/any) and
    /// returns the transition matrix and the new eta.
    fn divsteps_62(mut eta: i64, f0: i64, g0: i64) -> (Transition, i64) {
        let (mut u, mut v, mut q, mut r): (u64, u64, u64, u64) = (1, 0, 0, 1);
        let mut f = f0 as u64;
        let mut g = g0 as u64;
        let mut i: u32 = 62;

        loop {
            // Count zeros only up to i with a sentinel bit.
            let zeros = (g | (u64::MAX << i)).trailing_zeros();
            // Each of those divsteps just halves g.
            g >>= zeros;
            u <<= zeros;
            v <<= zeros;
            eta -= i64::from(zeros);
            i -= zeros;
            if i == 0 {
                break;
            }
            let limit: u32;
            let mask: u64;

            let w: u64 = if eta < 0 {
                // Negate eta and replace (f, g) with (g, -f).
                eta = -eta;
                let tmp = f;
                f = g;
                g = tmp.wrapping_neg();
                let tmp = u;
                u = q;
                q = tmp.wrapping_neg();
                let tmp = v;
                v = r;
                r = tmp.wrapping_neg();
                // Cancel up to 6 bits of g, but no more than i, and no more
                // than eta + 1 before eta's sign flips again.
                limit = ((eta + 1) as u32).min(i);
                mask = (u64::MAX >> (64 - limit)) & 63;
                f.wrapping_mul(g)
                    .wrapping_mul(f.wrapping_mul(f).wrapping_sub(2))
                    & mask
            } else {
                // Cancel up to 4 bits of g.
                limit = ((eta + 1) as u32).min(i);
                mask = (u64::MAX >> (64 - limit)) & 15;
                let w0 = f.wrapping_add(((f.wrapping_add(1)) & 4) << 1);
                w0.wrapping_neg().wrapping_mul(g) & mask
            };
            g = g.wrapping_add(f.wrapping_mul(w));
            q = q.wrapping_add(u.wrapping_mul(w));
            r = r.wrapping_add(v.wrapping_mul(w));
        }

        (
            Transition {
                u: u as i64,
                v: v as i64,
                q: q as i64,
                r: r as i64,
            },
            eta,
        )
    }

    /// `[d, e] = t * [d, e] / 2^62 (mod p)`, keeping limbs in range.
    fn update_de(d: &mut [i64; 5], e: &mut [i64; 5], t: &Transition) {
        let (u, v, q, r) = (t.u, t.v, t.q, t.r);
        // Add multiples of the modulus so the low 62 bits become zero; start
        // with corrections for negative d and e.
        let sd = d[4] >> 63;
        let se = e[4] >> 63;
        let mut md = (u & sd).wrapping_add(v & se);
        let mut me = (q & sd).wrapping_add(r & se);

        let mut cd = i128::from(u) * i128::from(d[0]) + i128::from(v) * i128::from(e[0]);
        let mut ce = i128::from(q) * i128::from(d[0]) + i128::from(r) * i128::from(e[0]);

        md = md.wrapping_sub(
            (MODULUS_INV62
                .wrapping_mul(cd as u64)
                .wrapping_add(md as u64)
                & M62) as i64,
        );
        me = me.wrapping_sub(
            (MODULUS_INV62
                .wrapping_mul(ce as u64)
                .wrapping_add(me as u64)
                & M62) as i64,
        );

        cd += i128::from(MODULUS[0]) * i128::from(md);
        ce += i128::from(MODULUS[0]) * i128::from(me);
        cd >>= 62;
        ce >>= 62;

        for i in 1..5 {
            cd += i128::from(u) * i128::from(d[i]) + i128::from(v) * i128::from(e[i]);
            ce += i128::from(q) * i128::from(d[i]) + i128::from(r) * i128::from(e[i]);
            cd += i128::from(MODULUS[i]) * i128::from(md);
            ce += i128::from(MODULUS[i]) * i128::from(me);
            d[i - 1] = (cd as u64 & M62) as i64;
            e[i - 1] = (ce as u64 & M62) as i64;
            cd >>= 62;
            ce >>= 62;
        }
        d[4] = cd as i64;
        e[4] = ce as i64;
    }

    /// `[f, g] = t * [f, g] / 2^62` over the first `len` limbs.
    fn update_fg(len: usize, f: &mut [i64; 5], g: &mut [i64; 5], t: &Transition) {
        let (u, v, q, r) = (t.u, t.v, t.q, t.r);
        let mut cf = i128::from(u) * i128::from(f[0]) + i128::from(v) * i128::from(g[0]);
        let mut cg = i128::from(q) * i128::from(f[0]) + i128::from(r) * i128::from(g[0]);
        cf >>= 62;
        cg >>= 62;
        for i in 1..len {
            cf += i128::from(u) * i128::from(f[i]) + i128::from(v) * i128::from(g[i]);
            cg += i128::from(q) * i128::from(f[i]) + i128::from(r) * i128::from(g[i]);
            f[i - 1] = (cf as u64 & M62) as i64;
            g[i - 1] = (cg as u64 & M62) as i64;
            cf >>= 62;
            cg >>= 62;
        }
        f[len - 1] = cf as i64;
        g[len - 1] = cg as i64;
    }

    /// Maps `r` in `(-2p, p)` to `[0, p)`, negating first when `sign < 0`.
    fn normalize(mut r: [i64; 5], sign: i64) -> [i64; 5] {
        let m62 = (u64::MAX >> 2).cast_signed();
        let cond_add = r[4] >> 63;
        for (limb, modulus) in r.iter_mut().zip(MODULUS) {
            *limb += modulus & cond_add;
        }
        let cond_negate = sign >> 63;
        for limb in r.iter_mut() {
            *limb = (*limb ^ cond_negate) - cond_negate;
        }
        propagate(&mut r, m62);
        let cond_add = r[4] >> 63;
        for (limb, modulus) in r.iter_mut().zip(MODULUS) {
            *limb += modulus & cond_add;
        }
        propagate(&mut r, m62);
        r
    }

    fn propagate(r: &mut [i64; 5], m62: i64) {
        for i in 0..4 {
            r[i + 1] += r[i] >> 62;
            r[i] &= m62;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(feature = "std"))]
    use alloc::vec;
    use ark_bn254::{Fr, G2Projective};
    use ark_ec::{AffineRepr, CurveGroup, PrimeGroup};
    use ark_ff::BigInteger;
    use sha2::{Digest, Sha256};

    /// Deterministic pseudo-random 32-byte strings.
    fn random_bytes(seed: u64) -> [u8; 32] {
        Sha256::digest(seed.to_le_bytes()).into()
    }

    fn random_fq(seed: u64) -> Fq {
        Fq::from_be_bytes_mod_order(&random_bytes(seed))
    }

    fn random_point(seed: u64) -> ark_bn254::G1Affine {
        let k = Fr::from_be_bytes_mod_order(&random_bytes(seed ^ 0x5eed));
        (ark_bn254::G1Affine::generator() * k).into_affine()
    }

    fn ark_encode(p: &ark_bn254::G1Affine) -> [u8; 64] {
        if p.is_zero() {
            return [0u8; 64];
        }
        let mut out = [0u8; 64];
        encode_fq(&p.x, &mut out[..32]);
        encode_fq(&p.y, &mut out[32..]);
        out
    }

    #[test]
    fn inverse_matches_field_inverse() {
        for seed in 0..5000 {
            let a = random_fq(seed);
            assert_eq!(inverse(&a), a.inverse(), "seed {seed}");
        }
        for small in [1u64, 2, 3, 0xffff_ffff, u64::MAX] {
            let a = Fq::from(small);
            assert_eq!(inverse(&a), a.inverse());
        }
        let p_minus_one = -Fq::ONE;
        assert_eq!(inverse(&p_minus_one), p_minus_one.inverse());
        let p_minus_two = -Fq::from(2u64);
        assert_eq!(inverse(&p_minus_two), p_minus_two.inverse());
        // Powers of two around the 62-bit batch and 64-bit limb boundaries.
        for k in [61u64, 62, 63, 64, 124, 186, 248, 253] {
            let a = Fq::from(2u64).pow([k]);
            assert_eq!(inverse(&a), a.inverse(), "2^{k}");
        }
        assert_eq!(inverse(&Fq::ZERO), None);
    }

    #[test]
    fn add_matches_reference() {
        for seed in 0..500 {
            let a = random_point(seed);
            let b = random_point(seed + 10_000);
            let (ea, eb) = (ark_encode(&a), ark_encode(&b));
            assert_eq!(
                g1_add(&ea, &eb).unwrap(),
                ark_encode(&(a + b).into_affine())
            );
            assert_eq!(
                g1_add(&ea, &ea).unwrap(),
                ark_encode(&(a + a).into_affine())
            );
            assert_eq!(g1_add(&ea, &ark_encode(&(-a))).unwrap(), [0u8; 64]);
            assert_eq!(g1_add(&ea, &[0u8; 64]).unwrap(), ea);
            assert_eq!(g1_add(&[0u8; 64], &eb).unwrap(), eb);
        }
        assert_eq!(g1_add(&[0u8; 64], &[0u8; 64]).unwrap(), [0u8; 64]);
    }

    #[test]
    fn mul_matches_reference() {
        let mut scalars: Vec<[u8; 32]> = vec![[0u8; 32], [0xffu8; 32]];
        for small in [1u8, 2, 3, 15, 16, 17, 31, 32, 33] {
            let mut s = [0u8; 32];
            s[31] = small;
            scalars.push(s);
        }
        let mut r = [0u8; 32];
        r.copy_from_slice(&Fr::MODULUS.to_bytes_be());
        scalars.push(r);
        let mut r_minus_one = r;
        r_minus_one[31] -= 1;
        scalars.push(r_minus_one);
        let mut r_plus_one = r;
        r_plus_one[31] += 1;
        scalars.push(r_plus_one);
        // 2^16 - 1 and 2^16: either side of SMALL_SCALAR_BITS.
        let mut below_glv = [0u8; 32];
        below_glv[30..].copy_from_slice(&[0xff, 0xff]);
        scalars.push(below_glv);
        let mut above_glv = [0u8; 32];
        above_glv[29] = 1;
        scalars.push(above_glv);
        // 2^128 - 1 and 2^127: GLV half boundaries.
        let mut low_128 = [0u8; 32];
        low_128[16..].copy_from_slice(&[0xffu8; 16]);
        scalars.push(low_128);
        let mut bit_127 = [0u8; 32];
        bit_127[16] = 0x80;
        scalars.push(bit_127);
        for seed in 0..400 {
            scalars.push(random_bytes(seed + 1_000_000));
        }
        for (i, scalar) in scalars.iter().enumerate() {
            let p = random_point(u64::try_from(i).unwrap());
            let k = Fr::from_be_bytes_mod_order(scalar);
            let expected = ark_encode(&(p * k).into_affine());
            assert_eq!(
                g1_mul(&ark_encode(&p), scalar).unwrap(),
                expected,
                "scalar #{i}"
            );
        }
        assert_eq!(g1_mul(&[0u8; 64], &[0xffu8; 32]).unwrap(), [0u8; 64]);
    }

    #[test]
    fn wnaf_reconstructs_scalar() {
        for value in [0u128, 1, 15, 16, 31, 0xffff, u128::MAX >> 1, u128::MAX] {
            let mut digits = [0i8; MAX_WNAF_DIGITS];
            let len = wnaf::<WNAF_WIDTH>(value, &mut digits);
            // value == sum(digits[i] * 2^i)
            let mut total = num_like::Big::zero();
            for i in (0..len).rev() {
                total = total.shl1().add_i8(digits[i]);
                if digits[i] != 0 {
                    assert!(digits[i] % 2 != 0 && digits[i].unsigned_abs() < 16);
                }
            }
            assert_eq!(total, num_like::Big::from_u128(value), "value {value}");
        }
    }

    /// Minimal 192-bit signed accumulator for the wNAF check.
    mod num_like {
        #[derive(Debug, PartialEq, Eq, Clone, Copy)]
        pub struct Big(i128, u128); // value = hi * 2^128 + lo
        impl Big {
            pub fn zero() -> Self {
                Big(0, 0)
            }
            pub fn from_u128(v: u128) -> Self {
                Big(0, v)
            }
            pub fn shl1(self) -> Self {
                Big((self.0 << 1) | i128::from(self.1 >> 127 == 1), self.1 << 1)
            }
            pub fn add_i8(self, d: i8) -> Self {
                let d = i128::from(d);
                if d >= 0 {
                    let (lo, carry) = self.1.overflowing_add(d.unsigned_abs());
                    Big(self.0 + i128::from(carry), lo)
                } else {
                    let (lo, borrow) = self.1.overflowing_sub(d.unsigned_abs());
                    Big(self.0 - i128::from(borrow), lo)
                }
            }
        }
    }

    fn g2_encode(p: &G2Affine) -> [u8; 128] {
        let mut out = [0u8; 128];
        if p.is_zero() {
            return out;
        }
        encode_fq(&p.x.c1, &mut out[..32]);
        encode_fq(&p.x.c0, &mut out[32..64]);
        encode_fq(&p.y.c1, &mut out[64..96]);
        encode_fq(&p.y.c0, &mut out[96..]);
        out
    }

    #[test]
    fn mul_by_seed_matches_reference() {
        for seed in 0..200u64 {
            let k = Fr::from_be_bytes_mod_order(&random_bytes(seed + 6_000_000));
            let q = (G2Affine::generator() * k).into_affine();
            let expected = q.into_group().mul_bigint([SEED]);
            assert_eq!(to_ark(&mul_by_seed::<false>(&q)), expected);
            if fields::adx_supported() {
                assert_eq!(to_ark(&mul_by_seed::<true>(&q)), expected);
            }
        }
    }

    fn to_ark<const ADX: bool>(point: &G2Jacobian<ADX>) -> G2Projective {
        G2Projective::new_unchecked(point.x.to_ark(), point.y.to_ark(), point.z.to_ark())
    }

    fn from_ark<const ADX: bool>(point: &G2Projective) -> G2Jacobian<ADX> {
        G2Jacobian {
            x: Fe2::from_ark(point.x),
            y: Fe2::from_ark(point.y),
            z: Fe2::from_ark(point.z),
        }
    }

    /// Points on the twist from random x: almost never in the subgroup.
    fn twist_point(seed: u64) -> G2Affine {
        let mut seed = seed;
        loop {
            let x = Fq2::new(random_fq(seed + 8_000_000), random_fq(seed + 9_000_000));
            if let Some(point) = G2Affine::get_point_from_x_unchecked(x, seed.is_multiple_of(2)) {
                return point;
            }
            seed += 1_000;
        }
    }

    /// `r * h / q` for the prime factors `q = 10069` and `q = 5864401` of the G2
    /// cofactor `h = 2p - r`: multiplying a twist point by it leaves a point of order
    /// `q` (or the identity).
    const TORSION_SCALARS: [(u64, [u64; 8]); 2] = [
        (
            10069,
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
        ),
        (
            5_864_401,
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
        ),
    ];

    fn subgroup_check_matches<const ADX: bool>() {
        let h = G2Affine::generator();
        for seed in 0..200u64 {
            let k = Fr::from_be_bytes_mod_order(&random_bytes(seed + 7_000_000));
            let in_group = (h * k).into_affine();
            assert!(g2_in_subgroup_on::<ADX>(&in_group), "subgroup point {seed}");
            let off = twist_point(seed);
            assert_eq!(
                g2_in_subgroup_on::<ADX>(&off),
                off.is_in_correct_subgroup_assuming_on_curve(),
                "twist point {seed}"
            );
            // Points with a component of small order, alone and added to a
            // subgroup point.
            for (order, scalar) in TORSION_SCALARS {
                let torsion = off.mul_bigint(scalar);
                if torsion.is_zero() {
                    continue;
                }
                assert!(torsion.mul_bigint([order]).is_zero());
                for point in [torsion, torsion + in_group, torsion.double() - in_group] {
                    let point = point.into_affine();
                    assert_eq!(
                        g2_in_subgroup_on::<ADX>(&point),
                        point.is_in_correct_subgroup_assuming_on_curve(),
                        "order {order} component, seed {seed}"
                    );
                    assert!(!g2_in_subgroup_on::<ADX>(&point));
                }
            }
        }
    }

    #[test]
    fn g2_subgroup_check_matches_reference() {
        subgroup_check_matches::<false>();
        if fields::adx_supported() {
            subgroup_check_matches::<true>();
        }
    }

    /// The Jacobian formulas against arkworks, with scaled coordinates and the
    /// special cases (identity, equal points, opposite points).
    fn jacobian_matches<const ADX: bool>() {
        let h = G2Affine::generator();
        for seed in 0..100u64 {
            let p_affine = if seed % 2 == 0 {
                (h * Fr::from_be_bytes_mod_order(&random_bytes(seed + 12_000_000))).into_affine()
            } else {
                twist_point(seed + 13_000_000)
            };
            let q_affine = twist_point(seed + 14_000_000);
            // Scale P by a random Z to leave Z = 1.
            let z = Fq2::new(random_fq(seed + 15_000_000), random_fq(seed + 16_000_000));
            let (z2, z3) = (z.square(), z.square() * z);
            let p = G2Projective::new_unchecked(p_affine.x * z2, p_affine.y * z3, z);
            let q = q_affine.into_group();
            let identity = G2Projective::zero();
            let (ours_p, ours_q) = (from_ark::<ADX>(&p), from_ark::<ADX>(&q));
            let ours_identity = G2Jacobian::<ADX>::IDENTITY;
            let ours_neg_p = from_ark::<ADX>(&-p);

            assert_eq!(to_ark(&ours_p.double()), p.double());
            assert_eq!(to_ark(&ours_identity.double()), identity);
            assert_eq!(to_ark(&ours_p.add(&ours_q)), p + q);
            assert_eq!(to_ark(&ours_p.add(&ours_p)), p.double());
            assert_eq!(to_ark(&ours_p.add(&ours_neg_p)), identity);
            assert_eq!(to_ark(&ours_identity.add(&ours_p)), p);
            assert_eq!(to_ark(&ours_p.add(&ours_identity)), p);

            let (qx, qy) = (Fe2::from_ark(q_affine.x), Fe2::from_ark(q_affine.y));
            let (px, py) = (Fe2::from_ark(p_affine.x), Fe2::from_ark(p_affine.y));
            assert_eq!(to_ark(&ours_p.add_affine(qx, qy)), p + q_affine);
            assert_eq!(to_ark(&ours_p.add_affine(px, py)), p.double());
            assert_eq!(to_ark(&ours_p.add_affine(px, -py)), identity);
            assert_eq!(to_ark(&ours_identity.add_affine(qx, qy)), q);

            assert!(ours_p.same_point(&from_ark(&p_affine.into_group())));
            assert!(!ours_p.same_point(&ours_q));
            assert!(!ours_p.same_point(&ours_neg_p));
            assert!(!ours_p.same_point(&ours_identity));
            assert!(ours_identity.same_point(&ours_identity));
            assert_eq!(to_ark(&ours_p.psi()), psi_reference(&p));
        }
    }

    /// psi on arkworks' Jacobian coordinates, as the subgroup check used before.
    fn psi_reference(point: &G2Projective) -> G2Projective {
        let mut result = *point;
        result.x.conjugate_in_place();
        result.x *= PSI_X;
        result.y.conjugate_in_place();
        result.y *= PSI_Y;
        result.z.conjugate_in_place();
        result
    }

    #[test]
    fn g2_jacobian_matches_arkworks() {
        jacobian_matches::<false>();
        if fields::adx_supported() {
            jacobian_matches::<true>();
        }
    }

    #[test]
    fn single_pairs_are_not_one() {
        let g = ark_bn254::G1Affine::generator();
        let h = G2Affine::generator();
        for seed in 0..30u64 {
            let p =
                (g * Fr::from_be_bytes_mod_order(&random_bytes(seed + 20_000_000))).into_affine();
            let q =
                (h * Fr::from_be_bytes_mod_order(&random_bytes(seed + 21_000_000))).into_affine();
            assert_ne!(
                <ark_bn254::Bn254 as ark_ec::pairing::Pairing>::multi_pairing([p], [q]).0,
                ark_bn254::Fq12::ONE
            );
            let (e1, f1) = (ark_encode(&p), g2_encode(&q));
            assert!(!pairing_check(&[(&e1, &f1)]).unwrap());
            // Identity pairs around it do not change the answer.
            assert!(!pairing_check(&[(&[0u8; 64], &f1), (&e1, &f1), (&e1, &[0u8; 128])]).unwrap());
            // The other pairs are still validated.
            let mut bad = f1;
            bad[127] ^= 1;
            assert!(pairing_check(&[(&e1, &f1), (&[0u8; 64], &bad)]).is_err());
        }
    }

    #[test]
    fn pairing_check_matches_reference() {
        let g = ark_bn254::G1Affine::generator();
        let h = G2Affine::generator();
        for seed in 0..40u64 {
            let a = Fr::from_be_bytes_mod_order(&random_bytes(seed + 1));
            let b = Fr::from_be_bytes_mod_order(&random_bytes(seed + 2));
            // e(aG, bH) * e(-abG, H) == 1
            let p1 = (g * a).into_affine();
            let q1 = (h * b).into_affine();
            let p2 = (-(g * (a * b))).into_affine();
            let (e1, f1, e2, f2) = (
                ark_encode(&p1),
                g2_encode(&q1),
                ark_encode(&p2),
                g2_encode(&h),
            );
            assert!(pairing_check(&[(&e1, &f1), (&e2, &f2)]).unwrap());
            // Break it: e(aG, bH) alone is not one.
            assert!(!pairing_check(&[(&e1, &f1)]).unwrap());
            // Identity pairs are skipped.
            assert!(pairing_check(&[(&[0u8; 64], &f1), (&e1, &[0u8; 128])]).unwrap());
        }
        assert!(pairing_check(&[]).unwrap());
        // An on-curve G2 point outside the subgroup is rejected.
        let mut seed = 0u64;
        let off = loop {
            let x = Fq2::new(random_fq(seed + 11_000_000), random_fq(seed));
            if let Some(p) = G2Affine::get_point_from_x_unchecked(x, true)
                && !p.is_in_correct_subgroup_assuming_on_curve()
            {
                break p;
            }
            seed += 1;
        };
        let e1 = ark_encode(&g);
        assert!(pairing_check(&[(&e1, &g2_encode(&off))]).is_err());
    }

    #[test]
    fn rejects_invalid_points() {
        let mut bad = [0u8; 64];
        bad[31] = 1;
        bad[63] = 1;
        assert!(g1_add(&bad, &[0u8; 64]).is_err());
        assert!(g1_mul(&bad, &[1u8; 32]).is_err());
        // A short scalar is rejected even when the point is the identity.
        assert!(g1_mul(&[0u8; 64], &[]).is_err());
        let mut too_big = [0xffu8; 64];
        too_big[32..].copy_from_slice(&[0u8; 32]);
        assert!(g1_add(&too_big, &[0u8; 64]).is_err());
    }

    /// Reference G1 decoder matching `ark-bn254` semantics for differential testing.
    fn ark_decode_g1(bytes: &[u8]) -> Result<G1Affine, ()> {
        if bytes.len() < 64 {
            return Err(());
        }
        let x = decode_fq(&bytes[..32]).ok_or(())?;
        let y = decode_fq(&bytes[32..64]).ok_or(())?;
        if x.is_zero() && y.is_zero() {
            return Ok(G1Affine::identity());
        }
        let p = G1Affine::new_unchecked(x, y);
        if !p.is_on_curve() {
            return Err(());
        }
        Ok(p)
    }

    fn differential_g1_on<const ADX: bool>() {
        // 1. Exhaustive scalar boundary cases including GLV lambda boundaries.
        let mut special_scalars: Vec<[u8; 32]> = vec![[0u8; 32], [0xffu8; 32]];
        for small in [1u8, 2, 3, 4, 5, 7, 15, 16, 17, 31, 32, 33, 63, 64, 127, 255] {
            let mut s = [0u8; 32];
            s[31] = small;
            special_scalars.push(s);
        }
        let mut r_bytes = [0u8; 32];
        r_bytes.copy_from_slice(&Fr::MODULUS.to_bytes_be());
        // r - 2, r - 1, r, r + 1, 2r - 1, 2r, 2r + 1
        let r_u256 = ethereum_types::U256::from_big_endian(&r_bytes);
        for val in [
            r_u256 - 2,
            r_u256 - 1,
            r_u256,
            r_u256 + 1,
            r_u256 + 2,
            r_u256 * 2 - 1,
            r_u256 * 2,
            r_u256 * 2 + 1,
            r_u256 * 5,
            r_u256 * 5 - 1,
            ethereum_types::U256::MAX - 1,
            ethereum_types::U256::MAX,
            ethereum_types::U256::from(1u64 << 16) - 1,
            ethereum_types::U256::from(1u64 << 16),
            ethereum_types::U256::from(1u64 << 16) + 1,
            ethereum_types::U256::one() << 127,
            (ethereum_types::U256::one() << 128) - 1,
            ethereum_types::U256::one() << 128,
        ] {
            special_scalars.push(val.to_big_endian());
        }
        // Exact GLV endomorphism eigenvalue `lambda` satisfying `lambda^2 + lambda + 1 == 0 (mod r)`
        // and `[lambda]P == (GLV_BETA * x, y)`.
        let glv_lambda = ethereum_types::U256::from_str_radix(
            "30644e72e131a029048b6e193fd84104cc37a73fec2bc5e9b8ca0b2d36636f23",
            16,
        )
        .unwrap();
        for val in [
            glv_lambda - 1,
            glv_lambda,
            glv_lambda + 1,
            r_u256 - glv_lambda,
            r_u256 - glv_lambda - 1,
            r_u256 - glv_lambda + 1,
        ] {
            special_scalars.push(val.to_big_endian());
        }

        let generator = G1Affine::generator();
        let gen_enc = ark_encode(&generator);
        for (i, scalar) in special_scalars.iter().enumerate() {
            let k = Fr::from_be_bytes_mod_order(scalar);
            let expected = ark_encode(&(generator * k).into_affine());
            assert_eq!(
                g1_mul_on::<ADX>(&gen_enc, scalar).unwrap(),
                expected,
                "ADX={ADX} special scalar #{i}"
            );
            assert_eq!(
                g1_mul_on::<ADX>(&[0u8; 64], scalar).unwrap(),
                [0u8; 64],
                "ADX={ADX} infinity * special scalar #{i}"
            );
        }

        // 2. 10,000+ randomized valid points for g1_add_on and g1_mul_on + Fe::inverse checks.
        let mut p_cur = generator;
        let mut q_cur = (generator * Fr::from(0x1234_5678_9abc_def1u64)).into_affine();
        for i in 0..10_000u64 {
            let ep = ark_encode(&p_cur);
            let eq = ark_encode(&q_cur);

            // ECADD: P+Q, P+P, P+(-P), P+O, O+Q
            assert_eq!(
                g1_add_on::<ADX>(&ep, &eq).unwrap(),
                ark_encode(&(p_cur + q_cur).into_affine()),
                "ADX={ADX} add #{i}"
            );
            if i < 1_000 {
                assert_eq!(
                    g1_add_on::<ADX>(&ep, &ep).unwrap(),
                    ark_encode(&(p_cur + p_cur).into_affine()),
                    "ADX={ADX} double #{i}"
                );
                assert_eq!(
                    g1_add_on::<ADX>(&ep, &ark_encode(&(-p_cur))).unwrap(),
                    [0u8; 64],
                    "ADX={ADX} neg #{i}"
                );
                assert_eq!(g1_add_on::<ADX>(&ep, &[0u8; 64]).unwrap(), ep);
                assert_eq!(g1_add_on::<ADX>(&[0u8; 64], &eq).unwrap(), eq);
            }

            // ECMUL on randomized scalars (mix of full 256-bit, < r, small <= 16-bit)
            let scalar = if i % 10 == 0 {
                let mut s = [0u8; 32];
                let v = (i * 17 + 1) & 0xffff;
                s[30] = (v >> 8) as u8;
                s[31] = v as u8;
                s
            } else {
                random_bytes(i + 42_000_000)
            };
            let k = Fr::from_be_bytes_mod_order(&scalar);
            assert_eq!(
                g1_mul_on::<ADX>(&ep, &scalar).unwrap(),
                ark_encode(&(p_cur * k).into_affine()),
                "ADX={ADX} mul #{i}"
            );

            // Advance P, Q rapidly along curve via addition so 10,000 points are fast.
            let next_p = (p_cur + q_cur).into_affine();
            q_cur = (q_cur + generator).into_affine();
            p_cur = next_p;
        }

        // 3. Invalid inputs: x >= p, y >= p, off-curve points, short slices, invalid point with scalar == 0.
        let p_bytes = Fq::MODULUS.to_bytes_be();
        let mut x_eq_p = [0u8; 64];
        x_eq_p[..32].copy_from_slice(&p_bytes);
        let mut y_eq_p = [0u8; 64];
        y_eq_p[32..].copy_from_slice(&p_bytes);
        let mut x_gt_p = x_eq_p;
        x_gt_p[31] = x_gt_p[31].wrapping_add(1);
        let mut y_gt_p = y_eq_p;
        y_gt_p[63] = y_gt_p[63].wrapping_add(1);
        let mut zero_x = [0u8; 64];
        zero_x[63] = 1;
        let mut zero_y = [0u8; 64];
        zero_y[31] = 1;

        for bad in [
            &x_eq_p[..],
            &y_eq_p[..],
            &x_gt_p[..],
            &y_gt_p[..],
            &zero_x[..],
            &zero_y[..],
            &[][..],
            &[0u8; 63][..],
        ] {
            assert!(ark_decode_g1(bad).is_err());
            assert!(g1_add_on::<ADX>(bad, &[0u8; 64]).is_err());
            assert!(g1_add_on::<ADX>(&[0u8; 64], bad).is_err());
            assert!(g1_mul_on::<ADX>(bad, &[0u8; 32]).is_err());
            assert!(g1_mul_on::<ADX>(bad, &[1u8; 32]).is_err());
        }

        // 10,000 randomized invalid/arbitrary 64-byte inputs compared against ark-bn254 validity.
        for seed in 0..10_000u64 {
            let mut buf = [0u8; 64];
            buf[..32].copy_from_slice(&random_bytes(seed + 90_000_000));
            buf[32..].copy_from_slice(&random_bytes(seed + 91_000_000));
            let expected_ok = ark_decode_g1(&buf).is_ok();
            assert_eq!(
                g1_add_on::<ADX>(&buf, &[0u8; 64]).is_ok(),
                expected_ok,
                "ADX={ADX} random invalid add #{seed}"
            );
            assert_eq!(
                g1_mul_on::<ADX>(&buf, &[0u8; 32]).is_ok(),
                expected_ok,
                "ADX={ADX} random invalid mul #{seed}"
            );
        }

        // 4. Fe::<ADX>::inverse matches arkworks across 5,000 random values + edges.
        for seed in 0..5_000u64 {
            let a = random_fq(seed + 77_000_000);
            let fe = Fe::<ADX>::from_ark(a);
            assert_eq!(
                fe.inverse().map(Fe::to_ark),
                a.inverse(),
                "ADX={ADX} Fe::inverse #{seed}"
            );
        }
        assert_eq!(Fe::<ADX>::ZERO.inverse(), None);
        assert_eq!(Fe::<ADX>::ONE.inverse(), Some(Fe::<ADX>::ONE));
    }

    #[test]
    fn g1_differential_against_arkworks_portable_and_adx() {
        differential_g1_on::<false>();
        if fields::adx_supported() {
            differential_g1_on::<true>();
        }
    }

    #[cfg(all(feature = "std", not(target_os = "zkvm")))]
    fn boundary_and_random_scalars() -> Vec<[u8; 32]> {
        let mut scalars = vec![
            [0u8; 32],
            [0xff; 32],
            {
                let mut one = [0u8; 32];
                one[31] = 1;
                one
            },
            {
                let mut two = [0u8; 32];
                two[31] = 2;
                two
            },
            {
                let mut small = [0u8; 32];
                small[30] = 0xff;
                small[31] = 0xff;
                small
            },
            {
                let mut edge = [0u8; 32];
                edge[29] = 1;
                edge
            },
            {
                let mut r_bytes = [0u8; 32];
                encode_limbs(FR_MODULUS, &mut r_bytes);
                r_bytes
            },
            {
                let mut r_minus_1 = FR_MODULUS;
                r_minus_1[0] -= 1;
                let mut bytes = [0u8; 32];
                encode_limbs(r_minus_1, &mut bytes);
                bytes
            },
            {
                let mut r_plus_1 = FR_MODULUS;
                r_plus_1[0] += 1;
                let mut bytes = [0u8; 32];
                encode_limbs(r_plus_1, &mut bytes);
                bytes
            },
        ];
        for seed in 0..128u64 {
            scalars.push(random_bytes(seed + 51_000_000));
        }
        scalars
    }

    #[cfg(all(feature = "std", not(target_os = "zkvm")))]
    fn cached_products_match<const ADX: bool>(point: &G1Affine) {
        let encoded = ark_encode(point);
        for (i, scalar) in boundary_and_random_scalars().iter().enumerate() {
            let k = Fr::from_be_bytes_mod_order(scalar);
            assert_eq!(
                fast::g1_mul::<ADX>(&encoded, scalar).unwrap(),
                ark_encode(&(*point * k).into_affine()),
                "ADX={ADX} scalar #{i}"
            );
        }
        assert!(fast::is_cached(&encoded));
    }

    #[cfg(all(feature = "std", not(target_os = "zkvm")))]
    #[test]
    fn generator_table_and_cached_points_match_reference() {
        let g = G1Affine::generator();
        assert_eq!(ark_encode(&g), fast::GENERATOR_BYTES);
        for (i, scalar) in boundary_and_random_scalars().iter().enumerate() {
            let k = Fr::from_be_bytes_mod_order(scalar);
            let expected = ark_encode(&(g * k).into_affine());
            assert_eq!(
                fast::g1_mul::<false>(&fast::GENERATOR_BYTES, scalar).unwrap(),
                expected,
                "generator portable #{i}"
            );
            if fields::adx_supported() {
                assert_eq!(
                    fast::g1_mul::<true>(&fast::GENERATOR_BYTES, scalar).unwrap(),
                    expected,
                    "generator adx #{i}"
                );
            }
        }

        let long = random_bytes(52_000_000);
        let long_again = random_bytes(52_000_001);
        let mut seven = [0u8; 32];
        seven[31] = 7;
        let product = |point: &G1Affine, scalar: &[u8; 32]| {
            ark_encode(&(*point * Fr::from_be_bytes_mod_order(scalar)).into_affine())
        };

        for seed in 0..24u64 {
            let point = random_point(seed + 53_000_000);
            let encoded = ark_encode(&point);
            if !fast::is_cached(&encoded) {
                assert_eq!(g1_mul(&encoded, &seven).unwrap(), product(&point, &seven));
                assert!(!fast::is_cached(&encoded), "point #{seed}");
            }
            assert_eq!(g1_mul(&encoded, &long).unwrap(), product(&point, &long));
            assert!(fast::is_cached(&encoded), "point #{seed}");
            assert_eq!(
                g1_mul(&encoded, &long_again).unwrap(),
                product(&point, &long_again)
            );
            assert_eq!(g1_mul(&encoded, &seven).unwrap(), product(&point, &seven));
            assert_eq!(g1_mul(&encoded, &[0u8; 32]).unwrap(), [0u8; 64]);
        }

        cached_products_match::<false>(&random_point(54_000_000));
        if fields::adx_supported() {
            cached_products_match::<true>(&random_point(54_000_000));
            cached_products_match::<true>(&random_point(54_000_001));
            cached_products_match::<false>(&random_point(54_000_001));
        }

        // Two points sharing a cache slot evict each other without corrupting results.
        let first = random_point(55_000_000);
        let first_encoded = ark_encode(&first);
        let slot = fast::slot_of(&first_encoded);
        let second = (1..10_000u64)
            .map(|seed| random_point(seed + 55_000_000))
            .find(|candidate| {
                let encoded = ark_encode(candidate);
                encoded != first_encoded && fast::slot_of(&encoded) == slot
            })
            .expect("a point sharing the slot");
        let second_encoded = ark_encode(&second);
        assert_eq!(
            g1_mul(&first_encoded, &long).unwrap(),
            product(&first, &long)
        );
        assert!(fast::is_cached(&first_encoded));
        assert_eq!(
            g1_mul(&second_encoded, &long).unwrap(),
            product(&second, &long)
        );
        assert!(fast::is_cached(&second_encoded));
        assert!(!fast::is_cached(&first_encoded));
        assert_eq!(
            g1_mul(&first_encoded, &long_again).unwrap(),
            product(&first, &long_again)
        );
        assert!(fast::is_cached(&first_encoded));
        assert!(!fast::is_cached(&second_encoded));

        // Invalid points and infinity are never cached.
        let mut off_curve = [0u8; 64];
        off_curve[31] = 1;
        off_curve[63] = 1;
        let mut past_modulus = [0xffu8; 64];
        past_modulus[32..].copy_from_slice(&[0u8; 32]);
        for _ in 0..2 {
            assert!(g1_mul(&off_curve, &long).is_err());
            assert!(g1_mul(&off_curve, &[0u8; 32]).is_err());
            assert!(g1_mul(&past_modulus, &long).is_err());
            assert_eq!(g1_mul(&[0u8; 64], &long).unwrap(), [0u8; 64]);
        }
        assert!(!fast::is_cached(&off_curve));
        assert!(!fast::is_cached(&past_modulus));
        assert!(!fast::is_cached(&[0u8; 64]));
    }
}
