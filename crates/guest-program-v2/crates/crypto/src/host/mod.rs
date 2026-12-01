//! The host arm: real crypto for host tests and host callers, where there are no ZisK
//! accelerators. Built on the host-only crates in `Cargo.toml`; BLAKE2F and MODEXP are written
//! from the spec's code because none of those crates provides them.

use alloc::vec::Vec;

use ark_bn254::{Bn254, Fq, Fq2, G1Affine, G2Affine};
use ark_ec::pairing::Pairing;
use ark_ec::{AffineRepr, CurveGroup};
use ark_ff::{BigInt, One, PrimeField};
use k256::ecdsa::{RecoveryId, Signature as K256Signature, VerifyingKey as K256VerifyingKey};
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};
use tiny_keccak::{Hasher, Keccak};

use crate::{Address, B256, BN254_PAIR_LEN, Crypto, KeccakState, MODEXP_MAX_LEN};

pub mod bigint;
pub(crate) mod blake2f;
mod bls12_381;

#[derive(Clone, Copy, Debug, Default)]
pub struct HostCrypto;

/// A 32-byte big-endian value as little-endian limbs.
fn be_limbs(bytes: &[u8; 32]) -> [u64; 4] {
    let mut limbs = [0u64; 4];
    for (limb, word) in limbs.iter_mut().rev().zip(bytes.as_chunks::<8>().0) {
        *limb = u64::from_be_bytes(*word);
    }
    limbs
}

/// A base-field element, or `None` at or above p: the spec rejects such a coordinate and never
/// reduces it (`alt_bn128.py:bytes_to_g1`).
fn bn254_fq(bytes: &[u8]) -> Option<Fq> {
    Fq::from_bigint(BigInt(be_limbs(bytes.try_into().ok()?)))
}

/// `alt_bn128.py:bytes_to_g1`: all-zero bytes are infinity, any other point must be on the
/// curve (whose points all lie in the group, the cofactor being 1).
fn bn254_g1(bytes: &[u8]) -> Option<G1Affine> {
    let (x, y) = bytes.split_at_checked(32)?;
    let (x, y) = (bn254_fq(x)?, bn254_fq(y)?);
    if bytes.iter().all(|byte| *byte == 0) {
        return Some(G1Affine::identity());
    }
    let point = G1Affine::new_unchecked(x, y);
    point.is_on_curve().then_some(point)
}

/// `alt_bn128.py:bytes_to_g2` with the pairing's subgroup check: coordinates come imaginary
/// part first, all-zero bytes are infinity, any other point must be on the twist and in the
/// order-r subgroup.
fn bn254_g2(bytes: &[u8]) -> Option<G2Affine> {
    let (x_imaginary, rest) = bytes.split_at_checked(32)?;
    let (x_real, rest) = rest.split_at_checked(32)?;
    let (y_imaginary, y_real) = rest.split_at_checked(32)?;
    let x = Fq2::new(bn254_fq(x_real)?, bn254_fq(x_imaginary)?);
    let y = Fq2::new(bn254_fq(y_real)?, bn254_fq(y_imaginary)?);
    if bytes.iter().all(|byte| *byte == 0) {
        return Some(G2Affine::identity());
    }
    let point = G2Affine::new_unchecked(x, y);
    (point.is_on_curve() && point.is_in_correct_subgroup_assuming_on_curve()).then_some(point)
}

/// `x ‖ y` big-endian; infinity is all zeros, as py_ecc's `normalize` gives `(0, 0)` for it.
fn bn254_g1_bytes(point: &G1Affine) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    if let Some((x, y)) = point.xy() {
        for (out, coordinate) in bytes.as_chunks_mut::<32>().0.iter_mut().zip([x, y]) {
            let limbs = coordinate.into_bigint().0;
            for (chunk, limb) in out
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(limbs.iter().rev())
            {
                *chunk = limb.to_be_bytes();
            }
        }
    }
    bytes
}

impl Crypto for HostCrypto {
    fn keccak256(&self, data: &[u8]) -> B256 {
        let mut hash = B256::ZERO;
        let mut keccak = Keccak::v256();
        keccak.update(data);
        keccak.finalize(&mut hash.0);
        hash
    }

