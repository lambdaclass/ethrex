//! Integers wider than the EVM's word: the spec's unbounded `Uint` header and transaction
//! fields as they decode, and the 512-bit arithmetic that header validation and transaction
//! admission need to compute the spec's formulas exactly on 256-bit operands.

use core::cmp::Ordering;

use crate::U256;
use crate::rlp::{DecodeError, Decoder};

/// A canonical RLP integer of any width (`ethereum_types.numeric.Uint`): its big-endian
/// digits without a leading zero, empty for zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Uint<'a>(&'a [u8]);

impl<'a> Uint<'a> {
    #[inline(always)]
    pub fn decode(decoder: &mut Decoder<'a>) -> Result<Self, DecodeError> {
        let digits = decoder.bytes()?;
        if digits.first() == Some(&0) {
            return Err(DecodeError::IntegerLeadingZero);
        }
        Ok(Self(digits))
    }

    pub fn digits(&self) -> &'a [u8] {
        self.0
    }

    /// The value when it fits in 256 bits; `None` where a value is needed makes the input false,
    /// a deliberate divergence from the spec's unbounded integers, reachable only by a prover.
    pub fn to_u256(&self) -> Option<U256> {
        U256::from_be_slice(self.0)
    }
}

const LIMBS: usize = 8;

/// An unsigned 512-bit integer, limb 0 the least significant. Every operation that could
/// leave 512 bits says so in its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wide([u64; LIMBS]);

impl Wide {
    pub const ZERO: Self = Self([0; LIMBS]);

    pub fn from_u256(value: U256) -> Self {
        let mut limbs = [0u64; LIMBS];
        for (limb, value) in limbs.iter_mut().zip(value.0) {
            *limb = value;
        }
        Self(limbs)
    }

    pub fn from_u64(value: u64) -> Self {
        Self::from_u256(U256::from_u64(value))
    }

    /// The value when it fits in 256 bits.
    pub fn to_u256(&self) -> Option<U256> {
        let [a, b, c, d, high @ ..] = self.0;
        high.iter()
            .all(|limb| *limb == 0)
            .then_some(U256([a, b, c, d]))
    }

    /// The full product of two 256-bit values, which always fits.
    pub fn product(a: U256, b: U256) -> Self {
        let mut limbs = [0u64; LIMBS];
        for (i, &x) in a.0.iter().enumerate() {
            let mut carry = 0u128;
            for (j, &y) in b.0.iter().enumerate() {
                if let Some(limb) = limbs.get_mut(i + j) {
                    let t = u128::from(x) * u128::from(y) + u128::from(*limb) + carry;
                    *limb = t as u64;
                    carry = t >> 64;
                }
            }
            if let Some(limb) = limbs.get_mut(i + 4) {
                *limb = carry as u64;
            }
        }
        Self(limbs)
    }

    /// The full product of a 256-bit value and a 64-bit one, which always fits: what
    /// [`Wide::product`] gives for a 64-bit factor, at a quarter of its multiplications.
    pub fn product_u64(a: U256, b: u64) -> Self {
        let mut limbs = [0u64; LIMBS];
        let mut carry = 0u128;
        for (limb, x) in limbs.iter_mut().zip(a.0) {
            let t = u128::from(x) * u128::from(b) + carry;
            *limb = t as u64;
            carry = t >> 64;
        }
        if let Some(limb) = limbs.get_mut(4) {
            *limb = carry as u64;
        }
        Self(limbs)
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let mut limbs = [0u64; LIMBS];
        let mut carry = false;
        for ((out, a), b) in limbs.iter_mut().zip(self.0).zip(rhs.0) {
            let (sum, first) = a.overflowing_add(b);
            let (sum, second) = sum.overflowing_add(u64::from(carry));
            *out = sum;
            carry = first || second;
        }
        (!carry).then_some(Self(limbs))
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        let mut limbs = [0u64; LIMBS];
        let mut borrow = false;
        for ((out, a), b) in limbs.iter_mut().zip(self.0).zip(rhs.0) {
            let (difference, first) = a.overflowing_sub(b);
            let (difference, second) = difference.overflowing_sub(u64::from(borrow));
            *out = difference;
            borrow = first || second;
        }
        (!borrow).then_some(Self(limbs))
    }

    pub fn checked_mul_u64(self, rhs: u64) -> Option<Self> {
        let mut limbs = [0u64; LIMBS];
        let mut carry = 0u128;
        for (out, a) in limbs.iter_mut().zip(self.0) {
            let t = u128::from(a) * u128::from(rhs) + carry;
            *out = t as u64;
            carry = t >> 64;
        }
        (carry == 0).then_some(Self(limbs))
    }

    /// The quotient; `None` for a zero divisor.
    pub fn checked_div_u64(self, divisor: u64) -> Option<Self> {
        if divisor == 0 {
            return None;
        }
        let mut limbs = [0u64; LIMBS];
        let mut remainder = 0u128;
        for (out, a) in limbs.iter_mut().zip(self.0).rev() {
            let current = (remainder << 64) | u128::from(a);
            *out = (current / u128::from(divisor)) as u64;
            remainder = current % u128::from(divisor);
        }
        Some(Self(limbs))
    }

    /// The quotient by a 256-bit divisor, by shift and subtract; `None` for a zero divisor.
    /// Called a few times per block, so 512 short steps cost less than the code of a faster
    /// division would.
    pub fn checked_div(self, divisor: U256) -> Option<Self> {
        if divisor.is_zero() {
            return None;
        }
        let divisor = Self::from_u256(divisor);
        let mut quotient = Self::ZERO;
        let mut remainder = Self::ZERO;
        for bit in (0..64 * LIMBS).rev() {
            // Below a 256-bit divisor before the shift, so no bit is lost by it.
            remainder = remainder.shift_left_one();
            if self.bit(bit) {
                remainder.0[0] |= 1;
            }
            if remainder >= divisor {
                remainder = remainder.checked_sub(divisor).unwrap_or(Self::ZERO);
                if let Some(limb) = quotient.0.get_mut(bit / 64) {
                    *limb |= 1 << (bit % 64);
                }
            }
        }
        Some(quotient)
    }

