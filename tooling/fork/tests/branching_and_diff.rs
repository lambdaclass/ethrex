#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::types::{
    AccountInfo, AccountState, AccountUpdate, Block, BlockHeader, ChainConfig, Code,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_fork::ForkError;
use ethrex_fork::backend::{ForkBaseState, GenesisBase};
use ethrex_fork::engine::{MAX_BRANCHES, validate_branch_name};
use ethrex_fork::state::{AccountDiffStatus, ForkStateLayer};
use ethrex_fork::{ForkConfig, ForkEngine, SecurityConfig, start_rpc_server};
use serde_json::{Value, json};

/// Minimal runtime bytecode for a counter contract:
/// `SLOAD(0) + 1 -> SSTORE(0) -> MSTORE(0) -> RETURN(0, 32)`.
fn counter_runtime_bytecode() -> Bytes {
    Bytes::from_static(&[
        0x60, 0x00, // PUSH1 0
        0x54, // SLOAD
        0x60, 0x01, // PUSH1 1
        0x01, // ADD
        0x80, // DUP1
        0x60, 0x00, // PUSH1 0
        0x55, // SSTORE
        0x60, 0x00, // PUSH1 0
        0x52, // MSTORE
        0x60, 0x20, // PUSH1 32
        0x60, 0x00, // PUSH1 0
        0xf3, // RETURN
    ])
}

async fn start_test_server(cfg: ForkConfig) -> (ethrex_fork::ForkServerHandle, String) {
    let engine = ForkEngine::new(cfg).expect("create fork engine");
    let handle = start_rpc_server(engine).await.expect("start rpc server");
    let url = format!("http://{}", handle.local_addr);
    (handle, url)
}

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
        .expect("rpc post")
        .json::<Value>()
        .await
        .expect("rpc json")
}

#[test]
fn branch_name_validation_enforces_charset_length_and_path_safety() {
    for valid in [
        "main",
        "exploit-a",
        "upgrade_v2.1",
        "audit/reentrancy-1",
        "team/2026.12/case_01",
        &"a".repeat(64),
    ] {
        assert!(
            validate_branch_name(valid).is_ok(),
            "expected valid branch name '{valid}'"
        );
    }

    let too_long = "x".repeat(65);
    for invalid in [
        "",
        " ",
        "has space",
        "bad\nline",
        "bad$char",
        "..",
        ".",
        "../escape",
        "a/../b",
        "a/./b",
        "/leading",
        "trailing/",
        "a//b",
        too_long.as_str(),
    ] {
        assert!(
            validate_branch_name(invalid).is_err(),
            "expected invalid branch name '{invalid}' to be rejected"
        );
    }
}

#[test]
fn state_layer_detailed_diff_handles_removed_and_zeroed_storage_soundly() {
    let base = GenesisBase::new(
        31337,
        "osaka",
        30_000_000,
        1_000_000_000,
        1_700_000_000,
        &[],
        U256::zero(),
    )
    .expect("genesis base");

    let root = ForkStateLayer::empty(
        #[cfg(feature = "ethrexdb")]
        None,
    );

    let destroyed_addr = Address::from_low_u64_be(0x1111);
    let ephemeral_slot_addr = Address::from_low_u64_be(0x2222);
    let slot0 = H256::from_low_u64_be(0);
    let slot1 = H256::from_low_u64_be(1);
    let code_bytes = counter_runtime_bytecode();
    let code_hash = H256(keccak_hash(&code_bytes));
    let code = Code::from_bytecode(code_bytes.clone(), &ethrex_crypto::NativeCrypto);

    // Branch A creates `destroyed_addr` with balance, nonce, code, and storage slot 1 = 42.
    let mut storage_a = SeededHashMap::default();
    storage_a.insert(slot1, U256::from(42u64));
    let layer_a = root.with_updates(
        vec![AccountUpdate {
            address: destroyed_addr,
            removed: false,
            info: Some(AccountInfo {
                code_hash,
                balance: U256::from(777u64),
                nonce: 3,
            }),
            code: Some(code),
            added_storage: storage_a,
            removed_storage: false,
        }],
        #[cfg(feature = "ethrexdb")]
        None,
    );

    // Branch B destroys `destroyed_addr` (`removed: true`) and writes then zeroes a storage slot on
    // `ephemeral_slot_addr` (net zero change -> must NOT appear in diff).
    let mut write_nonzero = SeededHashMap::default();
    write_nonzero.insert(slot0, U256::from(99u64));
    let mut write_zero = SeededHashMap::default();
    write_zero.insert(slot0, U256::zero());

    let layer_b_mid = layer_a.with_updates(
        vec![
            AccountUpdate {
                address: destroyed_addr,
                removed: true,
                info: None,
                code: None,
                added_storage: SeededHashMap::default(),
                removed_storage: true,
            },
            AccountUpdate {
                address: ephemeral_slot_addr,
                removed: false,
                info: None,
                code: None,
                added_storage: write_nonzero,
                removed_storage: false,
            },
        ],
        #[cfg(feature = "ethrexdb")]
        None,
    );
    let layer_b = layer_b_mid.with_updates(
        vec![AccountUpdate {
            address: ephemeral_slot_addr,
            removed: false,
            info: None,
            code: None,
            added_storage: write_zero,
            removed_storage: false,
        }],
        #[cfg(feature = "ethrexdb")]
        None,
    );

    let diff = layer_a
        .detailed_diff_against(&layer_b, &base)
        .expect("detailed diff");
    assert!(!diff.truncated);
    assert_eq!(diff.account_count, 1);
    assert_eq!(diff.storage_slot_count, 1);
    let acct = &diff.accounts[0];
    assert_eq!(acct.address, format!("{destroyed_addr:#x}"));
    assert_eq!(acct.status, AccountDiffStatus::Destroyed);
    assert_eq!(acct.balance.before, "0x309");
    assert_eq!(acct.balance.after, "0x0");
    assert_eq!(acct.nonce.before, 3);
    assert_eq!(acct.nonce.after, 0);
    assert!(acct.code_changed);
    assert_eq!(acct.code_hash.before, format!("{code_hash:#x}"));
    assert_eq!(acct.code_hash.after, format!("{:#x}", *EMPTY_KECCAK_HASH));
    let code_size = acct.code_size.as_ref().expect("codeSize present");
    assert_eq!(code_size.before, code_bytes.len());
    assert_eq!(code_size.after, 0);
    let slot_diff = acct
        .storage
        .get(&format!("{slot1:#x}"))
        .expect("destroyed storage slot diff");
    assert_eq!(slot_diff.before, "0x2a");
    assert_eq!(slot_diff.after, "0x0");

    // Fast-path identical Arc diff produces empty result.
    let same = layer_a
        .detailed_diff_against(&Arc::clone(&layer_a), &base)
        .expect("same diff");
    assert_eq!(same.account_count, 0);
    assert_eq!(same.storage_slot_count, 0);
    assert!(same.accounts.is_empty());
    assert!(!same.truncated);
}

