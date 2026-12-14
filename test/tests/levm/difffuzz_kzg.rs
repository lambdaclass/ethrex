//! Differential fuzzing of the EIP-4844 point evaluation precompile (0x0a).
//!
//! Every input goes through LEVM's precompile dispatch with a gas limit (see
//! `difffuzz_precompiles`), where `NativeCrypto` verifies the proof with c-kzg (blst). The
//! reference is the EIP-4844 `point_evaluation_precompile` and the consensus-specs
//! `verify_kzg_proof` written on `ark-bls12-381`, which shares no code with blst: the versioned
//! hash is `0x01 || sha256(commitment)[1..]` (hashed with `bitcoin_hashes`), `z` and `y` must be
//! canonical scalars below the BLS modulus, the commitment and proof are ZCash-compressed G1
//! points that must decode onto the curve and into the subgroup (the infinity encoding included),
//! and the pairing check is `e(C - [y]G1, G2) == e(proof, [tau]G2 - [z]G2)` with `[tau]G2` from
//! the mainnet trusted setup. Success returns `FIELD_ELEMENTS_PER_BLOB || BLS_MODULUS` for 50000
//! gas; anything else fails.
//!
//! True cases come from polynomials of degree at most 3 committed with the first monomial G1
//! points of the mainnet setup: any such polynomial is a blob polynomial, and the proof is the
//! commitment to the quotient `(p(X) - p(z)) / (X - z)`. They are then corrupted: wrong `y` or
//! `z`, `y` or `z` at or above the modulus (the same value mod r), versioned hashes with the
//! wrong version byte or a flipped bit, points at infinity (well and badly encoded), negated,
//! swapped, off the curve, on the curve but outside the subgroup, with x at or above p or with
//! the compression flag cleared, and inputs of every length but 192. The decoders are checked
//! against the arkworks generators and the setup's own G1 and G2 generators first.
//!
//! `difffuzz_kzg_quick` runs a fixed seed as part of the regular suite. In the dev profile
//! (`debug_assertions` on), where the CI runs it, the arkworks pairings are slow, so it checks 40
//! cases instead of 400: every corruption still appears, a few times each. The release quick run
//! and the ignored `difffuzz_kzg_long` cover the rest. The long test generates cases until a
//! deadline, configured through `DIFFFUZZ_SECS` (default 60), `DIFFFUZZ_SEED` (default 1) and
//! `DIFFFUZZ_THREADS` (default 1):
//!
//! ```text
//! DIFFFUZZ_SECS=3600 DIFFFUZZ_THREADS=16 \
//!     cargo test --release -p ethrex-test --test ethrex_tests difffuzz_ -- --ignored \
//!         --skip modexp_eip198_byzantium_model
//! ```

use ark_bls12_381::{Bls12_381, Fq, Fq2, Fr, G1Affine, G1Projective, G2Affine};
use ark_ec::{AffineRepr, CurveGroup, pairing::Pairing, short_weierstrass::SWCurveConfig};
use ark_ff::{BigInt, BigInteger, Field, One, PrimeField, Zero};
use bitcoin_hashes::{Hash, sha256};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_levm::precompiles::POINT_EVALUATION;

use super::difffuzz_precompiles::{Rng, check_case, expected, gas_limit};
use crate::crypto::difffuzz_bls_crypto::env_or;

const COST: u64 = 50_000;

/// From the mainnet trusted setup (`trusted_setup.txt`): the G1 and G2 generators and the
/// monomial points `[tau^i]G1` for i = 1, 2, 3 and `[tau]G2`.
const SETUP_G1: [&str; 4] = [
    "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb",
    "ad3eb50121139aa34db1d545093ac9374ab7bca2c0f3bf28e27c8dcd8fc7cb42d25926fc0c97b336e9f0fb35e5a04c81",
    "8029c8ce0d2dce761a7f29c2df2290850c85bdfaec2955626d7acc8864aeb01fe16c9e156863dc63b6c22553910e27c1",
    "b1386c995d3101d10639e49b9e5d39b9a280dcf0f135c2e6c6928bb3ab8309a9da7178f33925768c324f11c3762cfdd5",
];
const SETUP_G2: &str = "93e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8";
const SETUP_TAU_G2: &str = "b5bfd7dd8cdeb128843bc287230af38926187075cbfbefa81009a2ce615ac53d2914e5870cb452d2afaaab24f3499f72185cbfee53492714734429b7b38608e23926c911cceceac9a36851477ba4c60b087041de621000edc98edada20c1def2";

/// `FIELD_ELEMENTS_PER_BLOB` and `BLS_MODULUS` as two big-endian words.
fn success_output() -> Vec<u8> {
    let mut out = vec![0u8; 64];
    out[30] = 0x10;
    out[32..].copy_from_slice(&Fr::MODULUS.to_bytes_be());
    out
}

