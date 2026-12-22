#![forbid(unsafe_code)]

//! Soundness `P1.1` — Bounded Mathematical & Algebraic-Identity Verification for
//! `ethrex_crypto::u256_div` (Knuth Algorithm D + BN254 `Fr`/`Fq` Barrett Reduction) and
//! LEVM 256-Bit Arithmetic Opcodes (`DIV`, `MOD`, `SDIV`, `SMOD`, `ADDMOD`, `MULMOD`, `EXP`,
//! `CLZ`, `SIGNEXTEND`, `SHL`, `SHR`, `SAR`).
//!
//! Independently verifies production arithmetic kernels against:
//! 1. Our pure-Rust 512-bit schoolbook big-integer oracle (`BigUint512` restoring division),
//! 2. Exact algebraic identities (Euclid division, commutativity, distributivity, signed
//!    division invariants, exact bit-position `CLZ`), AND
//! 3. Independent `revm 43.0.3` (`SpecId::OSAKA`) execution on both outputs and exact gas costs.

use std::sync::Arc;

use bytes::Bytes;
use ethrex_common::types::{
    AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Transaction, TxKind,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash, u256_div};
use ethrex_levm::Environment;
use ethrex_levm::db::Database;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::errors::{DatabaseError, TxResult};
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::vm::{VM, VMType};
use ethrex_soundness_kani::{
    BN254_FQ, BN254_FR, BigUint512, SplitMix64, ref_add_mod_256, ref_clz_256, ref_div_rem_256,
    ref_exp_256, ref_mul_mod_256, ref_sar_256, ref_sdiv_256, ref_shl_256, ref_shr_256,
    ref_signextend_256, ref_smod_256,
};
use revm::context::{BlockEnv, CfgEnv, TxEnv};
use revm::context_interface::result::ExecutionResult;
use revm::database::CacheDB;
use revm::database_interface::EmptyDB;
use revm::primitives::{
    Address as RAddress, Bytes as RBytes, TxKind as RTxKind, U256 as RU256, hardfork::SpecId,
};
use revm::state::{AccountInfo as RAccountInfo, Bytecode as RBytecode};
use revm::{Context, ExecuteEvm, MainBuilder, MainContext};

/// Dense 256-bit boundary lattice targeting every limb boundary, shift boundary, sign boundary,
/// BN254 modulus neighborhood, and Knuth Algorithm D `div_3by2` / add-back corner case.
fn boundary_u256_lattice() -> Vec<U256> {
    let mut vals = vec![
        U256::zero(),
        U256::from(1u64),
        U256::from(2u64),
        U256::from(3u64),
        U256::from(7u64),
        U256::MAX,
        U256::MAX - U256::one(),
        U256::MAX - U256::from(2u64),
        BN254_FR,
        BN254_FR - U256::one(),
        BN254_FR + U256::one(),
        BN254_FQ,
        BN254_FQ - U256::one(),
        BN254_FQ + U256::one(),
        // Classic Knuth Algorithm D `u2 == d1` & add-back trigger patterns:
        U256([0, 0, 1u64 << 63, 0]),
        U256([u64::MAX, u64::MAX, (1u64 << 63) - 1, 0]),
        U256([0, 0, 0, 1u64 << 63]),
        U256([u64::MAX, u64::MAX, u64::MAX, (1u64 << 63) - 1]),
        U256([1, 0, 0, 1u64 << 63]),
        U256([u64::MAX, 0, 0, 1u64 << 63]),
        U256([0, u64::MAX, u64::MAX, 0]),
        U256([1, u64::MAX, 0, 0]),
        U256([u64::MAX, 1, 0, 0]),
        U256([0, 1, 0, 0]),
        U256([0, 0, 1, 0]),
        U256([0, 0, 0, 1]),
    ];
    for shift in [
        32usize, 63, 64, 65, 127, 128, 129, 191, 192, 193, 253, 254, 255,
    ] {
        let p = U256::one() << shift;
        vals.push(p);
        vals.push(p - U256::one());
        if p < U256::MAX {
            vals.push(p + U256::one());
        }
    }
    vals.sort();
    vals.dedup();
    vals
}

/// Tracks Knuth Algorithm D branch hits independently from `(a, b)` so we verify non-vacuously
/// that our test vectors exercise all 3 rare Knuth-D branches:
/// 1. `div_3by2` `u2 == d1` selecting `q = u64::MAX`,
/// 2. `div_3by2` `u2 == d1` with `borrow && !carry` selecting `q = u64::MAX - 1`, and
/// 3. Outer Knuth-D add-back (`rem` negative after `q_hat * divisor` subtraction).
#[derive(Default)]
struct KnuthBranchWitness {
    u2_eq_d1_max: usize,
    u2_eq_d1_max_minus_1: usize,
    outer_add_back: usize,
}