#[tokio::test]
async fn branch_lifecycle_lossless_checkout_nested_creation_and_delete() {
    let mut cfg = ForkConfig::default();
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let (handle, url) = start_test_server(cfg).await;
    let client = reqwest::Client::new();

    // 1. Starts on default branch "main".
    let list0 = rpc_post(&client, &url, "ethrex_branchList", json!([])).await;
    let arr0 = list0["result"].as_array().expect("branch list");
    assert_eq!(arr0.len(), 1);
    assert_eq!(arr0[0]["name"], "main");
    assert_eq!(arr0[0]["active"], true);
    assert!(arr0[0]["parentBranch"].is_null());
    assert_eq!(arr0[0]["dirtyAccounts"], 0);
    assert_eq!(arr0[0]["dirtySlots"], 0);

    let acct0 = rpc_post(&client, &url, "eth_accounts", json!([])).await["result"][0]
        .as_str()
        .unwrap()
        .to_string();
    let counter_addr = "0x000000000000000000000000000000000000c0de";
    let counter_hex = format!("0x{}", hex::encode(counter_runtime_bytecode()));

    // Deploy counter contract on "main" so all child branches inherit it.
    rpc_post(
        &client,
        &url,
        "anvil_setCode",
        json!([counter_addr, counter_hex]),
    )
    .await;
    let main_block0 = rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Create two parallel branches off "main".
    let create_a = rpc_post(&client, &url, "ethrex_branchCreate", json!(["exploit-a"])).await;
    assert_eq!(create_a["result"]["name"], "exploit-a");
    assert_eq!(create_a["result"]["active"], false);
    assert_eq!(create_a["result"]["parentBranch"], "main");
    assert_eq!(create_a["result"]["dirtyAccounts"], 1);

    let create_b = rpc_post(
        &client,
        &url,
        "ethrex_branchCreate",
        json!(["upgrade-b", "main"]),
    )
    .await;
    assert_eq!(create_b["result"]["name"], "upgrade-b");
    assert_eq!(create_b["result"]["parentBranch"], "main");

    // 3. Checkout "exploit-a" and execute a counter tx (slot 0: 0 -> 1, block +1).
    let co_a = rpc_post(&client, &url, "ethrex_branchCheckout", json!(["exploit-a"])).await;
    assert_eq!(co_a["result"]["name"], "exploit-a");
    assert_eq!(co_a["result"]["active"], true);
    assert_eq!(co_a["result"]["activeBranch"], "exploit-a");

    let tx_a = rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": acct0, "to": counter_addr, "gas": "0x30000"}]),
    )
    .await;
    assert!(
        tx_a.get("error").is_none(),
        "tx on exploit-a failed: {tx_a}"
    );
    let block_a = rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(block_a, main_block0);

    // 4. Checkout "upgrade-b" and set slot 0 = 0x99, slot 1 = 0x42, and mine 2 blocks.
    let co_b = rpc_post(&client, &url, "ethrex_branchCheckout", json!(["upgrade-b"])).await;
    assert_eq!(co_b["result"]["name"], "upgrade-b");
    assert_eq!(co_b["result"]["blockNumber"], main_block0);

    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            counter_addr,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            "0x0000000000000000000000000000000000000000000000000000000000000099"
        ]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            counter_addr,
            "0x0000000000000000000000000000000000000000000000000000000000000001",
            "0x0000000000000000000000000000000000000000000000000000000000000042"
        ]),
    )
    .await;
    // Before mining, exactly 2 dirty storage slots were written on upgrade-b.
    let pre_mine_list = rpc_post(&client, &url, "ethrex_branchList", json!([])).await["result"]
        .as_array()
        .unwrap()
        .clone();
    let pre_mine_upgrade = pre_mine_list
        .iter()
        .find(|b| b["name"] == "upgrade-b")
        .unwrap();
    assert_eq!(pre_mine_upgrade["dirtySlots"], 2);

    rpc_post(&client, &url, "anvil_mine", json!([2])).await;
    let block_b = rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();

    // 5. While on "upgrade-b", create a nested branch explicitly from "exploit-a"!
    let create_nested = rpc_post(
        &client,
        &url,
        "ethrex_branchCreate",
        json!(["exploit-a/step-2", "exploit-a"]),
    )
    .await;
    assert_eq!(create_nested["result"]["parentBranch"], "exploit-a");
    assert_eq!(create_nested["result"]["blockNumber"], block_a);

    // 6. Lossless round-trip checkout across all 4 branches!
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["main"])).await;
    assert_eq!(
        rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"],
        main_block0
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([counter_addr, "0x0", "latest"])
        )
        .await["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000000"
    );

    rpc_post(
        &client,
        &url,
        "ethrex_branchCheckout",
        json!(["exploit-a/step-2"]),
    )
    .await;
    assert_eq!(
        rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"],
        block_a
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([counter_addr, "0x0", "latest"])
        )
        .await["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000001"
    );

    // Advance nested branch one more step (slot 0: 1 -> 2) and ensure "exploit-a" stays at 1!
    rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": acct0, "to": counter_addr, "gas": "0x30000"}]),
    )
    .await;
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([counter_addr, "0x0", "latest"])
        )
        .await["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000002"
    );

    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["exploit-a"])).await;
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([counter_addr, "0x0", "latest"])
        )
        .await["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000001"
    );

    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["upgrade-b"])).await;
    assert_eq!(
        rpc_post(&client, &url, "eth_blockNumber", json!([])).await["result"],
        block_b
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([counter_addr, "0x0", "latest"])
        )
        .await["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000099"
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([counter_addr, "0x1", "latest"])
        )
        .await["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000042"
    );

    // 7. Verify branchList metadata and deterministic alphabetical sorting.
    let list_all = rpc_post(&client, &url, "ethrex_branchList", json!([])).await["result"]
        .as_array()
        .unwrap()
        .clone();
    let names: Vec<&str> = list_all
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["exploit-a", "exploit-a/step-2", "main", "upgrade-b"]
    );
    let upgrade_meta = list_all.iter().find(|b| b["name"] == "upgrade-b").unwrap();
    assert_eq!(upgrade_meta["active"], true);
    // 2 explicit counter slots + EIP-4788/2935 system-contract slots written by anvil_mine([2]).
    assert!(upgrade_meta["dirtySlots"].as_u64().unwrap() >= 2);

    // 8. Delete non-active branch "exploit-a/step-2".
    let del = rpc_post(
        &client,
        &url,
        "ethrex_branchDelete",
        json!(["exploit-a/step-2"]),
    )
    .await;
    assert_eq!(del["result"]["deleted"], "exploit-a/step-2");
    assert_eq!(del["result"]["remainingBranches"], 3);

    let missing_co = rpc_post(
        &client,
        &url,
        "ethrex_branchCheckout",
        json!(["exploit-a/step-2"]),
    )
    .await;
    assert_eq!(missing_co["error"]["code"], -32000);

    handle.shutdown();
}

