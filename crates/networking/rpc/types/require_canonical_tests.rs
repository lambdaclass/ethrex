//! EIP-1898 `requireCanonical`, asked for over the public JSON-RPC entry points.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::witness_sync::{WitnessSyncConfig, WitnessSyncCoordinator};
use ethrex_common::types::{
    Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount,
    Withdrawal,
};
use ethrex_common::{Address, H256, U256};
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};

use crate::rpc::{map_http_requests, serve_read_only_http_request};
use crate::test_utils::{TEST_GENESIS, TestContext, call_http, context_without_p2p};

const NOT_CANONICAL: i64 = -32000;
const NOT_FOUND: i64 = -32001;
const INVALID_PARAMS: i64 = -32602;

/// Returns its own balance, which every block of the fixture changes.
const ACCOUNT: Address = Address::repeat_byte(0xc1);
/// `SELFBALANCE; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN`.
const RETURN_BALANCE: &str = "4760005260206000f3";
/// The EIP-4788 contract, which keeps a beacon root of each block.
const BEACON_ROOTS: &str = "0x000f3df6d732807ef1319fb7b8bb8522d0beac02";

/// Two executed blocks at height 1, each with a state of its own, one of them canonical.
struct Fork {
    context: TestContext,
    canonical: BlockHeader,
    sibling: BlockHeader,
}

impl Fork {
    async fn new() -> Self {
        let store = store_at_genesis().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let canonical = add_child(&store, &genesis, 1).header;
        let sibling = add_child(&store, &genesis, 2).header;
        store
            .forkchoice_update(vec![], 1, canonical.hash(), None, None)
            .await
            .unwrap();
        Self {
            context: context_without_p2p(store),
            canonical,
            sibling,
        }
    }

    /// A node syncing with witnesses, whose verified head is the canonical block 1. Its own
    /// storage is still at genesis and knows of block 1 only the sibling's header.
    async fn behind_witness_head() -> Self {
        let producer = store_at_genesis().await;
        let genesis = producer.get_block_header(0).unwrap().unwrap();
        let head = add_child(&producer, &genesis, 1);
        let sibling = add_child(&producer, &genesis, 2).header;
        let witness = Blockchain::default_with_store(producer)
            .generate_witness_for_blocks(std::slice::from_ref(&head))
            .await
            .unwrap();

        let store = store_at_genesis().await;
        store
            .add_block_headers(vec![sibling.clone()])
            .await
            .unwrap();
        let witness_sync = Arc::new(WitnessSyncCoordinator::new(
            store.get_chain_config(),
            WitnessSyncConfig::default(),
        ));
        let context = context_without_p2p(store);
        context
            .blockchain
            .enable_witness_sync(Arc::clone(&witness_sync))
            .unwrap();
        witness_sync
            .validate_and_apply_witness_block(&head, witness, ethrex_crypto::native_crypto_arc())
            .unwrap();
        Self {
            context,
            canonical: head.header,
            sibling,
        }
    }

    /// The six methods of EIP-1898, each with its params before the block.
    fn state_methods(&self) -> Vec<(&'static str, Vec<Value>)> {
        let root_slot = format!("{:#x}", self.canonical.timestamp % 8191 + 8191);
        vec![
            ("eth_getBalance", vec![json!(ACCOUNT)]),
            (
                "eth_getStorageAt",
                vec![json!(BEACON_ROOTS), json!(root_slot)],
            ),
            ("eth_getTransactionCount", vec![json!(ACCOUNT)]),
            ("eth_getCode", vec![json!(ACCOUNT)]),
            ("eth_call", vec![json!({"to": ACCOUNT})]),
            ("eth_getProof", vec![json!(ACCOUNT), json!([])]),
        ]
    }

    /// The answer to one request. The path the authenticated port and L2 nodes dispatch
    /// through SHALL agree with the public one.
    async fn ask(&self, method: &str, params: Vec<Value>) -> Value {
        let request = request(1, method, params);
        let answer = call_http(&self.context, request.to_string()).await;
        let tree = map_http_requests(
            &serde_json::from_value(request).unwrap(),
            (*self.context).clone(),
        )
        .await;
        match tree {
            Ok(result) => assert_eq!(answer["result"], result, "{method}"),
            Err(error) => {
                let error = crate::utils::RpcErrorMetadata::from(error);
                assert_eq!(answer["error"]["code"], error.code, "{method}");
            }
        }
        answer
    }

