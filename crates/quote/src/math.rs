//! 256-bit helpers with the EVM's rounding.

use ruint::aliases::{U256, U512};

/// `(floor(a * b / d), remainder != 0)` with a 512-bit product. `None` if `d` is zero or the
/// quotient does not fit.
pub fn mul_div(a: U256, b: U256, d: U256) -> Option<(U256, bool)> {
    if d.is_zero() {
        return None;
    }
    if let Some(product) = a.checked_mul(b) {
        let (q, r) = product.div_rem(d);
        return Some((q, !r.is_zero()));
    }
    let product: U512 = a.widening_mul(b);
    let (q, r) = product.div_rem(U512::from(d));
    Some((U256::checked_from_limbs_slice(q.as_limbs())?, !r.is_zero()))
}

pub fn mul_div_up(a: U256, b: U256, d: U256) -> Option<U256> {
    let (q, inexact) = mul_div(a, b, d)?;
    if inexact {
        q.checked_add(U256::ONE)
    } else {
        Some(q)
    }
}

pub fn div_up(a: U256, d: U256) -> Option<U256> {
    let (q, r) = a.checked_div(d).zip(a.checked_rem(d))?;
    if r.is_zero() {
        Some(q)
    } else {
        q.checked_add(U256::ONE)
    }
}

/// `a * b`, faster than the general way for numbers of up to 128 bits. `None` if it does not fit.
#[inline]
pub(crate) fn mul(a: U256, b: U256) -> Option<U256> {
    let ([a0, a1, a2, a3], [b0, b1, b2, b3]) = (*a.as_limbs(), *b.as_limbs());
    if a2 | a3 | b2 | b3 != 0 {
        return long_mul([a0, a1, a2, a3], [b0, b1, b2, b3]);
    }
    let part = |a: u64, b: u64| u128::from(a) * u128::from(b);
    let (low, high) = (part(a0, b0), part(a1, b1));
    let (cross, other) = (part(a0, b1), part(a1, b0));
    let digit = |n: u128| u128::from(n as u64);
    // Three digits at most in each sum, so none overflows.
    let second = (low >> 64) + digit(cross) + digit(other);
    let rest = high + (cross >> 64) + (other >> 64) + (second >> 64);
    Some(U256::from_limbs([
        low as u64,
        second as u64,
        rest as u64,
        (rest >> 64) as u64,
    ]))
}

/// Digit by digit, as on paper.
fn long_mul(a: [u64; 4], b: [u64; 4]) -> Option<U256> {
    let mut digits = [0u64; 8];
    for (i, a) in a.into_iter().enumerate().filter(|(_, a)| *a != 0) {
        let mut carry = 0;
        for (j, b) in b.into_iter().enumerate() {
            // At most (2^64 - 1)^2 + 2 * (2^64 - 1), which is 2^128 - 1.
            let sum = u128::from(a) * u128::from(b) + u128::from(digits[i + j]) + carry;
            digits[i + j] = sum as u64;
            carry = sum >> 64;
        }
        digits[i + 4] = carry as u64;
    }
    let [a, b, c, d, over @ ..] = digits;
    (over == [0; 4]).then(|| U256::from_limbs([a, b, c, d]))
}

/// `a * b / 2^bits` and whether there is a rest. As [`mul_div`], without dividing.
#[inline]
pub(crate) fn mul_shift(a: U256, b: U256, bits: usize) -> Option<(U256, bool)> {
    let Some(product) = mul(a, b) else {
        return mul_div(a, b, U256::ONE << bits);
    };
    let whole: U256 = product >> bits;
    Some((whole, whole << bits != product))
}

/// `floor(a / d)`, faster than the general way where the processor divides numbers this small.
/// `None` if `d` is zero.
pub(crate) fn div(a: U256, d: U256) -> Option<U256> {
    let ([a0, a1, a2, a3], [d0, d1, d2, d3]) = (*a.as_limbs(), *d.as_limbs());
    let wide = |high: u64, low: u64| u128::from(high) << 64 | u128::from(low);
    if a2 | a3 | d2 | d3 == 0 {
        return wide(a1, a0).checked_div(wide(d1, d0)).map(U256::from);
    }
    if d1 | d2 | d3 != 0 || d0 == 0 {
        return a.checked_div(d);
    }
    // Digit by digit, each of 64 bits. What is left is below `d`, so each digit fits.
    let mut left = 0;
    let digits = [a3, a2, a1, a0].map(|digit| {
        let part = wide(left, digit);
        left = (part % u128::from(d0)) as u64;
        (part / u128::from(d0)) as u64
    });
    let [q3, q2, q1, q0] = digits;
    Some(U256::from_limbs([q0, q1, q2, q3]))
}

