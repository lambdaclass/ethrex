//! EIP-8141 frame transactions that carry blobs: the pool admits them with their
//! sidecar, the builder accounts their blob gas and returns their sidecar in the
//! payload's blobs bundle, and the built block imports.

use std::{collections::BTreeMap, fs::File, io::BufReader, path::PathBuf};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    error::MempoolError,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::GAS_PER_BLOB,
    types::{
        APPROVE_EXECUTION, APPROVE_EXECUTION_AND_PAYMENT, BYTES_PER_BLOB, BlobsBundle,
        BlobsBundleError, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, FIELD_ELEMENTS_PER_BLOB,
        FRAME_TX_MAX_VERIFY_STATE_GAS, FRAME_TX_SECP256K1_VERIFIER, Frame, FrameMode,
        FrameTransaction, Genesis, GenesisAccount, MAX_TX_SIZE, MempoolTransaction, Transaction,
        kzg_commitment_to_versioned_hash,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{EngineType, Store};

const SENDER: Address = Address::repeat_byte(0xAA);
/// `PUSH1 3 PUSH1 0 PUSH1 0 APPROVE`: the sender approves execution and payment.
const APPROVE_BOTH_CODE: &[u8] = &[0x60, 0x03, 0x60, 0x00, 0x60, 0x00, 0xAA];
const GWEI: u64 = 1_000_000_000;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// `l1-hegota.json` (every fork through Hegota active at genesis) with `SENDER`
/// funded and running `APPROVE_BOTH_CODE`.
async fn setup_store() -> (Store, u64) {
    setup_store_with(|_| {}).await
}

/// [`setup_store`] with Hegota scheduled after genesis, every earlier fork active.
async fn setup_store_before_hegota() -> (Store, u64) {
    setup_store_with(|genesis| genesis.config.hegota_time = Some(u64::MAX)).await
}

async fn setup_store_with(configure: impl FnOnce(&mut Genesis)) -> (Store, u64) {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-hegota.json"))
        .expect("open l1-hegota genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1-hegota genesis");
    configure(&mut genesis);
    genesis.alloc.insert(
        SENDER,
        GenesisAccount {
            code: Bytes::from_static(APPROVE_BOTH_CODE),
            storage: BTreeMap::new(),
            balance: U256::from(10u64).pow(U256::from(18u64)),
            nonce: 0,
        },
    );
    let chain_id = genesis.config.chain_id;
    let mut store = Store::new("store.db", EngineType::InMemory).expect("build in-memory store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    (store, chain_id)
}

/// A blob whose field elements all stay below the BLS modulus.
fn sample_blob() -> [u8; BYTES_PER_BLOB] {
    let mut blob = [0u8; BYTES_PER_BLOB];
    for i in 0..FIELD_ELEMENTS_PER_BLOB {
        blob[i * 32 + 28] = (i & 0xFF) as u8;
        blob[i * 32 + 31] = ((i >> 8) & 0xFF) as u8;
    }
    blob
}

/// A self-verifying frame transaction carrying one blob, and that blob's
/// EIP-7594 (cell-proof) sidecar.
fn frame_tx_with_one_blob(chain_id: u64) -> (FrameTransaction, BlobsBundle) {
    let bundle = BlobsBundle::create_from_blobs(&vec![sample_blob()], Some(1))
        .expect("build the blob sidecar");
    let tx = FrameTransaction {
        chain_id: U256::from(chain_id),
        nonce_keys: vec![],
        nonce: 0,
        sender: SENDER,
        frames: vec![Frame {
            mode: FrameMode::Verify as u8,
            flags: APPROVE_EXECUTION_AND_PAYMENT,
            target: SENDER,
            gas_limit: 10_000,
            state_gas_limit: FRAME_TX_MAX_VERIFY_STATE_GAS,
            value: U256::zero(),
            data: Bytes::new(),
        }],
        // Covers the execution, state and blob gas at any base fees this test sees.
        max_fee: U256::from(10_000_000 * GWEI),
        max_priority_fee_per_gas: U256::from(GWEI),
        blob_versioned_hashes: vec![kzg_commitment_to_versioned_hash(&bundle.commitments[0])],
        ..Default::default()
    };
    (tx, bundle)
}

/// [`frame_tx_with_one_blob`] behind a leading secp256k1 proof frame carrying
/// `proof`: variants built with proofs of one length share their transaction hash
/// and differ in their payload hash.
fn frame_tx_with_one_blob_behind_a_proof(
    chain_id: u64,
    proof: &[u8; 65],
) -> (FrameTransaction, BlobsBundle) {
    let (mut tx, bundle) = frame_tx_with_one_blob(chain_id);
    let mut data = vec![32u8, 32];
    data.extend_from_slice(H256::from(SENDER).as_bytes());
    data.extend_from_slice(&[0u8; 32]);
    data.extend_from_slice(proof);
    tx.frames.insert(
        0,
        Frame {
            mode: FrameMode::Proof as u8,
            flags: 0,
            target: FRAME_TX_SECP256K1_VERIFIER,
            gas_limit: 3_100,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from(data),
        },
    );
    (tx, bundle)
}

#[tokio::test]
async fn a_frame_tx_with_blobs_is_built_with_its_blob_gas_and_sidecar_and_the_block_imports() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let (tx, bundle) = frame_tx_with_one_blob(chain_id);
    let tx_hash = blockchain
        .add_blob_transaction_to_pool(Transaction::FrameTransaction(tx), bundle.clone())
        .await
        .expect("a frame tx with a valid sidecar must enter the pool");

    let parent = store.get_block_header(0).unwrap().unwrap();
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, &store, Bytes::new()).unwrap();
    let result = blockchain.build_payload(payload).unwrap();
    let block = result.payload;

    let included: Vec<H256> = block
        .body
        .transactions
        .iter()
        .map(|tx| tx.hash(&NativeCrypto))
        .collect();
    assert_eq!(
        included,
        vec![tx_hash],
        "the block must include the frame tx"
    );
    assert!(
        result.receipts[0].succeeded,
        "the frame tx must succeed, got: {:?}",
        result.receipts
    );
    assert_eq!(
        block.header.blob_gas_used,
        Some(u64::from(GAS_PER_BLOB)),
        "the frame tx's blob counts toward the block's blob gas"
    );
    assert_eq!(
        result.blobs_bundle, bundle,
        "the payload's blobs bundle carries the frame tx's sidecar"
    );

    let (import_store, _) = setup_store().await;
    Blockchain::default_with_store(import_store)
        .add_block(block)
        .expect("a block carrying a frame tx with blobs must import");
}

