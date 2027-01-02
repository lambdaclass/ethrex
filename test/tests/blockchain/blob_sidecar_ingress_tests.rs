//! Blob-transaction sidecar admission per ingress channel.
//!
//! Only eth/72 (EIP-8070) delivers a blob transaction without its blobs, and only there is
//! KZG proof verification deferred until the cells are fetched. `eth_sendRawTransaction`
//! and the eth/68 to eth/71 `PooledTransactions` must deliver the blobs, whose proofs are
//! verified, so an elided bundle on those channels is rejected; eth/72, in turn, rejects a
//! bundle that carries its blobs.
use std::sync::Arc;

use bytes::Bytes;
use ethrex_blockchain::{Blockchain, error::MempoolError};
use ethrex_common::{
    H160, H256, U256,
    types::{
        BYTES_PER_BLOB, BlobsBundle, BlobsBundleError, EIP4844Transaction, Genesis, GenesisAccount,
        MAX_BLOB_TX_SIZE, P2PTransaction, Transaction, WrappedEIP4844Transaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_p2p::{
    rlpx::{
        eth::{
            eth72::transactions::PooledTransactions72,
            transactions::{PooledHandleOutcome, PooledTransactions},
        },
        tx_admission::{TxAdmissionConfig, TxAdmissionLimiter},
    },
    types::Node,
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_rpc::test_utils::{call_http, default_context_with_storage};
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;
use tokio_util::sync::CancellationToken;

/// Test private key from fixtures/keys/private_keys_tests.txt.
const TEST_PRIVATE_KEY: &str = "850643a0224065ecce3882673c21f56bcf6eef86274cc21cadff15930b59fc8c";
const PEER: &str = "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@127.0.0.1:30303";

fn signer() -> (Signer, ethrex_common::Address) {
    let key = SecretKey::from_slice(&hex::decode(TEST_PRIVATE_KEY).unwrap()).unwrap();
    let local = LocalSigner::new(key);
    let address = local.address;
    (local.into(), address)
}

/// A store at the genesis of `fixtures/genesis/l1.json` (Osaka from genesis), with the test
/// signer funded, and the chain id.
async fn osaka_store() -> (Store, u64) {
    let mut genesis: Genesis =
        serde_json::from_str(include_str!("../../../fixtures/genesis/l1.json")).unwrap();
    let (_, sender) = signer();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10).pow(U256::from(20)),
            code: Bytes::new(),
            storage: Default::default(),
            nonce: 0,
        },
    );
    let chain_id = genesis.config.chain_id;
    let mut store = Store::new("blob-ingress", EngineType::InMemory).unwrap();
    store.add_initial_state(genesis).await.unwrap();
    (store, chain_id)
}

/// A one-blob, version-1 (EIP-7594 cell proofs) bundle with its blobs, valid in full.
fn full_v1_bundle() -> BlobsBundle {
    BlobsBundle::create_from_blobs(&vec![[7u8; BYTES_PER_BLOB]], Some(1)).unwrap()
}

/// The eth/72 form of `bundle`: its commitments and cell proofs, without the blobs.
fn elided(bundle: &BlobsBundle) -> BlobsBundle {
    BlobsBundle {
        blobs: Vec::new(),
        ..bundle.clone()
    }
}

/// A signed blob transaction committing to `bundle`'s blobs, admissible on the
/// `osaka_store` chain.
async fn signed_blob_tx(chain_id: u64, bundle: &BlobsBundle) -> EIP4844Transaction {
    let (signer, _) = signer();
    let mut tx = Transaction::EIP4844Transaction(EIP4844Transaction {
        chain_id,
        nonce: 0,
        max_priority_fee_per_gas: 1_000_000_000,
        max_fee_per_gas: 100_000_000_000,
        gas: 21_000,
        to: H160::from_low_u64_be(0xabcd),
        value: U256::zero(),
        data: Bytes::new(),
        access_list: Vec::new(),
        max_fee_per_blob_gas: U256::from(100_000_000_000u64),
        blob_versioned_hashes: bundle.generate_versioned_hashes(),
        ..Default::default()
    });
    tx.sign_inplace(&signer).await.unwrap();
    let Transaction::EIP4844Transaction(tx) = tx else {
        unreachable!("signing keeps the transaction type");
    };
    tx
}

