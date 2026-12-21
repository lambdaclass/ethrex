//! EIP-8141 claims, signature hashes, `HASCLAIM`, `TXPARAM` and the protocol
//! verifiers (invariants `CLM-*`).

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        FrameMode, FrameTransaction, LEANSPHINCS_VERIFIER_GAS, ProofClaimError, ProofParts,
        Transaction, claim_length,
        frame_ssz::{
            SszRoot, compatible_union_root, frame_root, progressive_byte_list_root,
            progressive_container_root,
        },
    },
    utils::keccak,
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_soundness_hegota::*;

/// The EIP's transaction hash vectors (`assets/eip-8141/transaction-hash-vectors.json`).
const VECTORS: &str =
    include_str!("../../../crates/common/types/testdata/eip8141_transaction_hash_vectors.json");

/// The EIP-8250 transaction hash vectors (`assets/eip-8250/transaction-hash-vectors.json`):
/// frame transactions with nonce keys, which EIP-8141 reserves but the payload root
/// covers.
const EIP8250_VECTORS: &str =
    include_str!("../../../crates/common/types/testdata/eip8250_transaction_hash_vectors.json");

fn vectors() -> Vec<serde_json::Value> {
    serde_json::from_str(VECTORS).expect("vectors")
}

/// Every transaction hash vector: the 11 of EIP-8141, the 7 of EIP-8250 and the
/// mixed signature vector.
fn all_vectors() -> Vec<serde_json::Value> {
    let mut all = vectors();
    all.extend(serde_json::from_str::<Vec<serde_json::Value>>(EIP8250_VECTORS).expect("vectors"));
    all.push(serde_json::from_str(MIXED_SIGNATURES).expect("vector"));
    all
}

fn decode_vector(vector: &serde_json::Value) -> FrameTransaction {
    let raw = hex(&vector["rawTransaction"]);
    let Ok(Transaction::FrameTransaction(tx)) = Transaction::decode_canonical(&raw) else {
        panic!("{}: not a frame transaction", vector["name"]);
    };
    tx
}

/// The contract the reader frames run.
const READER: Address = Address::repeat_byte(0xB4);
/// A sender whose code approves both scopes unconditionally.
const SENDER: Address = Address::repeat_byte(0x5E);

fn hex(value: &serde_json::Value) -> Vec<u8> {
    let text = value.as_str().expect("a hex string");
    (2..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2).expect("two digits"), 16).expect("hex"))
        .collect()
}

/// `[proofs, VERIFY(sender), DEFAULT(READER)]` from a sender that approves
/// unconditionally, with `reader` as `READER`'s code. Returns the report and the
/// state after it.
fn run_reader(
    proofs: Vec<ethrex_common::types::Frame>,
    signers: &Signers,
    reader: Bytes,
) -> (
    Result<ethrex_levm::errors::ExecutionReport, ethrex_levm::errors::VMError>,
    ethrex_levm::db::gen_db::GeneralizedDatabase,
    FrameTransaction,
) {
    let mut frames = proofs;
    frames.push(verify(SENDER, 3));
    frames.push(default_frame(READER, Bytes::new()));
    let mut tx = frame_tx(SENDER, frames);
    sign(&mut tx, signers);
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (READER, Seed::with_code(reader)),
    ]);
    let result = run(&mut db, &tx);
    (result, db, tx)
}

/// Code storing, in slot `i`, the result of the `i`-th query: `HASCLAIM` of
/// `claim` under `verifier`, with the claim written at memory offset 0.
fn hasclaim_queries(queries: &[(U256, Vec<u8>)]) -> Bytes {
    let mut code = Vec::new();
    for (index, (verifier, claim)) in queries.iter().enumerate() {
        code.extend_from_slice(&mstore_bytes(claim));
        code.extend_from_slice(&push32(U256::from(claim.len())));
        code.extend_from_slice(&push32(U256::zero()));
        code.extend_from_slice(&push32(*verifier));
        code.push(0xB4);
        code.extend_from_slice(&[0x60, u8::try_from(index).expect("few queries"), 0x55]);
    }
    code.push(0x00);
    Bytes::from(code)
}

fn word(address: Address) -> U256 {
    U256::from_big_endian(H256::from(address).as_bytes())
}

