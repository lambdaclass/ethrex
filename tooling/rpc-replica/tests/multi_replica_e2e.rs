#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::{Blockchain, BlockchainOptions};
use ethrex_common::types::{
    Block, BlockHeader, EIP1559Transaction, Genesis, GenesisAccount, Transaction, TxKind,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rpc_replica::{
    BoundRpcReplica, RefreshOutcome, ReplicaConfig, ReplicaError, StorageBackendChoice,
};
use ethrex_storage::{DATADIR_LOCK_FILENAME, EngineType, Store};
use secp256k1::{Message, SECP256K1, SecretKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

/// Runs the tests of this file one at a time. One of them starts processes, and such a process
/// has copies of all open files between its fork and its exec. If another test closes a writer
/// store in that moment, the copy keeps the datadir locked, and its replica cannot open it.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const DEFAULT_BUILDER_GAS_CEIL: u64 = 30_000_000;
const ELASTICITY_MULTIPLIER: u64 = 2;
const CHAIN_ID: u64 = 424242;
const WRONG_CHAIN_ID: u64 = 999999;

/// Storage + event topic used by the test contract.
fn event_topic() -> H256 {
    H256::from_low_u64_be(0x0000_0000_dead_beef)
}

/// Deterministic test sender private key and address.
fn sender_identity() -> (SecretKey, Address) {
    let key = SecretKey::from_slice(&[0x11u8; 32]).expect("valid secp256k1 secret key");
    let pubkey = key.public_key(SECP256K1).serialize_uncompressed();
    let hash = keccak_hash(&pubkey[1..]);
    let addr = Address::from_slice(&hash[12..]);
    (key, addr)
}

fn contract_address() -> Address {
    Address::from_low_u64_be(0x0000_0000_0000_c0de)
}

fn recipient_address() -> Address {
    Address::from_low_u64_be(0x0000_0000_0000_b0b0)
}

/// Runtime bytecode:
/// - `calldatasize == 0`: `SLOAD(0)`, store at mem[0..32], `RETURN(0, 32)` (for `eth_call`)
/// - `calldatasize > 0`: `v = CALLDATALOAD(0)`, `SSTORE(0, v)`, `MSTORE(0, v)`,
///   `LOG1(0, 32, event_topic())`, `STOP`
fn storage_and_log_contract_bytecode() -> Bytes {
    let mut code = vec![
        0x36, // 0x00: CALLDATASIZE
        0x60, 0x0f, // 0x01..0x02: PUSH1 0x0f
        0x57, // 0x03: JUMPI
        0x60, 0x00, // 0x04..0x05: PUSH1 0x00
        0x54, // 0x06: SLOAD
        0x60, 0x00, // 0x07..0x08: PUSH1 0x00
        0x52, // 0x09: MSTORE
        0x60, 0x20, // 0x0a..0x0b: PUSH1 0x20
        0x60, 0x00, // 0x0c..0x0d: PUSH1 0x00
        0xf3, // 0x0e: RETURN
        0x5b, // 0x0f: JUMPDEST
        0x60, 0x00, // 0x10..0x11: PUSH1 0x00
        0x35, // 0x12: CALLDATALOAD
        0x80, // 0x13: DUP1
        0x60, 0x00, // 0x14..0x15: PUSH1 0x00
        0x55, // 0x16: SSTORE
        0x60, 0x00, // 0x17..0x18: PUSH1 0x00
        0x52, // 0x19: MSTORE
        0x7f, // 0x1a: PUSH32
    ];
    code.extend_from_slice(event_topic().as_bytes());
    code.extend_from_slice(&[
        0x60, 0x20, // PUSH1 0x20
        0x60, 0x00, // PUSH1 0x00
        0xa1, // LOG1
        0x00, // STOP
    ]);
    Bytes::from(code)
}

fn sign_eip1559_tx(
    key: &SecretKey,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Bytes,
) -> Transaction {
    let mut tx = EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(1_000_000_000_u64),
        max_fee_per_gas: U256::from(20_000_000_000_u64),
        gas_limit: 200_000,
        to: TxKind::Call(to),
        value,
        data,
        ..Default::default()
    };
    let (payload, _) = Transaction::EIP1559Transaction(tx.clone())
        .signing_payload()
        .expect("signing payload")
        .expect("signable tx");
    let msg = Message::from_digest(keccak_hash(&payload));
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, key)
        .serialize_compact();
    tx.signature_r = U256::from_big_endian(&sig[..32]);
    tx.signature_s = U256::from_big_endian(&sig[32..]);
    tx.signature_y_parity = U256::from(i32::from(rec_id) as u64);
    Transaction::EIP1559Transaction(tx)
}

fn test_engine_type() -> EngineType {
    EngineType::EthrexDbPureRust
}
fn expected_backend_label() -> &'static str {
    "ethrexdb-pure"
}
fn expected_backend_choice() -> StorageBackendChoice {
    StorageBackendChoice::EthrexDb
}

