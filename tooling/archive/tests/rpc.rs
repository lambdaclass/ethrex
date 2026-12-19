//! End to end over JSON-RPC: every state-reading method answers at blocks committed past the
//! cache edge (genesis included) exactly as it answered while those blocks were live.

mod common;

use std::collections::BTreeMap;

use bytes::Bytes;
use common::{extend_chain, new_node, rpc_result, sender_address, sender_key, sign};
use ethrex_archive::ArchiveMode;
use ethrex_blockchain::{Blockchain, vm::StoreVmDatabase};
use ethrex_common::{
    Address, H160, H256, U256,
    evm::calculate_create_address,
    types::{BlockHeader, EIP1559Transaction, Genesis, GenesisAccount, Transaction, TxKind},
};
use ethrex_rpc::test_utils::{call_http, context_without_p2p};
use secp256k1::SecretKey;
use serde_json::{Value, json};

/// Pre-deployed contract: with 32 bytes of calldata it returns `SLOAD(calldata[0..32])`, with
/// 64 it runs `SSTORE(calldata[0..32], calldata[32..64])`.
const STORE_CONTRACT: Address = H160([0x5e; 20]);
const STORE_CODE: [u8; 28] = [
    0x36, 0x60, 0x20, 0x14, 0x60, 0x0f, 0x57, 0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00, 0x5b,
    0x60, 0x00, 0x35, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
];
/// Receives a transfer in block 2.
const RECIPIENT: Address = H160([0x7e; 20]);
/// Never exists.
const NEVER: Address = H160([0x99; 20]);

/// Blocks 1..=6 carry one transaction each; the rest are empty.
const TX_BLOCKS: u64 = 6;
/// The head. Every block up to about `HEAD - 128` ends up committed, and archived.
const HEAD: u64 = 150;
/// Blocks whose responses are recorded while live and checked once archived.
const RECORDED: [u64; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 15];

fn slot(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

fn word(n: u64) -> [u8; 32] {
    H256::from_low_u64_be(n).0
}

fn write_call(key: u64, value: u64) -> Bytes {
    Bytes::from([word(key), word(value)].concat())
}

fn read_call(key: u64) -> Bytes {
    Bytes::from(word(key).to_vec())
}

fn genesis(sender: Address) -> Genesis {
    let mut genesis = common::load_genesis();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10).pow(U256::from(20)),
            code: Bytes::new(),
            storage: Default::default(),
            nonce: 0,
        },
    );
    genesis.alloc.insert(
        STORE_CONTRACT,
        GenesisAccount {
            balance: U256::zero(),
            code: Bytes::from(STORE_CODE.to_vec()),
            storage: BTreeMap::from([(U256::from(3), U256::from(0x3333))]),
            nonce: 1,
        },
    );
    genesis
}

/// Init code that deploys `STORE_CODE`.
fn deploy_code() -> Bytes {
    let mut code = vec![
        0x60, 0x1c, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x1c, 0x60, 0x00, 0xf3,
    ];
    code.extend_from_slice(&STORE_CODE);
    Bytes::from(code)
}

/// The transaction of block `n` (1..=6).
fn transaction_for(n: u64, chain_id: u64, key: &SecretKey) -> Transaction {
    let (to, value, data) = match n {
        1 => (TxKind::Call(STORE_CONTRACT), 0, write_call(1, 0x11)),
        2 => (TxKind::Call(RECIPIENT), 1_000_000, Bytes::new()),
        3 => (TxKind::Call(STORE_CONTRACT), 0, write_call(2, 0x22)),
        4 => (TxKind::Call(STORE_CONTRACT), 0, write_call(1, 0)),
        5 => (TxKind::Create, 0, deploy_code()),
        _ => (TxKind::Call(STORE_CONTRACT), 0, write_call(1, 0x66)),
    };
    sign(
        EIP1559Transaction {
            chain_id,
            nonce: n - 1,
            max_priority_fee_per_gas: U256::from(1_000_000_000u64),
            max_fee_per_gas: U256::from(10_000_000_000u64),
            gas_limit: 300_000,
            to,
            value: U256::from(value),
            data,
            ..Default::default()
        },
        key,
    )
}