#[tokio::test]
async fn the_pool_rejects_a_frame_tx_whose_sidecar_does_not_match_its_versioned_hashes() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let (mut tx, bundle) = frame_tx_with_one_blob(chain_id);
    tx.blob_versioned_hashes[0].0[31] ^= 1;

    let result = blockchain
        .add_blob_transaction_to_pool(Transaction::FrameTransaction(tx), bundle)
        .await;
    assert!(
        matches!(
            result,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::BlobVersionedHashesError
            ))
        ),
        "got {result:?}"
    );
}

/// EIP-8141 §Peer Handling: the regular path checks a frame transaction's static
/// constraints and chain ID before it refuses the transaction for policy, so a payload
/// sent where the pool turns it away, with blobs but no sidecar (as in a
/// `Transactions` message) or past the size cap, is still found invalid when it is.
/// A valid one refused for that policy is no grounds to disconnect.
#[tokio::test]
async fn the_regular_path_checks_a_frame_tx_payload_before_refusing_it_for_policy() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let admit = |tx: FrameTransaction| {
        let blockchain = &blockchain;
        async move {
            blockchain
                .add_transaction_to_pool(Transaction::FrameTransaction(tx))
                .await
                .expect_err("refused")
        }
    };
    let (with_blobs, _) = frame_tx_with_one_blob(chain_id);
    let mut oversized = with_blobs.clone();
    oversized.blob_versioned_hashes.clear();
    oversized.frames.push(Frame {
        mode: FrameMode::Default as u8,
        flags: 0,
        target: Address::repeat_byte(0xEE),
        gas_limit: 0,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(vec![0u8; MAX_TX_SIZE]),
    });

    for (form, valid) in [("with blobs", with_blobs), ("oversized", oversized)] {
        let error = admit(valid.clone()).await;
        assert!(
            matches!(
                error,
                MempoolError::BlobTxNoBlobsBundle | MempoolError::TxSizeExceeded { .. }
            ) && !error.proves_frame_tx_invalid(),
            "{form}: a valid payload was not refused for policy alone: {error:?}"
        );

        // The chain ID is a `uint256`: one that matches this chain's in its low 64
        // bits names another network all the same.
        for wrong_chain_id in [
            U256::from(chain_id + 1),
            (U256::one() << 64) + U256::from(chain_id),
        ] {
            let mut wrong_chain = valid.clone();
            wrong_chain.chain_id = wrong_chain_id;
            let error = admit(wrong_chain).await;
            assert!(
                matches!(error, MempoolError::InvalidChainId(_)),
                "{form}: another network's chain ID {wrong_chain_id:#x} was not found: {error:?}"
            );
            assert!(error.proves_frame_tx_invalid());
        }

        let mut invalid = valid;
        invalid.frames[0].mode = 7;
        let error = admit(invalid).await;
        assert!(
            matches!(error, MempoolError::InvalidFrameTransaction(_)),
            "{form}: a static constraint violation was not found: {error:?}"
        );
        assert!(error.proves_frame_tx_invalid());
    }
    assert_eq!(blockchain.mempool.status().unwrap(), 0);
}

