//! 8-way AVX-512 and 4-way AVX2 batched Keccak-256 for x86_64.
//!
//! Computes 8 (AVX-512F+VL) or 4 (AVX2) independent Keccak-256 hashes in lockstep by
//! packing lane `i` of each sponge state into the same SIMD register across 25 vector
//! registers. Supports arbitrary per-lane input lengths in a single batch: shorter lanes
//! snapshot their 32-byte digest immediately after their final absorption permutation.

use super::imp::BLOCK_SIZE;
use core::arch::x86_64::*;

const ROUND_CONSTANTS: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

/// Writes the 17-word (136-byte) padded block `block_idx` for `data` into `dst`.
/// Caller ensures `block_idx < data.len() / BLOCK_SIZE + 1`.
#[inline(always)]
fn load_block_words(data: &[u8], block_idx: usize) -> [u64; 17] {
    let offset = block_idx * BLOCK_SIZE;
    let remaining = data.len().saturating_sub(offset);
    if remaining >= BLOCK_SIZE {
        let mut words = [0u64; 17];
        let ptr = unsafe { data.as_ptr().add(offset) };
        for (i, w) in words.iter_mut().enumerate() {
            *w = unsafe { ptr.add(i * 8).cast::<u64>().read_unaligned() };
        }
        words
    } else {
        let mut buf = [0u8; BLOCK_SIZE];
        if remaining > 0 {
            buf[..remaining].copy_from_slice(&data[offset..]);
        }
        buf[remaining] = 0x01;
        buf[BLOCK_SIZE - 1] |= 0x80;
        let mut words = [0u64; 17];
        for (i, w) in words.iter_mut().enumerate() {
            *w = unsafe { buf.as_ptr().add(i * 8).cast::<u64>().read_unaligned() };
        }
        words
    }
}

// ============================================================================
// 8-way AVX-512F + AVX-512VL Keccak-256
// ============================================================================

#[inline]
#[target_feature(enable = "avx512f,avx512vl")]
fn xor_512(a: __m512i, b: __m512i) -> __m512i {
    _mm512_xor_si512(a, b)
}

#[inline]
#[target_feature(enable = "avx512f,avx512vl")]
fn xor3_512(a: __m512i, b: __m512i, c: __m512i) -> __m512i {
    _mm512_ternarylogic_epi64::<0x96>(a, b, c)
}

#[inline]
#[target_feature(enable = "avx512f,avx512vl")]
fn chi_512(a: __m512i, b: __m512i, c: __m512i) -> __m512i {
    _mm512_ternarylogic_epi64::<0xd2>(a, b, c)
}

#[inline]
#[target_feature(enable = "avx512f,avx512vl")]
fn rol_512<const N: i32>(a: __m512i) -> __m512i {
    _mm512_rol_epi64::<N>(a)
}