#[tokio::test]
async fn branch_diff_exact_deltas_sorting_single_arg_and_non_mutating() {
    let mut cfg = ForkConfig::default();
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let (handle, url) = start_test_server(cfg).await;
    let client = reqwest::Client::new();

    let shared_contract = "0x0000000000000000000000000000000000001000";
    let only_a_addr = "0x0000000000000000000000000000000000002000";
    let only_b_addr = "0x0000000000000000000000000000000000003000";

    let slot1 = "0x0000000000000000000000000000000000000000000000000000000000000001";
    let slot2 = "0x0000000000000000000000000000000000000000000000000000000000000002";
    let slot3 = "0x0000000000000000000000000000000000000000000000000000000000000003";
    let slot4 = "0x0000000000000000000000000000000000000000000000000000000000000004";

    let code_v1 = "0x600160005260206000f3"; // 10 bytes
    let code_v2 = "0x600260005260206000f300"; // 11 bytes

    // Seed shared contract on "main".
    rpc_post(
        &client,
        &url,
        "anvil_setCode",
        json!([shared_contract, code_v1]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([shared_contract, "0x100"]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setNonce",
        json!([shared_contract, "0x1"]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            shared_contract,
            slot1,
            "0x0000000000000000000000000000000000000000000000000000000000000010"
        ]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            shared_contract,
            slot2,
            "0x0000000000000000000000000000000000000000000000000000000000000020"
        ]),
    )
    .await;

    rpc_post(&client, &url, "ethrex_branchCreate", json!(["scenario-a"])).await;
    rpc_post(&client, &url, "ethrex_branchCreate", json!(["scenario-b"])).await;

    // Mutate scenario-a:
    rpc_post(
        &client,
        &url,
        "ethrex_branchCheckout",
        json!(["scenario-a"]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            shared_contract,
            slot1,
            "0x00000000000000000000000000000000000000000000000000000000000000aa"
        ]),
    )
    .await;
    // Touch and revert slot 3 (net zero diff).
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            shared_contract,
            slot3,
            "0x00000000000000000000000000000000000000000000000000000000000000ff"
        ]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            shared_contract,
            slot3,
            "0x0000000000000000000000000000000000000000000000000000000000000000"
        ]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([only_a_addr, "0x500"]),
    )
    .await;
    rpc_post(&client, &url, "anvil_setNonce", json!([only_a_addr, "0x7"])).await;

    // Mutate scenario-b:
    rpc_post(
        &client,
        &url,
        "ethrex_branchCheckout",
        json!(["scenario-b"]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([shared_contract, "0x250"]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setNonce",
        json!([shared_contract, "0x4"]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setCode",
        json!([shared_contract, code_v2]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            shared_contract,
            slot1,
            "0x00000000000000000000000000000000000000000000000000000000000000bb"
        ]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            shared_contract,
            slot4,
            "0x0000000000000000000000000000000000000000000000000000000000000077"
        ]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([only_b_addr, "0x900"]),
    )
    .await;

    // Diff scenario-a -> scenario-b!
    let diff = rpc_post(
        &client,
        &url,
        "ethrex_branchDiff",
        json!(["scenario-a", "scenario-b"]),
    )
    .await;
    assert!(diff.get("error").is_none(), "diff failed: {diff}");
    let res = &diff["result"];
    assert_eq!(res["beforeBranch"]["name"], "scenario-a");
    assert_eq!(res["afterBranch"]["name"], "scenario-b");
    assert_eq!(res["truncated"], false);
    assert_eq!(res["accountCount"], 3);
    assert_eq!(res["storageSlotCount"], 2);

    let accounts = res["accounts"].as_array().unwrap();
    let addrs: Vec<&str> = accounts
        .iter()
        .map(|a| a["address"].as_str().unwrap())
        .collect();
    assert_eq!(addrs, vec![shared_contract, only_a_addr, only_b_addr]);

    // 1. shared_contract: modified balance, nonce, code, and slots 1 & 4 (NOT 2 or 3).
    let shared = &accounts[0];
    assert_eq!(shared["status"], "modified");
    assert_eq!(
        shared["balance"],
        json!({"before": "0x100", "after": "0x250"})
    );
    assert_eq!(shared["nonce"], json!({"before": 1, "after": 4}));
    assert_eq!(shared["codeChanged"], true);
    assert_eq!(shared["codeSize"], json!({"before": 10, "after": 11}));
    assert_ne!(shared["codeHash"]["before"], shared["codeHash"]["after"]);
    let storage = shared["storage"].as_object().unwrap();
    let slot_keys: Vec<&String> = storage.keys().collect();
    assert_eq!(slot_keys, vec![slot1, slot4]);
    assert_eq!(storage[slot1], json!({"before": "0xaa", "after": "0xbb"}));
    assert_eq!(storage[slot4], json!({"before": "0x0", "after": "0x77"}));

    // 2. only_a_addr: exists in before (scenario-a), absent in after (scenario-b) -> destroyed.
    let acct_a = &accounts[1];
    assert_eq!(acct_a["status"], "destroyed");
    assert_eq!(
        acct_a["balance"],
        json!({"before": "0x500", "after": "0x0"})
    );
    assert_eq!(acct_a["nonce"], json!({"before": 7, "after": 0}));
    assert_eq!(acct_a["codeChanged"], false);

    // 3. only_b_addr: absent in before (scenario-a), exists in after (scenario-b) -> created.
    let acct_b = &accounts[2];
    assert_eq!(acct_b["status"], "created");
    assert_eq!(
        acct_b["balance"],
        json!({"before": "0x0", "after": "0x900"})
    );
    assert_eq!(acct_b["nonce"], json!({"before": 0, "after": 0}));
    assert_eq!(acct_b["codeChanged"], false);

    // 4. Single-arg and zero-arg diff while active branch is "scenario-b" match ("main", "scenario-b")!
    let diff_explicit = rpc_post(
        &client,
        &url,
        "ethrex_branchDiff",
        json!(["main", "scenario-b"]),
    )
    .await["result"]
        .clone();
    let diff_one_arg =
        rpc_post(&client, &url, "ethrex_branchDiff", json!(["main"])).await["result"].clone();
    let diff_zero_arg =
        rpc_post(&client, &url, "ethrex_branchDiff", json!([])).await["result"].clone();
    assert_eq!(diff_one_arg, diff_explicit);
    assert_eq!(diff_zero_arg, diff_explicit);

    // 5. Identical branch diff is empty.
    let diff_self = rpc_post(
        &client,
        &url,
        "ethrex_branchDiff",
        json!(["scenario-b", "scenario-b"]),
    )
    .await["result"]
        .clone();
    assert_eq!(diff_self["accountCount"], 0);
    assert_eq!(diff_self["storageSlotCount"], 0);
    assert_eq!(diff_self["accounts"], json!([]));

    // 6. Diffing did NOT mutate active branch ("scenario-b") or its storage!
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([shared_contract, slot1, "latest"])
        )
        .await["result"],
        "0x00000000000000000000000000000000000000000000000000000000000000bb"
    );

    handle.shutdown();
}

