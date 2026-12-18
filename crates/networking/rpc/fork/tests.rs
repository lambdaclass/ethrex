use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, H256, U256,
    types::{
        Block, BlockBody, BlockHeader, EIP1559Transaction, Genesis, GenesisAccount, Transaction,
        TxKind,
    },
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;
use serde_json::{Value, json, value::RawValue};
use tokio_util::sync::CancellationToken;

use super::{ForkSession, ForkSessionConfig, bind_fork_server, dispatch_fork_method};
use crate::utils::{RpcErr, RpcRequest, RpcRequestId};

fn addr(byte: u8) -> Address {
    Address::repeat_byte(byte)
}

fn slot_from_u64(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

fn slot_from_addr(a: Address) -> H256 {
    let mut bytes = [0u8; 32];
    bytes[12..32].copy_from_slice(a.as_bytes());
    H256::from(bytes)
}

/// Minimal EVM bytecode that returns `BLOCKHASH(calldataload(0))` as 32 bytes:
/// `PUSH1 0x00; CALLDATALOAD; BLOCKHASH; PUSH1 0x00; MSTORE; PUSH1 0x20; PUSH1 0x00; RETURN`
const BLOCKHASH_READER_CODE: &[u8] = &[
    0x60, 0x00, 0x35, 0x40, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
];

/// Minimal ERC-20-style token runtime bytecode:
/// - `calldatasize == 32`: `balanceOf(slot)` -> `SLOAD(calldataload(0))` returned as 32 bytes.
/// - `calldatasize == 64`: `transfer(to_slot = calldataload(0), amount = calldataload(32))`:
///   loads `from_bal = SLOAD(caller())`, reverts if `from_bal < amount`, stores updated balances
///   for `caller()` and `to`, and emits `LOG3(0, 32, TRANSFER_TOPIC, caller(), to)` with `amount`.
fn erc20_like_runtime_code() -> Vec<u8> {
    // 00: CALLDATASIZE (36)
    // 01: PUSH1 0x20 (60 20)
    // 03: EQ (14)
    // 04: PUSH1 0x10 (60 10)  -> balanceOf branch at offset 0x10
    // 06: JUMPI (57)
    // 07: PUSH1 0x1d (60 1d)  -> transfer branch at offset 0x1d
    // 09: JUMP (56)
    // 0a..0f: INVALID padding (6 bytes: fe fe fe fe fe fe)
    // 10: JUMPDEST (5b)       -- balanceOf(address)
    // 11: PUSH1 0x00 (60 00)
    // 13: CALLDATALOAD (35)
    // 14: SLOAD (54)
    // 15: PUSH1 0x00 (60 00)
    // 17: MSTORE (52)
    // 18: PUSH1 0x20 (60 20)
    // 1a: PUSH1 0x00 (60 00)
    // 1c: RETURN (f3)
    // 1d: JUMPDEST (5b)       -- transfer(to, amount)
    // 1e: CALLER (33)
    // 1f: SLOAD (54)          -- stack: [from_bal]
    // 20: PUSH1 0x20 (60 20)
    // 22: CALLDATALOAD (35)   -- stack: [amount, from_bal]
    // 23: DUP1 (80)           -- stack: [amount, amount, from_bal]
    // 24: DUP3 (82)           -- stack: [from_bal, amount, amount, from_bal]
    // 25: LT (10)             -- stack: [from_bal < amount, amount, from_bal]
    // 26: PUSH1 0x4b (60 4b)  -> revert at 0x4b
    // 28: JUMPI (57)          -- stack: [amount, from_bal]
    // 29: SWAP1 (90)          -- stack: [from_bal, amount]
    // 2a: DUP2 (81)           -- stack: [amount, from_bal, amount]
    // 2b: SWAP1 (90)          -- stack: [from_bal, amount, amount]
    // 2c: SUB (03)            -- stack: [from_bal - amount, amount]
    // 2d: CALLER (33)         -- stack: [caller, new_from_bal, amount]
    // 2e: SSTORE (55)         -- stack: [amount]
    // 2f: PUSH1 0x00 (60 00)
    // 31: CALLDATALOAD (35)   -- stack: [to, amount]
    // 32: DUP1 (80)           -- stack: [to, to, amount]
    // 33: SLOAD (54)          -- stack: [to_bal, to, amount]
    // 34: DUP3 (82)           -- stack: [amount, to_bal, to, amount]
    // 35: ADD (01)            -- stack: [to_bal + amount, to, amount]
    // 36: DUP2 (81)           -- stack: [to, to_bal + amount, to, amount]
    // 37: SSTORE (55)         -- stack: [to, amount]
    // 38: DUP2 (81)           -- stack: [amount, to, amount]
    // 39: PUSH1 0x00 (60 00)
    // 3b: MSTORE (52)         -- mem[0..32] = amount; stack: [to, amount]
    // 3c: CALLER (33)         -- stack: [caller, to, amount]
    // 3d: PUSH1 0xaa (60 aa)  -- topic0 = 0x00..aa; stack: [topic0, caller, to, amount]
    // 3f: PUSH1 0x20 (60 20)
    // 41: PUSH1 0x00 (60 00)
    // 43: LOG3 (a3)           -- pops offset(0), size(32), topic0(0xaa), topic1(caller), topic2(to)
    // 44: POP (50)            -- pop amount
    // 45: PUSH1 0x00 (60 00)
    // 47: PUSH1 0x00 (60 00)
    // 49: RETURN (f3)
    // 4a: STOP (00)
    // 4b: JUMPDEST (5b)       -- revert
    // 4c: PUSH1 0x00 (60 00)
    // 4e: PUSH1 0x00 (60 00)
    // 50: REVERT (fd)
    vec![
        0x36, 0x60, 0x20, 0x14, 0x60, 0x10, 0x57, 0x60, 0x1d, 0x56, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe,
        0xfe, 0x5b, 0x60, 0x00, 0x35, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3, 0x5b,
        0x33, 0x54, 0x60, 0x20, 0x35, 0x80, 0x82, 0x10, 0x60, 0x4b, 0x57, 0x90, 0x81, 0x90, 0x03,
        0x33, 0x55, 0x60, 0x00, 0x35, 0x80, 0x54, 0x82, 0x01, 0x81, 0x55, 0x81, 0x60, 0x00, 0x52,
        0x33, 0x60, 0xaa, 0x60, 0x20, 0x60, 0x00, 0xa3, 0x50, 0x60, 0x00, 0x60, 0x00, 0xf3, 0x00,
        0x5b, 0x60, 0x00, 0x60, 0x00, 0xfd,
    ]
}

async fn make_test_store_and_blockchain() -> (Store, Arc<Blockchain>) {
    let mut genesis = Genesis::default();
    genesis.config.chain_id = 1;
    genesis.config.london_block = Some(0);
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = Some(0);
    genesis.gas_limit = 30_000_000;
    genesis.timestamp = 1_700_000_000;
    genesis.base_fee_per_gas = Some(1_000_000_000);
    genesis.alloc.insert(
        addr(0x11),
        GenesisAccount {
            code: Bytes::new(),
            storage: [(U256::from(1), U256::from(42))].into_iter().collect(),
            balance: U256::from(10u64) * U256::exp10(18),
            nonce: 3,
        },
    );
    genesis.alloc.insert(
        addr(0x22),
        GenesisAccount {
            code: Bytes::from_static(BLOCKHASH_READER_CODE),
            storage: Default::default(),
            balance: U256::zero(),
            nonce: 1,
        },
    );

    let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(genesis)
        .await
        .expect("init genesis");
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    (store, blockchain)
}

fn rpc_params(values: Vec<Value>) -> Option<Vec<Box<RawValue>>> {
    Some(
        values
            .into_iter()
            .map(|v| RawValue::from_string(v.to_string()).expect("raw json"))
            .collect(),
    )
}

fn call_rpc(session: &mut ForkSession, method: &str, params: Vec<Value>) -> Value {
    let raw = if params.is_empty() {
        None
    } else {
        rpc_params(params)
    };
    dispatch_fork_method(session, method, &raw)
        .unwrap_or_else(|e| panic!("fork RPC {method} failed: {e}"))
}

fn call_rpc_err(session: &mut ForkSession, method: &str, params: Vec<Value>) -> RpcErr {
    let raw = if params.is_empty() {
        None
    } else {
        rpc_params(params)
    };
    dispatch_fork_method(session, method, &raw)
        .expect_err(&format!("expected fork RPC {method} to fail"))
}

#[tokio::test]
async fn fork_creation_and_snapshot_revert_latency_under_50ms() {
    let (store, blockchain) = make_test_store_and_blockchain().await;

    let create_start = Instant::now();
    let mut session =
        ForkSession::new(store, blockchain, ForkSessionConfig::default()).expect("create fork");
    let create_elapsed = create_start.elapsed();

    let snap_start = Instant::now();
    let snap_id = session.snapshot().expect("snapshot");
    let snap_elapsed = snap_start.elapsed();

    session
        .set_balance(addr(0xaa), U256::from(123_456_789u64))
        .expect("set balance");
    session.mine_blocks(5, None, None).expect("mine 5");

    let revert_start = Instant::now();
    assert!(session.revert(snap_id));
    let revert_elapsed = revert_start.elapsed();

    println!(
        "fork latency: create={:?} snapshot={:?} revert={:?}",
        create_elapsed, snap_elapsed, revert_elapsed
    );
    assert!(
        create_elapsed.as_millis() < 50,
        "fork creation took {:?}, expected < 50 ms",
        create_elapsed
    );
    assert!(
        snap_elapsed.as_millis() < 50,
        "evm_snapshot took {:?}, expected < 50 ms",
        snap_elapsed
    );
    assert!(
        revert_elapsed.as_millis() < 50,
        "evm_revert took {:?}, expected < 50 ms",
        revert_elapsed
    );
    assert_eq!(session.block_number(), 0);
}

#[tokio::test]
async fn fork_impersonated_eth_and_erc20_transfer_with_receipts_and_logs() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session =
        ForkSession::new(store, blockchain, ForkSessionConfig::default()).expect("create fork");

    let whale = addr(0x55);
    let recipient = addr(0x66);
    let token = addr(0x77);

    // Install ERC-20-like contract bytecode + seed whale balance = 1_000_000.
    let token_code_hex = format!("0x{}", hex::encode(erc20_like_runtime_code()));
    call_rpc(
        &mut session,
        "anvil_setCode",
        vec![json!(format!("{token:#x}")), json!(token_code_hex)],
    );
    call_rpc(
        &mut session,
        "anvil_setStorageAt",
        vec![
            json!(format!("{token:#x}")),
            json!(format!("{:#x}", slot_from_addr(whale))),
            json!("0xf4240"), // 1_000_000
        ],
    );
    call_rpc(
        &mut session,
        "anvil_setBalance",
        vec![
            json!(format!("{whale:#x}")),
            json!("0x8ac7230489e80000"), // 10 ETH
        ],
    );

    // Unimpersonated eth_sendTransaction must be rejected.
    let denied = dispatch_fork_method(
        &mut session,
        "eth_sendTransaction",
        &rpc_params(vec![json!({
            "from": format!("{whale:#x}"),
            "to": format!("{recipient:#x}"),
            "value": "0xde0b6b3a7640000"
        })]),
    );
    assert!(denied.is_err(), "unimpersonated sender must fail");

    // Impersonate whale and send 1 ETH directly.
    call_rpc(
        &mut session,
        "anvil_impersonateAccount",
        vec![json!(format!("{whale:#x}"))],
    );
    let eth_tx_hash = call_rpc(
        &mut session,
        "eth_sendTransaction",
        vec![json!({
            "from": format!("{whale:#x}"),
            "to": format!("{recipient:#x}"),
            "value": "0xde0b6b3a7640000"
        })],
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{recipient:#x}")), json!("latest")]
        ),
        json!("0xde0b6b3a7640000")
    );
    let eth_receipt = call_rpc(&mut session, "eth_getTransactionReceipt", vec![eth_tx_hash]);
    assert_eq!(eth_receipt["status"], json!("0x1"));
    assert_eq!(eth_receipt["from"], json!(format!("{whale:#x}")));

    // Call token.transfer(recipient, 250_000) from impersonated whale.
    let mut transfer_calldata = Vec::with_capacity(64);
    transfer_calldata.extend_from_slice(slot_from_addr(recipient).as_bytes());
    let amt_bytes = U256::from(250_000u64).to_big_endian();
    transfer_calldata.extend_from_slice(&amt_bytes);

    let est_gas = call_rpc(
        &mut session,
        "eth_estimateGas",
        vec![json!({
            "from": format!("{whale:#x}"),
            "to": format!("{token:#x}"),
            "data": format!("0x{}", hex::encode(&transfer_calldata))
        })],
    );
    let est_gas_u64 = u64::from_str_radix(
        est_gas.as_str().expect("hex gas").trim_start_matches("0x"),
        16,
    )
    .expect("parse gas");
    assert!(est_gas_u64 >= 21_000);

    let token_tx_hash = call_rpc(
        &mut session,
        "eth_sendTransaction",
        vec![json!({
            "from": format!("{whale:#x}"),
            "to": format!("{token:#x}"),
            "data": format!("0x{}", hex::encode(&transfer_calldata))
        })],
    );
    let token_receipt = call_rpc(
        &mut session,
        "eth_getTransactionReceipt",
        vec![token_tx_hash.clone()],
    );
    assert_eq!(token_receipt["status"], json!("0x1"));
    assert_eq!(token_receipt["logs"].as_array().expect("logs").len(), 1);
    let topic0 = format!("{:#x}", slot_from_u64(0xaa));
    assert_eq!(token_receipt["logs"][0]["topics"][0], json!(topic0));

    // Verify eth_getLogs finds the Transfer log on the fork branch.
    let logs = call_rpc(
        &mut session,
        "eth_getLogs",
        vec![json!({
            "fromBlock": "0x0",
            "toBlock": "latest",
            "address": format!("{token:#x}"),
            "topics": [topic0]
        })],
    );
    let logs_arr = logs.as_array().expect("logs array");
    assert_eq!(logs_arr.len(), 1);
    assert_eq!(logs_arr[0]["transactionHash"], token_tx_hash);

    // Verify eth_call balanceOf(whale) == 750_000 and balanceOf(recipient) == 250_000.
    let whale_bal_out = call_rpc(
        &mut session,
        "eth_call",
        vec![json!({
            "to": format!("{token:#x}"),
            "data": format!("0x{}", hex::encode(slot_from_addr(whale).as_bytes()))
        })],
    );
    let recip_bal_out = call_rpc(
        &mut session,
        "eth_call",
        vec![json!({
            "to": format!("{token:#x}"),
            "data": format!("0x{}", hex::encode(slot_from_addr(recipient).as_bytes()))
        })],
    );
    assert_eq!(
        U256::from_str_radix(
            whale_bal_out
                .as_str()
                .expect("str")
                .trim_start_matches("0x"),
            16
        )
        .expect("u256"),
        U256::from(750_000u64)
    );
    assert_eq!(
        U256::from_str_radix(
            recip_bal_out
                .as_str()
                .expect("str")
                .trim_start_matches("0x"),
            16
        )
        .expect("u256"),
        U256::from(250_000u64)
    );

    // Stop impersonating -> subsequent eth_sendTransaction fails again.
    call_rpc(
        &mut session,
        "anvil_stopImpersonatingAccount",
        vec![json!(format!("{whale:#x}"))],
    );
    let denied_again = dispatch_fork_method(
        &mut session,
        "eth_sendTransaction",
        &rpc_params(vec![json!({
            "from": format!("{whale:#x}"),
            "to": format!("{recipient:#x}"),
            "value": "0x1"
        })]),
    );
    assert!(denied_again.is_err());
}