#[inline]
#[target_feature(enable = "avx512f,avx512vl")]
fn permute_x8(lanes: [__m512i; 25]) -> [__m512i; 25] {
    let [
        mut a0,
        mut a1,
        mut a2,
        mut a3,
        mut a4,
        mut a5,
        mut a6,
        mut a7,
        mut a8,
        mut a9,
        mut a10,
        mut a11,
        mut a12,
        mut a13,
        mut a14,
        mut a15,
        mut a16,
        mut a17,
        mut a18,
        mut a19,
        mut a20,
        mut a21,
        mut a22,
        mut a23,
        mut a24,
    ] = lanes;

    for &rc in &ROUND_CONSTANTS {
        let c0 = xor3_512(xor3_512(a0, a5, a10), a15, a20);
        let c1 = xor3_512(xor3_512(a1, a6, a11), a16, a21);
        let c2 = xor3_512(xor3_512(a2, a7, a12), a17, a22);
        let c3 = xor3_512(xor3_512(a3, a8, a13), a18, a23);
        let c4 = xor3_512(xor3_512(a4, a9, a14), a19, a24);
        let r0 = rol_512::<1>(c0);
        let r1 = rol_512::<1>(c1);
        let r2 = rol_512::<1>(c2);
        let r3 = rol_512::<1>(c3);
        let r4 = rol_512::<1>(c4);

        let b0 = xor3_512(a0, c4, r1);
        let b10 = rol_512::<1>(xor3_512(a1, c0, r2));
        let b20 = rol_512::<62>(xor3_512(a2, c1, r3));
        let b5 = rol_512::<28>(xor3_512(a3, c2, r4));
        let b15 = rol_512::<27>(xor3_512(a4, c3, r0));
        let b16 = rol_512::<36>(xor3_512(a5, c4, r1));
        let b1 = rol_512::<44>(xor3_512(a6, c0, r2));
        let b11 = rol_512::<6>(xor3_512(a7, c1, r3));
        let b21 = rol_512::<55>(xor3_512(a8, c2, r4));
        let b6 = rol_512::<20>(xor3_512(a9, c3, r0));
        let b7 = rol_512::<3>(xor3_512(a10, c4, r1));
        let b17 = rol_512::<10>(xor3_512(a11, c0, r2));
        let b2 = rol_512::<43>(xor3_512(a12, c1, r3));
        let b12 = rol_512::<25>(xor3_512(a13, c2, r4));
        let b22 = rol_512::<39>(xor3_512(a14, c3, r0));
        let b23 = rol_512::<41>(xor3_512(a15, c4, r1));
        let b8 = rol_512::<45>(xor3_512(a16, c0, r2));
        let b18 = rol_512::<15>(xor3_512(a17, c1, r3));
        let b3 = rol_512::<21>(xor3_512(a18, c2, r4));
        let b13 = rol_512::<8>(xor3_512(a19, c3, r0));
        let b14 = rol_512::<18>(xor3_512(a20, c4, r1));
        let b24 = rol_512::<2>(xor3_512(a21, c0, r2));
        let b9 = rol_512::<61>(xor3_512(a22, c1, r3));
        let b19 = rol_512::<56>(xor3_512(a23, c2, r4));
        let b4 = rol_512::<14>(xor3_512(a24, c3, r0));

        a0 = chi_512(b0, b1, b2);
        a1 = chi_512(b1, b2, b3);
        a2 = chi_512(b2, b3, b4);
        a3 = chi_512(b3, b4, b0);
        a4 = chi_512(b4, b0, b1);
        a5 = chi_512(b5, b6, b7);
        a6 = chi_512(b6, b7, b8);
        a7 = chi_512(b7, b8, b9);
        a8 = chi_512(b8, b9, b5);
        a9 = chi_512(b9, b5, b6);
        a10 = chi_512(b10, b11, b12);
        a11 = chi_512(b11, b12, b13);
        a12 = chi_512(b12, b13, b14);
        a13 = chi_512(b13, b14, b10);
        a14 = chi_512(b14, b10, b11);
        a15 = chi_512(b15, b16, b17);
        a16 = chi_512(b16, b17, b18);
        a17 = chi_512(b17, b18, b19);
        a18 = chi_512(b18, b19, b15);
        a19 = chi_512(b19, b15, b16);
        a20 = chi_512(b20, b21, b22);
        a21 = chi_512(b21, b22, b23);
        a22 = chi_512(b22, b23, b24);
        a23 = chi_512(b23, b24, b20);
        a24 = chi_512(b24, b20, b21);

        a0 = xor_512(a0, _mm512_set1_epi64(rc as i64));
    }

    [
        a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11, a12, a13, a14, a15, a16, a17, a18, a19,
        a20, a21, a22, a23, a24,
    ]
}

/// Computes up to 8 independent Keccak-256 digests in parallel using AVX-512.
///
/// # Safety
/// Caller must verify `avx512f` and `avx512vl` CPU support. `inputs.len() == outputs.len()`
/// and `1 <= inputs.len() <= 8`.
#[target_feature(enable = "avx512f,avx512vl")]
pub(super) unsafe fn keccak256_x8(inputs: &[&[u8]], outputs: &mut [[u8; 32]]) {
    let count = inputs.len();
    debug_assert!((1..=8).contains(&count) && outputs.len() == count);

    let mut n_blocks = [0usize; 8];
    let mut max_blocks = 0usize;
    for i in 0..count {
        let nb = inputs[i].len() / BLOCK_SIZE + 1;
        n_blocks[i] = nb;
        if nb > max_blocks {
            max_blocks = nb;
        }
    }

    let mut state = [_mm512_setzero_si512(); 25];
    let mut lane_words = [[0u64; 17]; 8];
    let mut out_words = [[0u64; 8]; 4];

    for blk in 0..max_blocks {
        for i in 0..count {
            if blk < n_blocks[i] {
                lane_words[i] = load_block_words(inputs[i], blk);
            }
        }
        for w in 0..17 {
            let v = _mm512_setr_epi64(
                lane_words[0][w] as i64,
                lane_words[1][w] as i64,
                lane_words[2][w] as i64,
                lane_words[3][w] as i64,
                lane_words[4][w] as i64,
                lane_words[5][w] as i64,
                lane_words[6][w] as i64,
                lane_words[7][w] as i64,
            );
            state[w] = xor_512(state[w], v);
        }
        state = permute_x8(state);

        if n_blocks[..count].contains(&(blk + 1)) {
            for w in 0..4 {
                unsafe {
                    _mm512_storeu_si512(out_words[w].as_mut_ptr().cast(), state[w]);
                }
            }
            for i in 0..count {
                if blk + 1 == n_blocks[i] {
                    outputs[i][0..8].copy_from_slice(&out_words[0][i].to_le_bytes());
                    outputs[i][8..16].copy_from_slice(&out_words[1][i].to_le_bytes());
                    outputs[i][16..24].copy_from_slice(&out_words[2][i].to_le_bytes());
                    outputs[i][24..32].copy_from_slice(&out_words[3][i].to_le_bytes());
                }
            }
        }
    }
}

