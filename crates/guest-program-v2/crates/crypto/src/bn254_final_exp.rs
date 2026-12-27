//! BN254's final exponentiation, f ↦ f^((p¹² − 1)/r), for the pairing check (EIP-197), on ZisK's
//! Fp2 operations `bn254_complex_add`, `_sub` and `_mul`. Each overwrites its first operand, so
//! every operation here runs in place on the element's own limbs; ziskos's copies both operands
//! into a parameter block and the result back out, and returns every Fp12 by value, which costs
//! it more than the operations themselves.
//!
//! The tower is EIP-197's and ziskos's: Fp2 = Fp[u]/(u² + 1), Fp6 = Fp2[v]/(v³ − ξ) with
//! ξ = 9 + u, Fp12 = Fp6[w]/(w² − v). An [`Fp12`] is `[[c0, c1, c2], [c3, c4, c5]]` for
//! (c0 + c1·v + c2·v²) + (c3 + c4·v + c5·v²)·w, each ci an [`Fp2`] as real ‖ imaginary part in
//! little-endian limbs, always canonical: every operation's result is, and so are the inputs.
//!
//! The exponent splits as (p⁶ − 1)·(p² + 1)·λ with λ = (p⁴ − p² + 1)/r:
//! - the easy part, m = f^((p⁶ − 1)(p² + 1)): conj(f)/f, conjugation being the p⁶-power
//!   Frobenius, then that times its own p²-power Frobenius. m has order dividing p⁴ − p² + 1,
//!   so it lies in the cyclotomic subgroup, where conjugation is the inverse, and m^(p⁶) = m⁻¹.
//! - the hard part, m^λ: Scott et al.'s chain ("On the final exponentiation for calculating
//!   pairings on ordinary elliptic curves", 2009), three powers by the curve parameter x and
//!   Frobenius maps. [`hard_part`] is generic over its operations, and the tests run it over
//!   exponents to derive λ from the chain itself.
//! - a power by x squares in Karabina's compressed form (2010), which only holds in the
//!   cyclotomic subgroup, and decompresses at each nonzero signed digit of x with one inverse.
//!
//! The inverses come from ziskos's hint (`fcall_bn254_fp2_inv`, the one its own pairing uses),
//! checked before any use: a·a⁻¹ must be 1, compared on the operation's canonical output, so a
//! non-canonical inverse is the same element and as good as the canonical one as an operand,
//! which is all it is used as. A hint that fails halts before any output (`docs/hints.md`).
//! A final exponentiation asks it 70 times, always for a nonzero element: once for the
//! easy part's Fp6 inverse, and once per decompression, at the 23 nonzero digits of x past its
//! lowest in each of the three powers by x.
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

/// An element of Fp2 = Fp[u]/(u² + 1): real ‖ imaginary part, little-endian limbs.
pub(crate) type Fp2 = [u64; 8];
pub(crate) type Fp6 = [Fp2; 3];
pub(crate) type Fp12 = [Fp6; 2];

pub(crate) const ZERO: Fp2 = [0; 8];
pub(crate) const ZERO6: Fp6 = [ZERO; 3];
pub(crate) const ZERO12: Fp12 = [ZERO6; 2];

/// The base field's modulus.
pub(crate) const P: [u64; 4] = [
    0x3C20_8C16_D87C_FD47,
    0x9781_6A91_6871_CA8D,
    0xB850_45B6_8181_585D,
    0x3064_4E72_E131_A029,
];

// Operands of the operations, read through pointers, so statics rather than constants: one copy
// each in the image instead of one on the stack at every use.
pub(crate) static ONE: Fp2 = [1, 0, 0, 0, 0, 0, 0, 0];
/// ξ = 9 + u, the cubic non-residue that defines Fp6.
pub(crate) static XI: Fp2 = [9, 0, 0, 0, 1, 0, 0, 0];
pub(crate) static THREE: Fp2 = [3, 0, 0, 0, 0, 0, 0, 0];
static FOUR: Fp2 = [4, 0, 0, 0, 0, 0, 0, 0];
/// 3·ξ.
static THREE_XI: Fp2 = [27, 0, 0, 0, 3, 0, 0, 0];
/// 3·(ξ + 1).
static THREE_XI_PLUS_THREE: Fp2 = [30, 0, 0, 0, 3, 0, 0, 0];
/// −1, as p − 1.
pub(crate) static MINUS_ONE: Fp2 = [
    0x3C20_8C16_D87C_FD46,
    0x9781_6A91_6871_CA8D,
    0xB850_45B6_8181_585D,
    0x3064_4E72_E131_A029,
    0,
    0,
    0,
    0,
];
/// −2 and −3, as p − 2 and p − 3.
static MINUS_TWO: Fp2 = [
    0x3C20_8C16_D87C_FD45,
    0x9781_6A91_6871_CA8D,
    0xB850_45B6_8181_585D,
    0x3064_4E72_E131_A029,
    0,
    0,
    0,
    0,
];
static MINUS_THREE: Fp2 = [
    0x3C20_8C16_D87C_FD44,
    0x9781_6A91_6871_CA8D,
    0xB850_45B6_8181_585D,
    0x3064_4E72_E131_A029,
    0,
    0,
    0,
    0,
];

