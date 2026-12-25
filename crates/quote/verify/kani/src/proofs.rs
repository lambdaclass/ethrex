use crate::{math::*, v2::V2Pool};
use ruint::{Uint, aliases::U256};

/// For every `n` but the largest: the float is at or below it, and the next float is above it.
/// `float_below(u128::MAX)` is 2^128, one above. See the README.
#[kani::proof]
fn float_below_is_the_floor() {
    let n: u128 = kani::any();
    kani::assume(n != u128::MAX);
    let f = float_below(n);
    // Below 2^128, so the cast back is exact.
    assert!(f >= 0.0 && f < TWO_128);
    assert!(f.fract() == 0.0 && f as u128 <= n);
    let up = f.next_up();
    assert!(up >= TWO_128 || up.fract() != 0.0 || up as u128 > n);
}

/// The one input it gets wrong. This fails when the bug is fixed.
#[kani::proof]
fn float_below_fails_at_the_largest() {
    assert!(float_below(u128::MAX) == TWO_128);
}

const TWO_128: f64 = 340282366920938463463374607431768211456.0;

// The proofs below hold for all inputs and take one thing for granted: that ruint and the standard
// library multiply correctly, and that ruint divides correctly. These stand-ins give any answer and note what they were asked, so a proof
// covers whatever the true answer is.

/// The product `a * b`, and what the last division was asked and answered.
static mut A: [u64; 8] = [0; 8];
static mut B: [u64; 8] = [0; 8];
static mut PRODUCT: [u64; 8] = [0; 8];
static mut N: [u64; 8] = [0; 8];
static mut D: [u64; 8] = [0; 8];
static mut Q: [u64; 8] = [0; 8];
static mut R: [u64; 8] = [0; 8];
static mut MULTIPLIED: bool = false;
static mut DIVIDED: bool = false;

fn limbs<const BITS: usize, const LIMBS: usize>(x: &Uint<BITS, LIMBS>) -> [u64; 8] {
    let mut out = [0; 8];
    out[..LIMBS].copy_from_slice(x.as_limbs());
    out
}

fn wide(x: U256) -> [u64; 8] {
    limbs(&x)
}

/// `out += a * b`, and whether that did not fit. ruint only calls it with `out` zero.
fn any_addmul(out: &mut [u64], a: &[u64], b: &[u64]) -> bool {
    let (mut wide_a, mut wide_b) = ([0; 8], [0; 8]);
    wide_a[..a.len()].copy_from_slice(a);
    wide_b[..b.len()].copy_from_slice(b);
    unsafe {
        // The same factors as before, if any, so the same product.
        assert!(!MULTIPLIED || (A == wide_a && B == wide_b));
        (A, B, MULTIPLIED) = (wide_a, wide_b, true);
    }
    let product = unsafe { PRODUCT };
    out.copy_from_slice(&product[..out.len()]);
    product[out.len()..].iter().any(|limb| *limb != 0)
}

fn any_div_rem<const BITS: usize, const LIMBS: usize>(
    n: Uint<BITS, LIMBS>,
    d: Uint<BITS, LIMBS>,
) -> (Uint<BITS, LIMBS>, Uint<BITS, LIMBS>) {
    assert!(!d.is_zero());
    unsafe {
        // Asked the same again, a division answers the same.
        assert!(!DIVIDED || (N == limbs(&n) && D == limbs(&d)));
        (N, D, DIVIDED) = (limbs(&n), limbs(&d), true);
        let (q, r) = (Q, R);
        (
            Uint::from_limbs_slice(&q[..LIMBS]),
            Uint::from_limbs_slice(&r[..LIMBS]),
        )
    }
}

fn any_u256() -> U256 {
    U256::from_limbs(kani::any())
}

/// Picks the product and the answer of the division. A quotient is no larger than what is divided,
/// and a rest is smaller than the divisor.
fn pick() {
    let (product, q, r): ([u64; 8], [u64; 8], [u64; 8]) = kani::any();
    if product[4..] == [0; 4] {
        kani::assume(q[4..] == [0; 4]);
    }
    kani::assume(r[4..] == [0; 4]);
    unsafe { (PRODUCT, Q, R) = (product, q, r) };
}