// ============================================================================
// 4-way AVX2 Keccak-256
// ============================================================================

#[inline]
#[target_feature(enable = "avx2")]
fn xor_256(a: __m256i, b: __m256i) -> __m256i {
    _mm256_xor_si256(a, b)
}

#[inline]
#[target_feature(enable = "avx2")]
fn xor3_256(a: __m256i, b: __m256i, c: __m256i) -> __m256i {
    _mm256_xor_si256(_mm256_xor_si256(a, b), c)
}

#[inline]
#[target_feature(enable = "avx2")]
fn chi_256(a: __m256i, b: __m256i, c: __m256i) -> __m256i {
    _mm256_xor_si256(a, _mm256_andnot_si256(b, c))
}

#[inline]
#[target_feature(enable = "avx2")]
fn rol_256<const L: i32, const R: i32>(a: __m256i) -> __m256i {
    _mm256_or_si256(_mm256_slli_epi64::<L>(a), _mm256_srli_epi64::<R>(a))
}

macro_rules! rol256 {
    ($a:expr, $n:literal) => {
        rol_256::<$n, { 64 - $n }>($a)
    };
}

#[inline]
#[target_feature(enable = "avx2")]
fn permute_x4(lanes: [__m256i; 25]) -> [__m256i; 25] {
    let [
        mut a0,
        mut a1,
        mut a2,
        mut a3,
        mut a4,
        mut a5,
        mut a6,
        mut a7,
        mut a8,
        mut a9,
        mut a10,
        mut a11,
        mut a12,
        mut a13,
        mut a14,
        mut a15,
        mut a16,
        mut a17,
        mut a18,
        mut a19,
        mut a20,
        mut a21,
        mut a22,
        mut a23,
        mut a24,
    ] = lanes;

    for &rc in &ROUND_CONSTANTS {
        let c0 = xor3_256(xor3_256(a0, a5, a10), a15, a20);
        let c1 = xor3_256(xor3_256(a1, a6, a11), a16, a21);
        let c2 = xor3_256(xor3_256(a2, a7, a12), a17, a22);
        let c3 = xor3_256(xor3_256(a3, a8, a13), a18, a23);
        let c4 = xor3_256(xor3_256(a4, a9, a14), a19, a24);
        let r0 = rol256!(c0, 1);
        let r1 = rol256!(c1, 1);
        let r2 = rol256!(c2, 1);
        let r3 = rol256!(c3, 1);
        let r4 = rol256!(c4, 1);

        let b0 = xor3_256(a0, c4, r1);
        let b10 = rol256!(xor3_256(a1, c0, r2), 1);
        let b20 = rol256!(xor3_256(a2, c1, r3), 62);
        let b5 = rol256!(xor3_256(a3, c2, r4), 28);
        let b15 = rol256!(xor3_256(a4, c3, r0), 27);
        let b16 = rol256!(xor3_256(a5, c4, r1), 36);
        let b1 = rol256!(xor3_256(a6, c0, r2), 44);
        let b11 = rol256!(xor3_256(a7, c1, r3), 6);
        let b21 = rol256!(xor3_256(a8, c2, r4), 55);
        let b6 = rol256!(xor3_256(a9, c3, r0), 20);
        let b7 = rol256!(xor3_256(a10, c4, r1), 3);
        let b17 = rol256!(xor3_256(a11, c0, r2), 10);
        let b2 = rol256!(xor3_256(a12, c1, r3), 43);
        let b12 = rol256!(xor3_256(a13, c2, r4), 25);
        let b22 = rol256!(xor3_256(a14, c3, r0), 39);
        let b23 = rol256!(xor3_256(a15, c4, r1), 41);
        let b8 = rol256!(xor3_256(a16, c0, r2), 45);
        let b18 = rol256!(xor3_256(a17, c1, r3), 15);
        let b3 = rol256!(xor3_256(a18, c2, r4), 21);
        let b13 = rol256!(xor3_256(a19, c3, r0), 8);
        let b14 = rol256!(xor3_256(a20, c4, r1), 18);
        let b24 = rol256!(xor3_256(a21, c0, r2), 2);
        let b9 = rol256!(xor3_256(a22, c1, r3), 61);
        let b19 = rol256!(xor3_256(a23, c2, r4), 56);
        let b4 = rol256!(xor3_256(a24, c3, r0), 14);

        a0 = chi_256(b0, b1, b2);
        a1 = chi_256(b1, b2, b3);
        a2 = chi_256(b2, b3, b4);
        a3 = chi_256(b3, b4, b0);
        a4 = chi_256(b4, b0, b1);
        a5 = chi_256(b5, b6, b7);
        a6 = chi_256(b6, b7, b8);
        a7 = chi_256(b7, b8, b9);
        a8 = chi_256(b8, b9, b5);
        a9 = chi_256(b9, b5, b6);
        a10 = chi_256(b10, b11, b12);
        a11 = chi_256(b11, b12, b13);
        a12 = chi_256(b12, b13, b14);
        a13 = chi_256(b13, b14, b10);
        a14 = chi_256(b14, b10, b11);
        a15 = chi_256(b15, b16, b17);
        a16 = chi_256(b16, b17, b18);
        a17 = chi_256(b17, b18, b19);
        a18 = chi_256(b18, b19, b15);
        a19 = chi_256(b19, b15, b16);
        a20 = chi_256(b20, b21, b22);
        a21 = chi_256(b21, b22, b23);
        a22 = chi_256(b22, b23, b24);
        a23 = chi_256(b23, b24, b20);
        a24 = chi_256(b24, b20, b21);

        a0 = xor_256(a0, _mm256_set1_epi64x(rc as i64));
    }

    [
        a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11, a12, a13, a14, a15, a16, a17, a18, a19,
        a20, a21, a22, a23, a24,
    ]
}

