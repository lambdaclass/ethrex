//! Unsigned integers of any size on little-endian `u64` limbs: what the spec's
//! `pow(base, exp, modulus)` does on Python integers (`modexp.py`), for operands up to
//! [`crate::MODEXP_MAX_LEN`] bytes.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// Little-endian limbs without high zero limbs; zero is the empty vector.
pub type Natural = Vec<u64>;

fn trim(mut value: Natural) -> Natural {
    while value.last() == Some(&0) {
        value.pop();
    }
    value
}

pub fn from_be_bytes(bytes: &[u8]) -> Natural {
    let mut limbs = Vec::with_capacity(bytes.len().div_ceil(8));
    for chunk in bytes.rchunks(8) {
        let mut word = [0u8; 8];
        word[8 - chunk.len()..].copy_from_slice(chunk);
        limbs.push(u64::from_be_bytes(word));
    }
    trim(limbs)
}

/// `value` as `length` big-endian bytes; the value must fit.
pub fn to_be_bytes(value: &[u64], length: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; length];
    for (index, out) in bytes.iter_mut().rev().enumerate() {
        if let Some(limb) = value.get(index / 8) {
            *out = (limb >> (8 * (index % 8))) as u8;
        }
    }
    bytes
}

pub fn from_u64(value: u64) -> Natural {
    trim(vec![value])
}

pub fn compare(a: &[u64], b: &[u64]) -> Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

pub fn bit_length(value: &[u64]) -> usize {
    value
        .last()
        .map_or(0, |top| value.len() * 64 - top.leading_zeros() as usize)
}

pub fn bit(value: &[u64], index: usize) -> bool {
    value
        .get(index / 64)
        .is_some_and(|limb| (limb >> (index % 64)) & 1 == 1)
}

pub fn mul(a: &[u64], b: &[u64]) -> Natural {
    let mut product = vec![0u64; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &y) in b.iter().enumerate() {
            let sum = u128::from(x) * u128::from(y) + u128::from(product[i + j]) + carry;
            product[i + j] = sum as u64;
            carry = sum >> 64;
        }
        product[i + b.len()] = carry as u64;
    }
    trim(product)
}

/// Quotient and remainder of `a / b` (Knuth's algorithm D, TAOCP 4.3.1). A zero divisor gives
/// a zero quotient and `a` as the remainder.
pub fn div_rem(a: &[u64], b: &[u64]) -> (Natural, Natural) {
    let a = trim(a.to_vec());
    let b = trim(b.to_vec());
    let Some(&top) = b.last() else {
        return (Vec::new(), a);
    };
    if compare(&a, &b) == Ordering::Less {
        return (Vec::new(), a);
    }
    if b.len() == 1 {
        let mut quotient = vec![0u64; a.len()];
        let mut remainder = 0u128;
        for (index, &limb) in a.iter().enumerate().rev() {
            let current = (remainder << 64) | u128::from(limb);
            quotient[index] = (current / u128::from(top)) as u64;
            remainder = current % u128::from(top);
        }
        return (trim(quotient), from_u64(remainder as u64));
    }

    // Normalize so the divisor's top bit is set; the quotient digit estimate is then off by
    // at most two.
    let shift = top.leading_zeros();
    let divisor = shift_left(&b, shift);
    let mut dividend = shift_left(&a, shift);
    dividend.resize(a.len() + 1, 0);
    let n = divisor.len();
    let m = a.len() - n;
    let high = u128::from(divisor[n - 1]);
    let next = u128::from(divisor[n - 2]);
    let mut quotient = vec![0u64; m + 1];

    for j in (0..=m).rev() {
        let numerator = (u128::from(dividend[j + n]) << 64) | u128::from(dividend[j + n - 1]);
        let mut estimate = numerator / high;
        let mut rest = numerator % high;
        while estimate >> 64 != 0
            || estimate * next > ((rest << 64) | u128::from(dividend[j + n - 2]))
        {
            estimate -= 1;
            rest += high;
            if rest >> 64 != 0 {
                break;
            }
        }

        let mut borrow = 0u128;
        let mut carry = 0u128;
        for i in 0..n {
            let product = estimate * u128::from(divisor[i]) + carry;
            carry = product >> 64;
            let (value, first) = dividend[i + j].overflowing_sub(product as u64);
            let (value, second) = value.overflowing_sub(borrow as u64);
            dividend[i + j] = value;
            borrow = u128::from(first || second);
        }
        let (value, first) = dividend[j + n].overflowing_sub(carry as u64);
        let (value, second) = value.overflowing_sub(borrow as u64);
        dividend[j + n] = value;

        if first || second {
            // The estimate was one too large: add the divisor back.
            estimate -= 1;
            let mut carry = 0u128;
            for i in 0..n {
                let sum = u128::from(dividend[i + j]) + u128::from(divisor[i]) + carry;
                dividend[i + j] = sum as u64;
                carry = sum >> 64;
            }
            dividend[j + n] = dividend[j + n].wrapping_add(carry as u64);
        }
        quotient[j] = estimate as u64;
    }

    dividend.truncate(n);
    (trim(quotient), shift_right(&trim(dividend), shift))
}

pub fn rem(a: &[u64], b: &[u64]) -> Natural {
    div_rem(a, b).1
}

fn shift_left(value: &[u64], shift: u32) -> Natural {
    if shift == 0 {
        return value.to_vec();
    }
    let mut shifted = Vec::with_capacity(value.len() + 1);
    let mut carry = 0u64;
    for &limb in value {
        shifted.push((limb << shift) | carry);
        carry = limb >> (64 - shift);
    }
    shifted.push(carry);
    trim(shifted)
}