/// eth/72 (EIP-8070) defines blob elision for EIP-4844 transactions only: a frame
/// tx always travels with its blobs, so a sidecar without them is rejected
/// rather than stored for cell reconstruction.
#[tokio::test]
async fn the_pool_rejects_a_frame_tx_whose_sidecar_elides_its_blobs() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let (tx, mut bundle) = frame_tx_with_one_blob(chain_id);
    bundle.blobs.clear();

    let result = blockchain
        .add_blob_transaction_to_pool(Transaction::FrameTransaction(tx), bundle)
        .await;
    assert!(
        matches!(
            result,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::BlobBundleEmptyError
            ))
        ),
        "got {result:?}"
    );
}

/// EIP-8141 acceptance checks the static constraints first on the blob path too: a
/// frame transaction with blobs whose `max_priority_fee_per_gas` is 2**128, which
/// the SSZ `uint128` cannot hold, has no tree hash, and is rejected for the static
/// constraints before its sidecar, here one without blobs, is looked at, with a
/// transaction of the same sender and nonce pooled.
#[tokio::test]
async fn a_blob_frame_tx_without_tree_hashes_is_rejected_before_its_sidecar() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let (mut tx, bundle) = frame_tx_with_one_blob(chain_id);
    // A leading proof frame, whose claim the transaction without tree hashes keeps.
    let mut data = vec![32u8, 32];
    data.extend_from_slice(H256::from(SENDER).as_bytes());
    data.extend_from_slice(&[0u8; 32]);
    data.extend_from_slice(&[0u8; 65]);
    tx.frames.insert(
        0,
        Frame {
            mode: FrameMode::Proof as u8,
            flags: 0,
            target: FRAME_TX_SECP256K1_VERIFIER,
            gas_limit: 3_100,
            state_gas_limit: 0,
            value: U256::zero(),
            data: Bytes::from(data),
        },
    );
    let pooled = Transaction::FrameTransaction(tx.clone());
    let tx_hash = pooled.hash(&NativeCrypto);
    blockchain
        .mempool
        .add_blob_transaction(
            tx_hash,
            SENDER,
            MempoolTransaction::new(pooled, SENDER).unwrap(),
            bundle.clone(),
            None,
            None,
        )
        .expect("pooled");

    let mut unhashable = tx.clone();
    unhashable.max_priority_fee_per_gas = U256::from(u128::MAX) + U256::one();
    assert!(unhashable.try_payload_hash().is_err());
    let static_error = unhashable
        .validate_static_constraints()
        .expect_err("a fee field of 2**128 fails the static constraints");
    let unhashable = Transaction::FrameTransaction(unhashable);
    assert_ne!(unhashable.hash(&NativeCrypto), tx_hash);
    let mut without_blobs = bundle;
    without_blobs.blobs.clear();
    let result = blockchain
        .add_blob_transaction_to_pool(unhashable, without_blobs)
        .await;
    assert!(
        matches!(&result, Err(MempoolError::InvalidFrameTransaction(reason))
            if *reason == static_error),
        "got {result:?}"
    );
}

