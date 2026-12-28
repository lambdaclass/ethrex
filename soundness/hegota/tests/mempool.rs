//! The public mempool's two hashes of a frame transaction, the transaction hash its
//! pool and acceptance use and the payload hash peers use (invariants
//! `MPL-004`–`MPL-010`): the broadcast queue and revalidation act on the variant
//! they saw, admission gates on the fork first, and a pooled frame transaction
//! travels in the network wrapper exactly when it carries blobs. Admission checks
//! the sender's nonce and balance (`MPL-016`), and a rejection is grounds to
//! disconnect the peer that sent the transaction exactly when it proves the payload
//! invalid (`MPL-017`, `MPL-018`): a malformed one in a `Transactions` message
//! included (`MPL-019`), the payload is checked before a policy can refuse it on the
//! regular path (`MPL-025`) and a sidecar before one can on the blob path
//! (`MPL-020`), and a failed proof stands against a variant pooled meanwhile
//! (`MPL-021`). On each new head a transaction whose budget no longer fits the head's
//! gas limit is evicted (`MPL-022`), and pool pressure evicts a frame transaction of
//! the subpool under pressure (`MPL-023`) paying the lowest tip at the head's base
//! fees (`MPL-024`).
//!
//! Peers also serve block bodies. One with a transaction that does not decode proves
//! the block that commits to it invalid (`BDY-001`), and a peer cannot make a valid
//! block's body do so, neither by wrapping a legacy transaction in a byte string
//! (`BDY-002`) nor by putting the trie value of a frame transaction in its place
//! (`BDY-003`).
//!
//! It needs `ethrex-blockchain` and `ethrex-p2p`, so it runs only with the `mempool`
//! feature.

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::{DEFAULT_OMMERS_HASH, EMPTY_WITHDRAWALS_HASH},
    types::{
        APPROVE_EXECUTION, APPROVE_PAYMENT, BYTES_PER_BLOB, BlobsBundle, Block, BlockBody,
        BlockHeader, FIELD_ELEMENTS_PER_BLOB, FRAME_TX_EXPIRY_VERIFIER, FrameMode,
        FrameTransaction, LegacyTransaction, MempoolTransaction, P2PTransaction, Transaction,
        WrappedFrameTransaction, compute_transactions_root, kzg_commitment_to_versioned_hash,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode, structs::Encoder};
use ethrex_soundness_hegota::{
    CHAIN_ID, RICH, Signers, approve_code, frame, frame_tx,
    mempool::{
        Mempool, MempoolError, StorageDependency, block_on, hegota_blockchain, pool, pool_reading,
        pre_hegota_blockchain,
    },
    secp_key, secp_proof, self_verify, sign,
};
use ethrex_trie::Trie;

/// A sender whose code approves both scopes unconditionally.
const SENDER: Address = Address::repeat_byte(0x5E);

