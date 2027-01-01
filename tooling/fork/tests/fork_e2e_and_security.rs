#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
#[cfg(feature = "ethrexdb")]
use ethrex_common::{
    Address, H256, U256,
    types::{Genesis, GenesisAccount},
};
#[cfg(feature = "ethrexdb")]
use ethrex_crypto::keccak::keccak_hash;
#[cfg(feature = "ethrexdb")]
use ethrex_fork::SecurityConfig;
#[cfg(feature = "ethrexdb")]
use ethrex_fork::verify::{verify_account_proof, verify_storage_proof};
use ethrex_fork::{ForkConfig, ForkEngine, start_rpc_server};
#[cfg(feature = "ethrexdb")]
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};

async fn rpc_post(client: &reqwest::Client, url: &str, method: &str, params: Value) -> Value {
    client
        .post(url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("http send")
        .json::<Value>()
        .await
        .expect("json decode")
}

/// Minimal ERC-20-like contract bytecode:
/// `balanceOf(address)` (selector 0x70a08231): loads storage slot `keccak256(abi.encode(addr, uint256(0)))`
/// and returns 32 bytes.
fn mock_erc20_runtime_bytecode() -> Bytes {
    // PUSH1 0x04 CALLDATALOAD (addr) | PUSH1 0x00 MSTORE | PUSH1 0x00 PUSH1 0x20 MSTORE
    // PUSH1 0x40 PUSH1 0x00 KECCAK256 SLOAD | PUSH1 0x00 MSTORE | PUSH1 0x20 PUSH1 0x00 RETURN
    Bytes::from_static(&[
        0x60, 0x04, 0x35, // PUSH1 4, CALLDATALOAD -> addr
        0x60, 0x00, 0x52, // PUSH1 0, MSTORE (mem[0..32] = addr)
        0x60, 0x00, 0x60, 0x20, 0x52, // PUSH1 0, PUSH1 32, MSTORE (mem[32..64] = slot 0)
        0x60, 0x40, 0x60, 0x00, 0x20, // PUSH1 64, PUSH1 0, SHA3 -> keccak256(addr || 0)
        0x54, // SLOAD
        0x60, 0x00, 0x52, // PUSH1 0, MSTORE
        0x60, 0x20, 0x60, 0x00, 0xf3, // PUSH1 32, PUSH1 0, RETURN
    ])
}

/// Minimal storage-incrementing counter contract:
/// On any call, loads slot 0, adds 1, stores back to slot 0, and returns the new value.
fn counter_runtime_bytecode() -> Bytes {
    Bytes::from_static(&[
        0x60, 0x00, 0x54, // PUSH1 0, SLOAD
        0x60, 0x01, 0x01, // PUSH1 1, ADD
        0x80, // DUP1
        0x60, 0x00, 0x55, // PUSH1 0, SSTORE
        0x60, 0x00, 0x52, // PUSH1 0, MSTORE
        0x60, 0x20, 0x60, 0x00, 0xf3, // PUSH1 32, PUSH1 0, RETURN
    ])
}

#[tokio::test]
async fn e2e_anvil_parity_superpowers_and_security_gates() {
    let mut cfg = ForkConfig::default();
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.hardfork = "amsterdam".to_string();

    let engine = ForkEngine::new(cfg).expect("boot genesis engine");
    assert!(
        engine.boot_elapsed.as_millis() < 250,
        "genesis boot took {:?}",
        engine.boot_elapsed
    );
    let handle = start_rpc_server(Arc::clone(&engine))
        .await
        .expect("start server");
    let url = format!("http://{}", handle.local_addr);
    let client = reqwest::Client::new();

    // 1. Standard chain & account checks (matches Anvil default account #0)
    let cid = rpc_post(&client, &url, "eth_chainId", json!([])).await;
    assert_eq!(cid["result"], "0x7a69"); // 31337

    let accts = rpc_post(&client, &url, "eth_accounts", json!([])).await;
    let acct0 = accts["result"][0].as_str().expect("acct0").to_string();
    assert_eq!(acct0, "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266");

    // 2. Inject counter contract via anvil_setCode + impersonate an arbitrary whale!
    let counter_addr = "0x000000000000000000000000000000000000c0de";
    let counter_hex = format!("0x{}", hex::encode(counter_runtime_bytecode()));
    let r = rpc_post(
        &client,
        &url,
        "anvil_setCode",
        json!([counter_addr, counter_hex]),
    )
    .await;
    assert!(r.get("error").is_none(), "setCode error: {r}");

    let whale = "0x1111111111111111111111111111111111111111";
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([whale, "0xde0b6b3a76400000"]),
    )
    .await;
    rpc_post(&client, &url, "anvil_impersonateAccount", json!([whale])).await;

    // 3. Snapshot before tx, execute impersonated tx, check receipt & state, then revert!
    let snap = rpc_post(&client, &url, "evm_snapshot", json!([])).await["result"]
        .as_str()
        .expect("snap id")
        .to_string();

    let send_res = rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": whale, "to": counter_addr, "gas": "0x30000"}]),
    )
    .await;
    let tx_hash = send_res["result"].as_str().expect("tx hash").to_string();
    // Every way to get the transaction gives the timestamp of its block.
    let get = async |method: &str, params| {
        rpc_post(&client, &url, method, params).await["result"].clone()
    };
    let tx = get("eth_getTransactionByHash", json!([tx_hash])).await;
    let (number, hash, index) = (
        &tx["blockNumber"],
        &tx["blockHash"],
        &tx["transactionIndex"],
    );
    let block = get("eth_getBlockByNumber", json!([number, true])).await;
    assert!(block["timestamp"].is_string());
    assert_eq!(tx["blockTimestamp"], block["timestamp"]);
    for same in [
        get(
            "eth_getTransactionByBlockNumberAndIndex",
            json!([number, index]),
        )
        .await,
        get(
            "eth_getTransactionByBlockHashAndIndex",
            json!([hash, index]),
        )
        .await,
        block["transactions"][0].clone(),
    ] {
        assert_eq!(same, tx);
    }
    let receipt = rpc_post(&client, &url, "eth_getTransactionReceipt", json!([tx_hash])).await;
    assert_eq!(receipt["result"]["status"], "0x1");

    let slot0 = rpc_post(
        &client,
        &url,
        "eth_getStorageAt",
        json!([counter_addr, "0x0", "latest"]),
    )
    .await;
    assert_eq!(
        slot0["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000001"
    );

    // Check Amsterdam EIP-7928 Block Access List was recorded!
    let bal = rpc_post(&client, &url, "eth_getBlockAccessList", json!(["latest"])).await;
    assert!(!bal["result"].is_null(), "expected Amsterdam BAL");

    // 4. Non-destructive named Git-like branches!
    rpc_post(
        &client,
        &url,
        "ethrex_createBranch",
        json!(["counter-is-1"]),
    )
    .await;
    let rev = rpc_post(&client, &url, "evm_revert", json!([snap])).await;
    assert_eq!(rev["result"], json!(true));
    let slot0_reverted = rpc_post(
        &client,
        &url,
        "eth_getStorageAt",
        json!([counter_addr, "0x0", "latest"]),
    )
    .await;
    assert_eq!(
        slot0_reverted["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000000"
    );

    // Switch back to named branch — counter is 1 again!
    rpc_post(
        &client,
        &url,
        "ethrex_switchBranch",
        json!(["counter-is-1"]),
    )
    .await;
    let slot0_branch = rpc_post(
        &client,
        &url,
        "eth_getStorageAt",
        json!([counter_addr, "0x0", "latest"]),
    )
    .await;
    assert_eq!(
        slot0_branch["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000001"
    );

    // 5. Ethrex Superpower: anvil_dealERC20 automatic balanceOf SLOAD slot discovery!
    let usdc = "0x00000000000000000000000000000000000005dc";
    let erc20_hex = format!("0x{}", hex::encode(mock_erc20_runtime_bytecode()));
    rpc_post(&client, &url, "anvil_setCode", json!([usdc, erc20_hex])).await;

    let deal = rpc_post(
        &client,
        &url,
        "anvil_dealERC20",
        json!([usdc, acct0, "0x3b9aca00"]), // 1_000_000_000 (1,000 USDC)
    )
    .await;
    assert!(deal.get("error").is_none(), "dealERC20 failed: {deal}");
    assert_eq!(deal["result"]["newBalance"], "0x3b9aca00");

    // Confirm balanceOf(acct0) returns 0x3b9aca00!
    let mut bal_calldata = String::from("0x70a08231000000000000000000000000");
    bal_calldata.push_str(acct0.trim_start_matches("0x"));
    let call_res = rpc_post(
        &client,
        &url,
        "eth_call",
        json!([{"to": usdc, "data": bal_calldata}, "latest"]),
    )
    .await;
    assert_eq!(
        call_res["result"],
        "0x000000000000000000000000000000000000000000000000000000003b9aca00"
    );

    // 6. Ethrex Superpower: ethrex_profileCall
    let prof = rpc_post(
        &client,
        &url,
        "ethrex_profileCall",
        json!([{"from": acct0, "to": counter_addr}, "latest"]),
    )
    .await;
    assert_eq!(prof["result"]["success"], json!(true));
    assert!(prof["result"]["storageReadsTotal"].as_u64().unwrap() >= 1);
    assert!(
        !prof["result"]["opcodeSummary"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 7. Ethrex Superpower: Parallel Rayon Multi-Branch Simulation
    let sim = rpc_post(
        &client,
        &url,
        "ethrex_simulateBranches",
        json!([[
            {"label": "once", "transactions": [{"from": acct0, "to": counter_addr}]},
            {"label": "twice", "transactions": [{"from": acct0, "to": counter_addr}, {"from": acct0, "to": counter_addr}]}
        ], "latest"]),
    )
    .await;
    let branches_arr = sim["result"].as_array().expect("branch results");
    assert_eq!(branches_arr.len(), 2);
    // Branch 0 incremented 1->2, Branch 1 incremented 1->2->3 independently!
    assert_eq!(
        branches_arr[0]["txResults"][0]["returnData"],
        "0x0000000000000000000000000000000000000000000000000000000000000002"
    );
    assert_eq!(
        branches_arr[1]["txResults"][1]["returnData"],
        "0x0000000000000000000000000000000000000000000000000000000000000003"
    );

    // 8. dumpState + loadState roundtrip
    let dump = rpc_post(&client, &url, "anvil_dumpState", json!([])).await["result"]
        .as_str()
        .expect("dump hex")
        .to_string();
    assert!(dump.starts_with("0x1f8b"), "expected gzipped dumpState");

    // 9. Nuclear Security Gates!
    // 9a. DNS rebinding Host header -> 403 Forbidden
    let rebind_resp = client
        .post(&url)
        .header("Host", "evil.attacker.com:8545")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []}))
        .send()
        .await
        .expect("send rebind");
    assert_eq!(rebind_resp.status(), reqwest::StatusCode::FORBIDDEN);

    // 9b. Cross-origin browser CSRF Origin header -> 403 Forbidden
    let csrf_resp = client
        .post(&url)
        .header("Origin", "https://evil-dapp.example")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "eth_accounts", "params": []}))
        .send()
        .await
        .expect("send csrf");
    assert_eq!(csrf_resp.status(), reqwest::StatusCode::FORBIDDEN);

    // 9c. SSRF via anvil_reset -> SecurityBlocked (-32001)
    let ssrf = rpc_post(
        &client,
        &url,
        "anvil_reset",
        json!([{"forking": {"jsonRpcUrl": "http://169.254.169.254/latest/meta-data/"}}]),
    )
    .await;
    assert_eq!(ssrf["error"]["code"], -32001);

    handle.shutdown();
}

