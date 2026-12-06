//! Published precompile vectors (`tests/data/*.tsv`, expected outputs from the execution spec)
//! turned into calls of the `Crypto` trait. Shared by `tests/vectors.rs`, which checks the host
//! arm against the spec's outputs, by `examples/emit-vectors.rs`, which writes
//! [`crypto_test_calls`] for the `crypto-test` ZisK guest, and by `tests/zisk_vector_coverage.rs`,
//! which checks that those calls reach every branch of the ZisK arm.
//!
//! A vector's input is the precompile's call data. [`call`] does what the spec's precompile does
//! before it reaches the primitive (length checks, zero padding, ECRECOVER's `v`) and returns the
//! `crypto::ops` call, or the precompile's output when the spec decides without the primitive;
//! [`finish`] maps the primitive's result back to the precompile's output.

// Each of the three targets that include this module uses a different part of it.
#![allow(dead_code)]

use crypto::ops::{Op, Outcome, encode, encode_parts};
use primitives::{U256, hex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ecrecover,
    Sha256,
    Ripemd160,
    Modexp,
    Bn254Add,
    Bn254Mul,
    Bn254Pairing,
    Blake2f,
    P256Verify,
    KzgPointEvaluation,
    Bls12G1Add,
    Bls12G1Msm,
    Bls12G2Add,
    Bls12G2Msm,
    Bls12Pairing,
    Bls12MapFpToG1,
    Bls12MapFp2ToG2,
}

/// Every vector file with the precompile it targets.
pub const FILES: [(&str, Kind, &str); 17] = [
    (
        "ecrecover",
        Kind::Ecrecover,
        include_str!("../data/ecrecover.tsv"),
    ),
    ("sha256", Kind::Sha256, include_str!("../data/sha256.tsv")),
    (
        "ripemd160",
        Kind::Ripemd160,
        include_str!("../data/ripemd160.tsv"),
    ),
    ("modexp", Kind::Modexp, include_str!("../data/modexp.tsv")),
    (
        "bn254_add",
        Kind::Bn254Add,
        include_str!("../data/bn254_add.tsv"),
    ),
    (
        "bn254_mul",
        Kind::Bn254Mul,
        include_str!("../data/bn254_mul.tsv"),
    ),
    (
        "bn254_pairing",
        Kind::Bn254Pairing,
        include_str!("../data/bn254_pairing.tsv"),
    ),
    (
        "blake2f",
        Kind::Blake2f,
        include_str!("../data/blake2f.tsv"),
    ),
    (
        "p256verify",
        Kind::P256Verify,
        include_str!("../data/p256verify.tsv"),
    ),
    (
        "kzg",
        Kind::KzgPointEvaluation,
        include_str!("../data/kzg.tsv"),
    ),
    (
        "bls12_g1add",
        Kind::Bls12G1Add,
        include_str!("../data/bls12_g1add.tsv"),
    ),
    (
        "bls12_g1msm",
        Kind::Bls12G1Msm,
        include_str!("../data/bls12_g1msm.tsv"),
    ),
    (
        "bls12_g2add",
        Kind::Bls12G2Add,
        include_str!("../data/bls12_g2add.tsv"),
    ),
    (
        "bls12_g2msm",
        Kind::Bls12G2Msm,
        include_str!("../data/bls12_g2msm.tsv"),
    ),
    (
        "bls12_pairing",
        Kind::Bls12Pairing,
        include_str!("../data/bls12_pairing.tsv"),
    ),
    (
        "bls12_map_fp_to_g1",
        Kind::Bls12MapFpToG1,
        include_str!("../data/bls12_map_fp_to_g1.tsv"),
    ),
    (
        "bls12_map_fp2_to_g2",
        Kind::Bls12MapFp2ToG2,
        include_str!("../data/bls12_map_fp2_to_g2.tsv"),
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expected {
    /// The precompile raises an exceptional halt.
    Halt,
    Output(Vec<u8>),
}

pub struct Vector {
    pub name: String,
    pub input: Vec<u8>,
    pub expected: Expected,
}

/// The vectors of one file: `name \t input hex \t output hex or !`, `#` lines skipped.
pub fn parse(text: &str) -> Vec<Vector> {
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let [name, input, expected] = fields[..] else {
                panic!("malformed vector line: {line}");
            };
            Vector {
                name: name.to_string(),
                input: hex::decode(input).expect("input hex"),
                expected: match expected {
                    "!" => Expected::Halt,
                    output => Expected::Output(hex::decode(output).expect("output hex")),
                },
            }
        })
        .collect()
}

/// The spec's `buffer_read`: `size` bytes from `start`, zero-padded past the end.
fn buffer_read(data: &[u8], start: usize, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size];
    if let Some(available) = data.get(start..) {
        let copied = available.len().min(size);
        out[..copied].copy_from_slice(&available[..copied]);
    }
    out
}

fn word(data: &[u8], start: usize) -> U256 {
    U256::from_be_bytes(&buffer_read(data, start, 32).try_into().unwrap())
}

fn length(data: &[u8], start: usize) -> Option<usize> {
    word(data, start)
        .to_u64()
        .and_then(|value| usize::try_from(value).ok())
}

/// The `crypto::ops` call the precompile makes for `input`, or its output when it decides
/// without the primitive.
pub fn call(kind: Kind, input: &[u8]) -> Result<Vec<u8>, Expected> {
    let fixed_length = |required: usize| {
        if input.len() == required {
            Ok(())
        } else {
            Err(Expected::Halt)
        }
    };
    let pairs = |pair: usize| {
        if input.is_empty() || !input.len().is_multiple_of(pair) {
            Err(Expected::Halt)
        } else {
            Ok(())
        }
    };
    match kind {
        Kind::Ecrecover => {
            let data = buffer_read(input, 0, 128);
            let v = word(&data, 32);
            if v != U256::from_u64(27) && v != U256::from_u64(28) {
                return Err(Expected::Output(Vec::new()));
            }
            let mut arguments = data[..32].to_vec();
            arguments.extend_from_slice(&data[64..128]);
            arguments.push(u8::from(v == U256::from_u64(28)));
            Ok(encode(Op::Secp256k1Recover, &arguments))
        }
        Kind::Sha256 => Ok(encode(Op::Sha256, input)),
        Kind::Ripemd160 => Ok(encode(Op::Ripemd160, input)),
        Kind::Modexp => {
            let limit = crypto::MODEXP_MAX_LEN;
            let (Some(base_length), Some(exponent_length), Some(modulus_length)) =
                (length(input, 0), length(input, 32), length(input, 64))
            else {
                return Err(Expected::Halt);
            };
            if base_length > limit || exponent_length > limit || modulus_length > limit {
                return Err(Expected::Halt);
            }
            if base_length == 0 && modulus_length == 0 {
                return Err(Expected::Output(Vec::new()));
            }
            let mut arguments = Vec::new();
            for length in [base_length, exponent_length, modulus_length] {
                arguments.extend_from_slice(&(length as u32).to_be_bytes());
            }
            arguments.extend(buffer_read(input, 96, base_length));
            arguments.extend(buffer_read(input, 96 + base_length, exponent_length));
            arguments.extend(buffer_read(
                input,
                96 + base_length + exponent_length,
                modulus_length,
            ));
            Ok(encode(Op::Modexp, &arguments))
        }
        Kind::Bn254Add => Ok(encode(Op::Bn254Add, &buffer_read(input, 0, 128))),
        Kind::Bn254Mul => Ok(encode(Op::Bn254Mul, &buffer_read(input, 0, 96))),
        Kind::Bn254Pairing => {
            if !input.len().is_multiple_of(crypto::BN254_PAIR_LEN) {
                return Err(Expected::Halt);
            }
            Ok(encode(Op::Bn254Pairing, input))
        }
        Kind::Blake2f => {
            fixed_length(213)?;
            if input[212] > 1 {
                return Err(Expected::Halt);
            }
            Ok(encode(Op::Blake2f, input))
        }
        Kind::P256Verify => {
            if input.len() != 160 {
                return Err(Expected::Output(Vec::new()));
            }
            Ok(encode(Op::Secp256r1Verify, input))
        }
        Kind::KzgPointEvaluation => Ok(encode(Op::KzgPointEvaluation, input)),
        Kind::Bls12G1Add => fixed_length(256).map(|()| encode(Op::Bls12G1Add, input)),
        Kind::Bls12G1Msm => {
            pairs(crypto::BLS12_G1_MSM_PAIR_LEN).map(|()| encode(Op::Bls12G1Msm, input))
        }
        Kind::Bls12G2Add => fixed_length(512).map(|()| encode(Op::Bls12G2Add, input)),
        Kind::Bls12G2Msm => {
            pairs(crypto::BLS12_G2_MSM_PAIR_LEN).map(|()| encode(Op::Bls12G2Msm, input))
        }
        Kind::Bls12Pairing => {
            pairs(crypto::BLS12_PAIR_LEN).map(|()| encode(Op::Bls12Pairing, input))
        }
        Kind::Bls12MapFpToG1 => fixed_length(64).map(|()| encode(Op::Bls12MapFpToG1, input)),
        Kind::Bls12MapFp2ToG2 => fixed_length(128).map(|()| encode(Op::Bls12MapFp2ToG2, input)),
    }
}

/// The precompile's output for the primitive's outcome.
pub fn finish(kind: Kind, outcome: Outcome) -> Expected {
    let result = match outcome {
        Outcome::Malformed => panic!("the vector made a malformed {kind:?} call"),
        Outcome::Rejected => {
            return match kind {
                Kind::Ecrecover | Kind::P256Verify => Expected::Output(Vec::new()),
                _ => Expected::Halt,
            };
        }
        Outcome::Result(result) => result,
    };
    let left_padded = |bytes: &[u8]| {
        let mut word = vec![0u8; 32 - bytes.len()];
        word.extend_from_slice(bytes);
        word
    };
    Expected::Output(match kind {
        Kind::Ecrecover | Kind::Ripemd160 | Kind::Bn254Pairing | Kind::Bls12Pairing => {
            left_padded(&result)
        }
        Kind::P256Verify if result == [1] => left_padded(&result),
        Kind::P256Verify => Vec::new(),
        _ => result,
    })
}

/// The precompile's output for `input` with `crypto`, through the same call the ZisK guest
/// makes.
pub fn precompile<C: crypto::Crypto>(crypto: &C, kind: Kind, input: &[u8]) -> Expected {
    match call(kind, input) {
        Ok(call) => finish(kind, crypto::ops::execute(crypto, &call)),
        Err(decided) => decided,
    }
}

