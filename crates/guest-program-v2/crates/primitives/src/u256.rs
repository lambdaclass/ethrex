//! 256-bit unsigned integers on four little-endian `u64` limbs, with the arithmetic the EVM
//! defines on them (execution spec, `vm/instructions/{arithmetic,bitwise,comparison}.py`).
//! Signed operations read the value as two's complement.

use core::cmp::Ordering;
use core::fmt;
use core::ops::{BitAnd, BitOr, BitXor, Not};

/// Limb 0 is the least significant.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct U256(pub [u64; 4]);

impl U256 {
    pub const ZERO: Self = Self([0; 4]);
    pub const ONE: Self = Self([1, 0, 0, 0]);
    pub const MAX: Self = Self([u64::MAX; 4]);

    pub const fn from_u64(value: u64) -> Self {
        Self([value, 0, 0, 0])
    }

    pub fn from_be_bytes(bytes: &[u8; 32]) -> Self {
        let mut limbs = [0u64; 4];
        let (words, _) = bytes.as_chunks::<8>();
        for (limb, word) in limbs.iter_mut().rev().zip(words) {
            *limb = u64::from_be_bytes(*word);
        }
        Self(limbs)
    }

    pub fn to_be_bytes(&self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        let (words, _) = bytes.as_chunks_mut::<8>();
        for (word, limb) in words.iter_mut().zip(self.0.iter().rev()) {
            *word = limb.to_be_bytes();
        }
        bytes
    }

    /// A big-endian value of at most 32 bytes; leading zero bytes are accepted.
    pub fn from_be_slice(bytes: &[u8]) -> Option<Self> {
        let start = 32usize.checked_sub(bytes.len())?;
        let mut padded = [0u8; 32];
        padded.get_mut(start..)?.copy_from_slice(bytes);
        Some(Self::from_be_bytes(&padded))
    }

    /// The value when it fits in a `u64`.
    pub fn to_u64(&self) -> Option<u64> {
        let [low, a, b, c] = self.0;
        if a | b | c == 0 { Some(low) } else { None }
    }

    pub fn is_zero(&self) -> bool {
        let [a, b, c, d] = self.0;
        a | b | c | d == 0
    }

    /// The two's complement sign bit.
    pub fn is_negative(&self) -> bool {
        self.0[3] >> 63 == 1
    }

    /// 256 for zero, as EVM CLZ defines it.
    pub fn leading_zeros(&self) -> u32 {
        let mut zeros = 0;
        for limb in self.0.iter().rev() {
            if *limb != 0 {
                return zeros + limb.leading_zeros();
            }
            zeros += 64;
        }
        zeros
    }

    /// The bit length: 0 for zero.
    pub fn bits(&self) -> u32 {
        256 - self.leading_zeros()
    }

    /// Bytes in the shortest big-endian encoding: 0 for zero.
    pub fn byte_len(&self) -> usize {
        self.bits().div_ceil(8) as usize
    }

    fn bit(&self, index: u32) -> bool {
        match self.0.get((index / 64) as usize) {
            Some(limb) => (limb >> (index % 64)) & 1 == 1,
            None => false,
        }
    }

    pub fn overflowing_add(self, rhs: Self) -> (Self, bool) {
        let mut sum = [0u64; 4];
        let mut carry = false;
        for ((out, a), b) in sum.iter_mut().zip(self.0).zip(rhs.0) {
            let (partial, carry_a) = a.overflowing_add(b);
            let (total, carry_b) = partial.overflowing_add(carry as u64);
            *out = total;
            carry = carry_a | carry_b;
        }
        (Self(sum), carry)
    }

    pub fn wrapping_add(self, rhs: Self) -> Self {
        self.overflowing_add(rhs).0
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.overflowing_add(rhs) {
            (sum, false) => Some(sum),
            (_, true) => None,
        }
    }

    pub fn overflowing_sub(self, rhs: Self) -> (Self, bool) {
        let mut difference = [0u64; 4];
        let mut borrow = false;
        for ((out, a), b) in difference.iter_mut().zip(self.0).zip(rhs.0) {
            let (partial, borrow_a) = a.overflowing_sub(b);
            let (total, borrow_b) = partial.overflowing_sub(borrow as u64);
            *out = total;
            borrow = borrow_a | borrow_b;
        }
        (Self(difference), borrow)
    }