#[tokio::test]
async fn branch_interaction_with_evm_snapshot_revert_and_anvil_reset() {
    let mut cfg = ForkConfig::default();
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let (handle, url) = start_test_server(cfg).await;
    let client = reqwest::Client::new();

    let target = "0x000000000000000000000000000000000000cafe";
    let snap_main = rpc_post(&client, &url, "evm_snapshot", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();

    // Mutate main, save branch "checkpoint", then revert main!
    rpc_post(&client, &url, "anvil_setBalance", json!([target, "0x1234"])).await;
    rpc_post(&client, &url, "ethrex_branchCreate", json!(["checkpoint"])).await;
    assert_eq!(
        rpc_post(&client, &url, "evm_revert", json!([snap_main])).await["result"],
        json!(true)
    );
    assert_eq!(
        rpc_post(&client, &url, "eth_getBalance", json!([target, "latest"])).await["result"],
        "0x0"
    );

    // Checkout "checkpoint": balance is 0x1234! Take snapshot on "checkpoint", mutate, revert!
    rpc_post(
        &client,
        &url,
        "ethrex_branchCheckout",
        json!(["checkpoint"]),
    )
    .await;
    assert_eq!(
        rpc_post(&client, &url, "eth_getBalance", json!([target, "latest"])).await["result"],
        "0x1234"
    );

    let snap_cp = rpc_post(&client, &url, "evm_snapshot", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();
    rpc_post(&client, &url, "anvil_setBalance", json!([target, "0x9999"])).await;
    assert_eq!(
        rpc_post(&client, &url, "eth_getBalance", json!([target, "latest"])).await["result"],
        "0x9999"
    );
    assert_eq!(
        rpc_post(&client, &url, "evm_revert", json!([snap_cp])).await["result"],
        json!(true)
    );
    assert_eq!(
        rpc_post(&client, &url, "eth_getBalance", json!([target, "latest"])).await["result"],
        "0x1234"
    );

    // anvil_reset clears all branches back to a single clean "main".
    let reset = rpc_post(&client, &url, "anvil_reset", json!([])).await;
    assert!(reset.get("error").is_none(), "reset failed: {reset}");
    let branches = rpc_post(&client, &url, "ethrex_branchList", json!([])).await["result"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0]["name"], "main");
    assert_eq!(branches[0]["active"], true);
    assert!(branches[0]["parentBranch"].is_null());

    handle.shutdown();
}

#[tokio::test]
async fn branch_error_cases_and_max_branches_cap() {
    let mut cfg = ForkConfig::default();
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let (handle, url) = start_test_server(cfg).await;
    let client = reqwest::Client::new();

    // Invalid names -> -32602
    for bad in ["", "bad name", "../etc", "a//b", "/lead", "trail/"] {
        let resp = rpc_post(&client, &url, "ethrex_branchCreate", json!([bad])).await;
        assert_eq!(
            resp["error"]["code"], -32602,
            "expected InvalidParams for '{bad}': {resp}"
        );
    }

    // Wrong param types / excess params -> -32602
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchCreate", json!(["ok", 123])).await["error"]["code"],
        -32602
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "ethrex_branchCreate",
            json!(["ok", "main", "extra"])
        )
        .await["error"]["code"],
        -32602
    );
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchList", json!(["unexpected"])).await["error"]["code"],
        -32602
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "ethrex_branchDiff",
            json!(["main", "main", "extra"])
        )
        .await["error"]["code"],
        -32602
    );

    // Duplicate branch creation -> -32602 (never silently overwrites!)
    assert!(
        rpc_post(&client, &url, "ethrex_branchCreate", json!(["dup"]))
            .await
            .get("error")
            .is_none()
    );
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchCreate", json!(["dup"])).await["error"]["code"],
        -32602
    );

    // Malformed branch names on checkout / delete / diff / fromBranch -> -32602 (not NotFound).
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchCheckout", json!(["../bad"])).await["error"]["code"],
        -32602
    );
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchDelete", json!(["../bad"])).await["error"]["code"],
        -32602
    );
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchDiff", json!(["../bad"])).await["error"]["code"],
        -32602
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "ethrex_branchCreate",
            json!(["valid-name", "../bad"])
        )
        .await["error"]["code"],
        -32602
    );

    // Malformed non-array JSON-RPC params (e.g. object) -> -32602 (never silently defaults).
    let bad_params_resp = client
        .post(&url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ethrex_branchDiff",
            "params": {"branchA": "main"}
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(bad_params_resp["error"]["code"], -32602);

    // Explicit `params: null` and excess legacy `ethrex_diffBranch` args -> -32602.
    let null_params_resp = client
        .post(&url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ethrex_branchDiff",
            "params": Value::Null
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(null_params_resp["error"]["code"], -32602);
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "ethrex_diffBranch",
            json!(["main", "main", "extra"])
        )
        .await["error"]["code"],
        -32602
    );

    // Source branch not found -> -32000
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "ethrex_branchCreate",
            json!(["child", "nonexistent"])
        )
        .await["error"]["code"],
        -32000
    );

    // Delete "main" -> -32602
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchDelete", json!(["main"])).await["error"]["code"],
        -32602
    );

    // Delete active branch -> -32602
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["dup"])).await;
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchDelete", json!(["dup"])).await["error"]["code"],
        -32602
    );

    // Delete / checkout / diff nonexistent branch -> -32000
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchDelete", json!(["ghost"])).await["error"]["code"],
        -32000
    );
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchCheckout", json!(["ghost"])).await["error"]["code"],
        -32000
    );
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchDiff", json!(["ghost", "main"])).await["error"]["code"],
        -32000
    );
    assert_eq!(
        rpc_post(&client, &url, "ethrex_branchDiff", json!(["main", "ghost"])).await["error"]["code"],
        -32000
    );

    // Enforce MAX_BRANCHES cap cleanly: currently have 2 branches ("main", "dup").
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["main"])).await;
    for i in 2..MAX_BRANCHES {
        let resp = rpc_post(
            &client,
            &url,
            "ethrex_branchCreate",
            json!([format!("b-{i}")]),
        )
        .await;
        assert!(
            resp.get("error").is_none(),
            "creating branch {i} failed unexpectedly: {resp}"
        );
    }

    // One more exceeds MAX_BRANCHES -> -32005 ResourceLimit!
    let overflow = rpc_post(&client, &url, "ethrex_branchCreate", json!(["overflow"])).await;
    assert_eq!(overflow["error"]["code"], -32005);

    // Deleting a branch frees a slot immediately!
    let freed = rpc_post(&client, &url, "ethrex_branchDelete", json!(["dup"])).await;
    assert_eq!(freed["result"]["remainingBranches"], MAX_BRANCHES - 1);
    let reused = rpc_post(&client, &url, "ethrex_branchCreate", json!(["overflow"])).await;
    assert!(
        reused.get("error").is_none(),
        "expected branch creation to succeed after delete: {reused}"
    );

    handle.shutdown();
}