/// The calls the `crypto-test` ZisK guest runs, as `(source, label, call)`: keccak256 at the
/// lengths around the memo's and the sponge's boundaries, every published vector whose
/// precompile reaches the primitive, [`parts_calls`], [`keccak_boundary_parts_calls`],
/// [`zisk_branch_calls`], [`one_pair_calls`], [`recovery_calls`], [`g2_msm_calls`],
/// [`bn254_calls`], [`long_modexp_calls`] and [`bn254_pairing_calls`].
pub fn crypto_test_calls() -> Vec<(String, String, Vec<u8>)> {
    let mut calls = Vec::new();
    for (label, call) in parts_calls() {
        calls.push(("parts".to_string(), label, call));
    }
    for (label, call) in keccak_boundary_parts_calls() {
        calls.push(("keccak-boundaries".to_string(), label, call));
    }
    for length in [
        0usize, 1, 20, 32, 64, 135, 136, 137, 271, 272, 273, 300, 1000,
    ] {
        let data: Vec<u8> = (0..length).map(|i| (i * 31 + 7) as u8).collect();
        calls.push((
            "keccak".to_string(),
            format!("length {length}"),
            encode(Op::Keccak256, &data),
        ));
    }
    for (file, kind, text) in FILES {
        for vector in parse(text) {
            if let Ok(call) = call(kind, &vector.input) {
                calls.push((file.to_string(), vector.name, call));
            }
        }
    }
    for (label, call) in zisk_branch_calls() {
        calls.push(("zisk-branches".to_string(), label.to_string(), call));
    }
    for (label, call) in modexp_path_calls() {
        calls.push(("modexp-paths".to_string(), label, call));
    }
    for (label, call) in long_modexp_calls() {
        calls.push(("modexp-long".to_string(), label, call));
    }
    for (label, call) in blake2f_round_calls() {
        calls.push(("blake2f-rounds".to_string(), label, call));
    }
    for (label, call) in one_pair_calls() {
        calls.push(("one-pair".to_string(), label, call));
    }
    for (label, call) in recovery_calls() {
        calls.push(("recovery".to_string(), label, call));
    }
    for (label, call) in g2_msm_calls() {
        calls.push(("g2-msm".to_string(), label, call));
    }
    for (label, call) in bn254_calls() {
        calls.push(("bn254".to_string(), label, call));
    }
    for (label, call) in bn254_pairing_calls() {
        calls.push(("bn254-pairing".to_string(), label, call));
    }
    for (label, call) in kzg_calls() {
        calls.push(("kzg".to_string(), label, call));
    }
    for (label, call) in bls12_pairing_calls() {
        calls.push(("bls12-pairing".to_string(), label, call));
    }
    for (label, call) in bls12_add_and_map_calls() {
        calls.push(("bls12-add-map".to_string(), label, call));
    }
    for (label, call) in g2_msm_membership_calls() {
        calls.push(("g2-msm-membership".to_string(), label, call));
    }
    calls
}

/// BN254 pairing checks of several pairs at the ZisK arm's branches (`src/bn254_pairing.rs`),
/// built from multiples of the generators so that each verdict is known, the host arm deciding
/// the expected output:
/// - 2, 3, 12 and 24 pairs that pair to 1, and the same with one more pair, which then do not;
/// - pairs with a point at infinity in G1 or G2 among finite ones, and only such pairs;
/// - after a valid pair: a G1 point off the curve, a G2 part at p in each position, a G2 point
///   off the twist, and one on the twist outside G2;
/// - G2 points with a component of order 10069 or of h2's 241-bit factor, alone or added to a G2
///   point, in one pair (G1 finite or at infinity) and after a valid pair.
fn bn254_pairing_calls() -> Vec<(String, Vec<u8>)> {
    use ark_bn254::{Fq, Fq2, Fr, G1Projective, G2Affine, G2Projective};
    use ark_ec::{AffineRepr, CurveGroup, PrimeGroup};
    use ark_ff::{BigInteger, Field, PrimeField};

    let be = |value: Fq| -> Vec<u8> { value.into_bigint().to_bytes_be() };
    let g1 = |k: Fr| -> Vec<u8> {
        let point = (G1Projective::generator() * k).into_affine();
        point
            .xy()
            .map_or(vec![0; 64], |(x, y)| [be(x), be(y)].concat())
    };
    let g2_bytes = |point: &G2Affine| -> Vec<u8> {
        point.xy().map_or(vec![0; 128], |(x, y)| {
            [be(x.c1), be(x.c0), be(y.c1), be(y.c0)].concat()
        })
    };
    let g2 = |k: Fr| g2_bytes(&(G2Projective::generator() * k).into_affine());
    let pair = |a: Fr, b: Fr| [g1(a), g2(b)].concat();
    let one = Fr::ONE;
    // Couples e(a·P, b·Q)·e(−ab·P, Q), which pair to 1.
    let couples = |count: u64| -> Vec<u8> {
        (1..=count)
            .flat_map(|i| {
                let (a, b) = (Fr::from(7 * i + 3), Fr::from(11 * i + 5));
                [pair(a, b), pair(-(a * b), one)].concat()
            })
            .collect()
    };
    let mut calls = Vec::new();
    for count in [1u64, 6, 12] {
        let to_one = couples(count);
        let not_to_one = [to_one.clone(), pair(one, one)].concat();
        calls.push((format!("{} pairs that pair to 1", 2 * count), to_one));
        calls.push((format!("{} pairs that do not", 2 * count + 1), not_to_one));
    }
    let (a, b, c) = (Fr::from(5u64), Fr::from(9u64), Fr::from(13u64));
    let infinity1 = vec![0u8; 64];
    let infinity2 = vec![0u8; 128];
    calls.push((
        "a pair with G1 at infinity between finite ones".to_string(),
        [pair(a, b), infinity1.clone(), g2(c), pair(-(a * b), one)].concat(),
    ));
    calls.push((
        "a pair with G2 at infinity between finite ones".to_string(),
        [pair(a, b), g1(c), infinity2.clone(), pair(-(a * b), one)].concat(),
    ));
    calls.push((
        "pairs that each have a point at infinity".to_string(),
        [infinity1.clone(), g2(a), g1(b), infinity2.clone()].concat(),
    ));
    calls.push((
        "a finite pair and a pair with a point at infinity, not to 1".to_string(),
        [pair(a, b), infinity1, g2(c)].concat(),
    ));
    let valid = pair(a, b);
    let p_bytes = Fq::MODULUS.to_bytes_be();
    let mut off_curve = pair(c, one);
    off_curve[63] ^= 1;
    calls.push((
        "a G1 point off the curve after a valid pair".to_string(),
        [valid.clone(), off_curve].concat(),
    ));
    for (part, name) in ["x imaginary", "x real", "y imaginary", "y real"]
        .into_iter()
        .enumerate()
    {
        let mut at_p = pair(c, one);
        let at = 64 + 32 * part;
        at_p[at..at + 32].copy_from_slice(&p_bytes);
        calls.push((
            format!("a G2 {name} part at p after a valid pair"),
            [valid.clone(), at_p].concat(),
        ));
    }
    let mut off_twist = pair(c, one);
    off_twist[191] ^= 1;
    calls.push((
        "a G2 point off the twist after a valid pair".to_string(),
        [valid.clone(), off_twist].concat(),
    ));
    let mut x = Fq2::new(Fq::ONE, Fq::ONE);
    let outside = loop {
        if let Some(point) = G2Affine::get_point_from_x_unchecked(x, false)
            && !point.is_in_correct_subgroup_assuming_on_curve()
        {
            break point;
        }
        x += Fq2::ONE;
    };
    calls.push((
        "a G2 point on the twist outside G2 after a valid pair".to_string(),
        [valid.clone(), g1(c), g2_bytes(&outside)].concat(),
    ));
    // Twist points with a component of each order dividing the cofactor h2 = 2p − r =
    // 10069·q241, alone and added to a G2 point: [r·q241]·outside has order 10069 and
    // [r·10069]·outside order q241.
    let mut h2 = Fq::MODULUS;
    assert!(!h2.mul2(), "2p fits 256 bits");
    assert!(!h2.sub_with_borrow(&Fr::MODULUS), "2p > r");
    let mut q241 = h2;
    let mut remainder = 0u128;
    for limb in q241.0.iter_mut().rev() {
        let current = (remainder << 64) | u128::from(*limb);
        *limb = (current / 10069) as u64;
        remainder = current % 10069;
    }
    assert_eq!(remainder, 0, "10069 divides h2");
    let cleared = outside.mul_bigint(Fr::MODULUS);
    let member = (G2Projective::generator() * c).into_affine();
    for (name, component) in [
        ("order 10069", cleared.into_affine().mul_bigint(q241)),
        ("order q241", cleared.into_affine().mul_bigint([10069u64])),
    ] {
        let component = component.into_affine();
        assert!(!component.is_zero(), "a component of that order");
        let mixed = (member + component).into_affine();
        calls.push((
            format!("one pair with a G2 point of {name}"),
            [g1(a), g2_bytes(&component)].concat(),
        ));
        calls.push((
            format!("one pair with a G2 point plus one of {name}"),
            [g1(a), g2_bytes(&mixed)].concat(),
        ));
        calls.push((
            format!("one pair with G1 at infinity and a G2 point of {name}"),
            [vec![0u8; 64], g2_bytes(&component)].concat(),
        ));
        calls.push((
            format!("a G2 point plus one of {name} after a valid pair"),
            [valid.clone(), g1(c), g2_bytes(&mixed)].concat(),
        ));
    }
    calls
        .into_iter()
        .map(|(label, input)| (label, encode(Op::Bn254Pairing, &input)))
        .collect()
}

