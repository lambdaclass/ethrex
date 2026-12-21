//! EIP-8141 storage dependencies of pending frame transactions, from admission
//! through replacement and post-block revalidation.
//!
//! A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, sends a transaction that pays
//! for itself: the default code of its `VERIFY` frame reads the account's key from
//! its key slots, so the pool records those slots as dependencies of the
//! transaction (EIP-8141 §Replacement and Eviction). Only the account's own
//! transaction can rotate its key, and a block that includes one also moves its
//! nonce: revalidation evicts the pending transaction, whose proof is for the old
//! key, and the index forgets it.

use std::{fs::File, io::BufReader, path::PathBuf};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    mempool::StorageDependency,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        APPROVE_EXECUTION_AND_PAYMENT, Block, BlockHeader, DEFAULT_ACCOUNT,
        DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, FRAME_TX_SECP256K1_VERIFIER, Frame,
        FrameMode, FrameTransaction, Genesis, GenesisAccount, SET_KEY_SELECTOR, Transaction,
        key_slot, key_storage_words,
    },
    utils::keccak,
};
use ethrex_storage::{EngineType, Store};
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};

const GWEI: u64 = 1_000_000_000;
const KEYED_SENDER: Address = Address::repeat_byte(0x5E);
const OLD_SECRET: [u8; 32] = [0x0A; 32];
const NEW_SECRET: [u8; 32] = [0x0B; 32];

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// The secp256k1 key of `secret`: its address, left-padded to 32 bytes.
fn key_of(secret: &[u8; 32]) -> H256 {
    let secret = SecretKey::from_slice(secret).unwrap();
    let public = PublicKey::from_secret_key(SECP256K1, &secret).serialize_uncompressed();
    H256::from(Address::from_slice(&keccak(&public[1..]).as_bytes()[12..]))
}

/// The keyed sender: its indicator, the secp256k1 key of `OLD_SECRET` in its key
/// slots, and a balance for its transactions.
fn keyed_sender() -> GenesisAccount {
    let mut indicator = vec![0xef, 0x01, 0x01];
    indicator.extend_from_slice(DEFAULT_ACCOUNT.as_bytes());
    let storage = key_storage_words(FRAME_TX_SECP256K1_VERIFIER, key_of(&OLD_SECRET).as_bytes())
        .expect("a 32-byte key")
        .into_iter()
        .enumerate()
        .map(|(index, word)| {
            (
                U256::from_big_endian(key_slot(index as u64).as_bytes()),
                U256::from_big_endian(word.as_bytes()),
            )
        })
        .collect();
    GenesisAccount {
        code: Bytes::from(indicator),
        storage,
        balance: U256::from(10u64).pow(U256::from(18u64)),
        nonce: 0,
    }
}

/// `l1-hegota.json` with the keyed sender.
async fn setup_store() -> (Store, u64) {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-hegota.json"))
        .expect("open l1-hegota genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1-hegota genesis");
    genesis.alloc.insert(KEYED_SENDER, keyed_sender());
    let chain_id = genesis.config.chain_id;
    let mut store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
    store.add_initial_state(genesis).await.expect("genesis");
    (store, chain_id)
}

/// A proof frame at the secp256k1 verifier claiming that the key of `secret`
/// signed the signature hash, its proof left empty until [`sign`].
fn claim_of(secret: &[u8; 32]) -> Frame {
    let mut data = vec![32u8, 32];
    data.extend_from_slice(key_of(secret).as_bytes());
    data.extend_from_slice(&[0u8; 32]);
    data.extend_from_slice(&[0u8; 65]);
    Frame {
        mode: u8::from(FrameMode::Proof),
        flags: 0,
        target: FRAME_TX_SECP256K1_VERIFIER,
        gas_limit: 3_100,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(data),
    }
}

fn frame(mode: FrameMode, flags: u8, gas_limit: u64, state_gas_limit: u64, data: Bytes) -> Frame {
    Frame {
        mode: u8::from(mode),
        flags,
        target: KEYED_SENDER,
        gas_limit,
        state_gas_limit,
        value: U256::zero(),
        data,
    }
}

/// A frame transaction of the keyed sender whose proof frames, the first ones,
/// claim the keys of `secrets` in order, each signed by its secret.
fn signed(chain_id: u64, secrets: &[[u8; 32]], body: Vec<Frame>, fee: u64) -> Transaction {
    let mut frames: Vec<Frame> = secrets.iter().map(claim_of).collect();
    frames.extend(body);
    let mut tx = FrameTransaction {
        chain_id: U256::from(chain_id),
        nonce_keys: vec![],
        nonce: 0,
        sender: KEYED_SENDER,
        frames,
        max_priority_fee_per_gas: U256::from(fee),
        ..Default::default()
    };
    tx.max_fee = U256::from(10 * fee) * U256::from(tx.max_gas());
    // The proofs are elided from the signature hash, so they are signed last.
    let hash = tx.compute_sig_hash().expect("well-formed claims");
    for (index, secret) in secrets.iter().enumerate() {
        let (recovery_id, signature) = SECP256K1
            .sign_ecdsa_recoverable(
                &Message::from_digest(hash.0),
                &SecretKey::from_slice(secret).unwrap(),
            )
            .serialize_compact();
        let mut proof = vec![u8::try_from(i32::from(recovery_id)).unwrap()];
        proof.extend_from_slice(&signature);
        tx.replace_proof(index, &proof).expect("a proof frame");
    }
    Transaction::FrameTransaction(tx)
}

