use crate::provider::{Crypto, CryptoError};

/// Native crypto implementation using system libraries.
///
/// Most method bodies live as defaults on the [`Crypto`] trait itself. The
/// P-256 (secp256r1) verify is overridden here to use the assembly-optimized
/// `aws-lc-rs` backend when the `aws-lc-rs` feature is enabled, since the
/// portable `p256` default does two constant-time scalar muls with no
/// Shamir/basepoint optimization and is a P256VERIFY hot-path outlier. On the
/// host the BLS12-381 (EIP-2537) defaults likewise route through the
/// assembly-optimized `blst` backend (the `blst` feature, default-on); zkVM
/// guest builds compile both backends out and use their own `Crypto` providers
/// instead of this type. BN254 ECADD/ECMUL use the dedicated G1 code in
/// [`crate::bn254`], which avoids the generic decoding, inversion and scalar
/// multiplication paths of the trait defaults. This
/// struct exists so callers outside zkVM contexts have a concrete type to
/// instantiate.
#[derive(Debug)]
pub struct NativeCrypto;

/// Shared implementation of [`Crypto`] for both the public unit struct [`NativeCrypto`] and the
/// private singleton backing [`native_crypto`] / [`native_crypto_arc`], keeping them guaranteed
/// identical.
macro_rules! impl_native_crypto {
    ($ty:ty) => {
        impl Crypto for $ty {
            fn supports_keccak256_batch(&self) -> bool {
                cfg!(all(target_arch = "x86_64", feature = "std"))
            }

            fn keccak256_batch(&self, inputs: &[&[u8]], outputs: &mut [[u8; 32]]) {
                crate::keccak::keccak_hash_batch(inputs, outputs);
            }

            #[cfg(feature = "aws-lc-rs")]
            fn secp256r1_verify(&self, msg: &[u8; 32], sig: &[u8; 64], pk: &[u8; 64]) -> bool {
                crate::p256_awslc::secp256r1_verify(msg, sig, pk)
            }

            fn bn254_g1_add(&self, p1: &[u8], p2: &[u8]) -> Result<[u8; 64], CryptoError> {
                crate::bn254::g1_add(p1, p2)
            }

            fn bn254_g1_mul(&self, point: &[u8], scalar: &[u8]) -> Result<[u8; 64], CryptoError> {
                crate::bn254::g1_mul(point, scalar)
            }

            fn bn254_pairing_check(&self, pairs: &[(&[u8], &[u8])]) -> Result<bool, CryptoError> {
                crate::bn254::pairing_check(pairs)
            }

            /// Odd moduli of up to 128 bytes take the fixed-width Montgomery path;
            /// everything else uses the arbitrary-precision default.
            #[cfg(feature = "std")]
            fn modexp(
                &self,
                base: &[u8],
                exp: &[u8],
                modulus: &[u8],
            ) -> Result<Vec<u8>, crate::provider::CryptoError> {
                match crate::modexp_montgomery::modexp(base, exp, modulus) {
                    Some(result) => Ok(result),
                    None => crate::provider::modexp_arbitrary_precision(base, exp, modulus),
                }
            }
        }
    };
}

impl_native_crypto!(NativeCrypto);

/// Private non-zero-sized handle identical to [`NativeCrypto`] used to back the process-wide
/// [`native_crypto`] and [`native_crypto_arc`] singletons.
///
/// Using a private non-ZST placed strictly inside an interior-mutable allocation guarantees a
/// unique address that cannot alias any external object, ZST, or one-past-the-end pointer and
/// cannot be folded by linker ICF.
struct NativeCryptoHandle(#[allow(dead_code)] u8);

impl core::fmt::Debug for NativeCryptoHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&NativeCrypto, f)
    }
}

impl_native_crypto!(NativeCryptoHandle);

#[repr(C)]
struct NativeCryptoBox {
    /// Leading `AtomicU8` guarantees:
    /// 1. `inner` sits at offset >= 1 (never one-past-the-end of a preceding object).
    /// 2. Interior mutability prevents LLVM/linker ICF from merging this static with any
    ///    other constant in `.rodata`.
    _guard_before: core::sync::atomic::AtomicU8,
    inner: NativeCryptoHandle,
    _guard_after: u8,
}

