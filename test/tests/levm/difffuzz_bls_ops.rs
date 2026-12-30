//! Differential fuzzing of the EIP-2537 precompiles other than the pairing check: G1ADD (0x0b),
//! G1MSM (0x0c), G2ADD (0x0d), G2MSM (0x0e), MAP_FP_TO_G1 (0x10) and MAP_FP2_TO_G2 (0x11).
//!
//! Every input goes through LEVM's precompile dispatch with a gas limit (see
//! `difffuzz_precompiles`), where `NativeCrypto` runs blst. The reference is EIP-2537 written on
//! `ark-bls12-381`: 64-byte field elements with 16 zero bytes of padding and a value below p,
//! all-zero points as infinity, points on the curve (with no subgroup check for the additions and
//! one for the MSMs), 32-byte MSM scalars that need not be below r, MSM gas from the EIP's
//! discount tables (`k * cost * discount(k) / 1000`, capped at k = 128), and the field-to-curve
//! maps as the simplified SWU map to the isogenous curve, the isogeny and cofactor clearing
//! (arkworks' `WBMap` and `clear_cofactor`).
//!
//! Points come from pools of subgroup points, points on the curve outside the subgroup, points
//! with x = 0, off-curve points and infinity, combined as doubling, negation and random pairs,
//! then corrupted: coordinates at or above p, non-zero padding, and inputs a byte short or long.
//! MSMs take 1 to 8 pairs, and in optimized builds also 127 to 130 pairs, around the end of the
//! discount table; scalars are 0, 1, r - 1, r, r + 1, 2^256 - 1, small or random. A deterministic
//! sweep also prices a valid MSM of every size from 1 to 130 pairs in both groups (every entry of
//! both discount tables and the cap), at exactly its cost and one gas short. The map inputs
//! are 0, 1, p - 1, p, random and badly padded field elements.
//!
//! `difffuzz_bls_ops_quick` runs a fixed seed as part of the regular suite. In the dev profile
//! (`debug_assertions` on), where the CI runs it, the arkworks arithmetic is slow, so it checks
//! 25 random inputs per precompile instead of 250, none of them an MSM of more than 8 pairs (the
//! deterministic sweep still covers every size). The release quick run
//! and the ignored `difffuzz_bls_ops_long` cover the rest. The long test generates cases until
//! a deadline, configured through `DIFFFUZZ_SECS` (default 60), `DIFFFUZZ_SEED` (default 1) and
//! `DIFFFUZZ_THREADS` (default 1):
//!
//! ```text
//! DIFFFUZZ_SECS=3600 DIFFFUZZ_THREADS=16 \
//!     cargo test --release -p ethrex-test --test ethrex_tests difffuzz_ -- --ignored \
//!         --skip modexp_eip198_byzantium_model
//! ```

use ark_bls12_381::{Fq, Fq2, Fr, G1Affine, G1Projective, G2Affine, G2Projective};
use ark_ec::{
    AffineRepr, CurveGroup,
    hashing::{curve_maps::wb::WBMap, map_to_curve_hasher::MapToCurve},
    short_weierstrass::{Affine, SWCurveConfig},
};
use ark_ff::{BigInt, BigInteger, Field, PrimeField, Zero};
use ethrex_common::Address;
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_levm::precompiles::{
    BLS12_G1ADD, BLS12_G1MSM, BLS12_G2ADD, BLS12_G2MSM, BLS12_MAP_FP_TO_G1, BLS12_MAP_FP2_TO_G2,
};

use super::difffuzz_precompiles::{Rng, check_case, expected, gas_limit};
use crate::crypto::difffuzz_bls_crypto::env_or;

type G1Config = ark_bls12_381::g1::Config;
type G2Config = ark_bls12_381::g2::Config;

// ------------------------------------------------------------------ EIP-2537 gas

