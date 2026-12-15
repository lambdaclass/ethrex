//! BLS12_G2ADD and BLS12_MAP_FP2_TO_G2 (EIP-2537) on the twist E′: y² = x³ + 4ξ, in place on
//! ZisK's Fp2 operations ([`crate::bls12_381_tower`]), with [`crate::bls12_pairing`]'s affine
//! steps.
//!
//! A point is x ‖ y, each coordinate c0 ‖ c1, every element 64 bytes big-endian below p
//! ([`bls12_pairing::element`]); (0, 0) is the point at infinity, any other point must lie on the
//! twist. G2ADD takes no subgroup check (`bytes_to_g2` without one) and adds completely: the chord
//! for different x, the tangent for equal points, infinity for opposite ones.
//!
//! MAP_FP2_TO_G2 is py_ecc's `clear_cofactor_G2(map_to_curve_G2(u))`, the spec's call, which is
//! RFC 9380's map for BLS12-381 G2:
//! - the simplified SWU map to E″: y² = x³ + A′x + B′, 3-isogenous to E′, with Z = −(2 + u)
//!   ([`sswu`]): x1 = (−B′/A′)·(1 + 1/(Z²u⁴ + Zu²)), or B′/(Z·A′) when that denominator is 0;
//!   x = x1 when g(x1) is a square, else x2 = Zu²·x1 with g(x2) = Z³u⁶·g(x1); y = √g(x), its sign
//!   that of u (sgn0);
//! - the 3-isogeny to E′ ([`isogeny`]), infinity where its denominators vanish;
//! - multiplication by h_eff as RFC 9380's ψ-based formula ([`clear_cofactor`]), complete, since
//!   the point need not be in G2.
//!
//! Square roots come from ziskos's hint (`fcall_bls12_381_fp2_sqrt`), checked before use: either
//! r² = a, or r² = a·ξ, which proves a is not a square, ξ not being one. That proof needs a ≠ 0,
//! and g(x) ≠ 0 always: a root would be a point of order 2 on E″, whose order is E′'s, h2·r, odd.
//! When g(x1) is not a square, √g(x2) = u³·r·√(Z³/ξ), Z³/ξ being a square (Z and ξ both are not),
//! so one hint serves both cases. g(B′/(Z·A′)) is a square (a property of the constants above),
//! so the exceptional x1 is always taken. A hint that fails its check halts before any output
//! (`docs/hints.md`).
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use crate::bls12_381_tower::{
    Fp2, ONE, P, X_ABS, XI, ZERO, add, conjugate, inverse, mul, square, sub,
};
use crate::bls12_g2_msm::{PSI_C1, PSI_C2, PSI2_C1};
use crate::bls12_pairing::{chord, element, step, tangent};

/// An affine twist point, x ‖ y.
pub(crate) type G2 = [Fp2; 2];
/// A twist point or, for `None`, the point at infinity.
pub(crate) type Point = Option<G2>;

/// 4ξ, the twist's b.
static FOUR_XI: Fp2 = [4, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0];

/// A′ = 240·u, the 3-isogenous curve's a.
static SSWU_A2: Fp2 = [
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x00000000000000F0,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];
/// B′ = 1012·(1 + u), its b.
static SSWU_B2: Fp2 = [
    0x00000000000003F4,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x00000000000003F4,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];
