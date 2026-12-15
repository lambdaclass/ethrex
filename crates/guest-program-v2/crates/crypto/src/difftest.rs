//! Broad differential fuzz of the hand-written ZisK BLS12-381 primitives against the blst
//! host oracle, over a structured input space wider than the curated per-module unit tests.
//!
//! Each case feeds the SAME bytes (the precompiles' own EIP-2537 encodings) to the ZisK
//! pure-Rust implementation and to `HostCrypto` (blst), and asserts they agree exactly: both
//! `None` (rejected) or both `Some` with equal bytes. A single disagreement is a host/guest
//! consensus divergence (a block the executor accepts the prover cannot reproduce, or vice
//! versa), so the test panics with the offending input.
//!
//! Run a long campaign with `DIFF_ITERS=2000000 cargo test --features host difftest -- --nocapture`.

use alloc::vec::Vec;

use blst::{
    blst_bendian_from_fp, blst_fp, blst_fp2, blst_fp2_add, blst_fp2_mul, blst_fp2_sqrt,
    blst_fp2_sqr, blst_fp_add, blst_fp_from_bendian, blst_fp_mul, blst_fp_sqr, blst_fp_sqrt,
    blst_p1_affine, blst_p1_affine_on_curve, blst_p2_affine, blst_p2_affine_on_curve,
};

use crate::host::HostCrypto;
use crate::Crypto;

/// The BLS12-381 base field modulus `p`, big-endian.
const P_BE: [u8; 48] = [
    0x1a, 0x01, 0x11, 0xea, 0x39, 0x7f, 0xe6, 0x9a, 0x4b, 0x1b, 0xa7, 0xb6, 0x43, 0x4b, 0xac, 0xd7,
    0x64, 0x77, 0x4b, 0x84, 0xf3, 0x85, 0x12, 0xbf, 0x67, 0x30, 0xd2, 0xa0, 0xf6, 0xb0, 0xf6, 0x24,
    0x1e, 0xab, 0xff, 0xfe, 0xb1, 0x53, 0xff, 0xff, 0xb9, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xaa, 0xab,
];

/// The subgroup order `r`, big-endian (32 bytes).
const R_BE: [u8; 32] = [
    0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1, 0xd8, 0x05,
    0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01,
];

/// Deterministic SplitMix64-ish PRNG so a failing case is reproducible from its seed.
struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// `p - value` big-endian for a canonical nonzero `value`; `value` itself when it is zero
/// (so the negation of the zero coordinate stays zero).
fn neg_fp(value: &[u8; 48]) -> [u8; 48] {
    if value.iter().all(|&b| b == 0) {
        return *value;
    }
    let mut out = [0u8; 48];
    let mut borrow = 0i16;
    for i in (0..48).rev() {
        let diff = P_BE[i] as i16 - value[i] as i16 - borrow;
        if diff < 0 {
            out[i] = (diff + 256) as u8;
            borrow = 1;
        } else {
            out[i] = diff as u8;
            borrow = 0;
        }
    }
    out
}

/// 48-byte big-endian value `< p` by rejection sampling, with the full range covered.
fn rand_canonical_fp(rng: &mut Rng) -> [u8; 48] {
    loop {
        let mut v = [0u8; 48];
        rng.fill(&mut v);
        // Bias the top limb down so the loop terminates quickly while still reaching high values.
        v[0] &= 0x1f;
        if v < P_BE {
            return v;
        }
    }
}

/// Wrap a 48-byte field element in the 64-byte EIP-2537 padding.
fn pad(fp: &[u8; 48]) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[16..].copy_from_slice(fp);
    out
}

