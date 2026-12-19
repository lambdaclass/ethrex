//! Eight secp256k1 public key recoveries side by side on AVX-512 IFMA.
//!
//! [`recover_signers_batch_avx512`] gives, for every signature, what
//! [`Crypto::recover_signer`] gives: the same signer or the same error. It recovers eight
//! signatures at a time, one per lane of 512-bit registers, on CPUs with AVX-512F, AVX-512 IFMA
//! and AVX-512VL. Release binaries are built without AVX-512, so the kernel enables those
//! features itself and runs only after [`is_available`] has found them at runtime.
//!
//! ## One group of eight signatures
//!
//! 1. Scalar checks. A lane whose `r` is zero or not below the curve order `n`, whose `s` is
//!    zero or above `n / 2`, or whose recovery id is neither 0 nor 1 is recovered by the
//!    scalar path, which returns its exact error; the valid dummy signature `r = s = z = 1`,
//!    `v = 0` takes its place in the lanes. Groups of fewer than [`MIN_LANES`] signatures are
//!    recovered by the scalar path; larger ones short of eight are padded with the dummy.
//! 2. One inversion modulo `n` gives the eight `1 / r` (Montgomery's trick), then
//!    `u1 = -z / r` and `u2 = s / r`. Each is split with the curve's endomorphism into
//!    `u = k_a + k_b * lambda (mod n)`, two signed halves below 2^128, and the halves are
//!    recoded into signed digits.
//! 3. `R = (r, y)` comes from a square root of `r^3 + 7`, checked by squaring it back; a lane
//!    whose `r` is no point's x coordinate goes to the scalar path.
//! 4. `Q = k1a*G + k1b*phi(G) + k2a*R + k2b*phi(R)`, where `phi(x, y) = (beta*x, y)` is
//!    `lambda` times the point, in one Horner loop over [`R_WINDOWS`] four-bit windows: four
//!    doublings per window, then one mixed addition per scalar with a nonzero digit. `R` and
//!    `phi(R)` are added from tables of their multiples 1..=8, built per group and made affine
//!    with one inversion; `G` and `phi(G)` from static tables of their multiples 1..=128, with
//!    eight-bit digits, every second window.
//! 5. One inversion makes the eight `Q` affine, and they are hashed eight at a time.
//!
//! The inputs are public, so the digits index the tables directly. No lane ever produces a
//! result from an exceptional case: an addition whose operands share an x coordinate (it
//! would need a doubling, or give the point at infinity), a result at infinity, or a value
//! about to be inverted that is zero sends its lane to the scalar path, which handles every
//! case.
//!
//! ## Field arithmetic
//!
//! An element of `F_p` is five limbs in radix 2^52, one register per limb and one element per
//! lane. Every operation takes and returns limbs 0..=3 below 2^52 and limb 4 at most 2^48: a
//! value below `2^256 + 2^208`, not necessarily below `p`. IFMA multiplies read only the low 52
//! bits of each operand, so this bound is what keeps them exact. Products are reduced with
//! `2^256 = C (mod p)`, `C = 2^32 + 977`: the columns at 2^260 and above fold back multiplied
//! by `16 * C`, and what is left above 2^256 folds back multiplied by `C`.

use core::arch::x86_64::*;
use std::sync::OnceLock;

use ethereum_types::Address;

use crate::{
    NativeCrypto,
    provider::{Crypto, CryptoError},
    safegcd::Modulus,
};

// ---------------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------------

/// A 256-bit number as little-endian 64-bit limbs.
type U256 = [u64; 4];

const ZERO: U256 = [0; 4];
const ONE: U256 = [1, 0, 0, 0];

/// The field prime `p = 2^256 - 2^32 - 977`.
const P: U256 = [
    0xffff_fffe_ffff_fc2f,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
];
/// The curve order `n`.
const N: U256 = [
    0xbfd2_5e8c_d036_4141,
    0xbaae_dce6_af48_a03b,
    0xffff_ffff_ffff_fffe,
    0xffff_ffff_ffff_ffff,
];
/// `n / 2`, the largest `s` a signature may have (EIP-2).
const N_HALF: U256 = [
    0xdfe9_2f46_681b_20a0,
    0x5d57_6e73_57a4_501d,
    0xffff_ffff_ffff_ffff,
    0x7fff_ffff_ffff_ffff,
];
/// A cube root of unity modulo `p`: `(beta * x, y)` is `lambda` times `(x, y)`.
const BETA: U256 = [
    0xc139_6c28_7195_01ee,
    0x9cf0_4975_12f5_8995,
    0x6e64_479e_ac34_34e9,
    0x7ae9_6a2b_657c_0710,
];
/// The cube root of unity modulo `n` that goes with [`BETA`].
const LAMBDA: U256 = [
    0xdf02_967c_1b23_bd72,
    0x122e_22ea_2081_6678,
    0xa526_1c02_8812_645a,
    0x5363_ad4c_c05c_30e0,
];
/// `round(2^384 * b2 / n)` and `round(2^384 * (-b1) / n)` for the short lattice basis
/// `(a1, b1), (a2, b2)` of the endomorphism's kernel, and the negated `b1` and `b2`: the
/// constants of the standard secp256k1 scalar split.
const G1: U256 = [
    0xe893_209a_45db_b031,
    0x3daa_8a14_71e8_ca7f,
    0xe86c_90e4_9284_eb15,
    0x3086_d221_a7d4_6bcd,
];
const G2: U256 = [
    0x1571_b4ae_8ac4_7f71,
    0x2212_08ac_9df5_06c6,
    0x6f54_7fa9_0abf_e4c4,
    0xe443_7ed6_010e_8828,
];
const MINUS_B1: U256 = [0x6f54_7fa9_0abf_e4c3, 0xe443_7ed6_010e_8828, 0, 0];
const MINUS_B2: U256 = [
    0xd765_cda8_3db1_562c,
    0x8a28_0ac5_0774_346d,
    0xffff_ffff_ffff_fffe,
    0xffff_ffff_ffff_ffff,
];

/// The low 52 and 48 bits.
const M52: u64 = (1 << 52) - 1;
const M48: u64 = (1 << 48) - 1;
/// `p = 2^256 - C`.
const C: u64 = 0x1_0000_03d1;
/// `16 * C`: a column at 2^260 folds back to 2^0 multiplied by this.
const C16: u64 = 0x10_0000_3d10;
/// `2p` in five limbs, each at least the largest limb of an element, so an element is
/// subtracted from it limb by limb without a borrow.
const TWO_P_52: [u64; 5] = [
    0x1f_fffd_ffff_f85e,
    0x1f_ffff_ffff_fffe,
    0x1f_ffff_ffff_fffe,
    0x1f_ffff_ffff_fffe,
    0x1_ffff_ffff_fffe,
];
const ONE_52: [u64; 5] = [1, 0, 0, 0, 0];
const SEVEN_52: [u64; 5] = [7, 0, 0, 0, 0];
const BETA_52: [u64; 5] = [
    0x96c28719501ee,
    0x7512f58995c13,
    0xc3434e99cf049,
    0x7106e64479ea,
    0x7ae96a2b657c,
];
/// The generator, which stands in for `R` in lanes whose `r` is no point's x coordinate.
const GX_52: [u64; 5] = [
    0x2815b16f81798,
    0xdb2dce28d959f,
    0xe870b07029bfc,
    0xbbac55a06295c,
    0x79be667ef9dc,
];
const GY_52: [u64; 5] = [
    0x7d08ffb10d4b8,
    0x48a68554199c4,
    0xe1108a8fd17b4,
    0xc4655da4fbfc0,
    0x483ada7726a3,
];

/// Four-bit windows over the halves of `u2`: 32 cover 128 bits, and the last takes the carry
/// signed recoding leaves, as a half can exceed 2^127.
const R_WINDOWS: usize = 33;
/// Eight-bit windows over the halves of `u1`, likewise.
const G_WINDOWS: usize = 17;
/// Entries of the tables of `R` and `phi(R)`: four-bit digits are in -7..=8. Entry 0 is read
/// for zero digits, whose result is discarded.
const R_TABLE_LEN: usize = 9;
/// Entries of the static tables of `G` and `phi(G)`: eight-bit digits are in -127..=128.
const G_TABLE_LEN: usize = 129;
/// Fewest signatures a group sends to the lanes: smaller groups cost more padded than one by
/// one.
const MIN_LANES: usize = 3;

/// Inverters modulo `p` and `n`, for the one inversion each batch inversion makes.
static INVERSE_P: Modulus = Modulus::new(P);
static INVERSE_N: Modulus = Modulus::new(N);
/// Multipliers modulo `p` and `n`.
static MONT_P: Montgomery = Montgomery::new(P);
static MONT_N: Montgomery = Montgomery::new(N);

// ---------------------------------------------------------------------------------------------
// Scalar 256-bit arithmetic
// ---------------------------------------------------------------------------------------------

const fn less_than(a: &U256, b: &U256) -> bool {
    let mut i = 4;
    while i > 0 {
        i -= 1;
        if a[i] != b[i] {
            return a[i] < b[i];
        }
    }
    false
}

const fn add_carry(a: &U256, b: &U256) -> (U256, bool) {
    let mut out = [0u64; 4];
    let mut carry = false;
    let mut i = 0;
    while i < 4 {
        let (sum, first) = a[i].overflowing_add(b[i]);
        let (sum, second) = sum.overflowing_add(carry as u64);
        out[i] = sum;
        carry = first | second;
        i += 1;
    }
    (out, carry)
}

const fn sub_borrow(a: &U256, b: &U256) -> (U256, bool) {
    let mut out = [0u64; 4];
    let mut borrow = false;
    let mut i = 0;
    while i < 4 {
        let (difference, first) = a[i].overflowing_sub(b[i]);
        let (difference, second) = difference.overflowing_sub(borrow as u64);
        out[i] = difference;
        borrow = first | second;
        i += 1;
    }
    (out, borrow)
}