    fn bit(&self, index: usize) -> bool {
        self.0
            .get(index / 64)
            .is_some_and(|limb| (limb >> (index % 64)) & 1 == 1)
    }

    fn shift_left_one(self) -> Self {
        let mut limbs = [0u64; LIMBS];
        let mut carry = 0;
        for (out, limb) in limbs.iter_mut().zip(self.0) {
            *out = (limb << 1) | carry;
            carry = limb >> 63;
        }
        Self(limbs)
    }
}

impl Ord for Wide {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.iter().rev().cmp(other.0.iter().rev())
    }
}

impl PartialOrd for Wide {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u256(text: &str) -> U256 {
        let digits = crate::hex::decode(&format!("{text:0>64}")).unwrap();
        U256::from_be_slice(&digits).unwrap()
    }

    fn wide(text: &str) -> Wide {
        let digits = crate::hex::decode(&format!("{text:0>128}")).unwrap();
        let mut limbs = [0u64; LIMBS];
        for (limb, word) in limbs.iter_mut().rev().zip(digits.chunks(8)) {
            *limb = u64::from_be_bytes(word.try_into().unwrap());
        }
        Wide(limbs)
    }

    #[test]
    fn uint_keeps_any_width_and_rejects_leading_zeros() {
        let mut forty_bytes = vec![0xa8];
        forty_bytes.extend([0xff; 40]);
        let value = Uint::decode(&mut Decoder::new(&forty_bytes)).unwrap();
        assert_eq!(value.digits(), &[0xff; 40]);
        assert_eq!(value.to_u256(), None);
        let zero = Uint::decode(&mut Decoder::new(&[0x80])).unwrap();
        assert_eq!(zero.to_u256(), Some(U256::ZERO));
        assert_eq!(
            Uint::decode(&mut Decoder::new(&[0x82, 0x00, 0x01])),
            Err(DecodeError::IntegerLeadingZero)
        );
        assert_eq!(
            Uint::decode(&mut Decoder::new(&[0x00])),
            Err(DecodeError::IntegerLeadingZero)
        );
    }

    #[test]
    fn wide_arithmetic_matches_python_integers() {
        // Expected values from Python's arbitrary-precision integers.
        let max = u256(&"f".repeat(64));
        assert_eq!(
            Wide::product(max, max),
            wide(&format!("{}e{}1", "f".repeat(63), "0".repeat(63)))
        );
        let a = u256("123456789abcdef0fedcba9876543210");
        let b = u256("fedcba98765432100123456789abcdef1");
        // hex(0x123456789abcdef0fedcba9876543210 * 0xfedcba98765432100123456789abcdef1)
        assert_eq!(
            Wide::product(a, b),
            wide("121fa00ad77d7423213d0003e234949aab8fccc8ea9838413224a4396cc6d0110")
        );
        // hex((2**256 - 1) * (2**64 - 1)) and hex(0x1234...3210 * 0xfedcba9876543210)
        assert_eq!(
            Wide::product_u64(max, u64::MAX),
            wide(&format!(
                "fffffffffffffffe{}0000000000000001",
                "f".repeat(48)
            ))
        );
        assert_eq!(
            Wide::product_u64(a, 0xfedc_ba98_7654_3210),
            wide("121fa00ad77d7423212849961ef529ccdeec6cd7a44a4100")
        );
        let product = Wide::product(max, max);
        assert_eq!(product.checked_div(max), Some(Wide::from_u256(max)));
        assert_eq!(Wide::product(a, b).checked_div(a), Some(Wide::from_u256(b)));
        assert_eq!(Wide::from_u64(7).checked_div(U256::ZERO), None);
        assert_eq!(
            Wide::from_u64(100).checked_div_u64(7),
            Some(Wide::from_u64(14))
        );
        assert_eq!(Wide::from_u64(1).checked_div_u64(0), None);
        let top = wide(&format!("8{}", "0".repeat(127)));
        assert_eq!(top.checked_mul_u64(2), None);
        assert_eq!(top.checked_add(top), None);
        assert_eq!(Wide::ZERO.checked_sub(Wide::from_u64(1)), None);
        assert_eq!(top.to_u256(), None);
        assert_eq!(Wide::from_u256(max).to_u256(), Some(max));
        assert!(top > Wide::from_u256(max));
    }

    /// [`Wide::product_u64`] is [`Wide::product`] with a 64-bit factor, on values around the
    /// limbs' carries and on a sequence of mixed ones.
    #[test]
    fn a_product_with_a_64_bit_factor_is_the_full_product() {
        let mut state = 0x0123_4567_89ab_cdefu64;
        let mut next = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let edges = [0, 1, 2, u64::MAX - 1, u64::MAX, 1 << 63];
        let mut values: Vec<U256> = edges
            .iter()
            .flat_map(|&low| edges.iter().map(move |&high| U256([low, high, low, high])))
            .collect();
        let factors: Vec<u64> = edges
            .iter()
            .copied()
            .chain((0..64).map(|_| next()))
            .collect();
        values.extend((0..64).map(|_| U256([next(), next(), next(), next()])));
        for a in values {
            for &b in &factors {
                assert_eq!(
                    Wide::product_u64(a, b),
                    Wide::product(a, U256::from_u64(b)),
                    "{a:?} * {b}"
                );
            }
        }
    }
}
