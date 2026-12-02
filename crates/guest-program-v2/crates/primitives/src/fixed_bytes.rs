//! Fixed-size byte strings: 32-byte hashes and words, 20-byte addresses.

use core::fmt;

/// 8-aligned so hashing and table lookups read it with aligned word loads, and so it can
/// be handed to a ZisK syscall directly (syscall buffers must be 8-aligned).
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(C, align(8))]
pub struct B256(pub [u8; 32]);

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Address(pub [u8; 20]);

impl B256 {
    pub const ZERO: Self = Self([0; 32]);

    /// `None` unless `bytes` is exactly 32 bytes long.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }
}

impl Address {
    pub const ZERO: Self = Self([0; 20]);

    /// `None` unless `bytes` is exactly 20 bytes long.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }
}

impl fmt::Debug for B256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    f.write_str("0x")?;
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_puts_a_1_aligned_value_on_a_word() {
        assert_eq!(core::mem::align_of::<crate::Aligned<[u8; 18]>>(), 8);
        assert_eq!(core::mem::size_of::<crate::Aligned<[u8; 18]>>(), 24);
        static VALUE: crate::Aligned<[u8; 3]> = crate::Aligned([1, 2, 3]);
        assert_eq!(core::ptr::from_ref(&VALUE).addr() % 8, 0);
        assert_eq!(VALUE.0, [1, 2, 3]);
    }

    #[test]
    fn b256_is_8_aligned_and_32_bytes() {
        assert_eq!(core::mem::align_of::<B256>(), 8);
        assert_eq!(core::mem::size_of::<B256>(), 32);
        assert_eq!(core::mem::size_of::<Address>(), 20);
    }

    #[test]
    fn from_slice_requires_the_exact_length() {
        assert_eq!(B256::from_slice(&[7u8; 32]), Some(B256([7; 32])));
        assert_eq!(B256::from_slice(&[7u8; 31]), None);
        assert_eq!(B256::from_slice(&[7u8; 33]), None);
        assert_eq!(Address::from_slice(&[1u8; 20]), Some(Address([1; 20])));
        assert_eq!(Address::from_slice(&[]), None);
    }

    #[test]
    fn order_is_lexicographic_on_bytes() {
        let mut low = [0u8; 20];
        low[19] = 0xff;
        let mut high = [0u8; 20];
        high[0] = 1;
        assert!(Address(low) < Address(high));
    }

    #[test]
    fn debug_prints_hex() {
        let mut bytes = [0u8; 20];
        bytes[0] = 0xab;
        bytes[19] = 0x01;
        assert_eq!(
            format!("{:?}", Address(bytes)),
            "0xab00000000000000000000000000000000000001"
        );
    }
}