    fn keccak256_parts(&self, parts: &[&[u8]]) -> B256 {
        let mut hash = B256::ZERO;
        let mut keccak = Keccak::v256();
        for part in parts {
            keccak.update(part);
        }
        keccak.finalize(&mut hash.0);
        hash
    }

    /// The sponge of `parts` over `tiny_keccak`'s keccak-f, so host runs keep and resume as the
    /// ZisK arm does.
    fn keccak256_keeping(&self, data: &[u8], kept: &mut [KeccakState]) -> (B256, usize) {
        crate::parts::keccak256_keeping(data, kept, tiny_keccak::keccakf)
    }

    fn keccak256_resumed(&self, data: &[u8], original: &[u8], kept: &[KeccakState]) -> B256 {
        crate::parts::keccak256_resumed(data, original, kept, tiny_keccak::keccakf)
    }

    fn keccak256_resumed_after(
        &self,
        original: &[u8],
        blocks: usize,
        rest: &[u8],
        kept: &[KeccakState],
    ) -> B256 {
        match crate::parts::state_after(original, blocks, kept) {
            Some(state) => crate::parts::keccak256_resumed_from(state, rest, tiny_keccak::keccakf),
            None => {
                let prefix = original
                    .get(..blocks.saturating_mul(crate::parts::KECCAK_RATE))
                    .unwrap_or(original);
                self.keccak256_parts(&[prefix, rest])
            }
        }
    }

    fn sha256(&self, data: &[u8]) -> B256 {
        let mut hash = B256::ZERO;
        for (out, byte) in hash.0.iter_mut().zip(Sha256::digest(data).iter()) {
            *out = *byte;
        }
        hash
    }

    fn sha256_parts(&self, parts: &[&[u8]]) -> B256 {
        let mut sha = Sha256::new();
        for part in parts {
            sha.update(part);
        }
        let mut hash = B256::ZERO;
        for (out, byte) in hash.0.iter_mut().zip(sha.finalize().iter()) {
            *out = *byte;
        }
        hash
    }

    fn ripemd160(&self, data: &[u8]) -> [u8; 20] {
        let mut hash = [0u8; 20];
        for (out, byte) in hash.iter_mut().zip(Ripemd160::digest(data).iter()) {
            *out = *byte;
        }
        hash
    }

    fn secp256k1_recover(&self, msg: &B256, sig: &[u8; 64], recovery_id: u8) -> Option<Address> {
        if recovery_id > 1 {
            return None;
        }
        // Rejects r or s outside [1, n); a high s stays as it is.
        let signature = K256Signature::from_slice(sig).ok()?;
        let key = K256VerifyingKey::recover_from_prehash(
            &msg.0,
            &signature,
            RecoveryId::new(recovery_id == 1, false),
        )
        .ok()?;
        let encoded = key.to_sec1_point(false);
        let public_key = encoded.as_bytes().get(1..65)?;
        Address::from_slice(self.keccak256(public_key).0.get(12..)?)
    }

    fn secp256r1_verify(&self, msg: &B256, sig: &[u8; 64], public_key: &[u8; 64]) -> bool {
        let mut encoded = [0u8; 65];
        encoded[0] = 0x04;
        encoded[1..].copy_from_slice(public_key);
        // from_sec1_bytes rejects coordinates at or above p, points off the curve and the
        // identity; from_slice rejects r or s outside [1, n).
        let (Ok(key), Ok(signature)) = (
            P256VerifyingKey::from_sec1_bytes(&encoded),
            P256Signature::from_slice(sig),
        ) else {
            return false;
        };
        key.verify_prehash(&msg.0, &signature).is_ok()
    }

    fn modexp(&self, base: &[u8], exponent: &[u8], modulus: &[u8], out: &mut [u8]) -> bool {
        if base.len() > MODEXP_MAX_LEN
            || exponent.len() > MODEXP_MAX_LEN
            || modulus.len() > MODEXP_MAX_LEN
            || out.len() != modulus.len()
        {
            return false;
        }
        let result = bigint::modexp(base, exponent, modulus);
        if result.len() != out.len() {
            return false;
        }
        out.copy_from_slice(&result);
        true
    }