fn hash_of(tx: &EIP4844Transaction) -> H256 {
    Transaction::EIP4844Transaction(tx.clone()).hash(&NativeCrypto)
}

fn wrapped(tx: &EIP4844Transaction, blobs_bundle: BlobsBundle) -> P2PTransaction {
    P2PTransaction::EIP4844TransactionWithBlobs(WrappedEIP4844Transaction {
        tx: tx.clone(),
        wrapper_version: Some(blobs_bundle.version),
        blobs_bundle,
    })
}

/// `tx` as a peer sends it without a sidecar: the signed transaction alone, whose decoder
/// gives it an empty bundle.
fn bare(tx: &EIP4844Transaction) -> P2PTransaction {
    let canonical = Transaction::EIP4844Transaction(tx.clone()).encode_canonical_to_vec();
    let decoded = P2PTransaction::decode(&Bytes::from(canonical).encode_to_vec()).unwrap();
    assert!(matches!(
        &decoded,
        P2PTransaction::EIP4844TransactionWithBlobs(wrapped)
            if wrapped.tx == *tx && wrapped.blobs_bundle.is_empty()
    ));
    decoded
}

/// `bundle` with each structural fault the sidecar checks look for besides the blobs
/// themselves, and the error each one is refused with.
fn malformed(bundle: &BlobsBundle) -> [(BlobsBundle, BlobsBundleError); 4] {
    let with = |change: fn(&mut BlobsBundle)| {
        let mut bundle = bundle.clone();
        change(&mut bundle);
        bundle
    };
    [
        (
            with(|bundle| bundle.version = 0),
            BlobsBundleError::InvalidBlobVersionForFork,
        ),
        (
            with(|bundle| bundle.proofs.truncate(bundle.proofs.len() - 1)),
            BlobsBundleError::BlobsBundleWrongLen,
        ),
        (
            with(|bundle| bundle.commitments.push(bundle.commitments[0])),
            BlobsBundleError::BlobsBundleWrongLen,
        ),
        (
            with(|bundle| bundle.commitments[0][47] ^= 1),
            BlobsBundleError::BlobVersionedHashesError,
        ),
    ]
}

fn limiter() -> TxAdmissionLimiter {
    TxAdmissionLimiter::new(TxAdmissionConfig::for_cpus(4))
}

/// Delivers `transactions` as the requested eth/68 to eth/71 `PooledTransactions`.
async fn deliver_pre72(
    blockchain: &Arc<Blockchain>,
    transactions: Vec<P2PTransaction>,
) -> Result<PooledHandleOutcome, MempoolError> {
    let node = Node::from_enode_url(PEER).unwrap();
    PooledTransactions::new(1, transactions)
        .handle_bounded(
            &node,
            blockchain,
            false,
            true,
            &limiter(),
            &CancellationToken::new(),
        )
        .await
}

/// Delivers `transactions` as the requested eth/72 `PooledTransactions`.
async fn deliver_eth72(
    blockchain: &Arc<Blockchain>,
    transactions: Vec<P2PTransaction>,
) -> Result<PooledHandleOutcome, MempoolError> {
    let node = Node::from_enode_url(PEER).unwrap();
    PooledTransactions72::new(1, transactions)
        .handle_bounded(
            &node,
            blockchain,
            false,
            true,
            &limiter(),
            &CancellationToken::new(),
        )
        .await
}

fn assert_admitted(outcome: Result<PooledHandleOutcome, MempoolError>) {
    let outcome = outcome.expect("the delivery must be accepted");
    assert!(outcome.overloaded.is_empty(), "{outcome:?}");
    assert!(outcome.aborted.is_none(), "{outcome:?}");
}

