//! EIP-8141 storage dependencies of pending frame transactions, from admission
//! through replacement and post-block revalidation.
//!
//! A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, sponsors a transaction: the
//! default code of its pay frame reads the account's key from its key slots, so
//! the pool records those slots as dependencies of the transaction. A block in
//! which the account rotates its key changes them, and revalidation evicts the
//! transaction, whose proof is for the old key.

use std::{collections::BTreeMap, fs::File, io::BufReader, path::PathBuf};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    mempool::StorageDependency,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        APPROVE_EXECUTION, APPROVE_EXECUTION_AND_PAYMENT, APPROVE_PAYMENT, Block, BlockHeader,
        DEFAULT_ACCOUNT, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Frame, FrameMode,
        FrameTransaction, Genesis, GenesisAccount, SET_KEY_SELECTOR, Transaction, key_slot,
        key_storage_words,
    },
};
use ethrex_storage::{EngineType, Store};

const GWEI: u64 = 1_000_000_000;
/// A contract verifier that accepts every claim: its code is `STOP`.
const ACCEPTING_VERIFIER: Address = Address::repeat_byte(0x7E);
const SENDER: Address = Address::repeat_byte(0x5E);
const KEYED_SPONSOR: Address = Address::repeat_byte(0x5B);
const OLD_KEY: [u8; 32] = [0x0A; 32];
const NEW_KEY: [u8; 32] = [0x0B; 32];

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// `PUSH1 scope; PUSH1 0; PUSH1 0; APPROVE; STOP`.
fn approve_code(scope: u8) -> Bytes {
    Bytes::from(vec![0x60, scope, 0x60, 0x00, 0x60, 0x00, 0xAA, 0x00])
}

/// The keyed sponsor: its indicator, `OLD_KEY` under the accepting verifier in
/// its key slots, and a balance for its own transaction and the one it sponsors.
fn keyed_sponsor() -> GenesisAccount {
    let mut indicator = vec![0xef, 0x01, 0x01];
    indicator.extend_from_slice(DEFAULT_ACCOUNT.as_bytes());
    let storage = key_storage_words(ACCEPTING_VERIFIER, &OLD_KEY)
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

/// `l1-hegota.json` with the sender, the keyed sponsor and the accepting verifier.
async fn setup_store() -> (Store, u64) {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-hegota.json"))
        .expect("open l1-hegota genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1-hegota genesis");
    genesis.alloc.insert(
        SENDER,
        GenesisAccount {
            code: approve_code(APPROVE_EXECUTION),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 0,
        },
    );
    genesis.alloc.insert(KEYED_SPONSOR, keyed_sponsor());
    genesis.alloc.insert(
        ACCEPTING_VERIFIER,
        GenesisAccount {
            code: Bytes::from_static(&[0x00]),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 0,
        },
    );
    let chain_id = genesis.config.chain_id;
    let mut store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
    store.add_initial_state(genesis).await.expect("genesis");
    (store, chain_id)
}

/// A proof frame at the accepting verifier claiming `key` over the 32-byte
/// signature hash, with an empty proof.
fn accepted_claim(key: &[u8]) -> Frame {
    let mut data = vec![u8::try_from(key.len()).unwrap(), 32];
    data.extend_from_slice(key);
    data.extend_from_slice(&[0u8; 32]);
    Frame {
        mode: u8::from(FrameMode::Proof),
        flags: 0,
        target: Some(ACCEPTING_VERIFIER),
        gas_limit: 5_000,
        state_gas_limit: 0,
        value: U256::zero(),
        data: Bytes::from(data),
    }
}

fn frame(mode: FrameMode, flags: u8, target: Address, gas_limit: u64, data: Bytes) -> Frame {
    Frame {
        mode: u8::from(mode),
        flags,
        target: Some(target),
        gas_limit,
        state_gas_limit: if mode == FrameMode::Verify {
            0
        } else {
            1_000_000
        },
        value: U256::zero(),
        data,
    }
}

fn frame_tx(chain_id: u64, sender: Address, frames: Vec<Frame>, fee: u64) -> Transaction {
    let mut tx = FrameTransaction {
        chain_id,
        nonce_keys: vec![],
        nonce: 0,
        sender,
        frames,
        max_priority_fee_per_gas: U256::from(fee),
        ..Default::default()
    };
    tx.max_fee = U256::from(10 * fee) * U256::from(tx.max_gas());
    Transaction::FrameTransaction(tx)
}

/// The sender's transaction, which the keyed sponsor pays for with `OLD_KEY`.
fn sponsored(chain_id: u64, fee: u64) -> Transaction {
    frame_tx(
        chain_id,
        SENDER,
        vec![
            accepted_claim(&OLD_KEY),
            frame(
                FrameMode::Verify,
                APPROVE_EXECUTION,
                SENDER,
                20_000,
                Bytes::new(),
            ),
            frame(
                FrameMode::Verify,
                APPROVE_PAYMENT,
                KEYED_SPONSOR,
                50_000,
                Bytes::new(),
            ),
        ],
        fee,
    )
}

/// The keyed sponsor's own transaction, which rotates its key to `NEW_KEY`.
fn rotation(chain_id: u64) -> Transaction {
    let data = [
        &[SET_KEY_SELECTOR][..],
        ACCEPTING_VERIFIER.as_bytes(),
        &NEW_KEY[..],
    ]
    .concat();
    frame_tx(
        chain_id,
        KEYED_SPONSOR,
        vec![
            accepted_claim(&OLD_KEY),
            accepted_claim(&NEW_KEY),
            frame(
                FrameMode::Verify,
                APPROVE_EXECUTION_AND_PAYMENT,
                KEYED_SPONSOR,
                50_000,
                Bytes::new(),
            ),
            frame(
                FrameMode::Sender,
                0,
                KEYED_SPONSOR,
                200_000,
                Bytes::from(data),
            ),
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
        address: KEYED_SPONSOR,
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

    // Admission records the sponsor's two key slots, and indexes the transaction
    // under each.
    let first = pool
        .add_transaction_to_pool(sponsored(chain_id, GWEI))
        .await
        .expect("a transaction the keyed sponsor pays for");
    assert_eq!(
        pool.mempool.frame_tx_storage_dependencies(&first).unwrap(),
        Some(vec![key_dependency(0), key_dependency(1)])
    );
    assert_eq!((readers(0), readers(1)), (vec![first], vec![first]));

    // A replacement takes the place of the transaction it replaces in the index.
    let replacement = pool
        .add_transaction_to_pool(sponsored(chain_id, 2 * GWEI))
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

    // A block in which the sponsor rotates its key changes both slots: the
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