#[tokio::test]
async fn fork_hardhat_aliases_state_overrides_and_auto_impersonate() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session =
        ForkSession::new(store, blockchain, ForkSessionConfig::default()).expect("create fork");

    let target = addr(0x33);
    let peer = addr(0x44);

    call_rpc(
        &mut session,
        "hardhat_setBalance",
        vec![json!(format!("{target:#x}")), json!("0x1bc16d674ec80000")],
    );
    call_rpc(
        &mut session,
        "hardhat_setNonce",
        vec![json!(format!("{target:#x}")), json!("0x7")],
    );
    call_rpc(
        &mut session,
        "hardhat_setCode",
        vec![json!(format!("{peer:#x}")), json!("0x600160005260206000f3")],
    );
    call_rpc(
        &mut session,
        "hardhat_setStorageAt",
        vec![
            json!(format!("{peer:#x}")),
            json!("0x5"),
            json!("0xdeadbeef"),
        ],
    );

    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{target:#x}")), json!("latest")]
        ),
        json!("0x1bc16d674ec80000")
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getTransactionCount",
            vec![json!(format!("{target:#x}")), json!("latest")]
        ),
        json!("0x7")
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getCode",
            vec![json!(format!("{peer:#x}")), json!("latest")]
        ),
        json!("0x600160005260206000f3")
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getStorageAt",
            vec![json!(format!("{peer:#x}")), json!("0x5"), json!("latest")]
        ),
        json!(format!("{:#x}", slot_from_u64(0xdeadbeef)))
    );

    // hardhat_impersonateAccount + hardhat_stopImpersonatingAccount + hardhat_mine
    call_rpc(
        &mut session,
        "hardhat_impersonateAccount",
        vec![json!(format!("{target:#x}"))],
    );
    call_rpc(
        &mut session,
        "eth_sendTransaction",
        vec![json!({
            "from": format!("{target:#x}"),
            "to": format!("{peer:#x}"),
            "value": "0x0"
        })],
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getTransactionCount",
            vec![json!(format!("{target:#x}")), json!("latest")]
        ),
        json!("0x8")
    );
    call_rpc(
        &mut session,
        "hardhat_stopImpersonatingAccount",
        vec![json!(format!("{target:#x}"))],
    );

    // anvil_autoImpersonateAccount enables arbitrary sender without explicit impersonation.
    call_rpc(
        &mut session,
        "anvil_autoImpersonateAccount",
        vec![json!(true)],
    );
    call_rpc(
        &mut session,
        "eth_sendTransaction",
        vec![json!({
            "from": format!("{target:#x}"),
            "to": format!("{peer:#x}"),
            "value": "0x0"
        })],
    );
    assert_eq!(session.block_number(), 2);

    call_rpc(
        &mut session,
        "hardhat_mine",
        vec![json!("0x3"), json!("0x1e")],
    );
    assert_eq!(session.block_number(), 5);

    call_rpc(&mut session, "hardhat_reset", vec![]);
    assert_eq!(session.block_number(), 0);
}