/// `eth_sendRawTransaction` with a blob transaction whose wrapper omits the blobs, its cell
/// proofs garbage, SHALL be rejected without entering the pool: the RPC channel must deliver
/// the blobs and have their proofs verified. The same transaction with its blobs is admitted,
/// so the rejection is about the missing blobs alone.
#[tokio::test]
async fn send_raw_transaction_rejects_an_elided_blob_transaction() {
    let (store, chain_id) = osaka_store().await;
    let context = default_context_with_storage(store).await;
    let bundle = full_v1_bundle();
    let tx = signed_blob_tx(chain_id, &bundle).await;
    let hash = hash_of(&tx);
    let send = |transaction: P2PTransaction| {
        let raw = hex::encode(transaction.encode_canonical_to_vec());
        format!(
            r#"{{"jsonrpc":"2.0","method":"eth_sendRawTransaction","params":["0x{raw}"],"id":1}}"#
        )
    };

    let garbage_proofs = BlobsBundle {
        proofs: vec![[0xab; 48]; bundle.proofs.len()],
        ..elided(&bundle)
    };
    let response = call_http(&context, send(wrapped(&tx, garbage_proofs))).await;
    assert!(
        response.get("result").is_none(),
        "an elided blob transaction must be rejected, got {response}"
    );
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Blob bundle is empty")),
        "{response}"
    );
    assert!(!context.blockchain.mempool.contains_tx(hash).unwrap());

    let response = call_http(&context, send(wrapped(&tx, bundle))).await;
    assert_eq!(
        response["result"],
        format!("{hash:#x}"),
        "the same transaction with its blobs must be admitted, got {response}"
    );
}

/// An eth/68 to eth/71 `PooledTransactions` delivering a blob transaction without its blobs
/// SHALL fail with a bundle error, the one the connection disconnects for, and leave the
/// transaction out of the pool; with its blobs, the same delivery is admitted.
#[tokio::test]
async fn pre72_pooled_transactions_reject_an_elided_blob_transaction() {
    let (store, chain_id) = osaka_store().await;
    let blockchain = Arc::new(Blockchain::default_with_store(store));
    let bundle = full_v1_bundle();
    let tx = signed_blob_tx(chain_id, &bundle).await;
    let hash = hash_of(&tx);

    let outcome = deliver_pre72(&blockchain, vec![wrapped(&tx, elided(&bundle))]).await;
    assert!(
        matches!(
            outcome,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::BlobBundleEmptyError
            ))
        ),
        "{outcome:?}"
    );
    assert!(!blockchain.mempool.contains_tx(hash).unwrap());

    assert_admitted(deliver_pre72(&blockchain, vec![wrapped(&tx, bundle)]).await);
    assert!(blockchain.mempool.contains_tx(hash).unwrap());
}

/// An eth/72 `PooledTransactions` SHALL carry blob transactions without their blobs
/// (EIP-8070): one that carries them fails with a bundle error and stays out of the pool,
/// even with valid proofs.
#[tokio::test]
async fn eth72_pooled_transactions_reject_a_blob_transaction_with_blobs() {
    let (store, chain_id) = osaka_store().await;
    let blockchain = Arc::new(Blockchain::default_with_store(store));
    let bundle = full_v1_bundle();
    let tx = signed_blob_tx(chain_id, &bundle).await;

    let outcome = deliver_eth72(&blockchain, vec![wrapped(&tx, bundle)]).await;
    assert!(
        matches!(
            outcome,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::UnexpectedBlobs
            ))
        ),
        "{outcome:?}"
    );
    assert!(!blockchain.mempool.contains_tx(hash_of(&tx)).unwrap());
}