/// `mul_div` is `floor(a * b / d)` and whether there is a rest. `None` just when `d` is zero or
/// the quotient needs more than 256 bits.
#[kani::proof]
#[kani::unwind(66)]
#[kani::stub(ruint::algorithms::addmul, any_addmul)]
#[kani::stub(ruint::Uint::div_rem, any_div_rem)]
fn mul_div_is_exact() {
    let (a, b, d) = (any_u256(), any_u256(), any_u256());
    pick();
    let answer = mul_div(a, b, d);
    kani::cover!(answer.is_none() && !d.is_zero());
    kani::cover!(answer.is_some_and(|(_, rest)| rest));
    if d.is_zero() {
        assert!(answer.is_none());
        return;
    }
    unsafe {
        assert!(A == wide(a) && B == wide(b));
        assert!(N == PRODUCT && D == wide(d));
        let high = Q;
        let fits = high[4..] == [0; 4];
        assert!(answer.is_some() == fits);
        if let Some((q, rest)) = answer {
            let (true_q, true_r) = (Q, R);
            assert!(wide(q) == true_q && rest == (true_r != [0; 8]));
        }
    }
}

/// `mul_div_up` adds one just when there is a rest, and is `None` where that needs 257 bits.
#[kani::proof]
#[kani::unwind(66)]
#[kani::stub(ruint::algorithms::addmul, any_addmul)]
#[kani::stub(ruint::Uint::div_rem, any_div_rem)]
fn mul_div_up_is_exact() {
    let (a, b, d) = (any_u256(), any_u256(), any_u256());
    pick();
    let (down, up) = (mul_div(a, b, d), mul_div_up(a, b, d));
    match down {
        None => assert!(up.is_none()),
        Some((q, false)) => assert!(up == Some(q)),
        Some((U256::MAX, true)) => assert!(up.is_none()),
        Some((q, true)) => assert!(up == Some(q + U256::ONE)),
    }
    kani::cover!(down == Some((U256::MAX, true)));
}

#[kani::proof]
#[kani::unwind(66)]
#[kani::stub(ruint::Uint::div_rem, any_div_rem)]
fn div_up_is_exact() {
    let (a, d) = (any_u256(), any_u256());
    pick();
    let (q, r) = unsafe { (Q, R) };
    kani::assume(q[4..] == [0; 4]);
    let up = div_up(a, d);
    if d.is_zero() {
        assert!(up.is_none());
        return;
    }
    unsafe { assert!(N == wide(a) && D == wide(d)) };
    let q = U256::from_limbs_slice(&q[..4]);
    if r == [0; 8] {
        assert!(up == Some(q));
    } else if q == U256::MAX {
        assert!(up.is_none());
    } else {
        assert!(up == Some(q + U256::ONE));
    }
    kani::cover!(up.is_some());
}

/// The products `quote` makes of its input and of the reserve, and what it makes them of.
static mut INPUT: u128 = 0;
static mut RESERVE: u128 = 0;
static mut TIMES_997: U256 = U256::ZERO;
static mut TIMES_1000: U256 = U256::ZERO;
/// The product of `997 a` and the other reserve in 128 bits, and the factors it was asked for.
static mut SMALL: Option<u128> = None;
static mut SMALL_A: u128 = 0;
static mut SMALL_B: u128 = 0;
static mut SMALL_ASKED: u8 = 0;

/// `out = a * b` for the products by 997 and 1000.
fn any_addmul_n(out: &mut [u64], a: &[u64], b: &[u64]) {
    let first = b[0] == 997;
    let (of, product) = unsafe {
        if first { (INPUT, TIMES_997) } else { (RESERVE, TIMES_1000) }
    };
    assert!(first || b[0] == 1000);
    assert!(b[1..] == [0; 3] && a == U256::from(of).as_limbs());
    out.copy_from_slice(product.as_limbs());
}

/// The three products of the 128-bit path, in order.
fn any_checked_mul(a: u128, b: u128) -> Option<u128> {
    unsafe {
        SMALL_ASKED += 1;
        match SMALL_ASKED {
            1 => {
                assert!(a == INPUT && b == 997);
                narrow(TIMES_997)
            }
            2 => {
                (SMALL_A, SMALL_B) = (a, b);
                SMALL
            }
            _ => {
                assert!(a == RESERVE && b == 1000);
                narrow(TIMES_1000)
            }
        }
    }
}