/// The keyed sender's transaction, proving its current key, that pays for itself.
fn self_paying(chain_id: u64, fee: u64) -> Transaction {
    signed(
        chain_id,
        &[OLD_SECRET],
        vec![frame(
            FrameMode::Verify,
            APPROVE_EXECUTION_AND_PAYMENT,
            50_000,
            0,
            Bytes::new(),
        )],
        fee,
    )
}

/// The keyed sender's transaction that rotates its key to the key of `NEW_SECRET`,
/// proving both keys.
fn rotation(chain_id: u64) -> Transaction {
    let data = [
        &[SET_KEY_SELECTOR][..],
        FRAME_TX_SECP256K1_VERIFIER.as_bytes(),
        key_of(&NEW_SECRET).as_bytes(),
    ]
    .concat();
    signed(
        chain_id,
        &[OLD_SECRET, NEW_SECRET],
        vec![
            frame(
                FrameMode::Verify,
                APPROVE_EXECUTION_AND_PAYMENT,
                50_000,
                0,
                Bytes::new(),
            ),
            frame(FrameMode::Sender, 0, 200_000, 1_000_000, Bytes::from(data)),
        ],
        GWEI,
    )
}

/// Builds on `parent`, from a pool of its own, a block whose only transaction is
/// `tx`, and imports it. The transactions under test stay in the other pool.
async fn block_with(store: &Store, parent: &BlockHeader, tx: Transaction) -> Block {
    let builder = Blockchain::new(store.clone(), BlockchainOptions::default());
    builder
        .add_transaction_to_pool(tx)
        .await
        .expect("the transaction enters the builder's pool");
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(parent.number + 1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    let built = builder.build_payload(payload).unwrap();
    assert!(
        built.receipts.iter().all(|receipt| receipt.succeeded),
        "the block's transaction must succeed: {:?}",
        built.receipts
    );
    assert_eq!(built.payload.body.transactions.len(), 1);
    builder
        .add_block(built.payload.clone())
        .expect("the block imports");
    built.payload
}

fn key_dependency(index: u64) -> StorageDependency {
    StorageDependency {
        address: KEYED_SENDER,
        slot: key_slot(index),
    }
}

#[tokio::test]
async fn a_key_rotation_evicts_the_transactions_reading_the_key() {
    let (store, chain_id) = setup_store().await;
    let pool = Blockchain::new(store.clone(), BlockchainOptions::default());
    let readers = |index: u64| {
        pool.mempool
            .frame_txs_reading(key_dependency(index))
            .unwrap()
    };

    // Admission records the sender's two key slots, and indexes the transaction
    // under each.
    let first = pool
        .add_transaction_to_pool(self_paying(chain_id, GWEI))
        .await
        .expect("a keyed sender's transaction");
    assert_eq!(
        pool.mempool.frame_tx_storage_dependencies(&first).unwrap(),
        Some(vec![key_dependency(0), key_dependency(1)])
    );
    assert_eq!((readers(0), readers(1)), (vec![first], vec![first]));

    // A replacement takes the place of the transaction it replaces in the index.
    let replacement = pool
        .add_transaction_to_pool(self_paying(chain_id, 2 * GWEI))
        .await
        .expect("a fee bump");
    assert_ne!(replacement, first);
    assert_eq!(
        pool.mempool.frame_tx_storage_dependencies(&first).unwrap(),
        None
    );
    assert_eq!(
        (readers(0), readers(1)),
        (vec![replacement], vec![replacement])
    );

    // A block in which the sender rotates its key changes both slots: the
    // replacement no longer validates and is evicted, and the index forgets it.
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let block = block_with(&store, &genesis, rotation(chain_id)).await;
    pool.revalidate_frame_txs_after_block(&block).unwrap();
    assert!(
        pool.mempool
            .get_mempool_transaction_by_hash(replacement)
            .unwrap()
            .is_none(),
        "the transaction proving the old key stayed pending"
    );
    assert_eq!(
        pool.mempool
            .frame_tx_storage_dependencies(&replacement)
            .unwrap(),
        None
    );
    assert!(readers(0).is_empty() && readers(1).is_empty());
}
