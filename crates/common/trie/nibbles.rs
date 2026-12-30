#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};
use core::{cmp, mem};

use ethrex_rlp::{
    decode::RLPDecode,
    encode::RLPEncode,
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};

// ── SIMD nibble expansion ────────────────────────────────────────────────────
//
// The hot path during block execution converts 32-byte keccak keys to 64
// nibbles on every trie lookup / insert.  We replace the original flat_map
// iterator chain with a SIMD kernel that processes 16 or 32 bytes per cycle.

/// Expands each byte in `bytes` into two nibbles (high nibble first),
/// writing `bytes.len() * 2` bytes to the uninitialized `output` pointer.
///
/// # Safety
/// `output` must be valid for writes of at least `bytes.len() * 2` bytes.
#[inline]
#[allow(unsafe_code)]
unsafe fn expand_bytes_to_nibbles(bytes: &[u8], output: *mut u8) {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: caller guarantees output is writable for bytes.len() * 2 bytes.
        unsafe { expand_bytes_to_nibbles_x86_64(bytes, output) };
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: caller guarantees output is writable for bytes.len() * 2 bytes.
        unsafe { expand_bytes_to_nibbles_aarch64(bytes, output) };
        return;
    }
    // Portable scalar fallback for other architectures.
    #[allow(unreachable_code)]
    // SAFETY: caller guarantees output is writable for bytes.len() * 2 bytes.
    unsafe {
        expand_bytes_to_nibbles_scalar(bytes, output)
    };
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
unsafe fn expand_bytes_to_nibbles_x86_64(bytes: &[u8], output: *mut u8) {
    use core::arch::x86_64::*;

    let n = bytes.len();
    let mut i = 0usize;

    // --- AVX2 path: 32 bytes → 64 nibbles per iteration ---
    // Enabled only when the compiler has +avx2 in target-feature
    // (set via .cargo/config.toml for the production x86_64-linux target).
    #[cfg(target_feature = "avx2")]
    // SAFETY: AVX2 is enabled at compile time via .cargo/config.toml target-feature.
    unsafe {
        let mask256 = _mm256_set1_epi8(0x0F_u8 as i8);
        while i + 32 <= n {
            // Load 32 input bytes.
            let v = _mm256_loadu_si256(bytes.as_ptr().add(i).cast::<__m256i>());
            // Extract high nibbles: shift each 16-bit word right by 4, then mask.
            let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), mask256);
            // Extract low nibbles.
            let lo = _mm256_and_si256(v, mask256);
            // Interleave hi/lo within each 128-bit lane.
            // _mm256_unpacklo_epi8 → [hi0,lo0,hi1,lo1,…,hi7,lo7 | hi16,lo16,…,hi23,lo23]
            // _mm256_unpackhi_epi8 → [hi8,lo8,…,hi15,lo15       | hi24,lo24,…,hi31,lo31]
            let unpack_lo = _mm256_unpacklo_epi8(hi, lo);
            let unpack_hi = _mm256_unpackhi_epi8(hi, lo);
            // Cross-lane permute to restore sequential byte order:
            //   out_lo = [lane0(unpack_lo), lane0(unpack_hi)] = bytes  0-15 nibbles
            //   out_hi = [lane1(unpack_lo), lane1(unpack_hi)] = bytes 16-31 nibbles
            let out_lo = _mm256_permute2x128_si256::<0x20>(unpack_lo, unpack_hi);
            let out_hi = _mm256_permute2x128_si256::<0x31>(unpack_lo, unpack_hi);
            _mm256_storeu_si256(output.add(i * 2).cast::<__m256i>(), out_lo);
            _mm256_storeu_si256(output.add(i * 2 + 32).cast::<__m256i>(), out_hi);
            i += 32;
        }
    }

    // --- SSE2 path: 16 bytes → 32 nibbles per iteration ---
    // SSE2 is part of the x86_64 baseline; no runtime check needed.
    // SAFETY: SSE2 is always available on x86_64; pointer arithmetic stays within bounds.
    unsafe {
        let mask128 = _mm_set1_epi8(0x0F_u8 as i8);
        while i + 16 <= n {
            let v = _mm_loadu_si128(bytes.as_ptr().add(i).cast::<__m128i>());
            let hi = _mm_and_si128(_mm_srli_epi16(v, 4), mask128);
            let lo = _mm_and_si128(v, mask128);
            let lo16 = _mm_unpacklo_epi8(hi, lo);
            let hi16 = _mm_unpackhi_epi8(hi, lo);
            _mm_storeu_si128(output.add(i * 2).cast::<__m128i>(), lo16);
            _mm_storeu_si128(output.add(i * 2 + 16).cast::<__m128i>(), hi16);
            i += 16;
        }

        // Scalar tail for remaining bytes (0-15).
        while i < n {
            let b = bytes[i];
            *output.add(i * 2) = b >> 4;
            *output.add(i * 2 + 1) = b & 0x0F;
            i += 1;
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
#[target_feature(enable = "neon")]
#[allow(unsafe_code)]
#[inline]
unsafe fn expand_bytes_to_nibbles_aarch64(bytes: &[u8], output: *mut u8) {
    use core::arch::aarch64::*;

    let n = bytes.len();
    let mut i = 0usize;

    // NEON is enabled at compile time (see the `cfg` above); no runtime detection.
    // SAFETY: NEON is enabled for this build (the function is only compiled with
    // `target_feature = "neon"`); bounds are maintained by the loop guard.
    unsafe {
        let mask_0f = vdupq_n_u8(0x0F);
        while i + 16 <= n {
            let v = vld1q_u8(bytes.as_ptr().add(i));
            // vshrq_n_u8 shifts each 8-bit lane independently → high nibbles directly.
            let hi = vshrq_n_u8(v, 4);
            let lo = vandq_u8(v, mask_0f);
            // vzip1q_u8 / vzip2q_u8 interleave bytes from two vectors.
            let lo16 = vzip1q_u8(hi, lo); // [hi0,lo0,hi1,lo1,…,hi7,lo7]
            let hi16 = vzip2q_u8(hi, lo); // [hi8,lo8,…,hi15,lo15]
            vst1q_u8(output.add(i * 2), lo16);
            vst1q_u8(output.add(i * 2 + 16), hi16);
            i += 16;
        }

        // Scalar tail.
        while i < n {
            let b = bytes[i];
            *output.add(i * 2) = b >> 4;
            *output.add(i * 2 + 1) = b & 0x0F;
            i += 1;
        }
    }
}

#[allow(unsafe_code)]
#[inline]
#[allow(clippy::arithmetic_side_effects)]
unsafe fn expand_bytes_to_nibbles_scalar(bytes: &[u8], output: *mut u8) {
    // SAFETY: caller guarantees output is valid for bytes.len() * 2 bytes.
    unsafe {
        for (i, &b) in bytes.iter().enumerate() {
            *output.add(i * 2) = b >> 4;
            *output.add(i * 2 + 1) = b & 0x0F;
        }
    }
}

// ── SIMD nibble packing ──────────────────────────────────────────────────────
//
// pack_nibble_pairs combines pairs of nibbles [hi, lo, hi, lo, …] into bytes
// [(hi<<4)|lo, …].  This is the hot path inside encode_compact, called on every
// trie node when computing the Merkle root.
//
// Strategy: use SSSE3 _mm_maddubs_epi16 which does
//   result[i] = a[2i]*16 + a[2i+1]  (treating a as unsigned, b as signed)
// Setting b = [16, 1, 16, 1, …] gives the packed nibble byte for each pair.
// This is enabled when SSSE3 is available (always on x86-64-v3).

/// Packs pairs of nibbles in `nibbles` into bytes, writing to `output`.
/// `nibbles.len()` must be even.
///
/// # Safety
/// `output` must be writable for `nibbles.len() / 2` bytes.
#[inline]
#[allow(unsafe_code)]
unsafe fn pack_nibble_pairs(nibbles: &[u8], output: *mut u8) {
    debug_assert!(nibbles.len().is_multiple_of(2));
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: caller guarantees output is writable for nibbles.len() / 2 bytes.
        unsafe { pack_nibble_pairs_x86_64(nibbles, output) };
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: caller guarantees output is writable for nibbles.len() / 2 bytes.
        unsafe { pack_nibble_pairs_aarch64(nibbles, output) };
        return;
    }
    #[allow(unreachable_code)]
    // SAFETY: caller guarantees output is writable for nibbles.len() / 2 bytes.
    unsafe {
        pack_nibble_pairs_scalar(nibbles, output)
    };
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
unsafe fn pack_nibble_pairs_x86_64(nibbles: &[u8], output: *mut u8) {
    let n = nibbles.len(); // always even
    #[cfg_attr(not(target_feature = "ssse3"), allow(unused_mut))]
    let mut i = 0usize; // index into nibbles (steps of 32)
    let mut o = 0usize; // index into output (steps of 16)

    // SSSE3 path: 32 nibbles → 16 output bytes per iteration.
    // _mm_maddubs_epi16(a, b): result[k] = (a[2k]*b[2k] + a[2k+1]*b[2k+1]) as i16
    // With b=[16,1,16,1,...] and a=[hi,lo,...]: result[k] = hi*16 + lo
    #[cfg(target_feature = "ssse3")]
    // SAFETY: SSSE3 enabled at compile time; pointer arithmetic stays within bounds.
    unsafe {
        use core::arch::x86_64::*;
        // Multiplier: weight = [16, 1] repeated → multiply even nibble by 16, odd by 1
        let weights = _mm_set1_epi16(0x0110_u16 as i16); // bytes: [16, 1, 16, 1, ...]
        while i + 32 <= n {
            // Load 32 nibbles (16 pairs) in two 128-bit chunks.
            let lo_chunk = _mm_loadu_si128(nibbles.as_ptr().add(i).cast::<__m128i>());
            let hi_chunk = _mm_loadu_si128(nibbles.as_ptr().add(i + 16).cast::<__m128i>());
            // maddubs: [hi0*16+lo0, hi1*16+lo1, …, hi7*16+lo7] as 16-bit lanes
            let lo_packed = _mm_maddubs_epi16(lo_chunk, weights);
            let hi_packed = _mm_maddubs_epi16(hi_chunk, weights);
            // packus: saturate to u8 and pack both 8×i16 → 16×u8
            let result = _mm_packus_epi16(lo_packed, hi_packed);
            _mm_storeu_si128(output.add(o).cast::<__m128i>(), result);
            i += 32;
            o += 16;
        }
    }

    // Scalar tail (handles remaining pairs when n is not a multiple of 32,
    // or when SSSE3 is unavailable). The reads are safe slice accesses
    // (`chunks_exact` lets LLVM drop the bounds checks); only the write is raw.
    for pair in nibbles[i..n].as_chunks::<2>().0 {
        // SAFETY: `o` counts the pairs packed so far, so `o < nibbles.len() / 2`, and
        // the caller guarantees `output` is writable for `nibbles.len() / 2` bytes.
        unsafe { *output.add(o) = (pair[0] << 4) | pair[1] };
        o += 1;
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
#[target_feature(enable = "neon")]
#[allow(unsafe_code)]
#[inline]
unsafe fn pack_nibble_pairs_aarch64(nibbles: &[u8], output: *mut u8) {
    use core::arch::aarch64::*;

    let n = nibbles.len();
    let mut i = 0usize;
    let mut o = 0usize;

    // SAFETY: NEON is enabled for this build (see the `cfg` above); bounds are
    // maintained by the loop guard.
    unsafe {
        while i + 32 <= n {
            // Load 32 nibbles interleaved as [hi, lo] pairs.
            let v = vld2q_u8(nibbles.as_ptr().add(i));
            // v.0 = hi nibbles, v.1 = lo nibbles
            // Pack: (hi << 4) | lo
            let packed = vorrq_u8(vshlq_n_u8(v.0, 4), v.1);
            vst1q_u8(output.add(o), packed);
            i += 32;
            o += 16;
        }
    }
    for pair in nibbles[i..].chunks_exact(2) {
        // SAFETY: `o < nibbles.len() / 2` and the caller guarantees `output` is
        // writable for `nibbles.len() / 2` bytes.
        unsafe { *output.add(o) = (pair[0] << 4) | pair[1] };
        o += 1;
    }
}

#[allow(unsafe_code)]
#[inline]
unsafe fn pack_nibble_pairs_scalar(nibbles: &[u8], output: *mut u8) {
    for (o, pair) in nibbles.as_chunks::<2>().0.iter().enumerate() {
        // SAFETY: `o < nibbles.len() / 2` and the caller guarantees `output` is
        // writable for `nibbles.len() / 2` bytes.
        unsafe { *output.add(o) = (pair[0] << 4) | pair[1] };
    }
}
// ─────────────────────────────────────────────────────────────────────────────

// ── SIMD prefix comparison ───────────────────────────────────────────────────
//
// count_common_prefix finds the length of the longest common prefix of two
// byte slices.  The trie uses this on every insert/lookup to navigate branch
// nodes.  Using SIMD we can compare 16 (SSE2) or 32 (AVX2) bytes at once.

#[allow(unsafe_code)]
#[inline]
fn count_common_prefix(a: &[u8], b: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: x86_64 SIMD; bounds are maintained within the function.
        return unsafe { count_common_prefix_x86_64(a, b) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is enabled for this build (see the `cfg` above); bounds are
        // maintained within the function.
        return unsafe { count_common_prefix_aarch64(a, b) };
    }
    #[allow(unreachable_code)]
    count_common_prefix_scalar(a, b)
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
unsafe fn count_common_prefix_x86_64(a: &[u8], b: &[u8]) -> usize {
    use core::arch::x86_64::*;

    let n = a.len().min(b.len());
    let mut i = 0usize;

    #[cfg(target_feature = "avx2")]
    // SAFETY: AVX2 enabled at compile time; pointer arithmetic stays within bounds.
    unsafe {
        while i + 32 <= n {
            let va = _mm256_loadu_si256(a.as_ptr().add(i).cast::<__m256i>());
            let vb = _mm256_loadu_si256(b.as_ptr().add(i).cast::<__m256i>());
            // Compare bytes: equal → 0xFF, else 0x00
            let eq = _mm256_cmpeq_epi8(va, vb);
            // Create a 32-bit mask where bit k = 1 iff byte k was equal.
            let mask = _mm256_movemask_epi8(eq) as u32;
            if mask != 0xFFFF_FFFF {
                // First differing byte is at bit position (trailing ones).
                return i + mask.trailing_ones() as usize;
            }
            i += 32;
        }
    }

    // SSE2 (16-byte chunks). SSE2 is x86_64 baseline.
    // SAFETY: SSE2 always available; bounds maintained by loop guard.
    unsafe {
        while i + 16 <= n {
            let va = _mm_loadu_si128(a.as_ptr().add(i).cast::<__m128i>());
            let vb = _mm_loadu_si128(b.as_ptr().add(i).cast::<__m128i>());
            let eq = _mm_cmpeq_epi8(va, vb);
            let mask = _mm_movemask_epi8(eq) as u16;
            if mask != 0xFFFF {
                return i + mask.trailing_ones() as usize;
            }
            i += 16;
        }
    }

    // Scalar tail.
    i + count_common_prefix_scalar(&a[i..n], &b[i..n])
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
#[target_feature(enable = "neon")]
#[allow(unsafe_code)]
#[inline]
unsafe fn count_common_prefix_aarch64(a: &[u8], b: &[u8]) -> usize {
    use core::arch::aarch64::*;

    let n = a.len().min(b.len());
    let mut i = 0usize;

    // SAFETY: NEON is enabled for this build (see the `cfg` above); pointer arithmetic
    // stays within bounds.
    unsafe {
        while i + 16 <= n {
            let va = vld1q_u8(a.as_ptr().add(i));
            let vb = vld1q_u8(b.as_ptr().add(i));
            // vceqq_u8: equal lanes → 0xFF, else 0x00
            let eq = vceqq_u8(va, vb);
            // vminvq_u8: reduce to minimum; if all 0xFF then all bytes matched.
            if vminvq_u8(eq) == 0xFF {
                i += 16;
                continue;
            }
            // Find first non-matching byte by scanning the 16-byte window.
            let mut eq_arr = [0u8; 16];
            vst1q_u8(eq_arr.as_mut_ptr(), eq);
            for (j, &byte) in eq_arr.iter().enumerate() {
                if byte == 0 {
                    return i + j;
                }
            }
            unreachable!()
        }
    }

    i + count_common_prefix_scalar(&a[i..n], &b[i..n])
}

#[inline]
fn count_common_prefix_scalar(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of nibbles stored inline inside [`Nibbles`] without a heap allocation.
///
/// Sized to `15` so `NibblesData` stays 24 bytes (reusing `Vec<u8>`'s `NonNull` niche),
/// which covers 99.9%+ of internal trie node paths (Mainnet trie depth is ~7-11 nibbles)
/// and `ExtensionNode` prefixes while keeping `size_of::<Nibbles>() == 32` (down from 48 B).
const INLINE_NIBBLES_CAP: usize = 15;

#[derive(Debug, Clone)]
enum NibblesData {
    Inline {
        len: u8,
        bytes: [u8; INLINE_NIBBLES_CAP],
    },
    Heap(Vec<u8>),
}

impl Default for NibblesData {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            len: 0,
            bytes: [0u8; INLINE_NIBBLES_CAP],
        }
    }
}

impl NibblesData {
    #[inline(always)]
    #[allow(clippy::indexing_slicing)]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, bytes } => &bytes[..usize::from(*len).min(INLINE_NIBBLES_CAP)],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    fn from_slice(slice: &[u8]) -> Self {
        if slice.len() <= INLINE_NIBBLES_CAP {
            let mut bytes = [0u8; INLINE_NIBBLES_CAP];
            bytes[..slice.len()].copy_from_slice(slice);
            Self::Inline {
                len: slice.len() as u8,
                bytes,
            }
        } else {
            Self::Heap(slice.to_vec())
        }
    }

    #[inline]
    fn from_vec(v: Vec<u8>) -> Self {
        if v.len() <= INLINE_NIBBLES_CAP {
            Self::from_slice(&v)
        } else {
            Self::Heap(v)
        }
    }

    #[inline]
    #[allow(clippy::indexing_slicing)]
    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Inline { len, bytes } => {
                bytes[..usize::from(len).min(INLINE_NIBBLES_CAP)].to_vec()
            }
            Self::Heap(v) => v,
        }
    }

    #[inline]
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn push(&mut self, nibble: u8) {
        match self {
            Self::Inline { len, bytes } => {
                let n = usize::from(*len).min(INLINE_NIBBLES_CAP);
                if n < INLINE_NIBBLES_CAP {
                    bytes[n] = nibble;
                    *len = (n + 1) as u8;
                } else {
                    let mut v = Vec::with_capacity(INLINE_NIBBLES_CAP + 1);
                    v.extend_from_slice(&bytes[..n]);
                    v.push(nibble);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.push(nibble),
        }
    }

    #[inline]
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn pop(&mut self) -> Option<u8> {
        match self {
            Self::Inline { len, bytes } => {
                let n = usize::from(*len).min(INLINE_NIBBLES_CAP);
                if n == 0 {
                    None
                } else {
                    *len = (n - 1) as u8;
                    Some(bytes[n - 1])
                }
            }
            Self::Heap(v) => v.pop(),
        }
    }

    #[inline]
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn insert_front(&mut self, nibble: u8) {
        match self {
            Self::Inline { len, bytes } => {
                let n = usize::from(*len).min(INLINE_NIBBLES_CAP);
                if n < INLINE_NIBBLES_CAP {
                    bytes.copy_within(0..n, 1);
                    bytes[0] = nibble;
                    *len = (n + 1) as u8;
                } else {
                    let mut v = Vec::with_capacity(INLINE_NIBBLES_CAP + 1);
                    v.push(nibble);
                    v.extend_from_slice(&bytes[..n]);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.insert(0, nibble),
        }
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    fn remove_front(&mut self) -> Option<u8> {
        match self {
            Self::Inline { len, bytes } => {
                let n = usize::from(*len).min(INLINE_NIBBLES_CAP);
                if n == 0 {
                    None
                } else {
                    let first = bytes[0];
                    bytes.copy_within(1..n, 0);
                    *len = (n - 1) as u8;
                    Some(first)
                }
            }
            Self::Heap(v) => (!v.is_empty()).then(|| v.remove(0)),
        }
    }

    #[inline]
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    fn drain_prefix(&mut self, prefix_len: usize) {
        match self {
            Self::Inline { len, bytes } => {
                let n = usize::from(*len).min(INLINE_NIBBLES_CAP);
                let cut = prefix_len.min(n);
                bytes.copy_within(cut..n, 0);
                *len = (n - cut) as u8;
            }
            Self::Heap(v) => {
                v.drain(..prefix_len);
            }
        }
    }

    #[inline]
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn extend_from_slice(&mut self, other: &[u8]) {
        match self {
            Self::Inline { len, bytes } => {
                let n = usize::from(*len).min(INLINE_NIBBLES_CAP);
                if let Some(new_len) = n.checked_add(other.len())
                    && new_len <= INLINE_NIBBLES_CAP
                {
                    bytes[n..new_len].copy_from_slice(other);
                    *len = new_len as u8;
                } else {
                    let mut v = Vec::with_capacity(n + other.len());
                    v.extend_from_slice(&bytes[..n]);
                    v.extend_from_slice(other);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.extend_from_slice(other),
        }
    }

    #[inline]
    fn heap_capacity(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Heap(v) => v.capacity(),
        }
    }
}

/// Heap-allocated prefix history for `Nibbles` instances being stepped through via legacy
/// `next` / `skip_prefix` / `offset` methods. Wrapped in a thin newtype inside
/// `Option<Box<_>>` so the 99.9% of `Nibbles` that never record consumed nibbles stay 8 bytes
/// (`None`) with zero heap allocation, shrinking `Nibbles` from 48 B to 32 B.
#[derive(Debug, Clone, Default)]
struct ConsumedNibbles(Vec<u8>);

/// Struct representing a list of nibbles (half-bytes)
#[derive(Debug, Clone, Default)]
pub struct Nibbles {
    data: NibblesData,
    /// Parts of the path that have already been consumed (used for tracking
    /// current position when visiting nodes). Lazily boxed so the 99.9% case where
    /// nothing has been consumed costs 8 bytes and 0 heap allocations. See `current()`.
    already_consumed: Option<Box<ConsumedNibbles>>,
}

mod rkyv_wire {
    use super::{ConsumedNibbles, Nibbles, NibblesData};
    use alloc::boxed::Box;
    use rkyv::{
        Archive, Deserialize, Place, Serialize,
        rancor::Fallible,
        ser::{Allocator, Writer},
        vec::{ArchivedVec, VecResolver},
        with::ArchiveWith,
    };

    struct LenOnlyAsVec;

    impl ArchiveWith<usize> for LenOnlyAsVec {
        type Archived = ArchivedVec<u8>;
        type Resolver = VecResolver;

        fn resolve_with(len: &usize, resolver: Self::Resolver, out: Place<Self::Archived>) {
            ArchivedVec::resolve_from_len(*len, resolver, out);
        }
    }

    /// Wire-compatible `rkyv` proxy whose derived [`ArchivedNibbles`] matches the historical
    /// two-`Vec<u8>` layout (`16` bytes: `ArchivedVec<u8>` + `ArchivedVec<u8>`).
    ///
    /// Preserves bit-for-bit compatibility with persisted L2 `ProverInputData` rows written
    /// before `Nibbles` adopted its inline/heap in-memory layout.
    #[derive(Archive)]
    #[rkyv(archived = ArchivedNibbles, resolver = NibblesResolver)]
    pub struct NibblesArchiveWire {
        #[rkyv(with = LenOnlyAsVec)]
        data: usize,
        #[rkyv(with = LenOnlyAsVec)]
        already_consumed: usize,
    }

    const _: () = assert!(
        core::mem::size_of::<ArchivedNibbles>()
            == core::mem::size_of::<[rkyv::vec::ArchivedVec<u8>; 2]>()
    );

    impl Archive for Nibbles {
        type Archived = ArchivedNibbles;
        type Resolver = NibblesResolver;

        fn resolve(&self, resolver: Self::Resolver, out: Place<Self::Archived>) {
            let wire = NibblesArchiveWire {
                data: self.len(),
                already_consumed: self.already_consumed_slice().len(),
            };
            wire.resolve(resolver, out);
        }
    }

    impl<S> Serialize<S> for Nibbles
    where
        S: Fallible + Allocator + Writer + ?Sized,
    {
        fn serialize(&self, serializer: &mut S) -> Result<Self::Resolver, S::Error> {
            let data = ArchivedVec::serialize_from_slice(self.as_ref(), serializer)?;
            let already_consumed =
                ArchivedVec::serialize_from_slice(self.already_consumed_slice(), serializer)?;
            Ok(NibblesResolver {
                data,
                already_consumed,
            })
        }
    }

    impl<D> Deserialize<Nibbles, D> for ArchivedNibbles
    where
        D: Fallible + ?Sized,
    {
        fn deserialize(&self, _deserializer: &mut D) -> Result<Nibbles, D::Error> {
            let data = NibblesData::from_slice(self.data.as_slice());
            let already_consumed = if self.already_consumed.is_empty() {
                None
            } else {
                Some(Box::new(ConsumedNibbles(
                    self.already_consumed.as_slice().to_vec(),
                )))
            };
            Ok(Nibbles {
                data,
                already_consumed,
            })
        }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<Nibbles>() == 32);

impl serde::Serialize for Nibbles {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = serializer.serialize_struct("Nibbles", 2)?;
        st.serialize_field("data", self.as_ref())?;
        st.serialize_field("already_consumed", self.already_consumed_slice())?;
        st.end()
    }
}

impl<'de> serde::Deserialize<'de> for Nibbles {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename = "Nibbles")]
        struct NibblesWire {
            data: Vec<u8>,
            already_consumed: Vec<u8>,
        }
        let wire = NibblesWire::deserialize(deserializer)?;
        let data = if wire.data.len() <= INLINE_NIBBLES_CAP {
            NibblesData::from_slice(&wire.data)
        } else {
            NibblesData::Heap(wire.data)
        };
        let already_consumed = if wire.already_consumed.is_empty() {
            None
        } else {
            Some(Box::new(ConsumedNibbles(wire.already_consumed)))
        };
        Ok(Self {
            data,
            already_consumed,
        })
    }
}

// NOTE: custom impls to ignore the `already_consumed` field

impl PartialEq for Nibbles {
    #[inline]
    fn eq(&self, other: &Nibbles) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for Nibbles {}

impl PartialOrd for Nibbles {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Nibbles {
    #[inline]
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.as_ref().cmp(other.as_ref())
    }
}

impl core::hash::Hash for Nibbles {
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state);
    }
}

impl Nibbles {
    #[inline]
    fn already_consumed_slice(&self) -> &[u8] {
        self.already_consumed
            .as_deref()
            .map_or(&[], |c| c.0.as_slice())
    }

    #[inline]
    fn clone_already_consumed(&self) -> Option<Box<ConsumedNibbles>> {
        self.already_consumed
            .as_deref()
            .filter(|c| !c.0.is_empty())
            .map(|c| Box::new(c.clone()))
    }

    /// Create `Nibbles` from hex-encoded nibbles
    pub const fn from_hex(hex: Vec<u8>) -> Self {
        Self {
            data: NibblesData::Heap(hex),
            already_consumed: None,
        }
    }

    /// Create `Nibbles` from a slice of hex-encoded nibbles, storing up to 15 nibbles inline
    /// without heap allocation.
    #[inline]
    pub fn from_slice(hex: &[u8]) -> Self {
        Self {
            data: NibblesData::from_slice(hex),
            already_consumed: None,
        }
    }

    #[inline]
    pub(crate) fn pop(&mut self) -> Option<u8> {
        self.data.pop()
    }

    /// Splits incoming bytes (<= 32 bytes) into nibbles plus leaf flag (16) directly on the stack.
    /// Returns `Some(len)` (<= 65) when `bytes.len() <= 32`, or `None` for longer keys.
    #[allow(unsafe_code)]
    #[inline]
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(crate) fn expand_bytes_into_stack(bytes: &[u8], out: &mut [u8; 65]) -> Option<usize> {
        if bytes.len() > 32 {
            return None;
        }
        let n = bytes.len() * 2;
        // SAFETY: `bytes.len() <= 32` (checked above), so the kernel writes at most 64
        // bytes, and `out` is a 65-byte array.
        unsafe {
            expand_bytes_to_nibbles(bytes, out.as_mut_ptr());
        }
        out[n] = 16;
        Some(n + 1)
    }

    #[inline]
    pub(crate) fn count_common_prefix_slices(a: &[u8], b: &[u8]) -> usize {
        count_common_prefix(a, b)
    }

    /// Splits incoming bytes into nibbles and appends the leaf flag (a 16 nibble at the end)
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::from_raw(bytes, true)
    }

    /// Splits incoming bytes into nibbles and appends the leaf flag (a 16 nibble at the end) if is_leaf is true
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    pub fn from_raw(bytes: &[u8], is_leaf: bool) -> Self {
        let extra = usize::from(is_leaf);
        let total = bytes.len() * 2 + extra;
        if total <= INLINE_NIBBLES_CAP {
            let mut out = [0u8; INLINE_NIBBLES_CAP];
            for (i, &b) in bytes.iter().enumerate() {
                out[i * 2] = b >> 4;
                out[i * 2 + 1] = b & 0x0F;
            }
            if is_leaf {
                out[bytes.len() * 2] = 16;
            }
            return Self {
                data: NibblesData::Inline {
                    len: total as u8,
                    bytes: out,
                },
                already_consumed: None,
            };
        }
        let mut data = Vec::with_capacity(total);

        // SAFETY: we allocated at least `bytes.len() * 2` capacity (plus `extra`),
        // and we set_len to exactly `bytes.len() * 2` after the SIMD kernel fills them.
        #[allow(unsafe_code)]
        unsafe {
            expand_bytes_to_nibbles(bytes, data.as_mut_ptr());
            data.set_len(bytes.len() * 2);
        }

        if is_leaf {
            data.push(16);
        }

        Self {
            data: NibblesData::Heap(data),
            already_consumed: None,
        }
    }

    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        self.data.into_vec()
    }

    /// Returns the amount of nibbles
    #[inline]
    pub fn len(&self) -> usize {
        self.as_ref().len()
    }

    /// Returns true if there are no nibbles
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_ref().is_empty()
    }

    /// Estimated heap bytes currently allocated by `self.data` and `self.already_consumed`,
    /// accounting for power-of-two allocator size classes plus allocator metadata/page overhead.
    #[inline]
    pub fn heap_bytes(&self) -> usize {
        #[inline]
        fn alloc_bound(bytes: usize) -> usize {
            if bytes == 0 {
                0
            } else {
                let overhead = if bytes >= 64 * 1024 { 4096 } else { 32 };
                bytes
                    .max(16)
                    .checked_next_power_of_two()
                    .unwrap_or(usize::MAX)
                    .saturating_add(overhead)
            }
        }
        let consumed_bytes = self.already_consumed.as_deref().map_or(0, |c| {
            alloc_bound(core::mem::size_of::<ConsumedNibbles>())
                .saturating_add(alloc_bound(c.0.capacity()))
        });
        alloc_bound(self.data.heap_capacity()).saturating_add(consumed_bytes)
    }

    /// If `prefix` is a prefix of self, move the offset after
    /// the prefix and return true, otherwise return false.
    #[allow(clippy::indexing_slicing)]
    pub fn skip_prefix(&mut self, prefix: &Nibbles) -> bool {
        let pref = prefix.as_ref();
        let data = self.as_ref();
        if data.len() >= pref.len() && &data[..pref.len()] == pref {
            if !pref.is_empty() {
                self.already_consumed
                    .get_or_insert_with(|| {
                        Box::new(ConsumedNibbles(Vec::with_capacity(pref.len())))
                    })
                    .0
                    .extend_from_slice(pref);
                self.data.drain_prefix(pref.len());
            }
            true
        } else {
            false
        }
    }

    /// Compares self to another, comparing prefixes only in case of unequal lengths.
    #[allow(clippy::indexing_slicing)]
    pub fn compare_prefix(&self, prefix: &Nibbles) -> cmp::Ordering {
        let a = self.as_ref();
        let b = prefix.as_ref();
        if a.len() > b.len() {
            a[..b.len()].cmp(b)
        } else {
            a.cmp(&b[..a.len()])
        }
    }

    /// Compares self to another and returns the shared nibble count (amount of nibbles that are equal, from the start)
    pub fn count_prefix(&self, other: &Nibbles) -> usize {
        count_common_prefix(self.as_ref(), other.as_ref())
    }

    /// Removes and returns the first nibble
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<u8> {
        let first = self.data.remove_front()?;
        self.already_consumed
            .get_or_insert_with(|| Box::new(ConsumedNibbles(Vec::new())))
            .0
            .push(first);
        Some(first)
    }

    /// Removes and returns the first nibble if it is a suitable choice index (aka < 16)
    pub fn next_choice(&mut self) -> Option<usize> {
        self.next().filter(|choice| *choice < 16).map(usize::from)
    }

    /// Returns the nibbles after the given offset
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn offset(&self, offset: usize) -> Nibbles {
        let consumed = self.already_consumed_slice();
        let data = self.as_ref();
        let already_consumed = if consumed.is_empty() && offset == 0 {
            None
        } else {
            let mut next_consumed = Vec::with_capacity(consumed.len() + offset);
            next_consumed.extend_from_slice(consumed);
            next_consumed.extend_from_slice(&data[..offset]);
            Some(Box::new(ConsumedNibbles(next_consumed)))
        };
        Nibbles {
            data: NibblesData::from_slice(&data[offset..]),
            already_consumed,
        }
    }

    /// Returns the nibbles beween the start and end indexes
    #[allow(clippy::indexing_slicing)]
    pub fn slice(&self, start: usize, end: usize) -> Nibbles {
        Nibbles::from_slice(&self.as_ref()[start..end])
    }

    /// Extends the nibbles with another list of nibbles
    pub fn extend(&mut self, other: &Nibbles) {
        self.data.extend_from_slice(other.as_ref());
    }

    /// Return the nibble at the given index, will panic if the index is out of range
    #[inline]
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    pub fn at(&self, i: usize) -> usize {
        self.as_ref()[i] as usize
    }

    /// Inserts a nibble at the start
    pub fn prepend(&mut self, nibble: u8) {
        self.data.insert_front(nibble);
    }

    /// Inserts a nibble at the end
    pub fn append(&mut self, nibble: u8) {
        self.data.push(nibble);
    }

    /// Taken from https://github.com/citahub/cita_trie/blob/master/src/nibbles.rs#L56
    /// Encodes the nibbles in compact form into `out` when it fits (all Ethereum
    /// paths of <= 64 nibbles fit in 33 bytes), returning the populated slice length.
    /// Returns `None` if `out` is too small.
    #[allow(unsafe_code)]
    #[inline]
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn encode_compact_into<'a>(&self, out: &'a mut [u8]) -> Option<&'a [u8]> {
        let is_leaf = self.is_leaf();
        let data = self.as_ref();
        let mut hex = if is_leaf {
            &data[0..data.len() - 1]
        } else {
            data
        };
        let prefix_nibble = if hex.len() % 2 == 1 {
            let v = 0x10 + hex[0];
            hex = &hex[1..];
            v
        } else {
            0x00
        };
        let pair_count = hex.len() / 2;
        let total = 1 + pair_count;
        if out.len() < total {
            return None;
        }
        out[0] = prefix_nibble + if is_leaf { 0x20 } else { 0x00 };
        // SAFETY: `hex.len()` is even and `out.len() >= 1 + hex.len() / 2` (checked
        // above), so `out[1..]` is writable for the `hex.len() / 2` packed bytes.
        unsafe {
            pack_nibble_pairs(hex, out.as_mut_ptr().add(1));
        }
        Some(&out[..total])
    }

    /// Encodes the nibbles in compact form
    #[allow(unsafe_code)]
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn encode_compact(&self) -> Vec<u8> {
        let is_leaf = self.is_leaf();
        let data = self.as_ref();
        let mut hex = if is_leaf {
            &data[0..data.len() - 1]
        } else {
            data
        };
        // node type    path length    |    prefix    hexchar
        // --------------------------------------------------
        // extension    even           |    0000      0x0
        // extension    odd            |    0001      0x1
        // leaf         even           |    0010      0x2
        // leaf         odd            |    0011      0x3
        let prefix_nibble = if hex.len() % 2 == 1 {
            let v = 0x10 + hex[0];
            hex = &hex[1..];
            v
        } else {
            0x00
        };

        let pair_count = hex.len() / 2;
        let mut compact = Vec::with_capacity(1 + pair_count);
        compact.push(prefix_nibble + if is_leaf { 0x20 } else { 0x00 });

        // SIMD-accelerated packing of nibble pairs → bytes.
        // SAFETY: compact has capacity for `pair_count` bytes beyond the one already pushed.
        // pack_nibble_pairs writes exactly `pair_count` bytes starting at offset 1;
        // set_len then exposes those initialized bytes.
        unsafe {
            let out_ptr = compact.as_mut_ptr().add(1);
            pack_nibble_pairs(hex, out_ptr);
            compact.set_len(1 + pair_count);
        }

        compact
    }

    /// Decodes compact-encoded nibbles without intermediate `Vec::drain` shifts, keeping
    /// paths `<= 15` nibbles inline with zero heap allocation.
    #[inline]
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    pub fn decode_compact(compact: &[u8]) -> Self {
        let Some((&first, tail)) = compact.split_first() else {
            return Self::default();
        };
        let flag = first >> 4;
        let is_leaf = flag >= 2;
        let is_odd = (flag & 1) != 0;
        let total_len = usize::from(is_odd) + tail.len() * 2 + usize::from(is_leaf);
        if total_len <= INLINE_NIBBLES_CAP {
            let mut bytes = [0u8; INLINE_NIBBLES_CAP];
            let mut pos = 0usize;
            if is_odd {
                bytes[0] = first & 0x0F;
                pos = 1;
            }
            for &b in tail {
                bytes[pos] = b >> 4;
                bytes[pos + 1] = b & 0x0F;
                pos += 2;
            }
            if is_leaf {
                bytes[pos] = 16;
            }
            return Self {
                data: NibblesData::Inline {
                    len: total_len as u8,
                    bytes,
                },
                already_consumed: None,
            };
        }
        if !is_odd {
            let mut data = keybytes_to_hex(tail);
            if !is_leaf {
                data.pop();
            }
            return Self::from_hex(data);
        }
        let mut stack = [0u8; 65];
        if let Some(n_with_leaf) = Self::expand_bytes_into_stack(tail, &mut stack) {
            let tail_len = if is_leaf {
                n_with_leaf
            } else {
                n_with_leaf - 1
            };
            let mut data = Vec::with_capacity(1 + tail_len);
            data.push(first & 0x0F);
            data.extend_from_slice(&stack[..tail_len]);
            return Self::from_hex(data);
        }
        let mut data = Vec::with_capacity(total_len);
        data.push(first & 0x0F);
        for &b in tail {
            data.push(b >> 4);
            data.push(b & 0x0F);
        }
        if is_leaf {
            data.push(16);
        }
        Self::from_hex(data)
    }

    /// Decodes the hex-prefix path of a trie node, accepting only what
    /// [`encode_compact`](Self::encode_compact) produces: a first nibble of at most 3, the leaf
    /// and parity flags, and a second nibble of 0 when the path is even.
    ///
    /// [`decode_compact`](Self::decode_compact) accepts any bytes, and reads no bytes as the
    /// empty path, which is how a request names the root.
    #[inline]
    pub fn try_decode_compact(compact: &[u8]) -> Result<Self, RLPDecodeError> {
        let first = *compact.first().ok_or(RLPDecodeError::MalformedData)?;
        let is_odd = first & 0x10 != 0;
        if first > 0x3F || (!is_odd && first & 0x0F != 0) {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self::decode_compact(compact))
    }

    /// Returns true if the nibbles contain the leaf flag (16) at the end
    #[inline]
    pub fn is_leaf(&self) -> bool {
        self.as_ref().last() == Some(&16)
    }

    /// Combines the nibbles into bytes, trimming the leaf flag if necessary
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn to_bytes(&self) -> Vec<u8> {
        // Trim leaf flag
        let raw = self.as_ref();
        let data = if !raw.is_empty() && raw[raw.len() - 1] == 16 {
            &raw[..raw.len() - 1]
        } else {
            raw
        };
        // Combine nibbles into bytes
        data.chunks(2)
            .map(|chunk| match chunk.len() {
                1 => chunk[0] << 4,
                _ => chunk[0] << 4 | chunk[1],
            })
            .collect::<Vec<_>>()
    }

    /// Concatenates self and another Nibbles returning a new Nibbles
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    pub fn concat(&self, other: &Nibbles) -> Nibbles {
        let a = self.as_ref();
        let b = other.as_ref();
        let total = a.len() + b.len();
        let data = if total <= INLINE_NIBBLES_CAP {
            let mut bytes = [0u8; INLINE_NIBBLES_CAP];
            bytes[..a.len()].copy_from_slice(a);
            bytes[a.len()..total].copy_from_slice(b);
            NibblesData::Inline {
                len: total as u8,
                bytes,
            }
        } else {
            let mut data = Vec::with_capacity(total);
            data.extend_from_slice(a);
            data.extend_from_slice(b);
            NibblesData::Heap(data)
        };
        Nibbles {
            data,
            already_consumed: self.clone_already_consumed(),
        }
    }

    /// Returns a copy of self with the nibble added at the end
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    pub fn append_new(&self, nibble: u8) -> Nibbles {
        let a = self.as_ref();
        let total = a.len() + 1;
        let data = if total <= INLINE_NIBBLES_CAP {
            let mut bytes = [0u8; INLINE_NIBBLES_CAP];
            bytes[..a.len()].copy_from_slice(a);
            bytes[a.len()] = nibble;
            NibblesData::Inline {
                len: total as u8,
                bytes,
            }
        } else {
            let mut data = Vec::with_capacity(total);
            data.extend_from_slice(a);
            data.push(nibble);
            NibblesData::Heap(data)
        };
        Nibbles {
            data,
            already_consumed: self.clone_already_consumed(),
        }
    }

    /// Return already consumed parts of path
    pub fn current(&self) -> Nibbles {
        Nibbles::from_slice(self.already_consumed_slice())
    }

    /// Empties `self.data` and returns the content
    pub fn take(&mut self) -> Self {
        Nibbles {
            data: mem::take(&mut self.data),
            already_consumed: mem::take(&mut self.already_consumed),
        }
    }
}

