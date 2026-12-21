//! The public mempool: its limit on pending frame transactions per recovered
//! address (invariant `MPL-003`) and its two hashes of a frame transaction, the
//! transaction hash its pool and acceptance use and the payload hash peers use
//! (`MPL-004`–`MPL-010`): the broadcast queue and revalidation act on the variant
//! they saw, admission gates on the fork first, and a pooled frame transaction
//! travels in the network wrapper exactly when it carries blobs. It needs
//! `ethrex-blockchain`, so it runs only with the `mempool` feature.

use bytes::Bytes;
use ethrex_common::{
    Address, H256,
    types::{
        BYTES_PER_BLOB, BlobsBundle, FRAME_TX_MAX_PENDING_PER_SIGNER, FrameMode, FrameTransaction,
        P2PTransaction, Transaction, WrappedFrameTransaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_soundness_hegota::{
    Signers, approve_code, claim, frame, frame_tx,
    mempool::{
        Mempool, MempoolError, SignerDependency, StorageDependency, add_recovering, block_on,
        hegota_blockchain, pool, pool_reserved, pre_hegota_blockchain,
    },
    proof_frame, secp_key, secp_proof, sign,
};

const SPONSOR: Address = Address::repeat_byte(0x5B);
/// A sender whose code approves both scopes unconditionally.
const SENDER: Address = Address::repeat_byte(0x5E);
/// A contract verifier that holds a claim only for the proof `CONTRACT_PROOF`.
const CONTRACT_VERIFIER: Address = Address::repeat_byte(0x7C);
/// The one 32-byte proof `CONTRACT_VERIFIER` accepts.
const CONTRACT_PROOF: [u8; 32] = [0xC0; 32];

/// `CONTRACT_VERIFIER`'s code: the 32 bytes after a 66-byte claim must be
/// `CONTRACT_PROOF`, or it reverts.
fn contract_verifier_code() -> Bytes {
    let mut code = vec![0x60, 0x42, 0x35, 0x7F]; // PUSH1 66 CALLDATALOAD PUSH32
    code.extend_from_slice(&CONTRACT_PROOF);
    code.extend_from_slice(&[
        0x14, // EQ
        0x60, 0x2C, 0x57, // PUSH1 44 JUMPI
        0x60, 0x00, 0x80, 0xFD, // PUSH1 0 DUP1 REVERT
        0x5B, 0x00, // JUMPDEST STOP
    ]);
    Bytes::from(code)
}

/// The frame transaction of `SENDER` behind a proof frame at `CONTRACT_VERIFIER`
/// carrying `CONTRACT_PROOF`, which the public mempool admits, and a variant of it
/// whose proof of the same length the verifier rejects: one transaction hash, two
/// payload hashes.
fn contract_verifier_variants() -> (Transaction, Transaction) {
    let valid = frame_tx(
        SENDER,
        vec![
            proof_frame(
                CONTRACT_VERIFIER,
                &claim(&[0x11; 32], &[0u8; 32]),
                &CONTRACT_PROOF,
                30_000,
            ),
            frame(FrameMode::Verify, 3, None, Bytes::new(), 50_000, 0),
        ],
    );
    let mut invalid = valid.clone();
    invalid
        .replace_proof(0, &[0xBA; 32])
        .expect("a proof frame with a claim");
    let (valid, invalid) = (
        Transaction::FrameTransaction(valid),
        Transaction::FrameTransaction(invalid),
    );
    assert_eq!(valid.hash(&NativeCrypto), invalid.hash(&NativeCrypto));
    (valid, invalid)
}

/// A frame transaction of `SENDER` behind a secp256k1 proof frame of its signature
/// hash, signed, which the public mempool admits, and a variant of it whose proof of
/// the same length does not hold: one transaction hash, two payload hashes.
fn variants() -> (Transaction, Transaction) {
    let (secret, signer) = secp_key(0x42);
    let mut valid = frame_tx(
        SENDER,
        vec![
            secp_proof(signer),
            frame(FrameMode::Verify, 3, None, Bytes::new(), 50_000, 0),
        ],
    );
    sign(
        &mut valid,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    let mut invalid = valid.clone();
    invalid
        .replace_proof(0, &[0xAB; 65])
        .expect("a proof frame with a claim");
    let (valid, invalid) = (
        Transaction::FrameTransaction(valid),
        Transaction::FrameTransaction(invalid),
    );
    assert_eq!(valid.hash(&NativeCrypto), invalid.hash(&NativeCrypto));
    assert_ne!(
        valid.payload_hash(&NativeCrypto),
        invalid.payload_hash(&NativeCrypto)
    );
    (valid, invalid)
}

#[test]
fn recovery_dependencies_share_one_address_limit() {
    let signer = Address::repeat_byte(0x51);
    let mempool = Mempool::new(10_000);
    let mut pooled = Vec::new();
    for seed in 0..FRAME_TX_MAX_PENDING_PER_SIGNER as u64 {
        pooled.push(add_recovering(&mempool, seed, signer, SPONSOR).expect("within the limit"));
    }
    assert_eq!(
        mempool.signer_pending_txs(signer).expect("readable"),
        FRAME_TX_MAX_PENDING_PER_SIGNER
    );
    let over = add_recovering(&mempool, 1_000, signer, SPONSOR);
    assert!(
        matches!(over, Err(MempoolError::FrameTxSignerDependencyLimit)),
        "MPL-003 one address took more than {FRAME_TX_MAX_PENDING_PER_SIGNER} dependents: {over:?}"
    );
    add_recovering(&mempool, 2_000, Address::repeat_byte(0x52), SPONSOR)
        .expect("another address has a limit of its own");
    mempool.remove_transaction(&pooled[0]).expect("removal");
    add_recovering(&mempool, 1_001, signer, SPONSOR).expect("the freed place");
    assert_eq!(
        mempool.signer_pending_txs(signer).expect("readable"),
        FRAME_TX_MAX_PENDING_PER_SIGNER
    );
}

#[test]
fn the_pool_and_its_payload_index_hold_the_same_transactions() {
    let mempool = Mempool::new(10_000);
    let (valid, other) = variants();
    let tx_hash = valid.hash(&NativeCrypto);
    let (valid_payload, other_payload) = (
        valid.payload_hash(&NativeCrypto),
        other.payload_hash(&NativeCrypto),
    );
    pool(&mempool, &valid).expect("pooled");
    assert!(mempool.contains_tx(tx_hash).expect("readable"));
    assert!(
        mempool.contains_p2p_tx(valid_payload).expect("readable"),
        "MPL-004 a pooled transaction is missing from the payload index"
    );
    assert!(!mempool.contains_p2p_tx(other_payload).expect("readable"));
    assert!(!mempool.contains_p2p_tx(tx_hash).expect("readable"));

    // The other variant shares the transaction hash: the pool keeps the first and
    // the payload index does not gain the second.
    pool(&mempool, &other).expect("a duplicate is dropped");
    assert_eq!(
        mempool.get_transaction_by_hash(tx_hash).expect("readable"),
        Some(valid)
    );
    assert!(
        !mempool.contains_p2p_tx(other_payload).expect("readable"),
        "MPL-004 a dropped duplicate entered the payload index"
    );

    mempool.remove_transaction(&tx_hash).expect("removal");
    assert!(!mempool.contains_tx(tx_hash).expect("readable"));
    assert!(
        !mempool.contains_p2p_tx(valid_payload).expect("readable"),
        "MPL-004 the payload index kept a removed transaction"
    );
}

#[test]
fn acceptance_drops_a_same_hash_variant_only_after_static_validation() {
    block_on(async {
        let blockchain = hegota_blockchain(&[
            (SENDER, approve_code(3)),
            (CONTRACT_VERIFIER, contract_verifier_code()),
        ])
        .await;
        let mempool = &blockchain.mempool;

        // A contract verifier's claim, checked by the validation prefix simulation:
        // the variant it rejects does not block the one it accepts.
        let (accepted, rejected) = contract_verifier_variants();
        let first = blockchain.add_transaction_to_pool(rejected.clone()).await;
        assert!(
            matches!(first, Err(MempoolError::FrameTxValidationFailed(_))),
            "MPL-005 the contract verifier's rejected variant was not rejected: {first:?}"
        );
        let admitted = blockchain.add_transaction_to_pool(accepted.clone()).await;
        assert_eq!(
            admitted.as_ref().ok(),
            Some(&accepted.hash(&NativeCrypto)),
            "MPL-005 the contract verifier's accepted variant was refused: {admitted:?}"
        );
        mempool
            .remove_transaction(&accepted.hash(&NativeCrypto))
            .expect("removal");

        let (valid, invalid) = variants();
        let tx_hash = valid.hash(&NativeCrypto);

        // The variant whose proof does not hold, alone, is rejected for it.
        let first = blockchain.add_transaction_to_pool(invalid.clone()).await;
        assert!(
            matches!(first, Err(MempoolError::InvalidFrameProof)),
            "MPL-005 the invalid variant was not rejected for its proof: {first:?}"
        );
        // Rejecting it neither blocks nor poisons the valid variant.
        let admitted = blockchain.add_transaction_to_pool(valid.clone()).await;
        assert_eq!(
            admitted.as_ref().ok(),
            Some(&tx_hash),
            "MPL-005 the valid variant was refused: {admitted:?}"
        );
        // With it pooled and validated, the other variant is dropped as its
        // duplicate before its proof is verified, and replaces nothing.
        let again = blockchain.add_transaction_to_pool(invalid.clone()).await;
        assert_eq!(
            again.as_ref().ok(),
            Some(&tx_hash),
            "MPL-005 a same-hash variant of a validated transaction was validated: {again:?}"
        );
        assert_eq!(
            mempool.get_transaction_by_hash(tx_hash).expect("readable"),
            Some(valid.clone())
        );
        assert!(
            !mempool
                .contains_p2p_tx(invalid.payload_hash(&NativeCrypto))
                .expect("readable")
        );

        // A variant with its proof frame already elided shares the transaction
        // hash but fails the static constraints, which come first.
        let Transaction::FrameTransaction(frame_tx) = &valid else {
            unreachable!("a frame transaction")
        };
        let mut stripped = frame_tx.clone();
        stripped.frames[0] = frame_tx.frames[0].elide().expect("a well-formed claim");
        let stripped = Transaction::FrameTransaction(stripped);
        assert_eq!(stripped.hash(&NativeCrypto), tx_hash);
        let result = blockchain.add_transaction_to_pool(stripped).await;
        assert!(
            matches!(result, Err(MempoolError::InvalidFrameTransaction(_))),
            "MPL-005 a statically invalid variant was dropped as a duplicate: {result:?}"
        );
        assert_eq!(
            mempool.get_transaction_by_hash(tx_hash).expect("readable"),
            Some(valid)
        );
    });
}

#[test]
fn peers_are_served_by_payload_hash_never_by_a_shared_transaction_hash() {
    let mempool = Mempool::new(10_000);
    let (valid, other) = variants();
    let tx_hash = valid.hash(&NativeCrypto);
    let (valid_payload, other_payload) = (
        valid.payload_hash(&NativeCrypto),
        other.payload_hash(&NativeCrypto),
    );
    pool(&mempool, &valid).expect("pooled");

    let served = mempool
        .get_p2p_transaction_by_hash(valid_payload)
        .expect("readable");
    assert_eq!(
        served.map(|tx| tx.payload_hash()),
        Some(valid_payload),
        "MPL-006 the pooled variant was not served for its payload hash"
    );
    for (hash, what) in [
        (other_payload, "another variant's payload hash"),
        (tx_hash, "the transaction hash"),
    ] {
        assert!(
            mempool
                .get_p2p_transaction_by_hash(hash)
                .expect("readable")
                .is_none(),
            "MPL-006 the pooled variant was served for {what}"
        );
    }
    // An announcement of the other variant is requested; one of the pooled is not.
    let announcer = H256::from_low_u64_be(7);
    let requested = mempool
        .reserve_unknown_hashes(
            &[valid_payload, other_payload],
            &[6, 6],
            &[200, 200],
            announcer,
        )
        .expect("reserved");
    assert_eq!(
        requested,
        vec![other_payload],
        "MPL-006 an announcement was checked against the transaction hash"
    );
    assert_eq!(
        mempool
            .settled_txs(&[valid_payload, other_payload, tx_hash])
            .expect("readable"),
        vec![valid_payload]
    );
}

#[test]
fn a_broadcast_acknowledgement_takes_off_only_the_variant_it_sent() {
    let mempool = Mempool::new(10_000);
    let (sent_variant, admitted) = variants();
    let tx_hash = sent_variant.hash(&NativeCrypto);
    let queued = |mempool: &Mempool| -> Vec<H256> {
        mempool
            .get_txs_for_broadcast()
            .expect("readable")
            .iter()
            .map(|tx| tx.payload_hash())
            .collect()
    };
    pool(&mempool, &sent_variant).expect("pooled");

    // A broadcast pass snapshots the pooled variant. While it sends, that variant
    // leaves the pool and the other, with the same transaction hash, is admitted.
    let sent: Vec<(H256, H256)> = mempool
        .get_txs_for_broadcast()
        .expect("readable")
        .iter()
        .map(|tx| (tx.transaction().hash(&NativeCrypto), tx.payload_hash()))
        .collect();
    assert_eq!(sent, [(tx_hash, sent_variant.payload_hash(&NativeCrypto))]);
    mempool.remove_transaction(&tx_hash).expect("removal");
    pool(&mempool, &admitted).expect("pooled");

    mempool.remove_broadcasted_txs(&sent).expect("acknowledged");
    assert_eq!(
        queued(&mempool),
        [admitted.payload_hash(&NativeCrypto)],
        "MPL-007 acknowledging a sent variant took another off the broadcast queue"
    );
    mempool
        .remove_broadcasted_txs(&[(tx_hash, admitted.payload_hash(&NativeCrypto))])
        .expect("acknowledged");
    assert!(queued(&mempool).is_empty());
}

#[test]
fn revalidation_updates_and_evicts_only_the_variant_it_evaluated() {
    let mempool = Mempool::new(10_000);
    let (evaluated, pooled_now) = variants();
    let tx_hash = pooled_now.hash(&NativeCrypto);
    let (stale, current) = (
        evaluated.payload_hash(&NativeCrypto),
        pooled_now.payload_hash(&NativeCrypto),
    );
    let (old_signer, new_signer) = (Address::repeat_byte(0x01), Address::repeat_byte(0x02));
    let slot = StorageDependency {
        address: SENDER,
        slot: H256::repeat_byte(0x51),
    };
    // A revalidation pass evaluated one variant; the other, with dependencies of its
    // own, has taken its transaction hash since.
    pool_reserved(&mempool, &pooled_now, SPONSOR, &[old_signer]).expect("pooled");

    assert!(
        mempool
            .update_frame_tx_dependencies(
                &tx_hash,
                stale,
                vec![SignerDependency { signer: new_signer }],
                vec![slot],
            )
            .expect("updated")
    );
    assert_eq!(
        mempool
            .frame_tx_signer_dependencies(&tx_hash)
            .expect("readable"),
        Some(vec![SignerDependency { signer: old_signer }]),
        "MPL-008 a stale evaluation moved another variant's dependencies"
    );
    assert!(
        !mempool.remove_variant(&tx_hash, stale).expect("readable"),
        "MPL-008 a stale evaluation evicted another variant"
    );
    assert_eq!(
        mempool.get_transaction_by_hash(tx_hash).expect("readable"),
        Some(pooled_now)
    );

    // Evaluated for the pooled variant, both apply.
    mempool
        .update_frame_tx_dependencies(
            &tx_hash,
            current,
            vec![SignerDependency { signer: new_signer }],
            vec![slot],
        )
        .expect("updated");
    assert_eq!(
        mempool
            .frame_tx_storage_dependencies(&tx_hash)
            .expect("readable"),
        Some(vec![slot])
    );
    assert!(mempool.remove_variant(&tx_hash, current).expect("removed"));
    assert!(!mempool.contains_tx(tx_hash).expect("readable"));
}

#[test]
fn before_hegota_a_frame_transaction_is_rejected_for_the_fork_first() {
    block_on(async {
        let blockchain = pre_hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        let (valid, _) = variants();
        let Transaction::FrameTransaction(frame_tx) = &valid else {
            unreachable!("a frame transaction")
        };
        // One that fails the static constraints, and one whose proof frame has no
        // well-formed claim, so it has no transaction hash.
        let mut statically_invalid = frame_tx.clone();
        statically_invalid.nonce = u64::MAX;
        let mut without_a_hash = frame_tx.clone();
        without_a_hash.frames[0].data = Bytes::from(vec![32u8, 32]);
        for (tx, what) in [
            (valid.clone(), "a valid one"),
            (
                Transaction::FrameTransaction(statically_invalid),
                "one failing the static constraints",
            ),
            (
                Transaction::FrameTransaction(without_a_hash),
                "one without a transaction hash",
            ),
        ] {
            let result = blockchain.add_transaction_to_pool(tx).await;
            assert!(
                matches!(result, Err(MempoolError::FrameTxPreFork)),
                "MPL-009 {what} was not rejected for the fork before Hegota: {result:?}"
            );
        }
        assert_eq!(blockchain.mempool.status().expect("readable"), 0);
    });
}

#[test]
fn a_pooled_frame_transaction_is_wrapped_exactly_when_it_carries_blobs() {
    let (valid, _) = variants();
    let Transaction::FrameTransaction(blobless) = valid else {
        unreachable!("a frame transaction")
    };
    let mut blob_hash = [0x11; 32];
    blob_hash[0] = 0x01;
    let with_blobs = FrameTransaction {
        blob_versioned_hashes: vec![H256(blob_hash)],
        ..blobless.clone()
    };
    let bundle = BlobsBundle {
        blobs: vec![[0; BYTES_PER_BLOB]],
        commitments: vec![[0; 48]],
        proofs: vec![[0; 48]],
        version: 0,
    };
    let decodes = |tx: &P2PTransaction| P2PTransaction::decode(&tx.encode_to_vec()).is_ok();

    assert!(
        !decodes(&P2PTransaction::FrameTransaction(with_blobs.clone())),
        "MPL-010 a pooled frame transaction with blobs decoded without its network wrapper"
    );
    assert!(
        !decodes(&P2PTransaction::FrameTransactionWithBlobs(
            WrappedFrameTransaction {
                tx: blobless.clone(),
                wrapper_version: None,
                blobs_bundle: bundle.clone(),
            }
        )),
        "MPL-010 a pooled frame transaction without blobs decoded in the network wrapper"
    );
    assert!(decodes(&P2PTransaction::FrameTransaction(blobless)));
    assert!(decodes(
        &P2PTransaction::with_blobs_bundle(
            Transaction::FrameTransaction(with_blobs.clone()),
            bundle
        )
        .expect("a blob-carrying frame transaction wraps")
    ));
    // A block body holds the bare transaction, blobs and all.
    let in_block = Transaction::FrameTransaction(with_blobs);
    assert_eq!(
        Transaction::decode(&in_block.encode_to_vec()).expect("a block body transaction"),
        in_block
    );
}