/// A frame transaction of `SENDER` behind a secp256k1 proof frame of its signature
/// hash, signed, which the public mempool admits, and a variant of it whose proof of
/// the same length does not hold: one transaction hash, two payload hashes.
fn variants() -> (Transaction, Transaction) {
    let (secret, signer) = secp_key(0x42);
    let mut valid = frame_tx(
        SENDER,
        vec![
            secp_proof(signer),
            frame(FrameMode::Verify, 3, SENDER, Bytes::new(), 50_000, 0),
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
        let blockchain = hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        let mempool = &blockchain.mempool;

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

        // A transaction without tree hashes, its max_fee 2**128, fails the static
        // constraints, which come before the hash it would be pooled under: it is
        // rejected for them, with the valid variant pooled, never for its hash.
        let Transaction::FrameTransaction(frame_tx) = &valid else {
            unreachable!("a frame transaction")
        };
        let mut unhashable = frame_tx.clone();
        unhashable.max_fee = U256::from(u128::MAX) + 1;
        let static_error = unhashable
            .validate_static_constraints()
            .expect_err("a fee field of 2**128 fails the static constraints");
        let result = blockchain
            .add_transaction_to_pool(Transaction::FrameTransaction(unhashable))
            .await;
        assert!(
            matches!(&result, Err(MempoolError::InvalidFrameTransaction(reason))
                if *reason == static_error),
            "MPL-005 a transaction without tree hashes was not rejected for its static constraints: {result:?}"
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
        served.map(|tx| tx.try_payload_hash().expect("tree hashes")),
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
    let slot = |byte| StorageDependency {
        address: SENDER,
        slot: H256::repeat_byte(byte),
    };
    // A revalidation pass evaluated one variant; the other, with dependencies of its
    // own, has taken its transaction hash since.
    pool_reading(&mempool, &pooled_now, vec![slot(0x51)]).expect("pooled");

    mempool
        .update_frame_tx_dependencies(&tx_hash, stale, vec![slot(0x52)])
        .expect("updated");
    assert_eq!(
        mempool
            .frame_tx_storage_dependencies(&tx_hash)
            .expect("readable"),
        Some(vec![slot(0x51)]),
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
        .update_frame_tx_dependencies(&tx_hash, current, vec![slot(0x52)])
        .expect("updated");
    assert_eq!(
        mempool
            .frame_tx_storage_dependencies(&tx_hash)
            .expect("readable"),
        Some(vec![slot(0x52)])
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

/// A frame transaction of `sender` behind a secp256k1 proof frame of its signature
/// hash, shaped by `shape` and then signed.
fn signed(sender: Address, shape: impl Fn(&mut FrameTransaction)) -> Transaction {
    let (secret, signer) = secp_key(0x42);
    let mut tx = frame_tx(
        sender,
        vec![
            secp_proof(signer),
            frame(FrameMode::Verify, 3, sender, Bytes::new(), 50_000, 0),
        ],
    );
    shape(&mut tx);
    sign(
        &mut tx,
        &Signers {
            secp: vec![secret],
            lean: vec![],
        },
    );
    Transaction::FrameTransaction(tx)
}

/// The balance of every account of [`hegota_blockchain`].
fn harness_balance() -> U256 {
    U256::from(RICH) * U256::from(1_000u64)
}

#[test]
fn admission_needs_the_senders_nonce_and_a_balance_covering_max_fee() {
    block_on(async {
        let blockchain = hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        let ahead = blockchain
            .add_transaction_to_pool(signed(SENDER, |tx| tx.nonce = 1))
            .await;
        assert!(
            matches!(
                ahead,
                Err(MempoolError::FrameTxNonceNotCurrent {
                    expected: 0,
                    actual: 1
                })
            ),
            "MPL-016 a nonce ahead of the sender's was not refused for it: {ahead:?}"
        );
        let short = blockchain
            .add_transaction_to_pool(signed(SENDER, |tx| tx.max_fee = harness_balance() + 1))
            .await;
        assert!(
            matches!(short, Err(MempoolError::NotEnoughBalance)),
            "MPL-016 a max_fee past the sender's balance was not refused for it: {short:?}"
        );
        assert_eq!(blockchain.mempool.status().expect("readable"), 0);
        blockchain
            .add_transaction_to_pool(signed(SENDER, |tx| tx.max_fee = harness_balance()))
            .await
            .expect("MPL-016 a sender whose balance is exactly max_fee was refused");
    });
}

#[test]
fn a_provably_invalid_frame_transaction_payload_is_grounds_to_disconnect() {
    block_on(async {
        let blockchain = hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        let (valid, invalid) = variants();
        let Transaction::FrameTransaction(valid) = valid else {
            unreachable!("a frame transaction")
        };
        let mut flagged = valid.clone();
        flagged.frames[0].flags |= 0x40;
        let mut unhashable = valid.clone();
        unhashable.max_priority_fee_per_gas = U256::from(u128::MAX) + 1;
        let cases = [
            ("a proof that does not hold", invalid),
            (
                "a static constraint",
                Transaction::FrameTransaction(flagged),
            ),
            (
                "a fee field without a tree hash",
                Transaction::FrameTransaction(unhashable),
            ),
            (
                "another network's chain ID",
                signed(SENDER, |tx| tx.chain_id = U256::from(CHAIN_ID + 1)),
            ),
        ];
        for (case, tx) in cases {
            let error = blockchain
                .add_transaction_to_pool(tx)
                .await
                .expect_err("rejected");
            assert!(
                error.proves_frame_tx_invalid(),
                "MPL-017 {case} is no grounds to disconnect: {error:?}"
            );
        }
        assert_eq!(blockchain.mempool.status().expect("readable"), 0);
    });
}

#[test]
fn a_policy_state_or_fork_rejection_is_no_grounds_to_disconnect() {
    /// A sender whose code approves nothing.
    const SILENT: Address = Address::repeat_byte(0x5F);
    block_on(async {
        let blockchain = hegota_blockchain(&[
            (SENDER, approve_code(3)),
            (SILENT, Bytes::from_static(&[0x00])),
        ])
        .await;
        let sponsored = signed(SENDER, |tx| {
            tx.frames[1].flags = APPROVE_EXECUTION;
            tx.frames.push(frame(
                FrameMode::Verify,
                APPROVE_PAYMENT,
                Address::repeat_byte(0x5B),
                Bytes::new(),
                20_000,
                0,
            ));
        });
        let cases = [
            ("a sponsor's payment", sponsored),
            (
                "a nonce ahead of the sender's",
                signed(SENDER, |tx| tx.nonce = 1),
            ),
            (
                "a balance short of max_fee",
                signed(SENDER, |tx| tx.max_fee = harness_balance() + 1),
            ),
            ("a sender that does not approve", signed(SILENT, |_| {})),
        ];
        for (case, tx) in cases {
            let error = blockchain
                .add_transaction_to_pool(tx)
                .await
                .expect_err("rejected");
            assert!(
                !error.proves_frame_tx_invalid(),
                "MPL-018 {case} was taken for an invalid payload: {error:?}"
            );
        }
        let before_the_fork = pre_hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        let error = before_the_fork
            .add_transaction_to_pool(signed(SENDER, |_| {}))
            .await
            .expect_err("rejected");
        assert!(
            matches!(error, MempoolError::FrameTxPreFork) && !error.proves_frame_tx_invalid(),
            "MPL-018 a fork the node has not reached was taken for an invalid payload: {error:?}"
        );
    });
}

#[test]
fn a_transactions_message_with_a_malformed_frame_transaction_is_malformed() {
    use ethrex_soundness_hegota::mempool::{RLPxMessage, Transactions, snappy_compress};
    let (valid, _) = variants();
    let valid = valid.encode_to_vec();
    // A type-6 element whose payload is a list holding one empty string.
    let malformed = vec![0x83, 0x06, 0xC1, 0x80];
    let message = |elements: &[&Vec<u8>]| {
        let mut list = Vec::new();
        elements
            .iter()
            .fold(Encoder::new(&mut list), |encoder, element| {
                encoder.encode_raw(element)
            })
            .finish();
        snappy_compress(list).expect("a compressed message")
    };
    assert!(Transactions::decode(&message(&[&valid])).is_ok());
    for (position, elements) in [
        ("first", [&malformed, &valid]),
        ("later", [&valid, &malformed]),
    ] {
        let decoded = Transactions::decode(&message(&elements));
        assert!(
            decoded.is_err(),
            "MPL-019 a Transactions message with a malformed {position} frame transaction decoded: {decoded:?}"
        );
    }
}

/// The value the transactions trie holds for `tx`, which decodes.
fn trie_value(tx: &Transaction) -> Vec<u8> {
    let mut value = Vec::new();
    tx.encode_trie_value_into(&mut value).expect("a trie value");
    value
}

/// The header of a block after Shanghai whose transactions trie holds `values`, and which has
/// nothing else in its body.
fn header_of(values: Vec<Vec<u8>>) -> BlockHeader {
    let leaves = values.into_iter().enumerate();
    BlockHeader {
        transactions_root: Trie::compute_hash_from_unsorted_iter(
            leaves.map(|(index, value)| (index.encode_to_vec(), value)),
            &NativeCrypto,
        ),
        ommers_hash: *DEFAULT_OMMERS_HASH,
        withdrawals_root: Some(*EMPTY_WITHDRAWALS_HASH),
        ..Default::default()
    }
}

#[test]
fn an_undecodable_body_proves_the_block_that_commits_to_it_invalid() {
    use ethrex_soundness_hegota::mempool::{BlockBodies, DecodedBlockBody, RLPxMessage};

    let (valid, _) = variants();
    let two_to_the_128 = U256::from(u128::MAX) + 1;
    let mut cut_short = secp_proof(secp_key(0x42).1);
    cut_short.data = cut_short.data.slice(..5);
    let undecodable = [
        ("a claim cut short", frame_tx(SENDER, vec![cut_short])),
        ("a budget of 2**128", {
            let mut tx = frame_tx(SENDER, vec![]);
            tx.max_fee = two_to_the_128;
            tx
        }),
        ("a priority fee of 2**128", {
            let mut tx = frame_tx(SENDER, vec![]);
            tx.max_priority_fee_per_gas = two_to_the_128;
            tx
        }),
    ];
    let other_header = header_of(vec![trie_value(&valid)]);
    for (what, tx) in undecodable {
        let tx = Transaction::FrameTransaction(tx);
        // One without a tree hash is committed to as it is encoded.
        let header = header_of(vec![trie_value(&valid), tx.encode_canonical_to_vec()]);
        let body = BlockBody {
            transactions: vec![valid.clone(), tx],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let mut message = Vec::new();
        BlockBodies::new(1, vec![body])
            .encode(&mut message)
            .expect("encodable");
        let decoded = BlockBodies::decode(&message).map(|message| message.block_bodies);
        let Ok([DecodedBlockBody::UndecodableTransactions(body)]) = decoded.as_deref() else {
            panic!("BDY-001 a body with {what} is not kept as undecodable: {decoded:?}");
        };
        assert_eq!(
            body.committing_header(&[other_header.clone(), header.clone()]),
            Some(&header),
            "BDY-001 a body with {what} does not match the header that commits to it"
        );
        assert_eq!(
            body.committing_header(std::slice::from_ref(&other_header)),
            None,
            "BDY-001 a body with {what} matches a header that does not commit to it"
        );
    }
}

#[test]
fn a_peer_cannot_make_a_valid_blocks_body_prove_it_invalid() {
    use ethrex_soundness_hegota::mempool::{
        BlockBodies, DecodedBlockBody, RLPxMessage, snappy_compress,
    };

    let legacy = Transaction::LegacyTransaction(LegacyTransaction::default());
    let canonical = legacy.encode_canonical_to_vec();
    // The transactions trie holds a legacy transaction whole and the payload of a byte
    // string, so the wrapped transaction has the root of the unwrapped one.
    let mut wrapped = Vec::new();
    Bytes::from(canonical).encode(&mut wrapped);
    let list = |items: &[Vec<u8>]| {
        let mut encoded = Vec::new();
        Encoder::new(&mut encoded)
            .encode_raw(&items.concat())
            .finish();
        encoded
    };
    let empty_list = || list(&[]);
    for item in [legacy.encode_to_vec(), wrapped] {
        let is_wrapped = item != legacy.encode_to_vec();
        let body = list(&[list(&[item]), empty_list(), empty_list()]);
        let message = list(&[1u64.encode_to_vec(), list(&[body])]);
        let decoded = BlockBodies::decode(&snappy_compress(message).expect("compressible"))
            .map(|message| message.block_bodies);
        if is_wrapped {
            assert!(
                decoded.is_err(),
                "BDY-002 a valid transaction wrapped in a byte string decoded: {decoded:?}"
            );
        } else {
            assert!(matches!(
                decoded.as_deref(),
                Ok([DecodedBlockBody::Valid(_)])
            ));
        }
    }
}

#[test]
fn a_peer_cannot_pass_a_trie_value_off_as_a_frame_transaction() {
    use ethrex_soundness_hegota::mempool::{
        BlockBodies, DecodedBlockBody, RLPxMessage, snappy_compress,
    };

    let (valid, _) = variants();
    let value = trie_value(&valid);
    let header = header_of(vec![value.clone()]);
    assert_eq!(
        compute_transactions_root(std::slice::from_ref(&valid), &NativeCrypto),
        Ok(header.transactions_root),
        "the header is of a valid block"
    );
    let list = |items: &[Vec<u8>]| {
        let mut encoded = Vec::new();
        Encoder::new(&mut encoded)
            .encode_raw(&items.concat())
            .finish();
        encoded
    };
    for (item, is_valid) in [(valid.encode_canonical_to_vec(), true), (value, false)] {
        let mut encoded = Vec::new();
        Bytes::from(item).encode(&mut encoded);
        let body = list(&[list(&[encoded]), list(&[]), list(&[])]);
        let message = list(&[1u64.encode_to_vec(), list(&[body])]);
        let decoded = BlockBodies::decode(&snappy_compress(message).expect("compressible"))
            .map(|message| message.block_bodies);
        match decoded.as_deref() {
            Ok([DecodedBlockBody::Valid(_)]) => assert!(is_valid, "a trie value decoded"),
            Ok([DecodedBlockBody::UndecodableTransactions(body)]) => {
                assert!(!is_valid, "the valid body does not decode: {body:?}");
                assert_eq!(
                    body.committing_header(std::slice::from_ref(&header)),
                    None,
                    "BDY-003 the trie value of a frame transaction proves a valid block invalid"
                );
            }
            decoded => assert!(!is_valid && decoded.is_err(), "{decoded:?}"),
        }
    }
}

/// A blob whose field elements all stay below the BLS modulus.
fn blob() -> [u8; BYTES_PER_BLOB] {
    let mut blob = [0u8; BYTES_PER_BLOB];
    for i in 0..FIELD_ELEMENTS_PER_BLOB {
        blob[i * 32 + 31] = u8::try_from(i % 251).expect("below 256");
    }
    blob
}

#[test]
fn a_blob_frame_transaction_is_refused_for_an_invalid_sidecar_before_any_policy() {
    block_on(async {
        let blockchain = hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        let bundle = BlobsBundle::create_from_blobs(&vec![blob()], Some(1)).expect("a sidecar");
        // A split approval, outside the public mempool's structural rules.
        let tx = signed(SENDER, |tx| {
            tx.blob_versioned_hashes =
                vec![kzg_commitment_to_versioned_hash(&bundle.commitments[0])];
            tx.frames[1].flags = APPROVE_EXECUTION;
        });
        let mut swapped = bundle.clone();
        swapped.proofs.swap(0, 1);
        let result = blockchain
            .add_blob_transaction_to_pool(tx.clone(), swapped)
            .await;
        assert!(
            matches!(result, Err(MempoolError::BlobsBundleError(_))),
            "MPL-020 an invalid sidecar was refused for the prefix's policy instead: {result:?}"
        );
        let error = blockchain
            .add_blob_transaction_to_pool(tx, bundle)
            .await
            .expect_err("outside the public prefix");
        assert!(
            matches!(error, MempoolError::FrameTxInvalidPrefixStructure(_))
                && !error.proves_frame_tx_invalid(),
            "MPL-020 a valid sidecar outside the public prefix: {error:?}"
        );
    });
}

#[test]
fn a_failed_proof_stands_against_a_variant_pooled_while_validating() {
    block_on(async {
        let blockchain = hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        let (valid, _) = variants();
        let hash = valid.hash(&NativeCrypto);
        pool(&blockchain.mempool, &valid).expect("pooled");
        let result = blockchain.failed_validation_outcome_for_testing(
            hash,
            MempoolError::InvalidFrameProof,
            true,
        );
        assert!(
            matches!(result, Err(MempoolError::InvalidFrameProof)),
            "MPL-021 a failed proof was dropped as a duplicate of a variant pooled meanwhile: {result:?}"
        );
        assert_eq!(
            blockchain
                .failed_validation_outcome_for_testing(hash, MempoolError::NotEnoughBalance, true)
                .ok(),
            Some(hash),
            "MPL-021 a rejection that proves nothing was not dropped as a duplicate"
        );
    });
}

#[test]
fn revalidation_evicts_a_budget_past_the_heads_gas_limit() {
    /// A second sender, approving both scopes too.
    const OTHER: Address = Address::repeat_byte(0x5D);
    block_on(async {
        let blockchain =
            hegota_blockchain(&[(SENDER, approve_code(3)), (OTHER, approve_code(3))]).await;
        let reserving = |sender, state_gas| {
            signed(sender, |tx| {
                tx.frames.push(frame(
                    FrameMode::Default,
                    0,
                    Address::repeat_byte(0xEE),
                    Bytes::new(),
                    0,
                    state_gas,
                ));
            })
        };
        let over = blockchain
            .add_transaction_to_pool(reserving(SENDER, 60_000_000))
            .await
            .expect("within the genesis gas limit");
        let under = blockchain
            .add_transaction_to_pool(reserving(OTHER, 40_000_000))
            .await
            .expect("within the genesis gas limit");
        // A head whose gas limit lies between the two budgets. Its state is not stored,
        // so only the checks that need no state run.
        let head = Block::new(
            BlockHeader {
                gas_limit: 50_000_000,
                state_root: H256::repeat_byte(0x5A),
                ..Default::default()
            },
            BlockBody::default(),
        );
        blockchain
            .revalidate_frame_txs_after_block(&head)
            .expect("revalidated");
        let pooled = |hash| {
            blockchain
                .mempool
                .get_mempool_transaction_by_hash(hash)
                .expect("readable")
                .is_some()
        };
        assert!(
            !pooled(over),
            "MPL-022 a budget past the head's gas limit stayed pending"
        );
        assert!(
            pooled(under),
            "MPL-022 a budget within the head's gas limit was evicted"
        );
    });
}

/// A frame transaction of `sender` that pays for itself, with an expiry deadline
/// when `deadline` is set and one blob versioned hash when `blob` is set.
fn pending(sender: Address, deadline: Option<u64>, blob: bool) -> Transaction {
    let mut frames: Vec<_> = deadline
        .map(|deadline| {
            frame(
                FrameMode::Verify,
                0,
                FRAME_TX_EXPIRY_VERIFIER,
                Bytes::copy_from_slice(&deadline.to_be_bytes()),
                10_000,
                0,
            )
        })
        .into_iter()
        .collect();
    frames.push(self_verify(sender));
    let mut tx = frame_tx(sender, frames);
    if blob {
        tx.blob_versioned_hashes = vec![H256::repeat_byte(1)];
    }
    Transaction::FrameTransaction(tx)
}

/// Pools `tx` like [`pool`], with an empty sidecar when it carries blobs.
fn pool_any(mempool: &Mempool, tx: &Transaction) -> H256 {
    if !tx.is_blob_carrying() {
        pool(mempool, tx).expect("pooled");
        return tx.hash(&NativeCrypto);
    }
    let sender = tx.sender(&NativeCrypto).expect("an explicit sender");
    let hash = tx.hash(&NativeCrypto);
    mempool
        .add_blob_transaction(
            hash,
            sender,
            MempoolTransaction::new(tx.clone(), sender).expect("a transaction with tree hashes"),
            BlobsBundle::default(),
            None,
            None,
        )
        .expect("pooled");
    hash
}

#[test]
fn regular_pool_pressure_evicts_only_a_regular_frame_transaction() {
    let mempool = Mempool::new(2);
    let sender = Address::from_low_u64_be;
    // Nearest its deadline of all, but in the blob subpool.
    let blob_frame = pool_any(&mempool, &pending(sender(1), Some(1), true));
    for index in 2..=4 {
        pool_any(&mempool, &pending(sender(index), None, false));
    }
    assert!(
        mempool.contains_tx(blob_frame).expect("readable"),
        "MPL-023 regular-pool pressure evicted a blob-carrying frame transaction"
    );
    assert_eq!(
        mempool.status().expect("readable"),
        3,
        "MPL-023 regular-pool pressure evicted more than one transaction"
    );
}

#[test]
fn pool_pressure_evicts_the_frame_transaction_paying_the_lowest_tip_at_the_head() {
    let base_fee = 1_000u64;
    let mempool = Mempool::new(2);
    mempool
        .set_head_base_fees(U256::from(base_fee), U256::zero())
        .expect("noted");
    let paying = |sender: Address, tip: u64, tip_cap: u64| {
        let Transaction::FrameTransaction(mut tx) = pending(sender, None, false) else {
            unreachable!("a frame transaction")
        };
        tx.max_priority_fee_per_gas = U256::from(tip_cap);
        tx.max_fee = U256::from(tx.max_gas()) * U256::from(base_fee + tip);
        Transaction::FrameTransaction(tx)
    };
    let sender = Address::from_low_u64_be;
    // Declares a tip of 100 and pays it.
    let full = pool_any(&mempool, &paying(sender(1), 100, 100));
    // Declares a tip of 1,000, but its budget pays 50 at the head's base fee.
    let capped = pool_any(&mempool, &paying(sender(2), 50, 1_000));
    pool_any(&mempool, &paying(sender(3), 100, 100));
    assert!(
        !mempool.contains_tx(capped).expect("readable"),
        "MPL-024 the frame transaction paying the lowest tip at the head's base fee stayed"
    );
    assert!(mempool.contains_tx(full).expect("readable"));
}

#[test]
fn the_regular_path_checks_a_frame_transaction_before_refusing_it_for_policy() {
    block_on(async {
        let blockchain = hegota_blockchain(&[(SENDER, approve_code(3))]).await;
        // With blobs but no sidecar, as in a Transactions message.
        let with_blobs = |chain_id| {
            signed(SENDER, |tx| {
                tx.chain_id = chain_id;
                tx.blob_versioned_hashes = vec![H256::repeat_byte(1)];
            })
        };
        let error = blockchain
            .add_transaction_to_pool(with_blobs(U256::from(CHAIN_ID + 1)))
            .await
            .expect_err("refused");
        assert!(
            matches!(error, MempoolError::InvalidChainId(_)),
            "MPL-025 another network's chain ID was hidden by a policy rejection: {error:?}"
        );
        let error = blockchain
            .add_transaction_to_pool(with_blobs(U256::from(CHAIN_ID)))
            .await
            .expect_err("refused");
        assert!(
            matches!(error, MempoolError::BlobTxNoBlobsBundle) && !error.proves_frame_tx_invalid(),
            "MPL-025 a valid transaction without its sidecar: {error:?}"
        );
    });
}