#[tokio::test]
async fn branch_rpcs_respect_bearer_auth_perimeter() {
    let cfg = ForkConfig {
        security: SecurityConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            auth_token: Some("super-secret-branch-token".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let (handle, url) = start_test_server(cfg).await;
    let client = reqwest::Client::new();

    for (method, params) in [
        ("ethrex_branchList", json!([])),
        ("ethrex_branchCreate", json!(["unauth"])),
        ("ethrex_branchCheckout", json!(["main"])),
        ("ethrex_branchDelete", json!(["unauth"])),
        ("ethrex_branchDiff", json!(["main"])),
    ] {
        let status = client
            .post(&url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(
            status,
            reqwest::StatusCode::UNAUTHORIZED,
            "expected 401 without Bearer token for {method}"
        );
    }

    let ok = client
        .post(&url)
        .header("Authorization", "Bearer super-secret-branch-token")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ethrex_branchCreate", "params": ["auth-ok"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let body: Value = ok.json().await.unwrap();
    assert_eq!(body["result"]["name"], "auth-ok");

    handle.shutdown();
}

struct PopulatedTestBase {
    accounts: SeededHashMap<Address, AccountState>,
    storage: SeededHashMap<(Address, H256), U256>,
    codes: SeededHashMap<H256, Code>,
    enumerable: bool,
    authoritative_storage_root: bool,
    fail_code_lookup: bool,
}

impl ForkBaseState for PopulatedTestBase {
    fn backend_kind(&self) -> &'static str {
        "test-populated-base"
    }

    fn chain_config(&self) -> ChainConfig {
        ChainConfig::default()
    }

    fn base_header(&self) -> BlockHeader {
        BlockHeader::default()
    }

    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, ForkError> {
        Ok(self.accounts.get(&address).copied())
    }

    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ForkError> {
        Ok(self
            .storage
            .get(&(address, slot))
            .copied()
            .unwrap_or_default())
    }

    fn get_account_code(&self, _address: Address, code_hash: H256) -> Result<Code, ForkError> {
        if self.fail_code_lookup {
            return Err(ForkError::UpstreamRpc("simulated missing bytecode".into()));
        }
        Ok(self.codes.get(&code_hash).cloned().unwrap_or_default())
    }

    fn get_code_by_hash(&self, code_hash: H256) -> Result<Option<Code>, ForkError> {
        if self.fail_code_lookup {
            return Err(ForkError::UpstreamRpc("simulated missing bytecode".into()));
        }
        Ok(self.codes.get(&code_hash).cloned())
    }

    fn get_block_hash(&self, _block_number: u64) -> Result<Option<H256>, ForkError> {
        Ok(None)
    }

    fn get_block_by_number(&self, _block_number: u64) -> Result<Option<Block>, ForkError> {
        Ok(None)
    }

    fn get_block_by_hash(&self, _block_hash: H256) -> Result<Option<Block>, ForkError> {
        Ok(None)
    }

    fn enumerate_storage_slots(&self, address: Address) -> Option<Vec<H256>> {
        if !self.enumerable {
            return None;
        }
        Some(
            self.storage
                .iter()
                .filter_map(|(&(a, slot), val)| (a == address && !val.is_zero()).then_some(slot))
                .collect(),
        )
    }

    fn has_authoritative_storage_root(&self) -> bool {
        self.authoritative_storage_root
    }
}

#[test]
fn populated_base_storage_wipe_zeroing_truncation_and_legacy_fail_closed() {
    let contract = Address::from_low_u64_be(0xaaaa);
    let storage_only = Address::from_low_u64_be(0xbbbb);
    let slot0 = H256::from_low_u64_be(0);
    let slot1 = H256::from_low_u64_be(1);
    let non_empty_root = H256::from_low_u64_be(0x123456);
    assert_ne!(non_empty_root, *EMPTY_TRIE_HASH);

    let code_bytes = counter_runtime_bytecode();
    let code_hash = H256(keccak_hash(&code_bytes));
    let code = Code::from_bytecode(code_bytes, &ethrex_crypto::NativeCrypto);

    let make_base = |enumerable: bool, fail_code_lookup: bool| {
        let mut accounts = SeededHashMap::default();
        accounts.insert(
            contract,
            AccountState {
                nonce: 2,
                balance: U256::from(500u64),
                storage_root: non_empty_root,
                code_hash,
            },
        );
        accounts.insert(
            storage_only,
            AccountState {
                nonce: 0,
                balance: U256::zero(),
                storage_root: non_empty_root,
                code_hash: *EMPTY_KECCAK_HASH,
            },
        );
        let mut storage = SeededHashMap::default();
        storage.insert((contract, slot0), U256::from(0x11u64));
        storage.insert((contract, slot1), U256::from(0x22u64));
        storage.insert((storage_only, slot0), U256::from(0x99u64));
        let mut codes = SeededHashMap::default();
        codes.insert(code_hash, code.clone());
        PopulatedTestBase {
            accounts,
            storage,
            codes,
            enumerable,
            authoritative_storage_root: true,
            fail_code_lookup,
        }
    };

    let root = ForkStateLayer::empty(
        #[cfg(feature = "ethrexdb")]
        None,
    );

    // 1. Storage-only wipe (`removed_storage: true`, metadata unchanged) on enumerable base:
    //    both inherited slots are enumerated and diffed with `truncated = false`.
    let cleared_layer = root.with_updates(
        vec![AccountUpdate {
            address: contract,
            removed: false,
            info: None,
            code: None,
            added_storage: SeededHashMap::default(),
            removed_storage: true,
        }],
        #[cfg(feature = "ethrexdb")]
        None,
    );
    let enum_base = make_base(true, false);
    let enum_diff = root
        .detailed_diff_against(&cleared_layer, &enum_base)
        .expect("enumerable storage wipe diff");
    assert!(!enum_diff.truncated);
    assert_eq!(enum_diff.account_count, 1);
    assert_eq!(enum_diff.storage_slot_count, 2);
    assert!(!enum_diff.accounts[0].storage_cleared);
    assert_eq!(
        enum_diff.accounts[0].storage[&format!("{slot0:#x}")].before,
        "0x11"
    );
    assert_eq!(
        enum_diff.accounts[0].storage[&format!("{slot0:#x}")].after,
        "0x0"
    );
    assert_eq!(
        enum_diff.accounts[0].storage[&format!("{slot1:#x}")].before,
        "0x22"
    );
    assert_eq!(
        enum_diff.accounts[0].storage[&format!("{slot1:#x}")].after,
        "0x0"
    );

    // 2. Same storage-only wipe on a NON-ENUMERABLE base: account is NOT silently dropped,
    //    `storage_cleared == true`, `truncated == true`, and legacy `diff_against` fails closed!
    let non_enum_base = make_base(false, false);
    let non_enum_diff = root
        .detailed_diff_against(&cleared_layer, &non_enum_base)
        .expect("non-enumerable storage wipe diff");
    assert!(non_enum_diff.truncated);
    assert_eq!(non_enum_diff.account_count, 1);
    assert!(non_enum_diff.accounts[0].storage_cleared);
    assert_eq!(non_enum_diff.accounts[0].address, format!("{contract:#x}"));
    let legacy_err = root
        .diff_against(&cleared_layer, &non_enum_base)
        .expect_err("legacy diff must fail closed when truncated");
    assert!(matches!(legacy_err, ForkError::ResourceLimit(_)));

    // 3. Zeroing the final inherited slot of a storage-only account on an enumerable base
    //    classifies it as `Destroyed` (not `Modified`).
    let mut zero_slot = SeededHashMap::default();
    zero_slot.insert(slot0, U256::zero());
    let zeroed_layer = root.with_updates(
        vec![AccountUpdate {
            address: storage_only,
            removed: false,
            info: None,
            code: None,
            added_storage: zero_slot,
            removed_storage: false,
        }],
        #[cfg(feature = "ethrexdb")]
        None,
    );
    let zero_diff = root
        .detailed_diff_against(&zeroed_layer, &enum_base)
        .expect("zeroed final slot diff");
    assert_eq!(zero_diff.account_count, 1);
    assert_eq!(zero_diff.accounts[0].status, AccountDiffStatus::Destroyed);

    // 4. Legacy `diff_against` succeeds without resolving bytecode even when code lookup fails.
    let new_code_layer = root.with_updates(
        vec![AccountUpdate {
            address: contract,
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(500u64),
                nonce: 2,
            }),
            code: None,
            added_storage: SeededHashMap::default(),
            removed_storage: false,
        }],
        #[cfg(feature = "ethrexdb")]
        None,
    );
    let broken_code_base = make_base(true, true);
    let legacy_ok = root
        .diff_against(&new_code_layer, &broken_code_base)
        .expect("legacy diff should not require bytecode resolution");
    assert_eq!(legacy_ok.len(), 1);
    assert!(legacy_ok[0].code_changed);

    // 5. Explicit truncation boundary tests: account cap, per-account slot cap, total slot cap.
    let mut many_updates = Vec::new();
    for i in 1u64..=3 {
        let mut s = SeededHashMap::default();
        s.insert(H256::from_low_u64_be(10), U256::from(i));
        s.insert(H256::from_low_u64_be(20), U256::from(i + 10));
        many_updates.push(AccountUpdate {
            address: Address::from_low_u64_be(0x5000 + i),
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(i),
                nonce: 0,
            }),
            code: None,
            added_storage: s,
            removed_storage: false,
        });
    }
    let multi_layer = root.with_updates(
        many_updates,
        #[cfg(feature = "ethrexdb")]
        None,
    );

    // Account cap = 2 (3 changed accounts) -> truncated!
    let acct_capped = root
        .detailed_diff_against_with_limits(&multi_layer, &enum_base, 2, 100, 100, false)
        .expect("account capped");
    assert!(acct_capped.truncated);
    assert_eq!(acct_capped.account_count, 2);

    // Per-account slot cap = 1 (2 slots per account) -> truncated!
    let per_acct_capped = root
        .detailed_diff_against_with_limits(&multi_layer, &enum_base, 10, 1, 100, false)
        .expect("per-account slot capped");
    assert!(per_acct_capped.truncated);
    assert!(
        per_acct_capped
            .accounts
            .iter()
            .all(|a| a.storage.len() == 1)
    );

    // Total slot cap = 3 (6 total slots across 3 accounts) -> truncated!
    let total_capped = root
        .detailed_diff_against_with_limits(&multi_layer, &enum_base, 10, 10, 3, false)
        .expect("total slot capped");
    assert!(total_capped.truncated);
    assert_eq!(total_capped.storage_slot_count, 3);

    // 6. Unverified RPC fork (`has_authoritative_storage_root == false`) synthesizing
    //    `EMPTY_TRIE_HASH` still flags inherited storage wipe conservatively!
    let mut unverified_base = make_base(false, false);
    unverified_base.authoritative_storage_root = false;
    unverified_base
        .accounts
        .get_mut(&contract)
        .unwrap()
        .storage_root = *EMPTY_TRIE_HASH;
    let unverified_diff = root
        .detailed_diff_against(&cleared_layer, &unverified_base)
        .expect("unverified rpc wipe diff");
    assert!(unverified_diff.truncated);
    assert_eq!(unverified_diff.account_count, 1);
    assert!(unverified_diff.accounts[0].storage_cleared);
    assert!(matches!(
        root.diff_against(&cleared_layer, &unverified_base),
        Err(ForkError::ResourceLimit(_))
    ));

    // 7. Truncation at `max_slots_per_account = 1` does NOT misclassify a storage-only account
    //    ({0:1, 1:1} -> {2:1}) as Destroyed — it remains Modified!
    let trunc_addr = Address::from_low_u64_be(0xcccc);
    let mut before_slots = SeededHashMap::default();
    before_slots.insert(H256::from_low_u64_be(0), U256::from(1u64));
    before_slots.insert(H256::from_low_u64_be(1), U256::from(1u64));
    let mut after_slots = SeededHashMap::default();
    after_slots.insert(H256::from_low_u64_be(2), U256::from(1u64));
    let layer_before = root.with_updates(
        vec![AccountUpdate {
            address: trunc_addr,
            removed: false,
            info: None,
            code: None,
            added_storage: before_slots,
            removed_storage: false,
        }],
        #[cfg(feature = "ethrexdb")]
        None,
    );
    let layer_after = root.with_updates(
        vec![AccountUpdate {
            address: trunc_addr,
            removed: false,
            info: None,
            code: None,
            added_storage: after_slots,
            removed_storage: false,
        }],
        #[cfg(feature = "ethrexdb")]
        None,
    );
    let trunc_status = layer_before
        .detailed_diff_against_with_limits(&layer_after, &enum_base, 10, 1, 10, false)
        .expect("truncated storage-only diff");
    assert!(trunc_status.truncated);
    assert_eq!(trunc_status.account_count, 1);
    assert_eq!(
        trunc_status.accounts[0].status,
        AccountDiffStatus::Modified,
        "truncated storage-only account with remaining nonzero slot in after must be Modified"
    );
}