fn record_knuth_d_branches(a: U256, b: U256, w: &mut KnuthBranchWitness) {
    let n = (0..4usize)
        .rev()
        .find(|&i| b.0[i] != 0)
        .map_or(0, |i| i + 1);
    let m_len = (0..4usize)
        .rev()
        .find(|&i| a.0[i] != 0)
        .map_or(0, |i| i + 1);
    if n < 2 || m_len < n {
        return;
    }
    let shift = b.0[n - 1].leading_zeros();
    let mut d = [0u64; 4];
    let mut u = [0u64; 5];
    if shift == 0 {
        d[..n].copy_from_slice(&b.0[..n]);
        u[..m_len].copy_from_slice(&a.0[..m_len]);
    } else {
        for i in (1..n).rev() {
            d[i] = (b.0[i] << shift) | (b.0[i - 1] >> (64 - shift));
        }
        d[0] = b.0[0] << shift;
        u[m_len] = a.0[m_len - 1] >> (64 - shift);
        for i in (1..m_len).rev() {
            u[i] = (a.0[i] << shift) | (a.0[i - 1] >> (64 - shift));
        }
        u[0] = a.0[0] << shift;
    }
    let d1 = d[n - 1];
    let d0 = d[n - 2];
    for j in (0..=(m_len - n)).rev() {
        let u2 = u[j + n];
        let u1 = u[j + n - 1];
        let u0 = u[j + n - 2];
        // Mirror production `u256_div.rs:206-212` exact `u2 == d1 && u1 == d0` bypass so
        // `div_3by2` branch attribution matches production 1:1.
        if u2 == d1 && u1 == d0 {
            let mut borrow = 0u128;
            for i in 0..n {
                let p = u128::from(u64::MAX) * u128::from(d[i]) + borrow;
                let sub = p as u64;
                let hi = p >> 64;
                let (diff, b1) = u[j + i].overflowing_sub(sub);
                u[j + i] = diff;
                borrow = hi + u128::from(b1);
            }
            u[j + n] = u[j + n].wrapping_sub(borrow as u64);
            continue;
        }
        let q_hat = if u2 == d1 {
            // Exact `div_3by2` `u2 == d1` condition:
            let (r1, carry) = u1.overflowing_add(d1);
            if !carry {
                let prod = u128::from(u64::MAX) * u128::from(d0);
                let rhs = (u128::from(r1) << 64) | u128::from(u0);
                if prod > rhs {
                    w.u2_eq_d1_max_minus_1 += 1;
                    u64::MAX - 1
                } else {
                    w.u2_eq_d1_max += 1;
                    u64::MAX
                }
            } else {
                w.u2_eq_d1_max += 1;
                u64::MAX
            }
        } else {
            let num = (u128::from(u2) << 64) | u128::from(u1);
            let mut q = (num / u128::from(d1)) as u64;
            let mut r = (num % u128::from(d1)) as u64;
            while u128::from(q) * u128::from(d0) > ((u128::from(r) << 64) | u128::from(u0)) {
                q -= 1;
                let (nr, ov) = r.overflowing_add(d1);
                r = nr;
                if ov {
                    break;
                }
            }
            q
        };
        // Subtract `q_hat * d[0..n]` from `u[j..=j+n]` to detect exact outer add-back!
        let mut borrow = 0u128;
        for i in 0..n {
            let p = u128::from(q_hat) * u128::from(d[i]) + borrow;
            let sub = p as u64;
            let hi = p >> 64;
            let (diff, b1) = u[j + i].overflowing_sub(sub);
            u[j + i] = diff;
            borrow = hi + u128::from(b1);
        }
        let (top_diff, final_borrow) = u[j + n].overflowing_sub(borrow as u64);
        u[j + n] = top_diff;
        if final_borrow {
            w.outer_add_back += 1;
            let mut carry = 0u128;
            for i in 0..n {
                let s = u128::from(u[j + i]) + u128::from(d[i]) + carry;
                u[j + i] = s as u64;
                carry = s >> 64;
            }
            u[j + n] = u[j + n].wrapping_add(carry as u64);
        }
    }
}

fn check_div_rem_pair(a: U256, b: U256, witness: &mut KnuthBranchWitness) {
    record_knuth_d_branches(a, b, witness);
    let q = u256_div::div(a, b);
    let r = u256_div::rem(a, b);
    let (ref_q, ref_r) = ref_div_rem_256(a, b);
    assert_eq!(q, ref_q, "u256_div::div mismatch for a={a:#x}, b={b:#x}");
    assert_eq!(r, ref_r, "u256_div::rem mismatch for a={a:#x}, b={b:#x}");
    if b.is_zero() {
        assert_eq!(q, U256::zero(), "div by 0 must be 0");
        assert_eq!(r, U256::zero(), "rem by 0 must be 0");
    } else {
        assert!(r < b, "remainder {r:#x} must be < divisor {b:#x}");
        let prod = BigUint512::mul_u256(q, b);
        let (reconstructed, overflow) = prod.add_overflowing(&BigUint512::from_u256(r));
        assert!(!overflow, "Euclid identity overflowed 512 bits");
        assert!(
            reconstructed.fits_u256(),
            "Euclid identity q*b+r exceeded 256 bits for a={a:#x}, b={b:#x}"
        );
        assert_eq!(
            reconstructed.low_u256(),
            a,
            "Euclid identity q*b+r != a for a={a:#x}, b={b:#x}"
        );
    }
}

