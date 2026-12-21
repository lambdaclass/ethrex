//! EIP-8141 frame-transaction validation tests (migrated from inline modules).
//!
//! Covers:
//!   - Blob-gas accounting for frame transactions (migrated from `crates/common/validation.rs`).
//!   - The validation prefix the public mempool admits (EIP-8141 §Mempool,
//!     Structural Rules).

use bytes::Bytes;
use ethrex_common::constants::GAS_PER_BLOB;
use ethrex_common::types::{
    APPROVE_EXECUTION, APPROVE_EXECUTION_AND_PAYMENT, APPROVE_PAYMENT, Block, BlockBody,
    BlockHeader, ChainConfig, EIP4844Transaction, FRAME_TX_LEANSPHINCS_VERIFIER,
    FRAME_TX_MAX_VERIFY_GAS, FRAME_TX_MAX_VERIFY_STATE_GAS, FRAME_TX_SECP256K1_VERIFIER, Frame,
    FrameMode, FrameTransaction, FrameValidationError, Transaction, ValidationPrefix,
    frame_tx_expiry_verifier,
};

/// EIP-4844 `VERSIONED_HASH_VERSION_KZG`. The constant itself lives in a private
/// module of `ethrex-common`, so it is restated here.
const VERSIONED_HASH_VERSION_KZG: u8 = 0x01;
use ethrex_common::validation::verify_blob_gas_usage;
use ethrex_common::{Address, H256, U256};

// ---------------------------------------------------------------------------
// Helpers shared by blob-gas and prefix tests
// ---------------------------------------------------------------------------

/// Minimal cancun-active ChainConfig: only cancun_time set (= 0), default
/// blob schedule (max = 6 blobs per block).
fn cancun_config() -> ChainConfig {
    ChainConfig {
        cancun_time: Some(0),
        ..Default::default()
    }
}

/// A minimal FrameTransaction with the given number of blob versioned hashes.
fn frame_tx_with_blobs(n_blobs: usize) -> FrameTransaction {
    FrameTransaction {
        chain_id: 0,
        nonce_keys: vec![],
        nonce: 0,
        sender: Default::default(),
        frames: vec![Frame {
            mode: FrameMode::Default as u8,
            flags: 0x00,
            target: None,
            gas_limit: 0,
            state_gas_limit: 1_000_000,
            value: Default::default(),
            data: Bytes::new(),
        }],
        max_fee: U256::zero(),
        max_priority_fee_per_gas: U256::zero(),
        blob_versioned_hashes: (0..n_blobs).map(|_| H256::zero()).collect(),
        ..Default::default()
    }
}

/// Build a minimal Block with the given transactions and blob_gas_used header
/// value. timestamp = 1 so cancun_time = 0 is active.
fn make_block(transactions: Vec<Transaction>, blob_gas_used: u64) -> Block {
    Block {
        header: BlockHeader {
            timestamp: 1,
            gas_limit: 30_000_000,
            blob_gas_used: Some(blob_gas_used),
            excess_blob_gas: Some(0),
            ..Default::default()
        },
        body: BlockBody {
            transactions,
            ommers: vec![],
            withdrawals: Some(vec![]),
        },
    }
}

// ---------------------------------------------------------------------------
// EIP-8141 frame tx blob gas accounting
// ---------------------------------------------------------------------------

#[test]
fn frame_tx_blob_gas_counts_correctly() {
    let config = cancun_config();
    let tx = Transaction::FrameTransaction(frame_tx_with_blobs(2));
    let block = make_block(vec![tx], 2 * GAS_PER_BLOB as u64);
    assert!(verify_blob_gas_usage(&block, &config).is_ok());
}

#[test]
fn frame_tx_blob_gas_mismatch_fails() {
    use ethrex_common::errors::InvalidBlockError;
    let config = cancun_config();
    let tx = Transaction::FrameTransaction(frame_tx_with_blobs(2));
    // Header claims 0 but actual is 2 * GAS_PER_BLOB
    let block = make_block(vec![tx], 0);
    assert!(matches!(
        verify_blob_gas_usage(&block, &config),
        Err(InvalidBlockError::BlobGasUsedMismatch)
    ));
}