/// Z = −(2 + u).
static SSWU_Z2: Fp2 = [
    0xB9FEFFFFFFFFAAA9,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
    0xB9FEFFFFFFFFAAAA,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
];
/// −B′/A′.
static MINUS_B_OVER_A2: Fp2 = [
    0x725D8CCCCCCCB1C3,
    0xD6834443DA498888,
    0x02CF75E62BFC4DF1,
    0x9B8C2D3F6F3F7923,
    0xFE2F284F0CC6E5AA,
    0x083C12791ABDD5D2,
    0x47A173333332F8E8,
    0x4828BBBAD70A7777,
    0x64615CBACAB4A832,
    0xC8EB1E458445999C,
    0x4CEC7F673684C72C,
    0x11C4FF711EC210C7,
];
/// B′/(Z·A′), x1 when Z²u⁴ + Zu² = 0.
static X1_EXCEPTIONAL2: Fp2 = [
    0xE3AC4F5C28F5BD27,
    0x5E1A40DA5EDB81B4,
    0x66F64AC7A265A930,
    0xEBE8D5D97CA64B6D,
    0x32D63B43028E2DEE,
    0x01A59D4B6BBF912A,
    0x0EFA11EB851E7336,
    0x045D3D6F94C17AE1,
    0x324DF24A0F7FFA93,
    0xA0BCC9F87D923077,
    0xB298F5ED3BA1230A,
    0x15103A07F641331B,
];
/// A root of Z³/ξ.
static ROOT_Z3_OVER_XI: Fp2 = [
    0xA09D9310DA7648C5,
    0x1048D9DBB78BF8E5,
    0x9E449523F465684B,
    0x964137CFF53F49CB,
    0x96FB09E1B18E9995,
    0x13179B340785DB3F,
    0x4395E654BFE405BB,
    0xA577B442B5A15A8C,
    0xC335C3D494D4C868,
    0x9CCD45B67E192580,
    0x0512A4A805BEAAF5,
    0x01E006683D6DE058,
];
/// ISO2_X_NUM: 4 coefficients, the constant term first.
static ISO2_X_NUM: [u64; 48] = [
    0x6238AAAAAAAA97D6,
    0x5C2638E343D9C71C,
    0x88B58423C50AE15D,
    0x32C52D39FD3A042A,
    0xBB5B7A9A47D7ED85,
    0x05C759507E8E333E,
    0x6238AAAAAAAA97D6,
    0x5C2638E343D9C71C,
    0x88B58423C50AE15D,
    0x32C52D39FD3A042A,
    0xBB5B7A9A47D7ED85,
    0x05C759507E8E333E,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x26A9FFFFFFFFC71A,
    0x1472AAA9CB8D5555,
    0x9A208C6B4F20A418,
    0x984F87ADF7AE0C7F,
    0x32126FCED787C88F,
    0x11560BF17BAA99BC,
    0x26A9FFFFFFFFC71E,
    0x1472AAA9CB8D5555,
    0x9A208C6B4F20A418,
    0x984F87ADF7AE0C7F,
    0x32126FCED787C88F,
    0x11560BF17BAA99BC,
    0x9354FFFFFFFFE38D,
    0x0A395554E5C6AAAA,
    0xCD104635A790520C,
    0xCC27C3D6FBD7063F,
    0x190937E76BC3E447,
    0x08AB05F8BDD54CDE,
    0x88E2AAAAAAAA5ED1,
    0x7098E38D0F671C71,
    0x22D6108F142B8575,
    0xCB14B4E7F4E810AA,
    0xED6DEA691F5FB614,
    0x171D6541FA38CCFA,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];
/// ISO2_X_DEN: 3 coefficients, the constant term first.
static ISO2_X_DEN: [u64; 36] = [
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0xB9FEFFFFFFFFAA63,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
    0x000000000000000C,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0xB9FEFFFFFFFFAA9F,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
    0x0000000000000001,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];
/// ISO2_Y_NUM: 4 coefficients, the constant term first.
static ISO2_Y_NUM: [u64; 48] = [
    0x12CFC71C71C6D706,
    0xFC8C25EBF8C92F68,
    0xF54439D87D27E500,
    0x0F7DA5D4A07F649B,
    0x59A4C18B076D1193,
    0x1530477C7AB4113B,
    0x12CFC71C71C6D706,
    0xFC8C25EBF8C92F68,
    0xF54439D87D27E500,
    0x0F7DA5D4A07F649B,
    0x59A4C18B076D1193,
    0x1530477C7AB4113B,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x6238AAAAAAAA97BE,
    0x5C2638E343D9C71C,
    0x88B58423C50AE15D,
    0x32C52D39FD3A042A,
    0xBB5B7A9A47D7ED85,
    0x05C759507E8E333E,
    0x26A9FFFFFFFFC71C,
    0x1472AAA9CB8D5555,
    0x9A208C6B4F20A418,
    0x984F87ADF7AE0C7F,
    0x32126FCED787C88F,
    0x11560BF17BAA99BC,
    0x9354FFFFFFFFE38F,
    0x0A395554E5C6AAAA,
    0xCD104635A790520C,
    0xCC27C3D6FBD7063F,
    0x190937E76BC3E447,
    0x08AB05F8BDD54CDE,
    0xE1B371C71C718B10,
    0x4E79097A56DC4BD9,
    0xB0E977C69AA27452,
    0x761B0F37A1E26286,
    0xFBF7043DE3811AD0,
    0x124C9AD43B6CF79B,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];