// ------------------------------------------------------------------ ZCash point encoding

fn fq(b: &[u8]) -> Option<Fq> {
    let mut limbs = [0u64; 6];
    for (i, limb) in limbs.iter_mut().enumerate() {
        let end = 48 - 8 * i;
        *limb = u64::from_be_bytes(b[end - 8..end].try_into().unwrap());
    }
    Fq::from_bigint(BigInt(limbs)) // None when >= p
}

fn fr(b: &[u8]) -> Option<Fr> {
    let mut limbs = [0u64; 4];
    for (i, limb) in limbs.iter_mut().enumerate() {
        let end = 32 - 8 * i;
        *limb = u64::from_be_bytes(b[end - 8..end].try_into().unwrap());
    }
    Fr::from_bigint(BigInt(limbs)) // None when >= r
}

fn larger_fq(y: &Fq) -> bool {
    y.into_bigint() > (-*y).into_bigint()
}

fn larger_fq2(y: &Fq2) -> bool {
    if y.c1.is_zero() {
        larger_fq(&y.c0)
    } else {
        larger_fq(&y.c1)
    }
}

/// The flags in the top three bits: (compressed, infinity, sign). `None` when an infinity
/// encoding is not all zeros otherwise or the compression flag is clear.
fn flags(b: &[u8]) -> Option<(bool, bool)> {
    let (c, i, s) = (b[0] & 0x80 != 0, b[0] & 0x40 != 0, b[0] & 0x20 != 0);
    if !c {
        return None;
    }
    if i && (s || b[0] & 0x1f != 0 || b[1..].iter().any(|&x| x != 0)) {
        return None;
    }
    Some((i, s))
}

/// A compressed G1 point, decoded and validated as the consensus specs' `KeyValidate` does: on
/// the curve and in the subgroup, with infinity allowed.
fn g1_decompress(b: &[u8]) -> Option<G1Affine> {
    let (infinity, sign) = flags(b)?;
    if infinity {
        return Some(G1Affine::identity());
    }
    let mut xb = b.to_vec();
    xb[0] &= 0x1f;
    let x = fq(&xb)?;
    let mut y = (x * x * x + ark_bls12_381::g1::Config::COEFF_B).sqrt()?;
    if larger_fq(&y) != sign {
        y = -y;
    }
    let p = G1Affine::new_unchecked(x, y);
    p.is_in_correct_subgroup_assuming_on_curve().then_some(p)
}

fn g2_decompress(b: &[u8]) -> Option<G2Affine> {
    let (infinity, sign) = flags(b)?;
    if infinity {
        return Some(G2Affine::identity());
    }
    let mut c1 = b[..48].to_vec();
    c1[0] &= 0x1f;
    let x = Fq2::new(fq(&b[48..96])?, fq(&c1)?);
    let mut y = (x * x * x + ark_bls12_381::g2::Config::COEFF_B).sqrt()?;
    if larger_fq2(&y) != sign {
        y = -y;
    }
    let p = G2Affine::new_unchecked(x, y);
    p.is_in_correct_subgroup_assuming_on_curve().then_some(p)
}

/// Compresses any point on the curve, inside the subgroup or not.
fn g1_compress(p: &G1Affine) -> [u8; 48] {
    let mut out = [0u8; 48];
    if p.is_zero() {
        out[0] = 0xc0;
        return out;
    }
    out.copy_from_slice(&p.x.into_bigint().to_bytes_be());
    out[0] |= 0x80;
    if larger_fq(&p.y) {
        out[0] |= 0x20;
    }
    out
}

fn from_hex(s: &str) -> Vec<u8> {
    hex::decode(s).expect("valid hex")
}

/// The decoders against the arkworks generators, then the setup points, which must decode.
fn setup() -> ([G1Affine; 4], G2Affine) {
    assert_eq!(
        g1_decompress(&from_hex(SETUP_G1[0])),
        Some(G1Affine::generator())
    );
    assert_eq!(
        g2_decompress(&from_hex(SETUP_G2)),
        Some(G2Affine::generator())
    );
    assert_eq!(
        g1_compress(&G1Affine::generator()).to_vec(),
        from_hex(SETUP_G1[0])
    );
    let g1 = SETUP_G1.map(|h| g1_decompress(&from_hex(h)).expect("setup point decodes"));
    let tau_g2 = g2_decompress(&from_hex(SETUP_TAU_G2)).expect("setup point decodes");
    (g1, tau_g2)
}

// ------------------------------------------------------------------ reference (EIP-4844)

fn versioned_hash(commitment: &[u8]) -> [u8; 32] {
    let mut h = sha256::Hash::hash(commitment).to_byte_array();
    h[0] = 0x01;
    h
}