#[test]
fn mixed_eip4844_and_frame_tx_blobs_counted_together() {
    let config = cancun_config();
    let eip4844_tx = Transaction::EIP4844Transaction(EIP4844Transaction {
        blob_versioned_hashes: vec![H256::zero()],
        ..Default::default()
    });
    let frame_tx = Transaction::FrameTransaction(frame_tx_with_blobs(2));
    let expected_gas = 3 * GAS_PER_BLOB as u64; // 1 EIP-4844 + 2 frame
    let block = make_block(vec![eip4844_tx, frame_tx], expected_gas);
    assert!(verify_blob_gas_usage(&block, &config).is_ok());
}

// ---------------------------------------------------------------------------
// EIP-8141 §Mempool: the validation prefix the public mempool admits
// ---------------------------------------------------------------------------

fn sender_addr() -> Address {
    Address::from_low_u64_be(0xABCD)
}

fn expiry_verifier_frame() -> Frame {
    Frame {
        mode: FrameMode::Verify as u8,
        flags: 0x00,
        target: Some(frame_tx_expiry_verifier()),
        gas_limit: 1_000,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(vec![0u8; 8]),
    }
}

/// A proof frame for the secp256k1 verifier claiming that `signer` signed the
/// canonical signature hash, with `proof` as its proof.
fn secp256k1_proof_frame(signer: Address, proof: &[u8]) -> Frame {
    let mut data = vec![32u8, 32];
    data.extend_from_slice(ethrex_common::H256::from(signer).as_bytes());
    data.extend_from_slice(&[0u8; 32]);
    data.extend_from_slice(proof);
    Frame {
        mode: FrameMode::Proof as u8,
        flags: 0,
        target: Some(FRAME_TX_SECP256K1_VERIFIER),
        // The verifier's cost plus the access of a warm precompile.
        gas_limit: 3_100,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(data),
    }
}

/// A proof frame for the leanSPHINCS verifier over a 40-byte key and the 40-byte
/// signature hash, with a zeroed signature.
fn leansphincs_proof_frame() -> Frame {
    let mut data = vec![40u8, 40];
    data.extend_from_slice(&[0x11; 40]);
    data.extend_from_slice(&[0u8; 40]);
    data.extend_from_slice(&[0u8; 6772]);
    Frame {
        mode: FrameMode::Proof as u8,
        flags: 0,
        target: Some(FRAME_TX_LEANSPHINCS_VERIFIER),
        gas_limit: 23_600,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(data),
    }
}

/// The sender's VERIFY frame, approving execution and payment at once.
fn self_verify_frame() -> Frame {
    Frame {
        mode: FrameMode::Verify as u8,
        flags: APPROVE_EXECUTION_AND_PAYMENT,
        target: Some(sender_addr()),
        gas_limit: 10_000,
        state_gas_limit: 100_000,
        value: U256::zero(),
        data: Bytes::new(),
    }
}

fn verify_frame(flags: u8, target: Option<Address>) -> Frame {
    Frame {
        flags,
        target,
        ..self_verify_frame()
    }
}

/// A body frame of `mode`, with budgets far above the prefix caps.
fn body_frame(mode: FrameMode) -> Frame {
    Frame {
        mode: mode as u8,
        flags: 0x00,
        target: Some(Address::from_low_u64_be(0x1234)),
        gas_limit: 1_000_000,
        state_gas_limit: 10_000_000,
        value: U256::zero(),
        data: Bytes::new(),
    }
}

fn base_frame_tx_with_frames(frames: Vec<Frame>) -> FrameTransaction {
    FrameTransaction {
        sender: sender_addr(),
        frames,
        chain_id: 1,
        nonce_keys: vec![],
        nonce: 42,
        max_fee: U256::from(10_000_000_000_000_000u64),
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        ..Default::default()
    }
}