#[tokio::test]
async fn fork_time_control_multi_block_mining_and_blockhash_boundary() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let genesis_hash = store
        .get_block_header(0)
        .expect("header 0")
        .expect("some")
        .hash();
    let mut session =
        ForkSession::new(store, blockchain, ForkSessionConfig::default()).expect("create fork");

    // evm_increaseTime + evm_mine
    call_rpc(&mut session, "evm_increaseTime", vec![json!(3600)]);
    call_rpc(&mut session, "evm_mine", vec![]);
    assert_eq!(session.block_number(), 1);
    assert_eq!(session.head_header().timestamp, 1_700_003_600);

    // evm_setNextBlockTimestamp rejects non-increasing timestamp and accepts valid future timestamp.
    let bad_ts = dispatch_fork_method(
        &mut session,
        "evm_setNextBlockTimestamp",
        &rpc_params(vec![json!(1_700_003_600)]),
    );
    assert!(bad_ts.is_err());
    call_rpc(
        &mut session,
        "evm_setNextBlockTimestamp",
        vec![json!(1_700_010_000)],
    );
    call_rpc(&mut session, "evm_mine", vec![]);
    assert_eq!(session.block_number(), 2);
    assert_eq!(session.head_header().timestamp, 1_700_010_000);

    // Mine 4 blocks spaced by 60 seconds.
    call_rpc(
        &mut session,
        "evm_mine",
        vec![json!({ "blocks": 4, "interval": 60 })],
    );
    assert_eq!(session.block_number(), 6);
    assert_eq!(session.head_header().timestamp, 1_700_010_240);

    // Verify BLOCKHASH opcode at block 6 sees both canonical block 0 AND synthetic block 3!
    let reader = addr(0x22);
    let block3_hash = call_rpc(
        &mut session,
        "eth_getBlockByNumber",
        vec![json!("0x3"), json!(false)],
    )["hash"]
        .as_str()
        .expect("hash")
        .to_string();

    let bh0 = call_rpc(
        &mut session,
        "eth_call",
        vec![json!({
            "to": format!("{reader:#x}"),
            "data": format!("{:#x}", slot_from_u64(0))
        })],
    );
    assert_eq!(bh0, json!(format!("{genesis_hash:#x}")));

    let bh3 = call_rpc(
        &mut session,
        "eth_call",
        vec![json!({
            "to": format!("{reader:#x}"),
            "data": format!("{:#x}", slot_from_u64(3))
        })],
    );
    assert_eq!(bh3, json!(block3_hash));
}

#[tokio::test]
async fn fork_nested_snapshots_and_reset_after_canonical_advance() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig::default(),
    )
    .expect("create fork");

    let s1 = call_rpc(&mut session, "evm_snapshot", vec![]);
    call_rpc(
        &mut session,
        "anvil_setBalance",
        vec![json!(format!("{:#x}", addr(0x91))), json!("0x100")],
    );
    call_rpc(&mut session, "evm_mine", vec![]);

    let s2 = call_rpc(&mut session, "evm_snapshot", vec![]);
    call_rpc(
        &mut session,
        "anvil_setBalance",
        vec![json!(format!("{:#x}", addr(0x91))), json!("0x200")],
    );
    call_rpc(&mut session, "evm_mine", vec![]);

    let s3 = call_rpc(&mut session, "evm_snapshot", vec![]);
    call_rpc(&mut session, "evm_mine", vec![]);
    assert_eq!(session.block_number(), 3);

    // Reverting s2 restores block 1 and invalidates s3.
    assert_eq!(call_rpc(&mut session, "evm_revert", vec![s2]), json!(true));
    assert_eq!(session.block_number(), 1);
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{:#x}", addr(0x91))), json!("latest")]
        ),
        json!("0x100")
    );
    assert_eq!(call_rpc(&mut session, "evm_revert", vec![s3]), json!(false));

    // Reverting s1 restores block 0.
    assert_eq!(call_rpc(&mut session, "evm_revert", vec![s1]), json!(true));
    assert_eq!(session.block_number(), 0);
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{:#x}", addr(0x91))), json!("latest")]
        ),
        json!("0x0")
    );

    // Advance canonical store to block 1 while fork stays pinned at block 0.
    let parent = store.get_block_header(0).expect("h0").expect("some");
    let canonical_b1_header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: parent.ommers_hash,
        coinbase: parent.coinbase,
        state_root: parent.state_root,
        transactions_root: parent.transactions_root,
        receipts_root: parent.receipts_root,
        number: 1,
        gas_limit: parent.gas_limit,
        timestamp: parent.timestamp + 12,
        base_fee_per_gas: parent.base_fee_per_gas,
        withdrawals_root: parent.withdrawals_root,
        blob_gas_used: parent.blob_gas_used,
        excess_blob_gas: parent.excess_blob_gas,
        parent_beacon_block_root: parent.parent_beacon_block_root,
        ..Default::default()
    };
    let canonical_b1_hash = canonical_b1_header.hash();
    store
        .add_block(Block::new(canonical_b1_header, BlockBody::default()))
        .await
        .expect("add canonical b1");
    store
        .forkchoice_update(Vec::new(), 1, canonical_b1_hash, None, None)
        .await
        .expect("fcu canonical b1");

    // Active fork still sits at block 0 and does not leak canonical block 1.
    assert_eq!(session.block_number(), 0);
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBlockByNumber",
            vec![json!("0x1"), json!(false)]
        ),
        Value::Null
    );

    // anvil_reset re-pins cleanly to the new canonical head (block 1).
    call_rpc(&mut session, "anvil_reset", vec![]);
    assert_eq!(session.fork_base_number(), 1);
    assert_eq!(session.block_number(), 1);
    assert_eq!(session.fork_base_hash(), canonical_b1_hash);
}

#[tokio::test]
async fn fork_signed_raw_tx_never_enters_canonical_mempool() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig::default(),
    )
    .expect("create fork");

    let secret = SecretKey::from_byte_array(&[0x42; 32]).expect("secret key");
    let pubkey = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &secret)
        .serialize_uncompressed();
    let sender = Address::from_slice(&NativeCrypto.keccak256(&pubkey[1..])[12..]);
    let recipient = addr(0x88);

    // Fund sender on the fork branch ONLY.
    session
        .set_balance(sender, U256::from(5u64) * U256::exp10(18))
        .expect("fund sender");

    let mut eip1559 = EIP1559Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: 1_000_000_000,
        max_fee_per_gas: 2_000_000_000,
        gas_limit: 21_000,
        to: TxKind::Call(recipient),
        value: U256::from(1u64) * U256::exp10(18),
        data: Bytes::new(),
        access_list: Vec::new(),
        ..Default::default()
    };
    let unsigned = Transaction::EIP1559Transaction(eip1559.clone());
    let (payload, _) = unsigned
        .signing_payload()
        .expect("signing payload")
        .expect("some payload");
    let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
    let (rec_id, sig) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&msg, &secret)
        .serialize_compact();
    eip1559.signature_r = U256::from_big_endian(&sig[..32]);
    eip1559.signature_s = U256::from_big_endian(&sig[32..]);
    eip1559.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
    let mut raw = vec![0x02u8];
    raw.extend_from_slice(&eip1559.encode_to_vec());
    let raw_hex = format!("0x{}", hex::encode(&raw));

    let tx_hash = call_rpc(&mut session, "eth_sendRawTransaction", vec![json!(raw_hex)]);
    let receipt = call_rpc(&mut session, "eth_getTransactionReceipt", vec![tx_hash]);
    assert_eq!(receipt["status"], json!("0x1"));
    assert_eq!(receipt["from"], json!(format!("{sender:#x}")));
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{recipient:#x}")), json!("latest")]
        ),
        json!("0xde0b6b3a7640000")
    );

    // Canonical mempool and canonical store must remain 100% untouched.
    assert_eq!(
        blockchain.mempool.content().expect("mempool content").len(),
        0
    );
    assert_eq!(store.get_latest_block_number().expect("latest"), 0);
}

#[tokio::test]
async fn fork_strict_zero_mutation_canonical_isolation_proof() {
    let (store, blockchain) = make_test_store_and_blockchain().await;

    // Capture exact canonical ground truth BEFORE heavy fork activity.
    let canon_num_before = store.get_latest_block_number().expect("latest num");
    let canon_header_before = store
        .get_block_header(canon_num_before)
        .expect("header")
        .expect("some");
    let canon_root_before = canon_header_before.state_root;
    let canon_acct_11_before = store
        .get_account_state_by_root(canon_root_before, addr(0x11))
        .expect("acct 11");
    let canon_slot_11_before = store
        .get_storage_at_root(canon_root_before, addr(0x11), slot_from_u64(1))
        .expect("slot 11");
    let canon_acct_22_before = store
        .get_account_state_by_root(canon_root_before, addr(0x22))
        .expect("acct 22");

    let mut session = ForkSession::new(
        store.clone(),
        blockchain,
        ForkSessionConfig {
            auto_impersonate: true,
            ..Default::default()
        },
    )
    .expect("create fork");

    // Hammer the fork session with 100+ mutations, mines, snapshots, reverts, and resets.
    let snap = session.snapshot().expect("snap");
    for i in 0u64..80 {
        let a = addr((i % 200) as u8 + 1);
        session
            .set_balance(a, U256::from(100u64 + i) * U256::exp10(18))
            .expect("set balance");
        session
            .set_storage_at(addr(0x11), slot_from_u64(1), U256::from(9999 + i))
            .expect("set storage");
        session.set_nonce(addr(0x11), 500 + i).expect("set nonce");
        if i % 10 == 0 {
            session
                .set_code(
                    addr(0x22),
                    Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]),
                )
                .expect("set code");
        }
        session.mine_blocks(1, None, None).expect("mine 1");
    }
    assert_eq!(session.block_number(), 80);
    assert_ne!(session.current_state_root(), canon_root_before);
    assert!(session.revert(snap));
    assert_eq!(session.current_state_root(), canon_root_before);
    session.reset(None).expect("reset");

    // Verify canonical Store is 100% bit-identical after all fork operations.
    assert_eq!(
        store.get_latest_block_number().expect("latest"),
        canon_num_before
    );
    let canon_header_after = store
        .get_block_header(canon_num_before)
        .expect("header after")
        .expect("some");
    assert_eq!(canon_header_after.hash(), canon_header_before.hash());
    assert_eq!(canon_header_after.state_root, canon_root_before);
    assert_eq!(
        store
            .get_account_state_by_root(canon_root_before, addr(0x11))
            .expect("acct 11 after"),
        canon_acct_11_before
    );
    assert_eq!(
        store
            .get_storage_at_root(canon_root_before, addr(0x11), slot_from_u64(1))
            .expect("slot 11 after"),
        canon_slot_11_before
    );
    assert_eq!(
        store
            .get_account_state_by_root(canon_root_before, addr(0x22))
            .expect("acct 22 after"),
        canon_acct_22_before
    );
}

