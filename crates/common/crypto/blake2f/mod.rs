#[cfg(all(feature = "std", target_arch = "aarch64"))]
mod aarch64;
mod portable;
// An ELF file whose functions follow the System V ABI, so only Linux gets it. Miri cannot execute
// assembly.
#[cfg(all(
    feature = "std",
    target_arch = "x86_64",
    target_os = "linux",
    not(miri)
))]
mod x86_64;

#[cfg(feature = "std")]
use std::sync::LazyLock;

#[cfg(feature = "std")]
type Blake2Func = fn(usize, &mut [u64; 8], &[u64; 16], &[u64; 2], bool);

#[cfg(feature = "std")]
static BLAKE2_FUNC: LazyLock<Blake2Func> = LazyLock::new(|| {
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("neon")
        && std::arch::is_aarch64_feature_detected!("sha3")
    {
        return self::aarch64::blake2b_f;
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux", not(miri)))]
    if std::arch::is_x86_feature_detected!("avx2") {
        return self::x86_64::blake2b_f;
    }

    self::portable::blake2b_f
});

#[cfg(feature = "std")]
pub fn blake2b_f(rounds: usize, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], f: bool) {
    BLAKE2_FUNC(rounds, h, m, t, f)
}

#[cfg(not(feature = "std"))]
pub fn blake2b_f(rounds: usize, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], f: bool) {
    self::portable::blake2b_f(rounds, h, m, t, f)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    /// The implementation picked for this CPU gives what the portable one, all other targets
    /// use, does.
    #[test]
    fn dispatched_matches_portable() {
        let mut word = 0u64;
        let mut next = || {
            word = word
                .wrapping_mul(0x5851_f42d_4c95_7f2d)
                .wrapping_add(0x1405_7b7e_f767_814f);
            word ^ (word >> 29)
        };
        for rounds in 0..=32 {
            for last in [false, true] {
                let state: [u64; 8] = std::array::from_fn(|_| next());
                let message: [u64; 16] = std::array::from_fn(|_| next());
                let offset = [next(), next()];
                let (mut dispatched, mut portable) = (state, state);
                blake2b_f(rounds, &mut dispatched, &message, &offset, last);
                portable::blake2b_f(rounds, &mut portable, &message, &offset, last);
                assert_eq!(dispatched, portable, "rounds {rounds}, last {last}");
            }
        }
    }
}