/// `a + b mod m` for `a, b < m`.
fn add_mod(a: &U256, b: &U256, m: &U256) -> U256 {
    let (sum, carry) = add_carry(a, b);
    if carry || !less_than(&sum, m) {
        sub_borrow(&sum, m).0
    } else {
        sum
    }
}

/// `a - b mod m` for `a, b < m`.
fn sub_mod(a: &U256, b: &U256, m: &U256) -> U256 {
    let (difference, borrow) = sub_borrow(a, b);
    if borrow {
        add_carry(&difference, m).0
    } else {
        difference
    }
}

/// `-a mod n` for `a < n`.
fn neg_mod_n(a: &U256) -> U256 {
    if *a == ZERO {
        ZERO
    } else {
        sub_borrow(&N, a).0
    }
}

/// `a mod n`: any 256-bit number is below `2n`.
fn reduce_below_n(a: U256) -> U256 {
    if less_than(&a, &N) {
        a
    } else {
        sub_borrow(&a, &N).0
    }
}

/// The big-endian bytes `bytes` (32 of them) as a number.
fn u256_from_be(bytes: &[u8]) -> U256 {
    let mut out = ZERO;
    for (limb, chunk) in out.iter_mut().rev().zip(bytes.chunks_exact(8)) {
        *limb = u64::from_be_bytes(<[u8; 8]>::try_from(chunk).unwrap_or_default());
    }
    out
}

fn u256_to_be(a: &U256) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (chunk, limb) in out.chunks_exact_mut(8).zip(a.iter().rev()) {
        chunk.copy_from_slice(&limb.to_be_bytes());
    }
    out
}

/// A number below 2^256 in five limbs of radix 2^52.
fn to_radix52(a: &U256) -> [u64; 5] {
    [
        a[0] & M52,
        (a[0] >> 52 | a[1] << 12) & M52,
        (a[1] >> 40 | a[2] << 24) & M52,
        (a[2] >> 28 | a[3] << 36) & M52,
        a[3] >> 16,
    ]
}

/// The inverse of [`to_radix52`], for limbs 0..=3 below 2^52 and limb 4 below 2^48.
fn from_radix52(limbs: &[u64; 5]) -> U256 {
    [
        limbs[0] | limbs[1] << 52,
        limbs[1] >> 12 | limbs[2] << 40,
        limbs[2] >> 24 | limbs[3] << 28,
        limbs[3] >> 36 | limbs[4] << 16,
    ]
}

/// Montgomery multiplication modulo an odd `m` above 2^255.
struct Montgomery {
    modulus: U256,
    /// `-m^-1 mod 2^64`.
    neg_inverse: u64,
    /// `2^512 mod m`, which takes a Montgomery product back to a plain one.
    r2: U256,
}

impl Montgomery {
    const fn new(modulus: U256) -> Self {
        // Newton's iteration doubles the correct low bits of `m^-1 mod 2^64` each step, from
        // the three that `m` itself has right.
        let m0 = modulus[0];
        let mut inverse = m0;
        let mut step = 0;
        while step < 5 {
            inverse = inverse.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(inverse)));
            step += 1;
        }
        // 2^256 mod m is 2^256 - m, as m is above 2^255; 256 doublings make it 2^512 mod m.
        let mut r2 = sub_borrow(&ZERO, &modulus).0;
        let mut doubling = 0;
        while doubling < 256 {
            let (doubled, carry) = add_carry(&r2, &r2);
            r2 = if carry || !less_than(&doubled, &modulus) {
                sub_borrow(&doubled, &modulus).0
            } else {
                doubled
            };
            doubling += 1;
        }
        Self {
            modulus,
            neg_inverse: inverse.wrapping_neg(),
            r2,
        }
    }

    /// `a * b / 2^256 mod m` for `a, b < m` (coarsely integrated operand scanning).
    fn mont_mul(&self, a: &U256, b: &U256) -> U256 {
        let m = &self.modulus;
        let mut t = [0u64; 6];
        for &b_limb in b {
            let mut carry = 0u64;
            for (t_limb, &a_limb) in t.iter_mut().zip(a) {
                let sum = u128::from(*t_limb)
                    + u128::from(a_limb) * u128::from(b_limb)
                    + u128::from(carry);
                *t_limb = sum as u64;
                carry = (sum >> 64) as u64;
            }
            let sum = u128::from(t[4]) + u128::from(carry);
            t[4] = sum as u64;
            t[5] = (sum >> 64) as u64;

            let q = t[0].wrapping_mul(self.neg_inverse);
            let sum = u128::from(t[0]) + u128::from(q) * u128::from(m[0]);
            let mut carry = (sum >> 64) as u64;
            for j in 1..4 {
                let sum = u128::from(t[j]) + u128::from(q) * u128::from(m[j]) + u128::from(carry);
                t[j - 1] = sum as u64;
                carry = (sum >> 64) as u64;
            }
            let sum = u128::from(t[4]) + u128::from(carry);
            t[3] = sum as u64;
            t[4] = t[5] + (sum >> 64) as u64;
        }
        let result = [t[0], t[1], t[2], t[3]];
        // Below 2m: one subtraction brings it below m.
        if t[4] != 0 || !less_than(&result, m) {
            sub_borrow(&result, m).0
        } else {
            result
        }
    }

    /// `a * b mod m` for `a, b < m`.
    fn mul(&self, a: &U256, b: &U256) -> U256 {
        self.mont_mul(&self.mont_mul(a, b), &self.r2)
    }
}

/// Replaces each of `values` (all in `[1, m)`) with its inverse modulo `m`, with one inversion
/// and three multiplications per value (Montgomery's trick).
fn batch_invert(values: &mut [U256; 8], mont: &Montgomery, modulus: &Modulus) {
    let mut prefix = [ZERO; 8];
    let mut running = values[0];
    prefix[0] = running;
    for i in 1..8 {
        running = mont.mul(&running, &values[i]);
        prefix[i] = running;
    }
    let mut inverse = modulus.inverse(running);
    for i in (1..8).rev() {
        let value = values[i];
        values[i] = mont.mul(&inverse, &prefix[i - 1]);
        inverse = mont.mul(&inverse, &value);
    }
    values[0] = inverse;
}

/// `round(k * g / 2^384)` for `k < 2^256` and `g < 2^256`.
fn mul_shift_384(k: &U256, g: &U256) -> U256 {
    let mut product = [0u64; 8];
    for (i, &k_limb) in k.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &g_limb) in g.iter().enumerate() {
            let sum = u128::from(product[i + j]) + u128::from(k_limb) * u128::from(g_limb) + carry;
            product[i + j] = sum as u64;
            carry = sum >> 64;
        }
        product[i + 4] = carry as u64;
    }
    let round = product[5] >> 63;
    let (low, carry) = product[6].overflowing_add(round);
    let (high, carry) = product[7].overflowing_add(u64::from(carry));
    [low, high, u64::from(carry), 0]
}

/// `(k1, k2)` with `k1 + k2 * lambda = k (mod n)`, each within 2^128 of zero modulo `n`.
fn split_lambda(k: &U256) -> (U256, U256) {
    let c1 = MONT_N.mul(&mul_shift_384(k, &G1), &MINUS_B1);
    let c2 = MONT_N.mul(&mul_shift_384(k, &G2), &MINUS_B2);
    let k2 = add_mod(&c1, &c2, &N);
    let k1 = sub_mod(k, &MONT_N.mul(&k2, &LAMBDA), &N);
    (k1, k2)
}

/// A split half as a magnitude and whether it is negative (above `n / 2`); `None` when the
/// magnitude does not fit 128 bits, which the split never gives.
fn signed_half(k: &U256) -> Option<(u128, bool)> {
    let (magnitude, negative) = if less_than(&N_HALF, k) {
        (sub_borrow(&N, k).0, true)
    } else {
        (*k, false)
    };
    if magnitude[2] != 0 || magnitude[3] != 0 {
        return None;
    }
    Some((
        u128::from(magnitude[0]) | u128::from(magnitude[1]) << 64,
        negative,
    ))
}

/// Writes into column `lane` of `digits` the signed `width`-bit digits of `magnitude` (negated
/// when `negative`), least significant first: each in `(-2^(width-1), 2^(width-1)]`, summing to
/// the signed value with weights `2^(width*window)`. A digit above half the window's range
/// takes `2^width` off itself and carries one into the next window; the last window, past
/// bit 128, takes the final carry.
fn recode(magnitude: u128, negative: bool, width: u32, digits: &mut [[i64; 8]], lane: usize) {
    let window_mask = (1u128 << width) - 1;
    let half = 1i64 << (width - 1);
    let mut carry = 0i64;
    for (window, row) in digits.iter_mut().enumerate() {
        let shift = (window as u32).saturating_mul(width);
        let bits = if shift < 128 {
            ((magnitude >> shift) & window_mask) as i64
        } else {
            0
        };
        let mut digit = bits + carry;
        carry = 0;
        if digit > half {
            digit -= 1 << width;
            carry = 1;
        }
        if let Some(slot) = row.get_mut(lane) {
            *slot = if negative { -digit } else { digit };
        }
    }
    debug_assert_eq!(carry, 0, "the last window takes the recoding's carry");
}

/// What the kernel needs for one group of eight lanes, computed without vector code.
struct Lanes {
    /// Each lane's `r`: the x coordinate of its `R`.
    r: [U256; 8],
    /// Lanes whose `R` has an odd y coordinate.
    y_odd: u8,
    /// Digits of the four halves, per window, per lane.
    digits_g: [[i64; 8]; G_WINDOWS],
    digits_phi_g: [[i64; 8]; G_WINDOWS],
    digits_r: [[i64; 8]; R_WINDOWS],
    digits_phi_r: [[i64; 8]; R_WINDOWS],
    /// Lanes the scalar path recovers.
    fallback: u8,
}