#[tokio::test]
async fn fork_http_server_end_to_end_single_and_batch_rpc() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let cancel = CancellationToken::new();
    let bound = bind_fork_server(
        "127.0.0.1:0".parse().expect("addr"),
        store.clone(),
        blockchain,
        ForkSessionConfig::default(),
        cancel.clone(),
    )
    .await
    .expect("bind fork server");
    let url = format!("http://{}", bound.local_addr());
    let server_task = tokio::spawn(bound.serve());

    let client = reqwest::Client::new();

    // Single JSON-RPC request: eth_chainId
    let resp: Value = client
        .post(&url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_chainId",
            "params": []
        }))
        .send()
        .await
        .expect("http send")
        .json()
        .await
        .expect("json");
    assert_eq!(resp["result"], json!("0x1"));

    // Batch JSON-RPC request: setBalance -> mine -> getBalance -> blockNumber
    let target = format!("{:#x}", addr(0xcc));
    let batch_resp: Value = client
        .post(&url)
        .json(&json!([
            { "jsonrpc": "2.0", "id": 1, "method": "anvil_setBalance", "params": [target, "0x1234"] },
            { "jsonrpc": "2.0", "id": 2, "method": "evm_mine", "params": [] },
            { "jsonrpc": "2.0", "id": 3, "method": "eth_getBalance", "params": [target, "latest"] },
            { "jsonrpc": "2.0", "id": 4, "method": "eth_blockNumber", "params": [] }
        ]))
        .send()
        .await
        .expect("batch send")
        .json()
        .await
        .expect("batch json");
    let arr = batch_resp.as_array().expect("batch array");
    assert_eq!(arr.len(), 4);
    assert_eq!(arr[0]["result"], Value::Null);
    assert_eq!(arr[1]["result"], json!("0x0"));
    assert_eq!(arr[2]["result"], json!("0x1234"));
    assert_eq!(arr[3]["result"], json!("0x1"));

    // Canonical store still at block 0.
    assert_eq!(store.get_latest_block_number().expect("latest"), 0);

    cancel.cancel();
    server_task.await.expect("join").expect("clean shutdown");
}

#[tokio::test]
async fn fork_dispatch_request_via_rpc_state_helper() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let state =
        super::ForkRpcState::new(store, blockchain, ForkSessionConfig::default()).expect("state");
    let res = state
        .dispatch_request(RpcRequest {
            id: RpcRequestId::Number(1),
            jsonrpc: "2.0".to_string(),
            method: "net_version".to_string(),
            params: None,
        })
        .await
        .expect("net_version");
    assert_eq!(res, json!("1"));
}

/// Write-counting `StorageBackend` wrapper proving fork reads (including legacy pre-bitmap
/// bytecode rows and missing `ACCOUNT_CODE_METADATA` entries) perform ZERO `begin_write()`
/// mutations on the canonical backend.
#[derive(Debug)]
struct WriteCountingBackend {
    inner: Arc<dyn ethrex_storage::api::StorageBackend>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

impl ethrex_storage::api::StorageBackend for WriteCountingBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), ethrex_storage::error::StoreError> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.clear_table(table)
    }

    fn begin_read(
        &self,
    ) -> Result<Arc<dyn ethrex_storage::api::StorageReadView>, ethrex_storage::error::StoreError>
    {
        self.inner.begin_read()
    }

    fn begin_snapshot_read(
        &self,
    ) -> Result<Arc<dyn ethrex_storage::api::StorageReadView>, ethrex_storage::error::StoreError>
    {
        self.inner.begin_snapshot_read()
    }

    fn begin_write(
        &self,
    ) -> Result<
        Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>,
        ethrex_storage::error::StoreError,
    > {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.begin_write()
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<
        Box<dyn ethrex_storage::api::StorageLockedView + 'static>,
        ethrex_storage::error::StoreError,
    > {
        self.inner.begin_locked(table_name)
    }

    fn create_checkpoint(
        &self,
        path: &std::path::Path,
    ) -> Result<(), ethrex_storage::error::StoreError> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.create_checkpoint(path)
    }
}

