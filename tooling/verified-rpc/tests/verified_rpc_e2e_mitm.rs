#![cfg(feature = "ethrexdb")]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! End-to-end integration & adversarial MitM spoofing tests for `ethrex-verified-rpc`.
//!
//! Spins up a real `ethrex-fork` JSON-RPC server backed by real `EthrexDB` (`EngineType::EthrexDbHybrid`)
//! serving real inline-Merkle v6 `eth_getProof` responses, then:
//! 1. Verifies `verified_get_balance`, `verified_get_nonce`, `verified_get_storage_at`,
//!    `verified_get_code`, cryptographic non-inclusion proofs, multi-slot + `BALANCE` + `BLOCKHASH`
//!    local LEVM `verified_call`, and the local read-only verified JSON-RPC proxy.
//! 2. Places a malicious MitM HTTP proxy in front of `ethrex-fork` and runs 8 active spoofing
//!    attacks (balance, storage slot, bytecode, existing-as-empty, absent-as-existing, block
//!    header hash, corrupted & truncated MPT proof nodes, mid-`verified_call` storage spoof, and
//!    ancestor `BLOCKHASH` header spoof), asserting 100% fail-closed rejection.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::{Json, Router, extract::State, routing::post};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{GenericTransaction, Genesis, GenesisAccount, TxKind},
};
use ethrex_fork::{ForkConfig, ForkEngine, ForkServerHandle, start_rpc_server};
use ethrex_storage::{EngineType, Store};
use ethrex_verified_rpc::{
    VerifiedRpcClient, VerifiedRpcConfig, VerifiedRpcError, chain_config_for_hardfork,
    start_verified_proxy,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const ALICE_BYTES: [u8; 20] = [0x11; 20];
const CONTRACT_BYTES: [u8; 20] = [0x22; 20];
const NON_EXISTENT_BYTES: [u8; 20] = [0x99; 20];

fn alice_addr() -> Address {
    Address::from(ALICE_BYTES)
}

fn contract_addr() -> Address {
    Address::from(CONTRACT_BYTES)
}

fn non_existent_addr() -> Address {
    Address::from(NON_EXISTENT_BYTES)
}

fn slot_h256(n: u64) -> H256 {
    let mut b = [0u8; 32];
    b[24..].copy_from_slice(&n.to_be_bytes());
    H256::from(b)
}

/// Build EVM runtime bytecode for our multi-slot test contract:
/// - Default (`calldata == 0x`): returns `SLOAD(0) + SLOAD(1) + SLOAD(2) + SLOAD(3) + BALANCE(alice)`.
/// - `calldata == 0x00..01` (32 bytes): returns `BLOCKHASH(NUMBER - 2)`.
fn build_oracle_vault_bytecode(alice: Address) -> Bytes {
    let mut code = Vec::new();
    // 0x00: CALLDATALOAD(0) == 1 ? jump to blockhash_dest
    code.extend_from_slice(&[0x60, 0x00, 0x35, 0x60, 0x01, 0x14, 0x60]);
    let dest_patch_idx = code.len();
    code.push(0x00); // patched below
    code.push(0x57); // JUMPI

    // Default branch: sum SLOAD(0..=3) + BALANCE(alice)
    code.extend_from_slice(&[
        0x60, 0x00, 0x54, // SLOAD(0)
        0x60, 0x01, 0x54, 0x01, // + SLOAD(1)
        0x60, 0x02, 0x54, 0x01, // + SLOAD(2)
        0x60, 0x03, 0x54, 0x01, // + SLOAD(3)
        0x73, // PUSH20 alice
    ]);
    code.extend_from_slice(alice.as_bytes());
    code.extend_from_slice(&[
        0x31, 0x01, // BALANCE + ADD
        0x60, 0x00, 0x52, // MSTORE(0)
        0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN(0, 32)
    ]);

    let blockhash_dest = u8::try_from(code.len()).expect("bytecode < 256 bytes");
    code[dest_patch_idx] = blockhash_dest;

    // BLOCKHASH branch: return BLOCKHASH(NUMBER - 2)
    code.extend_from_slice(&[
        0x5b, // JUMPDEST
        0x60, 0x02, // PUSH1 2
        0x43, // NUMBER
        0x03, // SUB -> NUMBER - 2
        0x40, // BLOCKHASH
        0x60, 0x00, 0x52, // MSTORE(0)
        0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN(0, 32)
    ]);

    Bytes::from(code)
}

struct TestNode {
    _dir: tempfile::TempDir,
    handle: ForkServerHandle,
    rpc_url: String,
    head_hash: H256,
    head_number: u64,
    head_state_root: H256,
    genesis_hash: H256,
    expected_contract_code: Bytes,
    alice_balance: U256,
    alice_nonce: u64,
    slot_values: [U256; 4],
}

async fn start_real_ethrexdb_rpc_node() -> TestNode {
    let dir = tempfile::tempdir().expect("tempdir");
    let alice = alice_addr();
    let contract = contract_addr();
    let alice_balance = U256::from(42u64) * U256::exp10(18);
    let alice_nonce = 7u64;
    let slot_values = [
        U256::from(1_000_000u64),
        U256::from(2_500_000u64),
        U256::from(3_750_000u64),
        U256::from(0xdead_beefu64),
    ];
    let contract_code = build_oracle_vault_bytecode(alice);

    {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open EthrexDB");
        let mut genesis = Genesis {
            config: chain_config_for_hardfork(1, "osaka").expect("osaka chain config"),
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };
        genesis.alloc.insert(
            alice,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: alice_balance,
                nonce: alice_nonce,
            },
        );
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                code: contract_code.clone(),
                storage: [
                    (U256::from(0u64), slot_values[0]),
                    (U256::from(1u64), slot_values[1]),
                    (U256::from(2u64), slot_values[2]),
                    (U256::from(3u64), slot_values[3]),
                ]
                .into_iter()
                .collect(),
                balance: U256::from(1_000u64),
                nonce: 1,
            },
        );
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown writer");
    }

    let mut cfg = ForkConfig {
        datadir: Some(dir.path().to_path_buf()),
        num_accounts: 0,
        ..Default::default()
    };
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));

    let engine = ForkEngine::new(cfg).expect("mount ethrex-fork over EthrexDB");
    assert_eq!(engine.backend_kind(), "ethrexdb-readonly-lock-sh");
    let genesis_hash = engine.head_header().hash();

    // Mine 2 blocks on top of genesis so block #2 has a real 2-hop parent chain (#2 -> #1 -> #0)
    // for cryptographic BLOCKHASH(NUMBER - 2) verification while preserving EthrexDB v6 proofs!
    engine.mine_blocks(2, Some(12)).expect("mine 2 blocks");

    let head_header = engine.head_header();
    let head_hash = head_header.hash();
    let head_number = head_header.number;
    let head_state_root = head_header.state_root;
    assert_eq!(head_number, 2);

    let handle = start_rpc_server(engine)
        .await
        .expect("start ethrex-fork RPC");
    let rpc_url = format!("http://{}", handle.local_addr);

    TestNode {
        _dir: dir,
        handle,
        rpc_url,
        head_hash,
        head_number,
        head_state_root,
        genesis_hash,
        expected_contract_code: contract_code,
        alice_balance,
        alice_nonce,
        slot_values,
    }
}