/// 1. Exhaustive boundary Cartesian product + adversarial Knuth Algorithm D `div_3by2` / add-back
///    verification of `ethrex_crypto::u256_div::{div, rem}` against exact restoring binary division
///    and the 512-bit Euclid identity `q * b + r == a && r < b`.
#[test]
fn u256_div_rem_exhaustive_boundaries_and_euclid_identity() {
    // Independent known-answer checks on `BigUint512::mul_u256` itself (guards against common-mode
    // schoolbook multiplication errors vs production `mul_4x4`!):
    //   1) (2^256 - 1)^2 == 2^512 - 2^257 + 1 == low: 1, high: 2^256 - 2
    let max_sq = BigUint512::mul_u256(U256::MAX, U256::MAX);
    assert_eq!(max_sq.low_u256(), U256::one());
    assert_eq!(max_sq.high_u256(), U256::MAX - U256::one());
    //   2) (2^128 + 1) * (2^128 - 1) == 2^256 - 1 (high == 0, low == U256::MAX)
    let p128 = U256::one() << 128usize;
    let diff_sq = BigUint512::mul_u256(p128 + U256::one(), p128 - U256::one());
    assert_eq!(diff_sq.low_u256(), U256::MAX);
    assert_eq!(diff_sq.high_u256(), U256::zero());
    //   3) Curve25519 identity: (2^255 - 1)^2 mod (2^255 - 19) == 18^2 == 324!
    let p255 = U256::one() << 255usize;
    assert_eq!(
        ref_mul_mod_256(
            p255 - U256::one(),
            p255 - U256::one(),
            p255 - U256::from(19u64)
        ),
        U256::from(324u64)
    );

    let lattice = boundary_u256_lattice();
    assert!(
        lattice.len() >= 55,
        "boundary lattice should cover >= 55 distinct limb/sign/Knuth corners"
    );

    let mut witness = KnuthBranchWitness::default();

    // Exhaustive Cartesian product over the 56-element boundary lattice (3,136 pairs).
    for &a in &lattice {
        for &b in &lattice {
            check_div_rem_pair(a, b, &mut witness);
        }
    }

    // Dedicated isolated witness for the equal-width `a < b` add-back vector `(2^128, 2^128 + 1)`
    // so restoring an `a < b` shortcut fails this assertion directly!
    let mut eq_width_witness = KnuthBranchWitness::default();
    check_div_rem_pair(
        U256::one() << 128usize,
        (U256::one() << 128usize) + U256::one(),
        &mut eq_width_witness,
    );
    assert_eq!(
        eq_width_witness.outer_add_back, 1,
        "equal-width (2^128, 2^128 + 1) must trigger exactly 1 outer Knuth-D add-back!"
    );

    // Targeted Knuth Algorithm D `u2 == d1` (both `q = u64::MAX` and `q = u64::MAX - 1`) and
    // classic 3-limb/4-limb add-back triggers (incl. equal-width `a < b` add-back `2^128 / (2^128+1)`!):
    let knuth_adversarial: [(U256, U256); 10] = [
        // Equal-width `a < b` outer add-back trigger (`2^128` / `2^128 + 1`):
        (
            U256::one() << 128usize,
            (U256::one() << 128usize) + U256::one(),
        ),
        // Exact `u2 == d1` with `borrow && !carry` -> `q_hat = u64::MAX - 1`!
        (
            U256([0, 0, 0, 1u64 << 63]),
            U256([1, u64::MAX, 1u64 << 63, 0]),
        ),
        // `u2 == d1` with carry -> `q_hat = u64::MAX`
        (
            U256([0, 0, u64::MAX - 1, 1u64 << 63]),
            U256([u64::MAX, u64::MAX, 1u64 << 63, 0]),
        ),
        // `u2 == d1` with carry -> `q_hat = u64::MAX`
        (
            U256([u64::MAX, u64::MAX, u64::MAX - 1, 1u64 << 63]),
            U256([1, u64::MAX, 1u64 << 63, 0]),
        ),
        // 4-limb divisor just above 2^192
        (U256::MAX, U256([1, 0, 0, 1])),
        // 3-limb divisor just above 2^128
        (U256::MAX, U256([u64::MAX, 0, 1, 0])),
        // 2-limb divisor just above 2^64
        (U256::MAX, U256([u64::MAX, 1, 0, 0])),
        // 1-limb divisor u64::MAX
        (U256::MAX, U256([u64::MAX, 0, 0, 0])),
        // Exact multiple where remainder == 0 across 4 limbs
        (
            BigUint512::mul_u256(U256([0x1234_5678, 0x9abc_def0, 1, 0]), U256([7, 3, 0, 0]))
                .low_u256(),
            U256([0x1234_5678, 0x9abc_def0, 1, 0]),
        ),
        // One less than exact multiple (remainder == divisor - 1)
        (
            BigUint512::mul_u256(U256([0x1234_5678, 0x9abc_def0, 1, 0]), U256([7, 3, 0, 0]))
                .low_u256()
                - U256::one(),
            U256([0x1234_5678, 0x9abc_def0, 1, 0]),
        ),
    ];
    for (a, b) in knuth_adversarial {
        check_div_rem_pair(a, b, &mut witness);
    }

    // Non-vacuity proof: all 3 rare Knuth Algorithm D branches MUST have been exercised!
    assert!(
        witness.u2_eq_d1_max >= 1,
        "Knuth-D `u2 == d1 -> u64::MAX` branch was never hit!"
    );
    assert!(
        witness.u2_eq_d1_max_minus_1 >= 1,
        "Knuth-D `u2 == d1 -> u64::MAX - 1` (borrow && !carry) branch was never hit!"
    );
    assert!(
        witness.outer_add_back >= 1,
        "Knuth-D outer add-back branch was never hit!"
    );

    // 4,096 deterministic seeded pairs spanning all (num_limbs_a, num_limbs_b) combinations (1..=4).
    let mut rng = SplitMix64::new(0x5031_5f31_4449_5631);
    for i in 0..4096usize {
        let a_limbs = (i % 4) + 1;
        let b_limbs = ((i / 4) % 4) + 1;
        let mut a_arr = [0u64; 4];
        let mut b_arr = [0u64; 4];
        for slot in a_arr.iter_mut().take(a_limbs) {
            *slot = rng.next_u64();
        }
        for slot in b_arr.iter_mut().take(b_limbs) {
            *slot = rng.next_u64();
        }
        check_div_rem_pair(U256(a_arr), U256(b_arr), &mut witness);
    }
}