fn shift_right(value: &[u64], shift: u32) -> Natural {
    if shift == 0 {
        return value.to_vec();
    }
    let mut shifted = vec![0u64; value.len()];
    for (index, limb) in value.iter().enumerate() {
        shifted[index] = limb >> shift;
        if let Some(next) = value.get(index + 1) {
            shifted[index] |= next << (64 - shift);
        }
    }
    trim(shifted)
}

/// The spec's MODEXP result: `base^exponent mod modulus` as `modulus.len()` big-endian bytes,
/// all zero when the modulus is zero (`pow(0, 0, m)` is `1 % m`, as in Python).
pub fn modexp(base: &[u8], exponent: &[u8], modulus: &[u8]) -> Vec<u8> {
    let modulus_value = from_be_bytes(modulus);
    if modulus_value.is_empty() {
        return vec![0u8; modulus.len()];
    }
    let exponent_value = from_be_bytes(exponent);
    let base_value = rem(&from_be_bytes(base), &modulus_value);
    let mut result = rem(&from_u64(1), &modulus_value);
    for index in (0..bit_length(&exponent_value)).rev() {
        result = rem(&mul(&result, &result), &modulus_value);
        if bit(&exponent_value, index) {
            result = rem(&mul(&result, &base_value), &modulus_value);
        }
    }
    to_be_bytes(&result, modulus.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn natural(hex: &str) -> Natural {
        from_be_bytes(&primitives::hex::decode(hex).unwrap())
    }

    #[test]
    fn byte_conversions_round_trip_and_trim() {
        assert_eq!(from_be_bytes(&[]), Natural::new());
        assert_eq!(from_be_bytes(&[0, 0, 0]), Natural::new());
        assert_eq!(from_be_bytes(&[1, 0, 0, 0, 0, 0, 0, 0, 2]), vec![2, 1]);
        assert_eq!(to_be_bytes(&[0x0102], 4), [0, 0, 1, 2]);
        let bytes: Vec<u8> = (1..=40).collect();
        assert_eq!(to_be_bytes(&from_be_bytes(&bytes), 40), bytes);
    }

    #[test]
    fn division_matches_python_big_integers() {
        // Python: divmod(int(a, 16), int(b, 16)).
        let cases = [
            (
                "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210ff",
                "0123456789abcdef0123456789",
                "e0000000000000d2f00000008420c5c1f00000f84a",
                "5382a41d831e0e86e5d56b65",
            ),
            (
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "fffffffffffffffffffffffffffffffe",
                "0100000000000000000000000000000002",
                "03",
            ),
            (
                "80000000000000000000000000000000000000000000000000000000",
                "800000000000000000000001",
                "fffffffffffffffffffffffe00000000",
                "0200000000",
            ),
            (
                "01000000000000000000000000000000000000000000000000",
                "ffffffffffffffff0000000000000001",
                "010000000000000000",
                "ffffffffffffffff0000000000000000",
            ),
        ];
        for (a, b, q, r) in cases {
            let (quotient, remainder) = div_rem(&natural(a), &natural(b));
            assert_eq!(quotient, natural(q), "{a} / {b}");
            assert_eq!(remainder, natural(r), "{a} % {b}");
        }
        assert_eq!(
            div_rem(&natural("05"), &[]),
            (Natural::new(), natural("05"))
        );
        assert_eq!(
            div_rem(&natural("05"), &natural("07")),
            (Natural::new(), natural("05"))
        );
    }

    #[test]
    fn division_reconstructs_the_dividend() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for (a_len, b_len) in [
            (1, 1),
            (4, 2),
            (9, 3),
            (16, 16),
            (33, 17),
            (130, 64),
            (256, 128),
        ] {
            let a: Natural = trim((0..a_len).map(|_| next()).collect());
            let mut b: Natural = trim((0..b_len).map(|_| next()).collect());
            if let Some(top) = b.last_mut() {
                // Exercise the add-back path's neighbourhood with a small top limb.
                *top >>= 40;
            }
            let b = trim(b);
            let (quotient, remainder) = div_rem(&a, &b);
            assert_eq!(compare(&remainder, &b), Ordering::Less);
            let mut rebuilt = mul(&quotient, &b);
            rebuilt.resize(rebuilt.len().max(remainder.len()) + 1, 0);
            let mut carry = 0u128;
            for (index, limb) in rebuilt.iter_mut().enumerate() {
                let sum = u128::from(*limb)
                    + u128::from(remainder.get(index).copied().unwrap_or(0))
                    + carry;
                *limb = sum as u64;
                carry = sum >> 64;
            }
            assert_eq!(trim(rebuilt), a, "{a_len} limbs by {b_len}");
        }
    }

    #[test]
    fn modexp_edge_cases_follow_python_pow() {
        assert_eq!(modexp(&[3], &[5], &[7]), [5]);
        // pow(0, 0, m) is 1 % m; pow(x, 0, 1) is 0.
        assert_eq!(modexp(&[], &[], &[0, 5]), [0, 1]);
        assert_eq!(modexp(&[9], &[], &[1]), [0]);
        assert_eq!(modexp(&[9], &[3], &[0, 0]), [0, 0]);
        assert_eq!(modexp(&[2], &[10], &[]), Vec::<u8>::new());
        // EIP-198: 3^(p-1) mod p = 1 for p = 2^256 - 2^32 - 977.
        let p = primitives::hex::decode(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f",
        )
        .unwrap();
        let p_minus_one = primitives::hex::decode(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2e",
        )
        .unwrap();
        let mut one = [0u8; 32];
        one[31] = 1;
        assert_eq!(modexp(&[3], &p_minus_one, &p), one);
        // EIP-198's second example: a zero base gives zero.
        assert_eq!(modexp(&[], &p_minus_one, &p), [0u8; 32]);
    }
}