/// The EIP's discount tables, for k = 1 to 128 pairs; `max_discount` is the last entry.
const G1_DISCOUNT: [u64; 128] = [
    1000, 949, 848, 797, 764, 750, 738, 728, 719, 712, 705, 698, 692, 687, 682, 677, 673, 669, 665,
    661, 658, 654, 651, 648, 645, 642, 640, 637, 635, 632, 630, 627, 625, 623, 621, 619, 617, 615,
    613, 611, 609, 608, 606, 604, 603, 601, 599, 598, 596, 595, 593, 592, 591, 589, 588, 586, 585,
    584, 582, 581, 580, 579, 577, 576, 575, 574, 573, 572, 570, 569, 568, 567, 566, 565, 564, 563,
    562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552, 551, 550, 549, 548, 547, 547, 546, 545,
    544, 543, 542, 541, 540, 540, 539, 538, 537, 536, 536, 535, 534, 533, 532, 532, 531, 530, 529,
    528, 528, 527, 526, 525, 525, 524, 523, 522, 522, 521, 520, 520, 519,
];
const G2_DISCOUNT: [u64; 128] = [
    1000, 1000, 923, 884, 855, 832, 812, 796, 782, 770, 759, 749, 740, 732, 724, 717, 711, 704,
    699, 693, 688, 683, 679, 674, 670, 666, 663, 659, 655, 652, 649, 646, 643, 640, 637, 634, 632,
    629, 627, 624, 622, 620, 618, 615, 613, 611, 609, 607, 606, 604, 602, 600, 598, 597, 595, 593,
    592, 590, 589, 587, 586, 584, 583, 582, 580, 579, 578, 576, 575, 574, 573, 571, 570, 569, 568,
    567, 566, 565, 563, 562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552, 552, 551, 550, 549,
    548, 547, 546, 545, 545, 544, 543, 542, 541, 541, 540, 539, 538, 537, 537, 536, 535, 535, 534,
    533, 532, 532, 531, 530, 530, 529, 528, 528, 527, 526, 526, 525, 524, 524,
];

fn msm_cost(len: usize, pair_len: usize, mul_cost: u64, table: &[u64; 128]) -> u64 {
    let k = (len / pair_len) as u64;
    if k == 0 {
        return 0;
    }
    let discount = table[(k.min(128) - 1) as usize];
    k * mul_cost * discount / 1000
}

// ------------------------------------------------------------------ EIP-2537 encoding

fn fp(b: &[u8]) -> Option<Fq> {
    if b[..16].iter().any(|&x| x != 0) {
        return None; // padding must be zero
    }
    let mut limbs = [0u64; 6];
    for (i, limb) in limbs.iter_mut().enumerate() {
        let end = 64 - 8 * i;
        *limb = u64::from_be_bytes(b[end - 8..end].try_into().unwrap());
    }
    Fq::from_bigint(BigInt(limbs)) // None when >= p
}

fn fp2(b: &[u8]) -> Option<Fq2> {
    Some(Fq2::new(fp(&b[..64])?, fp(&b[64..128])?))
}

/// A point on the curve or infinity, with the subgroup checked only when asked.
fn point<P: SWCurveConfig>(x: P::BaseField, y: P::BaseField, subgroup: bool) -> Option<Affine<P>> {
    if x.is_zero() && y.is_zero() {
        return Some(Affine::identity());
    }
    let p = Affine::<P>::new_unchecked(x, y);
    (p.is_on_curve() && (!subgroup || p.is_in_correct_subgroup_assuming_on_curve())).then_some(p)
}

fn g1(b: &[u8], subgroup: bool) -> Option<G1Affine> {
    point(fp(&b[..64])?, fp(&b[64..128])?, subgroup)
}

fn g2(b: &[u8], subgroup: bool) -> Option<G2Affine> {
    point(fp2(&b[..128])?, fp2(&b[128..256])?, subgroup)
}

fn enc_fp(f: &Fq) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[16..].copy_from_slice(&f.into_bigint().to_bytes_be());
    out
}

fn enc_fp2(f: &Fq2) -> Vec<u8> {
    [enc_fp(&f.c0), enc_fp(&f.c1)].concat()
}

fn enc_g1(p: &G1Affine) -> Vec<u8> {
    if p.is_zero() {
        return vec![0; 128];
    }
    [enc_fp(&p.x), enc_fp(&p.y)].concat()
}

fn enc_g2(p: &G2Affine) -> Vec<u8> {
    if p.is_zero() {
        return vec![0; 256];
    }
    [enc_fp2(&p.x), enc_fp2(&p.y)].concat()
}

fn scalar(b: &[u8]) -> BigInt<4> {
    let mut limbs = [0u64; 4];
    for (i, limb) in limbs.iter_mut().enumerate() {
        let end = 32 - 8 * i;
        *limb = u64::from_be_bytes(b[end - 8..end].try_into().unwrap());
    }
    BigInt(limbs)
}