    pub fn wrapping_sub(self, rhs: Self) -> Self {
        self.overflowing_sub(rhs).0
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.overflowing_sub(rhs) {
            (difference, false) => Some(difference),
            (_, true) => None,
        }
    }

    pub fn wrapping_neg(self) -> Self {
        Self::ZERO.wrapping_sub(self)
    }

    pub fn wrapping_mul(self, rhs: Self) -> Self {
        let mut product = [0u64; 4];
        for (i, &a) in self.0.iter().enumerate() {
            let mut carry = 0u64;
            for (out, &b) in product[i..].iter_mut().zip(rhs.0.iter()) {
                let t = a as u128 * b as u128 + *out as u128 + carry as u128;
                *out = t as u64;
                carry = (t >> 64) as u64;
            }
        }
        Self(product)
    }

    /// The full 512-bit product, little-endian limbs.
    fn widening_mul(self, rhs: Self) -> [u64; 8] {
        let mut product = [0u64; 8];
        for (i, &a) in self.0.iter().enumerate() {
            let mut carry = 0u64;
            for (out, &b) in product[i..i + 4].iter_mut().zip(rhs.0.iter()) {
                let t = a as u128 * b as u128 + *out as u128 + carry as u128;
                *out = t as u64;
                carry = (t >> 64) as u64;
            }
            product[i + 4] = carry;
        }
        product
    }

    /// Quotient and remainder; both are zero for a zero divisor (EVM DIV and MOD).
    pub fn div_rem(self, divisor: Self) -> (Self, Self) {
        if divisor.is_zero() {
            return (Self::ZERO, Self::ZERO);
        }
        let [a, b, c, d] = self.0;
        let (quotient, remainder) = div_rem_limbs(&[a, b, c, d, 0, 0, 0, 0], &divisor.0);
        let [q0, q1, q2, q3, ..] = quotient;
        (Self([q0, q1, q2, q3]), Self(remainder))
    }

    /// EVM SDIV: zero for a zero divisor, and -2^255 / -1 wraps to -2^255.
    pub fn signed_div(self, divisor: Self) -> Self {
        let (dividend_negative, divisor_negative) = (self.is_negative(), divisor.is_negative());
        let quotient = self.abs().div_rem(divisor.abs()).0;
        if dividend_negative != divisor_negative {
            quotient.wrapping_neg()
        } else {
            quotient
        }
    }

    /// EVM SMOD: the remainder takes the dividend's sign; zero for a zero divisor.
    pub fn signed_rem(self, divisor: Self) -> Self {
        let remainder = self.abs().div_rem(divisor.abs()).1;
        if self.is_negative() {
            remainder.wrapping_neg()
        } else {
            remainder
        }
    }

    fn abs(self) -> Self {
        if self.is_negative() {
            self.wrapping_neg()
        } else {
            self
        }
    }

    /// EVM ADDMOD: `(self + rhs) % modulus` without wrapping the sum; zero for a zero modulus.
    pub fn add_mod(self, rhs: Self, modulus: Self) -> Self {
        if modulus.is_zero() {
            return Self::ZERO;
        }
        let (Self([a, b, c, d]), carry) = self.overflowing_add(rhs);
        div_rem_limbs(&[a, b, c, d, carry as u64, 0, 0, 0], &modulus.0)
            .1
            .into()
    }

    /// EVM MULMOD: `(self * rhs) % modulus` on the full product; zero for a zero modulus.
    pub fn mul_mod(self, rhs: Self, modulus: Self) -> Self {
        if modulus.is_zero() {
            return Self::ZERO;
        }
        div_rem_limbs(&self.widening_mul(rhs), &modulus.0).1.into()
    }

    /// EVM EXP: `self ^ exponent mod 2^256`.
    pub fn wrapping_pow(self, exponent: Self) -> Self {
        let mut result = Self::ONE;
        let mut base = self;
        let bits = exponent.bits();
        for index in 0..bits {
            if exponent.bit(index) {
                result = result.wrapping_mul(base);
            }
            if index + 1 < bits {
                base = base.wrapping_mul(base);
            }
        }
        result
    }