#[test]
fn claim_header_bounds_and_nonzero_key() {
    let key = [0x11u8; 64];
    for k in 0..=255u8 {
        for m in [0u8, 31, 32, 40, 64, 65, 255] {
            let mut data = vec![k, m];
            data.extend_from_slice(&key);
            data.extend_from_slice(&key);
            data.extend_from_slice(&key);
            data.extend_from_slice(&key);
            let in_bounds = (32..=64).contains(&k) && (32..=64).contains(&m);
            let parsed = claim_length(&data);
            assert_eq!(
                parsed.is_ok(),
                in_bounds,
                "CLM-001 header bounds: k={k} m={m} gave {parsed:?}"
            );
            if in_bounds {
                assert_eq!(parsed, Ok(2 + usize::from(k) + usize::from(m)));
            }
        }
    }
    // The claim must be complete, and its key not all zero.
    let data = claim(&key[..32], &key[..32]);
    assert_eq!(
        claim_length(data.get(..65).expect("65 bytes")),
        Err(ProofClaimError::Truncated {
            claim_length: 66,
            data_length: 65
        }),
        "CLM-001 truncated claim"
    );
    assert_eq!(
        claim_length(&claim(&[0u8; 40], &key[..32])),
        Err(ProofClaimError::ZeroKey),
        "CLM-001 zero key"
    );
    assert_eq!(claim_length(&[32]), Err(ProofClaimError::MissingLengths));

    // Decoding rejects such a proof frame, so nothing can hash it.
    let mut tx = frame_tx(SENDER, vec![secp_proof(SENDER), verify(SENDER, 3)]);
    let mut data = tx.frames[0].data.to_vec();
    data[0] = 31;
    tx.frames[0].data = Bytes::from(data);
    let encoded = Transaction::FrameTransaction(tx.clone()).encode_canonical_to_vec();
    assert!(
        Transaction::decode_canonical(&encoded).is_err(),
        "CLM-001 decoding accepted a 31-byte key"
    );
    assert!(tx.compute_sig_hash_40().is_err());
    assert!(tx.validate_static_constraints().is_err());
}

#[test]
fn shake320_ssz_signature_hash_matches_the_vectors() {
    let vectors = all_vectors();
    assert_eq!(vectors.len(), 19, "CLM-002 the vector count");
    let mut domain = [0u8; 40];
    domain[..4].copy_from_slice(&[0x06, 0x00, 0x00, 0x08]);
    for vector in &vectors {
        let name = vector["name"].as_str().expect("a name");
        let raw = hex(&vector["rawTransaction"]);
        let tx = decode_vector(vector);
        // The EIP-6493 signing preimage: the SHAKE256/320 prefix, the payload's SSZ
        // root and the frame transaction domain, padded to a chunk.
        let payload_root = tx.payload_root().expect("CLM-002 a payload root");
        let preimage = tx.signing_preimage().expect("CLM-002 a signing preimage");
        assert_eq!(
            preimage.to_vec(),
            [&[0x81u8][..], &payload_root, &domain].concat(),
            "CLM-002 {name}: the preimage is not 0x81 || payload root || domain"
        );
        assert_eq!(
            preimage.to_vec(),
            hex(&vector["signingPreimage"]),
            "CLM-002 {name}: signing preimage"
        );
        let wide = tx.compute_sig_hash_40().expect("well-formed claims");
        assert_eq!(
            wide.as_bytes().to_vec(),
            hex(&vector["wideSigHash"]),
            "CLM-002 {name}: SHAKE256/320 signature hash"
        );
        assert_eq!(
            tx.compute_sig_hash().expect("hash").as_bytes().to_vec(),
            hex(&vector["sigHash"]),
            "CLM-002 {name}: 32-byte prefix"
        );
        assert_eq!(
            tx.compute_tx_hash().expect("hash").as_bytes().to_vec(),
            hex(&vector["txHash"]),
            "CLM-002 {name}: transaction hash"
        );
        assert_eq!(
            tx.compute_tx_hash(),
            tx.compute_sig_hash(),
            "CLM-002 {name}: the transaction hash is the signature hash"
        );
        assert_eq!(
            tx.try_payload_hash().expect("hash").as_bytes().to_vec(),
            hex(&vector["payloadHash"]),
            "CLM-002 {name}: payload hash"
        );
        assert_ne!(
            tx.payload_hash(&ethrex_crypto::NativeCrypto),
            keccak(&raw),
            "CLM-002 {name}: the payload hash is the hash of the typed encoding"
        );
        if let Some(claims) = vector.get("resolvedClaims") {
            let expected: Vec<Vec<u8>> =
                claims.as_array().expect("claims").iter().map(hex).collect();
            let resolved: Vec<Vec<u8>> = tx
                .frames
                .iter()
                .filter(|frame| frame.is_proof())
                .map(|frame| {
                    frame
                        .proof_parts()
                        .expect("a claim")
                        .resolve(&wide)
                        .to_vec()
                })
                .collect();
            assert_eq!(resolved, expected, "CLM-002 {name}: resolved claims");
        }
    }
}

