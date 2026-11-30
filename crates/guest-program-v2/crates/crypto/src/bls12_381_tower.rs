//! BLS12-381's Fp12 tower and final exponentiation, f ↦ f^((p¹² − 1)/r) up to the power 3, on
//! ZisK's Fp2 operations `bls12_381_complex_add`, `_sub` and `_mul`. Each overwrites its first
//! operand, so every operation runs in place on the element's own limbs; ziskos's copies both
//! operands into a parameter block and back and returns every Fp12 by value, which costs it more
//! than the operations themselves.
//!
//! The tower is EIP-2537's and ziskos's: Fp2 = Fp[u]/(u² + 1), Fp6 = Fp2[v]/(v³ − ξ) with
//! ξ = 1 + u, Fp12 = Fp6[w]/(w² − v). An [`Fp12`] is `[[c0, c1, c2], [c3, c4, c5]]` for
//! (c0 + c1·v + c2·v²) + (c3 + c4·v + c5·v²)·w, each ci an [`Fp2`] as real ‖ imaginary part in
//! little-endian limbs, six to a part, always canonical: every operation's result is.
//!
//! The exponent splits as (p⁶ − 1)·(p² + 1)·λ with λ = (p⁴ − p² + 1)/r:
//! - the easy part, m = f^((p⁶ − 1)(p² + 1)): conj(f)/f, conjugation being the p⁶-power
//!   Frobenius, then that times its own p²-power Frobenius. m then lies in the cyclotomic
//!   subgroup, of order dividing p⁴ − p² + 1, where conjugation is the inverse.
//! - the hard part raises m to 3λ = (x − 1)²·(x + p)·(x² + p² − 1) + 3 (Hayashida, Hayasaka and
//!   Teruya, "Efficient final exponentiation via cyclotomic structure for pairings over families
//!   of elliptic curves", ePrint 2020/875), five powers by the curve parameter x and two Frobenius
//!   maps. The result is the pairing value cubed: 3 is coprime to r, so it is 1 exactly when the
//!   value is, which is all a pairing check asks. [`hard_part`] is generic over its operations,
//!   and the tests run it over exponents to derive 3λ from the chain itself.
//! - x = −0xd201000000010000 has six nonzero bits; a power by |x| squares in Karabina's
//!   compressed form (2010), which holds only in the cyclotomic subgroup, and decompresses at
//!   each set bit with one inverse; a power by x is its conjugate.
//!
//! The inverses come from ziskos's hint (`fcall_bls12_381_fp2_inv`, the one its own pairing
//! uses), checked before any use: a·a⁻¹ must be 1, compared on the operation's canonical output,
//! so a non-canonical inverse is the same element and as good as the canonical one as an
//! operand, which is all it is used as. A hint that fails halts before any output
//! (`docs/hints.md`). A final exponentiation asks it 31 times, always for a nonzero
//! element: once for the easy part's Fp6 inverse, and once per decompression, at the six set bits
//! of |x| in each of the five powers by x.
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

/// An element of Fp2 = Fp[u]/(u² + 1): real ‖ imaginary part, little-endian limbs.
pub(crate) type Fp2 = [u64; 12];
pub(crate) type Fp6 = [Fp2; 3];
pub(crate) type Fp12 = [Fp6; 2];

pub(crate) const ZERO: Fp2 = [0; 12];
pub(crate) const ZERO6: Fp6 = [ZERO; 3];
pub(crate) const ZERO12: Fp12 = [ZERO6; 2];

/// The base field's modulus.
pub(crate) const P: [u64; 6] = [
    0xB9FE_FFFF_FFFF_AAAB,
    0x1EAB_FFFE_B153_FFFF,
    0x6730_D2A0_F6B0_F624,
    0x6477_4B84_F385_12BF,
    0x4B1B_A7B6_434B_ACD7,
    0x1A01_11EA_397F_E69A,
];