/// ECADD and ECMUL calls at the ZisK arm's branches (`src/bn254_g1.rs`), whose expected outputs
/// the host arm decides:
/// - P + P, P + (-P), distinct points, and the point at infinity on either side and on both;
/// - a coordinate at p, an x or a y lifted by p, a point off the curve and (0, 1), each next to a
///   valid point and to infinity, in both positions;
/// - ECMUL of a point by 0, 1, 2, r - 1, r, r + 1 and 2^256 - 1, of infinity, and of each
///   invalid encoding by 0.
fn bn254_calls() -> Vec<(String, Vec<u8>)> {
    use crypto::{Crypto, HostCrypto};

    let word = |hex: &str| -> Vec<u8> { hex::decode(hex).expect("hex") };
    let p = word("30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47");
    let r = word("30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001");
    let mut generator = [0u8; 64];
    generator[31] = 1;
    generator[63] = 2;
    let scalar = |last: u8| -> [u8; 32] {
        let mut out = [0u8; 32];
        out[31] = last;
        out
    };
    let multiple = |k: &[u8; 32]| {
        HostCrypto
            .bn254_g1_mul(&generator, k)
            .expect("a valid point")
    };
    let point = multiple(&[0x5a; 32]);
    let other = multiple(&[0x3c; 32]);
    // -P as [r - 1]P.
    let mut r_minus_one: [u8; 32] = r.clone().try_into().expect("32 bytes");
    r_minus_one[31] -= 1;
    let opposite = HostCrypto
        .bn254_g1_mul(&point, &r_minus_one)
        .expect("a valid point");
    let infinity = [0u8; 64];
    let mut x_at_p = point;
    x_at_p[..32].copy_from_slice(&p);
    let mut y_at_p = point;
    y_at_p[32..].copy_from_slice(&p);
    // The generator's x, 1, lifted by p: the same residue, not reduced.
    let mut lifted = generator;
    lifted[..32].copy_from_slice(&p);
    lifted[31] += 1;
    // The generator's y, 2, lifted by p.
    let mut lifted_y = generator;
    lifted_y[32..].copy_from_slice(&p);
    lifted_y[63] += 2;
    let mut off_curve = point;
    off_curve[63] ^= 1;
    let mut zero_x = [0u8; 64];
    zero_x[63] = 1;
    let invalid = [
        ("x at p", x_at_p),
        ("y at p", y_at_p),
        ("x lifted by p", lifted),
        ("y lifted by p", lifted_y),
        ("off the curve", off_curve),
        ("(0, 1)", zero_x),
    ];
    let add = |a: &[u8; 64], b: &[u8; 64]| encode(Op::Bn254Add, &[&a[..], &b[..]].concat());
    let mul = |a: &[u8; 64], k: &[u8; 32]| encode(Op::Bn254Mul, &[&a[..], &k[..]].concat());
    let mut calls = vec![
        ("add P + P".to_string(), add(&point, &point)),
        ("add P + (-P)".to_string(), add(&point, &opposite)),
        ("add P + Q".to_string(), add(&point, &other)),
        ("add P + infinity".to_string(), add(&point, &infinity)),
        ("add infinity + P".to_string(), add(&infinity, &point)),
        (
            "add infinity + infinity".to_string(),
            add(&infinity, &infinity),
        ),
    ];
    for (name, bad) in &invalid {
        for (partner_name, partner) in [("P", &point), ("infinity", &infinity)] {
            calls.push((format!("add {name} + {partner_name}"), add(bad, partner)));
            calls.push((format!("add {partner_name} + {name}"), add(partner, bad)));
        }
        calls.push((format!("mul {name} by 0"), mul(bad, &scalar(0))));
    }
    let mut r_plus_one = r_minus_one;
    r_plus_one[31] += 2;
    let r: [u8; 32] = r.try_into().expect("32 bytes");
    for (name, k) in [
        ("0", scalar(0)),
        ("1", scalar(1)),
        ("2", scalar(2)),
        ("r - 1", r_minus_one),
        ("r", r),
        ("r + 1", r_plus_one),
        ("2^256 - 1", [0xff; 32]),
    ] {
        calls.push((format!("mul P by {name}"), mul(&point, &k)));
        calls.push((format!("mul infinity by {name}"), mul(&infinity, &k)));
    }
    calls
}

/// BLS12_G2ADD, BLS12_MAP_FP2_TO_G2 and BLS12_MAP_FP_TO_G1 calls at the ZisK arm's branches
/// (`src/bls12_twist.rs`, `src/bls12_g1.rs`), whose expected outputs the host arm decides:
/// - G2 additions of distinct G2 points, of a point to itself, of opposite points, with the point
///   at infinity on either side or both, and of twist points outside G2;
/// - G2 additions with each element at p and with a point off the twist, in either position;
/// - maps to G2 of 0 (the exceptional SWU denominator), ±1, (0, 1) (sgn0 reading c1) and others
///   whose g(x1) is and is not a square, and of elements at p;
/// - maps to G1 of the three roots of the exceptional denominator, 0 and ±√(−1/11), ±1 and others
///   whose g(x1) is and is not a square, and of an element at p.
fn bls12_add_and_map_calls() -> Vec<(String, Vec<u8>)> {
    use blst::{
        BLST_ERROR, blst_fp, blst_fp_cneg, blst_fp_from_uint64, blst_fp_inverse, blst_fp_sqrt,
        blst_fp2_cneg, blst_p2, blst_p2_affine, blst_p2_affine_generator, blst_p2_affine_serialize,
        blst_p2_from_affine, blst_p2_mult, blst_p2_to_affine, blst_p2_uncompress,
        blst_uint64_from_fp,
    };

    let element = |limbs: &[u64; 6]| -> Vec<u8> {
        let mut out = vec![0u8; 16];
        for limb in limbs.iter().rev() {
            out.extend(limb.to_be_bytes());
        }
        out
    };
    let p: [u64; 6] = [
        0xB9FE_FFFF_FFFF_AAAB,
        0x1EAB_FFFE_B153_FFFF,
        0x6730_D2A0_F6B0_F624,
        0x6477_4B84_F385_12BF,
        0x4B1B_A7B6_434B_ACD7,
        0x1A01_11EA_397F_E69A,
    ];
    let mut minus_one = p;
    minus_one[0] -= 1;
    let small = |value: u64| -> [u64; 6] { [value, 0, 0, 0, 0, 0] };
    let encode_g2 = |q: &blst_p2_affine| -> Vec<u8> {
        let mut raw = [0u8; 192];
        // SAFETY: 192 writable bytes and a live point.
        unsafe { blst_p2_affine_serialize(raw.as_mut_ptr(), q) };
        if raw[0] & 0x40 != 0 {
            return vec![0; 256];
        }
        [&raw[48..96], &raw[..48], &raw[144..], &raw[96..144]]
            .iter()
            .flat_map(|half| [&[0u8; 16][..], half].concat())
            .collect()
    };
    let g2 = |seed: u8| -> blst_p2_affine {
        let mut k = [seed; 32];
        k[31] = 0x1f;
        let mut projective = blst_p2::default();
        let mut product = blst_p2::default();
        let mut out = blst_p2_affine::default();
        // SAFETY: blst's generator, live points and 32 scalar bytes.
        unsafe {
            blst_p2_from_affine(&mut projective, blst_p2_affine_generator());
            blst_p2_mult(&mut product, &projective, k.as_ptr(), 256);
            blst_p2_to_affine(&mut out, &product);
        }
        out
    };
    let negated = |q: &blst_p2_affine| -> blst_p2_affine {
        let mut out = *q;
        // SAFETY: live elements.
        unsafe { blst_fp2_cneg(&mut out.y, &q.y, true) };
        out
    };
    let outside = (1u8..)
        .find_map(|x| {
            let mut bytes = [0u8; 96];
            bytes[0] = 0x80;
            bytes[95] = x;
            let mut q = blst_p2_affine::default();
            // SAFETY: 96 readable bytes and a writable point.
            (unsafe { blst_p2_uncompress(&mut q, bytes.as_ptr()) } == BLST_ERROR::BLST_SUCCESS)
                .then_some(q)
        })
        .expect("a twist point");
    let add = |a: &[u8], b: &[u8]| encode(Op::Bls12G2Add, &[a, b].concat());
    let (a, b) = (encode_g2(&g2(3)), encode_g2(&g2(5)));
    let infinity = vec![0u8; 256];
    let mut calls = vec![
        ("g2 add of distinct points".to_string(), add(&a, &b)),
        ("g2 add of a point to itself".to_string(), add(&a, &a)),
        (
            "g2 add of opposite points".to_string(),
            add(&a, &encode_g2(&negated(&g2(3)))),
        ),
        (
            "g2 add of a point and infinity".to_string(),
            add(&a, &infinity),
        ),
        (
            "g2 add of infinity and a point".to_string(),
            add(&infinity, &a),
        ),
        (
            "g2 add of two points at infinity".to_string(),
            add(&infinity, &infinity),
        ),
        (
            "g2 add of a point outside G2 to itself".to_string(),
            add(&encode_g2(&outside), &encode_g2(&outside)),
        ),
        (
            "g2 add of a point outside G2 and a G2 point".to_string(),
            add(&encode_g2(&outside), &a),
        ),
    ];
    for index in 0..4 {
        let mut bad = a.clone();
        bad[index * 64..(index + 1) * 64].copy_from_slice(&element(&p));
        calls.push((
            format!("g2 add, element {index} at p, first"),
            add(&bad, &b),
        ));
        calls.push((
            format!("g2 add, element {index} at p, second"),
            add(&b, &bad),
        ));
    }
    let mut off_twist = a.clone();
    off_twist[255] ^= 1;
    calls.push((
        "g2 add, first off the twist".to_string(),
        add(&off_twist, &b),
    ));
    calls.push((
        "g2 add, second off the twist".to_string(),
        add(&b, &off_twist),
    ));
    let map2 = |c0: &[u64; 6], c1: &[u64; 6]| {
        encode(Op::Bls12MapFp2ToG2, &[element(c0), element(c1)].concat())
    };
    for (name, c0, c1) in [
        ("0", small(0), small(0)),
        ("1", small(1), small(0)),
        ("-1", minus_one, small(0)),
        ("(0, 1)", small(0), small(1)),
        ("(0, -1)", small(0), minus_one),
        ("(5, 7)", small(5), small(7)),
        ("(2, 3)", small(2), small(3)),
        ("(7, 0)", small(7), small(0)),
        ("(p - 1, p - 1)", minus_one, minus_one),
    ] {
        calls.push((format!("map to g2 of {name}"), map2(&c0, &c1)));
    }
    calls.push(("map to g2, c0 at p".to_string(), map2(&p, &small(1))));
    calls.push(("map to g2, c1 at p".to_string(), map2(&small(1), &p)));
    // ±√(−1/11), where Z²u⁴ + Zu² = 0 for G1's Z = 11.
    let mut root = [0u64; 6];
    let mut minus_root = [0u64; 6];
    let mut value = blst_fp::default();
    let mut inverse = blst_fp::default();
    let mut negated_inverse = blst_fp::default();
    let mut sqrt = blst_fp::default();
    let mut negated_sqrt = blst_fp::default();
    // SAFETY: live elements and 6 writable limbs each.
    unsafe {
        blst_fp_from_uint64(&mut value, small(11).as_ptr());
        blst_fp_inverse(&mut inverse, &value);
        blst_fp_cneg(&mut negated_inverse, &inverse, true);
        assert!(
            blst_fp_sqrt(&mut sqrt, &negated_inverse),
            "−1/11 is a square"
        );
        blst_fp_cneg(&mut negated_sqrt, &sqrt, true);
        blst_uint64_from_fp(root.as_mut_ptr(), &sqrt);
        blst_uint64_from_fp(minus_root.as_mut_ptr(), &negated_sqrt);
    }
    let map1 = |u: &[u64; 6]| encode(Op::Bls12MapFpToG1, &element(u));
    for (name, u) in [
        ("0", small(0)),
        ("√(−1/11)", root),
        ("−√(−1/11)", minus_root),
        ("1", small(1)),
        ("-1", minus_one),
        ("2", small(2)),
        ("3", small(3)),
        ("5", small(5)),
    ] {
        calls.push((format!("map to g1 of {name}"), map1(&u)));
    }
    calls.push(("map to g1 of p".to_string(), map1(&p)));
    calls
}