struct FixtureMetadata {
    chain_id: u64,
    sender: Address,
    contract: Address,
    recipient: Address,
    contract_code: Bytes,
    blocks: Vec<Block>,
    slot0_value: U256,
    transfer_amount: U256,
    contract_tx_hash: H256,
}

async fn create_fixture_datadir(
    dir: &Path,
    chain_id: u64,
    block_values: &[U256],
) -> FixtureMetadata {
    create_fixture_datadir_with_extra_balance(dir, chain_id, block_values, U256::zero()).await
}

async fn create_fixture_datadir_with_extra_balance(
    dir: &Path,
    chain_id: u64,
    block_values: &[U256],
    extra_genesis_balance: U256,
) -> FixtureMetadata {
    let (sender_key, sender) = sender_identity();
    let contract = contract_address();
    let recipient = recipient_address();
    let contract_code = storage_and_log_contract_bytecode();
    let transfer_amount = U256::from(1_000_000_000_000_000u64);

    let genesis_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/genesis/execution-api.json");
    let mut genesis: Genesis = serde_json::from_reader(
        fs::File::open(&genesis_path).expect("open execution-api genesis fixture"),
    )
    .expect("parse execution-api genesis");
    genesis.config.chain_id = chain_id;
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            code: Bytes::new(),
            storage: Default::default(),
            balance: U256::from(10_000_000_000_000_000_000u128) + extra_genesis_balance,
            nonce: 0,
        },
    );
    genesis.alloc.insert(
        contract,
        GenesisAccount {
            code: contract_code.clone(),
            storage: Default::default(),
            balance: U256::zero(),
            nonce: 1,
        },
    );

    let mut store = Store::new(dir, test_engine_type()).expect("open writable fixture store");
    store
        .set_commit_threshold_for_test(0)
        .expect("configure zero commit threshold for the writer fixture");
    store
        .add_initial_state(genesis)
        .await
        .expect("initialize genesis");

    let blockchain = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            precompute_witnesses: false,
            mempool_prewarm_enabled: false,
            ..Default::default()
        },
    );

    let mut parent: BlockHeader = (*store.get_latest_block_header()).clone();
    let mut blocks = Vec::with_capacity(block_values.len());
    let mut nonce = 0u64;
    let mut last_contract_tx_hash = H256::zero();
    let mut last_slot0_value = U256::zero();

    for &slot_val in block_values {
        let calldata = slot_val.to_big_endian();
        let contract_tx = sign_eip1559_tx(
            &sender_key,
            chain_id,
            nonce,
            contract,
            U256::zero(),
            Bytes::copy_from_slice(&calldata),
        );
        last_contract_tx_hash = contract_tx.hash(&NativeCrypto);
        last_slot0_value = slot_val;
        nonce += 1;

        let transfer_tx = sign_eip1559_tx(
            &sender_key,
            chain_id,
            nonce,
            recipient,
            transfer_amount,
            Bytes::new(),
        );
        nonce += 1;

        blockchain
            .add_transaction_to_pool(contract_tx)
            .await
            .expect("add contract tx");
        blockchain
            .add_transaction_to_pool(transfer_tx)
            .await
            .expect("add transfer tx");

        let number = parent.number + 1;
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: Address::from_low_u64_be(0xfeed),
            random: H256::from_low_u64_be(number),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::from_low_u64_be(number)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let payload = create_payload(&args, &store, Bytes::new()).expect("create payload");
        let block = blockchain
            .build_payload(payload)
            .expect("build payload")
            .payload;
        assert_eq!(
            block.body.transactions.len(),
            2,
            "fixture block #{number} must include both signed transactions"
        );
        blockchain
            .add_blocks_in_batch_verified(vec![block.clone()], &[], CancellationToken::new())
            .await
            .expect("commit block durably to disk");
        blockchain
            .remove_block_transactions_from_pool(&block)
            .expect("clear mempool");
        store
            .forkchoice_update(
                vec![(number, block.hash())],
                number,
                block.hash(),
                Some(number),
                Some(number),
            )
            .await
            .expect("apply forkchoice");
        parent = block.header.clone();
        blocks.push(block);
    }

    store
        .wait_for_persistence_idle()
        .await
        .expect("drain pending trie/block persistence before shutdown");
    store
        .checkpoint_inline_merkle_v2_through(parent.hash())
        .unwrap();
    store
        .shutdown()
        .await
        .expect("cleanly shutdown writer store");

    FixtureMetadata {
        chain_id,
        sender,
        contract,
        recipient,
        contract_code,
        blocks,
        slot0_value: last_slot0_value,
        transfer_amount,
        contract_tx_hash: last_contract_tx_hash,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileDigest {
    len: u64,
    mtime_nanos: u128,
    sha256: [u8; 32],
}

fn capture_dir_digest(root: &Path) -> BTreeMap<String, FileDigest> {
    let mut out = BTreeMap::new();
    capture_dir_digest_rec(root, root, &mut out);
    out
}

fn capture_dir_digest_rec(root: &Path, dir: &Path, out: &mut BTreeMap<String, FileDigest>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| e.expect("dir entry"))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
        if meta.is_dir() {
            capture_dir_digest_rec(root, &path, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .expect("strip prefix")
                .to_string_lossy()
                .into_owned();
            let bytes = fs::read(&path).expect("read file for digest");
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let digest: [u8; 32] = hasher.finalize().into();
            let mtime_nanos = meta
                .modified()
                .unwrap_or(SystemTime::UNIX_EPOCH)
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            out.insert(
                rel,
                FileDigest {
                    len: meta.len(),
                    mtime_nanos,
                    sha256: digest,
                },
            );
        }
    }
}