// ------------------------------------------------------------------ reference (EIP-2537)

fn g1add_model(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() != 256 {
        return None;
    }
    let (a, b) = (g1(&input[..128], false)?, g1(&input[128..], false)?);
    Some(enc_g1(&(a + b).into_affine()))
}

fn g2add_model(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() != 512 {
        return None;
    }
    let (a, b) = (g2(&input[..256], false)?, g2(&input[256..], false)?);
    Some(enc_g2(&(a + b).into_affine()))
}

fn g1msm_model(input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() || !input.len().is_multiple_of(160) {
        return None;
    }
    g1msm_prefixes(input).pop()?
}

fn g2msm_model(input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() || !input.len().is_multiple_of(288) {
        return None;
    }
    g2msm_prefixes(input).pop()?
}

/// The G1MSM output for the first k pairs of `input`, for every k, in one pass; `None` from the
/// first invalid pair on.
fn g1msm_prefixes(input: &[u8]) -> Vec<Option<Vec<u8>>> {
    let mut acc = Some(G1Projective::zero());
    input
        .chunks(160)
        .map(|pair| {
            acc = acc
                .and_then(|a| Some(a + g1(&pair[..128], true)?.mul_bigint(scalar(&pair[128..]))));
            acc.map(|a| enc_g1(&a.into_affine()))
        })
        .collect()
}

/// The G2MSM output for the first k pairs of `input`, for every k; see `g1msm_prefixes`.
fn g2msm_prefixes(input: &[u8]) -> Vec<Option<Vec<u8>>> {
    let mut acc = Some(G2Projective::zero());
    input
        .chunks(288)
        .map(|pair| {
            acc = acc
                .and_then(|a| Some(a + g2(&pair[..256], true)?.mul_bigint(scalar(&pair[256..]))));
            acc.map(|a| enc_g2(&a.into_affine()))
        })
        .collect()
}

fn map_g1_model(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() != 64 {
        return None;
    }
    let u = fp(input)?;
    let p = WBMap::<G1Config>::map_to_curve(u).expect("SWU maps every field element");
    Some(enc_g1(&p.clear_cofactor()))
}

fn map_g2_model(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() != 128 {
        return None;
    }
    let u = fp2(input)?;
    let p = WBMap::<G2Config>::map_to_curve(u).expect("SWU maps every field element");
    Some(enc_g2(&p.clear_cofactor()))
}

// ------------------------------------------------------------------ inputs

/// Points of every class for one group, encoded.
struct Pool {
    subgroup: Vec<Vec<u8>>,
    off_subgroup: Vec<Vec<u8>>,
    off_curve: Vec<Vec<u8>>,
    /// Pairs whose sum is a special case: (P, P), (P, -P).
    special_pairs: Vec<(Vec<u8>, Vec<u8>)>,
    infinity: Vec<u8>,
}

fn rand_fq(r: &mut Rng) -> Fq {
    Fq::from_be_bytes_mod_order(&r.bytes(48))
}

fn rand_fq2(r: &mut Rng) -> Fq2 {
    Fq2::new(rand_fq(r), rand_fq(r))
}

/// A point on the curve for each `x` drawn until one has a square root, with x = 0 tried first.
fn on_curve<P: SWCurveConfig>(
    r: &mut Rng,
    zero_x: bool,
    rand: fn(&mut Rng) -> P::BaseField,
) -> Affine<P> {
    let mut first = zero_x;
    loop {
        let x = if first { P::BaseField::zero() } else { rand(r) };
        first = false;
        if let Some(y) = (x * x * x + P::COEFF_B).sqrt() {
            return Affine::new_unchecked(x, if r.below(2) == 0 { y } else { -y });
        }
    }
}