/// Points outside G2 that only a membership or twist check rejects, named, from `g2`, a G2 point:
/// twist points of order 13 and 2713, alone and added to `g2`; and `g2` scaled by s = 2,
/// (s²x, s³y), on y² = x³ + 4ξ·s⁶ instead of the twist, where ψ still acts as [x] (s being in Fp),
/// so only the twist check rejects it. For a point of order 13 the chain over |x| meets a zero
/// denominator: 12 ≡ −1 (mod 13) at its second addition.
fn small_order_twist_points(g2: &blst::blst_p2_affine) -> Vec<(String, blst::blst_p2_affine)> {
    use blst::{
        BLST_ERROR, blst_fp, blst_fp_from_uint64, blst_fp2, blst_fp2_mul, blst_p2,
        blst_p2_add_or_double_affine, blst_p2_affine, blst_p2_affine_is_inf, blst_p2_from_affine,
        blst_p2_mult, blst_p2_to_affine, blst_p2_uncompress,
    };

    let twist_order = crypto::host::bigint::mul(
        &crypto::host::bigint::from_be_bytes(
            &hex::decode("05d543a95414e7f1091d50792876a202cd91de4547085abaa68a205b2e5a7ddfa628f1cb4d9e82ef21537e293a6691ae1616ec6e786f0c70cf1c38e31c7238e5")
                .expect("hex"),
        ),
        &crypto::host::bigint::from_be_bytes(
            &hex::decode("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001")
                .expect("hex"),
        ),
    );
    let times = |q: &blst_p2_affine, k: &[u64]| -> blst_p2_affine {
        let bytes: Vec<u8> = k.iter().flat_map(|limb| limb.to_le_bytes()).collect();
        let mut projective = blst_p2::default();
        let mut product = blst_p2::default();
        let mut out = blst_p2_affine::default();
        // SAFETY: live points and the scalar's bytes.
        unsafe {
            blst_p2_from_affine(&mut projective, q);
            blst_p2_mult(&mut product, &projective, bytes.as_ptr(), bytes.len() * 8);
            blst_p2_to_affine(&mut out, &product);
        }
        out
    };
    // SAFETY: live points.
    let at_infinity = |q: &blst_p2_affine| unsafe { blst_p2_affine_is_inf(q) };
    let mut points = Vec::new();
    for prime in [13u64, 2713] {
        let mut cofactor = twist_order.clone();
        loop {
            let (quotient, remainder) = crypto::host::bigint::div_rem(&cofactor, &[prime]);
            if remainder.iter().any(|limb| *limb != 0) {
                break;
            }
            cofactor = quotient;
        }
        let mut small = (1u64..)
            .filter_map(|x| {
                let mut bytes = [0u8; 96];
                bytes[0] = 0x80;
                bytes[88..].copy_from_slice(&(5000 + x).to_be_bytes());
                let mut point = blst_p2_affine::default();
                // SAFETY: 96 readable bytes and a writable point.
                let status = unsafe { blst_p2_uncompress(&mut point, bytes.as_ptr()) };
                (status == BLST_ERROR::BLST_SUCCESS).then_some(point)
            })
            .map(|point| times(&point, &cofactor))
            .find(|point| !at_infinity(point))
            .expect("a point in the subgroup of that order");
        while !at_infinity(&times(&small, &[prime])) {
            small = times(&small, &[prime]);
        }
        points.push((format!("G2 of order {prime}"), small));
        let mut projective = blst_p2::default();
        let mut sum = blst_p2::default();
        let mut shifted = blst_p2_affine::default();
        // SAFETY: live points.
        unsafe {
            blst_p2_from_affine(&mut projective, g2);
            blst_p2_add_or_double_affine(&mut sum, &projective, &small);
            blst_p2_to_affine(&mut shifted, &sum);
        }
        points.push((format!("G2 plus a point of order {prime}"), shifted));
    }
    let small_fp2 = |value: u64| {
        let mut real = blst_fp::default();
        // SAFETY: 6 readable limbs and a writable element.
        unsafe { blst_fp_from_uint64(&mut real, [value, 0, 0, 0, 0, 0].as_ptr()) };
        blst_fp2 {
            fp: [real, blst_fp::default()],
        }
    };
    let mut scaled = *g2;
    // SAFETY: live elements.
    unsafe {
        blst_fp2_mul(&mut scaled.x, &g2.x, &small_fp2(4));
        blst_fp2_mul(&mut scaled.y, &g2.y, &small_fp2(8));
    }
    points.push(("G2 scaled off the twist".to_string(), scaled));
    points
}

/// BLS12_G2MSM calls with a point that only the subgroup test or the twist check rejects
/// ([`small_order_twist_points`]), as the only pair and as the last of 12.
fn g2_msm_membership_calls() -> Vec<(String, Vec<u8>)> {
    use blst::{blst_p2_affine, blst_p2_affine_generator, blst_p2_affine_serialize};

    let encode_g2 = |q: &blst_p2_affine| -> Vec<u8> {
        let mut raw = [0u8; 192];
        // SAFETY: 192 writable bytes and a live point.
        unsafe { blst_p2_affine_serialize(raw.as_mut_ptr(), q) };
        [&raw[48..96], &raw[..48], &raw[144..], &raw[96..144]]
            .iter()
            .flat_map(|half| [&[0u8; 16][..], half].concat())
            .collect()
    };
    // SAFETY: blst's generator is a static point.
    let generator = unsafe { *blst_p2_affine_generator() };
    let mut scalar = [0x2au8; 32];
    scalar[0] = 0x1f;
    let valid = [encode_g2(&generator), scalar.to_vec()].concat();
    let mut calls = Vec::new();
    for (name, point) in small_order_twist_points(&generator) {
        let bad = [encode_g2(&point), scalar.to_vec()].concat();
        calls.push((format!("{name}, alone"), encode(Op::Bls12G2Msm, &bad)));
        let many = [valid.repeat(11), bad].concat();
        calls.push((format!("{name}, last of 12"), encode(Op::Bls12G2Msm, &many)));
    }
    calls
}

