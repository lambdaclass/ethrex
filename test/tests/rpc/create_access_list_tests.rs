//! `eth_createAccessList` returns the addresses and storage keys the transaction accesses.
//!
//! execution-apis leaves out the sender, the recipient (or the created contract) and the
//! precompiles unless the transaction accesses a storage key of theirs, and forbids removing
//! any other accessed address or storage key because the transaction uses less gas without
//! it. ethrex also leaves out the coinbase, which EIP-3651 warms from Shanghai.

use ethrex_rpc::test_utils::{call_http, default_context_with_storage, setup_store};

/// A genesis-funded EOA, so the call is not rejected for insufficient balance.
const RICH: &str = "0x3f1eae7d46d88f08fc2f8ed27fcb2ab183eb2d0e";

/// An address with no code, where the tests below put a contract through a state override.
const CONTRACT: &str = "0x00000000000000000000000000000000000c0de0";

/// The access list of a successful `eth_createAccessList` call.
async fn access_list(body: String) -> Vec<serde_json::Value> {
    let context = default_context_with_storage(setup_store().await).await;
    let response = call_http(&context, body).await;
    let result = &response["result"];
    assert!(
        result.get("error").is_none(),
        "eth_createAccessList should not report an execution error: {response}"
    );
    result["accessList"]
        .as_array()
        .unwrap_or_else(|| panic!("accessList should be an array, got {response}"))
        .clone()
}

/// A plain value transfer from an account to itself touches only the sender, so the access
/// list is empty.
#[tokio::test]
async fn create_access_list_omits_the_sender_and_recipient() {
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{RICH}","value":"0x1"}},"latest"],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert!(
        access_list.is_empty(),
        "the sender and recipient must not be listed, got {access_list:?}"
    );
}

/// A contract that reads the balance of another account accesses that account without a
/// storage key, so the list holds it with no storage keys.
#[tokio::test]
async fn create_access_list_keeps_an_account_only_access() {
    // PUSH20 0x..dead, BALANCE, STOP.
    let code = "0x73000000000000000000000000000000000000dead3100";
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{CONTRACT}"}},"latest",{{"{CONTRACT}":{{"code":"{code}"}}}}],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert_eq!(
        access_list,
        vec![serde_json::json!({
            "address": "0x000000000000000000000000000000000000dead",
            "storageKeys": []
        })]
    );
}

/// The coinbase is warm from Shanghai (EIP-3651), so reading its balance does not list it.
#[tokio::test]
async fn create_access_list_omits_the_coinbase() {
    // COINBASE, BALANCE, STOP.
    let code = "0x413100";
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{CONTRACT}"}},"latest",{{"{CONTRACT}":{{"code":"{code}"}}}}],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert!(
        access_list.is_empty(),
        "the coinbase must not be listed, got {access_list:?}"
    );
}