/// A blob transaction the pool already holds SHALL be held to its channel's sidecar form
/// too: submitted again in the wrong form it is rejected, not answered as a known
/// transaction, and the bundle in the pool stays as it was. In the right form it is a known
/// transaction, accepted without changing the pool.
#[tokio::test]
async fn a_pooled_blob_transaction_is_rejected_in_the_wrong_sidecar_form() {
    // Admitted with its blobs, then delivered without them.
    let (store, chain_id) = osaka_store().await;
    let context = default_context_with_storage(store).await;
    let bundle = full_v1_bundle();
    let tx = signed_blob_tx(chain_id, &bundle).await;
    let hash = hash_of(&tx);
    let blockchain = &context.blockchain;
    let send = |blobs_bundle: BlobsBundle| {
        let raw = hex::encode(wrapped(&tx, blobs_bundle).encode_canonical_to_vec());
        format!(
            r#"{{"jsonrpc":"2.0","method":"eth_sendRawTransaction","params":["0x{raw}"],"id":1}}"#
        )
    };
    let kept = || blockchain.mempool.get_blobs_bundle(hash).unwrap().unwrap();

    let response = call_http(&context, send(bundle.clone())).await;
    assert_eq!(response["result"], format!("{hash:#x}"), "{response}");
    assert_eq!(kept(), bundle);

    let response = call_http(&context, send(elided(&bundle))).await;
    assert!(response.get("result").is_none(), "{response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Blob bundle is empty")),
        "{response}"
    );
    assert_eq!(kept(), bundle);

    let outcome = deliver_pre72(blockchain, vec![wrapped(&tx, elided(&bundle))]).await;
    assert!(
        matches!(
            outcome,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::BlobBundleEmptyError
            ))
        ),
        "{outcome:?}"
    );
    assert_eq!(kept(), bundle);

    let response = call_http(&context, send(bundle.clone())).await;
    assert_eq!(response["result"], format!("{hash:#x}"), "{response}");
    assert_eq!(kept(), bundle);

    // Admitted without its blobs over eth/72, then delivered with them.
    let (store, _) = osaka_store().await;
    let blockchain = Arc::new(Blockchain::default_with_store(store));
    let kept = || blockchain.mempool.get_blobs_bundle(hash).unwrap().unwrap();
    assert_admitted(deliver_eth72(&blockchain, vec![wrapped(&tx, elided(&bundle))]).await);
    assert_eq!(kept(), elided(&bundle));

    let outcome = deliver_eth72(&blockchain, vec![wrapped(&tx, bundle.clone())]).await;
    assert!(
        matches!(
            outcome,
            Err(MempoolError::BlobsBundleError(
                BlobsBundleError::UnexpectedBlobs
            ))
        ),
        "{outcome:?}"
    );
    assert_eq!(kept(), elided(&bundle));

    assert_admitted(deliver_eth72(&blockchain, vec![wrapped(&tx, elided(&bundle))]).await);
    assert_eq!(kept(), elided(&bundle));
}

/// A blob transaction the pool already holds SHALL still be held to the structure of its
/// sidecar through `eth_sendRawTransaction`: a full wrapper with the wrong version or
/// mismatched counts or commitments is rejected with the error a new transaction gets, not
/// answered as known, and the bundle in the pool stays as it was.
#[tokio::test]
async fn a_pooled_blob_transaction_is_rejected_with_a_malformed_full_wrapper() {
    let (store, chain_id) = osaka_store().await;
    let context = default_context_with_storage(store).await;
    let bundle = full_v1_bundle();
    let tx = signed_blob_tx(chain_id, &bundle).await;
    let hash = hash_of(&tx);
    let send = |blobs_bundle: BlobsBundle| {
        let raw = hex::encode(wrapped(&tx, blobs_bundle).encode_canonical_to_vec());
        format!(
            r#"{{"jsonrpc":"2.0","method":"eth_sendRawTransaction","params":["0x{raw}"],"id":1}}"#
        )
    };
    let response = call_http(&context, send(bundle.clone())).await;
    assert_eq!(response["result"], format!("{hash:#x}"), "{response}");

    for (malformed, error) in malformed(&bundle) {
        let response = call_http(&context, send(malformed)).await;
        assert!(response.get("result").is_none(), "{error}: {response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(&error.to_string())),
            "{error}: {response}"
        );
        let kept = context.blockchain.mempool.get_blobs_bundle(hash).unwrap();
        assert_eq!(kept.as_ref(), Some(&bundle), "{error}");
    }
}

/// So SHALL it over eth/72, for the signed transaction sent without any sidecar and for an
/// elided sidecar that is malformed.
#[tokio::test]
async fn a_pooled_blob_transaction_is_rejected_over_eth72_with_a_missing_or_malformed_sidecar() {
    let (store, chain_id) = osaka_store().await;
    let blockchain = Arc::new(Blockchain::default_with_store(store));
    let bundle = elided(&full_v1_bundle());
    let tx = signed_blob_tx(chain_id, &bundle).await;
    let hash = hash_of(&tx);
    assert_admitted(deliver_eth72(&blockchain, vec![wrapped(&tx, bundle.clone())]).await);

    let without_sidecar = [(bare(&tx), BlobsBundleError::BlobBundleEmptyError)];
    let with_a_malformed_one =
        malformed(&bundle).map(|(malformed, error)| (wrapped(&tx, malformed), error));
    for (delivered, error) in without_sidecar.into_iter().chain(with_a_malformed_one) {
        let outcome = deliver_eth72(&blockchain, vec![delivered]).await;
        assert!(
            matches!(
                &outcome,
                Err(MempoolError::BlobsBundleError(got)) if got.to_string() == error.to_string()
            ),
            "{error}: {outcome:?}"
        );
        let kept = blockchain.mempool.get_blobs_bundle(hash).unwrap();
        assert_eq!(kept.as_ref(), Some(&bundle), "{error}");
    }
}