#[tokio::test]
async fn cross_branch_snapshot_isolation_and_branch_local_pending_txs() {
    let cfg = ForkConfig {
        no_mining: true,
        security: SecurityConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..Default::default()
        },
        ..Default::default()
    };
    let (handle, url) = start_test_server(cfg).await;
    let client = reqwest::Client::new();

    let acct0 = rpc_post(&client, &url, "eth_accounts", json!([])).await["result"][0]
        .as_str()
        .unwrap()
        .to_string();
    let recipient = "0x000000000000000000000000000000000000dead";

    // Take a snapshot on "main", mutate "main", create "side" off "main", and checkout "side".
    let snap_main = rpc_post(&client, &url, "evm_snapshot", json!([])).await["result"]
        .as_str()
        .unwrap()
        .to_string();
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([recipient, "0x111"]),
    )
    .await;
    rpc_post(&client, &url, "ethrex_branchCreate", json!(["side"])).await;
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["side"])).await;

    // Cross-branch evm_revert of main's snapshot while on "side" MUST return false and NOT
    // corrupt "side" or discard main's snapshot!
    assert_eq!(
        rpc_post(&client, &url, "evm_revert", json!([snap_main])).await["result"],
        json!(false)
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getBalance",
            json!([recipient, "latest"])
        )
        .await["result"],
        "0x111"
    );

    // Queue an uncommitted pending tx on "side" (manual mining mode).
    let tx_side = rpc_post(
        &client,
        &url,
        "eth_sendTransaction",
        json!([{"from": acct0, "to": recipient, "value": "0x200", "gas": "0x5208"}]),
    )
    .await;
    assert!(
        tx_side.get("error").is_none(),
        "pending tx failed: {tx_side}"
    );
    assert_eq!(
        rpc_post(&client, &url, "txpool_status", json!([])).await["result"]["pending"],
        "0x1"
    );

    // Checkout "main": pending pool is 0 (isolated!), and main's snapshot still reverts cleanly!
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["main"])).await;
    assert_eq!(
        rpc_post(&client, &url, "txpool_status", json!([])).await["result"]["pending"],
        "0x0"
    );
    assert_eq!(
        rpc_post(&client, &url, "evm_revert", json!([snap_main])).await["result"],
        json!(true)
    );
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getBalance",
            json!([recipient, "latest"])
        )
        .await["result"],
        "0x0"
    );

    // Return to "side": its pending tx was preserved losslessly and mines cleanly!
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["side"])).await;
    assert_eq!(
        rpc_post(&client, &url, "txpool_status", json!([])).await["result"]["pending"],
        "0x1"
    );
    rpc_post(&client, &url, "anvil_mine", json!([1])).await;
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getBalance",
            json!([recipient, "latest"])
        )
        .await["result"],
        "0x311"
    );

    handle.shutdown();
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn ethrexdb_readonly_branch_isolation_and_exact_diff() {
    use ethrex_common::types::{Genesis, GenesisAccount};
    use ethrex_storage::{EngineType, Store};

    let dir = tempfile::tempdir().expect("tempdir");
    let contract_addr = Address::from_low_u64_be(0x7777);
    let slot0 = H256::from_low_u64_be(0);
    let init_val = U256::from(100u64);
    let code = counter_runtime_bytecode();

    {
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
        let mut genesis = Genesis::default();
        genesis.config.chain_id = 1;
        genesis.config.shanghai_time = Some(0);
        genesis.config.cancun_time = Some(0);
        genesis.config.prague_time = Some(0);
        genesis.config.osaka_time = Some(0);
        genesis.alloc.insert(
            contract_addr,
            GenesisAccount {
                code,
                storage: [(U256::from_big_endian(slot0.as_bytes()), init_val)]
                    .into_iter()
                    .collect(),
                balance: U256::from(5_000_000_000u64),
                nonce: 1,
            },
        );
        store.add_initial_state(genesis).await.expect("add genesis");
        store.shutdown().await.expect("shutdown writer");
    }

    let dat_path = dir.path().join("ethrexdb.dat");
    let dat_before = std::fs::read(&dat_path).expect("read dat before");

    let mut cfg = ForkConfig {
        datadir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    cfg.security.bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let (handle, url) = start_test_server(cfg).await;
    let client = reqwest::Client::new();

    let contract_hex = format!("{contract_addr:#x}");
    let slot0_hex = format!("{slot0:#x}");

    let main_list = rpc_post(&client, &url, "ethrex_branchList", json!([])).await["result"]
        .as_array()
        .unwrap()
        .clone();
    let root_main = main_list[0]["stateRoot"].as_str().unwrap().to_string();

    rpc_post(&client, &url, "ethrex_branchCreate", json!(["branch-a"])).await;
    rpc_post(&client, &url, "ethrex_branchCreate", json!(["branch-b"])).await;

    // Mutate branch-a: slot 0 -> 0x111
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["branch-a"])).await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            contract_hex,
            slot0_hex,
            "0x0000000000000000000000000000000000000000000000000000000000000111"
        ]),
    )
    .await;
    let root_a = rpc_post(&client, &url, "ethrex_branchCheckout", json!(["branch-a"])).await
        ["result"]["stateRoot"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        root_a, root_main,
        "branch-a must compute real new stateRoot"
    );

    // Mutate branch-b: slot 0 -> 0x222 and bump balance.
    rpc_post(&client, &url, "ethrex_branchCheckout", json!(["branch-b"])).await;
    rpc_post(
        &client,
        &url,
        "anvil_setStorageAt",
        json!([
            contract_hex,
            slot0_hex,
            "0x0000000000000000000000000000000000000000000000000000000000000222"
        ]),
    )
    .await;
    rpc_post(
        &client,
        &url,
        "anvil_setBalance",
        json!([contract_hex, "0x1a13b8600"]),
    )
    .await;
    let root_b = rpc_post(&client, &url, "ethrex_branchCheckout", json!(["branch-b"])).await
        ["result"]["stateRoot"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(root_b, root_main);
    assert_ne!(
        root_b, root_a,
        "branch-a and branch-b must have distinct stateRoots"
    );

    // Checkout main: original storage and stateRoot are 100% preserved!
    let main_co = rpc_post(&client, &url, "ethrex_branchCheckout", json!(["main"])).await;
    assert_eq!(main_co["result"]["stateRoot"], root_main);
    assert_eq!(
        rpc_post(
            &client,
            &url,
            "eth_getStorageAt",
            json!([contract_hex, slot0_hex, "latest"])
        )
        .await["result"],
        "0x0000000000000000000000000000000000000000000000000000000000000064"
    );

    // Exact diff between branch-a and branch-b:
    let diff = rpc_post(
        &client,
        &url,
        "ethrex_branchDiff",
        json!(["branch-a", "branch-b"]),
    )
    .await["result"]
        .clone();
    assert_eq!(diff["beforeBranch"]["stateRoot"], root_a);
    assert_eq!(diff["afterBranch"]["stateRoot"], root_b);
    assert_eq!(diff["accountCount"], 1);
    assert_eq!(diff["storageSlotCount"], 1);
    assert_eq!(diff["accounts"][0]["address"], contract_hex);
    assert_eq!(diff["accounts"][0]["status"], "modified");
    assert_eq!(
        diff["accounts"][0]["balance"],
        json!({"before": "0x12a05f200", "after": "0x1a13b8600"})
    );
    assert_eq!(
        diff["accounts"][0]["storage"][&slot0_hex],
        json!({"before": "0x111", "after": "0x222"})
    );

    // Cleanly delete branch-b, then verify anvil_reset preserves a Merkle-consistent funded dev
    // account proof against the post-reset stateRoot!
    let del = rpc_post(&client, &url, "ethrex_branchDelete", json!(["branch-b"])).await;
    assert_eq!(del["result"]["deleted"], "branch-b");

    let reset = rpc_post(&client, &url, "anvil_reset", json!([])).await;
    assert!(reset.get("error").is_none(), "anvil_reset failed: {reset}");
    let reset_list = rpc_post(&client, &url, "ethrex_branchList", json!([])).await["result"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(reset_list.len(), 1);
    let reset_root_hex = reset_list[0]["stateRoot"].as_str().unwrap();
    let reset_root = H256::from_slice(
        &hex::decode(reset_root_hex.trim_start_matches("0x")).expect("decode root"),
    );
    let dev0_hex = rpc_post(&client, &url, "eth_accounts", json!([])).await["result"][0]
        .as_str()
        .unwrap()
        .to_string();
    let dev0_addr =
        Address::from_slice(&hex::decode(dev0_hex.trim_start_matches("0x")).expect("decode dev0"));
    let dev0_proof = rpc_post(
        &client,
        &url,
        "eth_getProof",
        json!([dev0_hex, [], "latest"]),
    )
    .await["result"]
        .clone();
    let acct_nodes: Vec<Bytes> = dev0_proof["accountProof"]
        .as_array()
        .expect("post-reset accountProof")
        .iter()
        .map(|s| Bytes::from(hex::decode(s.as_str().unwrap().trim_start_matches("0x")).unwrap()))
        .collect();
    let proven_dev0 = ethrex_fork::verify::verify_account_proof(reset_root, dev0_addr, &acct_nodes)
        .expect("verify post-reset dev0 MPT proof")
        .expect("funded dev0 must exist in post-reset EthrexDB trie");
    assert_eq!(
        proven_dev0.balance,
        U256::from(10_000u64) * U256::exp10(18),
        "post-reset EthrexDB trie must match funded dev account balance"
    );

    handle.shutdown();

    // Underlying EthrexDB datadir must be bit-for-bit untouched!
    let dat_after = std::fs::read(&dat_path).expect("read dat after");
    assert_eq!(dat_before, dat_after, "read-only EthrexDB datadir mutated");
}