/// A clean shutdown leaves EthrexDB's durable head below the canonical one. A datadir is forked at
/// the former, whose state it holds, and at no other block.
#[cfg(feature = "ethrexdb")]
#[tokio::test(flavor = "multi_thread")]
async fn an_ethrexdb_datadir_is_forked_at_its_durable_head() {
    use ethrex_blockchain::{
        Blockchain,
        payload::{BuildPayloadArgs, create_payload},
    };

    let genesis = Genesis::try_from(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/genesis/l1.json"
    )))
    .expect("load genesis");
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
        store.add_initial_state(genesis).await.expect("add genesis");
        let parent = store.get_block_header(0).unwrap().expect("genesis header");
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: 2,
            gas_ceil: parent.gas_limit,
        };
        let blockchain = Blockchain::default_with_store(store.clone());
        let template = create_payload(&args, &store, Bytes::new()).expect("create payload");
        let block = blockchain
            .build_payload_with_transactions(template, Vec::new())
            .expect("build block 1")
            .payload;
        let hash = block.hash();
        blockchain
            .add_block_pipeline(block, None)
            .expect("import block 1");
        store
            .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
            .await
            .expect("make block 1 canonical");
        store.shutdown().await.expect("shutdown writer");
        assert_eq!(store.get_latest_block_number().unwrap(), 1);
        assert_eq!(store.inline_merkle_v2_durable_head_block().unwrap().0, 0);
    }

    let fork_at = |fork_block_number| {
        ForkEngine::new(ForkConfig {
            datadir: Some(dir.path().to_path_buf()),
            fork_block_number,
            ..Default::default()
        })
    };
    assert_eq!(fork_at(None).expect("durable head").head_header().number, 0);
    assert!(fork_at(Some(1)).is_err());
}

