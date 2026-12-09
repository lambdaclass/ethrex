//! `eth_createAccessList` returns the addresses and storage keys the transaction accesses.
//!
//! execution-apis leaves out the sender, the recipient (or the created contract) and the
//! precompiles unless the transaction accesses a storage key of theirs, and forbids removing
//! any other accessed address or storage key because the transaction uses less gas without
//! it. That includes the coinbase: EIP-3651 warms it from Shanghai, but an access to it is
//! listed all the same.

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

/// The coinbase of the test chain, a plain account distinct from the sender and the contract.
const COINBASE: &str = "0x0000000000000000000000000000000000000000";

/// The identity precompile.
const IDENTITY: &str = "0x0000000000000000000000000000000000000004";

/// Where the tests below relocate the identity precompile.
const RELOCATED: &str = "0x0000000000000000000000000000000000000aaa";

/// A transaction that never touches the coinbase does not list it, although it is paid the
/// transaction fee.
#[tokio::test]
async fn create_access_list_omits_an_untouched_coinbase() {
    // STOP.
    let code = "0x00";
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{CONTRACT}"}},"latest",{{"{CONTRACT}":{{"code":"{code}"}}}}],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert!(
        access_list.is_empty(),
        "the coinbase must not be listed, got {access_list:?}"
    );
}

/// Reading the balance of the coinbase accesses it without a storage key, so the list holds
/// it with no storage keys even though EIP-3651 warms it from Shanghai.
#[tokio::test]
async fn create_access_list_keeps_an_accessed_coinbase() {
    // COINBASE, BALANCE, STOP.
    let code = "0x413100";
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{CONTRACT}"}},"latest",{{"{CONTRACT}":{{"code":"{code}"}}}}],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert_eq!(
        access_list,
        vec![serde_json::json!({ "address": COINBASE, "storageKeys": [] })]
    );
}

/// Entries the caller supplies without a storage key for the sender, the recipient or a
/// precompile are left out like the accesses to them.
#[tokio::test]
async fn create_access_list_omits_supplied_entries_for_warm_accounts() {
    // STOP.
    let code = "0x00";
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{CONTRACT}","accessList":[{{"address":"{RICH}","storageKeys":[]}},{{"address":"{CONTRACT}","storageKeys":[]}},{{"address":"{IDENTITY}","storageKeys":[]}}]}},"latest",{{"{CONTRACT}":{{"code":"{code}"}}}}],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert!(
        access_list.is_empty(),
        "the sender, recipient and precompile must not be listed, got {access_list:?}"
    );
}

/// A precompile relocated by a state override is a precompile at its destination, so a call
/// to it is not listed.
#[tokio::test]
async fn create_access_list_omits_a_relocated_precompile() {
    // STATICCALL(GAS, 0x0aaa, 0, 0, 0, 0), STOP.
    let code = "0x6000600060006000610aaa5afa00";
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{CONTRACT}"}},"latest",{{"{CONTRACT}":{{"code":"{code}"}},"{IDENTITY}":{{"movePrecompileToAddress":"{RELOCATED}"}}}}],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert!(
        access_list.is_empty(),
        "the relocated precompile must not be listed, got {access_list:?}"
    );
}

/// A state override takes the overridden address out of the precompiles, so an entry the
/// caller supplies for it is kept like for any other account.
#[tokio::test]
async fn create_access_list_keeps_a_supplied_entry_for_an_overridden_precompile() {
    // STOP.
    let code = "0x00";
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{CONTRACT}","accessList":[{{"address":"{IDENTITY}","storageKeys":[]}}]}},"latest",{{"{CONTRACT}":{{"code":"{code}"}},"{IDENTITY}":{{"balance":"0x1"}}}}],"id":1}}"#
    );
    let access_list = access_list(body).await;
    assert_eq!(
        access_list,
        vec![serde_json::json!({ "address": IDENTITY, "storageKeys": [] })]
    );
}