const _: () = {
    assert!(core::mem::size_of::<NativeCryptoHandle>() > 0);
    assert!(core::mem::offset_of!(NativeCryptoBox, inner) > 0);
};

static NATIVE_CRYPTO_BOX: NativeCryptoBox = NativeCryptoBox {
    _guard_before: core::sync::atomic::AtomicU8::new(0),
    inner: NativeCryptoHandle(0),
    _guard_after: 0,
};

#[cfg(feature = "std")]
static NATIVE_CRYPTO_ARC: std::sync::OnceLock<std::sync::Arc<dyn Crypto>> =
    std::sync::OnceLock::new();

/// Returns a `'static` reference to the process-wide native [`Crypto`] singleton.
///
/// Recognized by `dyn Crypto::is_native_keccak256` in O(1) with zero user callbacks and without
/// requiring `Crypto: 'static`.
#[inline]
pub fn native_crypto() -> &'static dyn Crypto {
    &NATIVE_CRYPTO_BOX.inner
}

/// Returns a cloned [`std::sync::Arc<dyn Crypto>`] pointing to the process-wide native [`Crypto`]
/// singleton, recognized by `dyn Crypto::is_native_keccak256`.
///
/// Because `ArcInner<T>` stores its atomic reference counts before `data: T` and
/// `NativeCryptoHandle` is non-zero-sized, the inner data pointer is strictly interior to a
/// permanently live heap allocation and cannot alias any other object or one-past-the-end pointer.
#[cfg(feature = "std")]
#[inline]
pub fn native_crypto_arc() -> std::sync::Arc<dyn Crypto> {
    NATIVE_CRYPTO_ARC
        .get_or_init(|| std::sync::Arc::new(NativeCryptoHandle(0)))
        .clone()
}

/// Returns `true` iff `crypto`'s data pointer matches one of the process-wide native singletons
/// returned by [`native_crypto`] or [`native_crypto_arc`].
#[inline]
pub(crate) fn is_native_crypto_ref(crypto: &dyn Crypto) -> bool {
    let data = core::ptr::from_ref(crypto).cast::<()>();
    if core::ptr::addr_eq(
        data,
        core::ptr::from_ref(&NATIVE_CRYPTO_BOX.inner).cast::<()>(),
    ) {
        return true;
    }
    #[cfg(feature = "std")]
    if let Some(arc) = NATIVE_CRYPTO_ARC.get()
        && core::ptr::addr_eq(data, core::ptr::from_ref(arc.as_ref()).cast::<()>())
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_singletons_identify_only_themselves_and_allow_borrowed_providers() {
        assert!(native_crypto().is_native_keccak256());
        #[cfg(feature = "std")]
        assert!(native_crypto_arc().as_ref().is_native_keccak256());

        // The unit-struct ZST `&NativeCrypto` is intentionally not matched by address so no
        // external ZST can ever collide with it.
        let zst: &dyn Crypto = &NativeCrypto;
        assert!(!zst.is_native_keccak256());

        // Non-`'static` borrowed provider must compile and implement `Crypto`.
        #[derive(Debug)]
        struct BorrowedCrypto<'a>(&'a u8);
        impl Crypto for BorrowedCrypto<'_> {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                let mut h = crate::keccak::keccak_hash(input);
                h[0] ^= *self.0;
                h
            }
        }
        let local_xor = 0x5Au8;
        let borrowed = BorrowedCrypto(&local_xor);
        let borrowed_dyn: &dyn Crypto = &borrowed;
        assert!(!borrowed_dyn.is_native_keccak256());

        // Wrapping the singleton cannot forge native identity.
        #[derive(Debug)]
        struct Wrapper(&'static dyn Crypto);
        impl Crypto for Wrapper {}
        let wrap = Wrapper(native_crypto());
        let wrap_dyn: &dyn Crypto = &wrap;
        assert!(!wrap_dyn.is_native_keccak256());

        #[cfg(feature = "std")]
        {
            assert_eq!(
                format!("{:?}", native_crypto()),
                format!("{NativeCrypto:?}")
            );
            assert_eq!(
                format!("{:?}", native_crypto_arc().as_ref()),
                format!("{NativeCrypto:?}")
            );
        }
    }
}