    fn bn254_g1_add(&self, p1: &[u8; 64], p2: &[u8; 64]) -> Option<[u8; 64]> {
        let sum = bn254_g1(p1)?.into_group() + bn254_g1(p2)?;
        Some(bn254_g1_bytes(&sum.into_affine()))
    }

    fn bn254_g1_mul(&self, point: &[u8; 64], scalar: &[u8; 32]) -> Option<[u8; 64]> {
        // The whole 256-bit scalar, unreduced, as `alt_bn128_mul` multiplies by it.
        let product = bn254_g1(point)?.mul_bigint(be_limbs(scalar));
        Some(bn254_g1_bytes(&product.into_affine()))
    }

    fn bn254_pairing_check(&self, pairs: &[u8]) -> Option<bool> {
        if !pairs.len().is_multiple_of(BN254_PAIR_LEN) {
            return None;
        }
        let mut g1_points = Vec::new();
        let mut g2_points = Vec::new();
        for pair in pairs.as_chunks::<BN254_PAIR_LEN>().0 {
            let (g1, g2) = pair.split_at(64);
            // Both points of every pair are checked before a pair with infinity is skipped,
            // as `alt_bn128_pairing_check` decodes and subgroup-checks each pair first.
            let (p, q) = (bn254_g1(g1)?, bn254_g2(g2)?);
            if !p.is_zero() && !q.is_zero() {
                g1_points.push(p);
                g2_points.push(q);
            }
        }
        if g1_points.is_empty() {
            return Some(true);
        }
        Some(Bn254::multi_pairing(g1_points, g2_points).0.is_one())
    }