/// EIP-8141 §Networking: a delivery that fails blob sidecar validation does not
/// complete the request. The sidecar of a variant of a pooled frame transaction with
/// blobs, which shares its transaction hash, is validated before the variant is
/// dropped as a duplicate: one whose cell proofs do not verify is rejected for them,
/// and one whose sidecar is valid is dropped, leaving the pooled variant in place.
#[tokio::test]
async fn a_blob_frame_variant_is_dropped_as_a_duplicate_only_with_a_valid_sidecar() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let (pooled, bundle) = frame_tx_with_one_blob_behind_a_proof(chain_id, &[0u8; 65]);
    let (arriving, _) = frame_tx_with_one_blob_behind_a_proof(chain_id, &[1u8; 65]);
    let (pooled, arriving) = (
        Transaction::FrameTransaction(pooled),
        Transaction::FrameTransaction(arriving),
    );
    let tx_hash = pooled.hash(&NativeCrypto);
    assert_eq!(arriving.hash(&NativeCrypto), tx_hash);
    assert_ne!(
        arriving.payload_hash(&NativeCrypto),
        pooled.payload_hash(&NativeCrypto)
    );
    blockchain
        .mempool
        .add_blob_transaction(
            tx_hash,
            SENDER,
            MempoolTransaction::new(pooled.clone(), SENDER).unwrap(),
            bundle.clone(),
            None,
            None,
        )
        .expect("pooled");

    // Its commitment matches its versioned hash and its counts are right, but two of
    // its cell proofs are swapped.
    let mut swapped = bundle.clone();
    swapped.proofs.swap(0, 1);
    assert_ne!(swapped.proofs, bundle.proofs);
    let result = blockchain
        .add_blob_transaction_to_pool(arriving.clone(), swapped)
        .await;
    assert!(
        matches!(
            result,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::BlobToCommitmentAndProofError
            ))
        ),
        "got {result:?}"
    );

    // With its valid sidecar it is dropped as a duplicate of the pooled variant.
    let result = blockchain
        .add_blob_transaction_to_pool(arriving.clone(), bundle)
        .await;
    assert_eq!(result.ok(), Some(tx_hash));
    assert_eq!(
        blockchain.mempool.get_transaction_by_hash(tx_hash).unwrap(),
        Some(pooled)
    );
    assert!(
        !blockchain
            .mempool
            .contains_p2p_tx(arriving.payload_hash(&NativeCrypto))
            .unwrap()
    );
}

/// EIP-8141 §Networking: a delivery that fails blob sidecar validation does not
/// complete the request, whatever else is wrong with the transaction. The sidecar of
/// a frame transaction with blobs is validated before its prefix is checked against
/// the public mempool's structural rules, so one whose prefix the pool does not admit
/// is refused for an invalid sidecar, the peer's fault, and only with a valid sidecar
/// for its prefix, a policy that is no grounds to disconnect.
#[tokio::test]
async fn a_blob_frame_tx_outside_the_public_prefix_is_refused_for_an_invalid_sidecar_first() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let (mut tx, bundle) = frame_tx_with_one_blob(chain_id);
    // The sender approves execution only: a split approval, outside the structural rules.
    tx.frames[0].flags = APPROVE_EXECUTION;
    let tx = Transaction::FrameTransaction(tx);
    let mut swapped = bundle.clone();
    swapped.proofs.swap(0, 1);

    let result = blockchain
        .add_blob_transaction_to_pool(tx.clone(), swapped)
        .await;
    assert!(
        matches!(
            result,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::BlobToCommitmentAndProofError
            ))
        ),
        "an invalid sidecar was hidden by the prefix's policy rejection: {result:?}"
    );

    let error = blockchain
        .add_blob_transaction_to_pool(tx, bundle)
        .await
        .expect_err("outside the public prefix");
    assert!(
        matches!(error, MempoolError::FrameTxInvalidPrefixStructure(_))
            && !error.proves_frame_tx_invalid(),
        "got {error:?}"
    );
    assert_eq!(blockchain.mempool.status().unwrap(), 0);
}