/// A sidecar in the wrong form for its channel SHALL be refused for its form even when the
/// wrapper is also past the size cap, for a new transaction and for one the pool holds: a
/// P2P peer is asked for the transaction elsewhere and disconnected on that error, not on a
/// size error. A wrapper in the right form past the cap is still refused for its size.
#[tokio::test]
async fn an_oversized_sidecar_is_refused_for_its_form_first() {
    let (store, chain_id) = osaka_store().await;
    let blockchain = Arc::new(Blockchain::default_with_store(store));
    let bundle = full_v1_bundle();
    let held = signed_blob_tx(chain_id, &bundle).await;
    assert_admitted(deliver_eth72(&blockchain, vec![wrapped(&held, elided(&bundle))]).await);
    let new = EIP4844Transaction {
        nonce: 1,
        ..held.clone()
    };
    let with_blobs = BlobsBundle {
        blobs: vec![[0; BYTES_PER_BLOB]; 9],
        ..bundle.clone()
    };
    let without_blobs = BlobsBundle {
        proofs: vec![[0; 48]; MAX_BLOB_TX_SIZE / 48],
        ..elided(&bundle)
    };

    for tx in [&held, &new] {
        let outcome = blockchain
            .add_elided_blob_transaction_to_pool(tx.clone(), with_blobs.clone())
            .await;
        assert!(
            matches!(
                outcome,
                Err(MempoolError::BlobsBundleError(
                    BlobsBundleError::UnexpectedBlobs
                ))
            ),
            "{outcome:?}"
        );
        let outcome = blockchain
            .add_blob_transaction_to_pool(tx.clone(), without_blobs.clone())
            .await;
        assert!(
            matches!(
                outcome,
                Err(MempoolError::BlobsBundleError(
                    BlobsBundleError::BlobBundleEmptyError
                ))
            ),
            "{outcome:?}"
        );
    }
    let kept = blockchain.mempool.get_blobs_bundle(hash_of(&held)).unwrap();
    assert_eq!(kept, Some(elided(&bundle)));

    let outcome = blockchain
        .add_blob_transaction_to_pool(new.clone(), with_blobs)
        .await;
    assert!(
        matches!(outcome, Err(MempoolError::TxSizeExceeded { .. })),
        "{outcome:?}"
    );
    let outcome = blockchain
        .add_elided_blob_transaction_to_pool(new, without_blobs)
        .await;
    assert!(
        matches!(outcome, Err(MempoolError::TxSizeExceeded { .. })),
        "{outcome:?}"
    );
}

/// A valid elided version-1 bundle on an Osaka chain SHALL be admitted over eth/72, the pool
/// keeping its commitments and proofs without blobs.
#[tokio::test]
async fn eth72_pooled_transactions_admit_an_elided_v1_blob_transaction() {
    let (store, chain_id) = osaka_store().await;
    let blockchain = Arc::new(Blockchain::default_with_store(store));
    let bundle = full_v1_bundle();
    let tx = signed_blob_tx(chain_id, &bundle).await;
    let hash = hash_of(&tx);

    assert_admitted(deliver_eth72(&blockchain, vec![wrapped(&tx, elided(&bundle))]).await);
    assert!(blockchain.mempool.contains_tx(hash).unwrap());
    let kept = blockchain.mempool.get_blobs_bundle(hash).unwrap().unwrap();
    assert!(kept.blobs.is_empty());
    assert_eq!(kept.commitments, bundle.commitments);
    assert_eq!(kept.proofs, bundle.proofs);
}