/// Checks up to eight signatures and computes their digits; lanes past the last signature
/// hold the dummy signature.
fn prepare_lanes(sigs: &[[u8; 65]], msgs: &[[u8; 32]]) -> Lanes {
    // The dummy signature r = s = z = 1, v = 0 recovers a point: x = 1 is on the curve.
    let mut r = [ONE; 8];
    let mut s = [ONE; 8];
    let mut z = [ONE; 8];
    let mut y_odd = 0u8;
    let mut fallback = 0u8;
    for (lane, (sig, msg)) in sigs.iter().zip(msgs).enumerate().take(8) {
        let sig_r = u256_from_be(&sig[..32]);
        let sig_s = u256_from_be(&sig[32..64]);
        let v = sig[64];
        let in_range = sig_r != ZERO
            && less_than(&sig_r, &N)
            && sig_s != ZERO
            && !less_than(&N_HALF, &sig_s)
            && v < 2;
        if !in_range {
            fallback |= 1 << lane;
            continue;
        }
        r[lane] = sig_r;
        s[lane] = sig_s;
        z[lane] = reduce_below_n(u256_from_be(msg));
        y_odd |= v << lane;
    }

    let mut r_inverse = r;
    batch_invert(&mut r_inverse, &MONT_N, &INVERSE_N);
    let mut lanes = Lanes {
        r,
        y_odd,
        digits_g: [[0; 8]; G_WINDOWS],
        digits_phi_g: [[0; 8]; G_WINDOWS],
        digits_r: [[0; 8]; R_WINDOWS],
        digits_phi_r: [[0; 8]; R_WINDOWS],
        fallback,
    };
    for lane in 0..8 {
        let u1 = neg_mod_n(&MONT_N.mul(&z[lane], &r_inverse[lane]));
        let u2 = MONT_N.mul(&s[lane], &r_inverse[lane]);
        let (k1a, k1b) = split_lambda(&u1);
        let (k2a, k2b) = split_lambda(&u2);
        let (Some(g), Some(phi_g), Some(r_half), Some(phi_r)) = (
            signed_half(&k1a),
            signed_half(&k1b),
            signed_half(&k2a),
            signed_half(&k2b),
        ) else {
            // Its digits stay zero; the scalar path recovers it.
            lanes.fallback |= 1 << lane;
            continue;
        };
        recode(g.0, g.1, 8, &mut lanes.digits_g, lane);
        recode(phi_g.0, phi_g.1, 8, &mut lanes.digits_phi_g, lane);
        recode(r_half.0, r_half.1, 4, &mut lanes.digits_r, lane);
        recode(phi_r.0, phi_r.1, 4, &mut lanes.digits_phi_r, lane);
    }
    lanes
}

// ---------------------------------------------------------------------------------------------
// Static tables of G and phi(G)
// ---------------------------------------------------------------------------------------------

/// Affine multiples 0..=128 of a point: entry `e` holds x's five limbs, then y's.
type StaticTable = [[u64; 10]; G_TABLE_LEN];

/// The multiples of `G` and of `phi(G) = lambda * G`.
struct StaticTables {
    g: StaticTable,
    phi_g: StaticTable,
}

/// Whether `(x, y)` is on the curve: `y^2 = x^3 + 7 (mod p)`.
fn on_curve(x: &U256, y: &U256) -> bool {
    let x3 = MONT_P.mul(&MONT_P.mul(x, x), x);
    MONT_P.mul(y, y) == add_mod(&x3, &[7, 0, 0, 0], &P)
}

fn write_static_entry(entry: &mut [u64; 10], x: &U256, y: &U256) {
    let (x, y) = (to_radix52(x), to_radix52(y));
    entry[..5].copy_from_slice(&x);
    entry[5..].copy_from_slice(&y);
}

/// The static tables, checked point by point; `None` when a check failed.
fn build_static_tables() -> Option<StaticTables> {
    use k256::elliptic_curve::sec1::ToEncodedPoint;

    let generator = k256::ProjectivePoint::GENERATOR;
    let mut tables = StaticTables {
        g: [[0; 10]; G_TABLE_LEN],
        phi_g: [[0; 10]; G_TABLE_LEN],
    };
    let mut multiple = generator;
    for entry in 1..G_TABLE_LEN {
        let encoded = multiple.to_affine().to_encoded_point(false);
        let bytes = encoded.as_bytes();
        let x = u256_from_be(bytes.get(1..33)?);
        let y = u256_from_be(bytes.get(33..65)?);
        let phi_x = MONT_P.mul(&x, &BETA);
        if bytes.len() != 65 || !on_curve(&x, &y) || !on_curve(&phi_x, &y) {
            return None;
        }
        write_static_entry(tables.g.get_mut(entry)?, &x, &y);
        write_static_entry(tables.phi_g.get_mut(entry)?, &phi_x, &y);
        multiple += generator;
    }
    tables.g[0] = tables.g[1];
    tables.phi_g[0] = tables.phi_g[1];
    Some(tables)
}

fn static_tables() -> Option<&'static StaticTables> {
    static TABLES: OnceLock<Option<StaticTables>> = OnceLock::new();
    TABLES.get_or_init(build_static_tables).as_ref()
}

// ---------------------------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------------------------

/// Whether the CPU has every feature the kernel enables.
fn cpu_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512ifma")
            && std::is_x86_feature_detected!("avx512vl")
    })
}

/// Whether batches recover in the lanes: the CPU has the features, the static tables passed
/// their checks, and a known group of signatures recovers in the lanes, none of them falling
/// back, exactly as one by one.
pub(crate) fn is_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        cpu_supported()
            && static_tables().is_some_and(|tables| {
                // SAFETY: cpu_supported() found every feature the kernel enables.
                unsafe { self_test(tables) }
            })
    })
}

/// A signature by a key derived from `seed` over a digest derived from it.
fn known_signature(seed: u64) -> Option<([u8; 65], [u8; 32])> {
    let key =
        k256::ecdsa::SigningKey::from_bytes(&crate::keccak::keccak_hash(seed.to_be_bytes()).into())
            .ok()?;
    let msg = crate::keccak::keccak_hash(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes());
    let (signature, recovery_id) = key.sign_prehash_recoverable(&msg).ok()?;
    let mut sig = [0u8; 65];
    sig[..64].copy_from_slice(&signature.to_bytes());
    sig[64] = recovery_id.to_byte();
    Some((sig, msg))
}

/// Recovers eight known signatures in the lanes and one by one: true when none falls back and
/// every signer agrees.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn self_test(tables: &StaticTables) -> bool {
    let mut sigs = [[0u8; 65]; 8];
    let mut msgs = [[0u8; 32]; 8];
    for (seed, (sig, msg)) in (1u64..).zip(sigs.iter_mut().zip(msgs.iter_mut())) {
        let Some((signed, digest)) = known_signature(seed) else {
            return false;
        };
        *sig = signed;
        *msg = digest;
    }
    let lanes = prepare_lanes(&sigs, &msgs);
    let mut pubkeys = [[0u8; 64]; 8];
    let fallback = lanes.fallback | recover_lanes(&lanes, tables, &mut pubkeys);
    if fallback != 0 {
        return false;
    }
    sigs.iter()
        .zip(&msgs)
        .zip(&pubkeys)
        .all(|((sig, msg), pubkey)| {
            let hash = crate::keccak::keccak_hash(pubkey);
            NativeCrypto
                .recover_signer(sig, msg)
                .is_ok_and(|address| address.as_bytes() == &hash[12..])
        })
}

/// [`Crypto::recover_signer`] for every signature: `out[i]` gets what it returns for `sigs[i]`
/// over `msgs[i]`. Recovers in groups of eight in the lanes when [`is_available`], one by one
/// otherwise.
pub(crate) fn recover_signers_batch_avx512(
    crypto: &NativeCrypto,
    sigs: &[[u8; 65]],
    msgs: &[[u8; 32]],
    out: &mut [Result<Address, CryptoError>],
) {
    match static_tables() {
        Some(tables) if is_available() => {
            // SAFETY: is_available() found every feature the kernel enables.
            unsafe { recover_batch_in_lanes(crypto, tables, sigs, msgs, out) }
        }
        _ => {
            for ((sig, msg), out) in sigs.iter().zip(msgs).zip(out.iter_mut()) {
                *out = crypto.recover_signer(sig, msg);
            }
        }
    }
}

/// Recovers in groups of eight, groups of fewer than [`MIN_LANES`] one by one.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn recover_batch_in_lanes(
    crypto: &NativeCrypto,
    tables: &StaticTables,
    sigs: &[[u8; 65]],
    msgs: &[[u8; 32]],
    out: &mut [Result<Address, CryptoError>],
) {
    let count = sigs.len().min(msgs.len()).min(out.len());
    let groups = sigs[..count]
        .chunks(8)
        .zip(msgs[..count].chunks(8))
        .zip(out[..count].chunks_mut(8));
    for ((sigs, msgs), out) in groups {
        if sigs.len() < MIN_LANES {
            for ((sig, msg), out) in sigs.iter().zip(msgs).zip(out.iter_mut()) {
                *out = crypto.recover_signer(sig, msg);
            }
        } else {
            recover_group(crypto, tables, sigs, msgs, out);
        }
    }
}

/// Recovers up to eight signatures in the lanes, those the lanes leave to the scalar path one
/// by one.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn recover_group(
    crypto: &NativeCrypto,
    tables: &StaticTables,
    sigs: &[[u8; 65]],
    msgs: &[[u8; 32]],
    out: &mut [Result<Address, CryptoError>],
) {
    let lanes = prepare_lanes(sigs, msgs);
    let mut pubkeys = [[0u8; 64]; 8];
    let fallback = lanes.fallback | recover_lanes(&lanes, tables, &mut pubkeys);
    let count = sigs.len().min(8);
    let inputs: [&[u8]; 8] = core::array::from_fn(|lane| pubkeys[lane].as_slice());
    let mut hashes = [[0u8; 32]; 8];
    crate::keccak::keccak_hash_batch(&inputs[..count], &mut hashes[..count]);
    let lanes_out = sigs.iter().zip(msgs).zip(out.iter_mut()).zip(&hashes);
    for (lane, (((sig, msg), out), hash)) in lanes_out.enumerate() {
        *out = if fallback & (1 << lane) != 0 {
            crypto.recover_signer(sig, msg)
        } else {
            Ok(Address::from_slice(&hash[12..]))
        };
    }
}