/// 2. Exact 512-bit verification of `ethrex_crypto::u256_div::{add_mod, mul_mod}`, explicitly
///    exercising BN254 `Fr`/`Fq` Barrett reduction (`barrett_mul_mod_bn254`) across reduced &
///    unreduced inputs (`0..=U256::MAX`), the `ruint 1.21.0` `MULMOD` regression guard, and
///    general Knuth-D `ADDMOD`/`MULMOD` algebraic identities (commutativity & distributivity).
#[test]
fn u256_addmod_mulmod_and_bn254_barrett_exact_512bit_oracle() {
    // Classic `ruint 1.21.0` MULMOD soundness bug regression guard:
    // `(2^255 * (2^256 - 1)) % (2^255 - 1) == 1`!
    let pow255 = U256::one() << 255usize;
    let ruint_res = u256_div::mul_mod(pow255, U256::MAX, pow255 - U256::one());
    assert_eq!(ruint_res, U256::one());
    assert_eq!(
        ruint_res,
        ref_mul_mod_256(pow255, U256::MAX, pow255 - U256::one())
    );

    // Part A: Exhaustive BN254 `Fr` & `Fq` Barrett reduction boundary gauntlet (covering reduced,
    // `m-1`, `m`, `m+1`, `2m`, `3m`, `4m`, `2^255`, `U256::MAX` — triggering the loop reduction
    // AND both `borrow == true` and `borrow == false` final conditional subtractions!).
    for m in [BN254_FR, BN254_FQ] {
        let two_m = m + m;
        let three_m = two_m + m;
        let four_m = three_m + m; // 4 * m < 2^256 since m < 0.757 * 2^254 < 2^254
        let bn_corners = [
            U256::zero(),
            U256::one(),
            U256::from(2u64),
            m - U256::from(2u64),
            m - U256::one(),
            m,
            m + U256::one(),
            two_m - U256::one(),
            two_m,
            two_m + U256::one(),
            three_m - U256::one(),
            three_m,
            four_m - U256::one(),
            four_m,
            pow255 - U256::one(),
            pow255,
            U256::MAX - U256::one(),
            U256::MAX,
        ];
        for &a in &bn_corners {
            for &b in &bn_corners {
                let got_mul = u256_div::mul_mod(a, b, m);
                let ref_mul = ref_mul_mod_256(a, b, m);
                assert_eq!(
                    got_mul, ref_mul,
                    "BN254 Barrett mul_mod mismatch for a={a:#x}, b={b:#x}, m={m:#x}"
                );
                assert!(got_mul < m);

                let got_add = u256_div::add_mod(a, b, m);
                let ref_add = ref_add_mod_256(a, b, m);
                assert_eq!(
                    got_add, ref_add,
                    "BN254 add_mod mismatch for a={a:#x}, b={b:#x}, m={m:#x}"
                );
                assert!(got_add < m);
            }
        }

        // 2,048 seeded BN254 pairs (mix of reduced `< m` and full-width `0..=U256::MAX`) per modulus.
        let mut rng = SplitMix64::new(0x424e_3235_3400_0000 ^ m.0[0]);
        for i in 0..2048usize {
            let mut a = rng.next_u256();
            let mut b = rng.next_u256();
            if i % 2 == 0 {
                a = u256_div::rem(a, m);
                b = u256_div::rem(b, m);
            }
            let got = u256_div::mul_mod(a, b, m);
            let expected = ref_mul_mod_256(a, b, m);
            assert_eq!(
                got, expected,
                "seeded BN254 Barrett mul_mod mismatch at i={i}: a={a:#x}, b={b:#x}, m={m:#x}"
            );
            assert_eq!(got, u256_div::mul_mod(b, a, m), "mul_mod commutativity");
        }
    }

    // Part B: General Knuth-D `add_mod` & `mul_mod` boundary matrix across critical moduli.
    let critical_moduli = [
        U256::zero(),
        U256::one(),
        U256::from(2u64),
        U256::from(u64::MAX),
        U256::one() << 64usize,
        (U256::one() << 64usize) + U256::one(),
        (U256::one() << 128usize) - U256::one(),
        U256::one() << 128usize,
        (U256::one() << 128usize) + U256::one(),
        (U256::one() << 192usize) - U256::one(),
        U256::one() << 192usize,
        (U256::one() << 192usize) + U256::one(),
        pow255 - U256::one(),
        pow255,
        pow255 + U256::one(),
        // Same top limb as BN254 (`0x3064_4e72_e131_a029`) but NOT `Fr` or `Fq` -> must fall
        // through to Knuth D without touching Barrett!
        U256([0x1111_2222_3333_4444, 0, 0, BN254_FR.0[3]]),
        U256::MAX - U256::one(),
        U256::MAX,
    ];
    let operand_corners = [
        U256::zero(),
        U256::one(),
        U256::from(u64::MAX),
        U256::one() << 64usize,
        U256::one() << 128usize,
        U256::one() << 192usize,
        pow255 - U256::one(),
        pow255,
        U256::MAX - U256::one(),
        U256::MAX,
    ];
    for &m in &critical_moduli {
        for &a in &operand_corners {
            for &b in &operand_corners {
                let got_add = u256_div::add_mod(a, b, m);
                let ref_add = ref_add_mod_256(a, b, m);
                assert_eq!(got_add, ref_add, "add_mod({a:#x}, {b:#x}, {m:#x})");
                let got_mul = u256_div::mul_mod(a, b, m);
                let ref_mul = ref_mul_mod_256(a, b, m);
                assert_eq!(got_mul, ref_mul, "mul_mod({a:#x}, {b:#x}, {m:#x})");
                if m.is_zero() {
                    assert_eq!(got_add, U256::zero());
                    assert_eq!(got_mul, U256::zero());
                } else {
                    assert!(got_add < m);
                    assert!(got_mul < m);
                }
            }
        }
    }

    // Part C: 2,048 seeded triples checking exact 512-bit parity + commutativity + distributivity!
    let mut rng = SplitMix64::new(0x4d55_4c4d_4f44_5031);
    for i in 0..2048usize {
        let a = rng.next_u256();
        let b = rng.next_u256();
        let c = rng.next_u256();
        let m_limbs = (i % 4) + 1;
        let mut m_arr = [0u64; 4];
        for slot in m_arr.iter_mut().take(m_limbs) {
            *slot = rng.next_u64();
        }
        let m = U256(m_arr);
        let am = u256_div::add_mod(a, b, m);
        let mm = u256_div::mul_mod(a, b, m);
        assert_eq!(am, ref_add_mod_256(a, b, m), "seeded add_mod i={i}");
        assert_eq!(mm, ref_mul_mod_256(a, b, m), "seeded mul_mod i={i}");
        assert_eq!(am, u256_div::add_mod(b, a, m), "add_mod commutativity");
        assert_eq!(mm, u256_div::mul_mod(b, a, m), "mul_mod commutativity");
        // Distributivity: a * (b + c) ≡ a*b + a*c (mod m)
        let lhs = u256_div::mul_mod(a, u256_div::add_mod(b, c, m), m);
        let rhs = u256_div::add_mod(u256_div::mul_mod(a, b, m), u256_div::mul_mod(a, c, m), m);
        assert_eq!(lhs, rhs, "mul_mod/add_mod distributivity failed at i={i}");
    }
}