/// `GAMMA[k − 1][i − 1]` = ξ^(i·(p^k − 1)/6): the p^k-power Frobenius multiplies the coefficient
/// of w^i by it, since w^6 = ξ. The tests derive every entry from that definition.
pub(crate) static GAMMA: [[Fp2; 5]; 3] = [
    [
        [
            0xD60B_35DA_DCC9_E470,
            0x5C52_1E08_292F_2176,
            0xE8B9_9FDD_76E6_8B60,
            0x1284_B71C_2865_A7DF,
            0xCA5C_F05F_80F3_62AC,
            0x7479_9277_8EEE_C7E5,
            0xA632_7CFE_1215_0B8E,
            0x2469_96F3_B4FA_E7E6,
        ],
        [
            0x99E3_9557_176F_553D,
            0xB78C_C310_C2C3_330C,
            0x4C0B_EC3C_F559_B143,
            0x2FB3_4798_4F79_11F7,
            0x1665_D51C_640F_CBA2,
            0x32AE_2A1D_0B7C_9DCE,
            0x4BA4_CC8B_D75A_0794,
            0x16C9_E550_61EB_AE20,
        ],
        [
            0xDC54_0146_71A0_135A,
            0xDBAA_E0ED_A9C9_5998,
            0xDC5E_C698_B6E2_F9B9,
            0x063C_F305_489A_F5DC,
            0x82D3_7F63_2623_B0E3,
            0x2180_7DC9_8FA2_5BD2,
            0x0704_B5A7_EC79_6F2B,
            0x07C0_3CBC_AC41_049A,
        ],
        [
            0x848A_1F55_921E_A762,
            0xD333_65F7_BE94_EC72,
            0x80F3_C0B7_5A18_1E84,
            0x05B5_4F5E_64EE_A801,
            0xC13B_4711_CD2B_8126,
            0x3685_D2EA_1BDE_C763,
            0x9F3A_80B0_3B0B_1C92,
            0x2C14_5EDB_E7FD_8AEE,
        ],
        [
            0x2EA2_C810_EAB7_692F,
            0x425C_459B_55AA_1BD3,
            0xE93A_3661_A435_3FF4,
            0x0183_C1E7_4F79_8649,
            0x24C6_B8EE_6E0C_2C4B,
            0xB080_CB99_678E_2AC0,
            0xA27F_B246_C772_9F7D,
            0x12AC_F2CA_76FD_0675,
        ],
    ],
    [
        [
            0xE4BD_44E5_607C_FD49,
            0xC28F_069F_BB96_6E3D,
            0x5E6D_D9E7_E0AC_CCB0,
            0x3064_4E72_E131_A029,
            0,
            0,
            0,
            0,
        ],
        [
            0xE4BD_44E5_607C_FD48,
            0xC28F_069F_BB96_6E3D,
            0x5E6D_D9E7_E0AC_CCB0,
            0x3064_4E72_E131_A029,
            0,
            0,
            0,
            0,
        ],
        [
            0x3C20_8C16_D87C_FD46,
            0x9781_6A91_6871_CA8D,
            0xB850_45B6_8181_585D,
            0x3064_4E72_E131_A029,
            0,
            0,
            0,
            0,
        ],
        [
            0x5763_4731_77FF_FFFE,
            0xD4F2_63F1_ACDB_5C4F,
            0x59E2_6BCE_A0D4_8BAC,
            0,
            0,
            0,
            0,
            0,
        ],
        [
            0x5763_4731_77FF_FFFF,
            0xD4F2_63F1_ACDB_5C4F,
            0x59E2_6BCE_A0D4_8BAC,
            0,
            0,
            0,
            0,
            0,
        ],
    ],
    [
        [
            0xE86F_7D39_1ED4_A67F,
            0x894C_B38D_BE55_D24A,
            0xEFE9_608C_D0AC_AA90,
            0x19DC_81CF_CC82_E4BB,
            0x7694_AA2B_F4C0_C101,
            0x7F03_A5E3_97D4_39EC,
            0x06CB_EEE3_3576_139D,
            0x00AB_F8B6_0BE7_7D73,
        ],
        [
            0x7B74_6EE8_7BDC_FB6D,
            0x805F_FD3D_5D69_42D3,
            0xBAFF_1C77_959F_25AC,
            0x0856_E078_B755_EF0A,
            0x380C_AB2B_AAA5_86DE,
            0x0FDF_31BF_98FF_2631,
            0xA9F3_0E6D_EC26_094F,
            0x04F1_DE41_B3D1_766F,
        ],
        [
            0x5FCC_8AD0_66DC_E9ED,
            0xBBD6_89A3_BEA8_70F4,
            0xDBF1_7F1D_CA9E_5EA3,
            0x2A27_5B6D_9896_AA4C,
            0xB94D_0CB3_B259_4C64,
            0x7600_ECC7_D8CF_6EBA,
            0xB14B_900E_9507_E932,
            0x28A4_11B6_34F0_9B8F,
        ],
        [
            0x0E1A_92BC_3CCB_F066,
            0xE633_0945_75B0_6BCB,
            0x19BE_E0F7_B5B2_444E,
            0x0BC5_8C66_11C0_8DAB,
            0x5FE3_ED9D_730C_239F,
            0xA44A_9E08_737F_96E5,
            0xFEB0_F6EF_0CD2_1D04,
            0x23D5_E999_E191_0A12,
        ],
        [
            0xEBDE_8470_7626_1B43,
            0x2ED6_8098_967C_84A5,
            0x7116_99FA_3B4D_3F69,
            0x13C4_9044_952C_0905,
            0x1F25_0413_8428_2499,
            0x3E2D_DAEA_2002_8021,
            0x9FB1_B228_2A48_633D,
            0x16DB_366A_59B1_DD0B,
        ],
    ],
];

/// The curve parameter x = 4965661367192848881 in signed binary digits (non-adjacent form),
/// least significant first: bit i of `X_POSITIVE` or `X_NEGATIVE` is a digit +1 or −1 at 2^i.
/// 24 nonzero digits against binary's 28, and a −1 costs what a +1 does, the conjugate being
/// the inverse in the cyclotomic subgroup.
pub(crate) const X_POSITIVE: u64 = 0x450A_1404_4A89_0A01;
pub(crate) const X_NEGATIVE: u64 = 0x0020_8150_0020_0010;
/// Digits of x, the top one at 2^62.
pub(crate) const X_DIGITS: u32 = 63;

/// `a += b`.
#[inline(always)]
pub(crate) fn add(a: &mut Fp2, b: &Fp2) {
    // SAFETY: two live, aligned elements.
    unsafe { syscall::syscall_bn254_complex_add(a, b) };
}

/// `a −= b`.
#[inline(always)]
pub(crate) fn sub(a: &mut Fp2, b: &Fp2) {
    // SAFETY: as in `add`.
    unsafe { syscall::syscall_bn254_complex_sub(a, b) };
}

/// `a *= b`.
#[inline(always)]
pub(crate) fn mul(a: &mut Fp2, b: &Fp2) {
    // SAFETY: as in `add`.
    unsafe { syscall::syscall_bn254_complex_mul(a, b) };
}

/// `a *= a`, one operand for both. The operation reads both before it writes either: ziskemu
/// loads both operands before it computes (`opc_bn254_complex_mul`, core/src/zisk_ops.rs), and
/// the proof reads them at the step's memory slot +2 and writes at +3 (arith_eq's mem inputs, as
/// for every arith_eq operation).
#[inline(always)]
pub(crate) fn square(a: &mut Fp2) {
    let a: *mut Fp2 = a;
    // SAFETY: a live, aligned element, read before it is written, as above.
    unsafe { syscall::syscall_bn254_complex_mul(a, a) };
}

/// `a += a`, one operand for both, as in [`square`].
#[inline(always)]
pub(crate) fn double(a: &mut Fp2) {
    let a: *mut Fp2 = a;
    // SAFETY: as in `square`.
    unsafe { syscall::syscall_bn254_complex_add(a, a) };
}

/// The conjugate of an Fp2 element in place: its imaginary part negated, p − y, or 0 for 0.
pub(crate) fn conjugate(a: &mut Fp2) {
    let imaginary = &mut a[4..];
    if imaginary.iter().all(|limb| *limb == 0) {
        return;
    }
    let mut borrow = false;
    for (limb, modulus) in imaginary.iter_mut().zip(P) {
        let (difference, first) = modulus.overflowing_sub(*limb);
        let (difference, second) = difference.overflowing_sub(u64::from(borrow));
        *limb = difference;
        borrow = first || second;
    }
}