fn hex_bytes(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

/// Every request checked at block `header`. `tx_hash` is the block's transaction, if any.
fn requests(header: &BlockHeader, sender: Address, tx_hash: Option<H256>) -> Vec<Value> {
    let block = json!(format!("{:#x}", header.number));
    let created = calculate_create_address(sender, 4);
    let read = json!({"from": sender, "to": STORE_CONTRACT, "data": hex_bytes(&read_call(1))});
    let write =
        json!({"from": sender, "to": STORE_CONTRACT, "data": hex_bytes(&write_call(2, 0x77))});
    let mut requests = vec![
        json!(["eth_getBalance", [sender, block]]),
        json!(["eth_getBalance", [RECIPIENT, block]]),
        json!(["eth_getBalance", [sender, {"blockHash": header.hash()}]]),
        json!(["eth_getStorageAt", [STORE_CONTRACT, slot(1), block]]),
        json!(["eth_getStorageAt", [STORE_CONTRACT, slot(2), block]]),
        json!(["eth_getStorageAt", [STORE_CONTRACT, slot(3), block]]),
        json!([
            "eth_getStorageValues",
            [{format!("{STORE_CONTRACT:#x}"): [slot(1), slot(2), slot(3)]}, block]
        ]),
        json!(["eth_getCode", [STORE_CONTRACT, block]]),
        json!(["eth_getCode", [created, block]]),
        json!(["eth_getTransactionCount", [sender, block]]),
        json!([
            "eth_getProof",
            [STORE_CONTRACT, [slot(1), slot(2), slot(3)], block]
        ]),
        json!(["eth_getProof", [NEVER, [slot(1)], block]]),
        json!(["eth_getProof", [sender, [], block]]),
        json!(["eth_call", [read, block]]),
        json!(["eth_estimateGas", [write, block]]),
        json!(["eth_createAccessList", [write, block]]),
        json!([
            "eth_simulateV1",
            [{"blockStateCalls": [{"calls": [read]}]}, block]
        ]),
        json!(["debug_traceCall", [write, block, {"tracer": "callTracer"}]]),
        // A creation with the nonce left out: the sender's nonce at this block (not at the
        // head, where it sent more transactions) decides the created address in the trace.
        json!([
            "debug_traceCall",
            [
                {"from": sender, "data": hex_bytes(&deploy_code())},
                block,
                {"tracer": "callTracer"}
            ]
        ]),
    ];
    // A witness over several archived blocks: re-executes each on the previous one's
    // archived post-state.
    if header.number == 3 {
        requests.push(json!(["debug_executionWitness", ["0x1", "0x3"]]));
    }
    // Genesis has no parent to re-execute from.
    if header.number > 0 {
        requests.push(json!([
            "debug_traceBlockByNumber",
            [block, {"tracer": "callTracer"}]
        ]));
        requests.push(json!(["debug_executionWitness", [block]]));
    }
    if let Some(tx_hash) = tx_hash {
        requests.push(json!(["debug_traceTransaction", [tx_hash]]));
        requests.push(json!([
            "debug_traceTransaction",
            [tx_hash, {"tracer": "callTracer"}]
        ]));
    }
    requests
}

/// Execution witnesses list their nodes, codes and headers in no particular order.
fn normalize(method: &str, mut result: Value) -> Value {
    if method == "debug_executionWitness"
        && let Value::Object(fields) = &mut result
    {
        for value in fields.values_mut() {
            if let Value::Array(items) = value {
                items.sort_by_key(|item| item.to_string());
            }
        }
    }
    result
}

async fn call(context: &ethrex_rpc::RpcApiContext, request: &Value) -> Value {
    let method = request[0].as_str().expect("method");
    normalize(method, rpc_result(context, request).await)
}

#[tokio::test(flavor = "multi_thread")]
async fn every_state_rpc_answers_at_archived_blocks() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;

    let dir = tempfile::tempdir().expect("temp dir");
    let (store, _archive) = new_node(dir.path(), ArchiveMode::Full, genesis).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let context = context_without_p2p(store.clone());

    let genesis_header = store.get_block_header(0).expect("read").expect("genesis");
    let mut headers = vec![genesis_header.clone()];
    let mut tx_hashes = vec![None];
    let mut recorded: Vec<(BlockHeader, Vec<(Value, Value)>)> = Vec::new();

    let record = |header: &BlockHeader, tx_hash: Option<H256>| {
        let requests = requests(header, sender, tx_hash);
        let context = &*context;
        async move {
            let mut answers = Vec::new();
            for request in requests {
                let answer = call(context, &request).await;
                answers.push((request, answer));
            }
            answers
        }
    };
    recorded.push((genesis_header.clone(), record(&genesis_header, None).await));

    for n in 1..=HEAD {
        let tx_hash = if n <= TX_BLOCKS {
            let tx = transaction_for(n, chain_id, &key);
            Some(
                blockchain
                    .add_transaction_to_pool(tx)
                    .await
                    .expect("transaction enters the pool"),
            )
        } else {
            None
        };
        let parent = headers.last().expect("non-empty").clone();
        let block = extend_chain(&store, &blockchain, &parent, n, 12)
            .pop()
            .expect("block built");
        assert_eq!(
            block.body.transactions.len(),
            usize::from(tx_hash.is_some()),
            "block {n} carries its transaction"
        );
        store
            .forkchoice_update(vec![], n, block.hash(), None, None)
            .await
            .expect("forkchoice update");
        store.wait_for_persistence_idle().await.expect("flush");
        headers.push(block.header.clone());
        tx_hashes.push(tx_hash);
        if RECORDED.contains(&n) {
            recorded.push((block.header.clone(), record(&block.header, tx_hash).await));
        }
    }

    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(
        edge >= *RECORDED.iter().max().expect("non-empty"),
        "every recorded block is archived (edge {edge})"
    );

    // Old values differ from the head's, so a read that fell through to live state would fail.
    let head_slot = call(
        &context,
        &json!(["eth_getStorageAt", [STORE_CONTRACT, slot(1), "latest"]]),
    )
    .await;
    let block1_slot = call(
        &context,
        &json!(["eth_getStorageAt", [STORE_CONTRACT, slot(1), "0x1"]]),
    )
    .await;
    assert_ne!(head_slot, block1_slot);
    assert_eq!(head_slot, json!(format!("{:#066x}", 0x66)));
    assert_eq!(block1_slot, json!(format!("{:#066x}", 0x11)));

    let compared: usize = recorded.iter().map(|(_, answers)| answers.len()).sum();
    assert_eq!(recorded.len(), RECORDED.len());
    assert!(compared > 150, "only {compared} answers recorded");
    for (header, answers) in &recorded {
        let n = header.number;
        assert!(n < edge, "block {n} is below the disk edge");
        assert!(
            !store.has_state_root(header.state_root).expect("has"),
            "block {n} is no longer live"
        );
        for (request, live_answer) in answers {
            let archived_answer = call(&context, request).await;
            assert_eq!(
                &archived_answer, live_answer,
                "block {n}: {} {} answered differently once archived",
                request[0], request[1]
            );
        }
    }

    // `eth_capabilities` advertises the archive.
    let capabilities = call(&context, &json!(["eth_capabilities", []])).await;
    let expected_state = json!({
        "disabled": false,
        "oldestBlock": "0x0",
        "deleteStrategy": {"type": "archive"},
    });
    assert_eq!(capabilities["state"], expected_state);
    assert_eq!(capabilities["stateproofs"], expected_state);

    // The live/archived boundary seen from the VM database.
    let old = &headers[3];
    assert!(!store.has_state_root(old.state_root).expect("has"));
    assert!(
        store
            .has_historical_state_at(old.number, old.state_root)
            .expect("has")
    );
    assert!(
        StoreVmDatabase::new(store.clone(), old.clone()).is_err(),
        "execution still requires live state"
    );
    let read_only =
        StoreVmDatabase::new_read_only(store.clone(), old.clone()).expect("read-only database");
    assert!(read_only.is_historical());
    let live = StoreVmDatabase::new_read_only(store.clone(), headers[HEAD as usize].clone())
        .expect("read-only database at the head");
    assert!(!live.is_historical());
}