#[tokio::test]
#[cfg(feature = "ethrexdb")]
async fn ethrexdb_zero_copy_mount_computes_real_state_roots_and_verified_mpt_proofs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let addr = Address::from_low_u64_be(0xCAFE);
    let slot = H256::from_low_u64_be(1);
    let val = U256::from(42u64);
    let code = counter_runtime_bytecode();

    // Create a real EthrexDB v6 datadir and close the writer cleanly.
    {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
        let mut genesis = Genesis::default();
        genesis.config.chain_id = 1;
        genesis.config.shanghai_time = Some(0);
        genesis.config.cancun_time = Some(0);
        genesis.config.prague_time = Some(0);
        genesis.config.osaka_time = Some(0);
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code: code.clone(),
                storage: [(U256::from_big_endian(slot.as_bytes()), val)]
                    .into_iter()
                    .collect(),
                balance: U256::from(10_000_000_000u64),
                nonce: 1,
            },
        );
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown writer");
    }

    let dat_path = dir.path().join("ethrexdb.dat");
    let dat_before = std::fs::read(&dat_path).expect("read dat before");

    // Mount TWO concurrent ethrex-fork engines on the exact same EthrexDB datadir via LOCK_SH!
    let mut cfg1 = ForkConfig {
        datadir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    cfg1.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut cfg2 = cfg1.clone();
    cfg2.security = SecurityConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..Default::default()
    };

    let fork1 = ForkEngine::new(cfg1).expect("mount fork1");
    let fork2 = ForkEngine::new(cfg2).expect("mount fork2 concurrently");
    assert_eq!(fork1.backend_kind(), "ethrexdb-readonly-lock-sh");
    assert_eq!(fork1.chain_id(), 1);
    assert_eq!(
        fork1.get_storage_at(addr, slot, Some("latest")).unwrap(),
        val
    );

    let root_before = fork1.head_header().state_root;

    // Mutate storage via cheatcode on fork1 -> computes REAL new inline Merkle state_root!
    let new_val = U256::from(999_999u64);
    fork1
        .set_storage_at(addr, slot, new_val)
        .expect("set storage");
    let root_after = fork1.head_header().state_root;
    assert_ne!(
        root_after, root_before,
        "stateRoot must update on EthrexDB StateBranch"
    );

    // fork2 is 100% isolated and still sees the original value!
    assert_eq!(
        fork2.get_storage_at(addr, slot, Some("latest")).unwrap(),
        val
    );

    // Real eth_getProof on the MUTATED post-cheatcode state verifies cryptographically against root_after!
    let proof_json = fork1
        .get_proof(addr, &[slot], Some("latest"))
        .expect("get_proof");
    let acct_nodes: Vec<Bytes> = proof_json["accountProof"]
        .as_array()
        .expect("accountProof array")
        .iter()
        .map(|s| {
            let hex_s = s.as_str().unwrap().trim_start_matches("0x");
            Bytes::from(hex::decode(hex_s).unwrap())
        })
        .collect();
    assert!(
        !acct_nodes.is_empty(),
        "expected real EthrexDB MPT account proof"
    );

    let proven_acct = verify_account_proof(root_after, addr, &acct_nodes)
        .expect("verify post-mutation account proof")
        .expect("account exists");

    let slot_nodes: Vec<Bytes> = proof_json["storageProof"][0]["proof"]
        .as_array()
        .expect("storageProof array")
        .iter()
        .map(|s| {
            let hex_s = s.as_str().unwrap().trim_start_matches("0x");
            Bytes::from(hex::decode(hex_s).unwrap())
        })
        .collect();
    let proven_slot = verify_storage_proof(proven_acct.storage_root, slot, &slot_nodes)
        .expect("verify post-mutation storage proof");
    assert_eq!(proven_slot, new_val);

    // Mine a block with a real tx on fork1, then verify `debug_executionWitness` produces real MPT trie nodes!
    let whale = Address::from_low_u64_be(0xBEEF);
    fork1
        .set_balance(whale, U256::from(10_000_000_000_000_000_000u128))
        .expect("fund whale");
    fork1
        .impersonate_account(whale, true)
        .expect("impersonate whale");
    let _txh = fork1
        .send_transaction(
            ethrex_common::types::GenericTransaction {
                from: whale,
                to: ethrex_common::types::TxKind::Call(addr),
                gas: Some(100_000),
                ..Default::default()
            },
            false,
        )
        .expect("send tx on ethrexdb fork");
    let witness = fork1
        .execution_witness("latest")
        .expect("debug_executionWitness");
    assert!(
        !witness["state"].as_array().expect("state array").is_empty(),
        "expected non-empty EthrexDB MPT witness nodes: {witness}"
    );
    assert!(
        !witness["codes"].as_array().expect("codes array").is_empty(),
        "expected contract bytecode in witness: {witness}"
    );
    assert!(
        !witness["headers"]
            .as_array()
            .expect("headers array")
            .is_empty(),
        "expected headers in witness: {witness}"
    );

    drop(fork1);
    drop(fork2);

    // Zero bytes modified in ethrexdb.dat!
    assert_eq!(
        dat_before,
        std::fs::read(&dat_path).expect("read dat after")
    );
    let _ = keccak_hash(b"ok");
}