/// A fresh fp input chosen across the categories that matter for the map and for coordinate
/// parsing: canonical, exactly `p`, `p + k`, zero, one, a corrupted padding byte, fully random.
fn gen_fp_input(rng: &mut Rng) -> [u8; 64] {
    match rng.below(8) {
        0 => pad(&rand_canonical_fp(rng)),
        1 => pad(&P_BE), // exactly the modulus: must be rejected
        2 => {
            // p + small: non-canonical, must be rejected
            let mut v = P_BE;
            v[47] = v[47].wrapping_add((rng.below(16) + 1) as u8);
            pad(&v)
        }
        3 => pad(&[0u8; 48]),
        4 => {
            let mut v = [0u8; 48];
            v[47] = 1;
            pad(&v)
        }
        5 => {
            // valid canonical element but with a nonzero padding byte: must be rejected
            let mut out = pad(&rand_canonical_fp(rng));
            out[(rng.below(16)) as usize] = (rng.below(255) + 1) as u8;
            out
        }
        6 => {
            let mut v = [0u8; 48];
            rng.fill(&mut v); // frequently >= p, exercising the rejection path
            pad(&v)
        }
        _ => {
            let mut out = [0u8; 64];
            rng.fill(&mut out); // fully random 64 bytes
            out
        }
    }
}

fn gen_fp2_input(rng: &mut Rng) -> [u8; 128] {
    let mut out = [0u8; 128];
    out[..64].copy_from_slice(&gen_fp_input(rng));
    out[64..].copy_from_slice(&gen_fp_input(rng));
    out
}

/// A valid G1 point encoding (in the prime-order subgroup, or infinity), built via the oracle map
/// so it is always on-curve and in-subgroup — the output of `map` includes cofactor clearing.
fn valid_g1(rng: &mut Rng) -> [u8; 128] {
    loop {
        if let Some(p) = HostCrypto.bls12_map_fp_to_g1(&pad(&rand_canonical_fp(rng))) {
            return p;
        }
    }
}

fn valid_g2(rng: &mut Rng) -> [u8; 256] {
    loop {
        let fp2 = {
            let mut out = [0u8; 128];
            out[..64].copy_from_slice(&pad(&rand_canonical_fp(rng)));
            out[64..].copy_from_slice(&pad(&rand_canonical_fp(rng)));
            out
        };
        if let Some(p) = HostCrypto.bls12_map_fp2_to_g2(&fp2) {
            return p;
        }
    }
}

/// Negate a G1 encoding (flip the sign of y). Infinity (all zero) stays infinity.
fn neg_g1(p: &[u8; 128]) -> [u8; 128] {
    let mut out = *p;
    let y: [u8; 48] = out[80..128].try_into().unwrap();
    out[80..128].copy_from_slice(&neg_fp(&y));
    out
}

fn neg_g2(p: &[u8; 256]) -> [u8; 256] {
    let mut out = *p;
    let y0: [u8; 48] = out[144..192].try_into().unwrap();
    let y1: [u8; 48] = out[208..256].try_into().unwrap();
    out[144..192].copy_from_slice(&neg_fp(&y0));
    out[208..256].copy_from_slice(&neg_fp(&y1));
    out
}

fn fp_to_be(fp: &blst_fp) -> [u8; 48] {
    let mut out = [0u8; 48];
    // SAFETY: `out` has 48 bytes and `fp` is a valid field element.
    unsafe { blst_bendian_from_fp(out.as_mut_ptr(), fp) };
    out
}

fn fp_from_be(be: &[u8; 48]) -> blst_fp {
    let mut fp = blst_fp::default();
    // SAFETY: `be` is 48 readable bytes.
    unsafe { blst_fp_from_bendian(&mut fp, be.as_ptr()) };
    fp
}

/// An on-curve G1 point (y² = x³ + 4), built with blst from a random x. Almost always NOT in the
/// prime-order subgroup (G1's cofactor is large), so this is the input class that separates
/// subgroup-checked ops (MSM, pairing: must reject) from the unchecked G2ADD and exercises the
/// curve arithmetic on non-subgroup points — a class random bytes essentially never reach.
fn oncurve_g1(rng: &mut Rng) -> [u8; 128] {
    let four = {
        let mut b = [0u8; 48];
        b[47] = 4;
        fp_from_be(&b)
    };
    loop {
        let x_be = rand_canonical_fp(rng);
        let x = fp_from_be(&x_be);
        let mut y = blst_fp::default();
        let (mut x2, mut x3, mut rhs) = (blst_fp::default(), blst_fp::default(), blst_fp::default());
        // SAFETY: all operands are live field elements.
        let ok = unsafe {
            blst_fp_sqr(&mut x2, &x);
            blst_fp_mul(&mut x3, &x2, &x);
            blst_fp_add(&mut rhs, &x3, &four);
            blst_fp_sqrt(&mut y, &rhs)
        };
        if ok {
            let pt = blst_p1_affine { x, y };
            // SAFETY: `pt` is a live affine point.
            if unsafe { blst_p1_affine_on_curve(&pt) } {
                let mut out = [0u8; 128];
                out[16..64].copy_from_slice(&fp_to_be(&x));
                out[80..128].copy_from_slice(&fp_to_be(&y));
                return out;
            }
        }
    }
}