#[tokio::test]
async fn fork_code_and_metadata_reads_never_write_canonical_backend() {
    use ethrex_storage::api::tables::{ACCOUNT_CODE_METADATA, ACCOUNT_CODES};
    use ethrex_storage::backend::in_memory::InMemoryBackend;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let raw_backend: Arc<dyn ethrex_storage::api::StorageBackend> =
        Arc::new(InMemoryBackend::open().expect("in-memory backend"));
    let write_count = Arc::new(AtomicUsize::new(0));
    let counting = Arc::new(WriteCountingBackend {
        inner: Arc::clone(&raw_backend),
        writes: Arc::clone(&write_count),
    });

    // Contract that executes EXTCODESIZE(0x22) and returns it (32 bytes), exercising both
    // `get_code_metadata` (EXTCODESIZE) and `get_account_code` (CALL/execution).
    // PUSH20 0x2222...22; EXTCODESIZE; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN
    let mut probe_code = vec![0x73]; // PUSH20
    probe_code.extend_from_slice(&[0x22; 20]);
    probe_code.extend_from_slice(&[0x3b, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);

    let mut genesis = Genesis::default();
    genesis.config.chain_id = 1;
    genesis.config.london_block = Some(0);
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = Some(0);
    genesis.gas_limit = 30_000_000;
    genesis.timestamp = 1_700_000_000;
    genesis.base_fee_per_gas = Some(1_000_000_000);
    genesis.alloc.insert(
        addr(0x22),
        GenesisAccount {
            code: Bytes::from_static(BLOCKHASH_READER_CODE),
            storage: Default::default(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        addr(0x23),
        GenesisAccount {
            code: Bytes::from(probe_code),
            storage: Default::default(),
            balance: U256::zero(),
            nonce: 1,
        },
    );

    let mut store = Store::from_backend_for_test(counting, "").expect("counting store");
    store
        .add_initial_state(genesis)
        .await
        .expect("init genesis");

    // Overwrite 0x22's code row with a legacy (pre-bitmap RLP bytes + RLP list) row and delete its
    // metadata row directly on the underlying backend to simulate a legacy DB row that would
    // trigger both jumpdest backfill and metadata backfill on ordinary `Store::get_account_code`
    // / `Store::get_code_metadata`.
    let code_hash_22 = H256::from(NativeCrypto.keccak256(BLOCKHASH_READER_CODE));
    let mut legacy_row = Bytes::from_static(BLOCKHASH_READER_CODE).encode_to_vec();
    legacy_row.extend_from_slice(&Vec::<u64>::new().encode_to_vec());
    let mut legacy_tx = raw_backend.begin_write().expect("legacy write");
    legacy_tx
        .put(ACCOUNT_CODES, code_hash_22.as_bytes(), &legacy_row)
        .expect("put legacy code");
    legacy_tx
        .delete(ACCOUNT_CODE_METADATA, code_hash_22.as_bytes())
        .expect("delete metadata");
    legacy_tx.commit().expect("commit legacy row");

    // Open a fresh Store over the same counting backend so in-memory caches start completely cold.
    let counting2 = Arc::new(WriteCountingBackend {
        inner: Arc::clone(&raw_backend),
        writes: Arc::clone(&write_count),
    });
    let cold_store = Store::from_backend_for_test(counting2, "").expect("cold store");
    cold_store.load_initial_state().await.expect("load initial");
    let blockchain = Arc::new(Blockchain::default_with_store(cold_store.clone()));

    // Reset write counter and run fork code + metadata reads + EVM execution.
    write_count.store(0, Ordering::SeqCst);
    let mut session =
        ForkSession::new(cold_store, blockchain, ForkSessionConfig::default()).expect("fork");

    // 1. eth_getCode on legacy code row.
    let got_code = call_rpc(
        &mut session,
        "eth_getCode",
        vec![json!(format!("{:#x}", addr(0x22))), json!("latest")],
    );
    assert_eq!(
        got_code,
        json!(format!("0x{}", hex::encode(BLOCKHASH_READER_CODE)))
    );

    // 2. eth_call hitting EXTCODESIZE (get_code_metadata_no_cache) on missing metadata row.
    let size_out = call_rpc(
        &mut session,
        "eth_call",
        vec![json!({ "to": format!("{:#x}", addr(0x23)) })],
    );
    assert_eq!(
        U256::from_str_radix(size_out.as_str().expect("str").trim_start_matches("0x"), 16)
            .expect("u256"),
        U256::from(BLOCKHASH_READER_CODE.len() as u64)
    );

    // 3. eth_call executing the legacy bytecode contract directly.
    let _ = call_rpc(
        &mut session,
        "eth_call",
        vec![json!({
            "to": format!("{:#x}", addr(0x22)),
            "data": format!("{:#x}", slot_from_u64(0))
        })],
    );

    // Yield once so any accidentally spawned Tokio backfill task would have executed.
    tokio::task::yield_now().await;
    assert_eq!(
        write_count.load(Ordering::SeqCst),
        0,
        "fork bytecode/metadata reads must NEVER trigger canonical backend writes"
    );
}

#[test]
fn fork_terminal_account_deletion_normalization_and_recreation() {
    use ethrex_blockchain::vm::SimulationOverlay;
    use ethrex_common::types::{AccountInfo, AccountUpdate};

    let target = addr(0x7a);
    let mut overlay = SimulationOverlay::new(0);

    // Seed account with balance + storage.
    let mut create = AccountUpdate::new(target);
    create.info = Some(AccountInfo {
        balance: U256::from(1_000u64),
        nonce: 2,
        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
    });
    create
        .added_storage
        .insert(slot_from_u64(1), U256::from(99));
    overlay.merge_update(super::session::normalize_fork_update(create));

    // LEVM can emit `removed = true` together with `info = Some(AccountInfo::default())`.
    // Normalization must keep deletion terminal so the overlay stays tombstoned.
    let mut levm_delete = AccountUpdate::removed(target);
    levm_delete.info = Some(AccountInfo::default());
    levm_delete
        .added_storage
        .insert(slot_from_u64(1), U256::from(5));
    overlay.merge_update(super::session::normalize_fork_update(levm_delete));

    let tomb = overlay.get_update(&target).expect("tombstone present");
    assert!(tomb.removed, "normalized deletion must remain terminal");
    assert!(tomb.info.is_none(), "normalized deletion must drop info");
    assert!(
        tomb.added_storage.is_empty(),
        "normalized deletion must clear added_storage"
    );

    // A subsequent update recreating the account folds into `removed = false` + `removed_storage = true`.
    let mut recreate = AccountUpdate::new(target);
    recreate.info = Some(AccountInfo {
        balance: U256::from(42u64),
        nonce: 0,
        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
    });
    overlay.merge_update(super::session::normalize_fork_update(recreate));
    let recreated = overlay.get_update(&target).expect("recreated");
    assert!(!recreated.removed);
    assert!(recreated.removed_storage);
    assert_eq!(
        recreated.info.as_ref().expect("info").balance,
        U256::from(42u64)
    );
}

#[tokio::test]
async fn fork_pinned_ancestry_survives_canonical_reorg_below_fork_point() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let g = store.get_block_header(0).expect("h0").expect("some");

    let make_child =
        |parent: &BlockHeader, number: u64, coinbase_byte: u8, ts_delta: u64| BlockHeader {
            parent_hash: parent.hash(),
            ommers_hash: parent.ommers_hash,
            coinbase: addr(coinbase_byte),
            state_root: parent.state_root,
            transactions_root: parent.transactions_root,
            receipts_root: parent.receipts_root,
            number,
            gas_limit: parent.gas_limit,
            timestamp: parent.timestamp + ts_delta,
            base_fee_per_gas: parent.base_fee_per_gas,
            withdrawals_root: parent.withdrawals_root,
            blob_gas_used: parent.blob_gas_used,
            excess_blob_gas: parent.excess_blob_gas,
            parent_beacon_block_root: parent.parent_beacon_block_root,
            ..Default::default()
        };

    // Build canonical chain A: genesis -> A1 -> A2
    let a1 = make_child(&g, 1, 0xa1, 12);
    let a1_hash = a1.hash();
    let a2 = make_child(&a1, 2, 0xa2, 12);
    let a2_hash = a2.hash();
    store
        .add_block(Block::new(a1.clone(), BlockBody::default()))
        .await
        .expect("add a1");
    store
        .add_block(Block::new(a2.clone(), BlockBody::default()))
        .await
        .expect("add a2");
    store
        .forkchoice_update(vec![(1, a1_hash)], 2, a2_hash, None, None)
        .await
        .expect("fcu A");

    // Pin fork session at A2 (block 2).
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig::default(),
    )
    .expect("fork at A2");
    assert_eq!(session.fork_base_number(), 2);
    assert_eq!(session.fork_base_hash(), a2_hash);

    // Reorg canonical store to competing chain B: genesis -> B1 -> B2!
    let b1 = make_child(&g, 1, 0xb1, 15);
    let b1_hash = b1.hash();
    let b2 = make_child(&b1, 2, 0xb2, 15);
    let b2_hash = b2.hash();
    assert_ne!(a1_hash, b1_hash);
    assert_ne!(a2_hash, b2_hash);
    store
        .add_block(Block::new(b1, BlockBody::default()))
        .await
        .expect("add b1");
    store
        .add_block(Block::new(b2, BlockBody::default()))
        .await
        .expect("add b2");
    store
        .forkchoice_update(vec![(1, b1_hash)], 2, b2_hash, None, None)
        .await
        .expect("reorg to B");

    // Verify pinned fork STILL resolves A1 and A2, and NEVER leaks B1 or B2!
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBlockByNumber",
            vec![json!("0x1"), json!(false)]
        )["hash"],
        json!(format!("{a1_hash:#x}"))
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBlockByNumber",
            vec![json!("0x2"), json!(false)]
        )["hash"],
        json!(format!("{a2_hash:#x}"))
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBlockByHash",
            vec![json!(format!("{a1_hash:#x}")), json!(false)]
        )["hash"],
        json!(format!("{a1_hash:#x}"))
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBlockByHash",
            vec![json!(format!("{b1_hash:#x}")), json!(false)]
        ),
        Value::Null,
        "reorg replacement block B1 must NEVER leak into fork pinned at A2"
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBlockReceipts",
            vec![json!(format!("{b1_hash:#x}"))]
        ),
        Value::Null
    );

    // BLOCKHASH(1) inside fork EVM execution must still resolve to A1 (not B1)!
    let bh1 = call_rpc(
        &mut session,
        "eth_call",
        vec![json!({
            "to": format!("{:#x}", addr(0x22)),
            "data": format!("{:#x}", slot_from_u64(1))
        })],
    );
    assert_eq!(bh1, json!(format!("{a1_hash:#x}")));
}

#[tokio::test]
async fn fork_legacy_trie_error_does_not_poison_subsequent_roots() {
    use ethrex_common::types::{AccountInfo, AccountUpdate};

    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig::default(),
    )
    .expect("fork 1");
    let mut reference =
        ForkSession::new(store.clone(), blockchain, ForkSessionConfig::default()).expect("fork 2");

    // Apply initial valid mutation to both so `self.legacy_trie` is populated and warm.
    session
        .set_balance(addr(0x60), U256::from(500u64))
        .expect("init bal 1");
    reference
        .set_balance(addr(0x60), U256::from(500u64))
        .expect("init bal 2");
    assert_eq!(session.current_state_root(), reference.current_state_root());

    // Arm a one-shot read failure on the SECOND account (0x62) in a two-account batch [0x61, 0x62],
    // so 0x61 mutates the working trie before 0x62 returns an error. Because `compute_next_state_root`
    // takes ownership of `self.legacy_trie` before applying, the partially mutated working trie is
    // dropped on error instead of poisoning subsequent roots.
    let mut u1 = AccountUpdate::new(addr(0x61));
    u1.info = Some(AccountInfo {
        balance: U256::from(111u64),
        nonce: 0,
        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
    });
    let mut u2 = AccountUpdate::new(addr(0x62));
    u2.info = Some(AccountInfo {
        balance: U256::from(222u64),
        nonce: 0,
        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
    });
    store.fail_next_account_state_read(addr(0x62));
    let batch_err = session.apply_test_update_batch(&[u1, u2]);
    assert!(
        batch_err.is_err(),
        "injected mid-batch read failure must fail update"
    );
    assert!(
        !store.account_state_read_failure_pending(),
        "armed failure must have been consumed by 0x62"
    );

    // Apply a valid update to addr(0x63) on BOTH sessions -> roots must match bit-for-bit!
    // (If 0x61 had poisoned `self.legacy_trie`, `session`'s root would diverge from `reference`.)
    session
        .set_balance(addr(0x63), U256::from(777u64))
        .expect("post-failure bal 1");
    reference
        .set_balance(addr(0x63), U256::from(777u64))
        .expect("post-failure bal 2");
    assert_eq!(
        session.current_state_root(),
        reference.current_state_root(),
        "failed mid-batch legacy trie update must never poison subsequent fork state roots"
    );
}

#[tokio::test]
async fn fork_send_transaction_tight_balance_not_rejected_by_gas_headroom() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session = ForkSession::new(
        store,
        blockchain,
        ForkSessionConfig {
            auto_impersonate: true,
            ..Default::default()
        },
    )
    .expect("fork");

    let sender = addr(0x9a);
    let recipient = addr(0x9b);
    let value = U256::from(1_000_000_000_000_000u64); // 0.001 ETH
    let gas_price = 2_000_000_000u64; // 2 gwei
    // Exact balance for value + 21,000 gas (0 extra wei for 20% headroom!).
    let exact_balance = value + U256::from(21_000u64) * U256::from(gas_price);
    session
        .set_balance(sender, exact_balance)
        .expect("set exact balance");

    let tx_hash = call_rpc(
        &mut session,
        "eth_sendTransaction",
        vec![json!({
            "from": format!("{sender:#x}"),
            "to": format!("{recipient:#x}"),
            "value": format!("{value:#x}"),
            "gasPrice": format!("{gas_price:#x}")
        })],
    );
    let receipt = call_rpc(&mut session, "eth_getTransactionReceipt", vec![tx_hash]);
    assert_eq!(receipt["status"], json!("0x1"));
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{recipient:#x}")), json!("latest")]
        ),
        json!(format!("{value:#x}"))
    );
}