// Operands of the operations, read through pointers, so statics rather than constants: one copy
// each in the image instead of one on the stack at every use.
pub(crate) static ONE: Fp2 = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
/// ξ = 1 + u, the cubic non-residue that defines Fp6.
pub(crate) static XI: Fp2 = [1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0];
pub(crate) static THREE: Fp2 = [3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
static FOUR: Fp2 = [4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
/// 3·ξ.
static THREE_XI: Fp2 = [3, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0];
/// 3·(ξ + 1).
static THREE_XI_PLUS_THREE: Fp2 = [6, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0];
/// −1, as p − 1.
pub(crate) static MINUS_ONE: Fp2 = [
    0xB9FEFFFFFFFFAAAA,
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
];

/// −2.
static MINUS_TWO: Fp2 = [
    0xB9FEFFFFFFFFAAA9,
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
];

/// −3.
static MINUS_THREE: Fp2 = [
    0xB9FEFFFFFFFFAAA8,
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
];

/// −ξ.
static MINUS_XI: Fp2 = [
    0xB9FEFFFFFFFFAAAA,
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

/// `GAMMA[k − 1][i − 1]` = ξ^(i·(p^k − 1)/6): the p^k-power Frobenius multiplies the coefficient
/// of w^i by it, since w^6 = ξ. The tests derive every entry from that definition.
pub(crate) static GAMMA: [[Fp2; 5]; 3] = [
    [
        [
            0x8D0775ED92235FB8,
            0xF67EA53D63E7813D,
            0x7B2443D784BAB9C4,
            0x0FD603FD3CBD5F4F,
            0xC231BEB4202C0D1F,
            0x1904D3BF02BB0667,
            0x2CF78A126DDC4AF3,
            0x282D5AC14D6C7EC2,
            0xEC0C8EC971F63C5F,
            0x54A14787B6C7B36F,
            0x88E9E902231F9FB8,
            0x00FC3E2B36C4E032,
        ],
        [
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x8BFD00000000AAAC,
            0x409427EB4F49FFFD,
            0x897D29650FB85F9B,
            0xAA0D857D89759AD4,
            0xEC02408663D4DE85,
            0x1A0111EA397FE699,
        ],
        [
            0xC81084FBEDE3CC09,
            0xEE67992F72EC05F4,
            0x77F76E17009241C5,
            0x48395DABC2D3435E,
            0x6831E36D6BD17FFE,
            0x06AF0E0437FF400B,
            0xC81084FBEDE3CC09,
            0xEE67992F72EC05F4,
            0x77F76E17009241C5,
            0x48395DABC2D3435E,
            0x6831E36D6BD17FFE,
            0x06AF0E0437FF400B,
        ],
        [
            0x8BFD00000000AAAD,
            0x409427EB4F49FFFD,
            0x897D29650FB85F9B,
            0xAA0D857D89759AD4,
            0xEC02408663D4DE85,
            0x1A0111EA397FE699,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
        ],
        [
            0x9B18FAE980078116,
            0xC63A3E6E257F8732,
            0x8BEADF4D8E9C0566,
            0xF39816240C0B8FEE,
            0xDF47FA6B48B1E045,
            0x05B2CFD9013A5FD8,
            0x1EE605167FF82995,
            0x5871C1908BD478CD,
            0xDB45F3536814F0BD,
            0x70DF3560E77982D0,
            0x6BD3AD4AFA99CC91,
            0x144E4211384586C1,
        ],
    ],
    [
        [
            0x2E01FFFFFFFEFFFF,
            0xDE17D813620A0002,
            0xDDB3A93BE6F89688,
            0xBA69C6076A0F77EA,
            0x5F19672FDF76CE51,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
        ],
        [
            0x2E01FFFFFFFEFFFE,
            0xDE17D813620A0002,
            0xDDB3A93BE6F89688,
            0xBA69C6076A0F77EA,
            0x5F19672FDF76CE51,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
        ],
        [
            0xB9FEFFFFFFFFAAAA,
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
        ],
        [
            0x8BFD00000000AAAC,
            0x409427EB4F49FFFD,
            0x897D29650FB85F9B,
            0xAA0D857D89759AD4,
            0xEC02408663D4DE85,
            0x1A0111EA397FE699,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
        ],
        [
            0x8BFD00000000AAAD,
            0x409427EB4F49FFFD,
            0x897D29650FB85F9B,
            0xAA0D857D89759AD4,
            0xEC02408663D4DE85,
            0x1A0111EA397FE699,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
        ],
    ],
    [
        [
            0xF1EE7B04121BDEA2,
            0x304466CF3E67FA0A,
            0xEF396489F61EB45E,
            0x1C3DEDD930B1CF60,
            0xE2E9C448D77A2CD9,
            0x135203E60180A68E,
            0xC81084FBEDE3CC09,
            0xEE67992F72EC05F4,
            0x77F76E17009241C5,
            0x48395DABC2D3435E,
            0x6831E36D6BD17FFE,
            0x06AF0E0437FF400B,
        ],
        [
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000001,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
            0x0000000000000000,
        ],
        [
            0xF1EE7B04121BDEA2,
            0x304466CF3E67FA0A,
            0xEF396489F61EB45E,
            0x1C3DEDD930B1CF60,
            0xE2E9C448D77A2CD9,
            0x135203E60180A68E,
            0xF1EE7B04121BDEA2,
            0x304466CF3E67FA0A,
            0xEF396489F61EB45E,
            0x1C3DEDD930B1CF60,
            0xE2E9C448D77A2CD9,
            0x135203E60180A68E,
        ],
        [
            0xB9FEFFFFFFFFAAAA,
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
        ],
        [
            0xC81084FBEDE3CC09,
            0xEE67992F72EC05F4,
            0x77F76E17009241C5,
            0x48395DABC2D3435E,
            0x6831E36D6BD17FFE,
            0x06AF0E0437FF400B,
            0xF1EE7B04121BDEA2,
            0x304466CF3E67FA0A,
            0xEF396489F61EB45E,
            0x1C3DEDD930B1CF60,
            0xE2E9C448D77A2CD9,
            0x135203E60180A68E,
        ],
    ],
];

/// |x|, the curve parameter's absolute value: x = −0xd201000000010000.
pub(crate) const X_ABS: u64 = 0xD201_0000_0001_0000;

/// `a += b`.
#[inline(always)]
pub(crate) fn add(a: &mut Fp2, b: &Fp2) {
    // SAFETY: two live, aligned elements.
    unsafe { syscall::syscall_bls12_381_complex_add(a, b) };
}

/// `a −= b`.
#[inline(always)]
pub(crate) fn sub(a: &mut Fp2, b: &Fp2) {
    // SAFETY: as in `add`.
    unsafe { syscall::syscall_bls12_381_complex_sub(a, b) };
}

/// `a *= b`.
#[inline(always)]
pub(crate) fn mul(a: &mut Fp2, b: &Fp2) {
    // SAFETY: as in `add`.
    unsafe { syscall::syscall_bls12_381_complex_mul(a, b) };
}

/// `a *= a`, one operand for both. The operation reads both before it writes either: ziskemu
/// loads both operands before it computes (`opc_bls12_381_complex_mul`, core/src/zisk_ops.rs),
/// and the proof reads them at the step's memory slot +2 and writes at +3 (arith_eq_384's mem
/// inputs, as for every arith_eq operation).
#[inline(always)]
pub(crate) fn square(a: &mut Fp2) {
    let a: *mut Fp2 = a;
    // SAFETY: a live, aligned element, read before it is written, as above.
    unsafe { syscall::syscall_bls12_381_complex_mul(a, a) };
}

/// `a += a`, one operand for both, as in [`square`].
#[inline(always)]
pub(crate) fn double(a: &mut Fp2) {
    let a: *mut Fp2 = a;
    // SAFETY: as in `square`.
    unsafe { syscall::syscall_bls12_381_complex_add(a, a) };
}

/// The conjugate of an Fp2 element in place: its imaginary part negated, p − y, or 0 for 0.
pub(crate) fn conjugate(a: &mut Fp2) {
    let imaginary = &mut a[6..];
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
    // SAFETY: 12 readable limbs and 12 writable ones.
    unsafe { syscall::guest_zisk_bls12_381_fp2_inverse(a.as_ptr(), found.as_mut_ptr()) };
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
    panic!("BLS12-381's inverse hint failed its check");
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
fn add_v_times(a: &mut Fp6, b: &Fp6, negative: bool) {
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

/// `a = conj(a)`: the w half negated, the p⁶-power Frobenius.
pub(crate) fn conjugate12(a: &mut Fp12) {
    for x in a[1].iter_mut() {
        mul(x, &MINUS_ONE);
    }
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
    mul(t0, &MINUS_XI);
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

/// `out = a^x` for a in the cyclotomic subgroup: a^|x| conjugated, x being negative.
fn exp_by_x(out: &mut Fp12, a: &Fp12) {
    if !exp_by_abs_x_compressed(out, a) {
        exp_by_abs_x_plain(out, a);
    }
    conjugate12(out);
}

/// a^|x|, right to left over |x|'s bits: a's compressed square at each bit, decompressed and
/// multiplied in at the set ones; or false when a decompression divides by zero.
fn exp_by_abs_x_compressed(out: &mut Fp12, a: &Fp12) -> bool {
    let mut z = compress(a);
    let mut buffers = [ZERO12, ZERO12];
    let [first, second] = &mut buffers;
    let (mut acc, mut spare) = (first, second);
    let mut power = ZERO12;
    let mut started = false;
    for bit in 1..u64::BITS {
        square_compressed(&mut z);
        if (X_ABS >> bit) & 1 == 0 {
            continue;
        }
        if !decompress(&mut power, &z) {
            return false;
        }
        if started {
            mul12(spare, acc, &power);
            core::mem::swap(&mut acc, &mut spare);
        } else {
            *acc = power;
            started = true;
        }
    }
    *out = *acc;
    true
}

/// a^|x| with uncompressed squares, for any a in the cyclotomic subgroup.
fn exp_by_abs_x_plain(out: &mut Fp12, a: &Fp12) {
    let mut powers = [*a, ZERO12];
    let [first, second] = &mut powers;
    let (mut power, mut next) = (first, second);
    let mut buffers = [ZERO12, ZERO12];
    buffers[0][0][0] = ONE;
    let [first, second] = &mut buffers;
    let (mut acc, mut spare) = (first, second);
    for bit in 1..u64::BITS {
        square12(next, power);
        core::mem::swap(&mut power, &mut next);
        if (X_ABS >> bit) & 1 == 1 {
            mul12(spare, acc, power);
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

/// `out = m^(3λ)`, 3λ = (x − 1)²·(x + p)·(x² + p² − 1) + 3, for m in the cyclotomic subgroup:
/// y0 = m^(x − 1), y1 = y0^(x − 1), y2 = y1^(x + p), y3 = y2^(x² + p² − 1) and out = y3·m³, each
/// −1 in an exponent a product by the conjugate.
fn hard_part<T: Chain>(out: &mut T, m: &T) {
    let (mut t, mut u) = (T::zero(), T::zero());
    // y0 = m^x · m⁻¹
    T::exp_by_x(&mut t, m);
    let mut y0 = T::zero();
    T::mul_conj(&mut y0, &t, m);
    // y1 = y0^x · y0⁻¹
    T::exp_by_x(&mut t, &y0);
    let mut y1 = T::zero();
    T::mul_conj(&mut y1, &t, &y0);
    // y2 = y1^x · y1^p
    T::exp_by_x(&mut t, &y1);
    T::frobenius(&mut u, &y1, 1);
    let mut y2 = T::zero();
    T::mul(&mut y2, &t, &u);
    // y3 = (y2^x)^x · y2^(p²) · y2⁻¹
    T::exp_by_x(&mut t, &y2);
    let mut t2 = T::zero();
    T::exp_by_x(&mut t2, &t);
    T::frobenius(&mut u, &y2, 2);
    T::mul(&mut t, &t2, &u);
    let mut y3 = T::zero();
    T::mul_conj(&mut y3, &t, &y2);
    // out = y3 · m²· m
    T::square(&mut t, m);
    T::mul(&mut u, &t, m);
    T::mul(out, &y3, &u);
}

/// `out = f^(3·(p¹² − 1)/r)`, the pairing value cubed, or false when f is 0, which has none.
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
        pub fn syscall_bls12_381_complex_add(f1: *mut super::Fp2, f2: *const super::Fp2);
        /// `f1 = f1 − f2`.
        pub fn syscall_bls12_381_complex_sub(f1: *mut super::Fp2, f2: *const super::Fp2);
        /// `f1 = f1 · f2`.
        pub fn syscall_bls12_381_complex_mul(f1: *mut super::Fp2, f2: *const super::Fp2);
        /// ziskos's `fcall_bls12_381_fp2_inv` of the 12 limbs at `a` into `inverse`, unchecked.
        pub fn guest_zisk_bls12_381_fp2_inverse(a: *const u64, inverse: *mut u64);
    }
}

/// What the ZisK operations compute, through blst, so the ZisK arm runs on the host in tests:
/// operands reduced mod p, as the operations take any 384-bit limbs, and results canonical. The
/// models count the operations, and `CORRUPT` makes the inverse hint lie.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
pub(crate) mod syscall {
    use core::cell::Cell;

    use blst::{
        blst_fp, blst_fp_from_uint64, blst_fp2, blst_fp2_add, blst_fp2_inverse, blst_fp2_mul,
        blst_fp2_sub, blst_uint64_from_fp,
    };

    use super::{Fp2, P};

    /// `a` mod p, for a value below 2^384.
    pub(crate) fn reduced(mut a: [u64; 6]) -> [u64; 6] {
        let below = |a: &[u64; 6]| {
            for (limb, modulus) in a.iter().zip(P).rev() {
                if *limb != modulus {
                    return *limb < modulus;
                }
            }
            false
        };
        while !below(&a) {
            let mut borrow = false;
            for (limb, modulus) in a.iter_mut().zip(P) {
                let (difference, first) = limb.overflowing_sub(modulus);
                let (difference, second) = difference.overflowing_sub(u64::from(borrow));
                *limb = difference;
                borrow = first || second;
            }
        }
        a
    }

    pub(crate) fn fp(limbs: [u64; 6]) -> blst_fp {
        let mut out = blst_fp::default();
        // SAFETY: six readable limbs and a writable element.
        unsafe { blst_fp_from_uint64(&mut out, reduced(limbs).as_ptr()) };
        out
    }

    pub(crate) fn fp_limbs(a: &blst_fp) -> [u64; 6] {
        let mut out = [0u64; 6];
        // SAFETY: six writable limbs and a live element.
        unsafe { blst_uint64_from_fp(out.as_mut_ptr(), a) };
        out
    }

    pub(crate) fn fp2(a: &Fp2) -> blst_fp2 {
        let half = |limbs: &[u64]| fp(limbs.try_into().expect("6 limbs"));
        blst_fp2 {
            fp: [half(&a[..6]), half(&a[6..])],
        }
    }

    pub(crate) fn limbs(a: &blst_fp2) -> Fp2 {
        let mut out = [0u64; 12];
        out[..6].copy_from_slice(&fp_limbs(&a.fp[0]));
        out[6..].copy_from_slice(&fp_limbs(&a.fp[1]));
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

    type Op = unsafe extern "C" fn(*mut blst_fp2, *const blst_fp2, *const blst_fp2);

    fn operate(f1: *mut Fp2, f2: *const Fp2, op: Op) {
        OPERATIONS.with(|count| count.set(count.get() + 1));
        // SAFETY: the callers pass live elements; blst writes the result before returning.
        unsafe {
            let (a, b) = (fp2(&*f1), fp2(&*f2));
            let mut result = blst_fp2::default();
            op(&mut result, &a, &b);
            *f1 = limbs(&result);
        }
    }

    pub(super) unsafe fn syscall_bls12_381_complex_add(f1: *mut Fp2, f2: *const Fp2) {
        operate(f1, f2, blst_fp2_add);
    }

    pub(super) unsafe fn syscall_bls12_381_complex_sub(f1: *mut Fp2, f2: *const Fp2) {
        operate(f1, f2, blst_fp2_sub);
    }

    pub(super) unsafe fn syscall_bls12_381_complex_mul(f1: *mut Fp2, f2: *const Fp2) {
        operate(f1, f2, blst_fp2_mul);
    }

    pub(crate) unsafe fn guest_zisk_bls12_381_fp2_inverse(a: *const u64, inverse: *mut u64) {
        INVERSES.with(|count| count.set(count.get() + 1));
        // SAFETY: the caller passes 12 readable limbs and 12 writable ones.
        let a = fp2(unsafe { &*a.cast::<Fp2>() });
        assert!(
            limbs(&a) != [0; 12],
            "the hint is only asked for a nonzero element"
        );
        let mut found = blst_fp2::default();
        // SAFETY: live elements.
        unsafe { blst_fp2_inverse(&mut found, &a) };
        let mut out = limbs(&found);
        match CORRUPT.with(Cell::get) {
            None => {}
            Some(Corruption::Wrong) => {
                let mut one = [0u64; 12];
                one[0] = 1;
                let mut sum = blst_fp2::default();
                // SAFETY: live elements.
                unsafe { blst_fp2_add(&mut sum, &found, &fp2(&one)) };
                out = limbs(&sum);
            }
            Some(Corruption::NonCanonical) => {
                let mut carry = false;
                for (limb, modulus) in out[..6].iter_mut().zip(P) {
                    let (sum, first) = limb.overflowing_add(modulus);
                    let (sum, second) = sum.overflowing_add(u64::from(carry));
                    *limb = sum;
                    carry = first || second;
                }
                assert!(!carry, "the non-canonical inverse fits 384 bits");
            }
            Some(Corruption::Zero) => out = [0; 12],
        }
        // SAFETY: as above.
        unsafe { *inverse.cast::<Fp2>() = out };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use blst::{
        blst_fp2, blst_fp2_mul, blst_fp6, blst_fp12, blst_fp12_conjugate, blst_fp12_frobenius_map,
        blst_fp12_inverse, blst_fp12_mul, blst_fp12_one, blst_fp12_sqr,
    };

    use super::syscall::{CORRUPT, Corruption, INVERSES, OPERATIONS, fp2, limbs, reduced};
    use super::*;
    use crate::host::bigint::{self, Natural};

    /// |x|; x = −|x|.
    pub(crate) const X: u64 = 0xD201_0000_0001_0000;

    /// splitmix64, so the random cases are the same on every run.
    pub(crate) fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn random_fp(state: &mut u64) -> [u64; 6] {
        let mut limbs = [0u64; 6];
        for limb in &mut limbs {
            *limb = next(state);
        }
        limbs[5] &= (1 << 61) - 1;
        reduced(limbs)
    }

    pub(crate) fn random_fp2(state: &mut u64) -> Fp2 {
        let mut out = [0u64; 12];
        out[..6].copy_from_slice(&random_fp(state));
        out[6..].copy_from_slice(&random_fp(state));
        out
    }

    pub(crate) fn random12(state: &mut u64) -> Fp12 {
        let mut out = ZERO12;
        for half in &mut out {
            for coefficient in half.iter_mut() {
                *coefficient = random_fp2(state);
            }
        }
        out
    }

    pub(crate) fn to_blst(a: &Fp12) -> blst_fp12 {
        let six = |half: &Fp6| blst_fp6 {
            fp2: [fp2(&half[0]), fp2(&half[1]), fp2(&half[2])],
        };
        blst_fp12 {
            fp6: [six(&a[0]), six(&a[1])],
        }
    }

    pub(crate) fn from_blst(a: &blst_fp12) -> Fp12 {
        let six = |half: &blst_fp6| {
            [
                limbs(&half.fp2[0]),
                limbs(&half.fp2[1]),
                limbs(&half.fp2[2]),
            ]
        };
        [six(&a.fp6[0]), six(&a.fp6[1])]
    }

    pub(crate) fn blst_mul(a: &blst_fp12, b: &blst_fp12) -> blst_fp12 {
        let mut out = blst_fp12::default();
        // SAFETY: live elements.
        unsafe { blst_fp12_mul(&mut out, a, b) };
        out
    }

    /// a^e in Fp12 by square and multiply, e little-endian limbs.
    pub(crate) fn blst_pow(a: &blst_fp12, e: &[u64]) -> blst_fp12 {
        // SAFETY: blst's one is a static element.
        let mut acc = unsafe { *blst_fp12_one() };
        for index in (0..bigint::bit_length(e)).rev() {
            let mut squared = blst_fp12::default();
            // SAFETY: live elements.
            unsafe { blst_fp12_sqr(&mut squared, &acc) };
            acc = squared;
            if bigint::bit(e, index) {
                acc = blst_mul(&acc, a);
            }
        }
        acc
    }

    fn fp2_pow(a: &blst_fp2, e: &[u64]) -> blst_fp2 {
        let mut one = [0u64; 12];
        one[0] = 1;
        let mut acc = fp2(&one);
        for index in (0..bigint::bit_length(e)).rev() {
            let mut squared = blst_fp2::default();
            // SAFETY: live elements.
            unsafe { blst_fp2_mul(&mut squared, &acc, &acc) };
            acc = squared;
            if bigint::bit(e, index) {
                let mut product = blst_fp2::default();
                // SAFETY: live elements.
                unsafe { blst_fp2_mul(&mut product, &acc, a) };
                acc = product;
            }
        }
        acc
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

    /// The group order r.
    pub(crate) fn order() -> Natural {
        trimmed(
            [
                0xFFFF_FFFF_0000_0001,
                0x53BD_A402_FFFE_5BFE,
                0x3339_D808_09A1_D805,
                0x73ED_A753_299D_7D48,
            ]
            .to_vec(),
        )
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

    /// A random element of the cyclotomic subgroup: an easy part's image, through blst.
    fn cyclotomic(state: &mut u64) -> blst_fp12 {
        blst_pow(&to_blst(&random12(state)), &easy_exponent())
    }

    fn conjugated(a: &blst_fp12) -> blst_fp12 {
        let mut out = *a;
        // SAFETY: a live element.
        unsafe { blst_fp12_conjugate(&mut out) };
        out
    }

    #[test]
    fn the_frobenius_constants_are_powers_of_xi() {
        let p = modulus();
        for (power, row) in (1u32..).zip(&GAMMA) {
            let base = natural_sub(&natural_pow(&p, power), &[1]);
            for (i, gamma) in (1u64..).zip(row) {
                let (exponent, remainder) = bigint::div_rem(&bigint::mul(&base, &[i]), &[6]);
                assert!(remainder.is_empty());
                assert_eq!(*gamma, limbs(&fp2_pow(&fp2(&XI), &exponent)), "γ{power}{i}");
            }
        }
    }

    #[test]
    fn the_constants_are_their_values() {
        let value = |small: u64, imaginary: u64| {
            let mut out = [0u64; 12];
            out[0] = small;
            out[6] = imaginary;
            out
        };
        let negated = |a: &Fp2| {
            let mut out = *a;
            for half in out.as_chunks_mut::<6>().0 {
                if half.iter().any(|limb| *limb != 0) {
                    let mut borrow = false;
                    for (limb, modulus) in half.iter_mut().zip(P) {
                        let (difference, first) = modulus.overflowing_sub(*limb);
                        let (difference, second) = difference.overflowing_sub(u64::from(borrow));
                        *limb = difference;
                        borrow = first || second;
                    }
                }
            }
            out
        };
        assert_eq!(XI, value(1, 1));
        assert_eq!(THREE_XI, value(3, 3));
        assert_eq!(THREE_XI_PLUS_THREE, value(6, 3));
        assert_eq!(MINUS_ONE, negated(&ONE));
        assert_eq!(MINUS_TWO, negated(&value(2, 0)));
        assert_eq!(MINUS_THREE, negated(&THREE));
        assert_eq!(MINUS_XI, negated(&XI));
        assert_eq!(FOUR, value(4, 0));
        assert_eq!(X, X_ABS);
    }

    #[test]
    fn the_tower_operations_match_blst() {
        let mut state = 1;
        for _ in 0..32 {
            let (a, b) = (random12(&mut state), random12(&mut state));
            let (x, y) = (to_blst(&a), to_blst(&b));
            let mut c = ZERO12;
            mul12(&mut c, &a, &b);
            assert_eq!(c, from_blst(&blst_mul(&x, &y)));
            mul12_conj(&mut c, &a, &b);
            assert_eq!(c, from_blst(&blst_mul(&x, &conjugated(&y))));
            square12(&mut c, &a);
            let mut squared = blst_fp12::default();
            // SAFETY: live elements.
            unsafe { blst_fp12_sqr(&mut squared, &x) };
            assert_eq!(c, from_blst(&squared));
            for power in 1..=3 {
                frobenius(&mut c, &a, power);
                let mut mapped = blst_fp12::default();
                // SAFETY: live elements.
                unsafe { blst_fp12_frobenius_map(&mut mapped, &x, power) };
                assert_eq!(c, from_blst(&mapped), "p^{power}");
            }
            let mut c = a;
            conjugate12(&mut c);
            assert_eq!(c, from_blst(&conjugated(&x)));
            // An element of Fp6, embedded: its inverse is the Fp12 one.
            let mut inverse = ZERO6;
            assert!(inverse6(&mut inverse, &a[0]));
            let mut inverted = blst_fp12::default();
            // SAFETY: live elements.
            unsafe { blst_fp12_inverse(&mut inverted, &to_blst(&[a[0], ZERO6])) };
            assert_eq!([inverse, ZERO6], from_blst(&inverted));
        }
        let mut inverse = ZERO6;
        assert!(!inverse6(&mut inverse, &ZERO6), "0 has no inverse");
    }

    #[test]
    fn a_compressed_square_is_the_square_compressed() {
        let mut state = 2;
        for _ in 0..32 {
            let g = cyclotomic(&mut state);
            let element = from_blst(&g);
            let mut z = compress(&element);
            let mut back = ZERO12;
            assert!(decompress(&mut back, &z));
            assert_eq!(back, element, "D(C(g)) = g");
            square_compressed(&mut z);
            let mut squared = blst_fp12::default();
            // SAFETY: live elements.
            unsafe { blst_fp12_sqr(&mut squared, &g) };
            assert_eq!(z, compress(&from_blst(&squared)), "C(g)² = C(g²)");
        }
    }

    #[test]
    fn decompression_declines_g2_zero_and_only_it() {
        let mut out = ZERO12;
        assert!(!decompress(&mut out, &[ZERO; 4]));
        let mut z = compress(&from_blst(&cyclotomic(&mut 3)));
        z[0] = ZERO;
        assert!(!decompress(&mut out, &z));
        z[0] = ONE;
        assert!(decompress(&mut out, &z));
    }

    #[test]
    fn powers_by_x_match_blst() {
        let mut state = 4;
        for _ in 0..8 {
            let g = cyclotomic(&mut state);
            // g^x = (g^|x|)⁻¹, the conjugate in the cyclotomic subgroup.
            let expected = from_blst(&conjugated(&blst_pow(&g, &[X])));
            let mut out = ZERO12;
            exp_by_x(&mut out, &from_blst(&g));
            assert_eq!(out, expected);
            exp_by_abs_x_plain(&mut out, &from_blst(&g));
            assert_eq!(out, from_blst(&blst_pow(&g, &[X])), "uncompressed");
        }
    }

    #[test]
    fn a_power_by_x_of_one_takes_the_uncompressed_path() {
        let mut one = ZERO12;
        one[0][0] = ONE;
        let mut out = ZERO12;
        assert!(
            !exp_by_abs_x_compressed(&mut out, &one),
            "every compressed square of 1 is 0"
        );
        exp_by_x(&mut out, &one);
        assert!(is_one(&out));
    }

    #[test]
    fn the_easy_part_is_its_exponent() {
        let easy = easy_exponent();
        let mut state = 5;
        for _ in 0..16 {
            let f = random12(&mut state);
            let mut m = ZERO12;
            assert!(easy_part(&mut m, &f));
            assert_eq!(m, from_blst(&blst_pow(&to_blst(&f), &easy)));
        }
        let mut m = ZERO12;
        assert!(!easy_part(&mut m, &ZERO12), "0 has no inverse");
    }

    /// An exponent as a polynomial in x and p: `terms[i][j]` is the coefficient of x^i·p^j.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Exponent {
        terms: [[i64; 4]; 6],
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
            Self { terms: [[0; 4]; 6] }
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
            assert_eq!(a.terms[5], [0; 4], "no x power past 5");
            *c = Self::zero();
            c.terms[1..].copy_from_slice(&a.terms[..5]);
        }
    }

    /// The product of two polynomials in x and p, as coefficient grids.
    fn product(a: &[[i64; 4]; 6], b: &[[i64; 4]; 6]) -> [[i64; 4]; 6] {
        let mut out = [[0i64; 4]; 6];
        for (i, row) in a.iter().enumerate() {
            for (j, coefficient) in row.iter().enumerate() {
                for (k, other_row) in b.iter().enumerate() {
                    for (l, other) in other_row.iter().enumerate() {
                        if coefficient * other != 0 {
                            out[i + k][j + l] += coefficient * other;
                        }
                    }
                }
            }
        }
        out
    }

    /// The exponent's value at BLS12-381's x (negative) and p, as its positive and negative
    /// parts.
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
                // x is negative: x^i has the sign of (−1)^i.
                if (*coefficient > 0) == (i % 2 == 0) {
                    positive = natural_add(&positive, &term);
                } else {
                    negative = natural_add(&negative, &term);
                }
            }
        }
        (positive, negative)
    }

    /// The chain's exponent, derived by running [`hard_part`] over exponents, is
    /// (x − 1)²·(x + p)·(x² + p² − 1) + 3 as a polynomial in x and p; exactly, at BLS12-381's x,
    /// it is 3λ with λ·r = p⁴ − p² + 1, and the easy part times it is 3·(p¹² − 1)/r.
    #[test]
    fn the_hard_part_is_three_lambda() {
        let mut m = Exponent::zero();
        m.terms[0][0] = 1;
        let mut found = Exponent::zero();
        hard_part(&mut found, &m);
        let grid = |entries: &[((usize, usize), i64)]| {
            let mut out = [[0i64; 4]; 6];
            for ((i, j), value) in entries {
                out[*i][*j] = *value;
            }
            out
        };
        let x_minus_one = grid(&[((1, 0), 1), ((0, 0), -1)]);
        let x_plus_p = grid(&[((1, 0), 1), ((0, 1), 1)]);
        let last = grid(&[((2, 0), 1), ((0, 2), 1), ((0, 0), -1)]);
        let mut expected = product(
            &product(&product(&x_minus_one, &x_minus_one), &x_plus_p),
            &last,
        );
        expected[0][0] += 3;
        assert_eq!(found.terms, expected);
        // p = (x − 1)²·(x⁴ − x² + 1)/3 + x and r = x⁴ − x² + 1 at x = −|x|, exactly
        let p = modulus();
        let r = order();
        let x4 = natural_pow(&[X], 4);
        let x2 = natural_pow(&[X], 2);
        assert_eq!(r, natural_add(&natural_sub(&x4, &x2), &[1]));
        let x_minus_one_squared = natural_pow(&natural_add(&[X], &[1]), 2);
        let (third, remainder) = bigint::div_rem(&bigint::mul(&x_minus_one_squared, &r), &[3]);
        assert!(remainder.is_empty());
        assert_eq!(p, natural_sub(&third, &[X]), "p = (x − 1)²·r/3 + x");
        let (positive, negative) = evaluate(&found);
        let three_lambda = natural_sub(&positive, &negative);
        let cyclotomic_order =
            natural_add(&natural_sub(&natural_pow(&p, 4), &natural_pow(&p, 2)), &[1]);
        assert_eq!(
            bigint::mul(&three_lambda, &r),
            bigint::mul(&cyclotomic_order, &[3])
        );
        assert_eq!(
            bigint::mul(&easy_exponent(), &three_lambda),
            bigint::mul(&final_exponent(), &[3])
        );
    }

    /// The exact differential: the full output against blst's f^(3·(p¹² − 1)/r), a plain
    /// exponentiation, on random f and a few chosen ones. BLS12_FINAL_EXP_CASES sets the count
    /// for a long run.
    #[test]
    fn the_final_exponentiation_matches_the_exact_power() {
        let cases: usize = std::env::var("BLS12_FINAL_EXP_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(16);
        let exponent = bigint::mul(&final_exponent(), &[3]);
        let mut state = 6;
        for case in 0..cases {
            let mut f = random12(&mut state);
            match case {
                0 => {
                    f = ZERO12;
                    f[0][0] = ONE;
                }
                // In Fp6: its easy part is 1, so every compressed square is 0.
                1 => f[1] = ZERO6,
                // Sparse: zero coefficients along the way.
                2 => {
                    f[0][0] = ZERO;
                    f[0][2] = ZERO;
                    f[1][1] = ZERO;
                    f[1][2] = ZERO;
                }
                _ => {}
            }
            let mut out = ZERO12;
            assert!(final_exponentiation(&mut out, &f));
            assert_eq!(
                out,
                from_blst(&blst_pow(&to_blst(&f), &exponent)),
                "case {case}"
            );
        }
        let mut out = ZERO12;
        assert!(!final_exponentiation(&mut out, &ZERO12), "0 has no inverse");
    }

    #[test]
    fn the_final_exponentiation_counts_its_operations() {
        let f = random12(&mut 7);
        OPERATIONS.with(|count| count.set(0));
        INVERSES.with(|count| count.set(0));
        let mut out = ZERO12;
        assert!(final_exponentiation(&mut out, &f));
        let (operations, inverses) = (OPERATIONS.with(Cell::get), INVERSES.with(Cell::get));
        println!("{operations} Fp2 operations, {inverses} inverse hints");
        assert_eq!(operations, 11_176);
        assert_eq!(inverses, 1 + 5 * 6);
    }

    #[test]
    fn a_wrong_inverse_halts() {
        let f = random12(&mut 8);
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
                Some("BLS12-381's inverse hint failed its check"),
                "{corruption:?}"
            );
        }
    }
}