#[test]
fn hasclaim_zero_message_resolves_both_lengths() {
    let (secp_secret, secp_signer) = secp_key(0x42);
    let (lean_secret, lean_pk) = lean_key(0x51);
    let proofs = vec![secp_proof(secp_signer), lean_proof(&lean_pk)];
    let secp_word = word(FRAME_TX_SECP256K1_VERIFIER);
    let lean_word = word(FRAME_TX_LEANSPHINCS_VERIFIER);
    let secp_key_bytes = H256::from(secp_signer);
    // The signature hash is fixed by the frames, not by the reader's code.
    let mut probe_tx = frame_tx(
        SENDER,
        [
            proofs.clone(),
            vec![verify(SENDER, 3), default_frame(READER, Bytes::new())],
        ]
        .concat(),
    );
    sign(
        &mut probe_tx,
        &Signers {
            secp: vec![secp_secret],
            lean: vec![lean_secret],
        },
    );
    let sig_hash = probe_tx.compute_sig_hash_40().expect("hash");
    let queries = vec![
        // 0: the 32-byte zero sentinel: the secp256k1 claim over the 32-byte hash.
        (secp_word, claim(secp_key_bytes.as_bytes(), &[0u8; 32])),
        // 1: the same claim with the hash written out.
        (
            secp_word,
            claim(secp_key_bytes.as_bytes(), &sig_hash.as_bytes()[..32]),
        ),
        // 2: the 40-byte zero sentinel: the leanSPHINCS claim over the 40-byte hash.
        (lean_word, claim(&lean_pk, &[0u8; 40])),
        // 3: the same claim with the 40-byte hash written out.
        (lean_word, claim(&lean_pk, sig_hash.as_bytes())),
        // 4: a 40-byte zero message is the 40-byte hash, which secp256k1 never signs.
        (secp_word, claim(secp_key_bytes.as_bytes(), &[0u8; 40])),
        // 5: 33 zero bytes are a literal message, which nobody signed.
        (secp_word, claim(secp_key_bytes.as_bytes(), &[0u8; 33])),
        // 6: the 32-byte hash under the leanSPHINCS key is no claim either.
        (lean_word, claim(&lean_pk, &[0u8; 32])),
    ];
    let (result, db, _) = run_reader(
        proofs,
        &Signers {
            secp: vec![secp_secret],
            lean: vec![lean_secret],
        },
        hasclaim_queries(&queries),
    );
    let report = result.expect("both claims hold");
    assert_eq!(receipt(&report, 3).0, 1, "the reader ran");
    let expected = [1u64, 1, 1, 1, 0, 0, 0];
    for (index, expected) in expected.iter().enumerate() {
        assert_eq!(
            slot(&db, READER, H256::from_low_u64_be(index as u64)),
            U256::from(*expected),
            "CLM-003 sentinel resolution mismatch at query {index}"
        );
    }
}

/// Code measuring one `HASCLAIM(verifier, offset, length)`: slot 0 gets the
/// result, slot 1 the gas the four instructions between two `GAS` reads cost
/// (three `PUSH32` and the `HASCLAIM`, plus the second `GAS`), slot 2 `MSIZE`.
fn hasclaim_meter(prelude: &[u8], verifier: U256, offset: U256, length: U256) -> Bytes {
    let mut code = prelude.to_vec();
    code.push(0x5A); // GAS
    code.extend_from_slice(&push32(length));
    code.extend_from_slice(&push32(offset));
    code.extend_from_slice(&push32(verifier));
    code.extend_from_slice(&[
        0xB4, // HASCLAIM
        0x5A, // GAS
        0x90, // SWAP1: [before, after, result]
        0x60, 0x00, 0x55, // SSTORE(0, result)
        0x90, // SWAP1: [after, before]
        0x03, // SUB: before - after
        0x60, 0x01, 0x55, // SSTORE(1, cost)
        0x59, // MSIZE
        0x60, 0x02, 0x55, // SSTORE(2, msize)
        0x00,
    ]);
    Bytes::from(code)
}