/// ISO2_Y_DEN: 4 coefficients, the constant term first.
static ISO2_Y_DEN: [u64; 48] = [
    0xB9FEFFFFFFFFA8FB,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
    0xB9FEFFFFFFFFA8FB,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0xB9FEFFFFFFFFA9D3,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
    0x0000000000000012,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0xB9FEFFFFFFFFAA99,
    0x1EABFFFEB153FFFF,
    0x6730D2A0F6B0F624,
    0x64774B84F38512BF,
    0x4B1BA7B6434BACD7,
    0x1A0111EA397FE69A,
    0x0000000000000001,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];

/// p1 + p2 for two encoded twist points, or `None` when one is not a point on the twist.
///
/// Out of line: inlined into `evm::precompiles::run`, it would reshape that function's frame and
/// dispatch for every precompile.
#[inline(never)]
pub(crate) fn add_points(p1: &[u8; 256], p2: &[u8; 256]) -> Option<[u8; 256]> {
    let a = decode(p1)?;
    let b = decode(p2)?;
    Some(encode(&sum(a, &b)))
}

/// The G2 point an encoded Fp2 element maps to, or `None` when an element is p or more.
#[inline(never)]
pub(crate) fn map_fp2_to_g2(encoded: &[u8; 128]) -> Option<[u8; 256]> {
    let mut u = ZERO;
    for (limbs, bytes) in u
        .as_chunks_mut::<6>()
        .0
        .iter_mut()
        .zip(encoded.as_chunks::<64>().0)
    {
        *limbs = element(bytes)?;
    }
    let [x, y] = sswu(&u);
    Some(encode(&clear_cofactor(&isogeny(&x, &y))))
}

/// A point from its 256 bytes: `None` for an element at p or above or a point off the twist,
/// `Some(None)` for the point at infinity.
fn decode(encoded: &[u8; 256]) -> Option<Point> {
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
        return Some(None);
    }
    on_twist(&point).then_some(Some(point))
}

/// y² = x³ + 4ξ, compared on canonical results.
pub(crate) fn on_twist(point: &G2) -> bool {
    let [x, y] = point;
    let mut right = *x;
    square(&mut right);
    mul(&mut right, x);
    add(&mut right, &FOUR_XI);
    let mut left = *y;
    square(&mut left);
    left == right
}

/// The 256-byte encoding of a canonical point, all zero for the point at infinity.
fn encode(point: &Point) -> [u8; 256] {
    let mut out = [0u8; 256];
    if let Some(point) = point {
        for (bytes, limbs) in out
            .as_chunks_mut::<64>()
            .0
            .iter_mut()
            .zip(point.as_flattened().as_chunks::<6>().0)
        {
            for (chunk, limb) in bytes[16..]
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(limbs.iter().rev())
            {
                *chunk = limb.to_be_bytes();
            }
        }
    }
    out
}

/// a + b, complete: the chord for different x, the tangent for a = b, infinity for a = −b.
fn sum(a: Point, b: &Point) -> Point {
    let mut out = a;
    if let Some(q) = b {
        add_to(&mut out, q);
    }
    out
}

/// `sum += q` in place for a finite q, complete as [`sum`] is.
pub(crate) fn add_to(sum: &mut Point, q: &G2) {
    let Some(t) = sum else {
        *sum = Some(*q);
        return;
    };
    match chord(t, q) {
        Some(lambda) => step(t, &lambda, &q[0], None, &mut [ZERO; 2]),
        None if t[1] == q[1] => double_in_place(sum),
        None => *sum = None,
    }
}