// ---------------------------------------------------------------------------------------------
// Eight field elements
// ---------------------------------------------------------------------------------------------

/// Eight elements of `F_p`, limb `j` of lane `i` in element `i` of register `j`.
#[derive(Clone, Copy)]
struct Fe8([__m512i; 5]);

/// Eight points in Jacobian coordinates: `(X / Z^2, Y / Z^3)`.
#[derive(Clone, Copy)]
struct Jac8 {
    x: Fe8,
    y: Fe8,
    z: Fe8,
}

/// Affine multiples 0..=8 of eight points: element `(entry, limb, lane)` holds limb `limb` of
/// x (limbs 0..5) or y (limbs 5..10) of lane `lane`'s multiple `entry`.
type LaneTable = [[[u64; 8]; 10]; R_TABLE_LEN];

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn splat(value: u64) -> __m512i {
    _mm512_set1_epi64(value as i64)
}

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn load(values: &[u64; 8]) -> __m512i {
    // SAFETY: eight u64 are 64 readable bytes; the load needs no alignment.
    unsafe { _mm512_loadu_epi64(values.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn store(values: &mut [u64; 8], vector: __m512i) {
    // SAFETY: eight u64 are 64 writable bytes; the store needs no alignment.
    unsafe { _mm512_storeu_epi64(values.as_mut_ptr().cast(), vector) }
}

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn load_digits(row: &[i64; 8]) -> __m512i {
    // SAFETY: eight i64 are 64 readable bytes; the load needs no alignment.
    unsafe { _mm512_loadu_epi64(row.as_ptr()) }
}

/// The same element in every lane.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_const(limbs: &[u64; 5]) -> Fe8 {
    Fe8([
        splat(limbs[0]),
        splat(limbs[1]),
        splat(limbs[2]),
        splat(limbs[3]),
        splat(limbs[4]),
    ])
}

/// Lane `i` from `values[i]`'s radix-2^52 limbs, taken as they are.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_from_raw(values: &[[u64; 5]; 8]) -> Fe8 {
    let mut columns = [[0u64; 8]; 5];
    for (lane, limbs) in values.iter().enumerate() {
        for (column, limb) in columns.iter_mut().zip(limbs) {
            column[lane] = *limb;
        }
    }
    Fe8([
        load(&columns[0]),
        load(&columns[1]),
        load(&columns[2]),
        load(&columns[3]),
        load(&columns[4]),
    ])
}

/// Each lane's radix-2^52 limbs, as they are.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_to_raw(a: Fe8) -> [[u64; 5]; 8] {
    let mut columns = [[0u64; 8]; 5];
    for (j, column) in columns.iter_mut().enumerate() {
        store(column, a.0[j]);
    }
    let mut values = [[0u64; 5]; 8];
    for (lane, value) in values.iter_mut().enumerate() {
        for (limb, column) in value.iter_mut().zip(&columns) {
            *limb = column[lane];
        }
    }
    values
}

/// Lane `i` from `values[i]`, each below 2^256.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_from_lanes(values: &[U256; 8]) -> Fe8 {
    let mut raw = [[0u64; 5]; 8];
    for (limbs, value) in raw.iter_mut().zip(values) {
        *limbs = to_radix52(value);
    }
    fe_from_raw(&raw)
}

/// Each lane of `a`, which [`fe_normalize`] returned.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_to_lanes(a: Fe8) -> [U256; 8] {
    let raw = fe_to_raw(a);
    let mut values = [ZERO; 8];
    for (value, limbs) in values.iter_mut().zip(&raw) {
        *value = from_radix52(limbs);
    }
    values
}

/// Moves each limb's bits from 52 up into the next limb; limb 4 keeps whatever reaches it.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn carry_chain(mut r: [__m512i; 5]) -> [__m512i; 5] {
    let mask = splat(M52);
    for i in 0..4 {
        r[i + 1] = _mm512_add_epi64(r[i + 1], _mm512_srli_epi64::<52>(r[i]));
        r[i] = _mm512_and_si512(r[i], mask);
    }
    r
}

/// Folds limb 4's bits from 48 up (weight 2^256) and `top` (weight 2^260) back to limb 0,
/// multiplied by `C`, and carries again: limbs 0..=3 end below 2^52 and limb 4 at most 2^48.
/// `r` comes from [`carry_chain`]; the folded amount stays below 2^52, as IFMA needs.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fold_top(mut r: [__m512i; 5], top: __m512i) -> [__m512i; 5] {
    let excess = _mm512_add_epi64(_mm512_srli_epi64::<48>(r[4]), _mm512_slli_epi64::<4>(top));
    r[4] = _mm512_and_si512(r[4], splat(M48));
    let c = splat(C);
    r[0] = _mm512_madd52lo_epu64(r[0], excess, c);
    r[1] = _mm512_madd52hi_epu64(r[1], excess, c);
    carry_chain(r)
}

/// Reduces ten product columns (each below 2^57) to an element.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_reduce(mut t: [__m512i; 10]) -> Fe8 {
    // The columns at 2^260 and up become limbs below 2^52, as IFMA reads them; they hold
    // less than 2^253, so nothing carries out of the last.
    let mask = splat(M52);
    for k in 5..9 {
        t[k + 1] = _mm512_add_epi64(t[k + 1], _mm512_srli_epi64::<52>(t[k]));
        t[k] = _mm512_and_si512(t[k], mask);
    }
    // 2^260 = 16 * C (mod p): column k + 5 folds into columns k and k + 1.
    let c16 = splat(C16);
    let mut r = [t[0], t[1], t[2], t[3], t[4]];
    for k in 0..5 {
        r[k] = _mm512_madd52lo_epu64(r[k], t[k + 5], c16);
    }
    for k in 0..4 {
        r[k + 1] = _mm512_madd52hi_epu64(r[k + 1], t[k + 5], c16);
    }
    let top = _mm512_madd52hi_epu64(_mm512_setzero_si512(), t[9], c16);
    Fe8(fold_top(carry_chain(r), top))
}

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_mul(a: Fe8, b: Fe8) -> Fe8 {
    let (a, b) = (a.0, b.0);
    let mut t = [_mm512_setzero_si512(); 10];
    for i in 0..5 {
        for j in 0..5 {
            t[i + j] = _mm512_madd52lo_epu64(t[i + j], a[i], b[j]);
            t[i + j + 1] = _mm512_madd52hi_epu64(t[i + j + 1], a[i], b[j]);
        }
    }
    fe_reduce(t)
}

/// `a^2`: each cross product once, doubled as a column rather than as an operand, since a
/// doubled limb would no longer fit the 52 bits IFMA reads.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_sqr(a: Fe8) -> Fe8 {
    let a = a.0;
    let mut cross = [_mm512_setzero_si512(); 10];
    for i in 0..5 {
        for j in (i + 1)..5 {
            cross[i + j] = _mm512_madd52lo_epu64(cross[i + j], a[i], a[j]);
            cross[i + j + 1] = _mm512_madd52hi_epu64(cross[i + j + 1], a[i], a[j]);
        }
    }
    let mut t = cross;
    for (column, cross_column) in t.iter_mut().zip(&cross) {
        *column = _mm512_add_epi64(*cross_column, *cross_column);
    }
    for i in 0..5 {
        t[2 * i] = _mm512_madd52lo_epu64(t[2 * i], a[i], a[i]);
        t[2 * i + 1] = _mm512_madd52hi_epu64(t[2 * i + 1], a[i], a[i]);
    }
    fe_reduce(t)
}

/// `a^(2^count)`.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_sqr_n(mut a: Fe8, count: usize) -> Fe8 {
    for _ in 0..count {
        a = fe_sqr(a);
    }
    a
}

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_add(a: Fe8, b: Fe8) -> Fe8 {
    let mut r = a.0;
    for (limb, b_limb) in r.iter_mut().zip(&b.0) {
        *limb = _mm512_add_epi64(*limb, *b_limb);
    }
    Fe8(fold_top(carry_chain(r), _mm512_setzero_si512()))
}

/// `a - b`, as `a + (2p - b)` limb by limb, which never goes below zero.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_sub(a: Fe8, b: Fe8) -> Fe8 {
    let mut r = a.0;
    for ((limb, b_limb), two_p) in r.iter_mut().zip(&b.0).zip(TWO_P_52) {
        *limb = _mm512_add_epi64(*limb, _mm512_sub_epi64(splat(two_p), *b_limb));
    }
    Fe8(fold_top(carry_chain(r), _mm512_setzero_si512()))
}

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_neg(a: Fe8) -> Fe8 {
    fe_sub(fe_const(&[0; 5]), a)
}

/// The canonical form, below `p`. An element is below `2p`, so it is above `p` exactly when
/// adding `C` reaches 2^256, and then that sum less 2^256 is the result.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_normalize(a: Fe8) -> Fe8 {
    let mut t = a.0;
    t[0] = _mm512_add_epi64(t[0], splat(C));
    let t = carry_chain(t);
    let at_least_p = _mm512_test_epi64_mask(t[4], splat(!M48));
    let reduced = Fe8([t[0], t[1], t[2], t[3], _mm512_and_si512(t[4], splat(M48))]);
    fe_select(at_least_p, a, reduced)
}

/// Lanes holding zero modulo `p`.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_is_zero_mask(a: Fe8) -> __mmask8 {
    let a = fe_normalize(a).0;
    let any = _mm512_or_si512(
        _mm512_or_si512(_mm512_or_si512(a[0], a[1]), _mm512_or_si512(a[2], a[3])),
        a[4],
    );
    !_mm512_test_epi64_mask(any, any)
}

/// Lanes where `a` and `b` are equal modulo `p`.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_eq_mask(a: Fe8, b: Fe8) -> __mmask8 {
    fe_is_zero_mask(fe_sub(a, b))
}

/// `b` in the lanes of `mask`, `a` in the others.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_select(mask: __mmask8, a: Fe8, b: Fe8) -> Fe8 {
    let mut r = a.0;
    for (j, limb) in r.iter_mut().enumerate() {
        *limb = _mm512_mask_blend_epi64(mask, a.0[j], b.0[j]);
    }
    Fe8(r)
}