/// BLS12_PAIRING_CHECK calls at the ZisK arm's branches (`src/bls12_pairing.rs`), whose expected
/// outputs the host arm decides:
/// - two to five pairs that pair to 1 by bilinearity, e([a]P, [b]Q)·e([b]P, −[a]Q), some with
///   pairs at infinity among them, and random pairs, which do not;
/// - several pairs, every one with a point at infinity;
/// - each of the six elements at p and with a padding byte set, a G1 point off the curve and
///   one outside G1, the G1 point of order 3 alone and added to a G1 point, a G2 point off the
///   twist and one outside G2, and G2 points of order 13 and 2713 alone and added to a G2 point: alone, after a valid pair, and in a pair the loop would
///   skip, its partner at infinity.
fn bls12_pairing_calls() -> Vec<(String, Vec<u8>)> {
    use blst::{
        BLST_ERROR, blst_fp2_cneg, blst_p1, blst_p1_add_or_double_affine, blst_p1_affine,
        blst_p1_affine_generator, blst_p1_affine_in_g1, blst_p1_affine_serialize,
        blst_p1_from_affine, blst_p1_mult, blst_p1_to_affine, blst_p1_uncompress, blst_p2,
        blst_p2_affine, blst_p2_affine_generator, blst_p2_affine_in_g2, blst_p2_affine_serialize,
        blst_p2_from_affine, blst_p2_mult, blst_p2_to_affine, blst_p2_uncompress,
    };

    let scalar = |seed: u8| -> [u8; 32] {
        let mut bytes = [seed; 32];
        bytes[31] = 0x1f;
        bytes
    };
    let g1 = |k: &[u8; 32]| -> blst_p1_affine {
        let mut projective = blst_p1::default();
        let mut product = blst_p1::default();
        let mut out = blst_p1_affine::default();
        // SAFETY: blst's generator, live points and 32 little-endian scalar bytes.
        unsafe {
            blst_p1_from_affine(&mut projective, blst_p1_affine_generator());
            blst_p1_mult(&mut product, &projective, k.as_ptr(), 256);
            blst_p1_to_affine(&mut out, &product);
        }
        out
    };
    let g2 = |k: &[u8; 32]| -> blst_p2_affine {
        let mut projective = blst_p2::default();
        let mut product = blst_p2::default();
        let mut out = blst_p2_affine::default();
        // SAFETY: as for G1.
        unsafe {
            blst_p2_from_affine(&mut projective, blst_p2_affine_generator());
            blst_p2_mult(&mut product, &projective, k.as_ptr(), 256);
            blst_p2_to_affine(&mut out, &product);
        }
        out
    };
    // EIP-2537's encoding from blst's uncompressed one: each 48-byte element padded to 64, G2's
    // c1 ‖ c0 swapped to c0 ‖ c1, and (0, 0) for infinity where blst sets a flag.
    let pad = |elements: &[u8]| -> Vec<u8> {
        elements
            .chunks_exact(48)
            .flat_map(|element| [&[0u8; 16][..], element].concat())
            .collect()
    };
    let encode_g1 = |p: &blst_p1_affine| -> Vec<u8> {
        let mut raw = [0u8; 96];
        // SAFETY: 96 writable bytes and a live point.
        unsafe { blst_p1_affine_serialize(raw.as_mut_ptr(), p) };
        if raw[0] & 0x40 != 0 {
            return vec![0; 128];
        }
        pad(&raw)
    };
    let encode_g2 = |q: &blst_p2_affine| -> Vec<u8> {
        let mut raw = [0u8; 192];
        // SAFETY: 192 writable bytes and a live point.
        unsafe { blst_p2_affine_serialize(raw.as_mut_ptr(), q) };
        if raw[0] & 0x40 != 0 {
            return vec![0; 256];
        }
        let swapped = [&raw[48..96], &raw[..48], &raw[144..], &raw[96..144]].concat();
        pad(&swapped)
    };
    let pair = |p: &blst_p1_affine, q: &blst_p2_affine| [encode_g1(p), encode_g2(q)].concat();
    let negated = |q: &blst_p2_affine| -> blst_p2_affine {
        let mut out = *q;
        // SAFETY: live elements.
        unsafe { blst_fp2_cneg(&mut out.y, &q.y, true) };
        out
    };
    let (infinity1, infinity2) = (blst_p1_affine::default(), blst_p2_affine::default());
    let balanced = |a: u8, b: u8| -> Vec<u8> {
        [
            pair(&g1(&scalar(a)), &g2(&scalar(b))),
            pair(&g1(&scalar(b)), &negated(&g2(&scalar(a)))),
        ]
        .concat()
    };
    let call = |pairs: &[u8]| encode(Op::Bls12Pairing, pairs);
    let mut calls = vec![
        ("2 pairs that pair to 1".to_string(), call(&balanced(3, 5))),
        (
            "3 pairs that pair to 1, one at infinity".to_string(),
            call(&[balanced(7, 9), pair(&g1(&scalar(11)), &infinity2)].concat()),
        ),
        (
            "5 pairs that pair to 1".to_string(),
            call(
                &[
                    balanced(13, 15),
                    balanced(17, 19),
                    pair(&infinity1, &g2(&scalar(21))),
                ]
                .concat(),
            ),
        ),
        (
            "2 random pairs".to_string(),
            call(
                &[
                    pair(&g1(&scalar(23)), &g2(&scalar(25))),
                    pair(&g1(&scalar(27)), &g2(&scalar(29))),
                ]
                .concat(),
            ),
        ),
        (
            "4 pairs, the last breaking the balance".to_string(),
            call(
                &[
                    balanced(31, 33),
                    pair(&g1(&scalar(35)), &g2(&scalar(37))),
                    pair(&g1(&scalar(39)), &infinity2),
                ]
                .concat(),
            ),
        ),
        (
            "2 pairs, every one skipped".to_string(),
            call(
                &[
                    pair(&g1(&scalar(41)), &infinity2),
                    pair(&infinity1, &g2(&scalar(43))),
                ]
                .concat(),
            ),
        ),
        (
            "3 pairs at infinity".to_string(),
            call(&[0u8; 3 * crypto::BLS12_PAIR_LEN]),
        ),
    ];
    let valid = pair(&g1(&scalar(45)), &g2(&scalar(47)));
    let modulus: [u8; 64] = {
        let mut out = [0u8; 64];
        out[16..].copy_from_slice(
            &hex::decode("1a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaab")
                .expect("hex"),
        );
        out
    };
    let mut invalid = Vec::new();
    for (index, name) in ["G1 x", "G1 y", "G2 x c0", "G2 x c1", "G2 y c0", "G2 y c1"]
        .iter()
        .enumerate()
    {
        let mut bad = valid.clone();
        bad[index * 64..(index + 1) * 64].copy_from_slice(&modulus);
        invalid.push((format!("{name} at p"), bad));
        let mut bad = valid.clone();
        bad[index * 64 + 15] = 1;
        invalid.push((format!("{name} with a padding byte"), bad));
    }
    let mut bad = valid.clone();
    bad[127] ^= 1;
    invalid.push(("G1 off the curve".to_string(), bad));
    let mut bad = valid.clone();
    bad[383] ^= 1;
    invalid.push(("G2 off the twist".to_string(), bad));
    // The first small x with a point outside G1, and the first x = x_c0 with a point outside G2.
    let (mut outside1, mut outside2) = (None, None);
    for x in 1u8..=255 {
        let mut bytes = [0u8; 96];
        bytes[0] = 0x80;
        bytes[47] = x;
        let mut p = blst_p1_affine::default();
        if outside1.is_none()
            // SAFETY: 48 readable bytes and a writable point.
            && unsafe { blst_p1_uncompress(&mut p, bytes.as_ptr()) } == BLST_ERROR::BLST_SUCCESS
            // SAFETY: a live point.
            && !unsafe { blst_p1_affine_in_g1(&p) }
        {
            outside1 = Some(p);
        }
        bytes[47] = 0;
        bytes[95] = x;
        let mut q = blst_p2_affine::default();
        if outside2.is_none()
            // SAFETY: 96 readable bytes and a writable point.
            && unsafe { blst_p2_uncompress(&mut q, bytes.as_ptr()) } == BLST_ERROR::BLST_SUCCESS
            // SAFETY: a live point.
            && !unsafe { blst_p2_affine_in_g2(&q) }
        {
            outside2 = Some(q);
        }
    }
    invalid.push((
        "G1 outside G1".to_string(),
        pair(&outside1.expect("a point outside G1"), &g2(&scalar(47))),
    ));
    invalid.push((
        "G2 outside G2".to_string(),
        pair(&g1(&scalar(45)), &outside2.expect("a point outside G2")),
    ));
    // (0, 2), a point of order 3, alone and added to a G1 point: its chain over |x| meets
    // T = −P at the first addition, [2]P being −P.
    let mut order_three = [0u8; 128];
    order_three[127] = 2;
    invalid.push((
        "G1 of order 3".to_string(),
        [&order_three[..], &encode_g2(&g2(&scalar(47)))[..]].concat(),
    ));
    let mut affine = blst_p1_affine::default();
    let mut bytes = [0u8; 48];
    bytes[0] = 0x80;
    // SAFETY: 48 readable bytes and a writable point; blst flags (0, ±2) as outside G1 but writes
    // it.
    unsafe { blst_p1_uncompress(&mut affine, bytes.as_ptr()) };
    let mut projective = blst_p1::default();
    let mut sum = blst_p1::default();
    let mut shifted = blst_p1_affine::default();
    // SAFETY: live points.
    unsafe {
        blst_p1_from_affine(&mut projective, &g1(&scalar(45)));
        blst_p1_add_or_double_affine(&mut sum, &projective, &affine);
        blst_p1_to_affine(&mut shifted, &sum);
    }
    invalid.push((
        "G1 plus a point of order 3".to_string(),
        pair(&shifted, &g2(&scalar(47))),
    ));
    for (name, point) in small_order_twist_points(&g2(&scalar(47))) {
        invalid.push((name, pair(&g1(&scalar(45)), &point)));
    }
    for (name, bad) in &invalid {
        let mut skipped = bad.clone();
        if bad[..128] == valid[..128] {
            skipped[..128].fill(0);
        } else {
            skipped[128..].fill(0);
        }
        calls.push((format!("{name}, alone"), call(bad)));
        calls.push((
            format!("{name}, after a valid pair"),
            call(&[&valid[..], bad].concat()),
        ));
        calls.push((
            format!("{name}, in a skipped pair"),
            call(&[&valid[..], &skipped[..]].concat()),
        ));
    }
    calls
}

/// POINT_EVALUATION's KZG check at the ZisK arm's branches (`src/kzg.rs`), each a call of
/// `C ‖ z ‖ y ‖ π` whose expected output the host arm decides. A valid proof needs no blob: for
/// π = [a]G1, C = [a]·[τ]G1 + [y]G1 − [z]π makes C − [y]G1 + [z]π = [τ]π, which is what the
/// pairing equation asks.
/// - valid proofs with z and y nonzero, with y = 0, with z = 0 and with both 0, each also with y
///   moved by one;
/// - C − [y]G1 + [z]π at infinity with π finite; C − [y]G1 at infinity, and equal to [z]π;
/// - the commitment at infinity with y ≠ 0; the proof at infinity with C = [y]G1, and with both
///   points at infinity, y = 0 and y ≠ 0;
/// - z and y at r, at 2^256 − 1 and at r − 1, and at r with a proof valid at 0, which only the
///   range check rejects;
/// - as the commitment and as the proof: no compression bit, the infinity bit with the sign bit
///   or a nonzero byte, x at p, x = 0 without the infinity bit (a point of order 3), an x with no
///   point, and a point on the curve outside G1;
/// - a valid commitment and a valid proof, each plus that point of order 3, which the pairing
///   does not see, so only the subgroup check rejects them.
fn kzg_calls() -> Vec<(String, Vec<u8>)> {
    use blst::{
        BLST_ERROR, blst_p1, blst_p1_add_or_double, blst_p1_affine, blst_p1_affine_in_g1,
        blst_p1_cneg, blst_p1_compress, blst_p1_from_affine, blst_p1_generator, blst_p1_mult,
        blst_p1_uncompress,
    };

    // Any point on the curve; blst flags (0, ±2) as outside G1 but decodes it.
    let decompressed = |bytes: &[u8; 48]| -> blst_p1 {
        let mut affine = blst_p1_affine::default();
        let mut point = blst_p1::default();
        // SAFETY: 48 readable bytes and writable points.
        unsafe {
            assert!(matches!(
                blst_p1_uncompress(&mut affine, bytes.as_ptr()),
                BLST_ERROR::BLST_SUCCESS | BLST_ERROR::BLST_POINT_NOT_IN_GROUP
            ));
            blst_p1_from_affine(&mut point, &affine);
        }
        point
    };
    // KZG_SETUP_G1_MONOMIAL[1] of the trusted setup, [τ]G1.
    let tau: [u8; 48] = hex::decode(
        "ad3eb50121139aa34db1d545093ac9374ab7bca2c0f3bf28e27c8dcd8fc7cb42d25926fc0c97b336e9f0fb35e5a04c81",
    )
    .expect("hex")
    .try_into()
    .expect("48 bytes");
    let tau = decompressed(&tau);
    // SAFETY: blst's generator is a static point.
    let generator = unsafe { *blst_p1_generator() };
    let times = |point: &blst_p1, k: &[u8; 32]| -> blst_p1 {
        let mut little_endian = *k;
        little_endian.reverse();
        let mut out = blst_p1::default();
        // SAFETY: a live point and 32 scalar bytes.
        unsafe { blst_p1_mult(&mut out, point, little_endian.as_ptr(), 256) };
        out
    };
    let plus = |a: &blst_p1, b: &blst_p1| -> blst_p1 {
        let mut out = blst_p1::default();
        // SAFETY: live points.
        unsafe { blst_p1_add_or_double(&mut out, a, b) };
        out
    };
    let minus = |point: &blst_p1| -> blst_p1 {
        let mut out = *point;
        // SAFETY: a live point.
        unsafe { blst_p1_cneg(&mut out, true) };
        out
    };
    let compressed = |point: &blst_p1| -> [u8; 48] {
        let mut out = [0u8; 48];
        // SAFETY: 48 writable bytes and a live point.
        unsafe { blst_p1_compress(out.as_mut_ptr(), point) };
        out
    };
    let call = |c: &[u8; 48], z: &[u8; 32], y: &[u8; 32], proof: &[u8; 48]| {
        encode(
            Op::KzgPointEvaluation,
            &[&c[..], &z[..], &y[..], &proof[..]].concat(),
        )
    };
    let r: [u8; 32] =
        hex::decode("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001")
            .expect("hex")
            .try_into()
            .expect("32 bytes");
    let mut r_minus_one = r;
    r_minus_one[31] -= 1;
    let (a, z, y, zero) = ([0x11; 32], [0x22; 32], [0x33; 32], [0u8; 32]);
    let proof = times(&generator, &a);
    let valid_point = |z: &[u8; 32], y: &[u8; 32]| -> blst_p1 {
        plus(
            &plus(&times(&tau, &a), &times(&generator, y)),
            &minus(&times(&proof, z)),
        )
    };
    let valid = |z: &[u8; 32], y: &[u8; 32]| compressed(&valid_point(z, y));
    let pi = compressed(&proof);
    let infinity = compressed(&blst_p1::default());
    let mut calls = Vec::new();
    for (name, z, y) in [
        ("z and y nonzero", z, y),
        ("y = 0", z, zero),
        ("z = 0", zero, y),
        ("z = 0 and y = 0", zero, zero),
    ] {
        let c = valid(&z, &y);
        calls.push((format!("valid, {name}"), call(&c, &z, &y, &pi)));
        let mut moved = y;
        moved[31] ^= 1;
        calls.push((format!("{name}, y moved"), call(&c, &z, &moved, &pi)));
    }
    let y_g1 = times(&generator, &y);
    let z_pi = times(&proof, &z);
    for (name, c) in [
        ("C - [y]G1 + [z]pi at infinity", plus(&y_g1, &minus(&z_pi))),
        ("C - [y]G1 at infinity", y_g1),
        ("C - [y]G1 = [z]pi", plus(&y_g1, &z_pi)),
        ("the commitment at infinity", blst_p1::default()),
    ] {
        calls.push((name.to_string(), call(&compressed(&c), &z, &y, &pi)));
    }
    calls.push((
        "the proof at infinity, C = [y]G1".to_string(),
        call(&compressed(&y_g1), &z, &y, &infinity),
    ));
    for (name, y) in [("y = 0", zero), ("y nonzero", y)] {
        calls.push((
            format!("both points at infinity, {name}"),
            call(&infinity, &z, &y, &infinity),
        ));
    }
    let c = valid(&z, &y);
    for (name, value) in [("r", r), ("2^256 - 1", [0xff; 32]), ("r - 1", r_minus_one)] {
        calls.push((format!("z at {name}"), call(&c, &value, &y, &pi)));
        calls.push((format!("y at {name}"), call(&c, &z, &value, &pi)));
    }
    calls.push((
        "z at r, the proof valid at z = 0".to_string(),
        call(&valid(&zero, &y), &r, &y, &pi),
    ));
    calls.push((
        "y at r, the proof valid at y = 0".to_string(),
        call(&valid(&z, &zero), &z, &r, &pi),
    ));
    let mut invalid = Vec::new();
    let mut uncompressed_bit = pi;
    uncompressed_bit[0] &= 0x7f;
    invalid.push(("no compression bit".to_string(), uncompressed_bit));
    let mut signed_infinity = infinity;
    signed_infinity[0] |= 0x20;
    invalid.push(("infinity with the sign bit".to_string(), signed_infinity));
    let mut dirty_infinity = infinity;
    dirty_infinity[47] = 1;
    invalid.push(("infinity with a nonzero byte".to_string(), dirty_infinity));
    let mut at_p: [u8; 48] = hex::decode(
        "1a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaab",
    )
    .expect("hex")
    .try_into()
    .expect("48 bytes");
    at_p[0] |= 0x80;
    invalid.push(("x at p".to_string(), at_p));
    let mut zero_x = [0u8; 48];
    zero_x[0] = 0x80;
    invalid.push(("x = 0 without the infinity bit".to_string(), zero_x));
    // The first small x with no point, and the first with a point outside G1.
    let (mut no_point, mut outside) = (None, None);
    for x in 1u8..=255 {
        let mut encoded = [0u8; 48];
        encoded[0] = 0x80;
        encoded[47] = x;
        let mut affine = blst_p1_affine::default();
        // SAFETY: 48 readable bytes and a writable point.
        match unsafe { blst_p1_uncompress(&mut affine, encoded.as_ptr()) } {
            BLST_ERROR::BLST_POINT_NOT_ON_CURVE => {
                no_point.get_or_insert(encoded);
            }
            // SAFETY: a live point.
            BLST_ERROR::BLST_SUCCESS if !unsafe { blst_p1_affine_in_g1(&affine) } => {
                outside.get_or_insert(encoded);
            }
            _ => {}
        }
    }
    invalid.push((
        "an x with no point".to_string(),
        no_point.expect("an x with no point"),
    ));
    invalid.push((
        "a point outside G1".to_string(),
        outside.expect("a point outside G1"),
    ));
    for (name, bad) in &invalid {
        calls.push((format!("commitment: {name}"), call(bad, &z, &y, &pi)));
        calls.push((format!("proof: {name}"), call(&c, &z, &y, bad)));
    }
    let order_three = decompressed(&zero_x);
    calls.push((
        "commitment: a valid one plus the point of order 3".to_string(),
        call(
            &compressed(&plus(&valid_point(&z, &y), &order_three)),
            &z,
            &y,
            &pi,
        ),
    ));
    calls.push((
        "proof: a valid one plus the point of order 3".to_string(),
        call(&c, &z, &y, &compressed(&plus(&proof, &order_three))),
    ));
    calls
}