    /// EVM SIGNEXTEND: extends the sign of the value held in the low `byte_index + 1` bytes.
    pub fn sign_extend(self, byte_index: Self) -> Self {
        let byte_index = match byte_index.to_u64() {
            Some(index) if index < 31 => index as u32,
            _ => return self,
        };
        let sign_bit = byte_index * 8 + 7;
        let negative = self.bit(sign_bit);
        let sign_limb = (sign_bit / 64) as usize;
        let low_mask = u64::MAX >> (63 - sign_bit % 64);
        let mut limbs = self.0;
        for (i, limb) in limbs.iter_mut().enumerate() {
            let keep = match i.cmp(&sign_limb) {
                Ordering::Less => u64::MAX,
                Ordering::Equal => low_mask,
                Ordering::Greater => 0,
            };
            *limb = if negative {
                *limb | !keep
            } else {
                *limb & keep
            };
        }
        Self(limbs)
    }

    /// EVM BYTE: byte `index` counted from the most significant; zero past 31.
    pub fn byte_at(self, index: Self) -> Self {
        match index.to_u64() {
            Some(index) if index < 32 => {
                let from_low = 31 - index as u32;
                let limb = self.0.get((from_low / 8) as usize).copied().unwrap_or(0);
                Self::from_u64((limb >> (from_low % 8 * 8)) & 0xff)
            }
            _ => Self::ZERO,
        }
    }

    /// EVM SHL: zero for a shift of 256 or more.
    pub fn shift_left(self, shift: Self) -> Self {
        let Some(shift) = shift.to_u64().filter(|shift| *shift < 256) else {
            return Self::ZERO;
        };
        let (limb_shift, bit_shift) = ((shift / 64) as usize, (shift % 64) as u32);
        let mut limbs = [0u64; 4];
        for (i, out) in limbs.iter_mut().enumerate().skip(limb_shift) {
            let source = i - limb_shift;
            *out = self.0[source] << bit_shift;
            if bit_shift > 0 && source > 0 {
                *out |= self.0[source - 1] >> (64 - bit_shift);
            }
        }
        Self(limbs)
    }

    /// EVM SHR: zero for a shift of 256 or more.
    pub fn shift_right(self, shift: Self) -> Self {
        let Some(shift) = shift.to_u64().filter(|shift| *shift < 256) else {
            return Self::ZERO;
        };
        let (limb_shift, bit_shift) = ((shift / 64) as usize, (shift % 64) as u32);
        let mut limbs = [0u64; 4];
        for (i, out) in limbs.iter_mut().enumerate().take(4 - limb_shift) {
            let source = i + limb_shift;
            *out = self.0[source] >> bit_shift;
            if bit_shift > 0 && source + 1 < 4 {
                *out |= self.0[source + 1] << (64 - bit_shift);
            }
        }
        Self(limbs)
    }

    /// EVM SAR: shifts in copies of the sign bit; a shift of 256 or more leaves 0 or all ones.
    pub fn arithmetic_shift_right(self, shift: Self) -> Self {
        if self.is_negative() {
            !(!self).shift_right(shift)
        } else {
            self.shift_right(shift)
        }
    }

    /// Order of the values read as two's complement (EVM SLT and SGT).
    pub fn signed_cmp(&self, other: &Self) -> Ordering {
        match (self.is_negative(), other.is_negative()) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => self.cmp(other),
        }
    }
}

impl From<u64> for U256 {
    fn from(value: u64) -> Self {
        Self::from_u64(value)
    }
}

impl From<[u64; 4]> for U256 {
    fn from(limbs: [u64; 4]) -> Self {
        Self(limbs)
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        // The limbs are little-endian, so a derived (lexicographic) order would compare the
        // least significant limb first.
        for (a, b) in self.0.iter().rev().zip(other.0.iter().rev()) {
            match a.cmp(b) {
                Ordering::Equal => continue,
                unequal => return unequal,
            }
        }
        Ordering::Equal
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl BitAnd for U256 {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        let [a, b, c, d] = self.0;
        let [e, f, g, h] = rhs.0;
        Self([a & e, b & f, c & g, d & h])
    }
}

impl BitOr for U256 {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        let [a, b, c, d] = self.0;
        let [e, f, g, h] = rhs.0;
        Self([a | e, b | f, c | g, d | h])
    }
}