/// `x` in 128 bits, if it fits.
fn narrow(x: U256) -> Option<u128> {
    let l = x.as_limbs();
    (l[2] == 0 && l[3] == 0).then(|| l[0] as u128 | (l[1] as u128) << 64)
}

/// Any pool, input and direction, and any answers. The products by 997 and 1000 are below 2^138,
/// and zero just when the other factor is.
/// Returns the pool, the input, the direction, the reserve of the token bought, `997 a` and
/// `1000 x + 997 a`.
fn any_quote() -> (V2Pool, u128, bool, u128, U256, U256) {
    let (reserve0, reserve1, a, zero_for_one): (u128, u128, u128, bool) = kani::any();
    let (x, y) = if zero_for_one {
        (reserve0, reserve1)
    } else {
        (reserve1, reserve0)
    };
    let (fee, thousand) = (any_u256(), any_u256());
    for (product, of) in [(fee, a), (thousand, x)] {
        let l = product.as_limbs();
        kani::assume(l[3] == 0 && l[2] < 1 << 10);
        kani::assume(product.is_zero() == (of == 0));
    }
    unsafe { (INPUT, RESERVE, TIMES_997, TIMES_1000) = (a, x, fee, thousand) };
    (V2Pool { reserve0, reserve1 }, a, zero_for_one, y, fee, thousand + fee)
}

/// The 128-bit path of `V2Pool::quote` is taken for all inputs where everything fits, asks for
/// the right numerator and has an answer. That the answer is that over `1000 x + 997 a` is more
/// than the solvers can follow in 128 bits: see `small.rs`.
#[kani::proof]
#[kani::unwind(66)]
#[kani::stub(u128::checked_mul, any_checked_mul)]
#[kani::stub(ruint::algorithms::addmul_n, any_addmul_n)]
#[kani::stub(ruint::algorithms::addmul, any_addmul)]
#[kani::stub(ruint::Uint::div_rem, any_div_rem)]
fn v2_quote_in_128_bits() {
    let (pool, a, zero_for_one, y, fee, den) = any_quote();
    unsafe { SMALL = Some(kani::any()) };
    let (Some(small_fee), Some(_)) = (narrow(fee), narrow(den)) else {
        return;
    };
    kani::assume(a > 0 && pool.reserve0 > 0 && pool.reserve1 > 0);
    let answer = pool.quote(a, zero_for_one);
    unsafe { assert!(!MULTIPLIED && SMALL_ASKED == 3 && SMALL_A == small_fee && SMALL_B == y) };
    assert!(answer.is_some());
    kani::cover!(answer.is_some());
}

/// All other inputs, on the 256-bit path: `floor(997 a y / (1000 x + 997 a))`. `None` just when an amount is zero, the numerator needs
/// more than 256 bits, or the quotient more than 128.
#[kani::proof]
#[kani::unwind(66)]
#[kani::stub(u128::checked_mul, any_checked_mul)]
#[kani::stub(ruint::algorithms::addmul_n, any_addmul_n)]
#[kani::stub(ruint::algorithms::addmul, any_addmul)]
#[kani::stub(ruint::Uint::div_rem, any_div_rem)]
fn v2_quote_in_256_bits() {
    let (pool, a, zero_for_one, y, fee, den) = any_quote();
    // Either the product does not fit in 128 bits, or something else does not.
    let num: Option<u128> = kani::any();
    kani::assume(num.is_none() || narrow(fee).is_none() || narrow(den).is_none());
    unsafe { SMALL = num };
    pick();

    let answer = pool.quote(a, zero_for_one);
    if a == 0 || pool.reserve0 == 0 || pool.reserve1 == 0 {
        assert!(answer.is_none());
        return;
    }
    kani::cover!(answer.is_some());
    kani::cover!(answer.is_none());
    let (product, q) = unsafe { (PRODUCT, Q) };
    unsafe { assert!(MULTIPLIED && A == wide(fee) && B == wide(U256::from(y))) };
    if product[4..] != [0; 4] {
        assert!(answer.is_none());
        return;
    }
    unsafe { assert!(N == PRODUCT && D == wide(den)) };
    assert!(answer.is_some() == (q[2..] == [0; 6]));
    if let Some(out) = answer {
        assert!(wide(U256::from(out)) == q);
    }
}