#[test]
fn the_public_prefix_is_protocol_proofs_an_expiry_frame_and_the_senders_verify_frame() {
    // Every element of the prefix, in order, then a body the public mempool does
    // not restrict: DEFAULT and SENDER frames with budgets past the prefix caps.
    let tx = base_frame_tx_with_frames(vec![
        secp256k1_proof_frame(sender_addr(), &[0u8; 65]),
        leansphincs_proof_frame(),
        expiry_verifier_frame(),
        self_verify_frame(),
        body_frame(FrameMode::Default),
        body_frame(FrameMode::Sender),
    ]);
    tx.validate_static_constraints()
        .expect("a statically valid transaction");
    assert_eq!(
        tx.validation_prefix(),
        Ok(ValidationPrefix {
            verify_index: 3,
            expiry_index: Some(2),
        })
    );

    // The proof frames and the expiry verifier frame are optional; a null target
    // stands for the sender.
    let bare = base_frame_tx_with_frames(vec![
        verify_frame(APPROVE_EXECUTION_AND_PAYMENT, None),
        body_frame(FrameMode::Sender),
    ]);
    assert_eq!(
        bare.validation_prefix(),
        Ok(ValidationPrefix {
            verify_index: 0,
            expiry_index: None,
        })
    );
}

#[test]
fn the_public_prefix_has_no_sponsor_deployment_or_contract_verifier() {
    let reject = |frames: Vec<Frame>| {
        base_frame_tx_with_frames(frames)
            .validation_prefix()
            .unwrap_err()
    };
    // A sponsored transaction: the sender approves execution, a paymaster payment.
    assert_eq!(
        reject(vec![
            verify_frame(APPROVE_EXECUTION, None),
            verify_frame(APPROVE_PAYMENT, Some(Address::from_low_u64_be(0x5B))),
        ]),
        FrameValidationError::VerifyFlagsNotExecutionAndPayment {
            frame_index: 0,
            flags: APPROVE_EXECUTION,
        }
    );
    // A paymaster's VERIFY frame first.
    assert_eq!(
        reject(vec![verify_frame(
            APPROVE_PAYMENT,
            Some(Address::from_low_u64_be(0x5B))
        )]),
        FrameValidationError::VerifyFlagsNotExecutionAndPayment {
            frame_index: 0,
            flags: APPROVE_PAYMENT,
        }
    );
    // A VERIFY frame of the sender that cannot approve payment, or carries the
    // atomic batch flag besides both scopes.
    assert_eq!(
        reject(vec![verify_frame(0, None)]),
        FrameValidationError::VerifyFlagsNotExecutionAndPayment {
            frame_index: 0,
            flags: 0,
        }
    );
    assert_eq!(
        reject(vec![verify_frame(
            APPROVE_EXECUTION_AND_PAYMENT | 0x04,
            None
        )]),
        FrameValidationError::VerifyFlagsNotExecutionAndPayment {
            frame_index: 0,
            flags: APPROVE_EXECUTION_AND_PAYMENT | 0x04,
        }
    );
    // A VERIFY frame approving both scopes at another account.
    assert_eq!(
        reject(vec![verify_frame(
            APPROVE_EXECUTION_AND_PAYMENT,
            Some(Address::from_low_u64_be(0x5B))
        )]),
        FrameValidationError::VerifyTargetNotSender { frame_index: 0 }
    );
    // A deploy frame before the sender's VERIFY frame.
    assert_eq!(
        reject(vec![body_frame(FrameMode::Default), self_verify_frame()]),
        FrameValidationError::UnexpectedPrefixFrame { frame_index: 0 }
    );
    // A proof frame at a contract verifier, explicit or through a null target,
    // which stands for the sender.
    let mut contract = secp256k1_proof_frame(sender_addr(), &[0u8; 65]);
    contract.target = Some(Address::from_low_u64_be(0x7E));
    assert_eq!(
        reject(vec![contract.clone(), self_verify_frame()]),
        FrameValidationError::ProofFrameNotProtocolVerifier { frame_index: 0 }
    );
    contract.target = None;
    assert_eq!(
        reject(vec![contract, self_verify_frame()]),
        FrameValidationError::ProofFrameNotProtocolVerifier { frame_index: 0 }
    );
    // An expiry verifier frame with no VERIFY frame of the sender after it.
    assert_eq!(
        reject(vec![expiry_verifier_frame(), body_frame(FrameMode::Sender)]),
        FrameValidationError::UnexpectedPrefixFrame { frame_index: 1 }
    );
    // Nothing but proof frames.
    assert_eq!(
        reject(vec![secp256k1_proof_frame(sender_addr(), &[0u8; 65])]),
        FrameValidationError::MissingSenderVerify
    );
}