/// BLS12_G2MSM calls on both sides of the ZisK arm's switch from interleaved NAF to buckets at 10
/// pairs and of its 512-pair chunks (`src/bls12_g2_msm.rs`), whose expected outputs the host arm
/// decides:
/// - random points of G2 with random scalars, up to two chunks, the last of 3 pairs;
/// - the same with the scalars 0, 1, r - 1, r, r + 1 and 2^256 - 1, a point at infinity, and a
///   repeated and an opposite point;
/// - pairs `(Q, k)` and `(-Q, k)`, which sum to infinity, also as a chunk of `(Q_i, k_i)` and a
///   chunk of `(-Q_i, k_i)`;
/// - a coordinate at p, a point off the twist and a point outside G2, each as the last of 32
///   valid pairs.
fn g2_msm_calls() -> Vec<(String, Vec<u8>)> {
    use crypto::{BLS12_G2_MSM_PAIR_LEN, Crypto, HostCrypto};

    let field = |hex: &str| -> Vec<u8> {
        let mut bytes = vec![0u8; 16];
        bytes.extend(hex::decode(hex).expect("hex"));
        bytes
    };
    let generator: Vec<u8> = [
        "024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8",
        "13e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e",
        "0ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801",
        "0606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be",
    ]
    .iter()
    .flat_map(|hex| field(hex))
    .collect();
    // EEST's bls_g2mul_g2_not_in_correct_subgroup.
    let outside_g2: Vec<u8> = [
        "197bfd0342bbc8bee2beced2f173e1a87be576379b343e93232d6cef98d84b1d696e5612ff283ce2cfdccb2cfb65fa0c",
        "184e811f55e6f9d84d77d2f79102fd7ea7422f4759df5bf7f6331d550245e3f1bcf6a30e3b29110d85e0ca16f9f6ae7a",
        "0f10e1eb3c1e53d2ad9cf2d398b2dc22c5842fab0a74b174f691a7e914975da3564d835cd7d2982815b8ac57f507348f",
        "0767d1c453890f1b9110fda82f5815c27281aba3f026ee868e4176a0654feea41a96575e0c4d58a14dbfbcc05b5010b1",
    ]
    .iter()
    .flat_map(|hex| field(hex))
    .collect();
    let r = hex::decode("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001")
        .expect("hex");
    let p = field(
        "1a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaab",
    );
    // r ends in the byte 1, so these change only its last byte.
    let r_with_last = |last: u8| -> Vec<u8> {
        let mut value = r.clone();
        value[31] = last;
        value
    };
    let one = {
        let mut value = vec![0u8; 32];
        value[31] = 1;
        value
    };
    let mut state = 0x6a09_e667_f3bc_c908_u64;
    let mut random = move || -> Vec<u8> {
        (0..4)
            .flat_map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                state.to_be_bytes()
            })
            .collect()
    };
    let multiple = |scalar: &[u8]| -> Vec<u8> {
        let pair = [generator.as_slice(), scalar].concat();
        HostCrypto
            .bls12_g2_msm(&pair)
            .expect("a valid pair")
            .to_vec()
    };
    // -Q as [r - 1]Q.
    let opposite = |point: &[u8]| -> Vec<u8> {
        let pair = [point, &r_with_last(0)[..]].concat();
        HostCrypto
            .bls12_g2_msm(&pair)
            .expect("a valid pair")
            .to_vec()
    };
    let call = |pairs: &[(Vec<u8>, Vec<u8>)]| -> Vec<u8> {
        let mut arguments = Vec::with_capacity(pairs.len() * BLS12_G2_MSM_PAIR_LEN);
        for (point, scalar) in pairs {
            arguments.extend_from_slice(point);
            arguments.extend_from_slice(scalar);
        }
        encode(Op::Bls12G2Msm, &arguments)
    };
    let mut calls = Vec::new();
    for count in [9usize, 10, 128, 515] {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..count)
            .map(|_| (multiple(&random()), random()))
            .collect();
        calls.push((format!("{count} random pairs"), call(&pairs)));
    }
    for count in [6usize, 32] {
        let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..count)
            .map(|_| (multiple(&random()), random()))
            .collect();
        let edges = [
            vec![0u8; 32],
            one.clone(),
            r_with_last(0),
            r.clone(),
            r_with_last(2),
            vec![0xff; 32],
        ];
        for (pair, edge) in pairs.iter_mut().zip(edges) {
            pair.1 = edge;
        }
        let first = pairs[count - 1].clone();
        pairs.push((vec![0u8; 256], random()));
        pairs.push(first.clone());
        pairs.push((opposite(&first.0), first.1.clone()));
        calls.push((
            format!("{count} pairs with edge scalars, infinity, a repeated and an opposite point"),
            call(&pairs),
        ));
    }
    for count in [4usize, 16] {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..count)
            .flat_map(|_| {
                let point = multiple(&random());
                let scalar = random();
                [(opposite(&point), scalar.clone()), (point, scalar)]
            })
            .collect();
        calls.push((
            format!("{} pairs summing to infinity", 2 * count),
            call(&pairs),
        ));
    }
    let chunk: Vec<(Vec<u8>, Vec<u8>)> =
        (0..512).map(|_| (multiple(&random()), random())).collect();
    let opposites: Vec<(Vec<u8>, Vec<u8>)> = chunk
        .iter()
        .map(|(point, scalar)| (opposite(point), scalar.clone()))
        .collect();
    calls.push((
        "two chunks summing to infinity".to_string(),
        call(&[chunk, opposites].concat()),
    ));
    let mut at_p = generator.clone();
    at_p[16..64].copy_from_slice(&p[16..]);
    let mut off_twist = generator.clone();
    off_twist[255] ^= 1;
    for (name, invalid) in [
        ("a coordinate at p", at_p),
        ("a point off the twist", off_twist),
        ("a point outside G2", outside_g2),
    ] {
        let mut pairs: Vec<(Vec<u8>, Vec<u8>)> =
            (0..31).map(|_| (multiple(&random()), random())).collect();
        pairs.push((invalid, random()));
        calls.push((format!("32 pairs ending in {name}"), call(&pairs)));
    }
    calls
}