    /// Every method's answer at `block`, asked alone, SHALL be the one it gets in a batch,
    /// where every request is sent twice so that account reads are shared.
    async fn ask_state_methods(&self, block: Value) -> Vec<(&'static str, Value)> {
        let mut alone = Vec::new();
        let mut batch = Vec::new();
        for (method, mut params) in self.state_methods() {
            params.push(block.clone());
            batch.push(request(1, method, params.clone()));
            batch.push(request(1, method, params.clone()));
            alone.push((method, self.ask(method, params).await));
        }
        let batched = call_http(&self.context, Value::from(batch).to_string()).await;
        let batched = batched.as_array().unwrap();
        assert_eq!(batched.len(), alone.len() * 2);
        for ((method, answer), pair) in alone.iter().zip(batched.chunks(2)) {
            assert_eq!(&pair[0], answer, "{method} in a batch at {block}");
            assert_eq!(&pair[1], answer, "{method} in a batch at {block}");
        }
        alone
    }

    async fn assert_state_methods_fail(&self, block: Value, code: i64) {
        for (method, answer) in self.ask_state_methods(block.clone()).await {
            assert_eq!(
                answer["error"]["code"], code,
                "{method} at {block}: {answer}"
            );
        }
    }
}

async fn store_at_genesis() -> Store {
    let mut genesis: Genesis = serde_json::from_str(TEST_GENESIS).unwrap();
    genesis.alloc.insert(
        ACCOUNT,
        GenesisAccount {
            code: Bytes::from(hex::decode(RETURN_BALANCE).unwrap()),
            storage: Default::default(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(genesis).await.unwrap();
    store
}

/// Executes and stores a child of `parent` that pays `amount` gwei to [`ACCOUNT`].
fn add_child(store: &Store, parent: &BlockHeader, amount: u64) -> Block {
    let blockchain = Blockchain::default_with_store(store.clone());
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: ACCOUNT,
        random: H256::zero(),
        withdrawals: Some(vec![Withdrawal {
            index: 0,
            validator_index: 0,
            address: ACCOUNT,
            amount,
        }]),
        beacon_root: Some(H256::from_low_u64_be(amount)),
        slot_number: None,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, store, Bytes::new()).unwrap();
    let block = blockchain.build_payload(template).unwrap().payload;
    blockchain.add_block(block.clone()).unwrap();
    block
}

fn request(id: u64, method: &str, params: Vec<Value>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn by_hash(hash: H256, require_canonical: Value) -> Value {
    json!({"blockHash": hash, "requireCanonical": require_canonical})
}

const UNKNOWN: H256 = H256::repeat_byte(0x99);

#[tokio::test]
async fn non_canonical_hash_with_true_is_refused() {
    let fork = Fork::new().await;
    fork.assert_state_methods_fail(by_hash(fork.sibling.hash(), json!(true)), NOT_CANONICAL)
        .await;
}

#[tokio::test]
async fn unknown_hash_with_true_is_not_found() {
    let fork = Fork::new().await;
    fork.assert_state_methods_fail(by_hash(UNKNOWN, json!(true)), NOT_FOUND)
        .await;
}

#[tokio::test]
async fn canonical_hash_with_true_is_answered() {
    let fork = Fork::new().await;
    let expected = fork.ask_state_methods(json!("0x1")).await;
    assert!(expected.iter().all(|(_, a)| a.get("result").is_some()));
    let block = by_hash(fork.canonical.hash(), json!(true));
    assert_eq!(fork.ask_state_methods(block).await, expected);
}

/// `null` counts as `false`, as in geth.
#[tokio::test]
async fn non_canonical_hash_without_true_answers_from_that_block() {
    let fork = Fork::new().await;
    let hash = fork.sibling.hash();
    let expected = fork.ask_state_methods(json!(hash)).await;
    assert_eq!(expected[0].1["result"], "0x77359400", "2 gwei");
    let canonical = fork.ask_state_methods(json!("0x1")).await;
    // Nonce and code are the same in both blocks; everything else is told apart.
    for index in [0, 1, 4, 5] {
        assert_ne!(expected[index], canonical[index]);
    }
    for block in [
        json!({"blockHash": hash}),
        by_hash(hash, json!(false)),
        by_hash(hash, Value::Null),
    ] {
        assert_eq!(fork.ask_state_methods(block).await, expected);
    }
}

#[tokio::test]
async fn unknown_hash_without_true_is_not_found() {
    let fork = Fork::new().await;
    for block in [
        json!({"blockHash": UNKNOWN}),
        by_hash(UNKNOWN, json!(false)),
        by_hash(UNKNOWN, Value::Null),
    ] {
        fork.assert_state_methods_fail(block, NOT_FOUND).await;
    }
}

#[tokio::test]
async fn non_boolean_values_are_invalid_params() {
    let fork = Fork::new().await;
    for value in [json!("true"), json!(1), json!(0), json!([]), json!({})] {
        let block = by_hash(fork.canonical.hash(), value.clone());
        fork.assert_state_methods_fail(block, INVALID_PARAMS).await;
        let block = json!({"blockNumber": "0x1", "requireCanonical": value});
        fork.assert_state_methods_fail(block, INVALID_PARAMS).await;
    }
}

#[tokio::test]
async fn block_numbers_take_any_boolean_or_null() {
    let fork = Fork::new().await;
    let expected = fork.ask_state_methods(json!("0x1")).await;
    for value in [json!(true), json!(false), Value::Null] {
        let block = json!({"blockNumber": "0x1", "requireCanonical": value});
        assert_eq!(fork.ask_state_methods(block).await, expected);
    }
}

/// Requests of one batch naming the same hash with and without `requireCanonical` SHALL not
/// share an answer.
#[tokio::test]
async fn a_batch_keeps_both_forms_of_a_hash_apart() {
    let fork = Fork::new().await;
    let hash = fork.sibling.hash();
    let loose = by_hash(hash, json!(false));
    let strict = by_hash(hash, json!(true));
    let batch: Vec<Value> = [&loose, &strict, &loose, &strict]
        .into_iter()
        .map(|block| request(1, "eth_getBalance", vec![json!(ACCOUNT), block.clone()]))
        .collect();
    let answers = call_http(&fork.context, Value::from(batch).to_string()).await;
    for index in [0, 2] {
        assert_eq!(answers[index]["result"], "0x77359400", "{answers}");
    }
    for index in [1, 3] {
        assert_eq!(answers[index]["error"]["code"], NOT_CANONICAL, "{answers}");
    }
}

/// The other methods that take a block hash object SHALL refuse a non-canonical one too, and
/// keep their answer for an unknown one.
#[tokio::test]
async fn other_methods_refuse_a_non_canonical_hash() {
    let fork = Fork::new().await;
    let call = json!({"to": ACCOUNT});
    let null = json!({"result": null});
    let error = |code: i64| json!({"error": code});
    for (method, before, after, unknown) in [
        (
            "eth_estimateGas",
            vec![call.clone()],
            vec![],
            error(NOT_FOUND),
        ),
        (
            "eth_createAccessList",
            vec![call.clone()],
            vec![],
            error(NOT_FOUND),
        ),
        (
            "eth_getStorageValues",
            vec![json!({BEACON_ROOTS: ["0x0"]})],
            vec![],
            error(NOT_FOUND),
        ),
        (
            "eth_simulateV1",
            vec![json!({"blockStateCalls": [{}]})],
            vec![],
            error(NOT_CANONICAL),
        ),
        (
            "debug_traceCall",
            vec![call],
            vec![json!({"tracer": "callTracer"})],
            error(-32603),
        ),
        ("eth_getBlockReceipts", vec![], vec![], null.clone()),
        ("eth_getBlockAccessList", vec![], vec![], null.clone()),
        (
            "eth_getBlockTransactionCountByHash",
            vec![],
            vec![],
            null.clone(),
        ),
        ("eth_getUncleCountByBlockHash", vec![], vec![], null.clone()),
        (
            "eth_getRawTransactionByBlockHashAndIndex",
            vec![],
            vec![json!("0x0")],
            null,
        ),
        (
            "debug_getRawBlockAccessList",
            vec![],
            vec![],
            error(NOT_FOUND),
        ),
    ] {
        let params = |hash| {
            let block = vec![by_hash(hash, json!(true))];
            [before.clone(), block, after.clone()].concat()
        };
        let answer = fork.ask(method, params(fork.sibling.hash())).await;
        assert_eq!(answer["error"]["code"], NOT_CANONICAL, "{method}: {answer}");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains("canonical"), "{method}: {message}");
        let answer = fork.ask(method, params(UNKNOWN)).await;
        match unknown.get("error") {
            Some(code) => assert_eq!(&answer["error"]["code"], code, "{method}: {answer}"),
            None => assert!(answer["result"].is_null(), "{method}: {answer}"),
        }
        assert_eq!(
            answer.get("error").is_some(),
            unknown.get("error").is_some()
        );
    }
}

/// Receipts kept in the result cache SHALL not answer for a block that is not canonical.
#[tokio::test]
async fn cached_receipts_do_not_skip_the_canonical_check() {
    let fork = Fork::new().await;
    for (hash, is_canonical) in [(fork.sibling.hash(), false), (fork.canonical.hash(), true)] {
        let loose = request(1, "eth_getBlockReceipts", vec![json!(hash)]);
        let kept = call_http(&fork.context, loose.to_string()).await;
        assert!(kept["result"].is_array(), "{kept}");
        assert!(fork.context.result_cache.cached_receipts(&hash).is_some());

        let strict = vec![by_hash(hash, json!(true))];
        let strict = request(1, "eth_getBlockReceipts", strict);
        let answer = call_http(&fork.context, strict.to_string()).await;
        if is_canonical {
            assert_eq!(answer, kept);
        } else {
            assert_eq!(answer["error"]["code"], NOT_CANONICAL, "{answer}");
        }
    }
}

/// Read-only replicas keep their own check, which runs first: it answers -32000 for an
/// unknown hash and takes no `null`.
#[tokio::test]
async fn replicas_keep_their_own_check() {
    let fork = Fork::new().await;
    for (hash, value, code) in [
        (fork.sibling.hash(), json!(true), Some(NOT_CANONICAL)),
        (UNKNOWN, json!(true), Some(NOT_CANONICAL)),
        (UNKNOWN, json!(false), Some(NOT_FOUND)),
        (fork.canonical.hash(), Value::Null, Some(INVALID_PARAMS)),
        (fork.canonical.hash(), json!(1), Some(INVALID_PARAMS)),
        (fork.canonical.hash(), json!(true), None),
        (fork.sibling.hash(), json!(false), None),
    ] {
        for (method, mut params) in fork.state_methods() {
            params.push(by_hash(hash, value.clone()));
            let body = request(1, method, params).to_string();
            let http = axum::extract::Request::new(axum::body::Body::from(body));
            let response = serve_read_only_http_request(&fork.context, http, |_| true).await;
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            match code {
                Some(code) => assert_eq!(answer["error"]["code"], code, "{method}: {answer}"),
                None => assert!(answer.get("result").is_some(), "{method}: {answer}"),
            }
        }
    }
}

/// The verified witness head SHALL count as canonical while local storage does not know it.
/// The code asked for is the one every block runs, which its witness therefore holds.
/// `eth_getProof` is left out: it is answered from local storage only.
#[tokio::test]
async fn witness_head_hash_with_true_is_answered() {
    let node = Fork::behind_witness_head().await;
    let hash = node.canonical.hash();
    let stored = node.context.storage.get_block_number_sync(hash).unwrap();
    assert_eq!(stored, None);
    let timestamp = node.canonical.timestamp;
    let root_slot = format!("{:#x}", timestamp % 8191 + 8191);
    let root_call =
        json!({"from": ACCOUNT, "to": BEACON_ROOTS, "data": format!("{timestamp:#066x}")});
    let root = json!(H256::from_low_u64_be(1));
    for (method, params, result) in [
        (
            "eth_getBalance",
            vec![json!(ACCOUNT)],
            Some(json!("0x3b9aca00")),
        ),
        (
            "eth_getStorageAt",
            vec![json!(BEACON_ROOTS), json!(root_slot)],
            Some(root.clone()),
        ),
        (
            "eth_getTransactionCount",
            vec![json!(ACCOUNT)],
            Some(json!("0x1")),
        ),
        ("eth_getCode", vec![json!(BEACON_ROOTS)], None),
        ("eth_call", vec![root_call], Some(root)),
    ] {
        let at = |block: Value| [params.clone(), vec![block]].concat();
        let latest = node.ask(method, at(json!("latest"))).await;
        assert!(latest.get("result").is_some(), "{method}: {latest}");
        let answer = node.ask(method, at(by_hash(hash, json!(true)))).await;
        assert_eq!(answer, latest, "{method}");
        if let Some(result) = result {
            assert_eq!(answer["result"], result, "{method}");
        }
    }
}

#[tokio::test]
async fn non_canonical_hash_with_true_is_refused_behind_a_witness_head() {
    let node = Fork::behind_witness_head().await;
    node.assert_state_methods_fail(by_hash(node.sibling.hash(), json!(true)), NOT_CANONICAL)
        .await;
}