#[test]
fn no_verify_frame_follows_the_public_prefix() {
    // A paymaster's VERIFY frame, or an expiry verifier frame, after the sender's.
    for (late, name) in [
        (
            verify_frame(APPROVE_PAYMENT, Some(Address::from_low_u64_be(0x5B))),
            "a payment approval",
        ),
        (expiry_verifier_frame(), "an expiry verifier frame"),
    ] {
        let tx = base_frame_tx_with_frames(vec![
            self_verify_frame(),
            body_frame(FrameMode::Sender),
            late,
        ]);
        assert_eq!(
            tx.validation_prefix(),
            Err(FrameValidationError::VerifyFrameAfterPrefix { frame_index: 2 }),
            "{name}"
        );
    }
}

#[test]
fn the_public_prefix_budgets_count_every_prefix_frame() {
    // Proof, expiry and VERIFY frames share MAX_VERIFY_GAS and
    // MAX_VERIFY_STATE_GAS; the body's frames do not count.
    let proof = secp256k1_proof_frame(sender_addr(), &[0u8; 65]);
    let expiry = expiry_verifier_frame();
    let mut verify = self_verify_frame();
    verify.gas_limit = FRAME_TX_MAX_VERIFY_GAS - proof.gas_limit - expiry.gas_limit;
    verify.state_gas_limit = FRAME_TX_MAX_VERIFY_STATE_GAS;
    let at_caps =
        base_frame_tx_with_frames(vec![proof, expiry, verify, body_frame(FrameMode::Sender)]);
    assert!(at_caps.validation_prefix().is_ok());

    let mut over = at_caps.clone();
    over.frames[2].gas_limit += 1;
    assert_eq!(
        over.validation_prefix(),
        Err(FrameValidationError::VerifyGasBudgetExceeded {
            actual: FRAME_TX_MAX_VERIFY_GAS + 1,
            limit: FRAME_TX_MAX_VERIFY_GAS,
        })
    );
    let mut over = at_caps;
    over.frames[2].state_gas_limit += 1;
    assert_eq!(
        over.validation_prefix(),
        Err(FrameValidationError::VerifyStateBudgetExceeded {
            actual: FRAME_TX_MAX_VERIFY_STATE_GAS + 1,
            limit: FRAME_TX_MAX_VERIFY_STATE_GAS,
        })
    );
}

// ---------------------------------------------------------------------------
// Static constraints and gas accounting
// ---------------------------------------------------------------------------

/// A frame transaction that satisfies every static constraint, for tests that
/// then violate exactly one of them.
fn make_test_frame_tx() -> FrameTransaction {
    FrameTransaction {
        chain_id: 1,
        nonce_keys: vec![],
        nonce: 42,
        sender: Address::from_low_u64_be(0xABCD),
        frames: vec![
            Frame {
                mode: FrameMode::Verify as u8,
                flags: 0x03, // APPROVE_EXECUTION_AND_PAYMENT
                target: Some(Address::from_low_u64_be(0xABCD)),
                gas_limit: 100_000,
                state_gas_limit: 1_000_000,
                value: U256::zero(),
                data: Bytes::from_static(b"verify_data"),
            },
            Frame {
                mode: FrameMode::Sender as u8,
                flags: 0x00,
                target: Some(Address::from_low_u64_be(0x1234)),
                gas_limit: 200_000,
                state_gas_limit: 1_000_000,
                value: U256::zero(),
                data: Bytes::from_static(b"call_data"),
            },
        ],
        max_fee: U256::from(10_000_000_000_000_000u64),
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        blob_versioned_hashes: vec![],
        ..Default::default()
    }
}