impl BitXor for U256 {
    type Output = Self;
    fn bitxor(self, rhs: Self) -> Self {
        let [a, b, c, d] = self.0;
        let [e, f, g, h] = rhs.0;
        Self([a ^ e, b ^ f, c ^ g, d ^ h])
    }
}

impl Not for U256 {
    type Output = Self;
    fn not(self) -> Self {
        let [a, b, c, d] = self.0;
        Self([!a, !b, !c, !d])
    }
}

impl fmt::Debug for U256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "0x{d:016x}{c:016x}{b:016x}{a:016x}")
    }
}

fn significant_limbs(limbs: &[u64]) -> usize {
    limbs
        .iter()
        .rposition(|limb| *limb != 0)
        .map_or(0, |top| top + 1)
}

/// `numerator / denominator` and `numerator % denominator` by Knuth's algorithm D (TAOCP
/// vol. 2, 4.3.1) with 64-bit digits. A zero denominator gives zero for both.
fn div_rem_limbs(numerator: &[u64; 8], denominator: &[u64; 4]) -> ([u64; 8], [u64; 4]) {
    let mut quotient = [0u64; 8];
    let mut remainder = [0u64; 4];
    let n = significant_limbs(denominator);
    let m = significant_limbs(numerator);
    if n == 0 {
        return (quotient, remainder);
    }
    if m < n {
        remainder[..m].copy_from_slice(&numerator[..m]);
        return (quotient, remainder);
    }
    if n == 1 {
        let divisor = denominator[0] as u128;
        let mut rest = 0u128;
        for (q, &digit) in quotient[..m].iter_mut().zip(&numerator[..m]).rev() {
            let current = (rest << 64) | digit as u128;
            *q = (current / divisor) as u64;
            rest = current % divisor;
        }
        remainder[0] = rest as u64;
        return (quotient, remainder);
    }

    // D1: normalize so the divisor's top digit has its high bit set; the dividend gains a digit.
    let shift = denominator[n - 1].leading_zeros();
    let v = shift_limbs_left(denominator, shift);
    let mut u = [0u64; 9];
    let shifted = shift_limbs_left(numerator, shift);
    u[..8].copy_from_slice(&shifted);
    if shift > 0 {
        u[8] = numerator[7] >> (64 - shift);
    }
    let (v_top, v_next) = (v[n - 1] as u128, v[n - 2] as u128);

    for j in (0..=m - n).rev() {
        // D3: estimate the quotient digit from the top two dividend digits, then correct it
        // with the next divisor digit, so it is at most one too large.
        let top = ((u[j + n] as u128) << 64) | u[j + n - 1] as u128;
        let mut q_hat = top / v_top;
        let mut r_hat = top % v_top;
        while q_hat > u64::MAX as u128 || q_hat * v_next > ((r_hat << 64) | u[j + n - 2] as u128) {
            q_hat -= 1;
            r_hat += v_top;
            if r_hat > u64::MAX as u128 {
                break;
            }
        }
        let q_hat = q_hat as u64;

        // D4: subtract q_hat * v from the current window of u.
        let mut carry = 0u64;
        let mut borrow = false;
        for (digit, &v_digit) in u[j..j + n].iter_mut().zip(&v[..n]) {
            let product = q_hat as u128 * v_digit as u128 + carry as u128;
            carry = (product >> 64) as u64;
            let (partial, borrow_a) = digit.overflowing_sub(product as u64);
            let (total, borrow_b) = partial.overflowing_sub(borrow as u64);
            *digit = total;
            borrow = borrow_a | borrow_b;
        }
        let (partial, borrow_a) = u[j + n].overflowing_sub(carry);
        let (total, borrow_b) = partial.overflowing_sub(borrow as u64);
        u[j + n] = total;
        quotient[j] = q_hat;

        // D6: q_hat was one too large (probability about 2/2^64): add v back.
        if borrow_a | borrow_b {
            quotient[j] = q_hat.wrapping_sub(1);
            let mut carry = false;
            for (digit, &v_digit) in u[j..j + n].iter_mut().zip(&v[..n]) {
                let (partial, carry_a) = digit.overflowing_add(v_digit);
                let (total, carry_b) = partial.overflowing_add(carry as u64);
                *digit = total;
                carry = carry_a | carry_b;
            }
            u[j + n] = u[j + n].wrapping_add(carry as u64);
        }
    }

    // D8: the remainder is the low n digits of u, shifted back.
    for (i, out) in remainder[..n].iter_mut().enumerate() {
        *out = if shift == 0 {
            u[i]
        } else {
            (u[i] >> shift) | (u[i + 1] << (64 - shift))
        };
    }
    (quotient, remainder)
}