/// `sum = 2·sum` in place, the point at infinity staying there and arising for y = 0.
pub(crate) fn double_in_place(sum: &mut Point) {
    let Some(t) = sum else {
        return;
    };
    match tangent(t) {
        Some(lambda) => {
            let x_t = t[0];
            step(t, &lambda, &x_t, None, &mut [ZERO; 2]);
        }
        None => *sum = None,
    }
}

/// −p.
fn negated(p: &Point) -> Point {
    p.map(|[x, y]| {
        let mut minus = ZERO;
        sub(&mut minus, &y);
        [x, minus]
    })
}

/// [|x|]p, complete, by the bits of |x| below the top one.
fn times_abs_x(p: &Point) -> Point {
    let mut t = *p;
    for bit in (0..u64::BITS - 1).rev() {
        double_in_place(&mut t);
        if (X_ABS >> bit) & 1 == 1 {
            t = sum(t, p);
        }
    }
    t
}

/// ψ(p) = (conj(x)·ξ^(−(p−1)/3), conj(y)·ξ^(−(p−1)/2)), the twist's Frobenius endomorphism.
fn psi(p: &Point) -> Point {
    p.map(|[mut x, mut y]| {
        conjugate(&mut x);
        mul(&mut x, &PSI_C1);
        conjugate(&mut y);
        mul(&mut y, &PSI_C2);
        [x, y]
    })
}

/// ψ²(p) = (x·ξ^(−(p²−1)/3), −y).
fn psi2(p: &Point) -> Point {
    p.map(|[mut x, y]| {
        mul(&mut x, &PSI2_C1);
        let mut minus = ZERO;
        sub(&mut minus, &y);
        [x, minus]
    })
}

/// [h_eff]p by RFC 9380's `clear_cofactor_bls12381_g2` (appendix G.3), with c1 = x = −|x|:
/// t1 = [x]P, t2 = ψ(P), t3 = ψ²(2P) − t2, t2 = [x](t1 + t2), t3 = t3 + t2 − t1, then t3 − P.
fn clear_cofactor(p: &Point) -> Point {
    let t1 = negated(&times_abs_x(p));
    let mut t2 = psi(p);
    let mut t3 = psi2(&sum(*p, p));
    t3 = sum(t3, &negated(&t2));
    t2 = sum(t1, &t2);
    t2 = negated(&times_abs_x(&t2));
    t3 = sum(t3, &t2);
    t3 = sum(t3, &negated(&t1));
    sum(t3, &negated(p))
}

/// RFC 9380's simplified SWU map of u to E″, as the module documentation describes.
fn sswu(u: &Fp2) -> G2 {
    let mut u2 = *u;
    square(&mut u2);
    let mut z_u2 = u2;
    mul(&mut z_u2, &SSWU_Z2);
    let mut denominator = z_u2;
    square(&mut denominator);
    add(&mut denominator, &z_u2);
    let x1 = if denominator == ZERO {
        X1_EXCEPTIONAL2
    } else {
        let mut x1 = inverse(&denominator);
        add(&mut x1, &ONE);
        mul(&mut x1, &MINUS_B_OVER_A2);
        x1
    };
    let (x, mut y) = match square_root(&g(&x1)) {
        Ok(root) => (x1, root),
        Err(root) => {
            let mut x2 = z_u2;
            mul(&mut x2, &x1);
            let mut y2 = root;
            mul(&mut y2, &ROOT_Z3_OVER_XI);
            mul(&mut y2, &u2);
            mul(&mut y2, u);
            (x2, y2)
        }
    };
    if sgn0(u) != sgn0(&y) {
        let mut minus = ZERO;
        sub(&mut minus, &y);
        y = minus;
    }
    [x, y]
}

/// g(x) = x³ + A′x + B′, E″'s right side.
fn g(x: &Fp2) -> Fp2 {
    let mut out = *x;
    square(&mut out);
    add(&mut out, &SSWU_A2);
    mul(&mut out, x);
    add(&mut out, &SSWU_B2);
    out
}

/// RFC 9380's sgn0 for a canonical element of Fp2: c0's parity, or c1's when c0 is 0.
fn sgn0(a: &Fp2) -> bool {
    if a[..6] == [0; 6] {
        a[6] & 1 == 1
    } else {
        a[0] & 1 == 1
    }
}