#[tokio::test]
async fn fork_pinned_historical_tx_and_receipt_survive_reorg_removal_and_reinclusion() {
    use ethrex_common::types::{Block, BlockBody, BlockHeader, Receipt, TxType};

    let (store, blockchain) = make_test_store_and_blockchain().await;
    let g = store.get_block_header(0).expect("g").expect("genesis");

    let make_signed_tx = |seed: u8, nonce: u64, to: Address| -> Transaction {
        let secret = SecretKey::from_byte_array(&[seed; 32]).expect("secret");
        let mut eip1559 = EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 2_000_000_000,
            gas_limit: 21_000,
            to: TxKind::Call(to),
            value: U256::from(1u64),
            ..Default::default()
        };
        let unsigned = Transaction::EIP1559Transaction(eip1559.clone());
        let (payload, _) = unsigned
            .signing_payload()
            .expect("payload")
            .expect("some payload");
        let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
        let (rec_id, sig) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, &secret)
            .serialize_compact();
        eip1559.signature_r = U256::from_big_endian(&sig[..32]);
        eip1559.signature_s = U256::from_big_endian(&sig[32..]);
        eip1559.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
        Transaction::EIP1559Transaction(eip1559)
    };

    let tx1 = make_signed_tx(0x51, 0, addr(0xa1));
    let tx1_hash = tx1.hash(&NativeCrypto);
    let tx2 = make_signed_tx(0x52, 0, addr(0xa2));
    let tx2_hash = tx2.hash(&NativeCrypto);

    let make_child =
        |parent: &BlockHeader, number: u64, coinbase_byte: u8, ts_delta: u64| BlockHeader {
            parent_hash: parent.hash(),
            coinbase: addr(coinbase_byte),
            state_root: parent.state_root,
            number,
            gas_limit: parent.gas_limit,
            timestamp: parent.timestamp + ts_delta,
            base_fee_per_gas: parent.base_fee_per_gas,
            withdrawals_root: parent.withdrawals_root,
            blob_gas_used: parent.blob_gas_used,
            excess_blob_gas: parent.excess_blob_gas,
            parent_beacon_block_root: parent.parent_beacon_block_root,
            ..Default::default()
        };

    // Chain A: A1 contains tx1; A2 contains tx2.
    let a1 = make_child(&g, 1, 0xa1, 12);
    let a1_hash = a1.hash();
    let a2 = make_child(&a1, 2, 0xa2, 12);
    let a2_hash = a2.hash();

    let r1 = Receipt::new(TxType::EIP1559, true, 21_000, vec![]);
    let r2 = Receipt::new(TxType::EIP1559, true, 21_000, vec![]);

    store
        .add_block(Block::new(
            a1.clone(),
            BlockBody {
                transactions: vec![tx1.clone()],
                ..Default::default()
            },
        ))
        .await
        .expect("add a1");
    store
        .add_receipts(a1_hash, vec![r1])
        .await
        .expect("add a1 receipts");
    store
        .add_block(Block::new(
            a2.clone(),
            BlockBody {
                transactions: vec![tx2.clone()],
                ..Default::default()
            },
        ))
        .await
        .expect("add a2");
    store
        .add_receipts(a2_hash, vec![r2.clone()])
        .await
        .expect("add a2 receipts");
    store
        .forkchoice_update(vec![(1, a1_hash)], 2, a2_hash, None, None)
        .await
        .expect("fcu A");

    // Pin fork at A2.
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig::default(),
    )
    .expect("fork at A2");

    // Reorg canonical store to Chain B:
    // - B1 is empty (tx1 is REMOVED from the live canonical chain!)
    // - B2 reincludes tx2 on a competing block hash (b2_hash != a2_hash!)
    let b1 = make_child(&g, 1, 0xb1, 15);
    let b1_hash = b1.hash();
    let b2 = make_child(&b1, 2, 0xb2, 15);
    let b2_hash = b2.hash();
    assert_ne!(a1_hash, b1_hash);
    assert_ne!(a2_hash, b2_hash);

    store
        .add_block(Block::new(b1, BlockBody::default()))
        .await
        .expect("add b1");
    store
        .add_block(Block::new(
            b2,
            BlockBody {
                transactions: vec![tx2],
                ..Default::default()
            },
        ))
        .await
        .expect("add b2");
    store
        .add_receipts(b2_hash, vec![r2])
        .await
        .expect("add b2 receipts");
    store
        .forkchoice_update(vec![(1, b1_hash)], 2, b2_hash, None, None)
        .await
        .expect("reorg to B");

    // Verify canonical store itself no longer sees tx1 and points tx2 to b2_hash.
    assert!(
        store
            .get_transaction_location_sync(tx1_hash)
            .expect("canon tx1")
            .is_none()
    );
    assert_eq!(
        store
            .get_transaction_location_sync(tx2_hash)
            .expect("canon tx2")
            .map(|(_, h, _)| h),
        Some(b2_hash)
    );

    // Pinned fork MUST still return tx1 (from A1) and tx2 (from A2, NOT B2) for both
    // `eth_getTransactionByHash` and `eth_getTransactionReceipt`!
    let f_tx1 = call_rpc(
        &mut session,
        "eth_getTransactionByHash",
        vec![json!(format!("{tx1_hash:#x}"))],
    );
    assert_eq!(f_tx1["blockHash"], json!(format!("{a1_hash:#x}")));
    let f_rcpt1 = call_rpc(
        &mut session,
        "eth_getTransactionReceipt",
        vec![json!(format!("{tx1_hash:#x}"))],
    );
    assert_eq!(f_rcpt1["blockHash"], json!(format!("{a1_hash:#x}")));

    let f_tx2 = call_rpc(
        &mut session,
        "eth_getTransactionByHash",
        vec![json!(format!("{tx2_hash:#x}"))],
    );
    assert_eq!(f_tx2["blockHash"], json!(format!("{a2_hash:#x}")));
    let f_rcpt2 = call_rpc(
        &mut session,
        "eth_getTransactionReceipt",
        vec![json!(format!("{tx2_hash:#x}"))],
    );
    assert_eq!(f_rcpt2["blockHash"], json!(format!("{a2_hash:#x}")));
}

#[tokio::test]
async fn fork_multi_block_history_memory_is_linear_and_budget_enforced() {
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig::default(),
    )
    .expect("create fork");

    // Set a balance, mine 1 block, update balance, mine 500 more blocks.
    let target = addr(0x7a);
    session
        .set_balance(target, U256::from(123u64))
        .expect("set bal 1");
    session.mine_blocks(1, Some(12), None).expect("mine 1");
    session
        .set_balance(target, U256::from(456u64))
        .expect("set bal 2");
    session.mine_blocks(500, Some(12), None).expect("mine 500");

    assert_eq!(session.block_number(), 501);
    let mem_bytes = session.estimated_memory_bytes();
    assert!(
        mem_bytes < 2 * 1024 * 1024,
        "expected linear memory (< 2 MiB) for 501 mined blocks, got {mem_bytes} bytes"
    );

    // Historical synthetic reads at block 1 and block 2 must reconstruct exact pre/post cheatcode
    // balances without storing quadratic overlays.
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{target:#x}")), json!("0x1")]
        ),
        json!("0x7b")
    );
    assert_eq!(
        call_rpc(
            &mut session,
            "eth_getBalance",
            vec![json!(format!("{target:#x}")), json!("0x2")]
        ),
        json!("0x1c8")
    );

    // Tight memory budget must reject excessive mining atomically without advancing head.
    let mut tight = ForkSession::new(
        store,
        blockchain,
        ForkSessionConfig {
            max_session_memory_bytes: 8 * 1024,
            ..Default::default()
        },
    )
    .expect("create tight fork");
    let err = tight
        .mine_blocks(50, Some(12), None)
        .expect_err("mining past tight memory budget must fail");
    assert!(
        matches!(err, RpcErr::LimitExceeded(_)),
        "expected LimitExceeded, got {err:?}"
    );
    assert_eq!(
        tight.block_number(),
        0,
        "failed multi-block mine must roll back atomically"
    );
}