    fn blake2f(&self, rounds: u32, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], last: bool) {
        blake2f::compress(rounds, h, m, t, last);
    }

    fn kzg_point_evaluation(
        &self,
        commitment: &[u8; 48],
        z: &[u8; 32],
        y: &[u8; 32],
        proof: &[u8; 48],
    ) -> bool {
        let settings = c_kzg::ethereum_kzg_settings(0);
        settings
            .verify_kzg_proof(
                &c_kzg::Bytes48::new(*commitment),
                &c_kzg::Bytes32::new(*z),
                &c_kzg::Bytes32::new(*y),
                &c_kzg::Bytes48::new(*proof),
            )
            .unwrap_or(false)
    }

    fn bls12_g1_add(&self, p1: &[u8; 128], p2: &[u8; 128]) -> Option<[u8; 128]> {
        bls12_381::g1_add(p1, p2)
    }

    fn bls12_g1_msm(&self, pairs: &[u8]) -> Option<[u8; 128]> {
        bls12_381::g1_msm(pairs)
    }

    fn bls12_g2_add(&self, p1: &[u8; 256], p2: &[u8; 256]) -> Option<[u8; 256]> {
        bls12_381::g2_add(p1, p2)
    }

    fn bls12_g2_msm(&self, pairs: &[u8]) -> Option<[u8; 256]> {
        bls12_381::g2_msm(pairs)
    }

    fn bls12_pairing_check(&self, pairs: &[u8]) -> Option<bool> {
        bls12_381::pairing_check(pairs)
    }

    fn bls12_map_fp_to_g1(&self, fp: &[u8; 64]) -> Option<[u8; 128]> {
        bls12_381::map_fp_to_g1(fp)
    }

    fn bls12_map_fp2_to_g2(&self, fp2: &[u8; 128]) -> Option<[u8; 256]> {
        bls12_381::map_fp2_to_g2(fp2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ark_ec::short_weierstrass::SWCurveConfig;
    use ark_ff::Field;
    use primitives::{U256, hex};

    fn bytes<const N: usize>(text: &str) -> [u8; N] {
        hex::decode(text).unwrap().try_into().unwrap()
    }

    const P: &str = "30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47";
    const R: &str = "30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001";
    const G1: &str = "0000000000000000000000000000000000000000000000000000000000000001\
                      0000000000000000000000000000000000000000000000000000000000000002";
    /// py_ecc's `G2`, imaginary parts first as the precompile encodes it.
    const G2: &str = "198e9393920d483a7260bfb731fb5d25f1aa493335a9e71297e485b7aef312c2\
                      1800deef121f1e76426a00665e5c4479674322d4f75edadd46debd5cd992f6ed\
                      090689d0585ff075ec9e99ad690c3395bc4b313370b38ef355acdadcd122975b\
                      12c85ea5db8c6deb4aab71808dcb408fe3d1e7690c43d37b4ce6cc0166fa7daa";

    #[test]
    fn bn254_generator_doubles_to_the_known_point() {
        let sum = HostCrypto.bn254_g1_add(&bytes(G1), &bytes(G1)).unwrap();
        assert_eq!(
            hex::encode(&sum),
            "030644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd3\
             15ed738c0e0a7c92e7845f96b2ae9c0a68a6a449e3538fc7ff3ebf7a5a18a2c4"
        );
        let mut two = [0u8; 32];
        two[31] = 2;
        assert_eq!(HostCrypto.bn254_g1_mul(&bytes(G1), &two), Some(sum));
    }

    #[test]
    fn bn254_group_order_multiple_is_infinity() {
        assert_eq!(
            HostCrypto.bn254_g1_mul(&bytes(G1), &bytes(R)),
            Some([0; 64])
        );
        assert_eq!(HostCrypto.bn254_g1_add(&[0; 64], &[0; 64]), Some([0; 64]));
    }

    #[test]
    fn bn254_coordinates_at_p_are_rejected_not_reduced() {
        // (p, 2) would reduce to (0, 2), which is not on the curve either; (p + 1, 2) would
        // reduce to the generator, so only a missing range check accepts it.
        let p_plus_one = U256::from_be_bytes(&bytes(P)).wrapping_add(U256::ONE);
        let mut reduces_to_generator = bytes::<64>(G1);
        reduces_to_generator[..32].copy_from_slice(&p_plus_one.to_be_bytes());
        assert_eq!(
            HostCrypto.bn254_g1_add(&reduces_to_generator, &[0; 64]),
            None
        );
        let mut off_curve = bytes::<64>(G1);
        off_curve[63] = 3;
        assert_eq!(HostCrypto.bn254_g1_add(&off_curve, &bytes(G1)), None);
    }

    #[test]
    fn bn254_pairing_of_a_point_and_its_negation_is_one() {
        let r_minus_one = U256::from_be_bytes(&bytes(R)).wrapping_sub(U256::ONE);
        let neg_g1 = HostCrypto
            .bn254_g1_mul(&bytes(G1), &r_minus_one.to_be_bytes())
            .unwrap();
        let mut input = Vec::new();
        input.extend_from_slice(&bytes::<64>(G1));
        input.extend_from_slice(&bytes::<128>(G2));
        input.extend_from_slice(&neg_g1);
        input.extend_from_slice(&bytes::<128>(G2));
        assert_eq!(HostCrypto.bn254_pairing_check(&input), Some(true));
        assert_eq!(HostCrypto.bn254_pairing_check(&input[..192]), Some(false));
        assert_eq!(HostCrypto.bn254_pairing_check(&[]), Some(true));
        assert_eq!(HostCrypto.bn254_pairing_check(&input[..191]), None);
    }

    #[test]
    fn bn254_twist_point_outside_the_subgroup_fails_even_paired_with_infinity() {
        // A point on the twist but not of order r, found by trying x = 1, 2, ...
        let (x, y) = (1u64..)
            .find_map(|i| {
                let x = Fq2::from(i);
                let y = (x * x * x + ark_bn254::g2::Config::COEFF_B).sqrt()?;
                let point = G2Affine::new_unchecked(x, y);
                (!point.is_in_correct_subgroup_assuming_on_curve()).then_some((x, y))
            })
            .unwrap();
        let mut input = alloc::vec![0u8; 64];
        for coordinate in [x.c1, x.c0, y.c1, y.c0] {
            for limb in coordinate.into_bigint().0.iter().rev() {
                input.extend_from_slice(&limb.to_be_bytes());
            }
        }
        // The G1 point is infinity, so the pair would be skipped; the spec checks first.
        assert_eq!(HostCrypto.bn254_pairing_check(&input), None);
    }
}