/// secp256k1 recoveries at the edges of the ZisK arm's `u1·G + u2·R` (`src/secp256k1.rs`), each
/// a call of `msg ‖ r ‖ s ‖ recovery id` whose expected output the host arm decides:
/// - a message of 0 or n, so u1 = 0 and no G digit is set;
/// - s = r, so u2 = 1;
/// - R = ±G, ±2^128 G and ±φ(G), the points of the G tables and of R's own table, where the sum
///   meets a table entry with the same x;
/// - a sum at the point at infinity: R = [k]G and z = s·k (mod n) make u1·G + u2·R = O;
/// - high s, and both recovery ids throughout.
fn recovery_calls() -> Vec<(String, Vec<u8>)> {
    use k256::elliptic_curve::PrimeField;
    use k256::elliptic_curve::sec1::ToSec1Point;
    use k256::{ProjectivePoint, Scalar};

    let n: [u8; 32] =
        hex::decode("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141")
            .expect("hex")
            .try_into()
            .expect("32 bytes");
    let x_of = |point: ProjectivePoint| -> ([u8; 32], u8) {
        let encoded = point.to_affine().to_sec1_point(false);
        let bytes = encoded.as_bytes();
        let mut x = [0u8; 32];
        x.copy_from_slice(&bytes[1..33]);
        (x, bytes[64] & 1)
    };
    let scalar = |value: u64| -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[24..].copy_from_slice(&value.to_be_bytes());
        bytes
    };
    let call = |msg: &[u8; 32], r: &[u8; 32], s: &[u8; 32], id: u8| {
        let mut arguments = Vec::with_capacity(97);
        arguments.extend_from_slice(msg);
        arguments.extend_from_slice(r);
        arguments.extend_from_slice(s);
        arguments.push(id);
        encode(Op::Secp256k1Recover, &arguments)
    };
    let lambda = Scalar::from_repr(
        hex::decode("5363ad4cc05c30e0a5261c028812645a122e22ea20816678df02967c1b23bd72")
            .expect("hex")
            .as_slice()
            .try_into()
            .expect("32 bytes"),
    )
    .expect("below n");
    let two_128 = {
        let mut value = Scalar::from(1u64 << 32);
        value = value * value;
        value * value
    };
    let generator = ProjectivePoint::GENERATOR;
    let mut calls = Vec::new();
    let msg = scalar(0x1234_5678_9abc_def0);
    let s = scalar(0x0fed_cba9_8765_4321);
    let high_s: [u8; 32] =
        hex::decode("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0360000")
            .expect("hex")
            .try_into()
            .expect("32 bytes");
    for (label, point) in [
        ("G", generator),
        ("2^128 G", generator * two_128),
        ("phi(G)", generator * lambda),
        ("12345 G", generator * Scalar::from(12_345u64)),
    ] {
        let (r, parity) = x_of(point);
        for id in [parity, parity ^ 1] {
            let sign = if id == parity { "+" } else { "-" };
            calls.push((format!("recover R = {sign}{label}"), call(&msg, &r, &s, id)));
            calls.push((
                format!("recover R = {sign}{label}, high s"),
                call(&msg, &r, &high_s, id),
            ));
            calls.push((
                format!("recover R = {sign}{label}, s = r"),
                call(&msg, &r, &r, id),
            ));
            for (zero, name) in [([0u8; 32], "0"), (n, "n")] {
                calls.push((
                    format!("recover R = {sign}{label}, message {name}"),
                    call(&zero, &r, &s, id),
                ));
            }
        }
    }
    for k in [3u64, 0x1_0000, 0xdead_beef, u64::MAX] {
        let (r, parity) = x_of(generator * Scalar::from(k));
        let s_value = Scalar::from(0x5555_aaaa_u64);
        let z: [u8; 32] = (s_value * Scalar::from(k)).to_bytes().into();
        let s_bytes: [u8; 32] = s_value.to_bytes().into();
        calls.push((
            format!("recover to the point at infinity, k = {k}"),
            call(&z, &r, &s_bytes, parity),
        ));
    }
    calls
}

/// Pairing checks of exactly one pair, which the ZisK arm answers from validation alone: every
/// distinct pair of the published BN254 and BLS12-381 pairing vectors on its own, and again with
/// its G1 point, then its G2 point, replaced by infinity. So each valid or invalid point of the
/// published vectors (off the curve, outside the subgroup, not canonical) meets a finite partner
/// and an infinite one, in both positions.
fn one_pair_calls() -> Vec<(String, Vec<u8>)> {
    let mut calls = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (file, kind, text) in FILES {
        let (op, pair_length, g1_length) = match kind {
            Kind::Bn254Pairing => (Op::Bn254Pairing, crypto::BN254_PAIR_LEN, 64),
            Kind::Bls12Pairing => (Op::Bls12Pairing, crypto::BLS12_PAIR_LEN, 128),
            _ => continue,
        };
        for vector in parse(text) {
            for (index, pair) in vector.input.chunks_exact(pair_length).enumerate() {
                let mut g1_at_infinity = pair.to_vec();
                g1_at_infinity[..g1_length].fill(0);
                let mut g2_at_infinity = pair.to_vec();
                g2_at_infinity[g1_length..].fill(0);
                for (variant, pair) in [
                    ("", pair.to_vec()),
                    (", G1 at infinity", g1_at_infinity),
                    (", G2 at infinity", g2_at_infinity),
                ] {
                    if seen.insert((op as u8, pair.clone())) {
                        calls.push((
                            format!("{file} {} pair {index}{variant}", vector.name),
                            encode(op, &pair),
                        ));
                    }
                }
            }
        }
    }
    calls
}

/// BLAKE2F at round counts around the ZisK arm's groups of ten (`blake2b_round`): none, fewer
/// than ten, whole groups, and whole groups with a remainder, each with both final-block flags.
/// Every call has its own state, message and offset, all words distinct, so a word out of place
/// changes the result.
fn blake2f_round_calls() -> Vec<(String, Vec<u8>)> {
    let mut calls = Vec::new();
    let counts = [
        0u32, 1, 2, 9, 10, 11, 12, 19, 20, 21, 30, 31, 99, 100, 1000, 65535,
    ];
    for (case, rounds) in counts.into_iter().enumerate() {
        for last in [0u8, 1] {
            // 167 is odd, so the 208 bytes are distinct.
            let seed = case * 59 + usize::from(last) * 13 + 1;
            let mut input = rounds.to_be_bytes().to_vec();
            input.extend((0..208).map(|i| (i * 167 + seed) as u8));
            input.push(last);
            calls.push((
                format!("blake2f {rounds} rounds, final flag {last}"),
                encode(Op::Blake2f, &input),
            ));
        }
    }
    calls
}

/// MODEXP on the ZisK arm's long path (`src/modexp_long.rs`, moduli of 49 to 1,024 significant
/// bytes): odd and even moduli of 49, 64, 128, 256 and 1,024 bytes, with and without leading
/// zeros; bases equal to the modulus, one above it, longer than it and random; exponents of 2
/// and 3 (squares and cubes, common in real calls), 0x10001, and 86 bits (4-bit
/// windows), the last two below 1,024 bytes; and a power that reaches zero.
fn long_modexp_calls() -> Vec<(String, Vec<u8>)> {
    let call = |base: &[u8], exponent: &[u8], modulus: &[u8]| {
        let mut arguments = Vec::new();
        for operand in [base, exponent, modulus] {
            arguments.extend_from_slice(&(operand.len() as u32).to_be_bytes());
        }
        for operand in [base, exponent, modulus] {
            arguments.extend_from_slice(operand);
        }
        encode(Op::Modexp, &arguments)
    };
    let mut state = 0x6c6f_6e67_u64;
    let mut next = move || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut calls = Vec::new();
    for significant in [49usize, 64, 128, 256, 1024] {
        for odd in [true, false] {
            let mut modulus: Vec<u8> = (0..significant).map(|_| next() as u8).collect();
            modulus[0] |= 0x40;
            if let Some(low) = modulus.last_mut() {
                *low = if odd { (*low | 1) & 0x7f } else { *low & 0x7e };
            }
            let mut above = modulus.clone();
            if let Some(low) = above.last_mut() {
                *low += 1;
            }
            let longer: Vec<u8> = (0..significant.min(1000) + 24)
                .map(|_| next() as u8)
                .collect();
            let random: Vec<u8> = (0..significant).map(|_| next() as u8).collect();
            let mut exponents: Vec<Vec<u8>> = vec![vec![2], vec![3]];
            if significant < 1024 {
                exponents.push(vec![0x01, 0x00, 0x01]);
                let mut wide: Vec<u8> = (0..11).map(|_| next() as u8).collect();
                wide[0] = 0x20 | (wide[0] & 0x1f);
                exponents.push(wide);
            }
            let parity = if odd { "odd" } else { "even" };
            for (name, base) in [
                ("equal to it", modulus.clone()),
                ("one above it", above),
                ("longer than it", longer),
                ("random", random),
            ] {
                for exponent in &exponents {
                    for zeros in [0usize, 3] {
                        if zeros > 0 && (name != "random" || exponent.len() > 1) {
                            continue;
                        }
                        let padded = [vec![0; zeros], modulus.clone()].concat();
                        calls.push((
                            format!(
                                "modexp long {parity} modulus {zeros}+{significant} bytes, base {name}, exponent {}",
                                hex::encode(exponent)
                            ),
                            call(&base, exponent, &padded),
                        ));
                    }
                }
            }
        }
    }
    // 2^256 to the 2^16 + 1st is a multiple of 2^520: zero.
    let mut modulus = vec![0x01];
    modulus.extend(vec![0u8; 65]);
    let mut base = vec![0x01];
    base.extend(vec![0u8; 32]);
    calls.push((
        "modexp long power reaching zero".to_string(),
        call(&base, &[0x01, 0x00, 0x01], &modulus),
    ));
    calls
}