#[test]
fn hasclaim_invalid_length_never_expands_memory() {
    let (secret, signer) = secp_key(0x42);
    let signers = Signers {
        secp: vec![secret],
        lean: vec![],
    };
    let verifier = word(FRAME_TX_SECP256K1_VERIFIER);
    // Out of range: 3 gas, no memory, whatever the offset, even the largest.
    for length in [U256::zero(), U256::from(65), U256::from(131), U256::MAX] {
        let (result, db, _) = run_reader(
            vec![secp_proof(signer)],
            &signers,
            hasclaim_meter(&[], verifier, U256::MAX, length),
        );
        let report = result.expect("valid transaction");
        assert_eq!(
            receipt(&report, 2).0,
            1,
            "CLM-004 an out-of-range length halted (length {length})"
        );
        assert_eq!(slot(&db, READER, H256::zero()), U256::zero());
        assert_eq!(
            slot(&db, READER, H256::from_low_u64_be(1)),
            U256::from(3 * 3 + 3 + 2),
            "CLM-004 an out-of-range length cost more than 3 gas (length {length})"
        );
        assert_eq!(
            slot(&db, READER, H256::from_low_u64_be(2)),
            U256::zero(),
            "CLM-004 an out-of-range length expanded memory"
        );
    }
    // In range but not a well-formed claim: the miss still pays for and expands
    // the 66 bytes, three words.
    let (result, db, _) = run_reader(
        vec![secp_proof(signer)],
        &signers,
        hasclaim_meter(&[], verifier, U256::zero(), U256::from(66)),
    );
    result.expect("valid transaction");
    assert_eq!(slot(&db, READER, H256::zero()), U256::zero());
    assert_eq!(
        slot(&db, READER, H256::from_low_u64_be(1)),
        U256::from(3 * 3 + (3 + 3 * 3 + 3 * 3) + 2),
        "CLM-004 an in-range miss is charged its words and its expansion"
    );
    assert_eq!(slot(&db, READER, H256::from_low_u64_be(2)), U256::from(96));
    // A well-formed claim of another length than `length` is no claim.
    let held = claim(H256::from(signer).as_bytes(), &[0u8; 32]);
    let (result, db, _) = run_reader(
        vec![secp_proof(signer)],
        &signers,
        hasclaim_meter(&mstore_bytes(&held), verifier, U256::zero(), U256::from(67)),
    );
    result.expect("valid transaction");
    assert_eq!(
        slot(&db, READER, H256::zero()),
        U256::zero(),
        "CLM-004 a claim shorter than length matched"
    );
    // In range with an unreachable offset: an exceptional halt of the reader.
    let (result, db, _) = run_reader(
        vec![secp_proof(signer)],
        &signers,
        hasclaim_meter(&[], verifier, U256::MAX, U256::from(66)),
    );
    let report = result.expect("only the reader frame fails");
    assert_eq!(receipt(&report, 2).0, 0);
    assert_eq!(
        receipt(&report, 2).1,
        500_000,
        "the halt consumed the frame"
    );
    assert_eq!(slot(&db, READER, H256::from_low_u64_be(1)), U256::zero());
}

#[test]
fn hasclaim_preserves_verifier_high_bits() {
    let (secret, signer) = secp_key(0x42);
    let held = claim(H256::from(signer).as_bytes(), &[0u8; 32]);
    let exact = word(FRAME_TX_SECP256K1_VERIFIER);
    let dirty_high = exact | (U256::one() << 200);
    let dirty_top = exact | (U256::one() << 255);
    let (result, db, _) = run_reader(
        vec![secp_proof(signer)],
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
        hasclaim_queries(&[
            (exact, held.clone()),
            (dirty_high, held.clone()),
            (dirty_top, held),
        ]),
    );
    result.expect("valid transaction");
    assert_eq!(slot(&db, READER, H256::zero()), U256::one());
    for index in [1u64, 2] {
        assert_eq!(
            slot(&db, READER, H256::from_low_u64_be(index)),
            U256::zero(),
            "CLM-005 a verifier word with high bits set matched (query {index})"
        );
    }
}