fn model(input: &[u8], tau_g2: &G2Affine) -> Option<Vec<u8>> {
    if input.len() != 192 {
        return None;
    }
    let commitment = &input[96..144];
    if versioned_hash(commitment) != input[..32] {
        return None;
    }
    let z = fr(&input[32..64])?;
    let y = fr(&input[64..96])?;
    let c = g1_decompress(commitment)?;
    let proof = g1_decompress(&input[144..192])?;
    let lhs = (c.into_group() - G1Affine::generator() * y).into_affine();
    let rhs = (tau_g2.into_group() - G2Affine::generator() * z).into_affine();
    let one = Bls12_381::multi_pairing(
        [lhs, (-proof.into_group()).into_affine()],
        [G2Affine::generator(), rhs],
    )
    .0
    .is_one();
    one.then(success_output)
}

// ------------------------------------------------------------------ cases

fn rand_fr(r: &mut Rng) -> Fr {
    match r.below(8) {
        0 => Fr::zero(),
        1 => Fr::one(),
        2 => -Fr::one(),
        3 => Fr::from(r.below(1000)),
        _ => Fr::from_be_bytes_mod_order(&r.bytes(32)),
    }
}

fn enc_fr(v: &Fr) -> [u8; 32] {
    v.into_bigint().to_bytes_be().try_into().unwrap()
}

/// A point on the curve outside the subgroup: almost every point is, the cofactor being ~2^125.
fn off_subgroup(r: &mut Rng) -> G1Affine {
    loop {
        let x = Fq::from_be_bytes_mod_order(&r.bytes(48));
        if let Some(y) = (x * x * x + ark_bls12_381::g1::Config::COEFF_B).sqrt() {
            let p = G1Affine::new_unchecked(x, y);
            if !p.is_in_correct_subgroup_assuming_on_curve() {
                return p;
            }
        }
    }
}

/// A compressed encoding whose x has no point on the curve.
fn off_curve(r: &mut Rng) -> [u8; 48] {
    loop {
        let x = Fq::from_be_bytes_mod_order(&r.bytes(48));
        if (x * x * x + ark_bls12_381::g1::Config::COEFF_B)
            .sqrt()
            .is_none()
        {
            let mut out = [0u8; 48];
            out.copy_from_slice(&x.into_bigint().to_bytes_be());
            out[0] |= 0x80 | ((r.below(2) as u8) << 5);
            return out;
        }
    }
}

/// A corrupted 48-byte point encoding.
fn bad_point(r: &mut Rng, good: &[u8; 48]) -> [u8; 48] {
    let mut out = *good;
    match r.below(9) {
        0 => {
            out = [0; 48];
            out[0] = 0xc0; // infinity, well formed
        }
        1 => {
            out = [0; 48];
            out[0] = r.pick(&[0xe0, 0xc1, 0x40, 0x00]); // infinity, badly formed
            if r.below(2) == 0 {
                out[47] = 1;
                out[0] = 0xc0;
            }
        }
        2 => out[0] ^= 0x20, // the negated point
        3 => out[0] &= 0x7f, // compression flag cleared
        4 => {
            // x = p, or x + p when it fits in the 381 bits.
            let p = Fq::MODULUS.to_bytes_be();
            out.copy_from_slice(&p);
            out[0] |= 0x80;
        }
        5 => out = off_curve(r),
        6 => out = g1_compress(&off_subgroup(r)),
        7 => out = g1_compress(&G1Affine::generator()),
        _ => {
            let bit = r.below(384) as usize;
            out[bit / 8] ^= 1 << (bit % 8);
        }
    }
    out
}