/// MODEXP around the edges of the ZisK arm's paths: moduli of 1, 32, 33, 48 and 49 significant
/// bytes (`arith256_mod` up to 32, `arith384_mod` up to 48, `modexp_long` above), with and
/// without leading zeros; bases
/// from empty to longer than the modulus and past one 48-byte chunk; zero, one and long
/// exponents; the values at the edges themselves: 0, 1, 2, 2^384 - 1 and 2^384; and bases of at
/// most one chunk at, above and just below the modulus, whose reduction is skipped only below.
fn modexp_path_calls() -> Vec<(String, Vec<u8>)> {
    let bytes = |length: usize, seed: usize| -> Vec<u8> {
        (0..length)
            .map(|i| ((i * 151 + seed * 37 + 11) % 256) as u8)
            .collect()
    };
    let call = |base: &[u8], exponent: &[u8], modulus: &[u8]| {
        let mut arguments = Vec::new();
        for operand in [base, exponent, modulus] {
            arguments.extend_from_slice(&(operand.len() as u32).to_be_bytes());
        }
        for operand in [base, exponent, modulus] {
            arguments.extend_from_slice(operand);
        }
        encode(Op::Modexp, &arguments)
    };
    let exponents = [
        Vec::new(),
        vec![0, 0],
        vec![1],
        vec![0x01, 0xff, 0xff, 0xff],
        bytes(33, 7),
    ];
    let mut calls = Vec::new();
    for significant in [1, 32, 33, 48, 49] {
        for zeros in [0, 3] {
            let mut modulus = vec![0u8; zeros];
            modulus.extend(bytes(significant, significant));
            modulus[zeros] |= 0x80;
            for base_length in [0, 40, 49, 97] {
                let base = bytes(base_length, base_length);
                for exponent in &exponents {
                    calls.push((
                        format!(
                            "modexp modulus {zeros}+{significant} bytes, base {base_length} bytes, exponent {}",
                            hex::encode(exponent)
                        ),
                        call(&base, exponent, &modulus),
                    ));
                }
            }
            calls.push((
                format!("modexp modulus {zeros}+{significant} bytes, base equal to it"),
                call(&modulus, &[0x01, 0xff, 0xff, 0xff], &modulus),
            ));
            if significant <= 48 {
                // The skipped reduction's edge: a base of at most one chunk at, above and just
                // below the modulus, and all ones, to the powers 1, 2 and 3.
                let mut edge = modulus[zeros..].to_vec();
                if let Some(low) = edge.last_mut() {
                    *low = 0x55;
                }
                let mut above = edge.clone();
                let mut below = edge.clone();
                if let (Some(up), Some(down)) = (above.last_mut(), below.last_mut()) {
                    *up += 1;
                    *down -= 1;
                }
                let edge_modulus = [vec![0; zeros], edge.clone()].concat();
                for (name, base) in [
                    ("equal to it", edge.clone()),
                    ("one above it", above),
                    ("one below it", below),
                    ("all ones", vec![0xff; significant]),
                ] {
                    for exponent in [1u8, 2, 3] {
                        calls.push((
                            format!(
                                "modexp modulus {zeros}+{significant} bytes ending 55, base {name}, exponent {exponent}"
                            ),
                            call(&base, &[exponent], &edge_modulus),
                        ));
                    }
                }
            }
        }
    }
    // Seeded random operands at this path's lengths (splitmix64).
    let mut state = 0x6d6f_6465_7870_u64;
    let mut next = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    for case in 0..64 {
        let significant = 1 + case % 48;
        let lengths = [
            next() as usize % 130,
            next() as usize % 40,
            significant + next() as usize % 3,
        ];
        let mut operands: Vec<Vec<u8>> = lengths
            .iter()
            .map(|length| (0..*length).map(|_| next() as u8).collect())
            .collect();
        let zeros = lengths[2] - significant;
        operands[2][..zeros].fill(0);
        operands[2][zeros] |= 2;
        calls.push((
            format!("modexp random {case}, lengths {lengths:?}"),
            call(&operands[0], &operands[1], &operands[2]),
        ));
    }
    let two_256 = [&[1u8][..], &[0; 32]].concat();
    let two_384 = [&[1u8][..], &[0; 48]].concat();
    for (label, modulus) in [
        ("1", vec![1]),
        ("1, 40 bytes", [vec![0; 39], vec![1]].concat()),
        ("2", vec![2]),
        ("2^256", two_256),
        ("2^384 - 1", vec![0xff; 48]),
        ("2^384", two_384),
        ("zero, 33 bytes", vec![0; 33]),
        ("zero, 49 bytes", vec![0; 49]),
    ] {
        calls.push((
            format!("modexp modulus {label}"),
            call(&bytes(64, 3), &[0x01, 0x00, 0x01], &modulus),
        ));
    }
    // Powers that reach zero part way (an even base modulo a power of two), and one whose low
    // limb is zero before the rest is.
    let mut two_64 = vec![1u8];
    two_64.extend([0; 8]);
    let mut two_320 = vec![1u8];
    two_320.extend([0; 40]);
    for (label, base, exponent, modulus) in [
        (
            "2^512 mod 2^256",
            vec![2],
            vec![0x02, 0x00, 0xff],
            [&[1u8][..], &[0; 32]].concat(),
        ),
        (
            "2^(64 * 769) mod 2^320",
            two_64.clone(),
            vec![0x03, 0x01],
            two_320.clone(),
        ),
        ("2^192 mod 2^320", two_64, vec![0x03], two_320),
        ("6^255 mod 2^8", vec![6], vec![0xff], vec![1, 0]),
    ] {
        calls.push((format!("modexp {label}"), call(&base, &exponent, &modulus)));
    }
    calls
}

/// keccak256 and sha256 over parts: one cut at every offset of the first block (136 bytes for
/// keccak, 64 for sha256) of a message that crosses several, totals on both sides of every
/// padding boundary, empty parts, and many short parts. Each part is placed at a chosen
/// offset mod 8 in the input, which is its address mod 8 on ZisK, so whole blocks are read
/// both in place (8-aligned) and through the sponge's buffer (not aligned).
fn parts_calls() -> Vec<(String, Vec<u8>)> {
    let message = |length: usize| -> Vec<u8> { (0..length).map(|i| (i * 89 + 5) as u8).collect() };
    let mut calls = Vec::new();
    for (op, block, name) in [
        (Op::Keccak256Parts, 136usize, "keccak"),
        (Op::Sha256Parts, 64, "sha256"),
    ] {
        let long = message(2 * block + 40);
        for cut in 0..=block {
            // The second part's first whole block starts `block - cut` bytes in (or at once
            // when the cut ends a block), so placing the part at `cut` puts that block on an
            // 8-byte boundary, and at `cut + 1` off it: even cuts get the one, odd the other.
            let second = cut + cut % 2;
            let parts = [(&long[..cut], 0), (&long[cut..], second)];
            calls.push((
                format!(
                    "{name} parts cut at {cut} of {}, second part at {}",
                    long.len(),
                    second % 8
                ),
                encode_parts(op, &parts),
            ));
        }
        // Around the padding: sha256 needs 9 free bytes in the last block, keccak 1.
        let totals = [
            0,
            1,
            block - 9,
            block - 8,
            block - 1,
            block,
            block + 1,
            2 * block - 9,
            2 * block - 8,
            2 * block,
        ];
        for total in totals {
            let bytes = message(total);
            let middle = total / 2;
            let parts = [(&bytes[..middle], 0), (&[][..], 3), (&bytes[middle..], 5)];
            calls.push((
                format!("{name} parts total {total} with an empty part"),
                encode_parts(op, &parts),
            ));
        }
        calls.push((format!("{name} parts of no part"), encode_parts(op, &[])));
        calls.push((
            format!("{name} parts of one empty part"),
            encode_parts(op, &[(&[][..], 0)]),
        ));
        let bytes = message(5 * block + 3);
        let shorts: Vec<(&[u8], usize)> = bytes
            .chunks(block / 2 - 3)
            .enumerate()
            .map(|(index, part)| (part, index % 8))
            .collect();
        calls.push((
            format!("{name} parts of {} short parts", shorts.len()),
            encode_parts(op, &shorts),
        ));
        // A part that holds whole blocks after completing one left pending: its first whole
        // block starts `block - 7` bytes in, so at offset 7 it is 8-aligned and at 0 it is not.
        for second in [7, 0] {
            let parts = [
                (&bytes[..7], 0),
                (&bytes[7..4 * block + 1], second),
                (&bytes[4 * block + 1..], 2),
            ];
            calls.push((
                format!("{name} parts with whole blocks after a pending one, at {second}"),
                encode_parts(op, &parts),
            ));
        }
        // Whole blocks from the start of a part, at every alignment.
        for offset in 0..8 {
            calls.push((
                format!("{name} parts of one {}-byte part at {offset}", 3 * block),
                encode_parts(op, &[(&bytes[..3 * block], offset)]),
            ));
        }
    }
    calls
}

/// keccak256 over two parts at every keccak rate boundary: totals of 0, 1, 135, 136, 137, 271,
/// 272 and 273 bytes, cut at each of those offsets the total reaches, with the two parts both
/// 8-aligned, both not, and one of each.
fn keccak_boundary_parts_calls() -> Vec<(String, Vec<u8>)> {
    let boundaries = [0usize, 1, 135, 136, 137, 271, 272, 273];
    let mut calls = Vec::new();
    for total in boundaries {
        let message: Vec<u8> = (0..total).map(|i| (i * 211 + 3) as u8).collect();
        for cut in boundaries.into_iter().filter(|cut| *cut <= total) {
            for (first, second) in [(0, 0), (1, 5), (0, 7), (3, 0)] {
                calls.push((
                    format!(
                        "keccak parts total {total} cut at {cut}, parts at {first} and {second}"
                    ),
                    encode_parts(
                        Op::Keccak256Parts,
                        &[(&message[..cut], first), (&message[cut..], second)],
                    ),
                ));
            }
        }
    }
    calls
}

/// Inputs no precompile passes on, because it rejects them first, but which the ZisK arm checks
/// again and must answer as the host arm does: lengths that are not a whole number of pairs, a
/// recovery id above 1, operands past EIP-7823, and padding in a pairing's G2 point.
fn zisk_branch_calls() -> Vec<(&'static str, Vec<u8>)> {
    let over = crypto::MODEXP_MAX_LEN + 1;
    let modexp = |lengths: [usize; 3]| {
        let mut arguments = Vec::new();
        for length in lengths {
            arguments.extend_from_slice(&(length as u32).to_be_bytes());
        }
        arguments.resize(arguments.len() + lengths.iter().sum::<usize>(), 1);
        encode(Op::Modexp, &arguments)
    };
    // EEST's ecrecover valid_signature_1 with recovery id 2.
    let recover = [
        "18c547e4f7b0f325ad1e56f57e26c745b09a3e503d86e00e5255ff7f715d3d1c",
        "73b1693892219d736caba55bdb67216e485557ea6b6af75f37096c9aa6a5a75f",
        "eeb940b1d03b21e36b0e47e79769f095fe2ab855bd91e3a38756b7d75a9c4549",
        "02",
    ]
    .concat();
    // Infinity in G1 and a set padding byte in the first coordinate of G2.
    let mut g2_padding = vec![0u8; crypto::BLS12_PAIR_LEN];
    g2_padding[128] = 1;
    vec![
        (
            "bn254 pairing of 191 bytes",
            encode(Op::Bn254Pairing, &[0; 191]),
        ),
        ("bls12 g1 msm of no pair", encode(Op::Bls12G1Msm, &[])),
        (
            "bls12 g1 msm of 161 bytes",
            encode(Op::Bls12G1Msm, &[0; 161]),
        ),
        ("bls12 g2 msm of no pair", encode(Op::Bls12G2Msm, &[])),
        (
            "bls12 g2 msm of 289 bytes",
            encode(Op::Bls12G2Msm, &[0; 289]),
        ),
        ("bls12 pairing of no pair", encode(Op::Bls12Pairing, &[])),
        (
            "bls12 pairing of 385 bytes",
            encode(Op::Bls12Pairing, &[0; 385]),
        ),
        (
            "bls12 pairing with G2 padding",
            encode(Op::Bls12Pairing, &g2_padding),
        ),
        (
            "secp256k1 recover with recovery id 2",
            encode(Op::Secp256k1Recover, &hex::decode(&recover).expect("hex")),
        ),
        ("modexp base of 1025 bytes", modexp([over, 1, 1])),
        ("modexp exponent of 1025 bytes", modexp([1, over, 1])),
        ("modexp modulus of 1025 bytes", modexp([1, 1, over])),
    ]
}