#[derive(Clone, Copy, Debug)]
enum AttackMode {
    /// Attack 1: Add +1 ETH to JSON `balance` while keeping original `accountProof`.
    SpoofBalance,
    /// Attack 2: Forge `storageProof[0].value` to `0xdeadbeefdeadbeef`.
    SpoofStorageSlot,
    /// Attack 3: Flip 1 byte in `eth_getCode` response bytecode.
    SpoofBytecode,
    /// Attack 4a: Claim an existing account is empty (`balance=0`, `accountProof=[]`).
    SpoofExistingAsEmpty,
    /// Attack 4b: Claim a non-existent account has 1 ETH while keeping its non-inclusion proof.
    SpoofAbsentAsExisting,
    /// Attack 5: Tamper with `eth_getBlockByHash` header `stateRoot` for the target block.
    SpoofBlockHeader,
    /// Attack 6a: Flip 1 bit inside the last node of `accountProof`.
    CorruptAccountProofNode,
    /// Attack 6b: Truncate the last node off `accountProof`.
    TruncateAccountProof,
    /// Attack 6c: Truncate the last node off `storageProof[0].proof`.
    TruncateStorageProof,
    /// Attack 7: Tamper with a storage value only when `eth_getProof` fetches storage slots
    /// mid-`verified_call`.
    SpoofStorageMidCall,
    /// Attack 8: Tamper with an ancestor block header fetched during `BLOCKHASH` walk.
    SpoofAncestorBlockHeader { target_hash: H256 },
}

struct MitmState {
    upstream_url: String,
    http: reqwest::Client,
    mode: AttackMode,
    intercepted_count: AtomicU64,
}

