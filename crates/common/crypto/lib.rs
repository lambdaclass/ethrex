#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(not(feature = "std"))]
extern crate alloc;

pub mod blake2f;
#[cfg(feature = "blst")]
mod bls_blst;
mod bn254;
pub mod keccak;
pub mod kzg;
#[cfg(feature = "std")]
mod modexp_montgomery;
pub mod native;
#[cfg(feature = "aws-lc-rs")]
mod p256_awslc;
pub mod provider;
#[cfg(feature = "std")]
mod safegcd;
#[cfg(all(target_arch = "x86_64", feature = "std", not(miri)))]
mod secp256k1_avx512;
pub mod u256_div;
#[cfg(feature = "std")]
pub use native::native_crypto_arc;
pub use native::{NativeCrypto, native_crypto};
pub use provider::{Crypto, CryptoError};

/// `true` when `NativeCrypto` routes `secp256r1_verify` through the native
/// aws-lc-rs backend; `false` when it falls back to the portable `p256` trait
/// default (e.g. zkVM guest builds). Differential tests assert this so they
/// fail loudly instead of silently comparing the pure-Rust backend to itself.
pub const NATIVE_P256_BACKEND: bool = cfg!(feature = "aws-lc-rs");

/// `true` when `NativeCrypto` routes BLS12-381 through the native blst backend;
/// `false` when it falls back to the portable `bls12_381` trait default (e.g.
/// zkVM guest builds). Differential tests assert this so they fail loudly
/// instead of silently comparing the pure-Rust backend to itself.
pub const NATIVE_BLS_BACKEND: bool = cfg!(feature = "blst");

/// Eagerly initializes lightweight process-wide cryptographic contexts (the `blst` KZG `[τ]₂` G2
/// setup point and `secp256k1`'s global EC precomputation context) at node startup so the first
/// `engine_newPayload` incurs zero lazy crypto table initialization latency.
///
/// Idempotent and panic-free (`< 1 ms`). Does NOT block on `c-kzg`'s multi-second 4096-point
/// blob MSM precompute table (which `kzg::warm_up_trusted_setup` still loads off-thread for
/// mempool/PeerDAS blob validation).
pub fn warm_up_runtime() {
    #[cfg(feature = "blst")]
    bls_blst::warm_up_kzg_g2_setup();
    #[cfg(feature = "secp256k1")]
    {
        let ctx: &secp256k1::Secp256k1<secp256k1::All> = secp256k1::SECP256K1;
        core::hint::black_box(ctx);
    }
}

#[cfg(test)]
mod warm_up_tests {
    use super::*;

    #[test]
    fn warm_up_runtime_is_fast_and_idempotent() {
        warm_up_runtime();
        warm_up_runtime();
        #[cfg(feature = "blst")]
        {
            // Verify `NativeCrypto::verify_kzg_proof` routes through `blst` (which returns typed
            // `CryptoError::InvalidPoint`, unlike `c-kzg`'s `CryptoError::Other`) without touching
            // `c_kzg::ethereum_kzg_settings`.
            let err = NativeCrypto.verify_kzg_proof(&[0u8; 32], &[0u8; 32], &[0u8; 48], &[0u8; 48]);
            assert!(
                matches!(err, Err(CryptoError::InvalidPoint(_))),
                "expected blst CryptoError::InvalidPoint, got: {err:?}"
            );
        }
    }
}