// ---------------------------------------------------------------------------
// Dual-engine (LEVM Osaka vs `revm 43.0.3` Osaka) bytecode runner for Test 3
// ---------------------------------------------------------------------------

struct SingleCodeDb {
    sender: Address,
    contract: Address,
    code: Code,
}

impl Database for SingleCodeDb {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        if address == self.sender {
            Ok(AccountState {
                nonce: 0,
                balance: U256::from(10u128.pow(20)),
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            })
        } else if address == self.contract {
            Ok(AccountState {
                nonce: 1,
                balance: U256::zero(),
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash: self.code.hash,
            })
        } else {
            Ok(AccountState::default())
        }
    }

    fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
        Ok(U256::zero())
    }

    fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
        Ok(H256::zero())
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(ChainConfig::default())
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        if code_hash == self.code.hash {
            Ok(self.code.clone())
        } else {
            Ok(Code::default())
        }
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        let length = if code_hash == self.code.hash {
            self.code.len() as u64
        } else {
            0
        };
        Ok(CodeMetadata { length })
    }
}

fn push32(buf: &mut Vec<u8>, v: U256) {
    buf.push(0x7f); // PUSH32
    buf.extend_from_slice(&v.to_big_endian());
}

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.push(0x61); // PUSH2
    buf.extend_from_slice(&v.to_be_bytes());
}