/// EIP-8141 §Peer Handling: a blob-carrying arrival whose validation proves its
/// payload invalid is rejected for it even when a variant with its transaction hash
/// was pooled while it was being validated, so the peer that delivered it is
/// disconnected. A rejection that proves nothing drops it as that variant's
/// duplicate instead, as the drop before validation would have.
#[tokio::test]
async fn a_failed_proof_stands_against_a_variant_pooled_during_validation() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let (pooled, bundle) = frame_tx_with_one_blob_behind_a_proof(chain_id, &[0u8; 65]);
    let pooled = Transaction::FrameTransaction(pooled);
    let tx_hash = pooled.hash(&NativeCrypto);
    let outcome = |error| blockchain.failed_validation_outcome_for_testing(tx_hash, error, true);
    for error in [
        MempoolError::InvalidFrameProof,
        MempoolError::NotEnoughBalance,
    ] {
        assert!(
            outcome(error).is_err(),
            "nothing pooled, yet the arrival was dropped"
        );
    }

    blockchain
        .mempool
        .add_blob_transaction(
            tx_hash,
            SENDER,
            MempoolTransaction::new(pooled, SENDER).unwrap(),
            bundle,
            None,
            None,
        )
        .expect("pooled");
    let result = outcome(MempoolError::InvalidFrameProof);
    assert!(
        matches!(result, Err(MempoolError::InvalidFrameProof)),
        "a failed proof was swallowed by a variant pooled meanwhile: {result:?}"
    );
    assert_eq!(outcome(MempoolError::NotEnoughBalance).ok(), Some(tx_hash));
}

/// A frame transaction without blob versioned hashes takes no network wrapper
/// (EIP-8141 §Networking), so one submitted with a sidecar is rejected rather than
/// pooled beside a bundle nothing validated.
#[tokio::test]
async fn the_pool_rejects_a_sidecar_beside_a_frame_tx_without_blobs() {
    let (store, chain_id) = setup_store().await;
    let blockchain = Blockchain::default_with_store(store);
    let (mut tx, bundle) = frame_tx_with_one_blob(chain_id);
    tx.blob_versioned_hashes.clear();

    let result = blockchain
        .add_blob_transaction_to_pool(Transaction::FrameTransaction(tx), bundle)
        .await;
    assert!(
        matches!(
            result,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::BlobsBundleWrongLen
            ))
        ),
        "got {result:?}"
    );
    assert_eq!(blockchain.mempool.status().unwrap(), 0);
}

/// Before Hegota a frame transaction is rejected for the fork, on the regular and the
/// blob path alike, before its static constraints are checked.
#[tokio::test]
async fn before_hegota_a_statically_invalid_frame_tx_is_rejected_for_the_fork() {
    let (store, chain_id) = setup_store_before_hegota().await;
    let blockchain = Blockchain::default_with_store(store);
    // A nonce of 2**64 - 1 fails the static constraints.
    let (mut with_blobs, bundle) = frame_tx_with_one_blob(chain_id);
    with_blobs.nonce = u64::MAX;
    assert!(with_blobs.validate_static_constraints().is_err());
    let mut without_blobs = with_blobs.clone();
    without_blobs.blob_versioned_hashes.clear();
    assert!(without_blobs.validate_static_constraints().is_err());

    let result = blockchain
        .add_transaction_to_pool(Transaction::FrameTransaction(without_blobs))
        .await;
    assert!(
        matches!(result, Err(MempoolError::FrameTxPreFork)),
        "got {result:?}"
    );
    let result = blockchain
        .add_blob_transaction_to_pool(Transaction::FrameTransaction(with_blobs), bundle)
        .await;
    assert!(
        matches!(result, Err(MempoolError::FrameTxPreFork)),
        "got {result:?}"
    );
}