/// An on-curve G2 point (y² = x³ + 4(1+u)) via blst. Almost always outside the subgroup.
fn oncurve_g2(rng: &mut Rng) -> [u8; 256] {
    let four_plus_four_u = {
        let mut b = [0u8; 48];
        b[47] = 4;
        blst_fp2 { fp: [fp_from_be(&b), fp_from_be(&b)] }
    };
    loop {
        let x = blst_fp2 {
            fp: [fp_from_be(&rand_canonical_fp(rng)), fp_from_be(&rand_canonical_fp(rng))],
        };
        let mut y = blst_fp2::default();
        let (mut x2, mut x3, mut rhs) =
            (blst_fp2::default(), blst_fp2::default(), blst_fp2::default());
        // SAFETY: all operands are live Fp2 elements.
        let ok = unsafe {
            blst_fp2_sqr(&mut x2, &x);
            blst_fp2_mul(&mut x3, &x2, &x);
            blst_fp2_add(&mut rhs, &x3, &four_plus_four_u);
            blst_fp2_sqrt(&mut y, &rhs)
        };
        if ok {
            let pt = blst_p2_affine { x, y };
            // SAFETY: `pt` is a live affine point.
            if unsafe { blst_p2_affine_on_curve(&pt) } {
                let mut out = [0u8; 256];
                out[16..64].copy_from_slice(&fp_to_be(&x.fp[0]));
                out[80..128].copy_from_slice(&fp_to_be(&x.fp[1]));
                out[144..192].copy_from_slice(&fp_to_be(&y.fp[0]));
                out[208..256].copy_from_slice(&fp_to_be(&y.fp[1]));
                return out;
            }
        }
    }
}

/// A G1 input across categories: valid subgroup point, its negation, infinity, an on-curve
/// non-subgroup point, random bytes (usually off-curve → rejected), or a corrupted padding byte.
fn gen_g1(rng: &mut Rng) -> [u8; 128] {
    match rng.below(7) {
        0 | 1 => valid_g1(rng),
        2 => neg_g1(&valid_g1(rng)),
        3 => [0u8; 128],
        4 => oncurve_g1(rng),
        5 => {
            let mut p = valid_g1(rng);
            p[rng.below(16) as usize] = (rng.below(255) + 1) as u8;
            p
        }
        _ => {
            let mut p = [0u8; 128];
            rng.fill(&mut p);
            p
        }
    }
}

fn gen_g2(rng: &mut Rng) -> [u8; 256] {
    match rng.below(7) {
        0 | 1 => valid_g2(rng),
        2 => neg_g2(&valid_g2(rng)),
        3 => [0u8; 256],
        4 => oncurve_g2(rng),
        5 => {
            let mut p = valid_g2(rng);
            p[rng.below(16) as usize] = (rng.below(255) + 1) as u8;
            p
        }
        _ => {
            let mut p = [0u8; 256];
            rng.fill(&mut p);
            p
        }
    }
}

/// A 32-byte scalar across the edge set and random.
fn gen_scalar(rng: &mut Rng) -> [u8; 32] {
    match rng.below(8) {
        0 => [0u8; 32],
        1 => {
            let mut s = [0u8; 32];
            s[31] = 1;
            s
        }
        2 => R_BE,
        3 => {
            let mut s = R_BE;
            s[31] = s[31].wrapping_sub(1); // r - 1
            s
        }
        4 => {
            let mut s = R_BE;
            s[31] = s[31].wrapping_add(1); // r + 1
            s
        }
        5 => [0xFFu8; 32], // 2^256 - 1
        _ => {
            let mut s = [0u8; 32];
            rng.fill(&mut s);
            s
        }
    }
}