impl AsRef<[u8]> for Nibbles {
    #[inline(always)]
    fn as_ref(&self) -> &[u8] {
        self.data.as_slice()
    }
}

/// Helper encoding a nibble slice as an RLP list of `u8` (identical to `Vec<u8>`),
/// matching `Nibbles::decode_unfinished` (`decoder.decode_field::<Vec<u8>>("data")`).
struct NibblesRlpList<'a>(&'a [u8]);

impl RLPEncode for NibblesRlpList<'_> {
    #[inline]
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        if self.0.is_empty() {
            buf.put_u8(0xc0);
        } else {
            let payload_len: usize = self.0.iter().map(|item| item.length()).sum();
            ethrex_rlp::encode::encode_length(payload_len, buf);
            for item in self.0 {
                item.encode(buf);
            }
        }
    }

    #[inline]
    fn length(&self) -> usize {
        if self.0.is_empty() {
            return 1;
        }
        let payload_len: usize = self.0.iter().map(|item| item.length()).sum();
        ethrex_rlp::encode::list_length(payload_len)
    }
}

impl RLPEncode for Nibbles {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&NibblesRlpList(self.as_ref()))
            .finish();
    }
}

impl RLPDecode for Nibbles {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (data, decoder): (Vec<u8>, _) = decoder.decode_field("data")?;
        Ok((
            Self {
                data: NibblesData::from_vec(data),
                already_consumed: None,
            },
            decoder.finish()?,
        ))
    }
}

