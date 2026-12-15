//! EIP-2537 encodes a BLS12-381 base-field element in 64 big-endian bytes; ZisK's accelerators
//! take the 48 significant ones (ziskos's 384-bit field operands). Both order G2 coordinates
//! as `c0 ‖ c1`, so a point converts coordinate by coordinate.
//!
//! An element whose 16 leading bytes are not all zero is at least 2^384, above the modulus,
//! and the spec rejects it (`bls12_381/__init__.py:bytes_to_fq`); the conversion rejects it
//! here, and ziskos checks the remaining 48 bytes against the modulus.

const PADDED: usize = 64;
const PACKED: usize = 48;
const PADDING: usize = PADDED - PACKED;

/// Each 64-byte coordinate of `padded` with its 16 zero bytes dropped, or `None` when one of
/// them is not zero. `P` is `N / 64 * 48`.
pub fn pack<const N: usize, const P: usize>(padded: &[u8; N]) -> Option<[u8; P]> {
    if !N.is_multiple_of(PADDED) || N / PADDED * PACKED != P {
        return None;
    }
    let mut packed = [0u8; P];
    for (out, coordinate) in packed
        .as_chunks_mut::<PACKED>()
        .0
        .iter_mut()
        .zip(padded.as_chunks::<PADDED>().0)
    {
        let (padding, value) = coordinate.split_at(PADDING);
        if padding.iter().any(|byte| *byte != 0) {
            return None;
        }
        out.copy_from_slice(value);
    }
    Some(packed)
}

/// The inverse of [`pack`]: each 48-byte coordinate preceded by 16 zero bytes. `N` is
/// `P / 48 * 64`; a mismatched pair of sizes yields all zeros, which no caller instantiates.
pub fn unpack<const P: usize, const N: usize>(packed: &[u8; P]) -> [u8; N] {
    let mut padded = [0u8; N];
    if !P.is_multiple_of(PACKED) || P / PACKED * PADDED != N {
        return padded;
    }
    for (out, value) in padded
        .as_chunks_mut::<PADDED>()
        .0
        .iter_mut()
        .zip(packed.as_chunks::<PACKED>().0)
    {
        out[PADDING..].copy_from_slice(value);
    }
    padded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counting(len: usize) -> alloc::vec::Vec<u8> {
        (0..len).map(|i| (i % 251) as u8 + 1).collect()
    }

    #[test]
    fn g1_and_g2_round_trip() {
        let packed: [u8; 96] = counting(96).try_into().unwrap();
        let padded: [u8; 128] = unpack(&packed);
        assert_eq!(&padded[..16], &[0; 16]);
        assert_eq!(&padded[16..64], &packed[..48]);
        assert_eq!(&padded[64..80], &[0; 16]);
        assert_eq!(&padded[80..], &packed[48..]);
        assert_eq!(pack::<128, 96>(&padded), Some(packed));

        let packed: [u8; 192] = counting(192).try_into().unwrap();
        let padded: [u8; 256] = unpack(&packed);
        for coordinate in 0..4 {
            assert_eq!(&padded[coordinate * 64..coordinate * 64 + 16], &[0; 16]);
            assert_eq!(
                &padded[coordinate * 64 + 16..(coordinate + 1) * 64],
                &packed[coordinate * 48..(coordinate + 1) * 48]
            );
        }
        assert_eq!(pack::<256, 192>(&padded), Some(packed));
    }

    #[test]
    fn a_non_zero_padding_byte_in_any_coordinate_is_rejected() {
        let padded: [u8; 256] = unpack(&[0xffu8; 192]);
        for coordinate in 0..4 {
            for byte in 0..16 {
                let mut bad = padded;
                bad[coordinate * 64 + byte] = 1;
                assert_eq!(
                    pack::<256, 192>(&bad),
                    None,
                    "coordinate {coordinate} byte {byte}"
                );
            }
        }
        let mut field_element = [0u8; 64];
        field_element[15] = 0x80;
        assert_eq!(pack::<64, 48>(&field_element), None);
        field_element[15] = 0;
        field_element[16] = 0x80;
        let mut expected = [0u8; 48];
        expected[0] = 0x80;
        assert_eq!(pack::<64, 48>(&field_element), Some(expected));
    }

    #[test]
    fn infinity_stays_all_zeros() {
        assert_eq!(pack::<128, 96>(&[0; 128]), Some([0; 96]));
        assert_eq!(unpack::<192, 256>(&[0; 192]), [0; 256]);
    }

    #[test]
    fn mismatched_sizes_are_refused() {
        assert_eq!(pack::<128, 48>(&[0; 128]), None);
        assert_eq!(pack::<100, 75>(&[0; 100]), None);
        assert_eq!(unpack::<96, 100>(&[1; 96]), [0; 100]);
    }
}