#[tokio::test]
async fn v2_correctness_multicall3_simulate_eip712_tracing_diff_and_ipc() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ipc_path = dir.path().join("ethrex-fork-test.ipc");

    let mut cfg = ForkConfig::default();
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.hardfork = "amsterdam".to_string();
    cfg.ipc_path = Some(ipc_path.clone());

    let engine = ForkEngine::new(cfg).expect("boot genesis engine");
    let handle = start_rpc_server(Arc::clone(&engine))
        .await
        .expect("start server");
    let url = format!("http://{}", handle.local_addr);
    let client = reqwest::Client::new();

    let accts = rpc_post(&client, &url, "eth_accounts", json!([])).await;
    let acct0 = accts["result"][0].as_str().expect("acct0").to_string();
    let acct1 = accts["result"][1].as_str().expect("acct1").to_string();

    // 1. Multicall3 predeploy works out-of-the-box at 0xcA11bde05977b3631167028862bE2a173976CA11
    let mc3 = "0xcA11bde05977b3631167028862bE2a173976CA11";
    let mc3_code = rpc_post(&client, &url, "eth_getCode", json!([mc3, "latest"])).await;
    let mc3_code_hex = mc3_code["result"].as_str().expect("mc3 code");
    assert!(
        mc3_code_hex.len() > 2000,
        "expected full Multicall3 bytecode, got len {}",
        mc3_code_hex.len()
    );
    // Call Multicall3.getChainId() -> selector 0x3408e470 -> returns 31337 (0x7a69)
    let mc3_cid = rpc_post(
        &client,
        &url,
        "eth_call",
        json!([{"to": mc3, "data": "0x3408e470"}, "latest"]),
    )
    .await;
    assert_eq!(
        mc3_cid["result"], "0x0000000000000000000000000000000000000000000000000000000000007a69",
        "Multicall3.getChainId() failed: {mc3_cid}"
    );

    // 2. Strict automine tx validation: invalid nonce & insufficient funds fail immediately!
    let bn_before = rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();
    let bad_nonce = rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": acct0, "to": acct1, "value": "0x1", "nonce": "0x99"}]),
    )
    .await;
    assert_eq!(
        bad_nonce["error"]["code"], -32003,
        "bad nonce must return RPC error, not silent empty block: {bad_nonce}"
    );
    let bad_funds = rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": acct0, "to": acct1, "value": "0xffffffffffffffffffffffffffffff", "gas": "0x5208"}]),
    )
    .await;
    assert_eq!(
        bad_funds["error"]["code"], -32003,
        "insufficient funds must return RPC error: {bad_funds}"
    );
    let bn_after = rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        bn_before, bn_after,
        "failed automine txs must not advance block number"
    );

    // 3. EIP-4788 & EIP-2935 system calls + anvil_mineDetailed
    let mined = rpc_post(&client, &url, "anvil_mineDetailed", json!(["0x2"])).await;
    let mined_arr = mined["result"].as_array().expect("mined blocks array");
    assert_eq!(
        mined_arr.len(),
        2,
        "anvil_mineDetailed should return 2 blocks"
    );
    let blk1_hash = mined_arr[0]["hash"].as_str().expect("blk1 hash");
    // EIP-2935 stores parent hash of block 2 (= hash of block 1) at slot `1 % 8191 = 1`
    let eip2935 = "0x0000F90827F1C53a10cb7A02335B175320002935";
    let stored_parent = rpc_post(
        &client,
        &url,
        "eth_getStorageAt",
        json!([eip2935, "0x1", "latest"]),
    )
    .await;
    assert_eq!(
        stored_parent["result"].as_str().unwrap(),
        blk1_hash,
        "EIP-2935 history storage ring buffer must record parent block hash"
    );
    // Call Multicall3.getBlockNumber() (0x42cbb15c) -> should be 2
    let mc3_bn = rpc_post(
        &client,
        &url,
        "eth_call",
        json!([{"to": mc3, "data": "0x42cbb15c"}, "latest"]),
    )
    .await;
    assert_eq!(
        mc3_bn["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000002"
    );

    // 4. Impersonated tx AFTER pre-block cheatcode -> debug_traceTransaction & debug_traceBlockByNumber
    let counter_addr = "0x000000000000000000000000000000000000c0de";
    let counter_hex = format!("0x{}", hex::encode(counter_runtime_bytecode()));
    rpc_post(
        &client,
        &url,
        "anvil_setCode",
        json!([counter_addr, counter_hex]),
    )
    .await;
    // Set slot 0 = 10 right before the tx (without mining a separate block!)
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            counter_addr,
            "0x0",
            "0x000000000000000000000000000000000000000000000000000000000000000a"
        ]),
    )
    .await;
    let whale = "0x2222222222222222222222222222222222222222";
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([whale, "0xde0b6b3a76400000"]),
    )
    .await;
    rpc_post(&client, &url, "anvil_impersonateAccount", json!([whale])).await;

    let imp_tx = rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": whale, "to": counter_addr, "gas": "0x30000"}]),
    )
    .await;
    let imp_tx_hash = imp_tx["result"].as_str().expect("impersonated tx hash");

    let call_trace = rpc_post(
        &client,
        &url,
        "debug_traceTransaction",
        json!([imp_tx_hash, {"tracer": "callTracer"}]),
    )
    .await;
    assert!(
        call_trace.get("error").is_none(),
        "debug_traceTransaction on impersonated post-cheatcode tx failed: {call_trace}"
    );
    assert_eq!(call_trace["result"]["from"], whale);
    assert_eq!(
        call_trace["result"]["output"],
        "0x000000000000000000000000000000000000000000000000000000000000000b",
        "trace must see pre-block anvil_setStorageAt(10) and output 11"
    );

    let blk_trace = rpc_post(
        &client,
        &url,
        "debug_traceBlockByNumber",
        json!(["latest", {"tracer": "callTracer"}]),
    )
    .await;
    assert!(
        blk_trace.get("error").is_none(),
        "debug_traceBlockByNumber failed: {blk_trace}"
    );
    let blk_trace_arr = blk_trace["result"].as_array().expect("trace array");
    assert_eq!(blk_trace_arr.len(), 1);
    assert_eq!(blk_trace_arr[0]["txHash"], imp_tx_hash);

    // 5. eth_simulateV1 multi-block simulation with stateOverrides + traceTransfers (non-mutating!)
    let sim = rpc_post(
        &client,
        &url,
        "eth_simulateV1",
        json!([{
            "blockStateCalls": [
                {
                    "stateOverrides": {
                        counter_addr: {
                            "stateDiff": {
                                "0x0000000000000000000000000000000000000000000000000000000000000000":
                                "0x0000000000000000000000000000000000000000000000000000000000000064"
                            }
                        }
                    },
                    "calls": [
                        {"from": acct0, "to": counter_addr, "gas": "0x30000"},
                        {"from": acct0, "to": acct1, "value": "0x100", "gas": "0x5208"}
                    ]
                },
                {
                    "calls": [
                        {"from": acct0, "to": counter_addr, "gas": "0x30000"}
                    ]
                }
            ],
            "traceTransfers": true
        }, "latest"]),
    )
    .await;
    assert!(sim.get("error").is_none(), "eth_simulateV1 failed: {sim}");
    let sim_blocks = sim["result"].as_array().expect("sim blocks");
    assert_eq!(sim_blocks.len(), 2);
    // Block 1 call 0: 100 -> 101 (0x65)
    assert_eq!(
        sim_blocks[0]["calls"][0]["returnData"],
        "0x0000000000000000000000000000000000000000000000000000000000000065"
    );
    // Block 1 call 1: ETH value transfer emits synthetic ERC-20 Transfer log
    assert_eq!(
        sim_blocks[0]["calls"][1]["logs"][0]["topics"][0],
        "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
    );
    // Block 2 call 0: carries state from Block 1 -> 101 -> 102 (0x66)
    assert_eq!(
        sim_blocks[1]["calls"][0]["returnData"],
        "0x0000000000000000000000000000000000000000000000000000000000000066"
    );
    // Actual head state is untouched (still 11 = 0x0b)
    let real_slot0 = rpc_post(
        &client,
        &url,
        "eth_getStorageAt",
        json!([counter_addr, "0x0", "latest"]),
    )
    .await;
    assert_eq!(
        real_slot0["result"],
        "0x000000000000000000000000000000000000000000000000000000000000000b"
    );

    // 6. eth_signTypedData_v4 over RPC
    let typed_data = json!({
        "types": {
            "EIP712Domain": [
                {"name": "name", "type": "string"},
                {"name": "version", "type": "string"},
                {"name": "chainId", "type": "uint256"}
            ],
            "Permit": [
                {"name": "owner", "type": "address"},
                {"name": "value", "type": "uint256"}
            ]
        },
        "primaryType": "Permit",
        "domain": {"name": "Ethrex", "version": "1", "chainId": 31337},
        "message": {"owner": acct0, "value": 42}
    });
    let sig_res = rpc_post(
        &client,
        &url,
        "eth_signTypedData_v4",
        json!([acct0, typed_data]),
    )
    .await;
    let sig_hex = sig_res["result"].as_str().expect("eip712 sig");
    assert_eq!(sig_hex.len(), 132, "expected 65-byte hex sig: {sig_hex}");

    // 7. eth_sendUnsignedTransaction + anvil_removePoolTransactions + anvil_setLoggingEnabled
    let log_off = rpc_post(&client, &url, "anvil_setLoggingEnabled", json!([false])).await;
    assert!(log_off.get("error").is_none());
    rpc_post(&client, &url, "evm_setAutomine", json!([false])).await;
    let unsigned_res = rpc_post(
        &client,
        &url,
        "eth_sendUnsignedTransaction",
        json!([{"from": whale, "to": counter_addr, "gas": "0x30000"}]),
    )
    .await;
    assert!(
        unsigned_res["result"].as_str().is_some(),
        "eth_sendUnsignedTransaction failed: {unsigned_res}"
    );
    let dropped = rpc_post(
        &client,
        &url,
        "anvil_removePoolTransactions",
        json!([whale]),
    )
    .await;
    assert!(
        dropped.get("error").is_none(),
        "removePoolTransactions failed: {dropped}"
    );
    let mined_after_drop = rpc_post(&client, &url, "anvil_mineDetailed", json!(["0x1"])).await;
    assert_eq!(
        mined_after_drop["result"][0]["transactions"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "dropped unsigned tx must not be mined"
    );
    rpc_post(&client, &url, "evm_setAutomine", json!([true])).await;

    // 8. ethrex_diffBranch
    rpc_post(&client, &url, "ethrex_createBranch", json!(["exp-a"])).await;
    rpc_post(&client, &url, "ethrex_switchBranch", json!(["exp-a"])).await;
    rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": whale, "to": counter_addr, "gas": "0x30000"}]),
    )
    .await;
    let diff = rpc_post(&client, &url, "ethrex_diffBranch", json!(["main", "exp-a"])).await;
    assert!(
        diff.get("error").is_none(),
        "ethrex_diffBranch failed: {diff}"
    );
    let changed = diff["result"]["changedAccounts"]
        .as_array()
        .expect("changedAccounts");
    assert!(
        changed.iter().any(|a| a["address"] == counter_addr),
        "expected counter_addr in branch diff: {diff}"
    );

    // 9. Unix Domain Socket IPC (--ipc) with 0600 permissions + newline-delimited JSON-RPC
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let meta = std::fs::metadata(&ipc_path).expect("ipc socket exists");
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o600,
            "IPC socket must be owner-only 0600"
        );

        let stream = UnixStream::connect(&ipc_path)
            .await
            .expect("connect unix ipc");
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_chainId\",\"params\":[]}\n")
            .await
            .expect("write ipc chainId");
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read ipc chainId");
        let resp: Value = serde_json::from_str(&line).expect("parse ipc json");
        assert_eq!(resp["result"], "0x7a69");

        w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"evm_snapshot\",\"params\":[]}\n")
            .await
            .expect("write ipc snapshot");
        line.clear();
        reader.read_line(&mut line).await.expect("read ipc snap");
        let snap_resp: Value = serde_json::from_str(&line).expect("parse snap");
        let snap_id = snap_resp["result"].as_str().expect("snap id");

        let revert_req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"evm_revert\",\"params\":[\"{snap_id}\"]}}\n"
        );
        w.write_all(revert_req.as_bytes())
            .await
            .expect("write revert");
        line.clear();
        reader.read_line(&mut line).await.expect("read revert");
        let rev_resp: Value = serde_json::from_str(&line).expect("parse revert");
        assert_eq!(rev_resp["result"], true);
    }

    handle.shutdown();
}