#[test]
fn atomic_batch_flag_on_verify_frame_is_invalid() {
    let mut tx = make_test_frame_tx();
    tx.frames = vec![
        Frame {
            mode: FrameMode::Verify as u8,
            flags: 0x04 | 0x03, // atomic batch + scope bits
            target: None,
            gas_limit: 21_000,
            state_gas_limit: 1_000_000,
            value: U256::zero(),
            data: Bytes::new(),
        },
        Frame {
            mode: FrameMode::Sender as u8,
            flags: 0x00,
            target: Some(Address::from_low_u64_be(0xCAFE)),
            gas_limit: 21_000,
            state_gas_limit: 1_000_000,
            value: U256::zero(),
            data: Bytes::new(),
        },
    ];
    assert!(
        tx.validate_static_constraints()
            .unwrap_err()
            .contains("atomic batch flag on a VERIFY frame")
    );
}

#[test]
fn atomic_batch_followed_by_verify_frame_is_invalid() {
    // Batches never contain VERIFY frames, so the frame a batch member
    // batches with must be non-VERIFY too.
    let mut tx = make_test_frame_tx();
    tx.frames = vec![
        Frame {
            mode: FrameMode::Sender as u8,
            flags: 0x04, // atomic batch
            target: Some(Address::from_low_u64_be(0xB0B)),
            gas_limit: 21_000,
            state_gas_limit: 1_000_000,
            value: U256::zero(),
            data: Bytes::new(),
        },
        Frame {
            mode: FrameMode::Verify as u8,
            flags: 0x03,
            target: None,
            gas_limit: 21_000,
            state_gas_limit: 1_000_000,
            value: U256::zero(),
            data: Bytes::new(),
        },
    ];
    assert!(
        tx.validate_static_constraints()
            .unwrap_err()
            .contains("atomic batch flag followed by a VERIFY frame")
    );
}

#[test]
fn static_validation_rejects_approve_execution_with_third_party_target() {
    // Approval of execution is only allowed when the target is empty or tx.sender.
    let mut tx = make_test_frame_tx();
    tx.frames[0].target = Some(Address::from_low_u64_be(0xBEEF));
    assert!(
        tx.validate_static_constraints()
            .unwrap_err()
            .contains("APPROVE_EXECUTION requires an empty target or tx.sender"),
    );
    // An empty target resolves to tx.sender, so it is allowed.
    tx.frames[0].target = None;
    assert!(tx.validate_static_constraints().is_ok());
}

#[test]
fn static_validation_rejects_wrong_blob_hash_version() {
    let mut tx = make_test_frame_tx();
    tx.blob_versioned_hashes = vec![H256([0xABu8; 32])];
    assert!(
        tx.validate_static_constraints()
            .unwrap_err()
            .contains("wrong version byte"),
    );
    let mut hash = [0xABu8; 32];
    hash[0] = VERSIONED_HASH_VERSION_KZG;
    tx.blob_versioned_hashes = vec![H256(hash)];
    assert!(tx.validate_static_constraints().is_ok());
}

#[test]
fn static_validation_requires_empty_nonce_keys_and_a_nonce_below_max() {
    let with = |nonce_keys: Vec<u64>, nonce: u64| {
        let mut tx = make_test_frame_tx();
        tx.nonce_keys = nonce_keys.into_iter().map(U256::from).collect();
        tx.nonce = nonce;
        tx.validate_static_constraints()
    };
    assert!(with(vec![], 0).is_ok());
    assert!(with(vec![], u64::MAX - 1).is_ok());
    for (label, keys, nonce, reason) in [
        ("key 0", vec![0], 0, "nonce_keys must be empty"),
        ("a non-zero key", vec![7], 0, "nonce_keys must be empty"),
        ("the maximum nonce", vec![], u64::MAX, "nonce must be below"),
    ] {
        let err = with(keys, nonce).expect_err(label);
        assert!(err.contains(reason), "{label}: unexpected reason {err:?}");
    }
}