/// Executes `bytecode` on BOTH LEVM (`Fork::Osaka`) and `revm 43.0.3` (`SpecId::OSAKA`),
/// asserting exact `Success`, bit-identical `gas_used`, and bit-identical 32-byte output words.
fn exec_and_compare_words_osaka(label: &str, bytecode: &[u8], expected_words: &[U256]) {
    let sender = Address::from_low_u64_be(0x1010);
    let contract = Address::from_low_u64_be(0x2020);
    let gas_limit = 16_000_000u64;
    let code_hash = H256(keccak_hash(bytecode));
    let code = Code::from_bytecode_unchecked(Bytes::copy_from_slice(bytecode), code_hash);

    // 1. LEVM Osaka execution
    let store = Arc::new(SingleCodeDb {
        sender,
        contract,
        code,
    });
    let mut db = GeneralizedDatabase::new(store);
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: U256::from(0u64),
        max_fee_per_gas: U256::from(1u64),
        gas_limit,
        to: TxKind::Call(contract),
        value: U256::zero(),
        data: Bytes::new(),
        ..Default::default()
    });
    let mut env = Environment {
        origin: sender,
        gas_limit,
        block_gas_limit: 30_000_000,
        block_number: 22_000_000,
        chain_id: U256::from(1u64),
        base_fee_per_gas: U256::from(1u64),
        tx_max_fee_per_gas: Some(U256::from(1u64)),
        gas_price: U256::from(1u64),
        ..Default::default()
    };
    env.config.fork = Fork::Osaka;
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .unwrap_or_else(|e| panic!("{label}: LEVM VM::new: {e:?}"));
    vm.debug_mode.enabled = false;
    let report = vm
        .execute()
        .unwrap_or_else(|e| panic!("{label}: LEVM execute: {e:?}"));
    assert_eq!(
        report.result,
        TxResult::Success,
        "{label}: LEVM did not succeed: {:?}",
        report.result
    );

    // 2. Independent `revm 43.0.3` Osaka execution
    let mut rdb = CacheDB::new(EmptyDB::default());
    let rsender = RAddress::from_slice(sender.as_bytes());
    let rcontract = RAddress::from_slice(contract.as_bytes());
    rdb.insert_account_info(
        rsender,
        RAccountInfo {
            balance: RU256::from(10u128.pow(20)),
            nonce: 0,
            ..Default::default()
        },
    );
    let rcode = RBytecode::new_raw(RBytes::copy_from_slice(bytecode));
    rdb.insert_account_info(
        rcontract,
        RAccountInfo {
            balance: RU256::ZERO,
            nonce: 1,
            code_hash: rcode.hash_slow(),
            code: Some(rcode),
            account_id: None,
        },
    );
    let mut cfg = CfgEnv::new_with_spec(SpecId::OSAKA);
    cfg.chain_id = 1;
    let block_env = BlockEnv {
        number: RU256::from(22_000_000u64),
        gas_limit: 30_000_000,
        basefee: 1,
        ..Default::default()
    };
    let revm_tx = TxEnv {
        tx_type: 2,
        caller: rsender,
        gas_limit,
        gas_price: 1,
        gas_priority_fee: Some(0),
        kind: RTxKind::Call(rcontract),
        nonce: 0,
        chain_id: Some(1),
        ..Default::default()
    };
    let mut revm_evm = Context::mainnet()
        .with_db(rdb)
        .with_cfg(cfg)
        .with_block(block_env)
        .build_mainnet();
    let revm_res = revm_evm
        .transact_one(revm_tx)
        .unwrap_or_else(|e| panic!("{label}: revm transact_one: {e:?}"));
    let (revm_gas, revm_output) = match revm_res {
        ExecutionResult::Success { gas, output, .. } => (gas.tx_gas_used(), output.into_data()),
        other => panic!("{label}: revm did not succeed: {other:?}"),
    };

    assert_eq!(
        report.gas_used, revm_gas,
        "{label}: LEVM vs revm gas_used diverged!"
    );
    assert_eq!(
        report.output.as_ref(),
        revm_output.as_ref(),
        "{label}: LEVM vs revm return bytes diverged!"
    );
    assert_eq!(
        report.output.len(),
        expected_words.len() * 32,
        "{label}: output length mismatch"
    );
    for (idx, &expected) in expected_words.iter().enumerate() {
        let got = U256::from_big_endian(&report.output[idx * 32..(idx + 1) * 32]);
        assert_eq!(
            got, expected,
            "{label}: word[{idx}] diverged from pure-Rust independent oracle (got={got:#x}, expected={expected:#x})"
        );
    }
}