/// The 3-isogeny from E″ to E′: (x_num/x_den, y·y_num/y_den), RFC 9380 appendix E.3, with one
/// inverse; the point at infinity where a denominator vanishes.
fn isogeny(x: &Fp2, y: &Fp2) -> Point {
    let x_num = horner(&ISO2_X_NUM, x);
    let x_den = horner(&ISO2_X_DEN, x);
    let y_num = horner(&ISO2_Y_NUM, x);
    let y_den = horner(&ISO2_Y_DEN, x);
    let mut denominators = x_den;
    mul(&mut denominators, &y_den);
    if denominators == ZERO {
        return None;
    }
    let scale = inverse(&denominators);
    let mut out_x = x_num;
    mul(&mut out_x, &y_den);
    mul(&mut out_x, &scale);
    let mut out_y = *y;
    mul(&mut out_y, &y_num);
    mul(&mut out_y, &x_den);
    mul(&mut out_y, &scale);
    Some([out_x, out_y])
}

/// Σ k_i·x^i for coefficients stored constant term first, by Horner's rule.
fn horner(coefficients: &[u64], x: &Fp2) -> Fp2 {
    let mut terms = coefficients.as_chunks::<12>().0.iter().rev();
    let mut out = terms.next().copied().unwrap_or(ZERO);
    for term in terms {
        mul(&mut out, x);
        add(&mut out, term);
    }
    out
}

/// √a from ziskos's hint, checked before use: `Ok(r)` with r² = a, or `Err(r)` with r² = a·ξ,
/// proof that a nonzero a is not a square. The root must be canonical, its sign being read.
fn square_root(a: &Fp2) -> Result<Fp2, Fp2> {
    let mut hint = [0u64; 13];
    // SAFETY: 12 readable limbs and 13 writable ones.
    unsafe { syscall::guest_zisk_bls12_381_fp2_sqrt(a.as_ptr(), hint.as_mut_ptr()) };
    let mut root = ZERO;
    root.copy_from_slice(&hint[1..]);
    if !root.as_chunks::<6>().0.iter().all(below_p) {
        halt();
    }
    let mut squared = root;
    square(&mut squared);
    match hint[0] {
        1 if squared == *a => Ok(root),
        0 => {
            let mut target = *a;
            mul(&mut target, &XI);
            if squared != target {
                halt();
            }
            Err(root)
        }
        _ => halt(),
    }
}

fn below_p(limbs: &[u64; 6]) -> bool {
    for (limb, modulus) in limbs.iter().zip(P).rev() {
        if *limb != modulus {
            return *limb < modulus;
        }
    }
    false
}

/// The deliberate halt of a failed hint check, before any output; no honest prover reaches it.
#[cold]
fn halt() -> ! {
    panic!("BLS12-381's square root hint failed its check");
}

/// `bin/zisk`'s wrapper of ziskos's square root hint, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// ziskos's `fcall_bls12_381_fp2_sqrt` of the 12 limbs at `a` into 13 at `out`: 1 and √a,
        /// or 0 and √(a·ξ), unchecked.
        pub fn guest_zisk_bls12_381_fp2_sqrt(a: *const u64, out: *mut u64);
    }
}

/// The hint through blst, honest unless `LIE` says otherwise.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
pub(crate) mod syscall {
    use core::cell::Cell;

    use blst::{blst_fp2, blst_fp2_mul, blst_fp2_sqrt};

    use crate::bls12_381_tower::syscall::{fp2, limbs};
    use crate::bls12_381_tower::{Fp2, XI};