#[test]
fn data_cost_covers_frame_and_proof_data() {
    // 4 gas per zero byte, 16 per non-zero, over frame.data -- no RLP framing,
    // no scalar fields. A proof frame's claim is priced the same way, and its
    // proof by length alone.
    let mut tx = make_test_frame_tx();
    tx.frames[0].data = Bytes::from(vec![0u8; 3]); // 3 zero bytes -> 12
    tx.frames[1].data = Bytes::from(vec![0xAAu8; 2]); // 2 non-zero -> 32
    // The claim: its two non-zero length bytes (2 * 16 = 32), a key with one
    // non-zero byte (31 * 4 + 16 = 140) and a zero msg (32 * 4 = 128). The
    // signature hash commits only to the length of the proof, so its bytes are
    // priced as if all non-zero: 16 + 16, not 16 + 4.
    tx.frames.insert(
        0,
        secp256k1_proof_frame(Address::from_low_u64_be(1), &[0xAA, 0x00]),
    );
    assert_eq!(tx.data_cost(), 12 + 32 + 32 + 140 + 128 + 16 + 16);
}

#[test]
fn max_gas_takes_the_calldata_floor_when_it_exceeds_the_standard_limit() {
    // EIP-8141 `max_gas = max(standard_gas_limit, calldata_floor_gas)`. A
    // transaction whose data floor exceeds what it declared for execution
    // reserves the floor; it is valid, not rejected.
    let mut tx = make_test_frame_tx();
    tx.frames[0].data = Bytes::from(vec![0xAAu8; 64]);
    tx.frames[1].data = Bytes::new();
    tx.frames[0].gas_limit = 100;
    tx.frames[1].gas_limit = 100;
    // `standard_gas_limit` spans both dimensions, so the state budgets have to be
    // small too for the data floor to be the binding quantity.
    tx.frames[0].state_gas_limit = 0;
    tx.frames[1].state_gas_limit = 0;
    assert!(tx.calldata_floor_total() > tx.standard_gas_limit());
    assert_eq!(tx.max_gas(), tx.calldata_floor_total());
    assert!(tx.validate_static_constraints().is_ok());

    // With enough frame gas to outweigh the floor, `max_gas` is the standard limit.
    tx.frames[1].gas_limit = 100_000;
    assert!(tx.standard_gas_limit() > tx.calldata_floor_total());
    assert_eq!(tx.max_gas(), tx.standard_gas_limit());
    assert!(tx.validate_static_constraints().is_ok());
}

/// A proof over the canonical signature hash holds only for the transaction it
/// was made for: the hash commits to the nonce, so changing it must invalidate the
/// claim.
#[test]
fn proof_over_the_signature_hash_binds_the_nonce() {
    use k256::ecdsa::SigningKey;
    let signing_key = SigningKey::from_bytes(&[0x42; 32].into()).unwrap();
    let uncompressed = signing_key.verifying_key().to_encoded_point(false);
    let public_key_hash = ethrex_crypto::keccak::keccak_hash(&uncompressed.as_bytes()[1..]);
    let signer = Address::from_slice(&public_key_hash[12..]);

    let mut frame_tx = base_frame_tx_with_frames(vec![
        secp256k1_proof_frame(signer, &[0u8; 65]),
        self_verify_frame(),
    ]);
    frame_tx.nonce = 1;
    let (signature, recovery_id) = signing_key
        .sign_prehash_recoverable(frame_tx.compute_sig_hash().unwrap().as_bytes())
        .unwrap();
    let mut proof = vec![recovery_id.to_byte()];
    proof.extend_from_slice(&signature.to_bytes());
    frame_tx.frames[0] = secp256k1_proof_frame(signer, &proof);

    let validates = |tx: &FrameTransaction| {
        ethrex_levm::vm::validate_protocol_verifier_claims(tx, &ethrex_crypto::NativeCrypto)
            .expect("a secp256k1 claim is always verifiable")
    };
    assert!(
        validates(&frame_tx),
        "the claim holds for the signed transaction"
    );

    let mut other_nonce = frame_tx.clone();
    other_nonce.nonce += 1;
    assert!(
        !validates(&other_nonce),
        "the signature hash must commit to the nonce"
    );
}