/// a⁻¹ for a nonzero a, from ziskos's hint, checked before it is returned.
pub(crate) fn inverse(a: &Fp2) -> Fp2 {
    let mut found = ZERO;
    // SAFETY: 8 readable limbs and 8 writable ones.
    unsafe { syscall::guest_zisk_bn254_fp2_inverse(a.as_ptr(), found.as_mut_ptr()) };
    let mut product = *a;
    mul(&mut product, &found);
    if product != ONE {
        halt();
    }
    found
}

/// The deliberate halt of a failed hint check, before any output; no honest prover reaches it.
#[cold]
fn halt() -> ! {
    panic!("BN254's inverse hint failed its check");
}

pub(crate) fn add6(a: &mut Fp6, b: &Fp6) {
    for (x, y) in a.iter_mut().zip(b) {
        add(x, y);
    }
}

fn sub6(a: &mut Fp6, b: &Fp6) {
    for (x, y) in a.iter_mut().zip(b) {
        sub(x, y);
    }
}

/// `c = a·b` in Fp6, schoolbook: an Fp2 addition costs a syscall as a product does, so
/// Karatsuba's 6 products and 15 additions lose to 9 products and 8 additions.
fn mul6(c: &mut Fp6, a: &Fp6, b: &Fp6) {
    let mut t: Fp2;
    // c0 = a0·b0 + ξ·(a1·b2 + a2·b1)
    c[0] = a[1];
    mul(&mut c[0], &b[2]);
    t = a[2];
    mul(&mut t, &b[1]);
    add(&mut c[0], &t);
    mul(&mut c[0], &XI);
    t = a[0];
    mul(&mut t, &b[0]);
    add(&mut c[0], &t);
    // c1 = a0·b1 + a1·b0 + ξ·a2·b2
    c[1] = a[2];
    mul(&mut c[1], &b[2]);
    mul(&mut c[1], &XI);
    t = a[0];
    mul(&mut t, &b[1]);
    add(&mut c[1], &t);
    t = a[1];
    mul(&mut t, &b[0]);
    add(&mut c[1], &t);
    // c2 = a0·b2 + a1·b1 + a2·b0
    c[2] = a[0];
    mul(&mut c[2], &b[2]);
    t = a[1];
    mul(&mut t, &b[1]);
    add(&mut c[2], &t);
    t = a[2];
    mul(&mut t, &b[0]);
    add(&mut c[2], &t);
}

/// `a += sign·v·b` in Fp6, v·(b0, b1, b2) being (ξ·b2, b0, b1).
pub(crate) fn add_v_times(a: &mut Fp6, b: &Fp6, negative: bool) {
    let mut t = b[2];
    mul(&mut t, &XI);
    if negative {
        sub(&mut a[0], &t);
        sub(&mut a[1], &b[0]);
        sub(&mut a[2], &b[1]);
    } else {
        add(&mut a[0], &t);
        add(&mut a[1], &b[0]);
        add(&mut a[2], &b[1]);
    }
}

/// `c = a·b`, or `a·conj(b)` when `conjugate_b`: Karatsuba over [`mul6`]. With b̄ = b0 − b1·w,
/// a·b̄ = (a0·b0 − v·a1·b1) + ((a0 + a1)·(b0 − b1) − a0·b0 + a1·b1)·w.
fn mul12_signed(c: &mut Fp12, a: &Fp12, b: &Fp12, conjugate_b: bool) {
    let [c0, c1] = c;
    mul6(c0, &a[0], &b[0]);
    let mut t1 = ZERO6;
    mul6(&mut t1, &a[1], &b[1]);
    let mut s = a[0];
    add6(&mut s, &a[1]);
    let mut u = b[0];
    if conjugate_b {
        sub6(&mut u, &b[1]);
    } else {
        add6(&mut u, &b[1]);
    }
    mul6(c1, &s, &u);
    sub6(c1, c0);
    if conjugate_b {
        add6(c1, &t1);
    } else {
        sub6(c1, &t1);
    }
    add_v_times(c0, &t1, conjugate_b);
}

fn mul12(c: &mut Fp12, a: &Fp12, b: &Fp12) {
    mul12_signed(c, a, b, false);
}

/// `c = a·conj(b)`, which is a·b⁻¹ for b in the cyclotomic subgroup.
fn mul12_conj(c: &mut Fp12, a: &Fp12, b: &Fp12) {
    mul12_signed(c, a, b, true);
}

/// `c = a²`: (a0² + v·a1²) + 2·a0·a1·w, three products where a product of a by itself takes
/// Karatsuba's three plus its sums.
pub(crate) fn square12(c: &mut Fp12, a: &Fp12) {
    let [c0, c1] = c;
    mul6(c0, &a[0], &a[0]);
    mul6(c1, &a[0], &a[1]);
    for x in c1.iter_mut() {
        double(x);
    }
    let mut t = ZERO6;
    mul6(&mut t, &a[1], &a[1]);
    add_v_times(c0, &t, false);
}

/// `c = a^(p^power)` for power 1, 2 or 3: each coefficient conjugated for an odd power, and
/// the coefficient of w^i times `GAMMA[power − 1][i − 1]`.
fn frobenius(c: &mut Fp12, a: &Fp12, power: usize) {
    *c = *a;
    let gamma = &GAMMA[power - 1];
    // (Fp6 index, coefficient index) → i, for c_i·w^i with v = w².
    for (half, coefficients) in c.iter_mut().enumerate() {
        for (index, coefficient) in coefficients.iter_mut().enumerate() {
            if power != 2 {
                conjugate(coefficient);
            }
            let i = 2 * index + half;
            if let Some(factor) = i.checked_sub(1).and_then(|i| gamma.get(i)) {
                mul(coefficient, factor);
            }
        }
    }
}

pub(crate) fn is_one(a: &Fp12) -> bool {
    let mut one = ZERO12;
    one[0][0] = ONE;
    *a == one
}

/// a⁻¹ in Fp6 into `c`, or false for a = 0. With
/// t0 = a0² − ξ·a1·a2, t1 = ξ·a2² − a0·a1, t2 = a1² − a0·a2, a⁻¹ = (t0, t1, t2)/n where
/// n = a0·t0 + ξ·(a2·t1 + a1·t2) is a's norm to Fp2.
fn inverse6(c: &mut Fp6, a: &Fp6) -> bool {
    let [t0, t1, t2] = c;
    let mut t: Fp2;
    *t0 = a[1];
    mul(t0, &a[2]);
    mul(t0, &MINUS_ONE_XI);
    t = a[0];
    square(&mut t);
    add(t0, &t);
    *t1 = a[2];
    square(t1);
    mul(t1, &XI);
    t = a[0];
    mul(&mut t, &a[1]);
    sub(t1, &t);
    *t2 = a[1];
    square(t2);
    t = a[0];
    mul(&mut t, &a[2]);
    sub(t2, &t);
    let mut norm = a[2];
    mul(&mut norm, t1);
    t = a[1];
    mul(&mut t, t2);
    add(&mut norm, &t);
    mul(&mut norm, &XI);
    t = a[0];
    mul(&mut t, t0);
    add(&mut norm, &t);
    if norm == ZERO {
        return false;
    }
    let scale = inverse(&norm);
    for x in c.iter_mut() {
        mul(x, &scale);
    }
    true
}