#[test]
fn proof_replacement_keeps_the_transaction_hash_changes_the_payload_hash() {
    let base = |first: &[u8], second: &[u8]| {
        let key = [0x22u8; 32];
        frame_tx(
            SENDER,
            vec![
                proof_frame(
                    Address::repeat_byte(0x7E),
                    &claim(&key, &[1u8; 32]),
                    first,
                    50_000,
                ),
                proof_frame(
                    Address::repeat_byte(0x7E),
                    &claim(&key, &[2u8; 32]),
                    second,
                    50_000,
                ),
                verify(SENDER, 3),
            ],
        )
    };
    let a = base(&[1u8; 8], &[3u8; 8]);
    let native = &ethrex_crypto::NativeCrypto;
    // The same proof lengths, other bytes, in either proof.
    for other in [base(&[2u8; 8], &[3u8; 8]), base(&[1u8; 8], &[4u8; 8])] {
        assert_eq!(a.compute_sig_hash_40(), other.compute_sig_hash_40());
        assert_eq!(
            a.compute_tx_hash().expect("hash"),
            other.compute_tx_hash().expect("hash"),
            "CLM-006 replacing a proof changed the transaction hash"
        );
        assert_ne!(
            a.payload_hash(native),
            other.payload_hash(native),
            "CLM-006 replacing a proof kept the payload hash"
        );
    }
    // The transaction hash is the 32-byte signature hash, through `replace_proof` too.
    assert_eq!(
        a.compute_tx_hash(),
        a.compute_sig_hash(),
        "CLM-006 the transaction hash is not the signature hash"
    );
    let mut replaced = a.clone();
    replaced
        .replace_proof(1, &[9u8; 8])
        .expect("a proof frame with a claim");
    assert_eq!(
        Transaction::FrameTransaction(replaced.clone()).hash(native),
        Transaction::FrameTransaction(a.clone()).hash(native),
        "CLM-006 replace_proof changed the transaction hash"
    );
    assert_ne!(replaced.payload_hash(native), a.payload_hash(native));
    // Another proof length is another signature hash, and so another transaction.
    let longer = base(&[1u8; 9], &[3u8; 8]);
    assert_ne!(a.compute_sig_hash_40(), longer.compute_sig_hash_40());
    assert_ne!(
        a.compute_tx_hash().expect("hash"),
        longer.compute_tx_hash().expect("hash"),
        "CLM-006 a proof of another length kept the transaction hash"
    );
}

#[test]
fn reserved_flag_bits_are_valid_with_no_mode() {
    // Bits 3 to 7 of a frame's flags are reserved, valid with no mode: a frame of
    // any mode that sets one fails the static constraints.
    let (_, signer) = secp_key(0x42);
    let tx = frame_tx(
        SENDER,
        vec![
            secp_proof(signer),
            verify(SENDER, 3),
            sender_frame(READER, Bytes::new()),
            default_frame(READER, Bytes::new()),
        ],
    );
    assert_eq!(tx.validate_static_constraints(), Ok(()));
    for index in 0..tx.frames.len() {
        for bit in 3..8 {
            let mut flagged = tx.clone();
            flagged.frames[index].flags |= 1 << bit;
            let mode = flagged.frames[index].execution_mode();
            let result = flagged.validate_static_constraints();
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| error.contains("invalid flags for its mode")),
                "CLM-010 a {mode:?} frame set reserved flag bit {bit} and passed: {result:?}"
            );
        }
    }
}

/// A chunk holding `bytes`, right-padded with zeros.
fn chunk(bytes: &[u8]) -> SszRoot {
    let mut chunk = [0u8; 40];
    chunk[..bytes.len()].copy_from_slice(bytes);
    chunk
}