/// 3. Three-way verification (`LEVM Osaka ≡ revm 43.0.3 Osaka ≡ Independent Pure-Rust Oracle`)
///    for ALL 257 canonical `CLZ` bit positions, exhaustive signed `SDIV`/`SMOD` boundaries
///    (incl. `MIN / -1 == MIN`), `EXP` (incl. EIP-160 dynamic gas), `SIGNEXTEND`, `SHL`, `SHR`,
///    `SAR`, `DIV`, `MOD`, `ADDMOD`, and `MULMOD`.
#[test]
fn levm_arithmetic_opcodes_vs_independent_oracle_and_revm() {
    // 3a. EXHAUSTIVE EIP-7939 `CLZ` (`0x1e`) across EVERY single bit position `0..256`!
    {
        let mut inputs = vec![U256::zero()];
        for k in 0..256usize {
            let bit = U256::one() << k;
            inputs.push(bit);
            if k > 0 {
                inputs.push(bit | U256::one());
            }
            if k < 255 {
                inputs.push((U256::one() << (k + 1)) - U256::one());
            }
        }
        inputs.push(U256::MAX);
        // Batch into chunks of 128 words so each contract stays well under 24 KiB.
        for (chunk_idx, chunk) in inputs.chunks(128).enumerate() {
            let mut code = Vec::new();
            let mut expected = Vec::with_capacity(chunk.len());
            for (i, &x) in chunk.iter().enumerate() {
                push32(&mut code, x);
                code.push(0x1e); // CLZ
                push_u16(&mut code, (i * 32) as u16);
                code.push(0x52); // MSTORE
                expected.push(ref_clz_256(x));
            }
            push_u16(&mut code, (chunk.len() * 32) as u16);
            code.push(0x5f); // PUSH0
            code.push(0xf3); // RETURN
            exec_and_compare_words_osaka(
                &format!("clz_exhaustive_chunk_{chunk_idx}"),
                &code,
                &expected,
            );
        }
    }

    // 3b. Exhaustive signed `SDIV` (`0x05`) & `SMOD` (`0x07`) boundary matrix!
    {
        let min_i256 = U256::one() << 255usize;
        let max_i256 = min_i256 - U256::one();
        let neg = |x: U256| U256::zero().overflowing_sub(x).0;
        let signed_corners = [
            U256::zero(),
            U256::one(),
            U256::from(2u64),
            U256::from(7u64),
            neg(U256::one()),      // -1
            neg(U256::from(2u64)), // -2
            neg(U256::from(7u64)), // -7
            min_i256,              // -2^255 (MIN)
            min_i256 + U256::one(),
            max_i256, // 2^255 - 1 (MAX)
            max_i256 - U256::one(),
            U256::one() << 64usize,
            neg(U256::one() << 64usize),
            U256::one() << 128usize,
            neg(U256::one() << 128usize),
            U256::one() << 192usize,
            neg(U256::one() << 192usize),
        ];
        // Direct algebraic self-check on reference oracle: MIN / -1 == MIN, MIN % -1 == 0!
        assert_eq!(ref_sdiv_256(min_i256, U256::MAX), min_i256);
        assert_eq!(ref_smod_256(min_i256, U256::MAX), U256::zero());

        let mut pairs = Vec::with_capacity(signed_corners.len() * signed_corners.len());
        for &a in &signed_corners {
            for &b in &signed_corners {
                pairs.push((a, b));
            }
        }
        for (chunk_idx, chunk) in pairs.chunks(64).enumerate() {
            let mut code = Vec::new();
            let mut expected = Vec::with_capacity(chunk.len() * 2);
            for (i, &(a, b)) in chunk.iter().enumerate() {
                // SDIV(a, b): push b then a -> top is a, second is b
                push32(&mut code, b);
                push32(&mut code, a);
                code.push(0x05); // SDIV
                push_u16(&mut code, (i * 64) as u16);
                code.push(0x52); // MSTORE

                // SMOD(a, b)
                push32(&mut code, b);
                push32(&mut code, a);
                code.push(0x07); // SMOD
                push_u16(&mut code, (i * 64 + 32) as u16);
                code.push(0x52); // MSTORE

                let q = ref_sdiv_256(a, b);
                let r = ref_smod_256(a, b);
                if !b.is_zero() {
                    // Signed Euclid identity mod 2^256: q * b + r == a (mod 2^256)
                    let qb = BigUint512::mul_u256(q, b).low_u256();
                    assert_eq!(
                        qb.overflowing_add(r).0,
                        a,
                        "signed Euclid identity failed for a={a:#x}, b={b:#x}"
                    );
                    if !r.is_zero() {
                        assert_eq!(
                            r.bit(255),
                            a.bit(255),
                            "SMOD remainder sign must match dividend sign"
                        );
                    }
                }
                expected.push(q);
                expected.push(r);
            }
            push_u16(&mut code, (chunk.len() * 64) as u16);
            code.push(0x5f);
            code.push(0xf3);
            exec_and_compare_words_osaka(&format!("sdiv_smod_chunk_{chunk_idx}"), &code, &expected);
        }
    }

    // 3c. `EXP` (`0x0a`) exhaustive 33-width EIP-160 dynamic gas matrix (EVERY exponent byte-width
    //     `0..=32` plus edge bases `0`, `1`, `2`, `3`, `U256::MAX`, `BN254_FR`, each in its OWN
    //     isolated tx so compensating gas errors can NEVER hide!).
    {
        let mut exp_cases: Vec<(U256, U256)> = vec![
            (U256::zero(), U256::zero()), // 0^0 == 1 (width 0)
            (U256::zero(), U256::one()),  // width 1
            (U256::zero(), U256::MAX),    // width 32
            (U256::one(), U256::zero()),
            (U256::one(), U256::MAX),
            (U256::from(2u64), U256::from(255u64)),
            (U256::from(2u64), U256::from(256u64)), // wraps to 0
            (U256::MAX, U256::from(2u64)),
            (U256::MAX, U256::from(3u64)),
            (U256::MAX, U256::MAX),
            (BN254_FR, BN254_FQ),
        ];
        // Add EVERY single EIP-160 exponent byte-width `1..=32` (`2^(8*(w-1))` and `(2^(8*w))-1` boundary)!
        for width in 1..=32usize {
            let exp = U256::one() << ((width - 1) * 8);
            exp_cases.push((U256::from(3u64 + (width as u64)), exp));
        }
        for (i, &(base, exp)) in exp_cases.iter().enumerate() {
            let mut code = Vec::new();
            push32(&mut code, exp);
            push32(&mut code, base);
            code.push(0x0a); // EXP
            code.push(0x5f); // PUSH0
            code.push(0x52); // MSTORE
            push_u16(&mut code, 32);
            code.push(0x5f);
            code.push(0xf3);
            exec_and_compare_words_osaka(
                &format!("exp_isolated_eip160_case_{i}"),
                &code,
                &[ref_exp_256(base, exp)],
            );
        }
    }

    // 3d. `SIGNEXTEND`, `SHL`, `SHR`, `SAR`, `DIV`, `MOD`, `ADDMOD`, `MULMOD` boundary + seeded!
    {
        let mut rng = SplitMix64::new(0x5348_4946_545f_5031);
        let mut code = Vec::new();
        let mut expected = Vec::new();
        let mut slot = 0usize;

        // SIGNEXTEND across byte_idx in {0, 1, 7, 15, 30, 31, 32, U256::MAX}
        for &b_idx in &[
            U256::zero(),
            U256::one(),
            U256::from(7u64),
            U256::from(15u64),
            U256::from(30u64),
            U256::from(31u64),
            U256::from(32u64),
            U256::MAX,
        ] {
            for &x in &[
                U256::from(0x7fu64),
                U256::from(0x80u64),
                U256::from(0x8000u64),
                U256::one() << 255usize,
                U256::MAX,
                rng.next_u256(),
            ] {
                push32(&mut code, x);
                push32(&mut code, b_idx);
                code.push(0x0b); // SIGNEXTEND
                push_u16(&mut code, (slot * 32) as u16);
                code.push(0x52);
                expected.push(ref_signextend_256(b_idx, x));
                slot += 1;
            }
        }

        // SHL / SHR / SAR across shift in {0, 1, 63, 64, 127, 128, 191, 255, 256, U256::MAX}
        for &s in &[
            U256::zero(),
            U256::one(),
            U256::from(63u64),
            U256::from(64u64),
            U256::from(127u64),
            U256::from(128u64),
            U256::from(191u64),
            U256::from(255u64),
            U256::from(256u64),
            U256::MAX,
        ] {
            let val = if s.low_u64().is_multiple_of(2) {
                rng.next_u256() | (U256::one() << 255usize)
            } else {
                rng.next_u256() & !(U256::one() << 255usize)
            };
            for (op, exp_val) in [
                (0x1bu8, ref_shl_256(s, val)),
                (0x1cu8, ref_shr_256(s, val)),
                (0x1du8, ref_sar_256(s, val)),
            ] {
                push32(&mut code, val);
                push32(&mut code, s);
                code.push(op);
                push_u16(&mut code, (slot * 32) as u16);
                code.push(0x52);
                expected.push(exp_val);
                slot += 1;
            }
        }

        // Unsigned DIV (`0x04`) & MOD (`0x06`) three-way EVM verification (incl. div-by-0 & Knuth-D!)
        for (a, b) in [
            (U256::MAX, U256::zero()),
            (U256::zero(), U256::MAX),
            (U256::MAX, U256::one()),
            (U256::MAX, U256::MAX),
            (
                U256([0, 0, 0, 1u64 << 63]),
                U256([1, u64::MAX, 1u64 << 63, 0]),
            ),
            (BN254_FQ, BN254_FR),
            (rng.next_u256(), rng.next_u256()),
        ] {
            let (exp_q, exp_r) = ref_div_rem_256(a, b);
            push32(&mut code, b);
            push32(&mut code, a);
            code.push(0x04); // DIV
            push_u16(&mut code, (slot * 32) as u16);
            code.push(0x52);
            expected.push(exp_q);
            slot += 1;

            push32(&mut code, b);
            push32(&mut code, a);
            code.push(0x06); // MOD
            push_u16(&mut code, (slot * 32) as u16);
            code.push(0x52);
            expected.push(exp_r);
            slot += 1;
        }

        // ADDMOD & MULMOD in EVM (incl. BN254 Fr/Fq & ruint regression & m=0!)
        for (a, b, m) in [
            (
                U256::one() << 255usize,
                U256::MAX,
                (U256::one() << 255usize) - U256::one(),
            ),
            (U256::MAX, U256::MAX, BN254_FR),
            (U256::MAX, U256::MAX, BN254_FQ),
            (BN254_FR - U256::one(), BN254_FR - U256::one(), BN254_FR),
            (U256::MAX, U256::MAX, U256::zero()),
            (rng.next_u256(), rng.next_u256(), rng.next_u256()),
        ] {
            push32(&mut code, m);
            push32(&mut code, b);
            push32(&mut code, a);
            code.push(0x08); // ADDMOD
            push_u16(&mut code, (slot * 32) as u16);
            code.push(0x52);
            expected.push(ref_add_mod_256(a, b, m));
            slot += 1;

            push32(&mut code, m);
            push32(&mut code, b);
            push32(&mut code, a);
            code.push(0x09); // MULMOD
            push_u16(&mut code, (slot * 32) as u16);
            code.push(0x52);
            expected.push(ref_mul_mod_256(a, b, m));
            slot += 1;
        }

        push_u16(&mut code, (slot * 32) as u16);
        code.push(0x5f);
        code.push(0xf3);
        exec_and_compare_words_osaka("signextend_shifts_addmod_mulmod", &code, &expected);
    }
}