    /// How the hint lies: a wrong root, the wrong flag, or a root lifted by p.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Lie {
        Root,
        Flag,
        NonCanonical,
    }

    thread_local! {
        pub(crate) static LIE: Cell<Option<Lie>> = const { Cell::new(None) };
        pub(crate) static ROOTS: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) unsafe fn guest_zisk_bls12_381_fp2_sqrt(a: *const u64, out: *mut u64) {
        ROOTS.with(|count| count.set(count.get() + 1));
        // SAFETY: the caller passes 12 readable limbs and 13 writable ones.
        let (a, out) = unsafe { (&*a.cast::<Fp2>(), &mut *out.cast::<[u64; 13]>()) };
        let mut root = blst_fp2::default();
        // SAFETY: live elements.
        let mut square = unsafe { blst_fp2_sqrt(&mut root, &fp2(a)) };
        if !square {
            let mut shifted = blst_fp2::default();
            // SAFETY: live elements.
            unsafe {
                blst_fp2_mul(&mut shifted, &fp2(a), &fp2(&XI));
                assert!(blst_fp2_sqrt(&mut root, &shifted), "a·ξ is a square");
            }
        }
        let mut root = limbs(&root);
        match LIE.with(Cell::get) {
            Some(Lie::Root) => root[0] ^= 1,
            Some(Lie::Flag) => square = !square,
            Some(Lie::NonCanonical) => {
                let (sum, carry) = root[0].overflowing_add(crate::bls12_381_tower::P[0]);
                root[0] = sum;
                let mut carry = carry;
                for (limb, modulus) in root[1..6].iter_mut().zip(&crate::bls12_381_tower::P[1..]) {
                    let (sum, first) = limb.overflowing_add(*modulus);
                    let (sum, second) = sum.overflowing_add(u64::from(carry));
                    *limb = sum;
                    carry = first || second;
                }
            }
            None => {}
        }
        out[0] = u64::from(square);
        out[1..].copy_from_slice(&root);
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use blst::{
        BLST_ERROR, blst_fp2, blst_fp2_cneg, blst_fp2_inverse, blst_fp2_sqrt, blst_p2,
        blst_p2_affine, blst_p2_affine_generator, blst_p2_affine_is_inf, blst_p2_from_affine,
        blst_p2_mult, blst_p2_to_affine, blst_p2_uncompress,
    };

    use super::syscall::{LIE, Lie, ROOTS};
    use super::*;
    use crate::bls12_381_tower::syscall::{INVERSES, OPERATIONS, fp_limbs, fp2, limbs};
    use crate::bls12_381_tower::tests::next;
    use crate::host::bigint;
    use crate::{Crypto, HostCrypto};

    /// The twist's cofactor and G2's order, for points of small order.
    const H2: &str = "05d543a95414e7f1091d50792876a202cd91de4547085abaa68a205b2e5a7ddfa628f1cb4d9e82ef21537e293a6691ae1616ec6e786f0c70cf1c38e31c7238e5";
    const R: &str = "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001";

    /// py_ecc's H_EFF_G2, the scalar `clear_cofactor_G2` multiplies by.
    const H_EFF: &str = "0bc69f08f2ee75b3584c6a0ea91b352888e2a8e9145ad7689986ff031508ffe1329c2f178731db956d82bf015d1212b02ec0ec69d7477c1ae954cbc06689f6a359894c0adebbf6b4e8020005aaa95551";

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

    /// A point's 256 bytes; blst's point at infinity is (0, 0).
    fn encoded(q: &blst_p2_affine) -> [u8; 256] {
        let mut out = [0u8; 256];
        let elements = [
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

    fn mul_by(q: &blst_p2_affine, k: &[u64]) -> blst_p2_affine {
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
    }

    fn negated_point(q: &blst_p2_affine) -> blst_p2_affine {
        let mut out = *q;
        // SAFETY: live elements.
        unsafe { blst_fp2_cneg(&mut out.y, &q.y, true) };
        out
    }

    /// Twist points from x = (start + 1, 0), (start + 2, 0), …, skipping x with no point: nearly
    /// all outside G2.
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

    fn g2_points(count: usize, state: &mut u64) -> Vec<blst_p2_affine> {
        (0..count)
            .map(|_| {
                let k = [next(state), next(state), next(state), next(state) >> 2];
                // SAFETY: blst's generator is a static point.
                mul_by(unsafe { &*blst_p2_affine_generator() }, &k)
            })
            .collect()
    }

    fn both_add(a: &[u8; 256], b: &[u8; 256]) -> Option<[u8; 256]> {
        let expected = HostCrypto.bls12_g2_add(a, b);
        assert_eq!(add_points(a, b), expected);
        expected
    }

    /// Sums of G2 points and of twist points outside G2: distinct, equal, opposite, and with the
    /// point at infinity on either side or both, against blst.
    #[test]
    fn addition_matches_blst() {
        let mut state = 51;
        let mut points = g2_points(4, &mut state);
        points.extend(twist_points(4, 0));
        let infinity = [0u8; 256];
        for (index, a) in points.iter().enumerate() {
            let encoded_a = encoded(a);
            assert!(both_add(&encoded_a, &encoded_a).is_some());
            assert_eq!(
                both_add(&encoded_a, &encoded(&negated_point(a))),
                Some(infinity)
            );
            assert_eq!(both_add(&encoded_a, &infinity), Some(encoded_a));
            assert_eq!(both_add(&infinity, &encoded_a), Some(encoded_a));
            for b in &points[index + 1..] {
                assert!(both_add(&encoded_a, &encoded(b)).is_some());
            }
        }
        assert_eq!(both_add(&infinity, &infinity), Some(infinity));
    }

    /// Each element at p and with a padding byte set, and a point off the twist, in either
    /// position, against blst.
    #[test]
    fn invalid_points_are_rejected() {
        let mut state = 52;
        let valid = encoded(&g2_points(1, &mut state)[0]);
        let mut bad = Vec::new();
        for element in 0..4 {
            let mut point = valid;
            point[element * 64..(element + 1) * 64].copy_from_slice(&element_bytes(&P));
            bad.push(point);
            let mut point = valid;
            point[element * 64 + 15] = 1;
            bad.push(point);
        }
        let mut off_twist = valid;
        off_twist[255] ^= 1;
        bad.push(off_twist);
        for point in &bad {
            assert_eq!(both_add(point, &valid), None);
            assert_eq!(both_add(&valid, point), None);
        }
    }

    fn both_map(u: &[u8; 128]) -> Option<[u8; 256]> {
        let expected = HostCrypto.bls12_map_fp2_to_g2(u);
        assert_eq!(map_fp2_to_g2(u), expected);
        expected
    }

    fn fp2_bytes(element: &Fp2) -> [u8; 128] {
        let mut out = [0u8; 128];
        for (chunk, half) in out
            .as_chunks_mut::<64>()
            .0
            .iter_mut()
            .zip(element.as_chunks::<6>().0)
        {
            *chunk = element_bytes(half);
        }
        out
    }

    fn random_element(state: &mut u64) -> Fp2 {
        let mut out = ZERO;
        for half in out.as_chunks_mut::<6>().0 {
            for limb in half.iter_mut() {
                *limb = next(state);
            }
            half[5] &= (1 << 60) - 1;
        }
        out
    }

    /// Random u and the edges: 0 (the exceptional denominator, its only root), ±1, a zero real
    /// part (sgn0 reading c1), p − 1 in each part. BLS12_MAP_CASES sets the count of random u for
    /// a long run.
    #[test]
    fn the_map_matches_blst() {
        let cases: usize = std::env::var("BLS12_MAP_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(16);
        let mut state = 53;
        let mut inputs = vec![ZERO, ONE];
        let mut minus_one = ZERO;
        sub(&mut minus_one, &ONE);
        inputs.push(minus_one);
        let mut imaginary = ZERO;
        imaginary[6] = 1;
        inputs.push(imaginary);
        let mut p_minus_one = ZERO;
        for half in p_minus_one.as_chunks_mut::<6>().0 {
            half.copy_from_slice(&P);
            half[0] -= 1;
        }
        inputs.push(p_minus_one);
        // Z²u⁴ + Zu² = 0 only at u = 0: its other roots would be √(−1/Z), and −1/Z is not a
        // square.
        let mut minus_inverse_z = blst_fp2::default();
        let mut root = blst_fp2::default();
        // SAFETY: live elements.
        unsafe {
            blst_fp2_inverse(&mut minus_inverse_z, &fp2(&SSWU_Z2));
            let inverse = minus_inverse_z;
            blst_fp2_cneg(&mut minus_inverse_z, &inverse, true);
            assert!(
                !blst_fp2_sqrt(&mut root, &minus_inverse_z),
                "−1/Z is not a square"
            );
        }
        for _ in 0..cases {
            let mut u = random_element(&mut state);
            inputs.push(u);
            u[..6].fill(0);
            inputs.push(u);
        }
        for u in &inputs {
            assert!(both_map(&fp2_bytes(u)).is_some(), "{u:?}");
        }
        for half in 0..2 {
            let mut at_p = fp2_bytes(&ZERO);
            at_p[half * 64..(half + 1) * 64].copy_from_slice(&element_bytes(&P));
            assert_eq!(both_map(&at_p), None);
            let mut padded = fp2_bytes(&ONE);
            padded[half * 64 + 15] = 1;
            assert_eq!(both_map(&padded), None);
        }
    }

    fn point_of(q: &blst_p2_affine) -> Point {
        // SAFETY: a live point.
        if unsafe { blst_p2_affine_is_inf(q) } {
            None
        } else {
            Some([limbs(&q.x), limbs(&q.y)])
        }
    }

    /// The ψ formula is the multiplication by h_eff on twist points, inside G2 or not, among them
    /// points whose multiples meet the point at infinity on the way.
    #[test]
    fn clearing_the_cofactor_multiplies_by_h_eff() {
        let h_eff = bigint::from_be_bytes(&primitives::hex::decode(H_EFF).expect("hex"));
        let mut state = 54;
        let mut points = twist_points(8, 100);
        points.extend(g2_points(2, &mut state));
        // Points of order 13 and 2713, whose chains meet the point at infinity: a twist point
        // times h2·r with every factor of the prime divided out, then times the prime while that
        // stays finite.
        let twist_order = bigint::mul(
            &bigint::from_be_bytes(&primitives::hex::decode(H2).expect("hex")),
            &bigint::from_be_bytes(&primitives::hex::decode(R).expect("hex")),
        );
        for prime in [13u64, 2713] {
            let mut cofactor = twist_order.clone();
            loop {
                let (quotient, remainder) = bigint::div_rem(&cofactor, &[prime]);
                if remainder.iter().any(|limb| *limb != 0) {
                    break;
                }
                cofactor = quotient;
            }
            for point in twist_points(4, 5000) {
                let mut small = mul_by(&point, &cofactor);
                if point_of(&small).is_none() {
                    continue;
                }
                while point_of(&mul_by(&small, &[prime])).is_some() {
                    small = mul_by(&small, &[prime]);
                }
                points.push(small);
            }
        }
        for point in &points {
            assert_eq!(
                clear_cofactor(&point_of(point)),
                point_of(&mul_by(point, &h_eff)),
                "h_eff·P"
            );
        }
        assert_eq!(clear_cofactor(&None), None);
    }

    /// A wrong root, a wrong flag and a root lifted by p each halt before any output.
    #[test]
    fn a_lying_root_hint_halts() {
        let u = fp2_bytes(&ONE);
        let honest = map_fp2_to_g2(&u);
        for lie in [Lie::Root, Lie::Flag, Lie::NonCanonical] {
            LIE.with(|cell| cell.set(Some(lie)));
            let outcome = catch_unwind(AssertUnwindSafe(|| map_fp2_to_g2(&u)));
            LIE.with(|cell| cell.set(None));
            assert!(outcome.is_err(), "{lie:?} halts");
        }
        assert_eq!(map_fp2_to_g2(&u), honest);
    }

    #[test]
    fn calls_count_their_operations() {
        let mut state = 55;
        let points = g2_points(2, &mut state);
        let (a, b) = (encoded(&points[0]), encoded(&points[1]));
        let count = |run: &dyn Fn()| {
            OPERATIONS.with(|cell| cell.set(0));
            INVERSES.with(|cell| cell.set(0));
            ROOTS.with(|cell| cell.set(0));
            run();
            (
                OPERATIONS.with(Cell::get),
                INVERSES.with(Cell::get),
                ROOTS.with(Cell::get),
            )
        };
        let add = count(&|| {
            add_points(&a, &b);
        });
        let map = count(&|| {
            map_fp2_to_g2(&fp2_bytes(&random_element(&mut 56)));
        });
        println!("add: {add:?}, map: {map:?} (operations, inverses, roots)");
        // Two twist checks (4 each) and a chord (1 inverse).
        assert_eq!(add.1, 1);
        assert_eq!(map.2, 1);
    }
}