impl Pool {
    fn new<P: SWCurveConfig<ScalarField = Fr>>(
        r: &mut Rng,
        rand: fn(&mut Rng) -> P::BaseField,
        enc: fn(&Affine<P>) -> Vec<u8>,
    ) -> Self {
        let subgroup_points: Vec<Affine<P>> = (0..6)
            .map(|_| {
                (Affine::<P>::generator() * Fr::from_be_bytes_mod_order(&r.bytes(32))).into_affine()
            })
            .chain([Affine::<P>::generator()])
            .collect();
        let mut off_subgroup: Vec<Vec<u8>> = (0..4)
            .map(|i| enc(&on_curve::<P>(r, i == 0, rand)))
            .collect();
        // A cofactor-torsion component added to a subgroup point.
        off_subgroup.push(enc(
            &(subgroup_points[0] + on_curve::<P>(r, false, rand)).into_affine()
        ));
        let off_curve = (0..4)
            .map(|i| {
                let (x, y) = if i == 0 {
                    (P::BaseField::zero(), rand(r)) // x = 0 with a wrong y
                } else {
                    (rand(r), rand(r))
                };
                let p = Affine::<P>::new_unchecked(x, y);
                assert!(!p.is_on_curve());
                enc(&p)
            })
            .collect();
        let special_pairs = subgroup_points
            .iter()
            .take(3)
            .flat_map(|p| [(enc(p), enc(p)), (enc(p), enc(&(-*p)))])
            .collect();
        Self {
            subgroup: subgroup_points.iter().map(enc).collect(),
            off_subgroup,
            off_curve,
            special_pairs,
            infinity: enc(&Affine::identity()),
        }
    }

    /// A point encoding: mostly in the subgroup, sometimes any other class.
    fn point(&self, r: &mut Rng, valid_bias: u64) -> Vec<u8> {
        let roll = r.below(100);
        let mut p = if roll < valid_bias {
            self.subgroup[r.below(self.subgroup.len() as u64) as usize].clone()
        } else {
            match r.below(5) {
                0 => self.infinity.clone(),
                1 | 2 => {
                    self.off_subgroup[r.below(self.off_subgroup.len() as u64) as usize].clone()
                }
                3 => self.off_curve[r.below(self.off_curve.len() as u64) as usize].clone(),
                _ => self.subgroup[r.below(self.subgroup.len() as u64) as usize].clone(),
            }
        };
        if r.below(20) == 0 {
            Self::corrupt(r, &mut p);
        }
        p
    }

    /// Corrupts one field element of a point: non-zero padding, or the value plus p (still below
    /// 2^384, so the 48 value bytes can hold it), or exactly p.
    fn corrupt(r: &mut Rng, p: &mut [u8]) {
        let fe = 64 * r.below((p.len() / 64) as u64) as usize;
        match r.below(3) {
            0 => p[fe + r.below(16) as usize] |= 1 << r.below(8),
            1 => {
                let mut v = BigInt::<6>::zero();
                for (i, limb) in v.0.iter_mut().enumerate() {
                    let end = fe + 64 - 8 * i;
                    *limb = u64::from_be_bytes(p[end - 8..end].try_into().unwrap());
                }
                v.add_with_carry(&Fq::MODULUS);
                p[fe + 16..fe + 64].copy_from_slice(&v.to_bytes_be());
            }
            _ => p[fe + 16..fe + 64].copy_from_slice(&Fq::MODULUS.to_bytes_be()),
        }
    }

    fn add_input(&self, r: &mut Rng) -> Vec<u8> {
        if r.below(5) == 0 {
            let (a, b) = &self.special_pairs[r.below(self.special_pairs.len() as u64) as usize];
            return [a.clone(), b.clone()].concat();
        }
        // No subgroup check for the additions: off-subgroup points are as valid as any.
        [self.point(r, 60), self.point(r, 60)].concat()
    }

    fn msm_input(&self, r: &mut Rng, max_k: usize) -> Vec<u8> {
        let k = match r.below(10) {
            0 if max_k > 8 => r.pick(&[127usize, 128, 129, 130]).min(max_k),
            1 | 2 => 1,
            _ => 1 + r.below(max_k.min(8) as u64) as usize,
        };
        let large = k > 8;
        let mut input = Vec::new();
        for _ in 0..k {
            // Large MSMs stay valid, mostly: they are there for the gas.
            input.extend(self.point(r, if large { 99 } else { 85 }));
            input.extend(msm_scalar(r));
        }
        input
    }
}

fn msm_scalar(r: &mut Rng) -> [u8; 32] {
    let order = Fr::MODULUS;
    let plus = |v: u64| {
        let mut b = order;
        b.add_with_carry(&BigInt::from(v));
        b
    };
    let v = match r.below(10) {
        0 => BigInt::zero(),
        1 => BigInt::from(1u64),
        2 => {
            let mut b = order;
            b.sub_with_borrow(&BigInt::from(1u64));
            b
        }
        3 => order,
        4 => plus(1),
        5 => BigInt([u64::MAX; 4]),
        6 => BigInt::from(r.below(1 << 16)),
        _ => scalar(&r.bytes(32)),
    };
    v.to_bytes_be().try_into().unwrap()
}