/// `a^((p + 1) / 4)`, a square root of `a` when `a` has one (`p = 3 mod 4`), and the lanes
/// where it squares back to `a`. The chain of 253 squarings and 13 multiplications builds
/// the exponent from runs of ones of lengths 2, 3, 6, 9, 11, 22, 44, 88, 176, 220 and 223.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_sqrt(a: Fe8) -> (Fe8, __mmask8) {
    let x2 = fe_mul(fe_sqr(a), a);
    let x3 = fe_mul(fe_sqr(x2), a);
    let x6 = fe_mul(fe_sqr_n(x3, 3), x3);
    let x9 = fe_mul(fe_sqr_n(x6, 3), x3);
    let x11 = fe_mul(fe_sqr_n(x9, 2), x2);
    let x22 = fe_mul(fe_sqr_n(x11, 11), x11);
    let x44 = fe_mul(fe_sqr_n(x22, 22), x22);
    let x88 = fe_mul(fe_sqr_n(x44, 44), x44);
    let x176 = fe_mul(fe_sqr_n(x88, 88), x88);
    let x220 = fe_mul(fe_sqr_n(x176, 44), x44);
    let x223 = fe_mul(fe_sqr_n(x220, 3), x3);
    let t = fe_mul(fe_sqr_n(x223, 23), x22);
    let t = fe_mul(fe_sqr_n(t, 6), x2);
    let root = fe_sqr_n(t, 2);
    (root, fe_eq_mask(fe_sqr(root), a))
}

/// Replaces every element of every lane of `values` with its inverse: products within each
/// lane, then one inversion for the eight lanes' products. A lane whose product is zero
/// modulo `p` gets garbage and its bit in `fallback`.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn fe_invert_all<const LEN: usize>(values: &mut [Fe8; LEN], fallback: &mut u8) {
    let Some(&first) = values.first() else {
        return;
    };
    let mut prefix = [first; LEN];
    for i in 1..LEN {
        prefix[i] = fe_mul(prefix[i - 1], values[i]);
    }
    let mut products = fe_to_lanes(fe_normalize(prefix[LEN - 1]));
    for (lane, product) in products.iter_mut().enumerate() {
        if *product == ZERO {
            *product = ONE;
            *fallback |= 1 << lane;
        }
    }
    batch_invert(&mut products, &MONT_P, &INVERSE_P);
    let mut inverse = fe_from_lanes(&products);
    for i in (1..LEN).rev() {
        let value = values[i];
        values[i] = fe_mul(inverse, prefix[i - 1]);
        inverse = fe_mul(inverse, value);
    }
    values[0] = inverse;
}

// ---------------------------------------------------------------------------------------------
// Eight points
// ---------------------------------------------------------------------------------------------

#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn jac_select(mask: __mmask8, a: Jac8, b: Jac8) -> Jac8 {
    Jac8 {
        x: fe_select(mask, a.x, b.x),
        y: fe_select(mask, a.y, b.y),
        z: fe_select(mask, a.z, b.z),
    }
}

/// `2p` ("dbl-2009-l", 2M + 5S). Exact for every point but infinity, which it leaves at
/// `Z = 0`; secp256k1 has no point of order two.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn jac_double(p: Jac8) -> Jac8 {
    let a = fe_sqr(p.x);
    let b = fe_sqr(p.y);
    let c = fe_sqr(b);
    let t = fe_sub(fe_sub(fe_sqr(fe_add(p.x, b)), a), c);
    let d = fe_add(t, t);
    let e = fe_add(fe_add(a, a), a);
    let f = fe_sqr(e);
    let x3 = fe_sub(f, fe_add(d, d));
    let c2 = fe_add(c, c);
    let c4 = fe_add(c2, c2);
    let c8 = fe_add(c4, c4);
    let y3 = fe_sub(fe_mul(e, fe_sub(d, x3)), c8);
    let yz = fe_mul(p.y, p.z);
    Jac8 {
        x: x3,
        y: y3,
        z: fe_add(yz, yz),
    }
}

/// `p + (x2, y2)` for an affine `(x2, y2)` ("madd-2007-bl", 7M + 4S), and the lanes where
/// `H = x2 * Z^2 - X` is zero: there the two points share an x coordinate, the sum needs a
/// doubling or is infinity, and the formula's result is wrong.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn jac_add_affine(p: Jac8, x2: Fe8, y2: Fe8) -> (Jac8, __mmask8) {
    let z1z1 = fe_sqr(p.z);
    let u2 = fe_mul(x2, z1z1);
    let s2 = fe_mul(y2, fe_mul(p.z, z1z1));
    let h = fe_sub(u2, p.x);
    let hh = fe_sqr(h);
    let i2 = fe_add(hh, hh);
    let i = fe_add(i2, i2);
    let j = fe_mul(h, i);
    let r_half = fe_sub(s2, p.y);
    let r = fe_add(r_half, r_half);
    let v = fe_mul(p.x, i);
    let x3 = fe_sub(fe_sub(fe_sqr(r), j), fe_add(v, v));
    let yj = fe_mul(p.y, j);
    let y3 = fe_sub(fe_mul(r, fe_sub(v, x3)), fe_add(yj, yj));
    let z3 = fe_sub(fe_sub(fe_sqr(fe_add(p.z, h)), z1z1), hh);
    (
        Jac8 {
            x: x3,
            y: y3,
            z: z3,
        },
        fe_is_zero_mask(h),
    )
}

/// Adds the affine `(x, y)` to `acc` in the lanes of `active`: a lane at infinity takes the
/// point itself, and a lane whose addition hits a shared x coordinate goes to `fallback`.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn accumulate(
    acc: &mut Jac8,
    infinity: &mut __mmask8,
    fallback: &mut u8,
    x: Fe8,
    y: Fe8,
    active: __mmask8,
    one: Fe8,
) {
    let (sum, shared_x) = jac_add_affine(*acc, x, y);
    let adding = active & !*infinity;
    let starting = active & *infinity;
    *fallback |= adding & shared_x;
    let next = jac_select(adding, *acc, sum);
    *acc = jac_select(starting, next, Jac8 { x, y, z: one });
    *infinity &= !active;
}

/// The signed table point for each lane's digit: `y` negated where the digit is negative.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn signed_point(limbs: &[__m512i; 10], digits: __m512i) -> (Fe8, Fe8) {
    let x = Fe8([limbs[0], limbs[1], limbs[2], limbs[3], limbs[4]]);
    let y = Fe8([limbs[5], limbs[6], limbs[7], limbs[8], limbs[9]]);
    let negative = _mm512_cmplt_epi64_mask(digits, _mm512_setzero_si512());
    (x, fe_select(negative, y, fe_neg(y)))
}

/// Adds each lane's multiple `digit` of its own point, from `table`, to `acc`.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn add_lane_entry(
    acc: &mut Jac8,
    infinity: &mut __mmask8,
    fallback: &mut u8,
    table: &LaneTable,
    row: &[i64; 8],
    one: Fe8,
) {
    let digits = load_digits(row);
    let active = _mm512_cmpneq_epi64_mask(digits, _mm512_setzero_si512());
    if active == 0 {
        return;
    }
    // Clamped, so no digit can address outside the table.
    let entry = _mm512_min_epu64(_mm512_abs_epi64(digits), splat(R_TABLE_LEN as u64 - 1));
    // Element (entry, limb, lane) sits at (entry * 10 + limb) * 8 + lane.
    let index = _mm512_add_epi64(
        _mm512_add_epi64(_mm512_slli_epi64::<6>(entry), _mm512_slli_epi64::<4>(entry)),
        _mm512_setr_epi64(0, 1, 2, 3, 4, 5, 6, 7),
    );
    let base = table.as_ptr().cast::<i64>();
    let mut limbs = [_mm512_setzero_si512(); 10];
    for (limb, value) in limbs.iter_mut().enumerate() {
        // SAFETY: entry <= 8, limb <= 9 and lane <= 7 address element
        // (entry * 10 + limb) * 8 + lane <= 719 of the table's 9 * 10 * 8.
        *value = unsafe { _mm512_i64gather_epi64::<8>(index, base.add(limb * 8)) };
    }
    let (x, y) = signed_point(&limbs, digits);
    accumulate(acc, infinity, fallback, x, y, active, one);
}

/// Adds the multiple `digit` of the static table's point to `acc`, per lane.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn add_static_entry(
    acc: &mut Jac8,
    infinity: &mut __mmask8,
    fallback: &mut u8,
    table: &StaticTable,
    row: &[i64; 8],
    one: Fe8,
) {
    let digits = load_digits(row);
    let active = _mm512_cmpneq_epi64_mask(digits, _mm512_setzero_si512());
    if active == 0 {
        return;
    }
    // Clamped, so no digit can address outside the table.
    let entry = _mm512_min_epu64(_mm512_abs_epi64(digits), splat(G_TABLE_LEN as u64 - 1));
    // Element (entry, limb) sits at entry * 10 + limb.
    let index = _mm512_add_epi64(_mm512_slli_epi64::<3>(entry), _mm512_slli_epi64::<1>(entry));
    let base = table.as_ptr().cast::<i64>();
    let mut limbs = [_mm512_setzero_si512(); 10];
    for (limb, value) in limbs.iter_mut().enumerate() {
        // SAFETY: entry <= 128 and limb <= 9 address element entry * 10 + limb <= 1289 of
        // the table's 129 * 10.
        *value = unsafe { _mm512_i64gather_epi64::<8>(index, base.add(limb)) };
    }
    let (x, y) = signed_point(&limbs, digits);
    accumulate(acc, infinity, fallback, x, y, active, one);
}

/// Writes affine `(x, y)` as entry `entry` of `table`.
#[inline]
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn store_entry(table: &mut LaneTable, entry: usize, x: Fe8, y: Fe8) {
    let Some(rows) = table.get_mut(entry) else {
        return;
    };
    for j in 0..5 {
        store(&mut rows[j], x.0[j]);
        store(&mut rows[j + 5], y.0[j]);
    }
}

