//! The host arm against published vectors whose expected outputs the execution spec computed
//! (`tests/data/*.tsv`; each file names its sources), through the same `crypto::ops` calls the
//! `crypto-test` ZisK guest runs.

mod support;

use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use primitives::hex;
use support::{Expected, FILES, Kind, parse, precompile};

fn check(file: &str) {
    let (_, kind, text) = FILES
        .iter()
        .find(|(name, _, _)| *name == file)
        .expect("a vector file");
    let vectors = parse(text);
    assert!(!vectors.is_empty(), "{file}: no vectors");
    let failures: Vec<String> = vectors
        .iter()
        .filter_map(|vector| {
            let got = precompile(&HostCrypto, *kind, &vector.input);
            (got != vector.expected).then(|| {
                format!(
                    "  {}: got {}, want {}",
                    vector.name,
                    show(&got),
                    show(&vector.expected)
                )
            })
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{file}: {} of {} vectors differ from the spec\n{}",
        failures.len(),
        vectors.len(),
        failures.join("\n")
    );
}

fn show(expected: &Expected) -> String {
    match expected {
        Expected::Halt => "halt".to_string(),
        Expected::Output(bytes) => format!("0x{}", hex::encode(bytes)),
    }
}

#[test]
fn every_vector_file_is_checked_and_non_trivial() {
    for (name, kind, text) in FILES {
        let vectors = parse(text);
        assert!(vectors.len() >= 4, "{name}: only {} vectors", vectors.len());
        let reaching_the_primitive = vectors
            .iter()
            .filter(|vector| support::call(kind, &vector.input).is_ok())
            .count();
        assert!(
            reaching_the_primitive >= 4,
            "{name}: {reaching_the_primitive} reach the primitive"
        );
    }
}

#[test]
fn keccak256_published_vectors() {
    for (input, hash) in [
        (
            &b""[..],
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
        ),
        (
            b"abc",
            "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45",
        ),
        (
            b"The quick brown fox jumps over the lazy dog",
            "4d741b6f1eb29cb2a9b9911c82f56fa8d73b04959d3d9d222895df6c0b28aa15",
        ),
    ] {
        assert_eq!(hex::encode(&HostCrypto.keccak256(input).0), hash);
    }
    assert_eq!(HostCrypto.keccak256(&[]), KECCAK_EMPTY);
}

#[test]
fn ecrecover() {
    check("ecrecover");
}

#[test]
fn sha256() {
    check("sha256");
}

#[test]
fn ripemd160() {
    check("ripemd160");
}

#[test]
fn modexp() {
    check("modexp");
}

#[test]
fn bn254_add() {
    check("bn254_add");
}

#[test]
fn bn254_mul() {
    check("bn254_mul");
}

#[test]
fn bn254_pairing() {
    check("bn254_pairing");
}

#[test]
fn blake2f() {
    check("blake2f");
}

#[test]
fn p256verify() {
    check("p256verify");
}

#[test]
fn kzg_point_evaluation() {
    check("kzg");
}

#[test]
fn bls12_g1add() {
    check("bls12_g1add");
}

#[test]
fn bls12_g1msm() {
    check("bls12_g1msm");
}

#[test]
fn bls12_g2add() {
    check("bls12_g2add");
}

#[test]
fn bls12_g2msm() {
    check("bls12_g2msm");
}

#[test]
fn bls12_pairing() {
    check("bls12_pairing");
}

#[test]
fn bls12_map_fp_to_g1() {
    check("bls12_map_fp_to_g1");
}

#[test]
fn bls12_map_fp2_to_g2() {
    check("bls12_map_fp2_to_g2");
}

#[test]
fn modexp_rejects_operands_past_eip_7823() {
    let long = vec![1u8; crypto::MODEXP_MAX_LEN + 1];
    let short = [3u8];
    let mut out = [0xaa];
    assert!(!HostCrypto.modexp(&long, &short, &short, &mut out));
    assert!(!HostCrypto.modexp(&short, &long, &short, &mut out));
    assert!(!HostCrypto.modexp(&short, &short, &long, &mut vec![0; long.len()]));
    let max = vec![1u8; crypto::MODEXP_MAX_LEN];
    assert!(HostCrypto.modexp(&max, &short, &short, &mut out));
    assert_eq!(out, [1]);
    // The result is the modulus's length, which the caller's buffer must be.
    assert!(!HostCrypto.modexp(&max, &short, &short, &mut [0; 2]));
}

#[test]
fn secp256k1_recover_accepts_high_s_and_rejects_bad_recovery_ids() {
    // EEST valid_signature_1 and the same signature with s replaced by n - s and the parity
    // flipped: both recover the same address, which the caller's low-s rule must reject for
    // transactions but ECRECOVER accepts.
    let msg = primitives::B256::from_slice(
        &hex::decode("18c547e4f7b0f325ad1e56f57e26c745b09a3e503d86e00e5255ff7f715d3d1c").unwrap(),
    )
    .unwrap();
    let r =
        hex::decode("73b1693892219d736caba55bdb67216e485557ea6b6af75f37096c9aa6a5a75f").unwrap();
    let s = primitives::U256::from_be_slice(
        &hex::decode("eeb940b1d03b21e36b0e47e79769f095fe2ab855bd91e3a38756b7d75a9c4549").unwrap(),
    )
    .unwrap();
    let n = primitives::U256::from_be_slice(
        &hex::decode("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141").unwrap(),
    )
    .unwrap();
    let signature = |s: primitives::U256| -> [u8; 64] {
        [r.clone(), s.to_be_bytes().to_vec()]
            .concat()
            .try_into()
            .unwrap()
    };
    let expected = hex::decode("a94f5374fce5edbc8e2a8697c15331677e6ebf0b").unwrap();
    let high = HostCrypto
        .secp256k1_recover(&msg, &signature(s), 1)
        .unwrap();
    let low = HostCrypto
        .secp256k1_recover(&msg, &signature(n.wrapping_sub(s)), 0)
        .unwrap();
    assert_eq!(high.0.to_vec(), expected);
    assert_eq!(low, high);
    assert_eq!(HostCrypto.secp256k1_recover(&msg, &signature(s), 2), None);
    assert_eq!(HostCrypto.secp256k1_recover(&msg, &signature(s), 27), None);
}

#[test]
fn halts_and_soft_failures_map_as_the_spec_does() {
    assert_eq!(
        precompile(&HostCrypto, Kind::Bls12G1Add, &[0; 255]),
        Expected::Halt
    );
    assert_eq!(
        precompile(&HostCrypto, Kind::Bls12Pairing, &[]),
        Expected::Halt
    );
    assert_eq!(
        precompile(&HostCrypto, Kind::P256Verify, &[0; 159]),
        Expected::Output(vec![])
    );
    assert_eq!(
        precompile(&HostCrypto, Kind::Ecrecover, &[0; 128]),
        Expected::Output(vec![])
    );
    assert_eq!(
        precompile(&HostCrypto, Kind::Bn254Pairing, &[]),
        Expected::Output([[0u8; 31].as_slice(), &[1]].concat())
    );
}