/// A length mutation, one in ten: empty, one byte short or long, or a random length.
fn resize(r: &mut Rng, input: &mut Vec<u8>) {
    if r.below(10) != 0 {
        return;
    }
    let len = input.len();
    let new = match r.below(4) {
        0 => 0,
        1 => len.saturating_sub(1),
        2 => len + 1,
        _ => r.below(2 * len as u64 + 2) as usize,
    };
    input.resize(new, r.next() as u8);
}

fn map_input(r: &mut Rng, elements: usize) -> Vec<u8> {
    let mut input = Vec::new();
    for _ in 0..elements {
        let fe = match r.below(8) {
            0 => enc_fp(&Fq::zero()),
            1 => enc_fp(&Fq::from(1u64)),
            2 => enc_fp(&-Fq::from(1u64)),
            3 => {
                let mut p = [0u8; 64];
                p[16..].copy_from_slice(&Fq::MODULUS.to_bytes_be());
                p
            }
            4 => {
                let mut p = enc_fp(&rand_fq(r));
                p[r.below(16) as usize] = 1;
                p
            }
            _ => enc_fp(&rand_fq(r)),
        };
        input.extend(fe);
    }
    input
}

// ------------------------------------------------------------------ driver

struct Pools {
    g1: Pool,
    g2: Pool,
}

impl Pools {
    fn new(r: &mut Rng) -> Self {
        Self {
            g1: Pool::new::<G1Config>(r, rand_fq, enc_g1),
            g2: Pool::new::<G2Config>(r, rand_fq2, enc_g2),
        }
    }
}

type Model = fn(&[u8]) -> Option<Vec<u8>>;

/// Returns (cases, successes, mismatches).
fn run(r: &mut Rng, pools: &Pools, per_op: usize, max_k: usize) -> (usize, usize, usize) {
    let providers: [(&str, &dyn Crypto); 1] = [("NativeCrypto", &NativeCrypto)];
    let (mut cases, mut oks, mut bad) = (0, 0, 0);
    for op in 0..6 {
        for _ in 0..per_op {
            let (name, address, mut input, model): (&str, Address, Vec<u8>, Model) = match op {
                0 => (
                    "G1ADD",
                    BLS12_G1ADD.address,
                    pools.g1.add_input(r),
                    g1add_model,
                ),
                1 => (
                    "G2ADD",
                    BLS12_G2ADD.address,
                    pools.g2.add_input(r),
                    g2add_model,
                ),
                2 => (
                    "G1MSM",
                    BLS12_G1MSM.address,
                    pools.g1.msm_input(r, max_k),
                    g1msm_model,
                ),
                3 => (
                    "G2MSM",
                    BLS12_G2MSM.address,
                    pools.g2.msm_input(r, max_k),
                    g2msm_model,
                ),
                4 => (
                    "MAP_FP_TO_G1",
                    BLS12_MAP_FP_TO_G1.address,
                    map_input(r, 1),
                    map_g1_model,
                ),
                _ => (
                    "MAP_FP2_TO_G2",
                    BLS12_MAP_FP2_TO_G2.address,
                    map_input(r, 2),
                    map_g2_model,
                ),
            };
            resize(r, &mut input);
            let cost = match op {
                0 => 375,
                1 => 600,
                2 => msm_cost(input.len(), 160, 12000, &G1_DISCOUNT),
                3 => msm_cost(input.len(), 288, 22500, &G2_DISCOUNT),
                4 => 5500,
                _ => 23800,
            };
            let out = model(&input);
            if out.is_some() {
                oks += 1;
            }
            let gas = gas_limit(r, cost);
            let exp = expected(cost, out, gas);
            check_case(name, address, &input, gas, &exp, &providers, &mut bad);
            cases += 1;
        }
    }
    (cases, oks, bad)
}