/// −ξ.
static MINUS_ONE_XI: Fp2 = [
    0x3C20_8C16_D87C_FD3E,
    0x9781_6A91_6871_CA8D,
    0xB850_45B6_8181_585D,
    0x3064_4E72_E131_A029,
    0x3C20_8C16_D87C_FD46,
    0x9781_6A91_6871_CA8D,
    0xB850_45B6_8181_585D,
    0x3064_4E72_E131_A029,
];

/// m = f^((p⁶ − 1)(p² + 1)), or false when f is 0, which has no inverse.
///
/// conj(f)/f = (f0 − f1·w)²/(f0² − v·f1²) = ((f0² + v·f1²) − 2·f0·f1·w)/(f0² − v·f1²), one Fp6
/// inverse where conj(f)·f⁻¹ takes an Fp12 one and a product.
fn easy_part(m: &mut Fp12, f: &Fp12) -> bool {
    let mut f0_squared = ZERO6;
    mul6(&mut f0_squared, &f[0], &f[0]);
    let mut f1_squared = ZERO6;
    mul6(&mut f1_squared, &f[1], &f[1]);
    let mut denominator = f0_squared;
    add_v_times(&mut denominator, &f1_squared, true);
    let mut numerator = [f0_squared, ZERO6];
    add_v_times(&mut numerator[0], &f1_squared, false);
    mul6(&mut numerator[1], &f[0], &f[1]);
    for x in numerator[1].iter_mut() {
        mul(x, &MINUS_TWO);
    }
    let mut scale = ZERO6;
    if !inverse6(&mut scale, &denominator) {
        return false;
    }
    let mut g = ZERO12;
    mul6(&mut g[0], &numerator[0], &scale);
    mul6(&mut g[1], &numerator[1], &scale);
    let mut g_p2 = ZERO12;
    frobenius(&mut g_p2, &g, 2);
    mul12(m, &g_p2, &g);
    true
}

/// Karabina's compressed form of a = (g0 + g4·v + g3·v²) + (g2 + g1·v + g5·v²)·w:
/// [g2, g3, g4, g5], from which g0 and g1 follow for a in the cyclotomic subgroup.
type Compressed = [Fp2; 4];

fn compress(a: &Fp12) -> Compressed {
    [a[1][0], a[0][2], a[0][1], a[1][2]]
}

/// C(a) ↦ C(a²) for a in the cyclotomic subgroup:
/// g2' = 2·(g2 + 3ξ·g4·g5), g3' = 3·(A45 − (ξ + 1)·g4·g5) − 2·g3,
/// g4' = 3·(A23 − (ξ + 1)·g2·g3) − 2·g4, g5' = 2·(g5 + 3·g2·g3),
/// with A23 = (g2 + g3)·(g2 + ξ·g3) and A45 = (g4 + g5)·(g4 + ξ·g5).
fn square_compressed(z: &mut Compressed) {
    let [g2, g3, g4, g5] = z;
    let mut b23 = *g2;
    mul(&mut b23, g3);
    let mut b45 = *g4;
    mul(&mut b45, g5);
    let mut s = *g3;
    mul(&mut s, &XI);
    add(&mut s, g2);
    let mut a23 = *g2;
    add(&mut a23, g3);
    mul(&mut a23, &s);
    s = *g5;
    mul(&mut s, &XI);
    add(&mut s, g4);
    let mut a45 = *g4;
    add(&mut a45, g5);
    mul(&mut a45, &s);
    mul(g3, &MINUS_TWO);
    mul(&mut a45, &THREE);
    add(g3, &a45);
    s = b45;
    mul(&mut s, &THREE_XI_PLUS_THREE);
    sub(g3, &s);
    mul(g4, &MINUS_TWO);
    mul(&mut a23, &THREE);
    add(g4, &a23);
    s = b23;
    mul(&mut s, &THREE_XI_PLUS_THREE);
    sub(g4, &s);
    mul(&mut b23, &THREE);
    add(g5, &b23);
    double(g5);
    mul(&mut b45, &THREE_XI);
    add(g2, &b45);
    double(g2);
}

/// D(z) into `out`, or false when g2 = 0, where the formula below divides by zero; the caller
/// then takes the uncompressed path. With g2 ≠ 0:
/// g1 = (ξ·g5² + 3·g4² − 2·g3)/(4·g2) and g0 = ξ·(2·g1² + g2·g5 − 3·g3·g4) + 1.
fn decompress(out: &mut Fp12, z: &Compressed) -> bool {
    let [g2, g3, g4, g5] = z;
    if *g2 == ZERO {
        return false;
    }
    let mut denominator = *g2;
    mul(&mut denominator, &FOUR);
    let scale = inverse(&denominator);
    let [[g0, out_g4, out_g3], [out_g2, g1, out_g5]] = out;
    *g1 = *g5;
    square(g1);
    mul(g1, &XI);
    let mut t = *g4;
    square(&mut t);
    mul(&mut t, &THREE);
    add(g1, &t);
    t = *g3;
    mul(&mut t, &MINUS_TWO);
    add(g1, &t);
    mul(g1, &scale);
    *g0 = *g1;
    square(g0);
    double(g0);
    t = *g2;
    mul(&mut t, g5);
    add(g0, &t);
    t = *g3;
    mul(&mut t, g4);
    mul(&mut t, &MINUS_THREE);
    add(g0, &t);
    mul(g0, &XI);
    add(g0, &ONE);
    *out_g4 = *g4;
    *out_g3 = *g3;
    *out_g2 = *g2;
    *out_g5 = *g5;
    true
}

/// `out = a^x` for a in the cyclotomic subgroup, right to left over x's signed digits: a's
/// compressed square at each digit, decompressed and multiplied in at the nonzero ones.
fn exp_by_x(out: &mut Fp12, a: &Fp12) {
    if !exp_by_x_compressed(out, a) {
        exp_by_x_plain(out, a);
    }
}

/// [`exp_by_x`] in compressed form, or false when a decompression divides by zero.
fn exp_by_x_compressed(out: &mut Fp12, a: &Fp12) -> bool {
    let mut z = compress(a);
    let mut buffers = [*a, ZERO12];
    let [first, second] = &mut buffers;
    let (mut acc, mut spare) = (first, second);
    let mut power = ZERO12;
    for digit in 1..X_DIGITS {
        square_compressed(&mut z);
        let (positive, negative) = (
            (X_POSITIVE >> digit) & 1 == 1,
            (X_NEGATIVE >> digit) & 1 == 1,
        );
        if !(positive || negative) {
            continue;
        }
        if !decompress(&mut power, &z) {
            return false;
        }
        mul12_signed(spare, acc, &power, negative);
        core::mem::swap(&mut acc, &mut spare);
    }
    *out = *acc;
    true
}