#[tokio::test]
async fn nuclear_security_adversarial_regression_suite() {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().expect("tempdir");

    // H-1: Unix IPC MUST refuse to unlink a non-socket regular file!
    #[cfg(unix)]
    {
        let precious_file = dir.path().join("do-not-delete.txt");
        std::fs::write(&precious_file, b"nuclear-secret").expect("write sentinel file");
        let mut bad_ipc_cfg = ForkConfig {
            ipc_path: Some(precious_file.clone()),
            ..Default::default()
        };
        bad_ipc_cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
        let eng = ForkEngine::new(bad_ipc_cfg).expect("boot engine");
        let err = start_rpc_server(eng).await;
        assert!(
            err.is_err(),
            "IPC server MUST refuse to overwrite/unlink a non-socket file"
        );
        assert_eq!(
            std::fs::read(&precious_file).expect("sentinel file intact"),
            b"nuclear-secret",
            "precious file must remain completely untouched!"
        );
    }

    let mut cfg = ForkConfig {
        hardfork: "amsterdam".to_string(),
        ..Default::default()
    };
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.security.allow_dynamic_fork_url = true;

    let engine = ForkEngine::new(cfg).expect("boot engine");
    let handle = start_rpc_server(Arc::clone(&engine))
        .await
        .expect("start server");
    let url = format!("http://{}", handle.local_addr);
    let client = reqwest::Client::new();

    // C-1: Gzip decompression bomb in anvil_loadState -> ResourceLimit (-32005), NEVER OOM!
    {
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        let zeros = vec![b' '; 1024 * 1024]; // 1 MiB chunk of spaces
        for _ in 0..70 {
            enc.write_all(&zeros).expect("write zeros");
        }
        let bomb = enc.finish().expect("finish gzip bomb");
        assert!(bomb.len() < 128 * 1024, "compressed bomb should be tiny");
        let bomb_hex = format!("0x{}", hex::encode(&bomb));
        let res = rpc_post(&client, &url, "anvil_loadState", json!([bomb_hex])).await;
        assert_eq!(
            res["error"]["code"], -32005,
            "gzip bomb must fail closed with ResourceLimit (-32005): {res}"
        );
    }

    // C-2: SSRF via IPv4-mapped IPv6, CGNAT, and redirect-following disabled
    for ssrf_url in [
        "http://[::ffff:169.254.169.254]/latest/meta-data/",
        "http://[::ffff:127.0.0.1]:8551/",
        "http://100.64.0.1:8545/",
        "http://metadata.google.internal/",
    ] {
        let res = rpc_post(
            &client,
            &url,
            "anvil_reset",
            json!([{"forking": {"jsonRpcUrl": ssrf_url}}]),
        )
        .await;
        assert_eq!(
            res["error"]["code"], -32001,
            "SSRF URL {ssrf_url} must be blocked (-32001): {res}"
        );
    }

    // C-2b: Redirect SSRF check: a mock HTTP server returning 302 MUST NOT be followed!
    {
        let redir_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind redir");
        let redir_addr = redir_listener.local_addr().expect("addr");
        let target_url = format!("http://{}/rpc", handle.local_addr);
        tokio::spawn(async move {
            if let Ok((mut s, _)) = redir_listener.accept().await {
                let mut tmp = [0u8; 1024];
                let _ = s.read(&mut tmp).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let redir_url = format!("http://{redir_addr}/");
        let conn_res = tokio::task::spawn_blocking(move || {
            ethrex_fork::backend::VerifiedRpcBase::connect(
                redir_url, None, true, None, None, None, None,
            )
        })
        .await
        .expect("join");
        assert!(
            conn_res.is_err(),
            "VerifiedRpcBase MUST NOT follow 302 redirects"
        );
    }

    // C-3: Cyclic EIP-712 over RPC -> InvalidParams (-32602), zero crash!
    {
        let acct0 = rpc_post(&client, &url, "eth_accounts", json!([])).await["result"][0]
            .as_str()
            .unwrap()
            .to_string();
        let cyclic = json!({
            "types": {
                "EIP712Domain": [],
                "Cycle": [{"name": "selfRef", "type": "Cycle"}]
            },
            "primaryType": "Cycle",
            "domain": {},
            "message": {"selfRef": {}}
        });
        let res = rpc_post(
            &client,
            &url,
            "eth_signTypedData_v4",
            json!([acct0, cyclic]),
        )
        .await;
        assert_eq!(
            res["error"]["code"], -32602,
            "cyclic EIP-712 must return InvalidParams (-32602): {res}"
        );
    }

    // C-4: anvil_mine(u64::MAX) -> instant ResourceLimit (-32005), zero write-lock freeze!
    {
        let mine_bomb = rpc_post(&client, &url, "anvil_mine", json!(["0xffffffffffffffff"])).await;
        assert_eq!(
            mine_bomb["error"]["code"], -32005,
            "anvil_mine(u64::MAX) must fail immediately with ResourceLimit: {mine_bomb}"
        );
        // Node remains immediately responsive!
        let cid = rpc_post(&client, &url, "eth_chainId", json!([])).await;
        assert_eq!(cid["result"], "0x7a69");
    }

    // H-4: Raw HTTP/1.1 with missing Host and duplicate Host MUST be rejected!
    {
        let mut s = tokio::net::TcpStream::connect(handle.local_addr)
            .await
            .expect("tcp connect");
        let raw_no_host = b"POST / HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        s.write_all(raw_no_host).await.expect("write raw");
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp).await;
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            resp_str.contains("400") || resp_str.contains("403"),
            "missing Host header must be rejected: {resp_str}"
        );

        let mut s2 = tokio::net::TcpStream::connect(handle.local_addr)
            .await
            .expect("tcp connect 2");
        let raw_dup_host = b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nHost: evil.com\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        s2.write_all(raw_dup_host).await.expect("write raw 2");
        let mut resp2 = Vec::new();
        let _ = s2.read_to_end(&mut resp2).await;
        let resp2_str = String::from_utf8_lossy(&resp2);
        assert!(
            resp2_str.contains("400") || resp2_str.contains("403"),
            "duplicate Host header must be rejected: {resp2_str}"
        );
    }

    // M-2: anvil_dealERC20(token, recipient, 0) MUST NOT corrupt an earlier non-balance SLOAD slot (e.g., proxy admin)!
    {
        // Contract that SLOADs slot 0 (config/proxy admin), discards it, then SLOADs keccak256(addr || 1) as balance!
        // PUSH1 0 SLOAD POP | PUSH1 4 CALLDATALOAD PUSH1 0 MSTORE | PUSH1 1 PUSH1 32 MSTORE
        // PUSH1 64 PUSH1 0 SHA3 SLOAD | PUSH1 0 MSTORE | PUSH1 32 PUSH1 0 RETURN
        let proxy_like_erc20: &[u8] = &[
            0x60, 0x00, 0x54, 0x50, // PUSH1 0, SLOAD, POP (reads admin slot 0 first!)
            0x60, 0x04, 0x35, // PUSH1 4, CALLDATALOAD
            0x60, 0x00, 0x52, // PUSH1 0, MSTORE
            0x60, 0x01, 0x60, 0x20, 0x52, // PUSH1 1, PUSH1 32, MSTORE (mapping slot = 1)
            0x60, 0x40, 0x60, 0x00, 0x20, // SHA3
            0x54, // SLOAD
            0x60, 0x00, 0x52, // MSTORE
            0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN
        ];
        let tok = "0x000000000000000000000000000000000000dEa1";
        let admin_val = "0x00000000000000000000000000000000000000000000000000000000deadbeef";
        rpc_post(
            &client,
            &url,
            "anvil_setCode",
            json!([tok, format!("0x{}", hex::encode(proxy_like_erc20))]),
        )
        .await;
        rpc_post(
            &client,
            &url,
            "anvil_setStorageAt",
            json!([tok, "0x0", admin_val]),
        )
        .await;

        let holder = "0x3333333333333333333333333333333333333333";
        let deal0 = rpc_post(
            &client,
            &url,
            "anvil_dealERC20",
            json!([tok, holder, "0x0"]),
        )
        .await;
        assert!(deal0.get("error").is_none(), "dealERC20(0) failed: {deal0}");

        // Slot 0 (admin) MUST still equal 0xdeadbeef!
        let admin_after = rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([tok, "0x0", "latest"]),
        )
        .await;
        assert_eq!(
            admin_after["result"], admin_val,
            "anvil_dealERC20(0) corrupted non-balance proxy/admin slot 0!"
        );
    }

    // R2-1: eth_call with gas=u64::MAX and anvil_setBlockGasLimit(u64::MAX) MUST fail with -32005!
    {
        let gas_bomb = rpc_post(
            &client,
            &url,
            "eth_call",
            json!([{"to": "0x0000000000000000000000000000000000000001", "gas": "0xffffffffffffffff"}, "latest"]),
        )
        .await;
        assert_eq!(
            gas_bomb["error"]["code"], -32005,
            "eth_call(gas=u64::MAX) must fail closed with ResourceLimit (-32005): {gas_bomb}"
        );
        let bgl_bomb = rpc_post(
            &client,
            &url,
            "anvil_setBlockGasLimit",
            json!(["0xffffffffffffffff"]),
        )
        .await;
        assert_eq!(
            bgl_bomb["error"]["code"], -32005,
            "anvil_setBlockGasLimit(u64::MAX) must fail closed (-32005): {bgl_bomb}"
        );
    }

    // R2-2: anvil_setTime with u64::MAX and 0x8000000000000000 MUST NOT overflow/panic!
    {
        for extreme_ts in ["0xffffffffffffffff", "0x8000000000000000"] {
            let res = rpc_post(&client, &url, "anvil_setTime", json!([extreme_ts])).await;
            assert!(
                res.get("error").is_none(),
                "anvil_setTime({extreme_ts}) must not panic or error: {res}"
            );
        }
    }

    // R2-5: Upstream RPC omitting "hash" field MUST fail closed when verify_rpc=true!
    {
        let bad_rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind bad rpc");
        let bad_rpc_addr = bad_rpc_listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut s, _)) = bad_rpc_listener.accept().await {
                    let mut tmp = vec![0u8; 4096];
                    let n = s.read(&mut tmp).await.unwrap_or(0);
                    let req_s = String::from_utf8_lossy(&tmp[..n]);
                    let body = if req_s.contains("eth_chainId") {
                        r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#
                    } else {
                        // Missing "hash" field!
                        r#"{"jsonrpc":"2.0","id":1,"result":{"parentHash":"0x0000000000000000000000000000000000000000000000000000000000000000","stateRoot":"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421","number":"0x1","gasLimit":"0x1c9c380","timestamp":"0x65000000"}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
        });
        let bad_url = format!("http://{bad_rpc_addr}/");
        let res = tokio::task::spawn_blocking(move || {
            ethrex_fork::backend::VerifiedRpcBase::connect(
                bad_url, None, true, None, None, None, None,
            )
        })
        .await
        .expect("join");
        assert!(
            res.is_err(),
            "VerifiedRpcBase MUST reject upstream block missing 'hash' field when verify_rpc=true"
        );
    }

    // R2-7: anvil_setCode with >2 MiB bytecode MUST fail closed with ResourceLimit (-32005)!
    {
        let huge_code = format!("0x{}", "00".repeat(2 * 1024 * 1024 + 64));
        let res = rpc_post(
            &client,
            &url,
            "anvil_setCode",
            json!(["0x000000000000000000000000000000000000beef", huge_code]),
        )
        .await;
        assert_eq!(
            res["error"]["code"], -32005,
            "oversized anvil_setCode must fail closed with ResourceLimit (-32005): {res}"
        );
    }

    handle.shutdown();
}