/// Valid G1MSM and G2MSM calls of every size from 1 to 130 pairs, so that every entry of both
/// discount tables and the cap past 128 is priced at least once, each with exactly its cost (must
/// succeed) and one gas short (must fail). Each size is a prefix of one 130-pair input whose first
/// scalar is random and the others small (0, 1 or 2); the reference computes every prefix's
/// output in one pass, which keeps the sweep cheap in the dev profile. Returns (cases, mismatches).
fn msm_sweep(r: &mut Rng, pools: &Pools) -> (usize, usize) {
    const MAX_K: usize = 130;
    type Prefixes = fn(&[u8]) -> Vec<Option<Vec<u8>>>;
    let providers: [(&str, &dyn Crypto); 1] = [("NativeCrypto", &NativeCrypto)];
    let (mut cases, mut bad) = (0, 0);
    for (name, address, pool, pair_len, mul_cost, table, prefixes) in [
        (
            "G1MSM",
            BLS12_G1MSM.address,
            &pools.g1,
            160,
            12000,
            &G1_DISCOUNT,
            g1msm_prefixes as Prefixes,
        ),
        (
            "G2MSM",
            BLS12_G2MSM.address,
            &pools.g2,
            288,
            22500,
            &G2_DISCOUNT,
            g2msm_prefixes as Prefixes,
        ),
    ] {
        let mut input = Vec::with_capacity(MAX_K * pair_len);
        for i in 0..MAX_K {
            input.extend(&pool.subgroup[i % pool.subgroup.len()]);
            let mut scalar = [0u8; 32];
            if i == 0 {
                scalar = msm_scalar(r);
            } else {
                scalar[31] = (i % 3) as u8;
            }
            input.extend(scalar);
        }
        for (k, out) in (1..=MAX_K).zip(prefixes(&input)) {
            assert!(out.is_some(), "{name} sweep input of {k} pairs is valid");
            let call = &input[..k * pair_len];
            let cost = msm_cost(call.len(), pair_len, mul_cost, table);
            for gas in [cost, cost - 1] {
                let exp = expected(cost, out.clone(), gas);
                check_case(name, address, call, gas, &exp, &providers, &mut bad);
                cases += 1;
            }
        }
    }
    (cases, bad)
}

/// Unoptimized builds run the arkworks arithmetic far slower, so they run fewer cases.
const QUICK_PER_OP: usize = if cfg!(debug_assertions) { 25 } else { 250 };
const QUICK_MAX_K: usize = if cfg!(debug_assertions) { 8 } else { 130 };

#[test]
pub(crate) fn difffuzz_bls_ops_quick() {
    let mut r = Rng(0x2537_0B0C);
    let pools = Pools::new(&mut r);
    let (n, oks, bad) = run(&mut r, &pools, QUICK_PER_OP, QUICK_MAX_K);
    let (n_sweep, bad_sweep) = msm_sweep(&mut r, &pools);
    eprintln!(
        "difffuzz_bls_ops_quick: cases={n} successes={oks} mismatches={bad}; \
         msm sweep cases={n_sweep} mismatches={bad_sweep}"
    );
    assert!(oks > n / 3, "too few successful calls: {oks}");
    assert_eq!(bad + bad_sweep, 0);
}

#[test]
#[ignore = "long-running differential fuzzer, see the module docs"]
fn difffuzz_bls_ops_long() {
    let secs: u64 = env_or("DIFFFUZZ_SECS", 60);
    let seed: u64 = env_or("DIFFFUZZ_SEED", 1);
    let threads: usize = env_or("DIFFFUZZ_THREADS", 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            std::thread::spawn(move || {
                let mut r = Rng(seed ^ (t as u64).wrapping_mul(0xA24B_AED4_963E_E407));
                let mut pools = Pools::new(&mut r);
                let (mut n, mut oks, mut bad) = (0, 0, 0);
                let (sweep_cases, sweep_bad) = msm_sweep(&mut r, &pools);
                n += sweep_cases;
                bad += sweep_bad;
                let mut rounds = 0u64;
                while std::time::Instant::now() < deadline {
                    let (a, b, c) = run(&mut r, &pools, 20, 130);
                    n += a;
                    oks += b;
                    bad += c;
                    rounds += 1;
                    if rounds.is_multiple_of(20) {
                        pools = Pools::new(&mut r);
                    }
                }
                (n, oks, bad)
            })
        })
        .collect();
    let (mut n, mut oks, mut bad) = (0, 0, 0);
    for h in handles {
        let (a, b, c) = h.join().unwrap();
        n += a;
        oks += b;
        bad += c;
    }
    eprintln!(
        "difffuzz_bls_ops_long: seed={seed} threads={threads} secs={secs} cases={n} \
         successes={oks} mismatches={bad}"
    );
    assert_eq!(bad, 0);
}