async fn rpc_call(client: &reqwest::Client, url: &str, method: &str, params: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let resp = client
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap_or_else(|e| panic!("HTTP POST {method} to {url} failed: {e}"));
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json::<Value>()
        .await
        .unwrap_or_else(|e| panic!("decode JSON for {method} failed: {e}"))
}

fn hex_u256_32(val: U256) -> String {
    let bytes = val.to_big_endian();
    format!("0x{}", hex::encode(bytes))
}

#[tokio::test]
async fn two_concurrent_replicas_share_one_datadir_with_bit_identical_reads_and_zero_mutations() {
    let _serial = SERIAL.lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let slot_val = U256::from(0x0000_0000_0000_cafeu64);
    let fixture = create_fixture_datadir(tmp.path(), CHAIN_ID, &[slot_val]).await;
    let head_block = fixture.blocks.last().expect("at least 1 block");

    // Capture full recursive file-list + mtime + SHA-256 digest before mounting any replica.
    let digest_before = capture_dir_digest(tmp.path());
    assert!(
        !digest_before.is_empty(),
        "fixture datadir must contain persisted database files"
    );

    let cfg1 = ReplicaConfig {
        datadir: tmp.path().to_path_buf(),
        http_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 0,
        storage_backend: expected_backend_choice(),
        refresh_interval: Duration::from_millis(200),
        rpc_gas_cap: 50_000_000,
    };
    let cfg2 = ReplicaConfig {
        datadir: tmp.path().to_path_buf(),
        http_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 0,
        storage_backend: StorageBackendChoice::Auto,
        refresh_interval: Duration::from_millis(200),
        rpc_gas_cap: 50_000_000,
    };

    // Mount TWO replicas concurrently against the EXACT SAME datadir (`LOCK_SH`).
    let replica1 = BoundRpcReplica::bind(cfg1)
        .await
        .expect("bind replica 1 read-only");
    let replica2 = BoundRpcReplica::bind(cfg2)
        .await
        .expect("bind replica 2 concurrently on same datadir");
    let url1 = format!("http://{}", replica1.local_addr());
    let url2 = format!("http://{}", replica2.local_addr());

    let cancel1 = CancellationToken::new();
    let cancel2 = CancellationToken::new();
    let task1 = tokio::spawn(replica1.serve(cancel1.clone()));
    let task2 = tokio::spawn(replica2.serve(cancel2.clone()));

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client");

    // Verify LOCK_SH blocks a concurrent writer (`LOCK_EX`) from opening the shared datadir.
    let writer_attempt = Store::new(tmp.path(), test_engine_type());
    assert!(
        writer_attempt.is_err(),
        "writer Store::new (LOCK_EX) must fail closed while read-only replicas hold LOCK_SH"
    );

    // Check /health on both replicas.
    for url in [&url1, &url2] {
        let health: Value = client
            .get(format!("{url}/health"))
            .send()
            .await
            .expect("GET /health")
            .json()
            .await
            .expect("health json");
        assert_eq!(health["status"], "ok");
        assert_eq!(health["mode"], "read-only-replica");
        assert_eq!(health["chainId"], CHAIN_ID);
        assert_eq!(health["blockNumber"], 1);
        assert_eq!(health["backend"], expected_backend_label());
        assert_eq!(
            health["blockHash"].as_str().unwrap(),
            format!("{:#x}", head_block.hash())
        );
    }

    // Exercise the full read-only RPC matrix on BOTH replicas and assert bit-identical answers.
    let contract_hex = format!("{:#x}", fixture.contract);
    let sender_hex = format!("{:#x}", fixture.sender);
    let recipient_hex = format!("{:#x}", fixture.recipient);
    let tx_hash_hex = format!("{:#x}", fixture.contract_tx_hash);
    let topic_hex = format!("{:#x}", event_topic());
    let expected_slot_hex = hex_u256_32(fixture.slot0_value);

    let read_cases: Vec<(&str, Value)> = vec![
        ("eth_chainId", json!([])),
        ("eth_blockNumber", json!([])),
        ("eth_getBalance", json!([recipient_hex, "latest"])),
        ("eth_getBalance", json!([sender_hex, "latest"])),
        ("eth_getCode", json!([contract_hex, "latest"])),
        ("eth_getStorageAt", json!([contract_hex, "0x0", "latest"])),
        ("eth_getTransactionCount", json!([sender_hex, "latest"])),
        (
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"]),
        ),
        ("eth_getBlockByNumber", json!(["0x1", true])),
        ("eth_getTransactionReceipt", json!([tx_hash_hex])),
        (
            "eth_getLogs",
            json!([{
                "fromBlock": "0x1",
                "toBlock": "0x1",
                "address": contract_hex,
                "topics": [topic_hex],
            }]),
        ),
        ("eth_syncing", json!([])),
        ("eth_config", json!([])),
        ("net_listening", json!([])),
        ("net_peerCount", json!([])),
        ("net_version", json!([])),
        ("web3_clientVersion", json!([])),
    ];

    for (method, params) in &read_cases {
        let (r1, r2) = tokio::join!(
            rpc_call(&client, &url1, method, params.clone()),
            rpc_call(&client, &url2, method, params.clone()),
        );
        assert_eq!(
            r1, r2,
            "replica 1 and replica 2 must return bit-identical responses for {method}"
        );
        assert!(
            r1.get("error").is_none(),
            "{method} unexpectedly returned an error: {r1}"
        );
    }

    // Spot-check exact ground-truth values.
    assert_eq!(
        rpc_call(&client, &url1, "eth_chainId", json!([])).await["result"],
        format!("{:#x}", fixture.chain_id)
    );
    assert_eq!(
        rpc_call(&client, &url1, "eth_blockNumber", json!([])).await["result"],
        "0x1"
    );
    assert_eq!(
        rpc_call(
            &client,
            &url1,
            "eth_getBalance",
            json!([recipient_hex, "latest"])
        )
        .await["result"],
        format!("{:#x}", fixture.transfer_amount)
    );
    assert_eq!(
        rpc_call(
            &client,
            &url1,
            "eth_getCode",
            json!([contract_hex, "latest"])
        )
        .await["result"],
        format!("0x{}", hex::encode(&fixture.contract_code))
    );
    assert_eq!(
        rpc_call(
            &client,
            &url1,
            "eth_getStorageAt",
            json!([contract_hex, "0x0", "latest"])
        )
        .await["result"],
        expected_slot_hex
    );
    assert_eq!(
        rpc_call(
            &client,
            &url1,
            "eth_getTransactionCount",
            json!([sender_hex, "latest"])
        )
        .await["result"],
        "0x2"
    );
    assert_eq!(
        rpc_call(
            &client,
            &url1,
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"])
        )
        .await["result"],
        expected_slot_hex
    );
    let block_res = rpc_call(&client, &url1, "eth_getBlockByNumber", json!(["0x1", true])).await;
    assert_eq!(
        block_res["result"]["hash"],
        format!("{:#x}", head_block.hash())
    );
    assert_eq!(
        block_res["result"]["transactions"]
            .as_array()
            .expect("txs array")
            .len(),
        2
    );
    let receipt_res = rpc_call(
        &client,
        &url1,
        "eth_getTransactionReceipt",
        json!([tx_hash_hex]),
    )
    .await;
    assert_eq!(receipt_res["result"]["status"], "0x1");
    assert_eq!(
        receipt_res["result"]["logs"]
            .as_array()
            .expect("logs array")
            .len(),
        1
    );
    let logs_res = rpc_call(
        &client,
        &url1,
        "eth_getLogs",
        json!([{
            "fromBlock": "0x1",
            "toBlock": "0x1",
            "address": contract_hex,
            "topics": [topic_hex],
        }]),
    )
    .await;
    let logs = logs_res["result"].as_array().expect("logs result array");
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["data"], expected_slot_hex);
    assert_eq!(
        rpc_call(&client, &url1, "eth_syncing", json!([])).await["result"],
        json!(false)
    );
    assert_eq!(
        rpc_call(&client, &url1, "net_listening", json!([])).await["result"],
        json!(false)
    );
    assert_eq!(
        rpc_call(&client, &url1, "net_peerCount", json!([])).await["result"],
        json!("0x0")
    );

    // Verify fail-closed rejection (-32601) of mutating, admin, engine, filter, and txpool RPCs.
    let rejected_cases = [
        ("eth_sendRawTransaction", json!(["0x00"])),
        ("eth_sendTransaction", json!([{}])),
        ("eth_newFilter", json!([{}])),
        ("engine_newPayloadV4", json!([])),
        ("engine_forkchoiceUpdatedV3", json!([])),
        ("admin_nodeInfo", json!([])),
        ("debug_setHead", json!(["0x0"])),
        ("txpool_status", json!([])),
    ];
    for (method, params) in rejected_cases {
        for url in [&url1, &url2] {
            let resp = rpc_call(&client, url, method, params.clone()).await;
            assert_eq!(
                resp["error"]["code"], -32601,
                "{method} must be rejected with -32601 on {url}, got: {resp}"
            );
        }
    }

    // Verify mixed JSON-RPC batch executes allowed reads and rejects disallowed method in-place.
    let batch_resp: Value = client
        .post(&url1)
        .json(&json!([
            {"jsonrpc": "2.0", "id": 10, "method": "eth_blockNumber", "params": []},
            {"jsonrpc": "2.0", "id": 11, "method": "eth_sendRawTransaction", "params": ["0x00"]},
            {"jsonrpc": "2.0", "id": 12, "method": "eth_chainId", "params": []}
        ]))
        .send()
        .await
        .expect("mixed batch POST")
        .json()
        .await
        .expect("mixed batch json");
    let arr = batch_resp.as_array().expect("batch array response");
    assert_eq!(arr.len(), 3);
    assert_eq!(arr[0]["id"], 10);
    assert_eq!(arr[0]["result"], "0x1");
    assert_eq!(arr[1]["id"], 11);
    assert_eq!(arr[1]["error"]["code"], -32601);
    assert_eq!(arr[2]["id"], 12);
    assert_eq!(arr[2]["result"], format!("{:#x}", fixture.chain_id));

    // Verify EIP-1898 `requireCanonical: true` accepts the canonical head hash and rejects a
    // noncanonical/unknown block hash fail-closed.
    let canon_ok = rpc_call(
        &client,
        &url1,
        "eth_getBalance",
        json!([
            recipient_hex,
            {"blockHash": format!("{:#x}", head_block.hash()), "requireCanonical": true}
        ]),
    )
    .await;
    assert_eq!(
        canon_ok["result"],
        format!("{:#x}", fixture.transfer_amount)
    );
    let noncanon_err = rpc_call(
        &client,
        &url1,
        "eth_getBalance",
        json!([
            recipient_hex,
            {"blockHash": format!("{:#x}", H256::repeat_byte(0x99)), "requireCanonical": true}
        ]),
    )
    .await;
    assert!(
        noncanon_err.get("error").is_some(),
        "requireCanonical:true for noncanonical/unknown hash must return an RPC error, got: {noncanon_err}"
    );
    // Escaped Unicode JSON key `\u0072equireCanonical` must also be enforced.
    let escaped_body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["{recipient_hex}",{{"blockHash":"{:#x}","\u0072equireCanonical":true}}]}}"#,
        H256::repeat_byte(0x99)
    );
    let escaped_err: Value = client
        .post(&url1)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(escaped_body)
        .send()
        .await
        .expect("escaped requireCanonical POST")
        .json()
        .await
        .expect("escaped requireCanonical json");
    assert_eq!(
        escaped_err["error"]["code"], -32000,
        "escaped \\u0072equireCanonical must be rejected with -32000, got: {escaped_err}"
    );

    // Guarded *ByHash* methods preserve exact -32602 parse errors and return null for noncanonical hashes.
    let bad_param_resp = rpc_call(
        &client,
        &url1,
        "eth_getTransactionByBlockHashAndIndex",
        json!([format!("{:#x}", H256::repeat_byte(0x99))]),
    )
    .await;
    assert_eq!(
        bad_param_resp["error"]["code"], -32602,
        "missing index param must return -32602, got: {bad_param_resp}"
    );
    let canon_tx_count = rpc_call(
        &client,
        &url1,
        "eth_getBlockTransactionCountByHash",
        json!([format!("{:#x}", head_block.hash())]),
    )
    .await;
    assert_eq!(canon_tx_count["result"], "0x2");
    let unknown_tx_count = rpc_call(
        &client,
        &url1,
        "eth_getBlockTransactionCountByHash",
        json!([format!("{:#x}", H256::repeat_byte(0x99))]),
    )
    .await;
    assert_eq!(unknown_tx_count["result"], Value::Null);

    // Verify malformed JSON returns standard JSON-RPC parse error (-32700) with null ID.
    let malformed_resp: Value = client
        .post(&url1)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{not-valid-json")
        .send()
        .await
        .expect("malformed JSON POST")
        .json()
        .await
        .expect("malformed JSON response");
    assert_eq!(malformed_resp["id"], Value::Null);
    assert_eq!(malformed_resp["error"]["code"], -32700);

    // Gracefully shut down both replicas.
    cancel1.cancel();
    cancel2.cancel();
    task1
        .await
        .expect("join replica 1")
        .expect("replica 1 clean shutdown");
    task2
        .await
        .expect("join replica 2")
        .expect("replica 2 clean shutdown");

    // Verify ZERO files/bytes/mtimes mutated in the shared datadir!
    let digest_after = capture_dir_digest(tmp.path());
    assert_eq!(
        digest_before, digest_after,
        "read-only RPC replicas must leave the shared datadir 100% byte-for-byte unchanged"
    );
    // Verify strictly read-only missing-lock-file rejection (P0-01): removing `.ethrex_datadir.lock`
    // must fail closed without recreating `.ethrex_datadir.lock` or modifying any file.
    let lock_path = tmp.path().join(DATADIR_LOCK_FILENAME);
    fs::remove_file(&lock_path).expect("remove lock file to test strict zero-mutation guard");
    let digest_without_lock = capture_dir_digest(tmp.path());
    let missing_lock_err = BoundRpcReplica::bind(ReplicaConfig {
        datadir: tmp.path().to_path_buf(),
        http_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 0,
        storage_backend: StorageBackendChoice::Auto,
        refresh_interval: Duration::ZERO,
        rpc_gas_cap: 50_000_000,
    })
    .await
    .err()
    .expect("missing .ethrex_datadir.lock must fail closed");
    assert!(
        matches!(missing_lock_err, ReplicaError::MissingLockFile { .. }),
        "expected MissingLockFile, got: {missing_lock_err:?}"
    );
    assert!(
        !lock_path.exists(),
        "failed bind must NEVER create .ethrex_datadir.lock"
    );
    assert_eq!(
        digest_without_lock,
        capture_dir_digest(tmp.path()),
        "failed bind must leave datadir 100% unchanged"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_refresh_atomically_swaps_snapshot_enforces_invariants_and_releases_old_lock() {
    let _serial = SERIAL.lock().await;
    use std::os::unix::fs::symlink;

    let root = TempDir::new().expect("root tempdir");
    let snap1 = root.path().join("snap_v1");
    let snap2 = root.path().join("snap_v2");
    let snap3 = root.path().join("snap_v3");
    let snap3_reorg = root.path().join("snap_v3_reorg");
    let snap_wrong_chain = root.path().join("snap_wrong_chain");
    let snap_wrong_genesis = root.path().join("snap_wrong_genesis");
    for d in [
        &snap1,
        &snap2,
        &snap3,
        &snap3_reorg,
        &snap_wrong_chain,
        &snap_wrong_genesis,
    ] {
        fs::create_dir(d).expect("mkdir snap");
    }

    let val1 = U256::from(0x1111u64);
    let val2 = U256::from(0x2222u64);
    let val3 = U256::from(0x3333u64);
    let val3_reorg = U256::from(0x4444u64);
    let f1 = create_fixture_datadir(&snap1, CHAIN_ID, &[val1]).await;
    let f2 = create_fixture_datadir(&snap2, CHAIN_ID, &[val1, val2]).await;
    let f3 = create_fixture_datadir(&snap3, CHAIN_ID, &[val1, val2, val3]).await;
    let f3_reorg = create_fixture_datadir(&snap3_reorg, CHAIN_ID, &[val1, val2, val3_reorg]).await;
    assert_ne!(
        f3.blocks.last().unwrap().hash(),
        f3_reorg.blocks.last().unwrap().hash(),
        "same-height reorg fixture must have distinct block #3 hash"
    );
    let _f_wrong_chain =
        create_fixture_datadir(&snap_wrong_chain, WRONG_CHAIN_ID, &[val1, val2]).await;
    let _f_wrong_genesis = create_fixture_datadir_with_extra_balance(
        &snap_wrong_genesis,
        CHAIN_ID,
        &[val1, val2],
        U256::from(1u64),
    )
    .await;

    let active_link = root.path().join("active");
    symlink(&snap1, &active_link).expect("initial symlink -> snap_v1");

    let flip_symlink = |target: &Path, tmp_name: &str| {
        let tmp_link = root.path().join(tmp_name);
        let _ = fs::remove_file(&tmp_link);
        symlink(target, &tmp_link).expect("create staging symlink");
        fs::rename(&tmp_link, &active_link).expect("atomic symlink rename");
    };

    let replica = BoundRpcReplica::bind(ReplicaConfig {
        datadir: active_link.clone(),
        http_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 0,
        storage_backend: StorageBackendChoice::Auto,
        refresh_interval: Duration::from_millis(50),
        rpc_gas_cap: 50_000_000,
    })
    .await
    .expect("bind replica on active symlink");

    let url = format!("http://{}", replica.local_addr());
    let state = replica.state();
    let cancel = CancellationToken::new();
    let server_task = tokio::spawn(replica.serve(cancel.clone()));

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client");
    let contract_hex = format!("{:#x}", f1.contract);

    // Initial head = block 1, slot0 = 0x1111.
    assert_eq!(
        rpc_call(&client, &url, "eth_blockNumber", json!([])).await["result"],
        "0x1"
    );
    assert_eq!(
        rpc_call(
            &client,
            &url,
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"])
        )
        .await["result"],
        hex_u256_32(val1)
    );
    assert_eq!(state.head_snapshot().snapshot_generation, 1);

    // Pin an in-flight snapshot handle from generation 1 across the swap to generation 2!
    let pinned_gen1 = state.load_active();
    assert_eq!(pinned_gen1.head().block_number, 1);

    // Atomically flip active symlink from snap_v1 -> snap_v2.
    flip_symlink(&snap2, "active.v2");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if state.head_snapshot().block_number == 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "replica failed to pick up snap_v2 within 5s (still at {:?})",
            state.head_snapshot()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(
        rpc_call(&client, &url, "eth_blockNumber", json!([])).await["result"],
        "0x2"
    );
    assert_eq!(
        rpc_call(
            &client,
            &url,
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"])
        )
        .await["result"],
        hex_u256_32(val2)
    );
    assert_eq!(
        state.head_snapshot().block_hash,
        f2.blocks.last().expect("block 2").hash()
    );
    assert!(state.head_snapshot().snapshot_generation >= 2);

    // While `pinned_gen1` is still held:
    // 1. snap_v1's LOCK_SH must still be held (writer cannot acquire LOCK_EX on snap_v1).
    assert!(
        Store::new(&snap1, test_engine_type()).is_err(),
        "snap_v1 LOCK_SH must remain held while an in-flight request pins generation 1"
    );
    // 2. Flipping to snap_v3 must be deferred cleanly (bounded retired generations = 1!).
    flip_symlink(&snap3, "active.v3");
    let deferred = state
        .refresh_if_changed()
        .await
        .expect_err("refresh must defer while retired generation is pinned");
    assert!(
        matches!(deferred, ReplicaError::RetiredGenerationDraining { .. }),
        "expected RetiredGenerationDraining, got: {deferred:?}"
    );

    // Release the in-flight generation 1 pin and verify snap_v1's LOCK_SH is released AND snap_v3
    // is picked up cleanly!
    drop(pinned_gen1);
    let release_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(writer) = Store::new(&snap1, test_engine_type()) {
            writer.shutdown().await.expect("shutdown snap1 writer");
            break;
        }
        assert!(
            tokio::time::Instant::now() < release_deadline,
            "snap_v1 LOCK_SH was not released after retired generation dropped"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let deadline_v3 = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if state.head_snapshot().block_number == 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline_v3,
            "replica failed to advance to snap_v3 after retired generation drained"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        state.head_snapshot().block_hash,
        f3.blocks.last().expect("block 3").hash()
    );
    assert_eq!(
        rpc_call(
            &client,
            &url,
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"])
        )
        .await["result"],
        hex_u256_32(val3)
    );

    // Shut down the periodic-polling replica cleanly, then mount a manual-refresh replica
    // (`refresh_interval: Duration::ZERO`) so background ticks can never race the deterministic
    // manual `refresh_if_changed()` invariant assertions below.
    cancel.cancel();
    server_task
        .await
        .expect("join periodic server")
        .expect("clean periodic shutdown");

    let manual_replica = BoundRpcReplica::bind(ReplicaConfig {
        datadir: active_link.clone(),
        http_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 0,
        storage_backend: StorageBackendChoice::Auto,
        refresh_interval: Duration::ZERO,
        rpc_gas_cap: 50_000_000,
    })
    .await
    .expect("bind manual-refresh replica on snap_v3");
    let manual_url = format!("http://{}", manual_replica.local_addr());
    let manual_state = manual_replica.state();
    let manual_cancel = CancellationToken::new();
    let manual_server_task = tokio::spawn(manual_replica.serve(manual_cancel.clone()));

    assert_eq!(
        manual_state.refresh_if_changed().await.expect("unchanged"),
        RefreshOutcome::Unchanged
    );

    // Same-height reorg at block #3 (snap_v3 -> snap_v3_reorg): MUST succeed with SameHeightReorg!
    flip_symlink(&snap3_reorg, "active.v3_reorg");
    let reorg_outcome = manual_state
        .refresh_if_changed()
        .await
        .expect("same-height reorg must be accepted");
    assert_eq!(reorg_outcome, RefreshOutcome::SameHeightReorg);
    assert_eq!(
        manual_state.head_snapshot().block_hash,
        f3_reorg.blocks.last().expect("reorg block 3").hash()
    );
    assert_eq!(
        rpc_call(
            &client,
            &manual_url,
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"])
        )
        .await["result"],
        hex_u256_32(val3_reorg)
    );
    // Deterministically wait for snap_v3 teardown to finish before subsequent invariant checks.
    let reorg_drain_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while manual_state.live_database_instances() > 1 {
        assert!(tokio::time::Instant::now() < reorg_drain_deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Flip symlink to a strictly older block height (snap_v1 = block 1 < block 3): MUST reject rollback!
    flip_symlink(&snap1, "active.rollback");
    let rollback_err = manual_state
        .refresh_if_changed()
        .await
        .expect_err("rollback to strictly older block number must fail closed");
    assert!(
        matches!(
            rollback_err,
            ReplicaError::HeadRollback {
                current: 3,
                candidate: 1
            }
        ),
        "expected HeadRollback, got: {rollback_err:?}"
    );

    // Flip symlink to same chain ID with different genesis hash: MUST reject!
    flip_symlink(&snap_wrong_genesis, "active.wrong_genesis");
    let genesis_err = manual_state
        .refresh_if_changed()
        .await
        .expect_err("different genesis hash sharing chain ID must fail closed");
    assert!(
        matches!(genesis_err, ReplicaError::GenesisMismatch { .. }),
        "expected GenesisMismatch, got: {genesis_err:?}"
    );

    // Flip symlink to a different chain ID: MUST fail closed and keep serving snap_v3_reorg!
    flip_symlink(&snap_wrong_chain, "active.wrong_chain");
    let chain_err = manual_state
        .refresh_if_changed()
        .await
        .expect_err("chain ID mismatch must fail closed");
    assert!(
        matches!(
            chain_err,
            ReplicaError::ChainIdMismatch {
                expected: CHAIN_ID,
                found: WRONG_CHAIN_ID
            }
        ),
        "unexpected error on chain ID mismatch: {chain_err:?}"
    );

    // Health endpoint reports consecutive refresh failures while continuing to serve snap_v3_reorg.
    let health: Value = client
        .get(format!("{manual_url}/health"))
        .send()
        .await
        .expect("GET /health")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["blockNumber"], 3);
    assert!(
        health["consecutiveRefreshFailures"]
            .as_u64()
            .unwrap_or_default()
            >= 3,
        "health should expose all 3 rejected refreshes: {health}"
    );
    assert_eq!(
        rpc_call(&client, &manual_url, "eth_blockNumber", json!([])).await["result"],
        "0x3",
        "replica must continue serving previous pinned snapshot after rejected refreshes"
    );

    manual_cancel.cancel();
    manual_server_task
        .await
        .expect("join manual server")
        .expect("clean manual shutdown");
}

struct ChildGuard {
    child: Option<std::process::Child>,
}

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child still owned").id()
    }

    fn wait_exit_bounded(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + timeout;
        let child = self.child.as_mut().expect("child still owned");
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.child = None;
                return status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let status = child.wait().expect("reap killed child");
                self.child = None;
                panic!("child process did not exit within {timeout:?} (killed: {status:?})");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

#[cfg(unix)]
#[tokio::test]
async fn two_cli_replica_processes_share_one_datadir_and_handle_sigint_and_sigterm() {
    let _serial = SERIAL.lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let slot_val = U256::from(0x55aa_1234u64);
    let fixture = create_fixture_datadir(tmp.path(), CHAIN_ID, &[slot_val]).await;
    let digest_before = capture_dir_digest(tmp.path());

    let bin = env!("CARGO_BIN_EXE_ethrex-rpc-replica");
    let port1 = free_loopback_port();
    let mut port2 = free_loopback_port();
    while port2 == port1 {
        port2 = free_loopback_port();
    }

    let spawn_child = |port: u16| {
        ChildGuard::new(
            Command::new(bin)
                .args([
                    "--datadir",
                    tmp.path().to_str().expect("utf8 path"),
                    "--http.addr",
                    "127.0.0.1",
                    "--http.port",
                    &port.to_string(),
                    "--storage-backend",
                    expected_backend_choice().as_str(),
                    "--refresh-ms",
                    "250",
                    "--log.level",
                    "warn",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn ethrex-rpc-replica child process"),
        )
    };

    let mut child1 = spawn_child(port1);
    let mut child2 = spawn_child(port2);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("http client");
    let url1 = format!("http://127.0.0.1:{port1}");
    let url2 = format!("http://127.0.0.1:{port2}");

    // Wait for both independent OS processes to bind and pass /health simultaneously.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    for url in [&url1, &url2] {
        loop {
            if let Ok(resp) = client.get(format!("{url}/health")).send().await
                && resp.status() == reqwest::StatusCode::OK
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "CLI replica at {url} failed to become healthy within 15s"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let contract_hex = format!("{:#x}", fixture.contract);
    let (c1, c2) = tokio::join!(
        rpc_call(
            &client,
            &url1,
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"])
        ),
        rpc_call(
            &client,
            &url2,
            "eth_call",
            json!([{"to": contract_hex, "data": "0x"}, "latest"])
        ),
    );
    assert_eq!(c1["result"], hex_u256_32(slot_val));
    assert_eq!(c1, c2);

    let rejected = rpc_call(&client, &url2, "eth_sendRawTransaction", json!(["0x00"])).await;
    assert_eq!(rejected["error"]["code"], -32601);

    // Exercise BOTH SIGINT (child 1) and SIGTERM (child 2) with bounded exit waits.
    for (sig, pid) in [("-INT", child1.pid()), ("-TERM", child2.pid())] {
        let status = Command::new("kill")
            .args([sig, &pid.to_string()])
            .status()
            .expect("send shutdown signal to child");
        assert!(status.success(), "kill {sig} must succeed");
    }

    let exit1 = child1.wait_exit_bounded(Duration::from_secs(10));
    let exit2 = child2.wait_exit_bounded(Duration::from_secs(10));
    assert!(
        exit1.success(),
        "child1 did not exit cleanly on SIGINT: {exit1:?}"
    );
    assert!(
        exit2.success(),
        "child2 did not exit cleanly on SIGTERM: {exit2:?}"
    );

    let digest_after = capture_dir_digest(tmp.path());
    assert_eq!(
        digest_before, digest_after,
        "two concurrent OS replica processes must leave shared datadir 100% unchanged"
    );
}