#[test]
fn a_proof_frame_commits_to_its_claim_and_the_length_of_its_proof() {
    // EIP-8141 `ssz_transaction`: the `data` of a proof frame's `BasicFrame` is its
    // claim, both length bytes included, followed by `uint32be(len(proof))`; every
    // other field is as the frame holds it.
    for vector in &all_vectors() {
        let name = vector["name"].as_str().expect("a name");
        let tx = decode_vector(vector);
        for frame in tx.frames.iter().filter(|frame| frame.is_proof()) {
            let parts = frame.proof_parts().expect("a well-formed claim");
            let length = u32::try_from(parts.proof.len()).expect("a short proof");
            let data = [parts.claim, &length.to_be_bytes()].concat();
            let gas_amounts = progressive_container_root(&[
                chunk(&frame.gas_limit.to_le_bytes()),
                chunk(&frame.state_gas_limit.to_le_bytes()),
            ]);
            let basic_frame = progressive_container_root(&[
                chunk(&[frame.mode]),
                chunk(&[frame.flags]),
                chunk(frame.target.as_bytes()),
                gas_amounts,
                chunk(&frame.value.to_little_endian()),
                progressive_byte_list_root(&data),
            ]);
            assert_eq!(
                frame_root(frame),
                Ok(compatible_union_root(&basic_frame, 0x01)),
                "CLM-011 {name}: a proof frame's root is not over its claim and uint32be(len(proof))"
            );
        }
    }
    // The proof's bytes are not in the payload, only its length: a proof of the same
    // length keeps the frame root and one of another length changes it.
    let (_, signer) = secp_key(0x42);
    let tx = frame_tx(SENDER, vec![secp_proof(signer), verify(SENDER, 3)]);
    let mut same_length = tx.clone();
    same_length
        .replace_proof(0, &[0xEEu8; 65])
        .expect("a proof frame");
    assert_eq!(
        frame_root(&tx.frames[0]),
        frame_root(&same_length.frames[0]),
        "CLM-011 a proof of the same length changed the frame root"
    );
    let mut longer = tx.clone();
    longer
        .replace_proof(0, &[0xEEu8; 66])
        .expect("a proof frame");
    assert_ne!(
        frame_root(&tx.frames[0]),
        frame_root(&longer.frames[0]),
        "CLM-011 a proof of another length kept the frame root"
    );
}

#[test]
fn leansphincs_exact_wire_and_gas_boundary() {
    let (secret, pk) = lean_key(0x51);
    let run_at = |gas: u64| {
        let mut proof = lean_proof(&pk);
        proof.gas_limit = gas;
        let (result, _, tx) = run_reader(
            vec![proof],
            &Signers {
                secp: vec![],
                lean: vec![secret],
            },
            Bytes::from_static(&[0x00]),
        );
        (result, tx)
    };
    // The verifier's 23,500 gas plus the warm verifier access, exactly.
    let (result, tx) = run_at(23_600);
    let report = result.expect("CLM-007 the claim holds at exactly 23,600 gas");
    assert_eq!(receipt(&report, 0), (1, 23_600, 0));
    let parts = tx.frames[0].proof_parts().expect("claim");
    assert_eq!((parts.key.len(), parts.msg.len()), (40, 40));
    assert_eq!(
        parts.proof.len(),
        6772,
        "CLM-007 unpadded 6,772-byte signature"
    );
    let (result, _) = run_at(23_599);
    assert!(
        is_invalid(&result),
        "CLM-007 the claim held one gas short of the verifier: {result:?}"
    );
    assert_eq!(
        LEANSPHINCS_VERIFIER_GAS, 23_500,
        "CLM-007 the leanSPHINCS verifier gas"
    );
}

#[test]
fn txparam_removed_selectors_halt() {
    let (secret, signer) = secp_key(0x42);
    let signers = Signers {
        secp: vec![secret],
        lean: vec![],
    };
    // TXPARAM(param), then SSTORE(0, value); STOP.
    let txparam = |param: u8| Bytes::from(vec![0x60, param, 0xB0, 0x60, 0x00, 0x55, 0x00]);
    for removed in [0x08u8, 0x10] {
        let (result, db, _) = run_reader(vec![secp_proof(signer)], &signers, txparam(removed));
        let report = result.expect("only the reader frame fails");
        assert_eq!(
            receipt(&report, 2).0,
            0,
            "CLM-008 TXPARAM({removed:#04x}) did not halt"
        );
        assert_eq!(receipt(&report, 2).1, 500_000, "a halt consumes the frame");
        assert_eq!(slot(&db, READER, H256::zero()), U256::zero());
    }
    // The frame count is still a parameter.
    let (result, db, _) = run_reader(vec![secp_proof(signer)], &signers, txparam(0x09));
    assert_eq!(receipt(&result.expect("valid"), 2).0, 1);
    assert_eq!(slot(&db, READER, H256::zero()), U256::from(3));
    // FRAMEPARAM(0x08) is the frame value, not a signature hash.
    let frameparam_value = Bytes::from(vec![0x60, 0x08, 0x60, 0x02, 0xB3, 0x60, 0x00, 0x55, 0x00]);
    let (result, db, _) = run_reader(vec![secp_proof(signer)], &signers, frameparam_value);
    assert_eq!(receipt(&result.expect("valid"), 2).0, 1);
    assert_eq!(slot(&db, READER, H256::zero()), U256::zero());
}