fn iters() -> u64 {
    std::env::var("DIFF_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000)
}

#[test]
fn diff_map_fp_to_g1() {
    let mut rng = Rng(0x1234_5678);
    for i in 0..iters() {
        let input = gen_fp_input(&mut rng);
        let custom = crate::bls12_g1::map_fp_to_g1(&input);
        let oracle = HostCrypto.bls12_map_fp_to_g1(&input);
        assert_eq!(custom, oracle, "map_fp_to_g1 diverged at #{i}, input={input:02x?}");
    }
}

#[test]
fn diff_map_fp2_to_g2() {
    let mut rng = Rng(0x2345_6789);
    for i in 0..iters() {
        let input = gen_fp2_input(&mut rng);
        let custom = crate::bls12_twist::map_fp2_to_g2(&input);
        let oracle = HostCrypto.bls12_map_fp2_to_g2(&input);
        assert_eq!(custom, oracle, "map_fp2_to_g2 diverged at #{i}, input={input:02x?}");
    }
}

#[test]
fn diff_g2_add() {
    let mut rng = Rng(0x3456_789a);
    for i in 0..iters() {
        let a = gen_g2(&mut rng);
        // Force the arithmetic edge cases that two independent draws rarely hit: doubling (b == a)
        // and the infinity result (b == -a), on both subgroup and non-subgroup `a`.
        let b = match rng.below(4) {
            0 => a,
            1 => neg_g2(&a),
            _ => gen_g2(&mut rng),
        };
        let custom = crate::bls12_twist::add_points(&a, &b);
        let oracle = HostCrypto.bls12_g2_add(&a, &b);
        assert_eq!(custom, oracle, "g2_add diverged at #{i}\n a={a:02x?}\n b={b:02x?}");
    }
}

#[test]
fn diff_g2_msm() {
    let mut rng = Rng(0x4567_89ab);
    let mut scratch = crate::bls12_g2_msm::Scratch::new();
    for i in 0..iters() {
        let k = (rng.below(3) + 1) as usize;
        let mut pairs = Vec::with_capacity(k * crate::BLS12_G2_MSM_PAIR_LEN);
        for _ in 0..k {
            pairs.extend_from_slice(&gen_g2(&mut rng));
            pairs.extend_from_slice(&gen_scalar(&mut rng));
        }
        let custom = crate::bls12_g2_msm::msm(&pairs, &mut scratch);
        let oracle = HostCrypto.bls12_g2_msm(&pairs);
        assert_eq!(custom, oracle, "g2_msm diverged at #{i}, pairs={pairs:02x?}");
    }
}

#[test]
fn diff_pairing() {
    let mut rng = Rng(0x5678_9abc);
    for i in 0..iters() {
        let k = (rng.below(3) + 1) as usize;
        let mut pairs = Vec::with_capacity(k * crate::BLS12_PAIR_LEN);
        for _ in 0..k {
            pairs.extend_from_slice(&gen_g1(&mut rng));
            pairs.extend_from_slice(&gen_g2(&mut rng));
        }
        let custom = crate::bls12_pairing::pairing_check(&pairs);
        let oracle = HostCrypto.bls12_pairing_check(&pairs);
        assert_eq!(custom, oracle, "pairing diverged at #{i}, pairs={pairs:02x?}");
    }
}

// ───────────────────────── modexp (EIP-198) ──────────────────────────────

fn custom_modexp(base: &[u8], exponent: &[u8], modulus: &[u8], out: &mut [u8]) -> bool {
    let max = crate::MODEXP_MAX_LEN;
    if base.len() > max || exponent.len() > max || modulus.len() > max || out.len() != modulus.len()
    {
        return false;
    }
    out.fill(0);
    if modulus.is_empty() {
        return true;
    }
    if crate::modexp384::modexp(base, exponent, modulus, out) {
        return true;
    }
    crate::modexp_long::modexp(
        base,
        exponent,
        modulus,
        out,
        &mut crate::modexp_long::Scratch::boxed(),
    )
}

/// A byte operand across lengths that straddle the modexp384 (<= 48 significant bytes) and
/// modexp_long boundary, plus the edge values that break naive bigint modexp.
fn gen_modexp_operand(rng: &mut Rng, role: u8) -> Vec<u8> {
    const LENS: [usize; 16] = [0, 1, 2, 3, 7, 8, 15, 16, 31, 32, 33, 47, 48, 49, 64, 129];
    let len = LENS[(rng.below(LENS.len() as u64)) as usize];
    let mut v = vec![0u8; len];
    rng.fill(&mut v);
    if len > 0 {
        match (role, rng.below(6)) {
            // modulus edges: zero, one, even (naive-Montgomery hazard), leading zeros.
            (2, 0) => v.iter_mut().for_each(|b| *b = 0),
            (2, 1) => {
                v.iter_mut().for_each(|b| *b = 0);
                v[len - 1] = 1;
            }
            (2, 2) => v[len - 1] &= 0xFE, // even modulus
            (_, 3) => {
                let zeros = (rng.below(len as u64)) as usize;
                v[..zeros].iter_mut().for_each(|b| *b = 0);
            }
            (_, 4) => v.iter_mut().for_each(|b| *b = 0xFF),
            _ => {}
        }
    }
    v
}

#[test]
fn diff_modexp() {
    let mut rng = Rng(0x6789_abcd);
    for i in 0..iters() {
        let base = gen_modexp_operand(&mut rng, 0);
        let exponent = gen_modexp_operand(&mut rng, 1);
        let modulus = gen_modexp_operand(&mut rng, 2);

        let mut out_custom = vec![0u8; modulus.len()];
        let mut out_oracle = vec![0u8; modulus.len()];
        let ok_custom = custom_modexp(&base, &exponent, &modulus, &mut out_custom);
        let ok_oracle = HostCrypto.modexp(&base, &exponent, &modulus, &mut out_oracle);
        assert_eq!(
            (ok_custom, &out_custom),
            (ok_oracle, &out_oracle),
            "modexp diverged at #{i}\n base={base:02x?}\n exp={exponent:02x?}\n mod={modulus:02x?}"
        );
    }
}

// ───────────────────────── bn254 (EIP-196) ───────────────────────────────

/// bn254 base-field modulus p, big-endian.
const BN_P: [u8; 32] = [
    0x30, 0x64, 0x4e, 0x72, 0xe1, 0x31, 0xa0, 0x29, 0xb8, 0x50, 0x45, 0xb6, 0x81, 0x81, 0x58, 0x5d,
    0x97, 0x81, 0x6a, 0x91, 0x68, 0x71, 0xca, 0x8d, 0x3c, 0x20, 0x8c, 0x16, 0xd8, 0x7c, 0xfd, 0x47,
];
/// bn254 group order n, big-endian.
const BN_N: [u8; 32] = [
    0x30, 0x64, 0x4e, 0x72, 0xe1, 0x31, 0xa0, 0x29, 0xb8, 0x50, 0x45, 0xb6, 0x81, 0x81, 0x58, 0x5d,
    0x28, 0x33, 0xe8, 0x48, 0x79, 0xb9, 0x70, 0x91, 0x43, 0xe1, 0xf5, 0x93, 0xf0, 0x00, 0x00, 0x01,
];

/// The bn254 generator (1, 2).
fn bn_generator() -> [u8; 64] {
    let mut g = [0u8; 64];
    g[31] = 1;
    g[63] = 2;
    g
}

fn bn_valid_g1(rng: &mut Rng) -> [u8; 64] {
    let mut s = [0u8; 32];
    rng.fill(&mut s);
    HostCrypto.bn254_g1_mul(&bn_generator(), &s).unwrap_or([0u8; 64])
}

fn gen_bn_g1(rng: &mut Rng) -> [u8; 64] {
    match rng.below(6) {
        0 | 1 => bn_valid_g1(rng),
        2 => [0u8; 64], // infinity
        3 => {
            // non-canonical: a coordinate == p
            let mut p = bn_valid_g1(rng);
            p[..32].copy_from_slice(&BN_P);
            p
        }
        4 => {
            let mut p = bn_valid_g1(rng);
            p[rng.below(64) as usize] ^= 1 << (rng.below(8) as u8); // usually off-curve
            p
        }
        _ => {
            let mut p = [0u8; 64];
            rng.fill(&mut p);
            p
        }
    }
}

fn gen_bn_scalar(rng: &mut Rng) -> [u8; 32] {
    match rng.below(7) {
        0 => [0u8; 32],
        1 => {
            let mut s = [0u8; 32];
            s[31] = 1;
            s
        }
        2 => BN_N,
        3 => {
            let mut s = BN_N;
            s[31] -= 1; // n - 1
            s
        }
        4 => [0xFFu8; 32],
        _ => {
            let mut s = [0u8; 32];
            rng.fill(&mut s);
            s
        }
    }
}

#[test]
fn diff_bn254_g1_add() {
    let mut rng = Rng(0x789a_bcde);
    for i in 0..iters() {
        let a = gen_bn_g1(&mut rng);
        let b = match rng.below(4) {
            0 => a,
            1 => {
                // negation: (x, p - y)
                let mut n = a;
                let y: [u8; 32] = n[32..].try_into().unwrap();
                n[32..].copy_from_slice(&bn_neg(&y));
                n
            }
            _ => gen_bn_g1(&mut rng),
        };
        let custom = crate::bn254_g1::add(&a, &b);
        let oracle = HostCrypto.bn254_g1_add(&a, &b);
        assert_eq!(custom, oracle, "bn254_g1_add diverged at #{i}\n a={a:02x?}\n b={b:02x?}");
    }
}

/// p - y big-endian over the bn254 field (y assumed canonical, nonzero → identity otherwise).
fn bn_neg(y: &[u8; 32]) -> [u8; 32] {
    if y.iter().all(|&b| b == 0) {
        return *y;
    }
    let mut out = [0u8; 32];
    let mut borrow = 0i16;
    for i in (0..32).rev() {
        let d = BN_P[i] as i16 - y[i] as i16 - borrow;
        if d < 0 {
            out[i] = (d + 256) as u8;
            borrow = 1;
        } else {
            out[i] = d as u8;
            borrow = 0;
        }
    }
    out
}

#[test]
fn diff_bn254_g1_mul() {
    let mut rng = Rng(0x89ab_cdef);
    for i in 0..iters() {
        let p = gen_bn_g1(&mut rng);
        let s = gen_bn_scalar(&mut rng);
        let custom = crate::bn254_g1::mul(&p, &s);
        let oracle = HostCrypto.bn254_g1_mul(&p, &s);
        assert_eq!(custom, oracle, "bn254_g1_mul diverged at #{i}\n p={p:02x?}\n s={s:02x?}");
    }
}

// ───────────────────────── secp256k1 ecrecover ───────────────────────────

// ───────────────────────── bn254 pairing (EIP-197) ───────────────────────

fn fq_to_be(f: &ark_bn254::Fq) -> [u8; 32] {
    use ark_ff::{BigInteger, PrimeField};
    let mut out = [0u8; 32];
    let be = f.into_bigint().to_bytes_be(); // 32 bytes big-endian
    out.copy_from_slice(&be);
    out
}

/// Encode an ark G2 affine point into the 128-byte EIP-197 layout: each coordinate imaginary
/// part (c1) first, then real part (c0), 32-byte big-endian.
fn encode_ark_g2(point: &ark_bn254::G2Affine) -> [u8; 256 / 2] {
    use ark_ec::AffineRepr;
    let mut out = [0u8; 128];
    if let Some((x, y)) = point.xy() {
        out[0..32].copy_from_slice(&fq_to_be(&x.c1));
        out[32..64].copy_from_slice(&fq_to_be(&x.c0));
        out[64..96].copy_from_slice(&fq_to_be(&y.c1));
        out[96..128].copy_from_slice(&fq_to_be(&y.c0));
    }
    out
}

/// A valid bn254 G2 point (on twist, in subgroup) as a random multiple of the generator.
fn valid_bn_g2(rng: &mut Rng) -> [u8; 128] {
    use ark_ec::{AffineRepr, CurveGroup};
    let scalar = [rng.next_u64(), rng.next_u64(), rng.next_u64(), rng.next_u64()];
    let p = ark_bn254::G2Affine::generator().mul_bigint(scalar).into_affine();
    encode_ark_g2(&p)
}

fn gen_bn_g2enc(rng: &mut Rng) -> [u8; 128] {
    match rng.below(6) {
        0 | 1 | 2 => valid_bn_g2(rng),
        3 => [0u8; 128], // infinity
        4 => {
            // a coordinate == p: non-canonical, must be rejected
            let mut p = valid_bn_g2(rng);
            p[0..32].copy_from_slice(&BN_P);
            p
        }
        _ => {
            let mut p = [0u8; 128];
            rng.fill(&mut p); // usually off-twist or non-subgroup → rejected
            p
        }
    }
}

#[test]
fn diff_bn254_pairing() {
    let mut rng = Rng(0xa1b2_c3d4);
    for i in 0..iters() {
        let mut pairs = Vec::new();
        // Occasionally emit the e(P,Q)·e(-P,Q) = 1 pattern so the `true` verdict is exercised,
        // not only random (almost-always-false) products.
        if rng.below(4) == 0 {
            let p = bn_valid_g1(&mut rng);
            let mut np = p;
            let y: [u8; 32] = np[32..].try_into().unwrap();
            np[32..].copy_from_slice(&bn_neg(&y));
            let q = valid_bn_g2(&mut rng);
            pairs.extend_from_slice(&p);
            pairs.extend_from_slice(&q);
            pairs.extend_from_slice(&np);
            pairs.extend_from_slice(&q);
        } else {
            let k = (rng.below(3) + 1) as usize;
            for _ in 0..k {
                pairs.extend_from_slice(&gen_bn_g1(&mut rng));
                pairs.extend_from_slice(&gen_bn_g2enc(&mut rng));
            }
        }
        let custom = crate::bn254_pairing::pairing_check(&pairs);
        let oracle = HostCrypto.bn254_pairing_check(&pairs);
        assert_eq!(custom, oracle, "bn254_pairing diverged at #{i}, pairs={pairs:02x?}");
    }
}

// ───────────────────────── blake2f (EIP-152) ─────────────────────────────

#[test]
fn diff_blake2f() {
    let mut rng = Rng(0xb2c3_d4e5);
    for i in 0..iters() {
        let rounds = match rng.below(4) {
            0 => 0u32,
            1 => 12,
            2 => (rng.below(16) + 1) as u32,
            _ => (rng.below(64) + 1) as u32,
        };
        let mut h = [0u64; 8];
        let mut m = [0u64; 16];
        let mut t = [0u64; 2];
        for x in h.iter_mut().chain(m.iter_mut()).chain(t.iter_mut()) {
            *x = rng.next_u64();
        }
        let last = rng.below(2) == 1;

        let mut h_custom = h;
        let mut h_oracle = h;
        crate::blake2b_round::compress(rounds, &mut h_custom, &m, &t, last);
        crate::host::blake2f::compress(rounds, &mut h_oracle, &m, &t, last);
        assert_eq!(
            h_custom, h_oracle,
            "blake2f diverged at #{i}, rounds={rounds} h={h:016x?} m={m:016x?} t={t:016x?} last={last}"
        );
    }
}

#[test]
fn diff_secp256k1_recover() {
    use crate::Address;
    let mut rng = Rng(0x9abc_def0);
    for i in 0..iters() {
        let mut msg = [0u8; 32];
        let mut sig = [0u8; 64];
        rng.fill(&mut msg);
        rng.fill(&mut sig);
        let id = (rng.below(5)) as u8; // 0..4, so > 1 is exercised too
        let msg_b = crate::B256(msg);

        let oracle = HostCrypto.secp256k1_recover(&msg_b, &sig, id);
        let custom = match crate::secp256k1::recover(&msg, &sig, id) {
            crate::secp256k1::Recovery::Key(key) => HostCrypto
                .keccak256(&key)
                .0
                .get(12..)
                .and_then(Address::from_slice),
            crate::secp256k1::Recovery::Rejected => None,
        };
        assert_eq!(
            custom, oracle,
            "secp256k1_recover diverged at #{i}\n msg={msg:02x?}\n sig={sig:02x?} id={id}"
        );
    }
}