/// The affine multiples 1..=8 of each lane's `(x, y)` and of its image `(beta * x, y)`. The
/// multiples 2..=8 are made affine with one inversion; a lane where one of them hits a shared
/// x coordinate or a zero `Z`, which no point of the curve does, goes to `fallback`.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn lane_tables(x: Fe8, y: Fe8, one: Fe8, fallback: &mut u8) -> (LaneTable, LaneTable) {
    let base = Jac8 { x, y, z: one };
    let mut multiples = [base; 7];
    multiples[0] = jac_double(base);
    for k in 1..7 {
        let (sum, shared_x) = jac_add_affine(multiples[k - 1], x, y);
        *fallback |= shared_x;
        multiples[k] = sum;
    }
    let mut z_inverses = [one; 7];
    for (z_inverse, multiple) in z_inverses.iter_mut().zip(&multiples) {
        *z_inverse = multiple.z;
    }
    fe_invert_all(&mut z_inverses, fallback);

    let beta = fe_const(&BETA_52);
    let mut table = [[[0u64; 8]; 10]; R_TABLE_LEN];
    let mut phi_table = [[[0u64; 8]; 10]; R_TABLE_LEN];
    store_entry(&mut table, 1, x, y);
    store_entry(&mut phi_table, 1, fe_mul(beta, x), y);
    for (k, (multiple, z_inverse)) in multiples.iter().zip(&z_inverses).enumerate() {
        let z_inverse2 = fe_sqr(*z_inverse);
        let affine_x = fe_mul(multiple.x, z_inverse2);
        let affine_y = fe_mul(multiple.y, fe_mul(z_inverse2, *z_inverse));
        store_entry(&mut table, k + 2, affine_x, affine_y);
        store_entry(&mut phi_table, k + 2, fe_mul(beta, affine_x), affine_y);
    }
    table[0] = table[1];
    phi_table[0] = phi_table[1];
    (table, phi_table)
}