/// Shifts a little-endian limb array left by `shift` < 64 bits, dropping the bits shifted out.
fn shift_limbs_left<const N: usize>(limbs: &[u64; N], shift: u32) -> [u64; N] {
    if shift == 0 {
        return *limbs;
    }
    let mut shifted = [0u64; N];
    let mut carry = 0u64;
    for (out, &limb) in shifted.iter_mut().zip(limbs) {
        *out = (limb << shift) | carry;
        carry = limb >> (64 - shift);
    }
    shifted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(hex: &str) -> U256 {
        let digits = hex.trim_start_matches("0x");
        let mut padded = "0".repeat(64 - digits.len());
        padded.push_str(digits);
        let bytes: [u8; 32] = crate::hex::decode(&padded).unwrap().try_into().unwrap();
        U256::from_be_bytes(&bytes)
    }

    #[test]
    fn be_bytes_round_trip_and_limb_order() {
        let value = u("0x0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20");
        assert_eq!(value.0[0], 0x191a1b1c1d1e1f20);
        assert_eq!(value.0[3], 0x0102030405060708);
        assert_eq!(U256::from_be_bytes(&value.to_be_bytes()), value);
        assert_eq!(
            U256::from_be_slice(&[0x01, 0x00]),
            Some(U256::from_u64(256))
        );
        assert_eq!(U256::from_be_slice(&[]), Some(U256::ZERO));
        assert_eq!(U256::from_be_slice(&[0u8; 33]), None);
    }

    #[test]
    fn order_compares_the_most_significant_limb_first() {
        let high = U256([0, 0, 0, 1]);
        let low = U256([u64::MAX, u64::MAX, u64::MAX, 0]);
        assert!(high > low);
        assert_eq!(U256::MAX.signed_cmp(&U256::ONE), Ordering::Less);
        assert_eq!(U256::ONE.signed_cmp(&U256::MAX), Ordering::Greater);
    }

    #[test]
    fn widths_and_conversions() {
        assert_eq!(U256::ZERO.leading_zeros(), 256);
        assert_eq!(U256::ZERO.byte_len(), 0);
        assert_eq!(U256::from_u64(0x80).byte_len(), 1);
        assert_eq!(U256::from_u64(0x100).byte_len(), 2);
        assert_eq!(U256::MAX.bits(), 256);
        assert_eq!(U256([0, 1, 0, 0]).to_u64(), None);
        assert_eq!(U256::from_u64(7).to_u64(), Some(7));
    }

    #[test]
    fn checked_add_and_sub_report_overflow() {
        assert_eq!(U256::MAX.checked_add(U256::ONE), None);
        assert_eq!(U256::MAX.overflowing_add(U256::ONE), (U256::ZERO, true));
        assert_eq!(U256::ZERO.checked_sub(U256::ONE), None);
        assert_eq!(U256::ZERO.overflowing_sub(U256::ONE), (U256::MAX, true));
        assert_eq!(
            U256::from_u64(5).checked_sub(U256::from_u64(3)),
            Some(U256::from_u64(2))
        );
    }

    #[test]
    fn division_by_zero_is_zero() {
        let value = u("0x1234");
        assert_eq!(value.div_rem(U256::ZERO), (U256::ZERO, U256::ZERO));
        assert_eq!(value.signed_div(U256::ZERO), U256::ZERO);
        assert_eq!(value.signed_rem(U256::ZERO), U256::ZERO);
        assert_eq!(value.add_mod(value, U256::ZERO), U256::ZERO);
        assert_eq!(value.mul_mod(value, U256::ZERO), U256::ZERO);
    }

    #[test]
    fn knuth_add_back_branch() {
        // Operands that take step D6 (q_hat one too large after the two-digit test).
        let dividend = u("0x80000000000000007fffffffffffffff80000000000000018000000000000000");
        let divisor = u("0x10000000000000000ffffffffffffffffffffffff");
        let (quotient, remainder) = dividend.div_rem(divisor);
        assert_eq!(quotient, u("0x7fffffffffffffffffffffff"));
        assert_eq!(remainder, u("0xffffffff80000001800000017fffffffffffffff"));
        assert_eq!(
            quotient.wrapping_mul(divisor).wrapping_add(remainder),
            dividend
        );
    }

    #[test]
    fn signed_division_wraps_at_the_minimum() {
        let minimum = U256([0, 0, 0, 1 << 63]);
        assert_eq!(minimum.signed_div(U256::MAX), minimum);
        assert_eq!(minimum.signed_rem(U256::MAX), U256::ZERO);
        let minus_seven = U256::from_u64(7).wrapping_neg();
        assert_eq!(
            minus_seven.signed_div(U256::from_u64(2)),
            U256::from_u64(3).wrapping_neg()
        );
        assert_eq!(
            minus_seven.signed_rem(U256::from_u64(2)),
            U256::ONE.wrapping_neg()
        );
    }

    #[test]
    fn modular_operations_use_the_unwrapped_value() {
        assert_eq!(
            U256::MAX.add_mod(U256::from_u64(2), U256::MAX),
            U256::from_u64(2)
        );
        assert_eq!(
            U256::MAX.mul_mod(U256::MAX, U256::from_u64(12)),
            U256::from_u64(9)
        );
    }

    #[test]
    fn shifts_saturate_at_256() {
        let value = U256::from_u64(1);
        assert_eq!(
            value.shift_left(U256::from_u64(255)),
            U256([0, 0, 0, 1 << 63])
        );
        assert_eq!(value.shift_left(U256::from_u64(256)), U256::ZERO);
        assert_eq!(U256::MAX.shift_right(U256([0, 1, 0, 0])), U256::ZERO);
        assert_eq!(U256::MAX.arithmetic_shift_right(U256::MAX), U256::MAX);
        assert_eq!(U256::ONE.arithmetic_shift_right(U256::MAX), U256::ZERO);
    }

    #[test]
    fn byte_and_sign_extend_index_from_the_top() {
        let value = u("0x0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20");
        assert_eq!(value.byte_at(U256::ZERO), U256::from_u64(1));
        assert_eq!(value.byte_at(U256::from_u64(31)), U256::from_u64(0x20));
        assert_eq!(value.byte_at(U256::from_u64(32)), U256::ZERO);
        assert_eq!(U256::from_u64(0xff).sign_extend(U256::ZERO), U256::MAX);
        assert_eq!(
            U256::from_u64(0x7f).sign_extend(U256::ZERO),
            U256::from_u64(0x7f)
        );
        assert_eq!(U256::from_u64(0x1ff).sign_extend(U256::ZERO), U256::MAX);
        assert_eq!(value.sign_extend(U256::from_u64(31)), value);
        assert_eq!(value.sign_extend(U256::MAX), value);
    }

    #[test]
    fn pow_wraps() {
        assert_eq!(
            U256::from_u64(2).wrapping_pow(U256::from_u64(255)),
            U256([0, 0, 0, 1 << 63])
        );
        assert_eq!(
            U256::from_u64(2).wrapping_pow(U256::from_u64(256)),
            U256::ZERO
        );
        assert_eq!(U256::ZERO.wrapping_pow(U256::ZERO), U256::ONE);
        assert_eq!(U256::MAX.wrapping_pow(U256::from_u64(3)), U256::MAX);
    }
}
