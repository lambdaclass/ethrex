//! EIP-8141 frame transactions reserve block gas per dimension.
//!
//! A frame transaction declares its execution and state budgets separately, so the
//! block reserves `execution_reservation` from its execution gas and the frames'
//! state budgets from its state gas (EIP-8037). Its `max_gas` sums the two and
//! measures no single dimension: a frame transaction whose dimensions each fit the
//! block belongs in it even when its `max_gas` is above the block gas limit.
//!
//! A block whose state gas runs low still has execution gas left, so the builder
//! keeps filling it with transactions that spend no state gas.

use std::{collections::BTreeMap, fs::File, io::BufReader, path::PathBuf, sync::Arc};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    payload::{BuildPayloadArgs, PayloadBuildResult, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::TX_MAX_GAS_LIMIT_AMSTERDAM,
    types::{
        APPROVE_EXECUTION_AND_PAYMENT, ELASTICITY_MULTIPLIER, Frame, FrameMode, FrameTransaction,
        Genesis, GenesisAccount, MempoolTransaction, Transaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    constants::TX_BASE_COST_AMSTERDAM,
    gas_cost::{STATE_BYTES_PER_NEW_ACCOUNT, cost_per_state_byte},
};
use ethrex_storage::{EngineType, Store};

/// Below `TX_MAX_GAS_LIMIT`, so the execution clamp does not hide the block limit.
const BLOCK_GAS_LIMIT: u64 = 1_000_000;
const SENDER: Address = H160([0xab; 20]);
const OTHER_SENDER: Address = H160([0xac; 20]);
const RECIPIENT: Address = H160([0x86; 20]);
const FACTORY: Address = H160([0xfa; 20]);
const GWEI: u64 = 1_000_000_000;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// `PUSH1 scope; PUSH1 0; PUSH1 0; APPROVE; STOP`: approves execution and payment.
fn approve_code() -> Bytes {
    Bytes::from(vec![
        0x60,
        APPROVE_EXECUTION_AND_PAYMENT,
        0x60,
        0x00,
        0x60,
        0x00,
        0xaa,
        0x00,
    ])
}

/// The longest runtime a CREATE can deploy within the block's state gas: the new
/// account's state gas plus `cost_per_state_byte` per deposited byte (EIP-8037).
/// The block's state gas left after it is below `cost_per_state_byte`.
fn state_filling_runtime_len() -> u16 {
    let cost_per_state_byte = cost_per_state_byte(BLOCK_GAS_LIMIT);
    let new_account_state_gas = STATE_BYTES_PER_NEW_ACCOUNT * cost_per_state_byte;
    u16::try_from((BLOCK_GAS_LIMIT - new_account_state_gas) / cost_per_state_byte)
        .expect("runtime length fits a PUSH2")
}

/// CREATEs a contract with `state_filling_runtime_len` zero bytes of runtime, from
/// the initcode `PUSH2 len; PUSH1 0; RETURN` held in the low 6 bytes of word 0.
fn factory_code() -> Bytes {
    let [len_high, len_low] = state_filling_runtime_len().to_be_bytes();
    Bytes::from(vec![
        0x65, 0x61, len_high, len_low, 0x60, 0x00, 0xf3, // PUSH6 initcode
        0x60, 0x00, 0x52, // PUSH1 0; MSTORE
        0x60, 0x06, // PUSH1 6: size
        0x60, 0x1a, // PUSH1 26: offset
        0x60, 0x00, // PUSH1 0: value
        0xf0, // CREATE
        0x00, // STOP
    ])
}

/// `l1-hegota.json` at `BLOCK_GAS_LIMIT`, with two funded senders that approve
/// their own transactions and the `factory_code` contract at `FACTORY`.
async fn setup_store() -> (Store, u64) {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-hegota.json"))
        .expect("open l1-hegota genesis");
    let mut genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1-hegota genesis");
    genesis.gas_limit = BLOCK_GAS_LIMIT;
    for sender in [SENDER, OTHER_SENDER] {
        genesis.alloc.insert(
            sender,
            GenesisAccount {
                code: approve_code(),
                storage: BTreeMap::new(),
                balance: U256::from(10u64).pow(U256::from(18u64)),
                nonce: 0,
            },
        );
    }
    genesis.alloc.insert(
        FACTORY,
        GenesisAccount {
            code: factory_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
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

fn blockchain(store: Store) -> Blockchain {
    Blockchain::new(
        store,
        BlockchainOptions {
            min_tip_wei: 0,
            ..Default::default()
        },
    )
}

/// `[VERIFY, SENDER]` from `sender`, its SENDER frame calling `target` and
/// holding `state_gas_limit`.
fn frame_tx(
    chain_id: u64,
    sender: Address,
    target: Address,
    state_gas_limit: u64,
) -> FrameTransaction {
    let mut tx = FrameTransaction {
        chain_id: U256::from(chain_id),
        nonce: 0,
        sender,
        frames: vec![
            Frame {
                mode: FrameMode::Verify as u8,
                flags: APPROVE_EXECUTION_AND_PAYMENT,
                target: sender,
                gas_limit: 10_000,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            },
            Frame {
                mode: FrameMode::Sender as u8,
                flags: 0,
                target,
                gas_limit: 50_000,
                state_gas_limit,
                value: U256::zero(),
                data: Bytes::new(),
            },
        ],
        max_priority_fee_per_gas: U256::from(GWEI),
        ..Default::default()
    };
    tx.max_fee = U256::from(10 * GWEI) * U256::from(tx.max_gas());
    tx
}

fn build_args(parent: &ethrex_common::types::BlockHeader) -> BuildPayloadArgs {
    BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: BLOCK_GAS_LIMIT,
    }
}

/// Straight into the pool, so the builder's own checks are the ones exercised.
fn add_to_pool(blockchain: &Blockchain, sender: Address, tx: &Transaction) {
    blockchain
        .mempool
        .add_transaction(
            tx.hash(&NativeCrypto),
            sender,
            MempoolTransaction::new(tx.clone(), sender).unwrap(),
            None,
            None,
        )
        .expect("pool the transaction");
}

/// Builds the block after genesis from `blockchain`'s pool.
fn build_from_pool(store: &Store, blockchain: &Blockchain) -> PayloadBuildResult {
    let parent = store.get_block_header(0).unwrap().unwrap();
    let payload = create_payload(&build_args(&parent), store, Bytes::new()).unwrap();
    assert_eq!(payload.header.gas_limit, BLOCK_GAS_LIMIT);
    blockchain.build_payload(payload).unwrap()
}

#[tokio::test]
async fn builder_includes_a_frame_tx_whose_dimensions_fit_though_its_max_gas_does_not() {
    let (store, chain_id) = setup_store().await;
    let blockchain = blockchain(store.clone());

    // The whole block's state gas in one frame, and an execution reservation far
    // below the block's execution gas: each dimension fits, their sum does not.
    let frame_tx = frame_tx(chain_id, SENDER, RECIPIENT, BLOCK_GAS_LIMIT);
    assert!(frame_tx.execution_reservation() <= BLOCK_GAS_LIMIT);
    assert_eq!(frame_tx.total_frame_state_gas(), BLOCK_GAS_LIMIT);
    assert!(frame_tx.max_gas() > BLOCK_GAS_LIMIT);
    assert!(frame_tx.max_gas() < TX_MAX_GAS_LIMIT_AMSTERDAM);

    // Straight into the pool, so the builder's own check is the one exercised.
    let tx = Transaction::FrameTransaction(frame_tx);
    blockchain
        .mempool
        .add_transaction(
            tx.hash(&NativeCrypto),
            SENDER,
            MempoolTransaction::new(tx.clone(), SENDER).unwrap(),
            None,
            None,
        )
        .expect("pool the transaction");

    let parent = store.get_block_header(0).unwrap().unwrap();
    let payload = create_payload(&build_args(&parent), &store, Bytes::new()).unwrap();
    assert_eq!(payload.header.gas_limit, BLOCK_GAS_LIMIT);
    let built = blockchain.build_payload(payload).unwrap();
    assert_eq!(built.payload.body.transactions, vec![tx]);
    assert!(
        built.receipts.iter().all(|receipt| receipt.succeeded),
        "the transaction must succeed: {:?}",
        built.receipts
    );

    // Execution accepts the block the builder made.
    let bal = Arc::new(built.block_access_list.expect("a Hegota block has a BAL"));
    let (other_store, _) = setup_store().await;
    self::blockchain(other_store)
        .add_block_pipeline(built.payload.clone(), Some(bal))
        .expect("pipeline import");
    let (other_store, _) = setup_store().await;
    self::blockchain(other_store)
        .add_block(built.payload)
        .expect("plain import");
}

#[tokio::test]
async fn builder_keeps_filling_execution_gas_once_state_gas_runs_low() {
    // The first transaction deploys a contract that takes all but a sliver of the
    // block's state gas; the second spends no state gas and, at a lower tip, comes
    // after it.
    let (store, chain_id) = setup_store().await;
    let fill_state =
        Transaction::FrameTransaction(frame_tx(chain_id, SENDER, FACTORY, BLOCK_GAS_LIMIT));
    let mut no_state = frame_tx(chain_id, OTHER_SENDER, RECIPIENT, 0);
    no_state.max_priority_fee_per_gas = U256::from(GWEI / 2);
    assert_eq!(no_state.total_frame_state_gas(), 0);
    let no_state = Transaction::FrameTransaction(no_state);

    // Alone, the first transaction leaves the fuller dimension less gas than any
    // transaction takes.
    let (alone_store, _) = setup_store().await;
    let alone = blockchain(alone_store.clone());
    add_to_pool(&alone, SENDER, &fill_state);
    let built_alone = build_from_pool(&alone_store, &alone);
    assert_eq!(
        built_alone.payload.body.transactions,
        vec![fill_state.clone()]
    );
    assert!(
        BLOCK_GAS_LIMIT - built_alone.payload.header.gas_used < TX_BASE_COST_AMSTERDAM,
        "the first transaction must leave under {TX_BASE_COST_AMSTERDAM} gas, block gas used {}",
        built_alone.payload.header.gas_used
    );

    // Its execution gas is far from full, so the second transaction still goes in.
    let blockchain = blockchain(store.clone());
    add_to_pool(&blockchain, SENDER, &fill_state);
    add_to_pool(&blockchain, OTHER_SENDER, &no_state);
    let built = build_from_pool(&store, &blockchain);
    assert_eq!(built.payload.body.transactions, vec![fill_state, no_state]);
    assert!(
        built.receipts.iter().all(|receipt| receipt.succeeded),
        "both transactions must succeed: {:?}",
        built.receipts
    );

    // Execution accepts the block the builder made.
    let bal = Arc::new(built.block_access_list.expect("a Hegota block has a BAL"));
    let (other_store, _) = setup_store().await;
    self::blockchain(other_store)
        .add_block_pipeline(built.payload.clone(), Some(bal))
        .expect("pipeline import");
    let (other_store, _) = setup_store().await;
    self::blockchain(other_store)
        .add_block(built.payload)
        .expect("plain import");
}