/// [`exp_by_x`] with uncompressed squares, for any a in the cyclotomic subgroup.
fn exp_by_x_plain(out: &mut Fp12, a: &Fp12) {
    let mut powers = [*a, ZERO12];
    let [first, second] = &mut powers;
    let (mut power, mut next) = (first, second);
    let mut buffers = [*a, ZERO12];
    let [first, second] = &mut buffers;
    let (mut acc, mut spare) = (first, second);
    for digit in 1..X_DIGITS {
        square12(next, power);
        core::mem::swap(&mut power, &mut next);
        let (positive, negative) = (
            (X_POSITIVE >> digit) & 1 == 1,
            (X_NEGATIVE >> digit) & 1 == 1,
        );
        if positive || negative {
            mul12_signed(spare, acc, power, negative);
            core::mem::swap(&mut acc, &mut spare);
        }
    }
    *out = *acc;
}

/// The operations of the hard part, over Fp12 for the guest and over the exponents they apply
/// in the tests.
trait Chain: Sized {
    fn zero() -> Self;
    fn mul(c: &mut Self, a: &Self, b: &Self);
    /// `c = a·b⁻¹`, for b in the cyclotomic subgroup.
    fn mul_conj(c: &mut Self, a: &Self, b: &Self);
    fn square(c: &mut Self, a: &Self);
    fn frobenius(c: &mut Self, a: &Self, power: usize);
    fn exp_by_x(c: &mut Self, a: &Self);
}

impl Chain for Fp12 {
    fn zero() -> Self {
        ZERO12
    }

    fn mul(c: &mut Self, a: &Self, b: &Self) {
        mul12(c, a, b);
    }

    fn mul_conj(c: &mut Self, a: &Self, b: &Self) {
        mul12_conj(c, a, b);
    }

    fn square(c: &mut Self, a: &Self) {
        square12(c, a);
    }

    fn frobenius(c: &mut Self, a: &Self, power: usize) {
        frobenius(c, a, power);
    }

    fn exp_by_x(c: &mut Self, a: &Self) {
        exp_by_x(c, a);
    }
}

/// `out = m^λ`, λ = (p⁴ − p² + 1)/r = λ0 + λ1·p + λ2·p² + λ3·p³ with λ3 = 1, λ2 = 6x² + 1,
/// λ1 = −36x³ − 18x² − 12x + 1 and λ0 = −36x³ − 30x² − 18x − 2, as
/// y1·y2²·y3⁶·y4¹²·y5¹⁸·y6³⁰·y7³⁶ (Scott et al. 2009, section 5) for m in the cyclotomic
/// subgroup, where conjugation inverts: y1 = m^(p + p² + p³), y2 = m⁻¹, y3 = m^(x²p²),
/// y4 = m^(−xp), y5 = m^(−x − x²p), y6 = m^(−x²) and y7 = m^(−x³ − x³p). y2 and y4 to y7 are
/// carried uninverted, each inverse folded into a product as [`Chain::mul_conj`].
fn hard_part<T: Chain>(out: &mut T, m: &T) {
    let (mut a, mut b, mut y1) = (T::zero(), T::zero(), T::zero());
    // y1 = m^p · m^(p²) · m^(p³)
    T::frobenius(&mut a, m, 1);
    T::frobenius(&mut b, m, 2);
    let mut c = T::zero();
    T::mul(&mut c, &a, &b);
    T::frobenius(&mut a, m, 3);
    T::mul(&mut y1, &c, &a);
    let (mut mx, mut mxx, mut mxxx) = (T::zero(), T::zero(), T::zero());
    T::exp_by_x(&mut mx, m);
    T::exp_by_x(&mut mxx, &mx);
    T::exp_by_x(&mut mxxx, &mxx);
    // y3 = m^(x²p²), y4⁻¹ = m^(xp), y5⁻¹ = m^x · m^(x²p), y7⁻¹ = m^(x³) · m^(x³p)
    let mut y3 = T::zero();
    T::frobenius(&mut y3, &mxx, 2);
    let mut y4_inverse = T::zero();
    T::frobenius(&mut y4_inverse, &mx, 1);
    let mut y5_inverse = T::zero();
    T::frobenius(&mut a, &mxx, 1);
    T::mul(&mut y5_inverse, &mx, &a);
    let mut y7_inverse = T::zero();
    T::frobenius(&mut a, &mxxx, 1);
    T::mul(&mut y7_inverse, &mxxx, &a);
    // T11 = y7²·y5·y6 = k⁻¹ with k = y7⁻²·y5⁻¹·y6⁻¹, y6⁻¹ being m^(x²)
    T::square(&mut a, &y7_inverse);
    T::mul(&mut b, &a, &y5_inverse);
    let mut k = T::zero();
    T::mul(&mut k, &b, &mxx);
    // T21 = T11·y4·y6 = l⁻¹ with l = k·y4⁻¹·y6⁻¹
    T::mul(&mut a, &k, &y4_inverse);
    let mut l = T::zero();
    T::mul(&mut l, &a, &mxx);
    // T12 = T11·y3 = y3·k⁻¹
    let mut t12 = T::zero();
    T::mul_conj(&mut t12, &y3, &k);
    // T22 = T21²·T12 = T12·(l²)⁻¹
    T::square(&mut a, &l);
    let mut t22 = T::zero();
    T::mul_conj(&mut t22, &t12, &a);
    // T23 = T22², T24 = T23·y1, T13 = T23·y2 = T23·m⁻¹
    let mut t23 = T::zero();
    T::square(&mut t23, &t22);
    let mut t24 = T::zero();
    T::mul(&mut t24, &t23, &y1);
    let mut t13 = T::zero();
    T::mul_conj(&mut t13, &t23, m);
    // T14 = T13²·T24
    T::square(&mut a, &t13);
    T::mul(out, &a, &t24);
}

/// `out = f^((p¹² − 1)/r)`, or false when f is 0, which has none.
pub(crate) fn final_exponentiation(out: &mut Fp12, f: &Fp12) -> bool {
    let mut m = ZERO12;
    if !easy_part(&mut m, f) {
        return false;
    }
    hard_part(out, &m);
    true
}

/// ziskos's C symbols and `bin/zisk`'s wrapper of its inverse hint, declared only for the ZisK
/// target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// `f1 = f1 + f2`.
        pub fn syscall_bn254_complex_add(f1: *mut super::Fp2, f2: *const super::Fp2);
        /// `f1 = f1 − f2`.
        pub fn syscall_bn254_complex_sub(f1: *mut super::Fp2, f2: *const super::Fp2);
        /// `f1 = f1 · f2`.
        pub fn syscall_bn254_complex_mul(f1: *mut super::Fp2, f2: *const super::Fp2);
        /// ziskos's `fcall_bn254_fp2_inv` of the 8 limbs at `a` into `inverse`, unchecked.
        pub fn guest_zisk_bn254_fp2_inverse(a: *const u64, inverse: *mut u64);
    }
}