struct MitmHandle {
    url: String,
    state: Arc<MitmState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl Drop for MitmHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn start_mitm_proxy(upstream_url: &str, mode: AttackMode) -> MitmHandle {
    let state = Arc::new(MitmState {
        upstream_url: upstream_url.to_string(),
        http: reqwest::Client::new(),
        mode,
        intercepted_count: AtomicU64::new(0),
    });

    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind mitm");
    let addr = listener.local_addr().expect("mitm local_addr");

    let app = Router::new()
        .route("/", post(handle_mitm))
        .with_state(Arc::clone(&state));

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    MitmHandle {
        url: format!("http://{addr}"),
        state,
        shutdown_tx: Some(shutdown_tx),
    }
}

async fn handle_mitm(State(state): State<Arc<MitmState>>, Json(req): Json<Value>) -> Json<Value> {
    let method = req
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let params = req
        .get("params")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut resp: Value = state
        .http
        .post(&state.upstream_url)
        .json(&req)
        .send()
        .await
        .expect("forward to upstream")
        .json()
        .await
        .expect("parse upstream json");

    let Some(result) = resp.get_mut("result") else {
        return Json(resp);
    };

    match state.mode {
        AttackMode::SpoofBalance if method == "eth_getProof" => {
            if let Some(obj) = result.as_object_mut()
                && let Some(bal_hex) = obj.get("balance").and_then(|v| v.as_str())
            {
                let cur = U256::from_str_radix(bal_hex.trim_start_matches("0x"), 16)
                    .expect("parse balance");
                let spoofed = cur + U256::exp10(18);
                obj.insert("balance".to_string(), json!(format!("{spoofed:#x}")));
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::SpoofStorageSlot if method == "eth_getProof" => {
            if let Some(arr) = result
                .get_mut("storageProof")
                .and_then(|v| v.as_array_mut())
                && let Some(first) = arr.first_mut().and_then(|v| v.as_object_mut())
            {
                first.insert("value".to_string(), json!("0xdeadbeefdeadbeef"));
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::SpoofBytecode if method == "eth_getCode" => {
            if let Some(hex_s) = result.as_str() {
                let mut raw = hex::decode(hex_s.trim_start_matches("0x")).expect("decode code");
                assert!(!raw.is_empty(), "expected non-empty bytecode to tamper");
                raw[0] ^= 0xff;
                *result = json!(format!("0x{}", hex::encode(&raw)));
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::SpoofExistingAsEmpty if method == "eth_getProof" => {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("balance".to_string(), json!("0x0"));
                obj.insert("nonce".to_string(), json!("0x0"));
                obj.insert(
                    "storageHash".to_string(),
                    json!(format!("{:#x}", *EMPTY_TRIE_HASH)),
                );
                obj.insert(
                    "codeHash".to_string(),
                    json!(format!("{:#x}", *EMPTY_KECCAK_HASH)),
                );
                obj.insert("accountProof".to_string(), json!([]));
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::SpoofAbsentAsExisting if method == "eth_getProof" => {
            if let Some(obj) = result.as_object_mut() {
                obj.insert(
                    "balance".to_string(),
                    json!(format!("{:#x}", U256::exp10(18))),
                );
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::SpoofBlockHeader if method == "eth_getBlockByHash" => {
            if let Some(obj) = result.as_object_mut() {
                obj.insert(
                    "stateRoot".to_string(),
                    json!(format!("{:#x}", H256::repeat_byte(0xab))),
                );
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::CorruptAccountProofNode if method == "eth_getProof" => {
            if let Some(arr) = result
                .get_mut("accountProof")
                .and_then(|v| v.as_array_mut())
                && let Some(last) = arr.last_mut()
                && let Some(hex_s) = last.as_str()
            {
                let mut raw = hex::decode(hex_s.trim_start_matches("0x")).expect("decode node");
                assert!(!raw.is_empty());
                let mid = raw.len() / 2;
                raw[mid] ^= 0x01;
                *last = json!(format!("0x{}", hex::encode(&raw)));
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::TruncateAccountProof if method == "eth_getProof" => {
            if let Some(arr) = result
                .get_mut("accountProof")
                .and_then(|v| v.as_array_mut())
            {
                assert!(!arr.is_empty());
                arr.pop();
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::TruncateStorageProof if method == "eth_getProof" => {
            if let Some(arr) = result
                .get_mut("storageProof")
                .and_then(|v| v.as_array_mut())
                && let Some(first) = arr.first_mut().and_then(|v| v.as_object_mut())
                && let Some(proof) = first.get_mut("proof").and_then(|v| v.as_array_mut())
            {
                assert!(!proof.is_empty());
                proof.pop();
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::SpoofStorageMidCall if method == "eth_getProof" => {
            if let Some(arr) = result
                .get_mut("storageProof")
                .and_then(|v| v.as_array_mut())
                && !arr.is_empty()
                && let Some(first) = arr.first_mut().and_then(|v| v.as_object_mut())
            {
                first.insert("value".to_string(), json!("0x13371337"));
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        AttackMode::SpoofAncestorBlockHeader { target_hash } if method == "eth_getBlockByHash" => {
            let requested = params.first().and_then(|v| v.as_str()).unwrap_or("");
            if requested.eq_ignore_ascii_case(&format!("{target_hash:#x}"))
                && let Some(obj) = result.as_object_mut()
            {
                obj.insert("timestamp".to_string(), json!("0x99999999"));
                state.intercepted_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        _ => {}
    }

    Json(resp)
}

fn test_client_config() -> VerifiedRpcConfig {
    VerifiedRpcConfig {
        chain_config: chain_config_for_hardfork(1, "osaka").expect("osaka chain config"),
        ..Default::default()
    }
}

#[tokio::test]
async fn e2e_verified_reads_local_levm_call_and_proxy_over_real_ethrexdb() {
    let node = start_real_ethrexdb_rpc_node().await;
    let rpc_url = node.rpc_url.clone();
    let head_hash = node.head_hash;
    let head_number = node.head_number;
    let head_state_root = node.head_state_root;
    let genesis_hash = node.genesis_hash;
    let expected_code = node.expected_contract_code.clone();
    let alice_balance = node.alice_balance;
    let alice_nonce = node.alice_nonce;
    let slot_values = node.slot_values;

    // 1. Run all synchronous verified client reads + local LEVM verified_call inside spawn_blocking.
    let client = tokio::task::spawn_blocking(move || {
        // Verify constructor by trusted block hash.
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&rpc_url, head_hash, test_client_config())
                .expect("verified client from trusted block hash");
        assert_eq!(client.block_number(), head_number);
        assert_eq!(client.state_root(), head_state_root);

        // Also verify constructor by trusted (block_number, state_root): allows verified state
        // reads, and MUST fail closed on header-dependent verified_call and verified_get_block_hash!
        let client_by_root = VerifiedRpcClient::from_trusted_block_number_and_state_root(
            &rpc_url,
            head_number,
            head_state_root,
            test_client_config(),
        )
        .expect("verified client from trusted block number + state root");
        assert_eq!(client_by_root.block_hash(), head_hash);
        assert!(!client_by_root.is_header_authenticated());
        assert_eq!(
            client_by_root
                .verified_get_balance(alice_addr())
                .expect("state-root-only balance"),
            alice_balance
        );
        assert!(matches!(
            client_by_root.verified_get_block_hash(head_number - 1),
            Err(VerifiedRpcError::HeaderMismatch(_))
        ));
        assert!(matches!(
            client_by_root.verified_call(GenericTransaction {
                from: alice_addr(),
                to: TxKind::Call(contract_addr()),
                input: Bytes::new(),
                ..Default::default()
            }),
            Err(VerifiedRpcError::HeaderMismatch(_))
        ));

        // Verified EOA reads.
        assert_eq!(
            client.verified_get_balance(alice_addr()).expect("balance"),
            alice_balance
        );
        assert_eq!(
            client.verified_get_nonce(alice_addr()).expect("nonce"),
            alice_nonce
        );
        assert!(
            client
                .verified_get_code(alice_addr())
                .expect("eoa code")
                .is_empty()
        );

        // Verified non-existent account (cryptographic non-inclusion proof).
        assert_eq!(
            client
                .verified_get_balance(non_existent_addr())
                .expect("absent balance"),
            U256::zero()
        );
        assert_eq!(
            client
                .verified_get_nonce(non_existent_addr())
                .expect("absent nonce"),
            0
        );
        assert_eq!(
            client
                .verified_get_storage_at(non_existent_addr(), slot_h256(0))
                .expect("absent slot"),
            U256::zero()
        );

        // Verified contract bytecode & multi-slot storage reads.
        let code = client
            .verified_get_code(contract_addr())
            .expect("contract code");
        assert_eq!(code, expected_code);

        for (i, expected_val) in slot_values.iter().enumerate() {
            let val = client
                .verified_get_storage_at(contract_addr(), slot_h256(i as u64))
                .expect("verified slot");
            assert_eq!(val, *expected_val, "slot {i} mismatch");
        }
        // Unwritten storage slot must cryptographically prove 0.
        assert_eq!(
            client
                .verified_get_storage_at(contract_addr(), slot_h256(99))
                .expect("unwritten slot"),
            U256::zero()
        );

        // Fresh client (cold cache) executing local LEVM verified_call touching contract code,
        // 4 storage slots, and Alice's balance!
        let cold_client =
            VerifiedRpcClient::from_trusted_block_hash(&rpc_url, head_hash, test_client_config())
                .expect("cold verified client");
        let call_res = cold_client
            .verified_call(GenericTransaction {
                from: alice_addr(),
                to: TxKind::Call(contract_addr()),
                input: Bytes::new(),
                ..Default::default()
            })
            .expect("verified_call multi-slot sum + BALANCE");

        let expected_sum =
            slot_values[0] + slot_values[1] + slot_values[2] + slot_values[3] + alice_balance;
        assert_eq!(call_res.output.len(), 32);
        let actual_sum = U256::from_big_endian(&call_res.output);
        assert_eq!(actual_sum, expected_sum);
        assert!(call_res.gas_used > 21_000);
        assert!(call_res.proof_summary.accounts_verified >= 2);
        assert!(call_res.proof_summary.slots_verified >= 4);
        assert_eq!(
            call_res.proof_summary.code_bytes_verified,
            expected_code.len() as u64
        );
        eprintln!(
            "E2E verified_call (4 slots + BALANCE + code): gas={} summary={:?}",
            call_res.gas_used, call_res.proof_summary
        );

        // Verified BLOCKHASH(NUMBER - 2) via local LEVM (walks parent chain #2 -> #1 -> #0!).
        let mut mode_1 = [0u8; 32];
        mode_1[31] = 1;
        let bh_res = cold_client
            .verified_call(GenericTransaction {
                from: alice_addr(),
                to: TxKind::Call(contract_addr()),
                input: Bytes::copy_from_slice(&mode_1),
                ..Default::default()
            })
            .expect("verified_call BLOCKHASH(NUMBER - 2)");
        assert_eq!(bh_res.output.len(), 32);
        assert_eq!(H256::from_slice(&bh_res.output), genesis_hash);
        assert!(bh_res.proof_summary.block_headers_verified >= 2);
        eprintln!(
            "E2E verified_call BLOCKHASH(NUMBER-2): summary={:?}",
            bh_res.proof_summary
        );

        // Pre-Merge headers (non-zero PoW difficulty or missing baseFeePerGas) MUST be rejected by verified_call.
        let pre_merge_hdr = ethrex_common::types::BlockHeader {
            number: 15_000_000,
            difficulty: U256::from(1u64),
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };
        let pre_merge_client =
            VerifiedRpcClient::from_trusted_header(&rpc_url, pre_merge_hdr, test_client_config())
                .expect("construct pre-merge client");
        assert!(matches!(
            pre_merge_client.verified_call(GenericTransaction {
                to: TxKind::Call(contract_addr()),
                ..Default::default()
            }),
            Err(VerifiedRpcError::InvalidInput(_))
        ));

        cold_client
    })
    .await
    .expect("join blocking");

    // 2. Test the optional local read-only verified JSON-RPC proxy end-to-end.
    let mut proxy = start_verified_proxy(client, SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("start verified proxy");
    let proxy_url = format!("http://{}", proxy.local_addr);
    let http = reqwest::Client::new();

    let rpc = |method: &str, params: Value| {
        let http = http.clone();
        let url = proxy_url.clone();
        let method = method.to_string();
        async move {
            let v: Value = http
                .post(&url)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": method,
                    "params": params,
                }))
                .send()
                .await
                .expect("proxy http")
                .json()
                .await
                .expect("proxy json");
            v
        }
    };

    assert_eq!(rpc("eth_chainId", json!([])).await["result"], "0x1");
    assert_eq!(rpc("eth_blockNumber", json!([])).await["result"], "0x2");
    assert_eq!(
        rpc(
            "eth_getBalance",
            json!([format!("{:#x}", alice_addr()), "latest"])
        )
        .await["result"],
        format!("{alice_balance:#x}")
    );
    assert_eq!(
        rpc(
            "eth_getTransactionCount",
            json!([format!("{:#x}", alice_addr()), format!("{head_hash:#x}")])
        )
        .await["result"],
        format!("0x{alice_nonce:x}")
    );
    let call_resp = rpc(
        "eth_call",
        json!([
            {
                "from": format!("{:#x}", alice_addr()),
                "to": format!("{:#x}", contract_addr()),
                "data": "0x"
            },
            "latest"
        ]),
    )
    .await;
    let call_out = hex::decode(
        call_resp["result"]
            .as_str()
            .expect("proxy eth_call result")
            .trim_start_matches("0x"),
    )
    .expect("hex");
    let expected_sum =
        slot_values[0] + slot_values[1] + slot_values[2] + slot_values[3] + alice_balance;
    assert_eq!(U256::from_big_endian(&call_out), expected_sum);

    // Mismatched block tag MUST be rejected with -32602.
    let bad_tag = rpc(
        "eth_getBalance",
        json!([format!("{:#x}", alice_addr()), "0x1"]),
    )
    .await;
    assert_eq!(bad_tag["error"]["code"], -32602);

    // Unverified finality tags ("safe", "finalized") MUST be rejected with -32602.
    let safe_tag = rpc(
        "eth_getBalance",
        json!([format!("{:#x}", alice_addr()), "safe"]),
    )
    .await;
    assert_eq!(safe_tag["error"]["code"], -32602);

    // Block overrides (4th param on eth_call) and conflicting input/data MUST be rejected with -32602.
    let block_override_call = rpc(
        "eth_call",
        json!([
            { "to": format!("{:#x}", contract_addr()), "data": "0x" },
            "latest",
            null,
            { "timestamp": "0x1" }
        ]),
    )
    .await;
    assert_eq!(block_override_call["error"]["code"], -32602);

    let conflicting_data = rpc(
        "eth_call",
        json!([
            { "to": format!("{:#x}", contract_addr()), "input": "0x01", "data": "0x02" },
            "latest"
        ]),
    )
    .await;
    assert_eq!(conflicting_data["error"]["code"], -32602);

    // Excess params on eth_chainId MUST be rejected with -32602.
    let excess = rpc("eth_chainId", json!(["extra"])).await;
    assert_eq!(excess["error"]["code"], -32602);

    // Malformed eth_getBlockByNumber MUST return -32602 while valid non-matching block returns null.
    let malformed_blk = rpc("eth_getBlockByNumber", json!(["not-a-block", false])).await;
    assert_eq!(malformed_blk["error"]["code"], -32602);
    let other_blk = rpc("eth_getBlockByNumber", json!(["0x99", false])).await;
    assert!(other_blk.get("error").is_none());
    assert_eq!(other_blk.get("result"), Some(&Value::Null));

    // Pinned empty block returns verified header with exact non-zero RLP `size` and `withdrawals: []`.
    let pinned_blk = rpc("eth_getBlockByNumber", json!(["latest", false])).await;
    assert!(pinned_blk.get("error").is_none());
    assert_eq!(pinned_blk["result"]["hash"], format!("{head_hash:#x}"));
    let size_hex = pinned_blk["result"]["size"]
        .as_str()
        .expect("block size hex");
    assert!(u64::from_str_radix(size_hex.trim_start_matches("0x"), 16).expect("parse size") > 500);
    assert_eq!(pinned_blk["result"]["withdrawals"], json!([]));

    // eth_getBlockByNumber rejects 32-byte block hashes and EIP-1898 objects (-32602).
    let hash_as_num = rpc(
        "eth_getBlockByNumber",
        json!([format!("{head_hash:#x}"), false]),
    )
    .await;
    assert_eq!(hash_as_num["error"]["code"], -32602);

    // Mismatched chainId and conflicting legacy + EIP-1559 fee fields MUST fail with -32602.
    let bad_chain_id = rpc(
        "eth_call",
        json!([
            { "to": format!("{:#x}", contract_addr()), "chainId": "0x2" },
            "latest"
        ]),
    )
    .await;
    assert_eq!(bad_chain_id["error"]["code"], -32602);

    let conflicting_fees = rpc(
        "eth_call",
        json!([
            { "to": format!("{:#x}", contract_addr()), "gasPrice": "0x1", "maxFeePerGas": "0x2" },
            "latest"
        ]),
    )
    .await;
    assert_eq!(conflicting_fees["error"]["code"], -32602);

    // Notification with named params object MUST return HTTP 204 (no response per JSON-RPC 2.0).
    let named_notif = http
        .post(&proxy_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "eth_chainId",
            "params": {}
        }))
        .send()
        .await
        .expect("send named notification");
    assert_eq!(named_notif.status().as_u16(), 204);

    // EIP-1898 requireCanonical: true and empty blobVersionedHashes: [] MUST be rejected with -32602.
    let req_canon = rpc(
        "eth_getBalance",
        json!([
            format!("{:#x}", alice_addr()),
            { "blockHash": format!("{head_hash:#x}"), "requireCanonical": true }
        ]),
    )
    .await;
    assert_eq!(req_canon["error"]["code"], -32602);

    let empty_blobs = rpc(
        "eth_call",
        json!([
            { "to": format!("{:#x}", contract_addr()), "blobVersionedHashes": [] },
            "latest"
        ]),
    )
    .await;
    assert_eq!(empty_blobs["error"]["code"], -32602);

    // Malformed request object without "id" (`{}`) MUST return -32600 (NOT HTTP 204 notification).
    let empty_obj_resp: Value = http
        .post(&proxy_url)
        .json(&json!({}))
        .send()
        .await
        .expect("send empty object")
        .json()
        .await
        .expect("parse -32600 json");
    assert_eq!(empty_obj_resp["error"]["code"], -32600);

    // Malformed JSON body MUST return JSON-RPC -32700 Parse error.
    let parse_err: Value = http
        .post(&proxy_url)
        .body("{not valid json")
        .send()
        .await
        .expect("send malformed json")
        .json()
        .await
        .expect("parse -32700 json");
    assert_eq!(parse_err["error"]["code"], -32700);

    // JSON-RPC notification (no id) MUST return HTTP 204 No Content.
    let notif_resp = http
        .post(&proxy_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "eth_chainId",
            "params": []
        }))
        .send()
        .await
        .expect("send notification");
    assert_eq!(notif_resp.status().as_u16(), 204);

    // Mutating method MUST be rejected with -32601.
    let mutating = rpc("eth_sendRawTransaction", json!(["0x00"])).await;
    assert_eq!(mutating["error"]["code"], -32601);

    // Proof summary endpoint reports verified counts.
    let summary = rpc("ethrex_verifiedProofSummary", json!([])).await;
    assert!(summary["result"]["accountsVerified"].as_u64().unwrap_or(0) >= 2);

    proxy.shutdown();
    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_1_spoofed_account_balance_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;
    let mitm = start_mitm_proxy(&node.rpc_url, AttackMode::SpoofBalance).await;
    let url = mitm.url.clone();
    let head_hash = node.head_hash;

    let err = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_balance(alice_addr())
    })
    .await
    .expect("join")
    .expect_err("spoofed balance MUST fail closed");

    assert!(
        matches!(err, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity, got {err:?}"
    );
    assert!(mitm.state.intercepted_count.load(Ordering::Relaxed) >= 1);
    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_2_spoofed_storage_slot_value_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;
    let mitm = start_mitm_proxy(&node.rpc_url, AttackMode::SpoofStorageSlot).await;
    let url = mitm.url.clone();
    let head_hash = node.head_hash;

    let err = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_storage_at(contract_addr(), slot_h256(0))
    })
    .await
    .expect("join")
    .expect_err("spoofed storage slot MUST fail closed");

    assert!(
        matches!(err, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity, got {err:?}"
    );
    assert!(mitm.state.intercepted_count.load(Ordering::Relaxed) >= 1);
    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_3_spoofed_contract_bytecode_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;
    let mitm = start_mitm_proxy(&node.rpc_url, AttackMode::SpoofBytecode).await;
    let url = mitm.url.clone();
    let head_hash = node.head_hash;

    let err = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_code(contract_addr())
    })
    .await
    .expect("join")
    .expect_err("spoofed bytecode MUST fail closed");

    assert!(
        matches!(err, VerifiedRpcError::BytecodeMismatch(_)),
        "expected BytecodeMismatch, got {err:?}"
    );
    assert!(mitm.state.intercepted_count.load(Ordering::Relaxed) >= 1);
    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_4_spoofed_non_existent_and_existing_account_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;

    // 4a: Existing account spoofed as empty.
    let mitm_empty = start_mitm_proxy(&node.rpc_url, AttackMode::SpoofExistingAsEmpty).await;
    let url_a = mitm_empty.url.clone();
    let head_hash = node.head_hash;
    let err_a = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url_a, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_balance(alice_addr())
    })
    .await
    .expect("join")
    .expect_err("spoofed empty account MUST fail closed");
    assert!(
        matches!(err_a, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity, got {err_a:?}"
    );
    assert!(mitm_empty.state.intercepted_count.load(Ordering::Relaxed) >= 1);

    // 4b: Non-existent account spoofed as funded.
    let mitm_funded = start_mitm_proxy(&node.rpc_url, AttackMode::SpoofAbsentAsExisting).await;
    let url_b = mitm_funded.url.clone();
    let err_b = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url_b, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_balance(non_existent_addr())
    })
    .await
    .expect("join")
    .expect_err("spoofed funded absent account MUST fail closed");
    assert!(
        matches!(err_b, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity, got {err_b:?}"
    );
    assert!(mitm_funded.state.intercepted_count.load(Ordering::Relaxed) >= 1);

    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_5_spoofed_block_header_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;
    let mitm = start_mitm_proxy(&node.rpc_url, AttackMode::SpoofBlockHeader).await;
    let url = mitm.url.clone();
    let head_hash = node.head_hash;

    let err = tokio::task::spawn_blocking(move || {
        VerifiedRpcClient::from_trusted_block_hash(&url, head_hash, test_client_config())
    })
    .await
    .expect("join")
    .expect_err("spoofed block header MUST fail closed");

    assert!(
        matches!(err, VerifiedRpcError::HeaderMismatch(_)),
        "expected HeaderMismatch, got {err:?}"
    );
    assert!(mitm.state.intercepted_count.load(Ordering::Relaxed) >= 1);
    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_6_corrupted_and_truncated_mpt_proof_nodes_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;
    let head_hash = node.head_hash;

    // 6a: 1-bit flip in accountProof node.
    let mitm_corrupt = start_mitm_proxy(&node.rpc_url, AttackMode::CorruptAccountProofNode).await;
    let url_a = mitm_corrupt.url.clone();
    let err_a = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url_a, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_balance(alice_addr())
    })
    .await
    .expect("join")
    .expect_err("bit-flipped accountProof MUST fail closed");
    assert!(
        matches!(err_a, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity, got {err_a:?}"
    );
    assert!(mitm_corrupt.state.intercepted_count.load(Ordering::Relaxed) >= 1);

    // 6b: Truncated accountProof.
    let mitm_trunc_acct = start_mitm_proxy(&node.rpc_url, AttackMode::TruncateAccountProof).await;
    let url_b = mitm_trunc_acct.url.clone();
    let err_b = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url_b, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_balance(alice_addr())
    })
    .await
    .expect("join")
    .expect_err("truncated accountProof MUST fail closed");
    assert!(
        matches!(err_b, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity, got {err_b:?}"
    );
    assert!(
        mitm_trunc_acct
            .state
            .intercepted_count
            .load(Ordering::Relaxed)
            >= 1
    );

    // 6c: Truncated storageProof.
    let mitm_trunc_slot = start_mitm_proxy(&node.rpc_url, AttackMode::TruncateStorageProof).await;
    let url_c = mitm_trunc_slot.url.clone();
    let err_c = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url_c, head_hash, test_client_config())
                .expect("init client");
        client.verified_get_storage_at(contract_addr(), slot_h256(0))
    })
    .await
    .expect("join")
    .expect_err("truncated storageProof MUST fail closed");
    assert!(
        matches!(err_c, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity, got {err_c:?}"
    );
    assert!(
        mitm_trunc_slot
            .state
            .intercepted_count
            .load(Ordering::Relaxed)
            >= 1
    );

    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_7_spoofed_storage_mid_verified_call_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;
    let mitm = start_mitm_proxy(&node.rpc_url, AttackMode::SpoofStorageMidCall).await;
    let url = mitm.url.clone();
    let head_hash = node.head_hash;

    let err = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url, head_hash, test_client_config())
                .expect("init client");
        client.verified_call(GenericTransaction {
            from: alice_addr(),
            to: TxKind::Call(contract_addr()),
            input: Bytes::new(),
            ..Default::default()
        })
    })
    .await
    .expect("join")
    .expect_err("mid-call storage spoof MUST fail closed");

    assert!(
        matches!(err, VerifiedRpcError::ProofIntegrity(_)),
        "expected ProofIntegrity propagated out of verified_call, got {err:?}"
    );
    assert!(mitm.state.intercepted_count.load(Ordering::Relaxed) >= 1);
    node.handle.shutdown();
}

#[tokio::test]
async fn mitm_attack_8_spoofed_ancestor_blockhash_header_rejected() {
    let node = start_real_ethrexdb_rpc_node().await;
    let genesis_hash = node.genesis_hash;
    let head_hash = node.head_hash;
    let mitm = start_mitm_proxy(
        &node.rpc_url,
        AttackMode::SpoofAncestorBlockHeader {
            target_hash: genesis_hash,
        },
    )
    .await;
    let url = mitm.url.clone();

    let err = tokio::task::spawn_blocking(move || {
        let client =
            VerifiedRpcClient::from_trusted_block_hash(&url, head_hash, test_client_config())
                .expect("init client");
        let mut mode_1 = [0u8; 32];
        mode_1[31] = 1;
        client.verified_call(GenericTransaction {
            from: alice_addr(),
            to: TxKind::Call(contract_addr()),
            input: Bytes::copy_from_slice(&mode_1),
            ..Default::default()
        })
    })
    .await
    .expect("join")
    .expect_err("spoofed ancestor header MUST fail closed");

    assert!(
        matches!(err, VerifiedRpcError::HeaderMismatch(_)),
        "expected HeaderMismatch propagated out of BLOCKHASH verified_call, got {err:?}"
    );
    assert!(mitm.state.intercepted_count.load(Ordering::Relaxed) >= 1);
    node.handle.shutdown();
}
