use crate::{math::*, v2::V2Pool};
use ruint::{Uint, aliases::U256};

/// For every `n`: the float is at or below it, and the next float is above it.
#[kani::proof]
fn float_below_is_the_floor() {
    let n: u128 = kani::any();
    let f = float_below(n);
    // Below 2^128, so the cast back is exact.
    assert!(f >= 0.0 && f < TWO_128);
    assert!(f.fract() == 0.0 && f as u128 <= n);
    let up = f.next_up();
    assert!(up >= TWO_128 || up.fract() != 0.0 || up as u128 > n);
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

/// What `quote` multiplies: the input by the share kept, and the reserve by 10 000. And the
/// products it gets.
static mut FACTORS: [(u128, u32); 2] = [(0, 0); 2];
static mut PRODUCTS: [U256; 2] = [U256::ZERO; 2];
/// The product of the first and the other reserve in 128 bits, and the factors asked for.
static mut SMALL: Option<u128> = None;
static mut SMALL_A: u128 = 0;
static mut SMALL_B: u128 = 0;
/// Products asked for so far, in 128 bits and in 256.
static mut SMALL_ASKED: usize = 0;
static mut WIDE_ASKED: usize = 0;

/// `out = a * b` for those two, in order.
fn any_addmul_n(out: &mut [u64], a: &[u64], b: &[u64]) {
    let (of, by, product) = unsafe {
        assert!(WIDE_ASKED < 2);
        let (of, by) = FACTORS[WIDE_ASKED];
        WIDE_ASKED += 1;
        (of, by, PRODUCTS[WIDE_ASKED - 1])
    };
    assert!(a == U256::from(of).as_limbs() && b == U256::from(by).as_limbs());
    out.copy_from_slice(product.as_limbs());
}

/// The three products of the 128-bit path, in order.
fn any_checked_mul(a: u128, b: u128) -> Option<u128> {
    unsafe {
        SMALL_ASKED += 1;
        if SMALL_ASKED == 2 {
            (SMALL_A, SMALL_B) = (a, b);
            return SMALL;
        }
        assert!(SMALL_ASKED <= 3);
        let i = SMALL_ASKED / 2;
        assert!((a, b) == (FACTORS[i].0, u128::from(FACTORS[i].1)));
        narrow(PRODUCTS[i])
    }
}

/// `x` in 128 bits, if it fits.
fn narrow(x: U256) -> Option<u128> {
    let l = x.as_limbs();
    (l[2] == 0 && l[3] == 0).then(|| l[0] as u128 | (l[1] as u128) << 64)
}

/// Any pool, fee, input `a` and direction, and any products of them: below 2^160, and zero just
/// when a factor is. Returns the pool, the input, the direction, `keep a` and
/// `10000 x + keep a`, where `x` is the reserve of the token sold.
fn any_quote() -> (V2Pool, u128, bool, U256, U256) {
    let (reserve0, reserve1, keep, most): (u128, u128, u32, [u128; 2]) = kani::any();
    let (a, zero_for_one): (u128, bool) = kani::any();
    let x = if zero_for_one { reserve0 } else { reserve1 };
    let (kept, whole) = (any_u256(), any_u256());
    for (product, zero) in [(kept, a == 0 || keep == 0), (whole, x == 0)] {
        let l = product.as_limbs();
        kani::assume(l[3] == 0 && l[2] < 1 << 32);
        kani::assume(product.is_zero() == zero);
    }
    unsafe {
        FACTORS = [(a, keep), (x, 10_000)];
        PRODUCTS = [kept, whole];
    }
    let pool = V2Pool {
        reserve0,
        reserve1,
        keep,
        most,
    };
    (pool, a, zero_for_one, kept, whole + kept)
}

/// The most that a pair holds of a token.
const MAX_RESERVE: u128 = (1 << 112) - 1;

/// Whether the pair can hold what it is sold.
fn holds(pool: &V2Pool, zero_for_one: bool, a: u128) -> bool {
    let x = if zero_for_one { pool.reserve0 } else { pool.reserve1 };
    x <= MAX_RESERVE && a <= MAX_RESERVE - x
}

/// The reserve of the token bought, and the most the pool pays of it.
fn bought(pool: &V2Pool, zero_for_one: bool) -> (u128, u128) {
    if zero_for_one {
        (pool.reserve1, pool.most[1])
    } else {
        (pool.reserve0, pool.most[0])
    }
}

/// The 128-bit path of `V2Pool::quote` is taken for all inputs where everything fits, asks for
/// the right numerator and has an answer unless that is 0 or the pool cannot pay it. That the answer is that
/// over `10000 x + keep a` is more than the solvers can follow in 128 bits: see `small.rs`.
#[kani::proof]
#[kani::unwind(66)]
#[kani::stub(u128::checked_mul, any_checked_mul)]
#[kani::stub(ruint::algorithms::addmul_n, any_addmul_n)]
#[kani::stub(ruint::algorithms::addmul, any_addmul)]
#[kani::stub(ruint::Uint::div_rem, any_div_rem)]
fn v2_quote_in_128_bits() {
    let (pool, a, zero_for_one, kept, den) = any_quote();
    let (y, most) = bought(&pool, zero_for_one);
    let num: u128 = kani::any();
    unsafe { SMALL = Some(num) };
    let (Some(small_kept), Some(small_den)) = (narrow(kept), narrow(den)) else {
        return;
    };
    kani::assume(a > 0 && pool.reserve0 > 0 && pool.reserve1 > 0);
    kani::assume(holds(&pool, zero_for_one, a));
    let answer = pool.quote(a, zero_for_one);
    unsafe { assert!(!MULTIPLIED && SMALL_ASKED == 3 && SMALL_A == small_kept && SMALL_B == y) };
    // The quotient is 0 just when the numerator is the smaller one.
    assert!(answer.is_some() || num < small_den || most < u128::MAX);
    assert!(answer.is_none_or(|out| 0 < out && out <= most));
    kani::cover!(answer.is_some());
    kani::cover!(answer.is_none() && most == u128::MAX);
}

/// All other inputs, on the 256-bit path: `floor(keep a y / (10000 x + keep a))`. `None` just when
/// an amount or the quotient is zero, the pair would hold 2^112 or more, the numerator needs more than 256 bits, the quotient more than 128, or the
/// pool cannot pay it.
#[kani::proof]
#[kani::unwind(66)]
#[kani::stub(u128::checked_mul, any_checked_mul)]
#[kani::stub(ruint::algorithms::addmul_n, any_addmul_n)]
#[kani::stub(ruint::algorithms::addmul, any_addmul)]
#[kani::stub(ruint::Uint::div_rem, any_div_rem)]
fn v2_quote_in_256_bits() {
    let (pool, a, zero_for_one, kept, den) = any_quote();
    let (y, most) = bought(&pool, zero_for_one);
    // Either the product does not fit in 128 bits, or something else does not.
    let num: Option<u128> = kani::any();
    kani::assume(num.is_none() || narrow(kept).is_none() || narrow(den).is_none());
    unsafe { SMALL = num };
    pick();

    let answer = pool.quote(a, zero_for_one);
    if a == 0 || pool.reserve0 == 0 || pool.reserve1 == 0 || !holds(&pool, zero_for_one, a)
    {
        assert!(answer.is_none());
        return;
    }
    kani::cover!(answer.is_some());
    kani::cover!(answer.is_none());
    let (product, q) = unsafe { (PRODUCT, Q) };
    unsafe { assert!(MULTIPLIED && A == wide(kept) && B == wide(U256::from(y))) };
    if product[4..] != [0; 4] {
        assert!(answer.is_none());
        return;
    }
    unsafe { assert!(N == PRODUCT && D == wide(den)) };
    let out = narrow(U256::from_limbs_slice(&q[..4])).filter(|_| q[4..] == [0; 4]);
    assert!(answer == out.filter(|out| 0 < *out && *out <= most));
}
