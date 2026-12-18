//! SHAKE256, the extendable-output function of FIPS 202.
//!
//! SHAKE256 shares the Keccak-f[1600] permutation and the 136-byte rate of
//! Keccak-256 but pads with the domain bits `0x1F` instead of `0x01`, so its
//! first 32 output bytes never equal `keccak256` of the same input. EIP-8141
//! derives the 40-byte signature hash of a frame transaction with it.

use tiny_keccak::{Hasher, Shake};

/// The first `N` bytes of the SHAKE256 output of `data`.
pub fn shake256<const N: usize>(data: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    let mut sponge = Shake::v256();
    sponge.update(data);
    sponge.finalize(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
            .collect()
    }

    #[test]
    fn matches_fips_202_shake256() {
        // `hashlib.shake_256(data).hexdigest(40)`.
        let cases: [(&[u8], &str); 2] = [
            (
                b"",
                "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762fd75dc4ddd8c0f200",
            ),
            (
                b"abc",
                "483366601360a8771c6863080cc4114d8db44530f8f1e1ee4f94ea37e78b5739d5a15bef186a5386",
            ),
        ];
        for (data, expected) in cases {
            assert_eq!(shake256::<40>(data).to_vec(), hex(expected));
        }
        // An input longer than one 136-byte block.
        let long: Vec<u8> = (0..200u8).collect();
        assert_eq!(
            shake256::<40>(&long).to_vec(),
            hex("4ee1ca03272b05d3bfb1e1c79a967f823b9fc5e4bb3987b1ba9e9cb5afb07a5ee3a07fbd457a9436")
        );
    }

    #[test]
    fn a_shorter_output_is_a_prefix_of_a_longer_one() {
        let long = shake256::<40>(b"frame");
        let short = shake256::<32>(b"frame");
        assert_eq!(&long[..32], &short[..]);
    }

    #[test]
    fn differs_from_keccak256() {
        assert_ne!(
            shake256::<32>(b"abc"),
            crate::keccak::keccak_hash(b"abc"),
            "SHAKE256 pads with 0x1F, Keccak-256 with 0x01"
        );
    }
}