/// Computes up to 4 independent Keccak-256 digests in parallel using AVX2.
///
/// # Safety
/// Caller must verify `avx2` CPU support. `inputs.len() == outputs.len()`
/// and `1 <= inputs.len() <= 4`.
#[target_feature(enable = "avx2")]
pub(super) unsafe fn keccak256_x4(inputs: &[&[u8]], outputs: &mut [[u8; 32]]) {
    let count = inputs.len();
    debug_assert!((1..=4).contains(&count) && outputs.len() == count);

    let mut n_blocks = [0usize; 4];
    let mut max_blocks = 0usize;
    for i in 0..count {
        let nb = inputs[i].len() / BLOCK_SIZE + 1;
        n_blocks[i] = nb;
        if nb > max_blocks {
            max_blocks = nb;
        }
    }

    let mut state = [_mm256_setzero_si256(); 25];
    let mut lane_words = [[0u64; 17]; 4];
    let mut out_words = [[0u64; 4]; 4];

    for blk in 0..max_blocks {
        for i in 0..count {
            if blk < n_blocks[i] {
                lane_words[i] = load_block_words(inputs[i], blk);
            }
        }
        for w in 0..17 {
            let v = _mm256_setr_epi64x(
                lane_words[0][w] as i64,
                lane_words[1][w] as i64,
                lane_words[2][w] as i64,
                lane_words[3][w] as i64,
            );
            state[w] = xor_256(state[w], v);
        }
        state = permute_x4(state);

        if n_blocks[..count].contains(&(blk + 1)) {
            for w in 0..4 {
                unsafe {
                    _mm256_storeu_si256(out_words[w].as_mut_ptr().cast(), state[w]);
                }
            }
            for i in 0..count {
                if blk + 1 == n_blocks[i] {
                    outputs[i][0..8].copy_from_slice(&out_words[0][i].to_le_bytes());
                    outputs[i][8..16].copy_from_slice(&out_words[1][i].to_le_bytes());
                    outputs[i][16..24].copy_from_slice(&out_words[2][i].to_le_bytes());
                    outputs[i][24..32].copy_from_slice(&out_words[3][i].to_le_bytes());
                }
            }
        }
    }
}