#[tokio::test]
async fn fork_raw_tx_rejects_l2_only_types_and_enforces_eip3607_and_blob_sidecar() {
    use ethrex_common::types::{
        BlobsBundle, EIP4844Transaction, FeeTokenTransaction, FrameTransaction,
        PrivilegedL2Transaction, WrappedEIP4844Transaction,
    };

    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session =
        ForkSession::new(store, blockchain, ForkSessionConfig::default()).expect("create fork");

    // 1. PrivilegedL2Transaction (0x7e) MUST be rejected on L1 fork (no unsigned sender forgery).
    let priv_tx = PrivilegedL2Transaction {
        chain_id: 1,
        nonce: 0,
        gas_limit: 21_000,
        to: TxKind::Call(addr(0x88)),
        value: U256::from(1u64),
        from: addr(0x01),
        ..Default::default()
    };
    let mut raw_priv = vec![0x7eu8];
    raw_priv.extend_from_slice(&priv_tx.encode_to_vec());
    let err = session
        .send_raw_transaction(&raw_priv)
        .expect_err("PrivilegedL2Transaction must be rejected on L1 fork");
    assert!(
        matches!(err, RpcErr::InvalidParams(_)),
        "expected InvalidParams for PrivilegedL2, got {err:?}"
    );

    // 2. FeeTokenTransaction (0x7d) MUST be rejected on L1 fork.
    let fee_tx = FeeTokenTransaction {
        chain_id: 1,
        nonce: 0,
        gas_limit: 21_000,
        to: TxKind::Call(addr(0x88)),
        ..Default::default()
    };
    let mut raw_fee = vec![0x7du8];
    raw_fee.extend_from_slice(&fee_tx.encode_to_vec());
    let err = session
        .send_raw_transaction(&raw_fee)
        .expect_err("FeeTokenTransaction must be rejected on L1 fork");
    assert!(
        matches!(err, RpcErr::InvalidParams(_)),
        "expected InvalidParams for FeeToken, got {err:?}"
    );

    // 3. Properly signed EIP-4844 wrapped blob tx with empty/invalid sidecar MUST be rejected
    // specifically by sidecar validation (not signature failure).
    let blob_secret = SecretKey::from_byte_array(&[0x66; 32]).expect("blob secret");
    let mut blob_tx = EIP4844Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: 1_000_000_000,
        max_fee_per_gas: 2_000_000_000,
        gas: 21_000,
        to: addr(0x88),
        max_fee_per_blob_gas: U256::from(1_000_000_000u64),
        blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
        ..Default::default()
    };
    let unsigned_blob = Transaction::EIP4844Transaction(blob_tx.clone());
    let (blob_payload, _) = unsigned_blob
        .signing_payload()
        .expect("blob payload")
        .expect("some blob payload");
    let blob_msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&blob_payload));
    let (blob_rec_id, blob_sig) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&blob_msg, &blob_secret)
        .serialize_compact();
    blob_tx.signature_r = U256::from_big_endian(&blob_sig[..32]);
    blob_tx.signature_s = U256::from_big_endian(&blob_sig[32..]);
    blob_tx.signature_y_parity = U256::from(u8::from(i32::from(blob_rec_id) != 0));
    let wrapped_blob = WrappedEIP4844Transaction {
        tx: blob_tx,
        wrapper_version: Some(0),
        blobs_bundle: BlobsBundle::empty(),
    };
    let mut raw_blob = vec![0x03u8];
    raw_blob.extend_from_slice(&wrapped_blob.encode_to_vec());
    let blob_err = session
        .send_raw_transaction(&raw_blob)
        .expect_err("signed EIP-4844 raw tx with empty blob sidecar must be rejected");
    let blob_err_msg = blob_err.to_string();
    assert!(
        blob_err_msg.contains("blob sidecar") || blob_err_msg.contains("c-kzg"),
        "expected blob sidecar rejection error, got: {blob_err_msg}"
    );

    // 3b. Blob-carrying Hegota FrameTransaction (0x06) MUST also be rejected (unsupported sidecar
    // transport over RPC, matching canonical L1 admission).
    let blob_frame_tx = FrameTransaction {
        chain_id: 1,
        nonce: 0,
        sender: addr(0x01),
        max_priority_fee_per_gas: 1_000_000_000,
        max_fee_per_gas: 2_000_000_000,
        max_fee_per_blob_gas: U256::from(1_000_000_000u64),
        blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
        ..Default::default()
    };
    let mut raw_frame = vec![0x06u8];
    raw_frame.extend_from_slice(&blob_frame_tx.encode_to_vec());
    let frame_err = session
        .send_raw_transaction(&raw_frame)
        .expect_err("blob-carrying FrameTransaction must be rejected without sidecar transport");
    assert!(
        frame_err.to_string().contains("blob sidecar"),
        "expected blob sidecar rejection for FrameTransaction, got: {frame_err}"
    );

    // 4. Signed EIP-1559 tx from an address with deployed contract bytecode MUST be rejected by
    // EIP-3607 on `eth_sendRawTransaction` (unlike impersonated `eth_sendTransaction`).
    let secret = SecretKey::from_byte_array(&[0x77; 32]).expect("secret");
    let pubkey = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &secret)
        .serialize_uncompressed();
    let contract_sender = Address::from_slice(&NativeCrypto.keccak256(&pubkey[1..])[12..]);
    session
        .set_balance(contract_sender, U256::from(5u64) * U256::exp10(18))
        .expect("fund");
    session
        .set_code(contract_sender, Bytes::from_static(&[0x60, 0x00, 0x00]))
        .expect("deploy non-delegation code");

    let mut eip1559 = EIP1559Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: 1_000_000_000,
        max_fee_per_gas: 2_000_000_000,
        gas_limit: 21_000,
        to: TxKind::Call(addr(0x88)),
        value: U256::from(1u64),
        ..Default::default()
    };
    let unsigned = Transaction::EIP1559Transaction(eip1559.clone());
    let (payload, _) = unsigned
        .signing_payload()
        .expect("payload")
        .expect("some payload");
    let msg = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
    let (rec_id, sig) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&msg, &secret)
        .serialize_compact();
    eip1559.signature_r = U256::from_big_endian(&sig[..32]);
    eip1559.signature_s = U256::from_big_endian(&sig[32..]);
    eip1559.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
    let mut raw_eip1559 = vec![0x02u8];
    raw_eip1559.extend_from_slice(&eip1559.encode_to_vec());

    let err = session
        .send_raw_transaction(&raw_eip1559)
        .expect_err("signed raw tx from contract account must fail EIP-3607");
    assert!(
        matches!(err, RpcErr::InvalidParams(_)),
        "expected InvalidParams (EIP-3607) for contract sender raw tx, got {err:?}"
    );
    assert_eq!(session.block_number(), 0);
}

#[tokio::test]
async fn fork_clearing_last_base_storage_slot_clears_vm_storage_root() {
    use ethrex_common::constants::EMPTY_TRIE_HASH;

    // `make_test_store_and_blockchain` seeds `addr(0x11)` with exactly one non-zero storage slot
    // (`slot 1 = 42`), so its base storage root is non-empty.
    let (store, blockchain) = make_test_store_and_blockchain().await;
    let target = addr(0x11);
    let mut session =
        ForkSession::new(store, blockchain, ForkSessionConfig::default()).expect("fork");

    // Before clearing: storage_root in base state is non-empty.
    let before = session
        .storage_root_for_test(target)
        .expect("read before")
        .expect("account exists");
    assert_ne!(before, *EMPTY_TRIE_HASH);

    // Clear the sole non-zero storage slot on the fork branch.
    session
        .set_storage_at(target, slot_from_u64(1), U256::zero())
        .expect("clear last slot");

    // VM-visible storage root MUST now be EMPTY_TRIE_HASH!
    let after = session
        .storage_root_for_test(target)
        .expect("read after")
        .expect("account exists");
    assert_eq!(
        after, *EMPTY_TRIE_HASH,
        "clearing last base storage slot must expose EMPTY_TRIE_HASH to the VM"
    );
}

#[tokio::test]
async fn fork_get_logs_future_range_returns_empty_and_enforces_work_limits() {
    use crate::eth::logs::LogQueryLimits;

    let (store, blockchain) = make_test_store_and_blockchain().await;
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig {
            auto_impersonate: true,
            ..Default::default()
        },
    )
    .expect("fork");

    // Deploy a tiny contract that emits one LOG0 and call it in block 1.
    let emitter = addr(0x6e);
    let caller = addr(0x6f);
    session
        .set_balance(caller, U256::from(5u64) * U256::exp10(18))
        .expect("fund");
    // PUSH1 0 PUSH1 0 LOG0 STOP
    session
        .set_code(
            emitter,
            Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xa0, 0x00]),
        )
        .expect("deploy emitter");
    let _ = call_rpc(
        &mut session,
        "eth_sendTransaction",
        vec![json!({
            "from": format!("{caller:#x}"),
            "to": format!("{emitter:#x}")
        })],
    );
    assert_eq!(session.block_number(), 1);

    // Querying block 1 returns the emitted log.
    let at_head = call_rpc(
        &mut session,
        "eth_getLogs",
        vec![json!({"fromBlock": "0x1", "toBlock": "0x1"})],
    );
    assert_eq!(at_head.as_array().expect("logs").len(), 1);

    // Querying a wholly future range (fromBlock=0x5, toBlock=0x10) MUST return [] (never clamp
    // `fromBlock` down to head block 1!).
    let future = call_rpc(
        &mut session,
        "eth_getLogs",
        vec![json!({"fromBlock": "0x5", "toBlock": "0x10"})],
    );
    assert_eq!(
        future.as_array().expect("future logs").len(),
        0,
        "wholly future eth_getLogs range must return empty array"
    );

    // Work limits MUST be enforced on fork log queries.
    let mut limited = ForkSession::new(
        store,
        blockchain,
        ForkSessionConfig {
            log_query_limits: LogQueryLimits::new(100, 100, 50, 50),
            ..Default::default()
        },
    )
    .expect("limited fork");
    let err = call_rpc_err(
        &mut limited,
        "eth_getLogs",
        vec![json!({"fromBlock": "0x0", "toBlock": "0x0"})],
    );
    assert!(
        matches!(err, RpcErr::LimitExceeded(_)),
        "expected LimitExceeded from log work cap, got {err:?}"
    );
}

