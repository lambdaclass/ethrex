//! Independent reference oracles for soundness verification.
//!
//! Shares zero implementation code, tables, or cryptographic dependencies with
//! `ethrex-crypto` or `ethrex-levm`.

use num_bigint::BigUint;
use num_traits::Zero;

/// Independent FIPS 202 §3.2.5 Algorithm 5 (`rc(t)`) LFSR bit generator.
fn fips202_rc_bit(t: usize) -> bool {
    if t.is_multiple_of(255) {
        return true;
    }
    let mut r: u8 = 0x80; // bit 0 at MSB (representing [1,0,0,0,0,0,0,0])
    for _ in 1..=(t % 255) {
        let r8 = r & 1;
        r >>= 1;
        if r8 != 0 {
            // XOR positions 0, 4, 5, 6 (MSB-indexed: 0x80, 0x08, 0x04, 0x02)
            r ^= 0x8E;
        }
    }
    (r & 0x80) != 0
}

/// Generates all 24 Keccak-f[1600] round constants from scratch via FIPS 202 §3.2.5.
fn generate_round_constants() -> [u64; 24] {
    let mut rcs = [0u64; 24];
    for (ir, rc_out) in rcs.iter_mut().enumerate() {
        let mut rc = 0u64;
        for j in 0..=6usize {
            if fips202_rc_bit(j + 7 * ir) {
                rc |= 1u64 << ((1usize << j) - 1);
            }
        }
        *rc_out = rc;
    }
    rcs
}

/// Generates the 5x5 rotation offset table from FIPS 202 §3.2.2 Algorithm 2.
fn generate_rho_offsets() -> [[u32; 5]; 5] {
    let mut offsets = [[0u32; 5]; 5];
    let (mut x, mut y) = (1usize, 0usize);
    for t in 0..24usize {
        offsets[x][y] = (((t + 1) * (t + 2)) / 2 % 64) as u32;
        let next_x = y;
        let next_y = (2 * x + 3 * y) % 5;
        x = next_x;
        y = next_y;
    }
    offsets
}

/// Independent 2D-state pure-Rust NIST FIPS 202 `KECCAK-p[1600, 24]` reference
/// operating on a 200-byte little-endian state buffer.
pub fn keccak_f1600_ref_bytes(input: &[u8; 200]) -> [u8; 200] {
    let rcs = generate_round_constants();
    let rho = generate_rho_offsets();

    let mut a = [[0u64; 5]; 5];
    for y in 0..5usize {
        for x in 0..5usize {
            let base = 8 * (x + 5 * y);
            let mut lane = 0u64;
            for k in 0..8usize {
                lane |= u64::from(input[base + k]) << (8 * k);
            }
            a[x][y] = lane;
        }
    }

    for &rc in &rcs {
        // Theta (FIPS 202 §3.2.1)
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = a[x][0] ^ a[x][1] ^ a[x][2] ^ a[x][3] ^ a[x][4];
        }
        let mut d = [0u64; 5];
        for x in 0..5 {
            d[x] = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
        }
        for x in 0..5 {
            for y in 0..5 {
                a[x][y] ^= d[x];
            }
        }

        // Rho and Pi (FIPS 202 §§3.2.2–3.2.3)
        let mut b = [[0u64; 5]; 5];
        for x in 0..5 {
            for y in 0..5 {
                b[y][(2 * x + 3 * y) % 5] = a[x][y].rotate_left(rho[x][y]);
            }
        }

        // Chi (FIPS 202 §3.2.4)
        for x in 0..5 {
            for y in 0..5 {
                a[x][y] = b[x][y] ^ ((!b[(x + 1) % 5][y]) & b[(x + 2) % 5][y]);
            }
        }

        // Iota (FIPS 202 §3.2.5)
        a[0][0] ^= rc;
    }

    let mut out = [0u8; 200];
    for y in 0..5usize {
        for x in 0..5usize {
            let base = 8 * (x + 5 * y);
            let lane = a[x][y];
            for k in 0..8usize {
                out[base + k] = ((lane >> (8 * k)) & 0xFF) as u8;
            }
        }
    }
    out
}

/// Exact unbounded-integer EVM memory cost function `C_mem(words) = 3*words + floor(words^2 / 512)`.
pub fn evm_memory_cost_bigint(words: &BigUint) -> BigUint {
    let linear = words * 3u32;
    let quad = (words * words) / 512u32;
    linear + quad
}

/// Exact unbounded-integer oracle for `KECCAKF1600` (`0x21`) gas and post-execution `MSIZE`.
pub fn keccakf1600_gas_oracle(offset: &BigUint, old_mem_bytes: usize) -> (BigUint, BigUint) {
    assert_eq!(
        old_mem_bytes % 32,
        0,
        "EVM memory length must be word-aligned"
    );
    let end = offset + BigUint::from(200u32);
    let new_words = (&end + BigUint::from(31u32)) / BigUint::from(32u32);
    let old_words = BigUint::from(old_mem_bytes / 32);
    let (expansion, final_words) = if new_words > old_words {
        (
            evm_memory_cost_bigint(&new_words) - evm_memory_cost_bigint(&old_words),
            new_words,
        )
    } else {
        (BigUint::zero(), old_words)
    };
    let total_gas = BigUint::from(60u32) + expansion;
    let final_msize = final_words * 32u32;
    (total_gas, final_msize)
}