/// Plain archives read history but cannot prove it.
#[tokio::test(flavor = "multi_thread")]
async fn plain_archive_serves_reads_but_not_proofs() {
    let key = sender_key();
    let sender = sender_address(&key);
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, _archive) = new_node(dir.path(), ArchiveMode::Plain, genesis(sender)).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let context = context_without_p2p(store.clone());

    let mut parent = store.get_block_header(0).expect("read").expect("genesis");
    for n in 1..=140 {
        parent = extend_chain(&store, &blockchain, &parent, n, 12)
            .pop()
            .expect("block built")
            .header;
        store
            .forkchoice_update(vec![], n, parent.hash(), None, None)
            .await
            .expect("forkchoice update");
    }
    store.wait_for_persistence_idle().await.expect("flush");
    assert!(store.disk_edge_block().expect("edge") > Some(2));

    let value = call(
        &context,
        &json!(["eth_getStorageAt", [STORE_CONTRACT, slot(3), "0x1"]]),
    )
    .await;
    assert_eq!(value, json!(format!("{:#066x}", 0x3333)));

    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "eth_getProof",
        "params": [STORE_CONTRACT, [slot(3)], "0x1"],
    });
    let response = call_http(&context, body.to_string()).await;
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("archive keeps no trie nodes"),
        "unexpected response: {response}"
    );

    let capabilities = call(&context, &json!(["eth_capabilities", []])).await;
    assert_eq!(
        capabilities["state"]["deleteStrategy"],
        json!({"type": "archive"})
    );
    assert_ne!(capabilities["stateproofs"], capabilities["state"]);
}