/// `round(2^128 / sqrt(1.0001)^(2^i))`.
const INV_SQRT_POWERS: [u128; 20] = [
    0xfffcb933bd6fad37aa2d162d1a594001,
    0xfff97272373d413259a46990580e213a,
    0xfff2e50f5f656932ef12357cf3c7fdcc,
    0xffe5caca7e10e4e61c3624eaa0941cd0,
    0xffcb9843d60f6159c9db58835c926644,
    0xff973b41fa98c081472e6896dfb254c0,
    0xff2ea16466c96a3843ec78b326b52861,
    0xfe5dee046a99a2a811c461f1969c3053,
    0xfcbe86c7900a88aedcffc83b479aa3a4,
    0xf987a7253ac413176f2b074cf7815e54,
    0xf3392b0822b70005940c7a398e4b70f3,
    0xe7159475a2c29b7443b29c7fa6e889d9,
    0xd097f3bdfd2022b8845ad8f792aa5825,
    0xa9f746462d870fdf8a65dc1f90e061e5,
    0x70d869a156d2a1b890bb3df62baf32f7,
    0x31be135f97d08fd981231505542fcfa6,
    0x9aa508b5b7a84e1c677de54f3e99bc9,
    0x5d6af8dedb81196699c329225ee604,
    0x2216e584f5fa1ea926041bedfe98,
    0x48a170391f7dc42444e8fa2,
];

/// The largest float at or below `n`. A cast can round up, past what a pool takes.
pub(crate) fn float_below(n: u128) -> f64 {
    let near = n as f64;
    // The cast back stops at the largest integer, which would hide that 2^128 is above it.
    if near >= u128::MAX as f64 || near as u128 > n {
        near.next_down()
    } else {
        near
    }
}

pub const MAX_TICK: i32 = 887_272;

/// `sqrt(1.0001^tick)` as Q64.96, rounded the way Uniswap V3 pools round it.
pub fn sqrt_price_at_tick(tick: i32) -> Option<U256> {
    // The lowest number has no opposite, so `abs` would let it through.
    if tick.unsigned_abs() > MAX_TICK.unsigned_abs() {
        return None;
    }
    let mut ratio = U256::ONE << 128;
    for (i, power) in INV_SQRT_POWERS.iter().enumerate() {
        if tick.unsigned_abs() >> i & 1 == 1 {
            ratio = (ratio * U256::from(*power)) >> 128;
        }
    }
    if tick > 0 {
        ratio = U256::MAX / ratio;
    }
    let low: U256 = ratio & U256::from(u32::MAX);
    Some((ratio >> 32) + U256::from(!low.is_zero()))
}

/// The highest tick whose price is not above this one.
pub fn tick_at_sqrt_price(price: U256) -> i32 {
    let (mut low, mut high) = (-MAX_TICK, MAX_TICK);
    while low < high {
        let middle = low + (high - low + 1) / 2;
        if sqrt_price_at_tick(middle).is_some_and(|at| at <= price) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    low
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_below_never_exceed() {
        assert!(float_below(u128::MAX) < 2f64.powi(128));
        assert_eq!(float_below(1 << 127), 2f64.powi(127));
        assert!(float_below((1 << 60) - 1) <= 2f64.powi(60) - 1.0);
        assert_eq!(float_below(7), 7.0);
    }

    #[test]
    fn sqrt_price_bounds_match_the_protocol() {
        assert_eq!(sqrt_price_at_tick(0).unwrap(), U256::ONE << 96);
        assert_eq!(
            sqrt_price_at_tick(-MAX_TICK).unwrap(),
            U256::from(4_295_128_739u64)
        );
        assert_eq!(
            sqrt_price_at_tick(MAX_TICK).unwrap(),
            "1461446703485210103287273052203988822378723970342"
                .parse::<U256>()
                .unwrap()
        );
        for tick in [
            MAX_TICK + 1,
            -MAX_TICK - 1,
            i32::MAX,
            i32::MIN,
            i32::MIN + 1,
        ] {
            assert_eq!(sqrt_price_at_tick(tick), None, "{tick}");
        }
    }

    #[test]
    fn short_ways_give_the_same() {
        let mut seed = 3u64;
        let mut number = |i: u32| {
            let limbs = [0; 4].map(|_: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                // All ones and none are where digits go wrong.
                match seed % 5 {
                    0 => 0,
                    1 => u64::MAX,
                    _ => seed,
                }
            });
            U256::from_limbs(limbs) >> (64 * (i as usize % 4) + seed as usize % 64)
        };
        for i in 0..200_000 {
            let (a, d) = (number(i / 4), number(i));
            assert_eq!(div(a, d), a.checked_div(d), "{a} / {d}");
            assert_eq!(mul(a, d), a.checked_mul(d), "{a} * {d}");
            for bits in [96, 128] {
                let slow = mul_div(a, d, U256::ONE << bits);
                assert_eq!(mul_shift(a, d, bits), slow, "{a} * {d} >> {bits}");
            }
        }
        assert_eq!(div(U256::MAX, U256::ZERO), None);
        assert_eq!(div(U256::ONE, U256::ZERO), None);
    }

    #[test]
    fn mul_div_rounds_and_rejects() {
        let u = |v: u64| U256::from(v);
        assert_eq!(mul_div(u(7), u(3), u(2)), Some((u(10), true)));
        assert_eq!(mul_div_up(u(7), u(3), u(2)), Some(u(11)));
        assert_eq!(
            mul_div(U256::MAX, U256::MAX, U256::MAX),
            Some((U256::MAX, false))
        );
        assert_eq!(mul_div(U256::MAX, u(2), u(1)), None);
        assert_eq!(mul_div(u(1), u(1), U256::ZERO), None);
    }
}