/// Recovers the eight lanes' public keys into `pubkeys` (uncompressed, without the prefix
/// byte). Returns the lanes that must be recovered by the scalar path instead, on top of
/// those `lanes.fallback` already names; their `pubkeys` are garbage.
#[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
fn recover_lanes(lanes: &Lanes, tables: &StaticTables, pubkeys: &mut [[u8; 64]; 8]) -> u8 {
    let mut fallback = 0u8;
    let one = fe_const(&ONE_52);

    // R = (r, y) with y^2 = r^3 + 7 and y's parity from the recovery id. A lane whose r is no
    // point's x coordinate builds its tables from G instead, and falls back.
    let x = fe_from_lanes(&lanes.r);
    let rhs = fe_add(fe_mul(fe_sqr(x), x), fe_const(&SEVEN_52));
    let (root, is_square) = fe_sqrt(rhs);
    let not_on_curve = !is_square;
    fallback |= not_on_curve;
    let x = fe_select(not_on_curve, x, fe_const(&GX_52));
    let y = fe_select(not_on_curve, root, fe_const(&GY_52));
    let y_odd = _mm512_test_epi64_mask(fe_normalize(y).0[0], splat(1));
    let y = fe_select(y_odd ^ lanes.y_odd, y, fe_neg(y));

    let (r_table, phi_r_table) = lane_tables(x, y, one, &mut fallback);

    // Q, from the most significant window down. The lanes at infinity hold any element and
    // skip their additions; while every lane is at infinity the doublings are skipped too.
    let mut acc = Jac8 {
        x: one,
        y: one,
        z: fe_const(&[0; 5]),
    };
    let mut infinity: __mmask8 = 0xff;
    for window in (0..R_WINDOWS).rev() {
        if infinity != 0xff {
            for _ in 0..4 {
                acc = jac_double(acc);
            }
        }
        if let Some(row) = lanes.digits_r.get(window) {
            add_lane_entry(&mut acc, &mut infinity, &mut fallback, &r_table, row, one);
        }
        if let Some(row) = lanes.digits_phi_r.get(window) {
            add_lane_entry(
                &mut acc,
                &mut infinity,
                &mut fallback,
                &phi_r_table,
                row,
                one,
            );
        }
        if window % 2 == 0 {
            if let Some(row) = lanes.digits_g.get(window / 2) {
                add_static_entry(&mut acc, &mut infinity, &mut fallback, &tables.g, row, one);
            }
            if let Some(row) = lanes.digits_phi_g.get(window / 2) {
                add_static_entry(
                    &mut acc,
                    &mut infinity,
                    &mut fallback,
                    &tables.phi_g,
                    row,
                    one,
                );
            }
        }
    }

    // Q at infinity has no public key; the scalar path returns its error. Its Z is zero, so
    // the inversion flags it as well.
    fallback |= infinity;
    let mut z_inverse = [acc.z];
    fe_invert_all(&mut z_inverse, &mut fallback);
    let z_inverse2 = fe_sqr(z_inverse[0]);
    let affine_x = fe_to_lanes(fe_normalize(fe_mul(acc.x, z_inverse2)));
    let affine_y = fe_to_lanes(fe_normalize(fe_mul(
        acc.y,
        fe_mul(z_inverse2, z_inverse[0]),
    )));
    for ((pubkey, x), y) in pubkeys.iter_mut().zip(&affine_x).zip(&affine_y) {
        pubkey[..32].copy_from_slice(&u256_to_be(x));
        pubkey[32..].copy_from_slice(&u256_to_be(y));
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    use k256::{
        ProjectivePoint, Scalar,
        ecdsa::SigningKey,
        elliptic_curve::{PrimeField, sec1::ToEncodedPoint},
    };
    use num_bigint::{BigInt, BigUint};
    use std::time::Instant;

    // ----- helpers -----

    /// splitmix64: deterministic, and good enough to spread test inputs.
    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn u256(&mut self) -> U256 {
            [
                self.next_u64(),
                self.next_u64(),
                self.next_u64(),
                self.next_u64(),
            ]
        }

        fn below(&mut self, m: &U256) -> U256 {
            loop {
                let value = self.u256();
                if less_than(&value, m) {
                    return value;
                }
            }
        }

        fn nonzero_below(&mut self, m: &U256) -> U256 {
            loop {
                let value = self.below(m);
                if value != ZERO {
                    return value;
                }
            }
        }
    }

    fn big(a: &U256) -> BigUint {
        BigUint::from_bytes_be(&u256_to_be(a))
    }

    fn from_big(value: &BigUint) -> U256 {
        let bytes = value.to_bytes_be();
        let mut padded = [0u8; 32];
        padded[32 - bytes.len()..].copy_from_slice(&bytes);
        u256_from_be(&padded)
    }

    fn raw_big(limbs: &[u64; 5]) -> BigUint {
        limbs
            .iter()
            .rev()
            .fold(BigUint::from(0u8), |acc, limb| (acc << 52usize) + *limb)
    }

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Whether the lanes can run here; says so on stderr when they cannot, since every test
    /// that needs them then passes without checking anything.
    fn vector_cpu() -> bool {
        if !cpu_supported() {
            eprintln!(
                "SKIPPED: this CPU lacks AVX-512F, AVX-512 IFMA or AVX-512VL, so the lanes are \
                 not exercised"
            );
        }
        cpu_supported()
    }

    fn tables() -> &'static StaticTables {
        static_tables().expect("the static tables pass their checks")
    }

    fn signature(seed: u64) -> ([u8; 65], [u8; 32]) {
        let key = SigningKey::from_bytes(&crate::keccak::keccak_hash(seed.to_be_bytes()).into())
            .expect("a hash is a valid key with overwhelming probability");
        let msg = crate::keccak::keccak_hash(seed.wrapping_mul(31).to_le_bytes());
        let (signature, recovery_id) = key
            .sign_prehash_recoverable(&msg)
            .expect("signing a digest succeeds");
        let mut sig = [0u8; 65];
        sig[..64].copy_from_slice(&signature.to_bytes());
        sig[64] = recovery_id.to_byte();
        (sig, msg)
    }

    /// Recovers `vectors` in the lanes (in groups of eight, from the first) and one by one, and
    /// asserts every lane gives the same signer or the same error.
    fn assert_lanes_match_scalar(vectors: &[([u8; 65], [u8; 32])]) {
        let sigs: Vec<[u8; 65]> = vectors.iter().map(|(sig, _)| *sig).collect();
        let msgs: Vec<[u8; 32]> = vectors.iter().map(|(_, msg)| *msg).collect();
        let mut out: Vec<Result<Address, CryptoError>> = (0..vectors.len())
            .map(|_| Err(CryptoError::RecoveryFailed))
            .collect();
        // SAFETY: callers checked vector_cpu().
        unsafe { recover_batch_in_lanes(&NativeCrypto, tables(), &sigs, &msgs, &mut out) };
        for ((sig, msg), got) in vectors.iter().zip(&out) {
            let want = NativeCrypto.recover_signer(sig, msg);
            assert_eq!(
                format!("{got:?}"),
                format!("{want:?}"),
                "signature {} over {}",
                to_hex(sig),
                to_hex(msg)
            );
        }
    }

    /// Signatures to test: most valid, some with random `r`, `s` and digest (about half with an
    /// `r` that is no point's x coordinate), some valid ones broken in one way.
    fn mixed_vectors(rng: &mut Rng, count: usize) -> Vec<([u8; 65], [u8; 32])> {
        (0..count)
            .map(|_| match rng.next_u64() % 20 {
                0..=11 => signature(rng.next_u64()),
                12..=15 => {
                    let mut sig = [0u8; 65];
                    sig[..32].copy_from_slice(&u256_to_be(&rng.nonzero_below(&N)));
                    sig[32..64].copy_from_slice(&u256_to_be(&rng.nonzero_below(&N_HALF)));
                    sig[64] = (rng.next_u64() & 1) as u8;
                    (sig, u256_to_be(&rng.u256()))
                }
                _ => {
                    let (sig, msg) = signature(rng.next_u64());
                    let edges = edge_cases(&sig, &msg);
                    let pick = (rng.next_u64() % edges.len() as u64) as usize;
                    edges[pick]
                }
            })
            .collect()
    }

    /// `(sig, msg)` edited one way each: out-of-range and boundary `r` and `s`, every
    /// unusual recovery id, an `r` that is no point's x coordinate, digests at and above `n`
    /// and zero (whose `u1` halves are zero), `s == r`, a result at infinity, and `R = G`
    /// with `u1 = u2`, whose `G` and `R` additions add the same multiples.
    fn edge_cases(sig: &[u8; 65], msg: &[u8; 32]) -> Vec<([u8; 65], [u8; 32])> {
        let with = |r: Option<U256>, s: Option<U256>, v: Option<u8>, msg: [u8; 32]| {
            let mut edited = *sig;
            if let Some(r) = r {
                edited[..32].copy_from_slice(&u256_to_be(&r));
            }
            if let Some(s) = s {
                edited[32..64].copy_from_slice(&u256_to_be(&s));
            }
            if let Some(v) = v {
                edited[64] = v;
            }
            (edited, msg)
        };
        let r = u256_from_be(&sig[..32]);
        let s = u256_from_be(&sig[32..64]);
        let gx = u256_from_be(&hex_literal::hex!(
            "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
        ));
        let p_minus_1 = sub_borrow(&P, &ONE).0;
        let n_half_plus_1 = add_carry(&N_HALF, &ONE).0;
        let neg_s = neg_mod_n(&s);
        vec![
            with(Some(ZERO), None, None, *msg),
            with(None, Some(ZERO), None, *msg),
            with(Some(N), None, None, *msg),
            with(None, Some(N), None, *msg),
            with(None, Some(N_HALF), None, *msg),
            with(None, Some(n_half_plus_1), None, *msg),
            with(Some(p_minus_1), None, None, *msg),
            with(None, None, Some(2), *msg),
            with(None, None, Some(3), *msg),
            with(None, None, Some(4), *msg),
            with(None, None, Some(27), *msg),
            with(None, None, Some(255), *msg),
            with(None, None, Some(sig[64] ^ 1), *msg),
            with(Some([5, 0, 0, 0]), None, None, *msg),
            with(None, None, None, [0; 32]),
            with(None, None, None, u256_to_be(&N)),
            with(None, None, None, [0xff; 32]),
            with(None, Some(r), None, *msg),
            // Q = (s * G - z * G) / r with z = s: infinity.
            with(Some(gx), Some(s), Some(0), u256_to_be(&s)),
            // u1 = -z / r = s / r = u2 with z = -s, and R = G.
            with(Some(gx), Some(s), Some(0), u256_to_be(&neg_s)),
        ]
    }

    // ----- scalar side -----

    #[test]
    fn montgomery_multiplication_matches_big_integers() {
        let mut rng = Rng(1);
        for (mont, modulus) in [(&MONT_N, N), (&MONT_P, P)] {
            let m = big(&modulus);
            let edges = [ZERO, ONE, sub_borrow(&modulus, &ONE).0, [0, 0, 0, 1 << 63]];
            for a in edges {
                for b in edges {
                    assert_eq!(big(&mont.mul(&a, &b)), big(&a) * big(&b) % &m);
                }
            }
            for _ in 0..2_000 {
                let (a, b) = (rng.below(&modulus), rng.below(&modulus));
                assert_eq!(big(&mont.mul(&a, &b)), big(&a) * big(&b) % &m);
            }
        }
    }

    #[test]
    fn batch_inversion_inverts_every_value() {
        let mut rng = Rng(2);
        for (mont, modulus, inverter) in [(&MONT_N, N, &INVERSE_N), (&MONT_P, P, &INVERSE_P)] {
            for _ in 0..200 {
                let values: [U256; 8] = core::array::from_fn(|_| rng.nonzero_below(&modulus));
                let mut inverses = values;
                batch_invert(&mut inverses, mont, inverter);
                for (value, inverse) in values.iter().zip(&inverses) {
                    assert_eq!(mont.mul(value, inverse), ONE);
                }
            }
        }
    }

    #[test]
    fn split_lambda_recombines_into_halves_below_2_128() {
        let mut rng = Rng(3);
        let n = big(&N);
        let lambda = big(&LAMBDA);
        let mut scalars = vec![
            ZERO,
            ONE,
            sub_borrow(&N, &ONE).0,
            N_HALF,
            add_carry(&N_HALF, &ONE).0,
            LAMBDA,
            [0, 0, 1, 0],
            [u64::MAX, u64::MAX, 0, 0],
        ];
        scalars.extend((0..20_000).map(|_| rng.below(&N)));
        for k in scalars {
            let (k1, k2) = split_lambda(&k);
            assert_eq!((big(&k1) + big(&k2) * &lambda) % &n, big(&k), "{k:x?}");
            assert!(signed_half(&k1).is_some(), "{k:x?}");
            assert!(signed_half(&k2).is_some(), "{k:x?}");
        }
    }

    #[test]
    fn recoding_rebuilds_the_magnitude_within_the_table() {
        let mut rng = Rng(4);
        let mut magnitudes = vec![
            0u128,
            1,
            8,
            9,
            128,
            129,
            u128::MAX,
            1 << 127,
            (1 << 127) - 1,
        ];
        magnitudes.extend(
            (0..5_000).map(|_| u128::from(rng.next_u64()) << 64 | u128::from(rng.next_u64())),
        );
        for magnitude in magnitudes {
            for negative in [false, true] {
                for (width, windows) in [(4u32, R_WINDOWS), (8, G_WINDOWS)] {
                    let mut digits = vec![[0i64; 8]; windows];
                    recode(magnitude, negative, width, &mut digits, 3);
                    let half = 1i64 << (width - 1);
                    let mut sum = BigInt::from(0);
                    for (window, row) in digits.iter().enumerate() {
                        let digit = row[3];
                        assert!(digit.abs() <= half, "{magnitude:x} {width}");
                        sum += BigInt::from(digit) << (width as usize * window);
                    }
                    let expected = if negative {
                        -BigInt::from(magnitude)
                    } else {
                        BigInt::from(magnitude)
                    };
                    assert_eq!(sum, expected, "{magnitude:x} {width}");
                    assert!(digits.iter().all(|row| row[0] == 0 && row[7] == 0));
                }
            }
        }
    }

    #[test]
    fn radix52_round_trips() {
        let mut rng = Rng(5);
        for _ in 0..10_000 {
            let value = rng.u256();
            let limbs = to_radix52(&value);
            assert!(limbs[..4].iter().all(|limb| *limb <= M52) && limbs[4] <= M48);
            assert_eq!(raw_big(&limbs), big(&value));
            assert_eq!(from_radix52(&limbs), value);
        }
    }

    #[test]
    fn static_tables_hold_multiples_of_g_and_their_endomorphism_images() {
        let tables = tables();
        let lambda = Option::<Scalar>::from(Scalar::from_repr(u256_to_be(&LAMBDA).into()))
            .expect("lambda is below n");
        for entry in 1..G_TABLE_LEN {
            for (table, scalar) in [
                (&tables.g, Scalar::from(entry as u64)),
                (&tables.phi_g, lambda * Scalar::from(entry as u64)),
            ] {
                let encoded = (ProjectivePoint::GENERATOR * scalar)
                    .to_affine()
                    .to_encoded_point(false);
                let row = &table[entry];
                let x = from_radix52(&[row[0], row[1], row[2], row[3], row[4]]);
                let y = from_radix52(&[row[5], row[6], row[7], row[8], row[9]]);
                assert_eq!(&u256_to_be(&x), &encoded.as_bytes()[1..33], "entry {entry}");
                assert_eq!(
                    &u256_to_be(&y),
                    &encoded.as_bytes()[33..65],
                    "entry {entry}"
                );
            }
        }
    }

    // ----- field and point operations in the lanes -----

    /// mul, sqr, add, sub and neg of each lane's `a` and `b`, normalize of `a`, as raw limbs,
    /// and the lanes where `a` is zero.
    #[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
    fn field_lanes(a: &[[u64; 5]; 8], b: &[[u64; 5]; 8]) -> ([[[u64; 5]; 8]; 6], u8) {
        let (x, y) = (fe_from_raw(a), fe_from_raw(b));
        (
            [
                fe_to_raw(fe_mul(x, y)),
                fe_to_raw(fe_sqr(x)),
                fe_to_raw(fe_add(x, y)),
                fe_to_raw(fe_sub(x, y)),
                fe_to_raw(fe_neg(x)),
                fe_to_raw(fe_normalize(x)),
            ],
            fe_is_zero_mask(x),
        )
    }

    #[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
    fn sqrt_lanes(values: &[U256; 8]) -> ([U256; 8], u8) {
        let (root, ok) = fe_sqrt(fe_from_lanes(values));
        (fe_to_lanes(fe_normalize(root)), ok)
    }

    /// The lanes where adding affine `addend` to `acc` (Jacobian X, Y, Z) is flagged.
    #[target_feature(enable = "avx512f,avx512ifma,avx512vl")]
    fn shared_x_lanes(acc: &[[U256; 8]; 3], addend: &[[U256; 8]; 2]) -> u8 {
        let point = Jac8 {
            x: fe_from_lanes(&acc[0]),
            y: fe_from_lanes(&acc[1]),
            z: fe_from_lanes(&acc[2]),
        };
        jac_add_affine(point, fe_from_lanes(&addend[0]), fe_from_lanes(&addend[1])).1
    }

    #[test]
    fn field_operations_match_big_integers_at_limb_boundaries() {
        if !vector_cpu() {
            return;
        }
        let p = big(&P);
        let two = BigUint::from(2u8);
        let mut values: Vec<[u64; 5]> = [
            BigUint::from(0u8),
            BigUint::from(1u8),
            two.pow(52) - 1u8,
            two.pow(52),
            &p - 1u8,
            &p - C,
            p.clone(),
            &p + 1u8,
            two.pow(256) - 1u8,
        ]
        .iter()
        .map(|value| to_radix52(&from_big(value)))
        .collect();
        // Elements above 2^256: what the operations may return without normalizing.
        values.push([M52, M52, M52, M52, 1 << 48]);
        values.push([0, 0, 0, 0, 1 << 48]);
        values.push([M52, M52, M52, M52, 0]);
        values.push([M52, 0, M52, 0, M48]);
        let mut rng = Rng(6);
        for _ in 0..4_000 {
            values.push(match rng.next_u64() % 3 {
                0 => to_radix52(&rng.below(&P)),
                1 => [
                    rng.next_u64() & M52,
                    rng.next_u64() & M52,
                    rng.next_u64() & M52,
                    rng.next_u64() & M52,
                    rng.next_u64() % ((1 << 48) + 1),
                ],
                _ => [M52, M52, rng.next_u64() & M52, M52, 1 << 48],
            });
        }
        let tight = |limbs: &[u64; 5]| limbs[..4].iter().all(|l| *l <= M52) && limbs[4] <= 1 << 48;
        for (index, chunk) in values.chunks(8).enumerate() {
            let a: [[u64; 5]; 8] = core::array::from_fn(|lane| chunk[lane % chunk.len()]);
            let b: [[u64; 5]; 8] =
                core::array::from_fn(|lane| values[(index * 7 + lane * 13) % values.len()]);
            // SAFETY: vector_cpu() found the features.
            let (results, zero) = unsafe { field_lanes(&a, &b) };
            for lane in 0..8 {
                let (x, y) = (raw_big(&a[lane]) % &p, raw_big(&b[lane]) % &p);
                let expected = [
                    &x * &y % &p,
                    &x * &x % &p,
                    (&x + &y) % &p,
                    (&x + &p - &y) % &p,
                    (&p - &x) % &p,
                    x.clone(),
                ];
                for (op, (result, expected)) in results.iter().zip(&expected).enumerate() {
                    let limbs = &result[lane];
                    assert!(tight(limbs), "op {op} lane {lane}: {limbs:x?}");
                    assert_eq!(
                        &(raw_big(limbs) % &p),
                        expected,
                        "op {op} of {:x?}",
                        a[lane]
                    );
                }
                let normalized = &results[5][lane];
                assert!(raw_big(normalized) < p, "{normalized:x?}");
                assert_eq!(zero & (1 << lane) != 0, x == BigUint::from(0u8));
            }
        }
    }

    #[test]
    fn square_roots_check_themselves_and_reject_non_residues() {
        if !vector_cpu() {
            return;
        }
        let p = big(&P);
        let exponent = (&p - 1u8) / 2u8;
        let mut rng = Rng(7);
        let mut values = vec![ZERO, ONE, [7, 0, 0, 0], [8, 0, 0, 0], [132, 0, 0, 0]];
        values.extend((0..800).map(|_| rng.below(&P)));
        for chunk in values.chunks(8) {
            let lanes: [U256; 8] = core::array::from_fn(|lane| chunk[lane % chunk.len()]);
            // SAFETY: vector_cpu() found the features.
            let (roots, ok) = unsafe { sqrt_lanes(&lanes) };
            for (lane, (value, root)) in lanes.iter().zip(&roots).enumerate() {
                let value = big(value);
                let is_square = value == BigUint::from(0u8)
                    || value.modpow(&exponent, &p) == BigUint::from(1u8);
                assert_eq!(ok & (1 << lane) != 0, is_square, "{value:x}");
                if is_square {
                    assert_eq!(big(root) * big(root) % &p, value);
                }
            }
        }
    }

    #[test]
    fn additions_of_points_sharing_an_x_coordinate_are_flagged() {
        if !vector_cpu() {
            return;
        }
        let p = big(&P);
        let mut rng = Rng(8);
        let mut acc = [[ZERO; 8]; 3];
        let mut addend = [[ZERO; 8]; 2];
        for lane in 0..8 {
            let point = (ProjectivePoint::GENERATOR * Scalar::from(rng.next_u64() | 1))
                .to_affine()
                .to_encoded_point(false);
            let x = BigUint::from_bytes_be(&point.as_bytes()[1..33]);
            let y = BigUint::from_bytes_be(&point.as_bytes()[33..65]);
            // The same point in Jacobian coordinates with a random Z.
            let z = big(&rng.nonzero_below(&P));
            acc[0][lane] = from_big(&(&x * &z * &z % &p));
            acc[1][lane] = from_big(&(&y * &z * &z * &z % &p));
            acc[2][lane] = from_big(&z);
            // Lanes 0..3 add the point, 3..6 its negation, 6..8 another point.
            let (other_x, other_y) = if lane < 6 {
                (x.clone(), if lane < 3 { y.clone() } else { &p - &y })
            } else {
                let other = (ProjectivePoint::GENERATOR * Scalar::from(rng.next_u64() | 1))
                    .to_affine()
                    .to_encoded_point(false);
                (
                    BigUint::from_bytes_be(&other.as_bytes()[1..33]),
                    BigUint::from_bytes_be(&other.as_bytes()[33..65]),
                )
            };
            addend[0][lane] = from_big(&other_x);
            addend[1][lane] = from_big(&other_y);
        }
        // SAFETY: vector_cpu() found the features.
        let flagged = unsafe { shared_x_lanes(&acc, &addend) };
        assert_eq!(flagged, 0b0011_1111);
    }

    // ----- recovery in the lanes against one by one -----

    #[test]
    fn valid_signatures_recover_in_the_lanes_without_falling_back() {
        if !vector_cpu() {
            return;
        }
        assert!(
            is_available(),
            "the self-test passes on a CPU with the features"
        );
        let vectors: Vec<_> = (1..=256).map(signature).collect();
        for group in vectors.chunks(8) {
            let sigs: Vec<[u8; 65]> = group.iter().map(|(sig, _)| *sig).collect();
            let msgs: Vec<[u8; 32]> = group.iter().map(|(_, msg)| *msg).collect();
            let lanes = prepare_lanes(&sigs, &msgs);
            let mut pubkeys = [[0u8; 64]; 8];
            // SAFETY: vector_cpu() found the features.
            let fallback =
                lanes.fallback | unsafe { recover_lanes(&lanes, tables(), &mut pubkeys) };
            assert_eq!(fallback, 0);
            for ((sig, msg), pubkey) in group.iter().zip(&pubkeys) {
                let hash = crate::keccak::keccak_hash(pubkey);
                let address = NativeCrypto
                    .recover_signer(sig, msg)
                    .expect("valid signature");
                assert_eq!(address.as_bytes(), &hash[12..]);
            }
        }
    }

    #[test]
    fn edge_cases_match_scalar_recovery_in_every_lane() {
        if !vector_cpu() {
            return;
        }
        let valid: Vec<_> = (100..108).map(signature).collect();
        let (sig, msg) = signature(99);
        for edge in edge_cases(&sig, &msg) {
            for lane in 0..8 {
                let mut group = valid.clone();
                group[lane] = edge;
                assert_lanes_match_scalar(&group);
            }
        }
        // Several edge cases in one group, and groups of only edge cases.
        let edges = edge_cases(&sig, &msg);
        let mixed: Vec<_> = edges
            .iter()
            .zip(valid.iter().cycle())
            .flat_map(|(edge, valid)| [*valid, *edge])
            .collect();
        assert_lanes_match_scalar(&mixed);
        assert_lanes_match_scalar(&edges);
    }

    #[test]
    fn mixed_signatures_match_scalar_recovery_across_batch_sizes() {
        if !vector_cpu() {
            return;
        }
        let mut rng = Rng(9);
        let vectors = mixed_vectors(&mut rng, 20_480);
        let mut rest = vectors.as_slice();
        for size in [1, 2, 3, 7, 8, 9, 15, 16, 63, 64, 257].into_iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (batch, tail) = rest.split_at(size.min(rest.len()));
            assert_lanes_match_scalar(batch);
            rest = tail;
        }
    }

    #[test]
    #[ignore = "200,000 signatures: run with --ignored on a CPU with AVX-512 IFMA"]
    fn mixed_signatures_match_scalar_recovery_stress() {
        assert!(
            cpu_supported(),
            "this test is run on purpose on a CPU with AVX-512 IFMA"
        );
        let mut rng = Rng(10);
        for _ in 0..10 {
            let vectors = mixed_vectors(&mut rng, 20_000);
            for batch in vectors.chunks(257) {
                assert_lanes_match_scalar(batch);
            }
        }
    }

    #[test]
    #[ignore = "benchmark: run with --ignored --nocapture on a CPU with AVX-512 IFMA"]
    fn lanes_against_scalar_recovery_time() {
        assert!(
            cpu_supported(),
            "this test is run on purpose on a CPU with AVX-512 IFMA"
        );
        assert!(
            is_available(),
            "the lanes passed their first-use self-test, so batches use them"
        );
        let vectors: Vec<_> = (1..=16_384).map(signature).collect();
        let sigs: Vec<[u8; 65]> = vectors.iter().map(|(sig, _)| *sig).collect();
        let msgs: Vec<[u8; 32]> = vectors.iter().map(|(_, msg)| *msg).collect();
        let mut out: Vec<Result<Address, CryptoError>> = (0..vectors.len())
            .map(|_| Err(CryptoError::RecoveryFailed))
            .collect();
        let per_signature = |run: &mut dyn FnMut()| {
            let mut best = f64::MAX;
            for _ in 0..5 {
                let started = Instant::now();
                run();
                best = best.min(started.elapsed().as_nanos() as f64 / vectors.len() as f64);
            }
            best
        };
        let scalar = per_signature(&mut || {
            for ((sig, msg), out) in sigs.iter().zip(&msgs).zip(out.iter_mut()) {
                *out = NativeCrypto.recover_signer(sig, msg);
            }
        });
        // Through the provider, as block execution calls it.
        let lanes =
            per_signature(&mut || NativeCrypto.recover_signers_batch(&sigs, &msgs, &mut out));
        assert!(out.iter().all(Result::is_ok));
        println!(
            "secp256k1 recovery over {} signatures: scalar {scalar:.0} ns/signature, lanes \
             {lanes:.0} ns/signature, {:.2}x",
            vectors.len(),
            scalar / lanes
        );
    }
}