#[tokio::test]
async fn fork_failed_single_block_mine_budget_does_not_poison_legacy_trie() {
    let (store, blockchain) = make_test_store_and_blockchain().await;

    // Seed an account with a single large-calldata tx that will exceed a tight memory budget
    // during `mine_single_block` AFTER `compute_next_state_root` has run, and verify that
    // subsequent valid state updates produce roots bit-identical to a clean reference session.
    let sender = addr(0x91);
    let recipient = addr(0x92);
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig {
            auto_impersonate: true,
            max_session_memory_bytes: 4096,
            ..Default::default()
        },
    )
    .expect("fork");
    let mut reference = ForkSession::new(
        store,
        blockchain,
        ForkSessionConfig {
            auto_impersonate: true,
            ..Default::default()
        },
    )
    .expect("reference");

    // Warm `legacy_trie` on both sessions with the exact same initial balance.
    session
        .set_balance(sender, U256::from(5u64) * U256::exp10(18))
        .expect("fund session");
    reference
        .set_balance(sender, U256::from(5u64) * U256::exp10(18))
        .expect("fund reference");
    assert_eq!(session.current_state_root(), reference.current_state_root());

    // Submit a single impersonated tx with 5 KiB calldata -> executes and computes state root,
    // then fails `check_memory_budget` (4096 B). Staged `legacy_trie` MUST be dropped!
    let big_calldata = format!("0x{}", "aa".repeat(5 * 1024));
    let err = call_rpc_err(
        &mut session,
        "eth_sendTransaction",
        vec![json!({
            "from": format!("{sender:#x}"),
            "to": format!("{recipient:#x}"),
            "value": "0x1",
            "data": big_calldata,
            "gas": "0x100000"
        })],
    );
    assert!(
        matches!(err, RpcErr::LimitExceeded(_)),
        "expected LimitExceeded on oversized single-block mine, got {err:?}"
    );
    assert_eq!(session.block_number(), 0);
    assert_eq!(session.current_state_root(), reference.current_state_root());

    // Now apply a small valid update to both sessions -> roots MUST still match bit-for-bit!
    session
        .set_balance(addr(0x93), U256::from(777u64))
        .expect("small update session");
    reference
        .set_balance(addr(0x93), U256::from(777u64))
        .expect("small update reference");
    assert_eq!(
        session.current_state_root(),
        reference.current_state_root(),
        "failed single-block mine budget check must never poison cached legacy_trie"
    );
}

#[tokio::test]
async fn fork_cow_impersonation_and_superseded_code_enforced_by_memory_budget() {
    let (store, blockchain) = make_test_store_and_blockchain().await;

    // 1. Tight budget: snapshot + `stop_impersonating_account` cannot bypass budget via CoW
    // duplication, stopping an absent account is a zero-allocation no-op, and removing many
    // addresses after substantial growth compacts retained table capacity while staying strictly
    // within `max_session_memory_bytes`.
    let budget = 1024;
    let mut session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig {
            max_session_memory_bytes: budget,
            ..Default::default()
        },
    )
    .expect("fork");
    for i in 1u8..=10 {
        session
            .impersonate_account(addr(i))
            .expect("impersonate within budget");
        assert!(session.estimated_memory_bytes() <= budget);
    }
    let _snap = session.snapshot().expect("snapshot");
    // Stopping an account NOT in the impersonated set must be a no-op even under tight budget.
    session
        .stop_impersonating_account(addr(0xff))
        .expect("stopping absent account must not allocate");
    // Stopping a present account forces a CoW copy of the remaining 9 entries; shrink budget
    // test with a 20-account set under a 768 B cap so the CoW copy must fail cleanly.
    let mut cow_session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig {
            max_session_memory_bytes: 768,
            ..Default::default()
        },
    )
    .expect("cow fork");
    for i in 1u8..=12 {
        cow_session
            .impersonate_account(addr(i))
            .expect("impersonate 12");
        assert!(cow_session.estimated_memory_bytes() <= 768);
    }
    let _cow_snap = cow_session.snapshot().expect("cow snap");
    let err = cow_session
        .stop_impersonating_account(addr(1))
        .expect_err("CoW impersonation clone exceeding budget must fail");
    assert!(
        matches!(err, RpcErr::LimitExceeded(_)),
        "expected LimitExceeded on CoW stop_impersonating_account, got {err:?}"
    );

    // Grow impersonated set to 120 addresses, then remove 115 in-place -> table compacts cleanly
    // and retained `estimated_memory_bytes()` drops rather than keeping full sparse capacity.
    let mut shrink_session = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig::default(),
    )
    .expect("shrink fork");
    for i in 1u8..=120 {
        shrink_session
            .impersonate_account(addr(i))
            .expect("impersonate 120");
    }
    let peak_bytes = shrink_session.estimated_memory_bytes();
    for i in 6u8..=120 {
        shrink_session
            .stop_impersonating_account(addr(i))
            .expect("stop impersonate");
    }
    let after_shrink_bytes = shrink_session.estimated_memory_bytes();
    assert!(
        after_shrink_bytes < peak_bytes,
        "compacting sparse impersonation set must reduce estimated memory ({after_shrink_bytes} < {peak_bytes})"
    );

    // Remove-and-reinsert boundary regression: fill a hashbrown table to capacity (28 entries),
    // remove one entry (leaving a tombstone that can shrink reported capacity to 27), then
    // reinsert under a tight budget that fits 28 entries but NOT a resized 56-entry table.
    let tombstone_budget = 28 * 32 + 256;
    let mut tomb = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig {
            max_session_memory_bytes: tombstone_budget,
            ..Default::default()
        },
    )
    .expect("tomb fork");
    for i in 1u8..=28 {
        tomb.impersonate_account(addr(i)).expect("fill 28");
        assert!(tomb.estimated_memory_bytes() <= tombstone_budget);
    }
    tomb.stop_impersonating_account(addr(1))
        .expect("remove one leaving tombstone");
    // Reinserting a fresh address stages in a clean exact-sized set (reclaiming the tombstone
    // instead of resizing to 56), and must stay strictly within budget!
    tomb.impersonate_account(addr(29))
        .expect("reinsert after tombstone");
    assert!(
        tomb.estimated_memory_bytes() <= tombstone_budget,
        "post-tombstone reinsert must never exceed budget ({} <= {tombstone_budget})",
        tomb.estimated_memory_bytes()
    );
    // Inserting a 29th distinct entry (which genuinely forces a 56-entry table = 1792 B > budget)
    // must be rejected cleanly before commit!
    let resize_err = tomb
        .impersonate_account(addr(30))
        .expect_err("genuine resize past budget must fail");
    assert!(matches!(resize_err, RpcErr::LimitExceeded(_)));
    assert!(tomb.estimated_memory_bytes() <= tombstone_budget);

    // 2. Directly isolate superseded-bytecode accounting in `SimulationOverlay::estimated_bytes()`
    // (completely independent of `pending_direct_updates` and synthetic block history!).
    {
        use ethrex_blockchain::vm::{SimulationOverlay, synthetic_code};
        use ethrex_common::types::{AccountInfo, AccountUpdate};

        let mut ov = SimulationOverlay::new(0);
        let target = addr(0x7c);

        let mut b1 = vec![0x60u8; 2048];
        b1[0] = 1;
        let (h1, c1) = synthetic_code(Bytes::from(b1));
        let mut u1 = AccountUpdate::new(target);
        u1.info = Some(AccountInfo {
            balance: U256::zero(),
            nonce: 0,
            code_hash: h1,
        });
        u1.code = Some(c1);
        ov.merge_update(u1);
        let bytes_after_first = ov.estimated_bytes();

        let mut b2 = vec![0x60u8; 2048];
        b2[0] = 2;
        let (h2, c2) = synthetic_code(Bytes::from(b2));
        let mut u2 = AccountUpdate::new(target);
        u2.info = Some(AccountInfo {
            balance: U256::zero(),
            nonce: 0,
            code_hash: h2,
        });
        u2.code = Some(c2);
        ov.merge_update(u2);
        let bytes_after_second = ov.estimated_bytes();

        assert!(
            bytes_after_second >= bytes_after_first + 2048,
            "SimulationOverlay::estimated_bytes must retain and count superseded bytecode ({bytes_after_second} >= {bytes_after_first} + 2048)"
        );
    }

    // 3. Storage-heavy legacy working-trie eviction regression: populate many storage slots on a
    // contract under a tight budget so `legacy_trie` is explicitly evicted (`!has_cached_legacy_trie`)
    // while continuing to produce bit-identical state roots against an uncapped reference session.
    let tight_trie_budget = 8192;
    let mut tight_trie = ForkSession::new(
        store.clone(),
        blockchain.clone(),
        ForkSessionConfig {
            max_session_memory_bytes: tight_trie_budget,
            ..Default::default()
        },
    )
    .expect("tight trie fork");
    let mut ref_trie =
        ForkSession::new(store, blockchain, ForkSessionConfig::default()).expect("ref trie fork");
    let contract = addr(0xaa);
    let mut saw_eviction = false;
    for slot_i in 1u64..=12 {
        tight_trie
            .set_storage_at(contract, slot_from_u64(slot_i), U256::from(slot_i * 77))
            .expect("tight set_storage_at");
        ref_trie
            .set_storage_at(contract, slot_from_u64(slot_i), U256::from(slot_i * 77))
            .expect("ref set_storage_at");
        assert!(
            tight_trie.estimated_memory_bytes() <= tight_trie_budget,
            "post-commit estimated memory ({}) must never exceed budget ({tight_trie_budget})",
            tight_trie.estimated_memory_bytes()
        );
        assert_eq!(
            tight_trie.current_state_root(),
            ref_trie.current_state_root()
        );
        if !tight_trie.has_cached_legacy_trie() {
            saw_eviction = true;
        }
    }
    assert!(
        ref_trie.has_cached_legacy_trie(),
        "uncapped reference session should keep legacy trie cached"
    );
    assert!(
        saw_eviction,
        "storage-heavy writes under tight budget must explicitly evict cached legacy_trie while preserving bit-identical state roots"
    );
}