/// What the ZisK operations compute, through arkworks, so the ZisK arm runs on the host in
/// tests: operands reduced mod p, as the operations take any 256-bit limbs, and results
/// canonical. The models count the operations, and `CORRUPT` makes the inverse hint lie.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
pub(crate) mod syscall {
    use core::cell::Cell;

    use ark_bn254::{Fq, Fq2};
    use ark_ff::{BigInt, Field, PrimeField};

    use super::Fp2;

    /// A canonical element, for the tests.
    pub(crate) fn fq2(a: &Fp2) -> Fq2 {
        let half = |limbs: &[u64]| {
            Fq::from_bigint(BigInt(limbs.try_into().expect("4 limbs")))
                .expect("a canonical limb set")
        };
        Fq2::new(half(&a[..4]), half(&a[4..]))
    }

    /// An operand as the operations read it, mod p.
    fn operand(a: &Fp2) -> Fq2 {
        let half = |limbs: &[u64]| {
            let mut bytes = [0u8; 32];
            for (chunk, limb) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(limbs) {
                *chunk = limb.to_le_bytes();
            }
            Fq::from_le_bytes_mod_order(&bytes)
        };
        Fq2::new(half(&a[..4]), half(&a[4..]))
    }

    pub(crate) fn limbs(a: Fq2) -> Fp2 {
        let mut out = [0; 8];
        out[..4].copy_from_slice(&a.c0.into_bigint().0);
        out[4..].copy_from_slice(&a.c1.into_bigint().0);
        out
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Corruption {
        /// The inverse plus one.
        Wrong,
        /// The inverse with p added to its real part, the same element non-canonical.
        NonCanonical,
        Zero,
    }

    thread_local! {
        pub(crate) static OPERATIONS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static INVERSES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static CORRUPT: Cell<Option<Corruption>> = const { Cell::new(None) };
    }

    fn operate(f1: *mut Fp2, f2: *const Fp2, op: impl Fn(Fq2, Fq2) -> Fq2) {
        OPERATIONS.with(|count| count.set(count.get() + 1));
        // SAFETY: the callers pass live elements.
        unsafe {
            let result = op(operand(&*f1), operand(&*f2));
            *f1 = limbs(result);
        }
    }

    pub(super) unsafe fn syscall_bn254_complex_add(f1: *mut Fp2, f2: *const Fp2) {
        operate(f1, f2, |a, b| a + b);
    }

    pub(super) unsafe fn syscall_bn254_complex_sub(f1: *mut Fp2, f2: *const Fp2) {
        operate(f1, f2, |a, b| a - b);
    }

    pub(super) unsafe fn syscall_bn254_complex_mul(f1: *mut Fp2, f2: *const Fp2) {
        operate(f1, f2, |a, b| a * b);
    }

    pub(super) unsafe fn guest_zisk_bn254_fp2_inverse(a: *const u64, inverse: *mut u64) {
        INVERSES.with(|count| count.set(count.get() + 1));
        // SAFETY: the caller passes 8 readable limbs and 8 writable ones.
        let a = unsafe { operand(&*a.cast::<Fp2>()) };
        let found = a
            .inverse()
            .expect("the hint is only asked for a nonzero element");
        let mut out = limbs(found);
        match CORRUPT.with(Cell::get) {
            None => {}
            Some(Corruption::Wrong) => out = limbs(found + Fq2::ONE),
            Some(Corruption::NonCanonical) => {
                let mut carry = false;
                for (limb, modulus) in out[..4].iter_mut().zip(super::P) {
                    let (sum, first) = limb.overflowing_add(modulus);
                    let (sum, second) = sum.overflowing_add(u64::from(carry));
                    *limb = sum;
                    carry = first || second;
                }
                assert!(!carry, "the non-canonical inverse fits 256 bits");
            }
            Some(Corruption::Zero) => out = [0; 8],
        }
        // SAFETY: as above.
        unsafe { *inverse.cast::<Fp2>() = out };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use ark_bn254::{Fq, Fq2, Fq6, Fq12, Fr};
    use ark_ff::{AdditiveGroup, Field, PrimeField};

    use super::syscall::{CORRUPT, Corruption, INVERSES, OPERATIONS, fq2, limbs};
    use super::*;
    use crate::host::bigint::{self, Natural};

    /// The curve parameter x.
    pub(crate) const X: u64 = 4_965_661_367_192_848_881;

    /// splitmix64, so the random cases are the same on every run.
    pub(crate) fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn random_fq(state: &mut u64) -> Fq {
        let mut bytes = [0u8; 32];
        for chunk in bytes.as_chunks_mut::<8>().0 {
            *chunk = next(state).to_le_bytes();
        }
        Fq::from_le_bytes_mod_order(&bytes)
    }

    pub(crate) fn random_fq2(state: &mut u64) -> Fq2 {
        Fq2::new(random_fq(state), random_fq(state))
    }

    fn random_fq6(state: &mut u64) -> Fq6 {
        Fq6::new(random_fq2(state), random_fq2(state), random_fq2(state))
    }

    pub(crate) fn random_fq12(state: &mut u64) -> Fq12 {
        Fq12::new(random_fq6(state), random_fq6(state))
    }

    pub(crate) fn to_ark(a: &Fp12) -> Fq12 {
        let six = |half: &Fp6| Fq6::new(fq2(&half[0]), fq2(&half[1]), fq2(&half[2]));
        Fq12::new(six(&a[0]), six(&a[1]))
    }

    pub(crate) fn from_ark(a: &Fq12) -> Fp12 {
        let six = |half: &Fq6| [limbs(half.c0), limbs(half.c1), limbs(half.c2)];
        [six(&a.c0), six(&a.c1)]
    }

    pub(crate) fn trimmed(mut value: Natural) -> Natural {
        while value.last() == Some(&0) {
            value.pop();
        }
        value
    }

    pub(crate) fn natural_add(a: &[u64], b: &[u64]) -> Natural {
        let mut out = Vec::new();
        let mut carry = 0u128;
        for index in 0..a.len().max(b.len()) {
            let sum = u128::from(a.get(index).copied().unwrap_or(0))
                + u128::from(b.get(index).copied().unwrap_or(0))
                + carry;
            out.push(sum as u64);
            carry = sum >> 64;
        }
        out.push(carry as u64);
        trimmed(out)
    }

    pub(crate) fn natural_sub(a: &[u64], b: &[u64]) -> Natural {
        assert!(bigint::compare(a, b).is_ge(), "a natural difference");
        let mut out = Vec::new();
        let mut borrow = false;
        for (index, limb) in a.iter().enumerate() {
            let (difference, first) = limb.overflowing_sub(b.get(index).copied().unwrap_or(0));
            let (difference, second) = difference.overflowing_sub(u64::from(borrow));
            out.push(difference);
            borrow = first || second;
        }
        trimmed(out)
    }

    pub(crate) fn natural_pow(base: &[u64], exponent: u32) -> Natural {
        (0..exponent).fold(bigint::from_u64(1), |acc, _| bigint::mul(&acc, base))
    }

    pub(crate) fn modulus() -> Natural {
        trimmed(P.to_vec())
    }

    pub(crate) fn order() -> Natural {
        trimmed(Fr::MODULUS.0.to_vec())
    }

    /// (p⁶ − 1)·(p² + 1).
    fn easy_exponent() -> Natural {
        let p = modulus();
        bigint::mul(
            &natural_sub(&natural_pow(&p, 6), &[1]),
            &natural_add(&natural_pow(&p, 2), &[1]),
        )
    }

    /// (p¹² − 1)/r, exactly.
    pub(crate) fn final_exponent() -> Natural {
        let p12 = natural_pow(&modulus(), 12);
        let (quotient, remainder) = bigint::div_rem(&natural_sub(&p12, &[1]), &order());
        assert!(remainder.is_empty(), "r divides p¹² − 1");
        quotient
    }

    /// A random element of the cyclotomic subgroup: an easy part's image, through arkworks.
    fn cyclotomic(state: &mut u64) -> Fq12 {
        random_fq12(state).pow(easy_exponent())
    }

    #[test]
    fn the_frobenius_constants_are_powers_of_xi() {
        let xi = Fq2::new(Fq::from(9u64), Fq::ONE);
        let p = modulus();
        for (power, row) in (1u32..).zip(&GAMMA) {
            let base = natural_sub(&natural_pow(&p, power), &[1]);
            for (i, gamma) in (1u64..).zip(row) {
                let (exponent, remainder) = bigint::div_rem(&bigint::mul(&base, &[i]), &[6]);
                assert!(remainder.is_empty());
                assert_eq!(*gamma, limbs(xi.pow(exponent)), "γ{power}{i}");
            }
        }
    }

    #[test]
    fn the_signed_digits_are_x_in_non_adjacent_form() {
        assert_eq!(X_POSITIVE - X_NEGATIVE, X);
        assert_eq!(X_POSITIVE & X_NEGATIVE, 0);
        let digits = X_POSITIVE | X_NEGATIVE;
        assert_eq!(digits & (digits >> 1), 0, "no two adjacent nonzero digits");
        assert_eq!(64 - digits.leading_zeros(), X_DIGITS);
        assert_eq!(digits.count_ones(), 24);
        assert_eq!(
            X_POSITIVE & 1,
            1,
            "the lowest digit starts the accumulator at a"
        );
    }

    #[test]
    fn the_constants_are_their_values() {
        let three = Fq2::from(3u64);
        let xi = Fq2::new(Fq::from(9u64), Fq::ONE);
        assert_eq!(fq2(&ONE), Fq2::ONE);
        assert_eq!(fq2(&XI), xi);
        assert_eq!(fq2(&THREE), three);
        assert_eq!(fq2(&FOUR), Fq2::from(4u64));
        assert_eq!(fq2(&THREE_XI), xi * three);
        assert_eq!(fq2(&THREE_XI_PLUS_THREE), (xi + Fq2::ONE) * three);
        assert_eq!(fq2(&MINUS_TWO), -Fq2::from(2u64));
        assert_eq!(fq2(&MINUS_THREE), -three);
        assert_eq!(fq2(&MINUS_ONE_XI), -xi);
        assert_eq!(fq2(&MINUS_ONE), -Fq2::ONE);
    }

    #[test]
    fn the_tower_operations_match_arkworks() {
        let mut state = 1;
        for _ in 0..64 {
            let (a, b) = (random_fq12(&mut state), random_fq12(&mut state));
            let (x, y) = (from_ark(&a), from_ark(&b));
            let mut c = ZERO12;
            mul12(&mut c, &x, &y);
            assert_eq!(to_ark(&c), a * b);
            mul12_conj(&mut c, &x, &y);
            let mut conjugate = b;
            conjugate.conjugate_in_place();
            assert_eq!(to_ark(&c), a * conjugate);
            square12(&mut c, &x);
            assert_eq!(to_ark(&c), a.square());
            for power in 1..=3 {
                frobenius(&mut c, &x, power);
                assert_eq!(to_ark(&c), a.frobenius_map(power), "p^{power}");
            }
            let mut inverse = ZERO6;
            assert!(inverse6(&mut inverse, &x[0]));
            let found = Fq6::new(fq2(&inverse[0]), fq2(&inverse[1]), fq2(&inverse[2]));
            assert_eq!(found * a.c0, Fq6::ONE);
        }
        let mut inverse = ZERO6;
        assert!(!inverse6(&mut inverse, &ZERO6), "0 has no inverse");
    }

    #[test]
    fn a_compressed_square_is_the_square_compressed() {
        let mut state = 2;
        for _ in 0..64 {
            let g = cyclotomic(&mut state);
            let element = from_ark(&g);
            let mut z = compress(&element);
            let mut back = ZERO12;
            assert!(decompress(&mut back, &z));
            assert_eq!(back, element, "D(C(g)) = g");
            square_compressed(&mut z);
            assert_eq!(z, compress(&from_ark(&g.square())), "C(g)² = C(g²)");
        }
    }

    #[test]
    fn decompression_declines_g2_zero_and_only_it() {
        let mut out = ZERO12;
        assert!(!decompress(&mut out, &[ZERO; 4]));
        let mut z = compress(&from_ark(&cyclotomic(&mut 3)));
        z[0] = ZERO;
        assert!(!decompress(&mut out, &z));
        z[0] = ONE;
        assert!(decompress(&mut out, &z));
    }

    #[test]
    fn powers_by_x_match_arkworks() {
        let mut state = 4;
        for _ in 0..16 {
            let g = cyclotomic(&mut state);
            let expected = g.pow([X]);
            let mut out = ZERO12;
            exp_by_x(&mut out, &from_ark(&g));
            assert_eq!(to_ark(&out), expected);
            exp_by_x_plain(&mut out, &from_ark(&g));
            assert_eq!(to_ark(&out), expected, "uncompressed");
        }
    }

    #[test]
    fn a_power_by_x_of_one_takes_the_uncompressed_path() {
        let mut one = ZERO12;
        one[0][0] = ONE;
        let mut out = ZERO12;
        assert!(
            !exp_by_x_compressed(&mut out, &one),
            "every compressed square of 1 is 0"
        );
        exp_by_x(&mut out, &one);
        assert!(is_one(&out));
    }

    #[test]
    fn the_easy_part_is_its_exponent() {
        let easy = easy_exponent();
        let mut state = 5;
        for _ in 0..32 {
            let f = random_fq12(&mut state);
            let mut m = ZERO12;
            assert!(easy_part(&mut m, &from_ark(&f)));
            assert_eq!(to_ark(&m), f.pow(&easy));
        }
        let mut m = ZERO12;
        assert!(!easy_part(&mut m, &ZERO12), "0 has no inverse");
    }

    /// An exponent as a polynomial in x and p: `terms[i][j]` is the coefficient of x^i·p^j.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Exponent {
        terms: [[i64; 4]; 4],
    }

    impl Exponent {
        fn combine(c: &mut Self, a: &Self, b: &Self, sign: i64) {
            for ((out, x), y) in c.terms.iter_mut().zip(&a.terms).zip(&b.terms) {
                for ((out, x), y) in out.iter_mut().zip(x).zip(y) {
                    *out = x + sign * y;
                }
            }
        }
    }

    impl Chain for Exponent {
        fn zero() -> Self {
            Self { terms: [[0; 4]; 4] }
        }

        fn mul(c: &mut Self, a: &Self, b: &Self) {
            Self::combine(c, a, b, 1);
        }

        fn mul_conj(c: &mut Self, a: &Self, b: &Self) {
            Self::combine(c, a, b, -1);
        }

        fn square(c: &mut Self, a: &Self) {
            Self::combine(c, a, a, 1);
        }

        fn frobenius(c: &mut Self, a: &Self, power: usize) {
            *c = Self::zero();
            for (out, row) in c.terms.iter_mut().zip(&a.terms) {
                assert!(
                    row[4 - power..].iter().all(|term| *term == 0),
                    "no p power past 3"
                );
                out[power..].copy_from_slice(&row[..4 - power]);
            }
        }

        fn exp_by_x(c: &mut Self, a: &Self) {
            assert_eq!(a.terms[3], [0; 4], "no x power past 3");
            *c = Self::zero();
            c.terms[1..].copy_from_slice(&a.terms[..3]);
        }
    }

    /// The exponent's value at BN254's x and p, as its positive and negative parts.
    fn evaluate(exponent: &Exponent) -> (Natural, Natural) {
        let p = modulus();
        let (mut positive, mut negative) = (Natural::new(), Natural::new());
        for (i, row) in (0u32..).zip(&exponent.terms) {
            for (j, coefficient) in (0u32..).zip(row) {
                let term = bigint::mul(
                    &bigint::mul(
                        &bigint::from_u64(coefficient.unsigned_abs()),
                        &natural_pow(&[X], i),
                    ),
                    &natural_pow(&p, j),
                );
                if *coefficient > 0 {
                    positive = natural_add(&positive, &term);
                } else {
                    negative = natural_add(&negative, &term);
                }
            }
        }
        (positive, negative)
    }

    /// The chain's exponent, derived by running [`hard_part`] over exponents, is λ: as a
    /// polynomial in x and p, then exactly, λ·r = p⁴ − p² + 1 at BN254's x, and the easy part
    /// times λ is (p¹² − 1)/r.
    #[test]
    fn the_hard_part_is_lambda() {
        let mut m = Exponent::zero();
        m.terms[0][0] = 1;
        let mut lambda = Exponent::zero();
        hard_part(&mut lambda, &m);
        // λ3 = 1, λ2 = 6x² + 1, λ1 = −36x³ − 18x² − 12x + 1, λ0 = −36x³ − 30x² − 18x − 2
        let expected = [
            [-2, 1, 1, 1],
            [-18, -12, 0, 0],
            [-30, -18, 6, 0],
            [-36, -36, 0, 0],
        ];
        assert_eq!(lambda.terms, expected);
        let p = modulus();
        let p_of_x = [1u64, 6, 24, 36, 36]
            .iter()
            .zip(0u32..)
            .fold(Natural::new(), |acc, (c, i)| {
                natural_add(&acc, &bigint::mul(&[*c], &natural_pow(&[X], i)))
            });
        assert_eq!(p, p_of_x, "p = 36x⁴ + 36x³ + 24x² + 6x + 1");
        let (positive, negative) = evaluate(&lambda);
        let lambda = natural_sub(&positive, &negative);
        let cyclotomic_order =
            natural_add(&natural_sub(&natural_pow(&p, 4), &natural_pow(&p, 2)), &[1]);
        assert_eq!(bigint::mul(&lambda, &order()), cyclotomic_order);
        assert_eq!(bigint::mul(&easy_exponent(), &lambda), final_exponent());
    }

    /// The exact differential: the full output against arkworks' f^((p¹² − 1)/r), a plain
    /// exponentiation, on random f and a few chosen ones. BN254_FINAL_EXP_CASES sets the count
    /// for a long run.
    #[test]
    fn the_final_exponentiation_matches_the_exact_power() {
        let cases: usize = std::env::var("BN254_FINAL_EXP_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(64);
        let exponent = final_exponent();
        let mut state = 6;
        for case in 0..cases {
            let f = match case {
                0 => Fq12::ONE,
                // In Fp6: its easy part is 1, so every compressed square is 0.
                1 => Fq12::new(random_fq6(&mut state), Fq6::ZERO),
                // Sparse: zero coefficients along the way.
                2 => Fq12::new(
                    Fq6::new(Fq2::ZERO, random_fq2(&mut state), Fq2::ZERO),
                    Fq6::new(random_fq2(&mut state), Fq2::ZERO, Fq2::ZERO),
                ),
                _ => random_fq12(&mut state),
            };
            let mut out = ZERO12;
            assert!(final_exponentiation(&mut out, &from_ark(&f)));
            assert_eq!(to_ark(&out), f.pow(&exponent), "case {case}");
        }
        let mut out = ZERO12;
        assert!(!final_exponentiation(&mut out, &ZERO12), "0 has no inverse");
    }

    #[test]
    fn the_final_exponentiation_stays_within_its_operation_count() {
        let f = from_ark(&random_fq12(&mut 7));
        OPERATIONS.with(|count| count.set(0));
        INVERSES.with(|count| count.set(0));
        let mut out = ZERO12;
        assert!(final_exponentiation(&mut out, &f));
        let (operations, inverses) = (OPERATIONS.with(Cell::get), INVERSES.with(Cell::get));
        assert_eq!(inverses, 1 + 3 * 23);
        assert_eq!(operations, 12_097, "Fp2 operations");
    }

    #[test]
    fn a_wrong_inverse_halts() {
        let f = from_ark(&random_fq12(&mut 8));
        let mut honest = ZERO12;
        assert!(final_exponentiation(&mut honest, &f));
        CORRUPT.with(|cell| cell.set(Some(Corruption::NonCanonical)));
        let mut out = ZERO12;
        let outcome = catch_unwind(AssertUnwindSafe(|| final_exponentiation(&mut out, &f)));
        CORRUPT.with(|cell| cell.set(None));
        assert!(outcome.expect("a non-canonical inverse is the inverse"));
        assert_eq!(out, honest, "and gives the same result");
        for corruption in [Corruption::Wrong, Corruption::Zero] {
            CORRUPT.with(|cell| cell.set(Some(corruption)));
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut out = ZERO12;
                final_exponentiation(&mut out, &f)
            }));
            CORRUPT.with(|cell| cell.set(None));
            let payload = outcome.expect_err("a lying hint halts");
            assert_eq!(
                payload.downcast_ref::<&str>().copied(),
                Some("BN254's inverse hint failed its check"),
                "{corruption:?}"
            );
        }
    }
}