#[test]
fn round_trip_keeps_every_claim_byte() {
    // Decoding and encoding a proof frame keeps both length bytes and the proof.
    let (_, pk) = lean_key(0x51);
    let tx = frame_tx(SENDER, vec![lean_proof(&pk), verify(SENDER, 3)]);
    let frame = &tx.frames[0];
    let encoded = frame.encode_to_vec();
    let decoded = ethrex_common::types::Frame::decode(&encoded).expect("decodes");
    assert_eq!(&decoded, frame, "CLM-009 the round trip changed the frame");
    let parts = ProofParts::parse(&decoded.data).expect("claim");
    assert_eq!(
        parts.claim.get(..2),
        Some(&[40u8, 40][..]),
        "CLM-009 the length bytes"
    );
    assert_eq!(
        decoded.execution_mode(),
        FrameMode::Proof,
        "CLM-009 the frame mode"
    );
}

/// The EIP's mixed signature vector (`assets/eip-8141/mixed-signatures.json`).
const MIXED_SIGNATURES: &str =
    include_str!("../../../crates/common/types/testdata/eip8141_mixed_signatures.json");

#[test]
fn the_mixed_signature_vector_executes_both_protocol_verifiers() {
    let vector: serde_json::Value = serde_json::from_str(MIXED_SIGNATURES).expect("vector");
    let tx = decode_vector(&vector);
    // Its sender is a keyed account whose key is the leanSPHINCS public key the
    // second proof frame claims, so its VERIFY frame runs the default code and
    // approves on that claim; the secp256k1 claim is of another signer.
    let lean = tx.frames[1].proof_parts().expect("leanSPHINCS claim");
    assert_eq!((lean.key.len(), lean.msg.len()), (40, 40));
    let words = ethrex_common::types::key_storage_words(FRAME_TX_LEANSPHINCS_VERIFIER, lean.key)
        .expect("a 40-byte key");
    assert_eq!(words.len(), 2, "a 40-byte key takes two words");
    let mut sender = Seed::with_code(ecdsa_disabled_indicator(DEFAULT_ACCOUNT)).nonce(tx.nonce);
    for (index, word) in (0u64..).zip(&words) {
        sender = sender.slot(key_slot(index), U256::from_big_endian(word.as_bytes()));
    }
    let mut db = state(&[(tx.sender, sender)]);
    let report = run(&mut db, &tx).expect("CLM-012 the vector is a valid transaction");
    // Each proof frame is charged its whole budget, the warm verifier access plus
    // its verifier's cost.
    assert_eq!(
        receipt(&report, 0),
        (1, WARM + 3_000, 0),
        "CLM-012 secp256k1"
    );
    assert_eq!(
        receipt(&report, 1),
        (1, WARM + LEANSPHINCS_VERIFIER_GAS, 0),
        "CLM-012 leanSPHINCS"
    );
    // The default code reads the two key words of the warm sender.
    assert_eq!(receipt(&report, 2), (1, WARM + 2 * COLD_SLOT, 0));
    assert_eq!(receipt(&report, 3).0, 1);
    assert_eq!(report.payer_address, Some(tx.sender));
    assert_eq!(nonce(&db, tx.sender), tx.nonce + 1);

    // With one bit of the leanSPHINCS signature flipped the claim fails, and with
    // it the transaction.
    let mut tampered = tx.clone();
    let mut data = tampered.frames[1].data.to_vec();
    let last = data.len() - 1;
    data[last] ^= 1;
    tampered.frames[1].data = Bytes::from(data);
    let mut sender = Seed::with_code(ecdsa_disabled_indicator(DEFAULT_ACCOUNT)).nonce(tx.nonce);
    for (index, word) in (0u64..).zip(&words) {
        sender = sender.slot(key_slot(index), U256::from_big_endian(word.as_bytes()));
    }
    let mut db = state(&[(tx.sender, sender)]);
    assert!(
        is_invalid(&run(&mut db, &tampered)),
        "CLM-012 a tampered leanSPHINCS proof held"
    );
}