fn gen_input(r: &mut Rng, g1: &[G1Affine; 4]) -> Vec<u8> {
    let degree = r.below(4) as usize;
    let coeffs: Vec<Fr> = (0..=degree).map(|_| rand_fr(r)).collect();
    let z = rand_fr(r);
    // Horner for p(z), and synthetic division by (X - z) for the quotient.
    let mut y = Fr::zero();
    let mut quotient = vec![Fr::zero(); degree];
    for i in (0..=degree).rev() {
        if i < degree {
            quotient[i] = y;
        }
        y = y * z + coeffs[i];
    }
    let commit = |cs: &[Fr]| -> G1Affine {
        cs.iter()
            .zip(g1)
            .map(|(c, p)| *p * c)
            .sum::<G1Projective>()
            .into_affine()
    };
    let mut commitment = g1_compress(&commit(&coeffs));
    let mut proof = g1_compress(&commit(&quotient));
    let (mut z, mut y) = (enc_fr(&z), enc_fr(&y));
    let mut hash_ok = true;
    // One case in four stays valid; the others draw one or two corruptions, some of them none.
    let rounds = if r.below(4) == 0 { 0 } else { 1 + r.below(2) };
    for _ in 0..rounds {
        match r.below(14) {
            0..=3 => {} // valid
            4 => y = enc_fr(&(fr(&y).unwrap_or_default() + Fr::one())),
            5 => z = enc_fr(&(fr(&z).unwrap_or_default() + Fr::one())),
            6 | 7 => {
                // At or above the modulus: the same value mod r, or r and 2^256 - 1.
                let v = if r.below(2) == 0 { &mut y } else { &mut z };
                let mut big = Fr::MODULUS;
                match r.below(3) {
                    0 => {
                        let mut add = BigInt::<4>::zero();
                        for (i, limb) in add.0.iter_mut().enumerate() {
                            *limb =
                                u64::from_be_bytes(v[24 - 8 * i..32 - 8 * i].try_into().unwrap());
                        }
                        big.add_with_carry(&add);
                    }
                    1 => {}
                    _ => big = BigInt([u64::MAX; 4]),
                }
                *v = big.to_bytes_be().try_into().unwrap();
            }
            8 | 9 => commitment = bad_point(r, &commitment),
            10 | 11 => proof = bad_point(r, &proof),
            12 => std::mem::swap(&mut commitment, &mut proof),
            _ => hash_ok = false,
        }
    }
    let mut hash = versioned_hash(&commitment);
    if !hash_ok {
        match r.below(3) {
            0 => hash[0] = r.pick(&[0x00, 0x02, 0xff]),
            1 => {
                let bit = 8 + r.below(248) as usize;
                hash[bit / 8] ^= 1 << (bit % 8);
            }
            _ => hash = versioned_hash(&proof),
        }
    }
    let mut input = hash.to_vec();
    input.extend_from_slice(&z);
    input.extend_from_slice(&y);
    input.extend_from_slice(&commitment);
    input.extend_from_slice(&proof);
    if r.below(12) == 0 {
        let len = match r.below(2) {
            0 => r.pick(&[0usize, 1, 32, 144, 191, 193, 224]),
            _ => r.below(400) as usize,
        };
        input.resize(len, 0);
    }
    input
}

/// Returns (cases, true results, mismatches).
fn run(r: &mut Rng, n: usize, g1: &[G1Affine; 4], tau_g2: &G2Affine) -> (usize, usize, usize) {
    let providers: [(&str, &dyn Crypto); 1] = [("NativeCrypto", &NativeCrypto)];
    let (mut trues, mut bad) = (0, 0);
    for _ in 0..n {
        let input = gen_input(r, g1);
        let out = model(&input, tau_g2);
        if out.is_some() {
            trues += 1;
        }
        let gas = gas_limit(r, COST);
        let exp = expected(COST, out, gas);
        check_case(
            "POINT_EVALUATION",
            POINT_EVALUATION.address,
            &input,
            gas,
            &exp,
            &providers,
            &mut bad,
        );
    }
    (n, trues, bad)
}

/// Unoptimized builds run the arkworks pairings far slower, so they run fewer cases.
const QUICK_CASES: usize = if cfg!(debug_assertions) { 40 } else { 400 };

#[test]
pub(crate) fn difffuzz_kzg_quick() {
    let (g1, tau_g2) = setup();
    let mut r = Rng(0x4844_0A0A);
    let (n, trues, bad) = run(&mut r, QUICK_CASES, &g1, &tau_g2);
    eprintln!("difffuzz_kzg_quick: cases={n} true={trues} mismatches={bad}");
    assert!(trues > QUICK_CASES / 8, "too few true proofs: {trues}");
    assert_eq!(bad, 0);
}

#[test]
#[ignore = "long-running differential fuzzer, see the module docs"]
fn difffuzz_kzg_long() {
    let (g1, tau_g2) = setup();
    let secs: u64 = env_or("DIFFFUZZ_SECS", 60);
    let seed: u64 = env_or("DIFFFUZZ_SEED", 1);
    let threads: usize = env_or("DIFFFUZZ_THREADS", 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            std::thread::spawn(move || {
                let mut r = Rng(seed ^ (t as u64).wrapping_mul(0xA24B_AED4_963E_E407));
                let (mut n, mut trues, mut bad) = (0, 0, 0);
                while std::time::Instant::now() < deadline {
                    let (a, b, c) = run(&mut r, 50, &g1, &tau_g2);
                    n += a;
                    trues += b;
                    bad += c;
                }
                (n, trues, bad)
            })
        })
        .collect();
    let (mut n, mut trues, mut bad) = (0, 0, 0);
    for h in handles {
        let (a, b, c) = h.join().unwrap();
        n += a;
        trues += b;
        bad += c;
    }
    eprintln!(
        "difffuzz_kzg_long: seed={seed} threads={threads} secs={secs} cases={n} true={trues} \
         mismatches={bad}"
    );
    assert_eq!(bad, 0);
}