// Code taken from https://github.com/ethereum/go-ethereum/blob/a1093d98eb3260f2abf340903c2d968b2b891c11/trie/encoding.go#L96
#[allow(clippy::arithmetic_side_effects)]
fn keybytes_to_hex(keybytes: &[u8]) -> Vec<u8> {
    let nibble_count = keybytes.len() * 2;
    let mut nibbles = Vec::with_capacity(nibble_count + 1);

    // SAFETY: we just allocated `nibble_count` capacity; SIMD kernel fills them.
    #[allow(unsafe_code)]
    unsafe {
        expand_bytes_to_nibbles(keybytes, nibbles.as_mut_ptr());
        nibbles.set_len(nibble_count);
    }
    nibbles.push(16); // leaf terminator
    nibbles
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The strict decoder accepts exactly what `encode_compact` produces, for every first
    /// byte, and gives back the same path.
    #[test]
    fn try_decode_compact_accepts_only_canonical_hex_prefixes() {
        assert!(Nibbles::try_decode_compact(&[]).is_err());
        let canonical = |first: u8| match first {
            // Even paths, whose second nibble is padding.
            0x00 | 0x20 => true,
            // Odd paths, whose second nibble is the first of the path.
            0x10..=0x1f | 0x30..=0x3f => true,
            _ => false,
        };
        for first in 0..=u8::MAX {
            for tail in [&[][..], &[0x00], &[0xab, 0xcd], &[0x5a; 32]] {
                let compact = [&[first][..], tail].concat();
                let decoded = Nibbles::try_decode_compact(&compact);
                assert_eq!(decoded.is_ok(), canonical(first), "{compact:02x?}");
                if let Ok(path) = decoded {
                    assert_eq!(path.is_leaf(), first & 0x20 != 0, "{compact:02x?}");
                    assert_eq!(path.encode_compact(), compact, "{compact:02x?}");
                }
            }
        }
    }

    /// Scalar reference for expand_bytes_to_nibbles (no SIMD).
    fn expand_bytes_scalar_ref(bytes: &[u8]) -> Vec<u8> {
        bytes.iter().flat_map(|&b| [b >> 4, b & 0x0F]).collect()
    }

    /// Scalar reference for pack_nibble_pairs (no SIMD).
    fn pack_nibble_pairs_scalar_ref(nibbles: &[u8]) -> Vec<u8> {
        nibbles
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (pair[0] << 4) | pair[1])
            .collect()
    }

    #[test]
    fn expand_bytes_to_nibbles_matches_scalar() {
        // Test edge-case lengths: 0, 1, 15, 16, 17, 31, 32, 33, 64
        for &len in &[0, 1, 2, 15, 16, 17, 31, 32, 33, 48, 64] {
            let input: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
            let expected = expand_bytes_scalar_ref(&input);

            let mut actual = vec![0u8; input.len() * 2];
            // SAFETY: `actual` holds `input.len() * 2` bytes.
            #[allow(unsafe_code)]
            unsafe {
                expand_bytes_to_nibbles(&input, actual.as_mut_ptr());
            }
            assert_eq!(actual, expected, "mismatch at input length {len}");
        }
    }

    #[test]
    fn pack_nibble_pairs_matches_scalar() {
        // Test edge-case pair counts: 0, 2, 14, 16, 30, 32, 34, 64
        for &nibble_count in &[0, 2, 4, 14, 16, 30, 32, 34, 48, 64] {
            let input: Vec<u8> = (0..nibble_count).map(|i| (i % 16) as u8).collect();
            let expected = pack_nibble_pairs_scalar_ref(&input);

            let mut actual = vec![0u8; nibble_count / 2];
            // SAFETY: `actual` holds `nibble_count / 2` bytes.
            #[allow(unsafe_code)]
            unsafe {
                pack_nibble_pairs(&input, actual.as_mut_ptr());
            }
            assert_eq!(actual, expected, "mismatch at nibble count {nibble_count}");
        }
    }

    #[test]
    fn expand_then_pack_roundtrip() {
        for &len in &[0, 1, 16, 32, 33] {
            let input: Vec<u8> = (0..len).map(|i| (i * 53 + 7) as u8).collect();
            let mut nibbles = vec![0u8; input.len() * 2];
            // SAFETY: `nibbles` holds `input.len() * 2` bytes.
            #[allow(unsafe_code)]
            unsafe {
                expand_bytes_to_nibbles(&input, nibbles.as_mut_ptr());
            }

            let mut packed = vec![0u8; input.len()];
            // SAFETY: `packed` holds `nibbles.len() / 2` bytes.
            #[allow(unsafe_code)]
            unsafe {
                pack_nibble_pairs(&nibbles, packed.as_mut_ptr());
            }
            assert_eq!(packed, input, "roundtrip failed at length {len}");
        }
    }

    #[test]
    fn count_common_prefix_correctness() {
        // Identical slices
        let a = vec![1u8, 2, 3, 4, 5];
        assert_eq!(count_common_prefix(&a, &a), 5);

        // No common prefix
        assert_eq!(count_common_prefix(&[1, 2, 3], &[4, 5, 6]), 0);

        // Partial match
        assert_eq!(count_common_prefix(&[1, 2, 3, 4], &[1, 2, 5, 6]), 2);

        // Empty
        assert_eq!(count_common_prefix(&[], &[1, 2]), 0);
        assert_eq!(count_common_prefix(&[1, 2], &[]), 0);
        assert_eq!(count_common_prefix(&[], &[]), 0);

        // Long match crossing SIMD boundaries (>16 bytes)
        let long_a: Vec<u8> = (0..33).collect();
        let mut long_b = long_a.clone();
        long_b[32] = 255;
        assert_eq!(count_common_prefix(&long_a, &long_b), 32);
    }

    #[test]
    fn from_raw_leaf_flag() {
        let bytes = &[0xAB, 0xCD];
        let with_leaf = Nibbles::from_raw(bytes, true);
        let without_leaf = Nibbles::from_raw(bytes, false);

        assert_eq!(with_leaf.as_ref(), &[0x0A, 0x0B, 0x0C, 0x0D, 16]);
        assert_eq!(without_leaf.as_ref(), &[0x0A, 0x0B, 0x0C, 0x0D]);
    }

    /// Drives every `unsafe` call site of this module (the `Vec::set_len` writers,
    /// the stack-buffer writers and the SIMD kernels' main loops and tails) at the
    /// lengths where a bounds mistake would show, so Miri checks each of them.
    #[test]
    fn unsafe_call_sites_at_boundary_lengths() {
        // 0..=33 bytes covers empty input, the scalar tail alone, one SSE2 block,
        // one AVX2 block, and an AVX2 block plus a tail; 64 is two full blocks.
        for len in (0..=33).chain([48, 64]) {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 89 + 5) as u8).collect();
            let nibbles = expand_bytes_scalar_ref(&bytes);

            for is_leaf in [false, true] {
                // `from_raw` (`set_len` after the expand kernel).
                let n = Nibbles::from_raw(&bytes, is_leaf);
                let mut expected = nibbles.clone();
                if is_leaf {
                    expected.push(16);
                }
                assert_eq!(n.as_ref(), expected.as_slice(), "from_raw len {len}");

                // `encode_compact` (`set_len` after the pack kernel) and
                // `keybytes_to_hex` (via `decode_compact`), odd and even paths.
                for drop_first in [false, true] {
                    let mut data = expected.clone();
                    if drop_first && !nibbles.is_empty() {
                        data.remove(0);
                    }
                    let path = Nibbles::from_hex(data);
                    let compact = path.encode_compact();
                    assert_eq!(Nibbles::decode_compact(&compact), path, "len {len}");

                    // `encode_compact_into`: exact-size, oversized and too-small buffers.
                    let mut buf = [0u8; 80];
                    assert_eq!(
                        path.encode_compact_into(&mut buf[..compact.len()]),
                        Some(&compact[..])
                    );
                    assert_eq!(path.encode_compact_into(&mut buf), Some(&compact[..]));
                    assert_eq!(
                        path.encode_compact_into(&mut buf[..compact.len() - 1]),
                        None
                    );
                }
            }

            // `expand_bytes_into_stack`: up to 32 bytes fit, longer keys are refused.
            let mut out = [0xFFu8; 65];
            match Nibbles::expand_bytes_into_stack(&bytes, &mut out) {
                Some(n) => {
                    assert!(len <= 32);
                    assert_eq!(&out[..n - 1], &nibbles[..]);
                    assert_eq!(out[n - 1], 16);
                }
                None => assert!(len > 32),
            }

            // `count_common_prefix`: the first difference in every position, so both
            // SIMD early exits and the scalar tail return.
            for diff in 0..len {
                let mut other = bytes.clone();
                other[diff] ^= 0x01;
                assert_eq!(count_common_prefix(&bytes, &other), diff);
                assert_eq!(count_common_prefix(&bytes[..diff], &other), diff);
            }
            assert_eq!(count_common_prefix(&bytes, &bytes), len);
        }
    }

    #[test]
    fn inline_and_heap_nibbles_transitions_and_compact_decode() {
        // Inline boundary (0..=15 stays zero-heap, 16 spills to heap).
        for len in 0..=INLINE_NIBBLES_CAP {
            let raw: Vec<u8> = (0..len).map(|i| (i % 16) as u8).collect();
            let nib = Nibbles::from_slice(&raw);
            assert_eq!(nib.as_ref(), raw.as_slice());
            assert_eq!(nib.heap_bytes(), 0, "len {len} should be inline");
        }
        let mut spilled = Nibbles::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        assert_eq!(spilled.heap_bytes(), 0);
        spilled.append(7);
        assert_eq!(spilled.len(), 16);
        assert!(spilled.heap_bytes() > 0);
        assert_eq!(spilled.pop(), Some(7));

        // Prepend, extend, concat, append_new, skip_prefix, next, offset, current across inline/heap.
        let mut p = Nibbles::from_slice(&[2, 3, 4]);
        p.prepend(1);
        assert_eq!(p.as_ref(), &[1, 2, 3, 4]);
        assert_eq!(p.heap_bytes(), 0);
        let p2 = p.append_new(5);
        assert_eq!(p2.as_ref(), &[1, 2, 3, 4, 5]);
        assert_eq!(p2.heap_bytes(), 0);
        let cat = p.concat(&Nibbles::from_slice(&[5, 6, 7]));
        assert_eq!(cat.as_ref(), &[1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(cat.heap_bytes(), 0);

        let mut cur = Nibbles::from_slice(&[0xa, 0xb, 0xc, 0xd]);
        assert_eq!(cur.next(), Some(0xa));
        assert!(cur.skip_prefix(&Nibbles::from_slice(&[0xb, 0xc])));
        assert_eq!(cur.as_ref(), &[0xd]);
        assert_eq!(cur.current().as_ref(), &[0xa, 0xb, 0xc]);
        let off = cur.offset(1);
        assert!(off.is_empty());
        assert_eq!(off.current().as_ref(), &[0xa, 0xb, 0xc, 0xd]);

        // `decode_compact` must match reference across empty, odd/even, leaf/extension,
        // inline (<=15) and heap (>15), and non-canonical high-nibble flags.
        let ref_compact = |compact: &[u8]| -> Vec<u8> {
            if compact.is_empty() {
                return Vec::new();
            }
            let mut base = keybytes_to_hex(compact);
            let end = if base[0] < 2 {
                base.len() - 1
            } else {
                base.len()
            };
            let chop = 2 - (base[0] & 1) as usize;
            base.drain(..chop);
            base.truncate(end - chop);
            base
        };
        assert!(Nibbles::decode_compact(&[]).is_empty());
        for flag in 0u8..=5 {
            for tail_len in [0usize, 1, 6, 7, 8, 16, 32, 35] {
                let mut compact = Vec::with_capacity(1 + tail_len);
                compact.push((flag << 4) | 0x0b);
                for j in 0..tail_len {
                    compact.push((j as u8).wrapping_mul(29).wrapping_add(3));
                }
                let decoded = Nibbles::decode_compact(&compact);
                let expected = ref_compact(&compact);
                assert_eq!(
                    decoded.as_ref(),
                    expected.as_slice(),
                    "flag={flag} tail_len={tail_len}"
                );
                if expected.len() <= INLINE_NIBBLES_CAP {
                    assert_eq!(decoded.heap_bytes(), 0);
                }
            }
        }

        // `rkyv` wire compatibility: archived bytes must match the legacy two-`Vec<u8>`
        // layout (`16` bytes `ArchivedNibbles`) bit-for-bit across empty, inline, heap,
        // and consumed-history values.
        #[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
        struct LegacyNibbles {
            data: Vec<u8>,
            already_consumed: Vec<u8>,
        }
        assert_eq!(
            core::mem::size_of::<rkyv_wire::ArchivedNibbles>(),
            core::mem::size_of::<ArchivedLegacyNibbles>()
        );
        for sample in [
            Nibbles::default(),
            Nibbles::from_slice(&[1, 2, 3, 16]),
            Nibbles::from_bytes(&[0xAB; 32]),
            cur,
        ] {
            let legacy = LegacyNibbles {
                data: sample.as_ref().to_vec(),
                already_consumed: sample.already_consumed_slice().to_vec(),
            };
            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&sample).unwrap();
            let legacy_bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&legacy).unwrap();
            assert_eq!(bytes.as_slice(), legacy_bytes.as_slice());

            // `rkyv 0.8.18`'s own `ArchivedVec::as_slice` triggers a Stacked Borrows diagnostic
            // under Miri during checked deserialization (identical on `LegacyNibbles`); keep the
            // byte-exact serialization check in both modes and run deserialization outside Miri.
            #[cfg(not(miri))]
            {
                let roundtrip: Nibbles =
                    rkyv::from_bytes::<Nibbles, rkyv::rancor::Error>(&legacy_bytes).unwrap();
                assert_eq!(roundtrip, sample);
                assert_eq!(roundtrip.current(), sample.current());
                if sample.len() <= INLINE_NIBBLES_CAP && sample.already_consumed_slice().is_empty()
                {
                    assert_eq!(roundtrip.heap_bytes(), 0);
                }
            }
        }

        // Standalone `RLPEncode` / `RLPDecode` must match the legacy list-of-`u8` field encoding
        // (empty path encodes to `[0xc1, 0xc0]`) and round-trip empty, inline, and heap paths.
        assert_eq!(Nibbles::default().encode_to_vec(), vec![0xc1, 0xc0]);
        for sample in [
            Nibbles::default(),
            Nibbles::from_slice(&[0]),
            Nibbles::from_slice(&[0, 1, 2, 15, 16]),
            Nibbles::from_bytes(&[0xAB; 32]),
        ] {
            let encoded = sample.encode_to_vec();
            let mut legacy_encoded = Vec::new();
            Encoder::new(&mut legacy_encoded)
                .encode_field(&sample.as_ref().to_vec())
                .finish();
            assert_eq!(encoded, legacy_encoded);
            let decoded = Nibbles::decode(&encoded).unwrap();
            assert_eq!(decoded, sample);
            if sample.len() <= INLINE_NIBBLES_CAP {
                assert_eq!(decoded.heap_bytes(), 0);
            }
        }
    }
}
