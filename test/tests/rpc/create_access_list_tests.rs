//! `eth_createAccessList` lists every address and storage slot the call accessed, those a
//! reverted call or a failed transaction accessed included, leaving out the sender, the
//! recipient and the precompiles unless they have a storage key. The coinbase is listed like
//! any other account, though it is warm from the start of the transaction from Shanghai on.
//! The precompiles are those the call runs with: a state override that moves a precompile
//! makes its new address one, and the address it overrides an ordinary account.

use bytes::Bytes;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::{Blockchain, BlockchainOptions, BlockchainType, L2Config};
use ethrex_common::types::{
    AccessListEntry, EIP1559Transaction, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount,
    Transaction, TxKind,
};
use ethrex_common::{Address, H160, H256, U256};
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_levm::errors::TxValidationError;
use ethrex_levm::hooks::l2_hook::{FEE_TOKEN_RATIO_ADDRESS, FEE_TOKEN_REGISTRY_ADDRESS};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::rpc::RpcApiContext;
use ethrex_rpc::test_utils::{TEST_GENESIS, call_http, default_context_with_storage, setup_store};
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;
use serde_json::{Value, json};
use std::sync::Arc;

/// A genesis-funded EOA, so the call is not rejected for insufficient balance.
const RICH: &str = "0x3f1eae7d46d88f08fc2f8ed27fcb2ab183eb2d0e";

/// A value transfer to oneself touches only the sender, who is also the recipient, and no
/// storage, so the access list is empty.
#[tokio::test]
async fn create_access_list_omits_an_account_only_access() {
    let context = default_context_with_storage(setup_store().await).await;
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_createAccessList","params":[{{"from":"{RICH}","to":"{RICH}","value":"0x1"}},"latest"],"id":1}}"#
    );
    let response = call_http(&context, body).await;
    let result = &response["result"];
    assert!(
        result.get("error").is_none(),
        "eth_createAccessList should not report an execution error: {response}"
    );
    let access_list = result["accessList"]
        .as_array()
        .unwrap_or_else(|| panic!("accessList should be an array, got {response}"));
    assert!(
        access_list.is_empty(),
        "an account-only access must yield an empty access list, got {access_list:?}"
    );
}

/// The genesis-funded EOA above.
const SENDER: Address = H160([
    0x3f, 0x1e, 0xae, 0x7d, 0x46, 0xd8, 0x8f, 0x08, 0xfc, 0x2f, 0x8e, 0xd2, 0x7f, 0xcb, 0x2a, 0xb1,
    0x83, 0xeb, 0x2d, 0x0e,
]);
const COINBASE: Address = Address::repeat_byte(0xcb);
/// Storage-less accounts reached by `BALANCE`, `EXTCODESIZE`, `STATICCALL` and `CALL`.
const BALANCE_TARGET: Address = Address::repeat_byte(0xb1);
const CODE_SIZE_TARGET: Address = Address::repeat_byte(0xb2);
const STATIC_CALL_TARGET: Address = Address::repeat_byte(0xb3);
const CALL_TARGET: Address = Address::repeat_byte(0xb4);
/// Reads the storage of four storage-less accounts, then stops.
const PROBE: Address = Address::repeat_byte(0xa1);
/// Calls `REVERTER`, ignores its failure, then stops.
const CALLS_REVERTER: Address = Address::repeat_byte(0xa2);
/// Reads its slot 7, then reverts.
const REVERTER: Address = Address::repeat_byte(0xc1);
/// Reads its slot 9, then reverts: called directly, the transaction fails.
const REVERTS: Address = Address::repeat_byte(0xa3);
/// Touches only the sender, itself and precompiles.
const TOUCHES_WARM: Address = Address::repeat_byte(0xa4);
/// `TOUCHES_WARM`, reading its own slot 5 too.
const TOUCHES_WARM_AND_SLOT: Address = Address::repeat_byte(0xa5);
/// Reads the balance of the coinbase, then stops.
const READS_COINBASE: Address = Address::repeat_byte(0xa8);
/// Calls `COINBASE`, then stops.
const CALLS_COINBASE: Address = Address::repeat_byte(0xa9);
/// Pushes the coinbase address without accessing the account, then stops.
const NAMES_COINBASE: Address = Address::repeat_byte(0xaa);
/// An EOA that delegates to `COINBASE` (EIP-7702).
const DELEGATES_TO_COINBASE: Address = Address::repeat_byte(0xab);
/// Reads the balance of `BALANCE_TARGET` only.
const READS_ONE_BALANCE: Address = Address::repeat_byte(0xa6);
/// Reaches `IDENTITY_MOVED_TO` and the precompiles `0x04` and `0x03` by `STATICCALL`, and
/// `0x02` and `0x05` by `BALANCE`.
const REACHES_PRECOMPILES: Address = Address::repeat_byte(0xa7);
/// Reads the balance of `BALANCE_TARGET`, then that of `CALL_TARGET` only with more than
/// `GAS_THRESHOLD` gas left.
const BRANCHES_ON_GAS: Address = Address::repeat_byte(0xac);
/// With `CALL_GAS`, more gas is left than this only when the access list holds `BALANCE_TARGET`
/// and not `CALL_TARGET`: 76390 without a list, 76490 with the first and 74090 with both.
const GAS_THRESHOLD: u32 = 76_440;
/// Reads the balance of a different account for each length of the access list.
const NEVER_SETTLES: Address = Address::repeat_byte(0xad);
/// The gas limit of the calls to the two contracts above.
const CALL_GAS: u32 = 100_000;
/// Stops at once.
const STOPS: Address = Address::repeat_byte(0xae);
/// Clears its slot 3, which holds 1.
const CLEARS_SLOT: Address = Address::repeat_byte(0xaf);
/// Calls `READS_SLOT` with `STARVED_CALL_GAS`, ignores its result, then stops.
const STARVES_CALL: Address = Address::repeat_byte(0xba);
/// Reads its slot 6, then stops.
const READS_SLOT: Address = Address::repeat_byte(0xbb);
/// Enough for `READS_SLOT` when its slot is warm (105) and not when it is cold (2105).
const STARVED_CALL_GAS: u8 = 200;
/// Expands its memory for `EXPANSION_GAS`, then reads its slot 6.
const EXPANDS_THEN_READS_SLOT: Address = Address::repeat_byte(0xbc);
/// Expands its memory for `EXPANSION_GAS`, then calls `CALL_TARGET`.
const EXPANDS_THEN_CALLS: Address = Address::repeat_byte(0xbd);
/// `PUSH1`, `PUSH3` and `MSTORE` of the word at 65536, which makes the memory 2049 words long:
/// `9 + 3 * 2049 + 2049^2 / 512`.
const EXPANSION_GAS: u64 = 14_356;
/// Calls `DESTRUCTS` by `STATICCALL`, ignores its failure, then stops.
const STATIC_CALLS_DESTRUCTS: Address = Address::repeat_byte(0xbe);
/// `SELFDESTRUCT(CALL_TARGET)`.
const DESTRUCTS: Address = Address::repeat_byte(0xbf);
/// `EXTCODECOPY(CALL_TARGET, 0, 0, 2^256 - 1)`.
const COPIES_TOO_MUCH_CODE: Address = Address::repeat_byte(0xc2);
/// Returns the word 1.
const RETURNS_ONE: Address = Address::repeat_byte(0xc3);
/// `PUSH1 1`, `PUSH1 0`, `MSTORE`, `PUSH1 32`, `PUSH1 0`, `RETURN`.
const RETURN_ONE: [u8; 10] = [0x60, 1, 0x60, 0, 0x52, 0x60, 32, 0x60, 0, 0xf3];
/// Where a state override moves the identity precompile (`0x04`).
const IDENTITY_MOVED_TO: Address = Address::repeat_byte(0xd4);
/// A genesis-funded EOA of the Amsterdam test genesis.
const AMSTERDAM_SENDER: Address = H160([
    0x00, 0x00, 0x0a, 0x8d, 0x3f, 0x37, 0xaf, 0x8d, 0xef, 0x18, 0x83, 0x29, 0x62, 0xee, 0x00, 0x8d,
    0x8d, 0xca, 0x4f, 0x7b,
]);

/// The precompile at `number`.
fn precompile(number: u64) -> Address {
    Address::from_low_u64_be(number)
}

/// `BALANCE(address)`, its result dropped.
fn balance_of(address: Address) -> Vec<u8> {
    [&[0x73][..], address.as_bytes(), &[0x31, 0x50]].concat()
}

/// `EXTCODESIZE(address)`, its result dropped.
fn code_size_of(address: Address) -> Vec<u8> {
    [&[0x73][..], address.as_bytes(), &[0x3b, 0x50]].concat()
}

/// `STATICCALL(GAS, address, 0, 0, 0, 0)`, its result dropped.
fn static_call(address: Address) -> Vec<u8> {
    [
        &[0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x73][..],
        address.as_bytes(),
        &[0x5a, 0xfa, 0x50],
    ]
    .concat()
}

/// `CALL(GAS, address, 0, 0, 0, 0, 0)`, its result dropped.
fn call(address: Address) -> Vec<u8> {
    [
        &[0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x73][..],
        address.as_bytes(),
        &[0x5a, 0xf1, 0x50],
    ]
    .concat()
}

/// `SLOAD(slot)`, its result dropped.
fn sload(slot: u8) -> Vec<u8> {
    vec![0x60, slot, 0x54, 0x50]
}

/// `MSTORE(65536, 0)`.
const EXPAND_MEMORY: [u8; 7] = [0x60, 0x00, 0x62, 0x01, 0x00, 0x00, 0x52];
const STOP: [u8; 1] = [0x00];
/// `REVERT(0, 0)`.
const REVERT: [u8; 4] = [0x60, 0x00, 0x80, 0xfd];
/// `ADDRESS BALANCE POP`.
const OWN_BALANCE: [u8; 3] = [0x30, 0x31, 0x50];
/// `COINBASE BALANCE POP`.
const COINBASE_BALANCE: [u8; 3] = [0x41, 0x31, 0x50];

fn touches_warm() -> Vec<u8> {
    [
        balance_of(SENDER),
        OWN_BALANCE.to_vec(),
        balance_of(Address::from_low_u64_be(4)),
        static_call(Address::from_low_u64_be(2)),
    ]
    .concat()
}

/// `BALANCE(BALANCE_TARGET)`, then `if gas > GAS_THRESHOLD { BALANCE(CALL_TARGET) }`.
fn branches_on_gas() -> Vec<u8> {
    let first = balance_of(BALANCE_TARGET);
    // PUSH3 GAS_THRESHOLD, GAS, GT, PUSH1 <JUMPDEST>, JUMPI, STOP, JUMPDEST
    let jumpdest = u8::try_from(first.len() + 10).expect("a short contract");
    let threshold = GAS_THRESHOLD.to_be_bytes();
    [
        first,
        vec![0x62, threshold[1], threshold[2], threshold[3]],
        vec![0x5a, 0x11, 0x60, jumpdest, 0x57, 0x00, 0x5b],
        balance_of(CALL_TARGET),
        STOP.to_vec(),
    ]
    .concat()
}

/// `BALANCE(0x1000 + n)` with `n` the entries of the access list, worked out from the gas left:
/// each entry takes 2400 of it before the call starts.
fn never_settles() -> Vec<u8> {
    // The gas left at `GAS` without a list: `CALL_GAS`, less the intrinsic gas, `PUSH2` and `GAS`.
    let without_list = (CALL_GAS - 21_000 - 5).to_be_bytes();
    [
        // PUSH2 2400, GAS, PUSH3 without_list, SUB, DIV
        vec![0x61, 0x09, 0x60, 0x5a],
        vec![0x62, without_list[1], without_list[2], without_list[3]],
        vec![0x03, 0x04],
        // PUSH2 0x1000, ADD, BALANCE, POP
        vec![0x61, 0x10, 0x00, 0x01, 0x31, 0x50],
        STOP.to_vec(),
    ]
    .concat()
}

/// `genesis` with the contracts above and `COINBASE`.
async fn store_with_contracts(genesis: &str) -> Store {
    let mut genesis: Genesis = serde_json::from_str(genesis).expect("test genesis is valid");
    genesis.coinbase = COINBASE;
    let contracts = [
        (
            PROBE,
            [
                balance_of(BALANCE_TARGET),
                code_size_of(CODE_SIZE_TARGET),
                static_call(STATIC_CALL_TARGET),
                call(CALL_TARGET),
                STOP.to_vec(),
            ]
            .concat(),
        ),
        (CALLS_REVERTER, [call(REVERTER), STOP.to_vec()].concat()),
        (REVERTER, [sload(7), REVERT.to_vec()].concat()),
        (REVERTS, [sload(9), REVERT.to_vec()].concat()),
        (TOUCHES_WARM, [touches_warm(), STOP.to_vec()].concat()),
        (
            TOUCHES_WARM_AND_SLOT,
            [touches_warm(), sload(5), STOP.to_vec()].concat(),
        ),
        (
            READS_COINBASE,
            [COINBASE_BALANCE.to_vec(), STOP.to_vec()].concat(),
        ),
        (CALLS_COINBASE, [call(COINBASE), STOP.to_vec()].concat()),
        // COINBASE POP STOP
        (NAMES_COINBASE, vec![0x41, 0x50, 0x00]),
        (
            DELEGATES_TO_COINBASE,
            [&[0xef, 0x01, 0x00][..], COINBASE.as_bytes()].concat(),
        ),
        (
            READS_ONE_BALANCE,
            [balance_of(BALANCE_TARGET), STOP.to_vec()].concat(),
        ),
        (BRANCHES_ON_GAS, branches_on_gas()),
        (NEVER_SETTLES, never_settles()),
        (STOPS, STOP.to_vec()),
        // PUSH1 0, PUSH1 3, SSTORE, STOP
        (CLEARS_SLOT, vec![0x60, 0, 0x60, 3, 0x55, 0x00]),
        (
            STARVES_CALL,
            [
                &[0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x73][..],
                READS_SLOT.as_bytes(),
                &[0x60, STARVED_CALL_GAS, 0xf1, 0x50, 0x00],
            ]
            .concat(),
        ),
        (READS_SLOT, [sload(6), STOP.to_vec()].concat()),
        (
            EXPANDS_THEN_READS_SLOT,
            [EXPAND_MEMORY.to_vec(), sload(6), STOP.to_vec()].concat(),
        ),
        (
            EXPANDS_THEN_CALLS,
            [EXPAND_MEMORY.to_vec(), call(CALL_TARGET), STOP.to_vec()].concat(),
        ),
        (
            STATIC_CALLS_DESTRUCTS,
            [static_call(DESTRUCTS), STOP.to_vec()].concat(),
        ),
        (
            DESTRUCTS,
            [&[0x73][..], CALL_TARGET.as_bytes(), &[0xff]].concat(),
        ),
        (
            COPIES_TOO_MUCH_CODE,
            [
                // PUSH1 0, NOT, PUSH1 0, PUSH1 0, PUSH20 CALL_TARGET, EXTCODECOPY
                &[0x60, 0, 0x19, 0x60, 0, 0x60, 0, 0x73][..],
                CALL_TARGET.as_bytes(),
                &[0x3c],
            ]
            .concat(),
        ),
        (RETURNS_ONE, RETURN_ONE.to_vec()),
        // Every address is a fee token, at a ratio of 1. Only the L2 calls these two.
        (FEE_TOKEN_REGISTRY_ADDRESS, RETURN_ONE.to_vec()),
        (FEE_TOKEN_RATIO_ADDRESS, RETURN_ONE.to_vec()),
        (
            REACHES_PRECOMPILES,
            [
                static_call(IDENTITY_MOVED_TO),
                static_call(precompile(4)),
                balance_of(precompile(2)),
                static_call(precompile(3)),
                balance_of(precompile(5)),
                STOP.to_vec(),
            ]
            .concat(),
        ),
    ];
    for (address, code) in contracts {
        genesis.alloc.insert(
            address,
            GenesisAccount {
                code: Bytes::from(code),
                storage: Default::default(),
                balance: U256::zero(),
                nonce: 0,
            },
        );
    }
    genesis
        .alloc
        .get_mut(&CLEARS_SLOT)
        .expect("just inserted")
        .storage
        .insert(U256::from(3), U256::one());
    let mut store =
        Store::new("create-access-list", EngineType::InMemory).expect("in-memory store builds");
    store
        .add_initial_state(genesis)
        .await
        .expect("genesis loads");
    store
}

/// The JSON-RPC response to `method` with `params` in `context`.
async fn rpc_response_in(context: &RpcApiContext, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1});
    call_http(context, body.to_string()).await
}

/// The JSON-RPC response to `method` with `params` on `store`.
async fn rpc_response(store: Store, method: &str, params: Value) -> Value {
    let context = default_context_with_storage(store).await;
    rpc_response_in(&context, method, params).await
}

/// `eth_createAccessList`'s result for `transaction` on `store`, with `state_overrides` as
/// its third parameter when given.
async fn create_access_list_on(
    store: Store,
    transaction: Value,
    state_overrides: Option<Value>,
) -> Value {
    let mut params = vec![transaction, json!("latest")];
    params.extend(state_overrides);
    let response = rpc_response(store, "eth_createAccessList", json!(params)).await;
    response
        .get("result")
        .unwrap_or_else(|| panic!("eth_createAccessList should answer, got {response}"))
        .clone()
}

/// A call from `from` to `to`.
fn call_from(from: Address, to: Address) -> Value {
    json!({"from": format!("{from:#x}"), "to": format!("{to:#x}")})
}

/// `eth_createAccessList`'s result for a call from `SENDER` to `to`.
async fn create_access_list(to: Address) -> Value {
    create_access_list_on(
        store_with_contracts(TEST_GENESIS).await,
        call_from(SENDER, to),
        None,
    )
    .await
}

fn entry(address: Address, slots: &[u8]) -> Value {
    let keys: Vec<String> = slots
        .iter()
        .map(|&slot| format!("{:#x}", H256::from_low_u64_be(slot.into())))
        .collect();
    json!({"address": format!("{address:#x}"), "storageKeys": keys})
}

/// An account reached by `BALANCE`, `EXTCODESIZE`, `STATICCALL` or `CALL` SHALL be listed
/// with no storage keys, though it has no storage the call touched.
#[tokio::test]
async fn create_access_list_lists_storage_less_accounts_the_call_reached() {
    let result = create_access_list(PROBE).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(
        result["accessList"],
        json!([
            entry(BALANCE_TARGET, &[]),
            entry(CODE_SIZE_TARGET, &[]),
            entry(STATIC_CALL_TARGET, &[]),
            entry(CALL_TARGET, &[]),
        ])
    );
}

/// A sub-call that reverts SHALL still have its accesses listed: the account and the slot
/// it read, while the outer call succeeds.
#[tokio::test]
async fn create_access_list_keeps_the_accesses_of_a_reverted_sub_call() {
    let result = create_access_list(CALLS_REVERTER).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(result["accessList"], json!([entry(REVERTER, &[7])]));
}

/// A transaction that reverts SHALL report its error with the accesses it made, the slot of
/// the recipient it read included.
#[tokio::test]
async fn create_access_list_keeps_the_accesses_of_a_failed_transaction() {
    let result = create_access_list(REVERTS).await;
    assert!(result.get("error").is_some(), "{result}");
    assert_eq!(result["accessList"], json!([entry(REVERTS, &[9])]));
}

/// The coinbase SHALL be listed when the call accesses it, by `BALANCE`, by `CALL` or as
/// what the recipient delegates to, and SHALL NOT be when the call only names it or never
/// does. It is warm from the start (EIP-3651), but only the sender, the recipient and the
/// precompiles are left out (execution-apis, `eth_createAccessList`), and the gas reported is
/// that of the call with the entry.
#[tokio::test]
async fn create_access_list_lists_the_coinbase_only_when_the_call_accesses_it() {
    let amsterdam = include_str!("../../../fixtures/genesis/l1-bal.json");
    for (genesis, sender) in [(TEST_GENESIS, SENDER), (amsterdam, AMSTERDAM_SENDER)] {
        for (to, expected) in [
            (READS_COINBASE, json!([entry(COINBASE, &[])])),
            (CALLS_COINBASE, json!([entry(COINBASE, &[])])),
            (DELEGATES_TO_COINBASE, json!([entry(COINBASE, &[])])),
            (NAMES_COINBASE, json!([])),
            (READS_ONE_BALANCE, json!([entry(BALANCE_TARGET, &[])])),
        ] {
            let result = create_access_list_on(
                store_with_contracts(genesis).await,
                call_from(sender, to),
                None,
            )
            .await;
            assert!(result.get("error").is_none(), "{to:#x}: {result}");
            assert_eq!(result["accessList"], expected, "{to:#x}");
        }
    }

    // On Osaka: 21000 intrinsic, 2400 for the listed account, `COINBASE` (2), a warm
    // `BALANCE` (100) and `POP` (2).
    let result = create_access_list(READS_COINBASE).await;
    assert_eq!(result["gasUsed"], json!(format!("{:#x}", 23_504)));
}

/// The sender, the recipient and a precompile are not listed without a storage key; the
/// recipient is listed for the slot it read.
#[tokio::test]
async fn create_access_list_leaves_out_the_sender_the_recipient_and_precompiles() {
    let result = create_access_list(TOUCHES_WARM).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(result["accessList"], json!([]));

    let result = create_access_list(TOUCHES_WARM_AND_SLOT).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(
        result["accessList"],
        json!([entry(TOUCHES_WARM_AND_SLOT, &[5])])
    );
}

/// The gas reported SHALL be that of the call run again with the list: on Osaka, 21000
/// intrinsic, 2400 for the listed account, `PUSH20` (3), a warm `BALANCE` (100) and `POP`
/// (2), 23505, below the 23605 the call uses without it (the cold `BALANCE` costs 2600).
#[tokio::test]
async fn create_access_list_reports_the_gas_of_the_call_with_the_list() {
    let result = create_access_list(READS_ONE_BALANCE).await;
    assert_eq!(result["accessList"], json!([entry(BALANCE_TARGET, &[])]));
    assert_eq!(result["gasUsed"], json!(format!("{:#x}", 23_505)));

    let context = default_context_with_storage(store_with_contracts(TEST_GENESIS).await).await;
    let body = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_estimateGas","params":[{{"from":"{SENDER:#x}","to":"{READS_ONE_BALANCE:#x}"}},"latest"],"id":1}}"#
    );
    let response = call_http(&context, body).await;
    assert_eq!(
        response["result"],
        json!(format!("{:#x}", 23_605)),
        "{response}"
    );
}

/// A call that branches on the gas left can access more with the list than without it. The list
/// SHALL hold the accesses of every run, the one that reports the gas included: here the run
/// without a list does not reach `CALL_TARGET`, and the run with `BALANCE_TARGET` listed does.
#[tokio::test]
async fn create_access_list_runs_again_until_the_list_settles() {
    let mut call = call_from(SENDER, BRANCHES_ON_GAS);
    call["gas"] = json!(format!("{CALL_GAS:#x}"));
    let settled =
        create_access_list_on(store_with_contracts(TEST_GENESIS).await, call.clone(), None).await;
    assert!(settled.get("error").is_none(), "{settled}");
    assert_eq!(
        settled["accessList"],
        json!([entry(BALANCE_TARGET, &[]), entry(CALL_TARGET, &[])])
    );
    // 21000 intrinsic, 2400 for each listed account, `PUSH20` (3), a warm `BALANCE` (100), `POP`
    // (2), `PUSH3` (3), `GAS` (2), `GT` (3), `PUSH1` (3) and `JUMPI` (10).
    assert_eq!(settled["gasUsed"], json!(format!("{:#x}", 25_926)));

    // The call with its own list gives the same answer.
    call["accessList"] = settled["accessList"].clone();
    let again = create_access_list_on(store_with_contracts(TEST_GENESIS).await, call, None).await;
    assert_eq!(again, settled);
}

/// A call that accesses a new account on every run SHALL get an error after a bounded number of
/// runs, not a list that does not match its gas.
#[tokio::test]
async fn create_access_list_that_never_settles_is_an_error() {
    let context = default_context_with_storage(store_with_contracts(TEST_GENESIS).await).await;
    let mut call = call_from(SENDER, NEVER_SETTLES);
    call["gas"] = json!(format!("{CALL_GAS:#x}"));
    let body = json!({
        "jsonrpc": "2.0", "method": "eth_createAccessList", "params": [call, "latest"], "id": 1
    });
    let response = call_http(&context, body.to_string()).await;
    assert!(response.get("result").is_none(), "{response}");
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("did not settle"), "{response}");
}

/// A call that accesses no account has an empty list: the coinbase is not listed though it is
/// paid the fee, and neither are the sender, the recipient and a precompile that the request
/// lists without a storage key.
#[tokio::test]
async fn create_access_list_leaves_out_warm_accounts_the_request_lists() {
    let supplied = [
        json!([]),
        json!([
            entry(SENDER, &[]),
            entry(STOPS, &[]),
            entry(precompile(4), &[])
        ]),
    ];
    for supplied in supplied {
        let mut call = call_from(SENDER, STOPS);
        call["accessList"] = supplied.clone();
        let result =
            create_access_list_on(store_with_contracts(TEST_GENESIS).await, call, None).await;
        assert!(result.get("error").is_none(), "{supplied}: {result}");
        assert_eq!(result["accessList"], json!([]), "{supplied}");
        // The gas is that of the call with the list it answers.
        assert_eq!(result["gasUsed"], json!("0x5208"), "{supplied}");
    }
}

/// A state override takes its address out of the precompiles, so an entry that the request lists
/// for it is kept, as for any other account.
#[tokio::test]
async fn create_access_list_keeps_a_listed_precompile_that_is_overridden() {
    let mut call = call_from(SENDER, STOPS);
    call["accessList"] = json!([entry(precompile(4), &[])]);
    let overrides = json!({format!("{:#x}", precompile(4)): {"balance": "0x1"}});
    let result = create_access_list_on(
        store_with_contracts(TEST_GENESIS).await,
        call,
        Some(overrides),
    )
    .await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(result["accessList"], json!([entry(precompile(4), &[])]));
}

/// A state override that moves the identity precompile (`0x04`) to `IDENTITY_MOVED_TO` and
/// sets the balance of `0x02`.
fn moved_identity_overrides() -> Value {
    json!({
        format!("{:#x}", precompile(4)): {"movePrecompileToAddress": format!("{IDENTITY_MOVED_TO:#x}")},
        format!("{:#x}", precompile(2)): {"balance": "0x1"},
    })
}

/// The precompiles SHALL be those the call runs with. Moved, the identity precompile runs at
/// `IDENTITY_MOVED_TO`, left out without a storage key and kept with one; `0x04`, which it
/// left, and `0x02`, whose balance is overridden, are ordinary accounts the call reached, so
/// they are listed, while `0x03` and `0x05` stay precompiles. Without the override,
/// `IDENTITY_MOVED_TO` is an ordinary account and the only one listed.
#[tokio::test]
async fn create_access_list_uses_the_precompiles_a_state_override_leaves() {
    let store = || store_with_contracts(TEST_GENESIS);
    let result = create_access_list_on(
        store().await,
        call_from(SENDER, REACHES_PRECOMPILES),
        Some(moved_identity_overrides()),
    )
    .await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(
        result["accessList"],
        json!([entry(precompile(2), &[]), entry(precompile(4), &[])])
    );

    let mut with_key = call_from(SENDER, REACHES_PRECOMPILES);
    with_key["accessList"] = json!([entry(IDENTITY_MOVED_TO, &[1])]);
    let result =
        create_access_list_on(store().await, with_key, Some(moved_identity_overrides())).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(
        result["accessList"],
        json!([
            entry(precompile(2), &[]),
            entry(precompile(4), &[]),
            entry(IDENTITY_MOVED_TO, &[1]),
        ])
    );

    let result =
        create_access_list_on(store().await, call_from(SENDER, REACHES_PRECOMPILES), None).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(result["accessList"], json!([entry(IDENTITY_MOVED_TO, &[])]));
}

/// On Amsterdam too, a storage-less account the call reached SHALL be listed, and so SHALL
/// the accesses of a reverted sub-call.
#[tokio::test]
async fn create_access_list_lists_account_only_and_reverted_accesses_on_amsterdam() {
    let genesis = include_str!("../../../fixtures/genesis/l1-bal.json");
    for (to, expected) in [
        (
            PROBE,
            json!([
                entry(BALANCE_TARGET, &[]),
                entry(CODE_SIZE_TARGET, &[]),
                entry(STATIC_CALL_TARGET, &[]),
                entry(CALL_TARGET, &[]),
            ]),
        ),
        (CALLS_REVERTER, json!([entry(REVERTER, &[7])])),
    ] {
        let result = create_access_list_on(
            store_with_contracts(genesis).await,
            call_from(AMSTERDAM_SENDER, to),
            None,
        )
        .await;
        assert!(result.get("error").is_none(), "{result}");
        assert_eq!(result["accessList"], expected, "{to:#x}");
    }
}

/// A cold access that runs out of gas SHALL be listed: it is what the call names, and with the
/// entry the next run has the gas for it. Here a sub-call has enough for a warm slot and not
/// for a cold one, so it fails without the list and succeeds with it.
#[tokio::test]
async fn create_access_list_lists_a_cold_slot_a_sub_call_had_no_gas_for() {
    let result = create_access_list(STARVES_CALL).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(result["accessList"], json!([entry(READS_SLOT, &[6])]));
    // 21000 intrinsic, 2400 for the account and 1900 for its slot, seven pushes (3 each), a
    // warm `CALL` (100), the 105 gas of the call that succeeds, and `POP` (2). A failed one
    // would take all of its 200.
    assert_eq!(result["gasUsed"], json!(format!("{:#x}", 25_528)));
}

/// A transaction that runs out of gas on a cold `SLOAD` or `CALL` SHALL report its error with
/// the slot or the account it was about to access.
#[tokio::test]
async fn create_access_list_lists_the_cold_access_a_transaction_had_no_gas_for() {
    for (to, expected) in [
        (
            EXPANDS_THEN_READS_SLOT,
            entry(EXPANDS_THEN_READS_SLOT, &[6]),
        ),
        (EXPANDS_THEN_CALLS, entry(CALL_TARGET, &[])),
    ] {
        // Enough to reach the opcode, and not for a cold access: 2100 for the slot, 2600 for
        // the account.
        let gas = 21_000 + EXPANSION_GAS + 1_000;
        let mut call = call_from(SENDER, to);
        call["gas"] = json!(format!("{gas:#x}"));
        let result =
            create_access_list_on(store_with_contracts(TEST_GENESIS).await, call, None).await;
        assert!(result.get("error").is_some(), "{to:#x}: {result}");
        assert_eq!(result["accessList"], json!([expected]), "{to:#x}");
        assert_eq!(result["gasUsed"], json!(format!("{gas:#x}")), "{to:#x}");
    }
}

/// The account of an opcode that fails before it gets to the access SHALL be listed too:
/// `SELFDESTRUCT` in a static call, and `EXTCODECOPY` of a size no memory can hold.
#[tokio::test]
async fn create_access_list_lists_the_account_of_an_opcode_that_fails_before_its_access() {
    let result = create_access_list(STATIC_CALLS_DESTRUCTS).await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(
        result["accessList"],
        json!([entry(CALL_TARGET, &[]), entry(DESTRUCTS, &[])])
    );

    let result = create_access_list(COPIES_TOO_MUCH_CODE).await;
    assert!(result.get("error").is_some(), "{result}");
    assert_eq!(result["accessList"], json!([entry(CALL_TARGET, &[])]));
}

/// An entry the answer leaves out SHALL NOT cost the call its intrinsic gas: a transfer with
/// 21000 gas, just enough without a list, passes though the request lists the sender, the
/// recipient and a precompile. An entry the answer keeps still has to be paid for.
#[tokio::test]
async fn create_access_list_drops_keyless_warm_entries_before_the_first_run() {
    let transfer = |access_list: Value| {
        let mut call = call_from(SENDER, BALANCE_TARGET);
        call["value"] = json!("0x1");
        call["gas"] = json!("0x5208");
        call["accessList"] = access_list;
        call
    };
    for access_list in [
        json!([entry(SENDER, &[])]),
        json!([
            entry(precompile(4), &[]),
            entry(BALANCE_TARGET, &[]),
            entry(SENDER, &[]),
        ]),
    ] {
        let result = create_access_list_on(
            store_with_contracts(TEST_GENESIS).await,
            transfer(access_list.clone()),
            None,
        )
        .await;
        assert!(result.get("error").is_none(), "{access_list}: {result}");
        assert_eq!(result["accessList"], json!([]), "{access_list}");
        assert_eq!(result["gasUsed"], json!("0x5208"), "{access_list}");
    }

    for access_list in [
        json!([entry(CALL_TARGET, &[])]),
        json!([entry(SENDER, &[1])]),
    ] {
        let response = rpc_response(
            store_with_contracts(TEST_GENESIS).await,
            "eth_createAccessList",
            json!([transfer(access_list.clone()), "latest"]),
        )
        .await;
        assert!(response.get("error").is_some(), "{access_list}: {response}");
    }
}

/// Fees of any size SHALL be answered, not overflow: the price is the fee cap when it is below
/// the sum of the priority fee and the base fee, which need not fit the 64 bits of each.
#[tokio::test]
async fn create_access_list_answers_the_largest_fees() {
    let mut call = call_from(SENDER, READS_ONE_BALANCE);
    call["maxFeePerGas"] = json!(format!("{:#x}", u64::MAX));
    call["maxPriorityFeePerGas"] = json!(format!("{:#x}", u64::MAX));
    let overrides = json!({
        format!("{SENDER:#x}"): {"balance": format!("{:#x}", u128::MAX)},
    });
    let result = create_access_list_on(
        store_with_contracts(TEST_GENESIS).await,
        call,
        Some(overrides),
    )
    .await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(result["accessList"], json!([entry(BALANCE_TARGET, &[])]));
}

/// The response to a request for `method`, one that simulates a call, to simulate `call`.
async fn simulate(context: &RpcApiContext, method: &str, call: &Value) -> Value {
    let params = match method {
        "eth_simulateV1" => json!([{"blockStateCalls": [{"calls": [call]}]}, "latest"]),
        _ => json!([call, "latest"]),
    };
    rpc_response_in(context, method, params).await
}

/// Every method that simulates a call.
const SIMULATION_METHODS: [&str; 5] = [
    "eth_createAccessList",
    "eth_call",
    "eth_estimateGas",
    "debug_traceCall",
    "eth_simulateV1",
];

/// Asserts that every method answers `call`, and `call` with `blobVersionedHashes: []` the same.
async fn assert_an_empty_blob_hash_list_changes_nothing(context: &RpcApiContext, call: &Value) {
    let mut with_empty_list = call.clone();
    with_empty_list["blobVersionedHashes"] = json!([]);
    for method in SIMULATION_METHODS {
        let want = simulate(context, method, call).await;
        assert!(want.get("result").is_some(), "{method}: {want}");
        let response = simulate(context, method, &with_empty_list).await;
        assert_eq!(response, want, "{method}");
    }
}

/// Asserts that every method rejects `call` with `want` once it has `blobVersionedHashes: []`
/// and a field that makes it a blob transaction.
async fn assert_a_blob_call_without_hashes_is_rejected(
    context: &RpcApiContext,
    call: &Value,
    want: TxValidationError,
) {
    for (field, value) in [
        ("maxFeePerBlobGas", json!("0x1")),
        ("maxFeePerBlobGas", json!("0x0")),
        ("blobs", json!(["0x00"])),
    ] {
        let mut blob_call = call.clone();
        blob_call["blobVersionedHashes"] = json!([]);
        blob_call[field] = value;
        for method in SIMULATION_METHODS {
            let response = simulate(context, method, &blob_call).await;
            assert!(response.get("result").is_none(), "{method}: {response}");
            let message = response["error"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains(&want.to_string()),
                "{method} with {field}: expected {want:?}, got {response}"
            );
        }
    }
}

/// `TEST_GENESIS` at Shanghai, the last fork without blob transactions.
fn shanghai_genesis() -> String {
    let mut genesis: Value = serde_json::from_str(TEST_GENESIS).expect("test genesis is valid");
    let config = genesis["config"]
        .as_object_mut()
        .expect("the genesis has a chain config");
    for fork in ["cancunTime", "pragueTime", "osakaTime"] {
        config.remove(fork).expect("the test genesis has the fork");
    }
    genesis.to_string()
}

/// `blobVersionedHashes: []` SHALL be accepted in a call without other blob fields, as clients
/// send it with every call, and rejected in a call with a blob fee cap or a blob.
#[tokio::test]
async fn an_empty_blob_hash_list_is_rejected_only_in_a_blob_call() {
    let call = call_from(SENDER, READS_ONE_BALANCE);
    for (genesis, want) in [
        (shanghai_genesis(), TxValidationError::Type3TxPreFork),
        (TEST_GENESIS.to_owned(), TxValidationError::Type3TxZeroBlobs),
    ] {
        let store = store_with_contracts(&genesis).await;
        let context = default_context_with_storage(store).await;
        assert_an_empty_blob_hash_list_changes_nothing(&context, &call).await;
        assert_a_blob_call_without_hashes_is_rejected(&context, &call, want).await;
    }
}

/// The same SHALL hold in a call with a valid `authorizationList`, though the transaction built
/// for one has no blob fields.
#[tokio::test]
async fn an_empty_blob_hash_list_is_rejected_only_in_a_blob_call_beside_an_authorization_list() {
    let store = store_with_contracts(TEST_GENESIS).await;
    let chain_id = store.get_chain_config().chain_id;
    let authority = LocalSigner::new(SecretKey::from_slice(&[0x77; 32]).unwrap());
    // EIP-7702: the signature of `0x05 || rlp([chain_id, address, nonce])`.
    let mut message = vec![0x05];
    (chain_id, RETURNS_ONE, 0u64).encode(&mut message);
    let signature = authority.sign(Bytes::from(message));
    let mut call = call_from(SENDER, authority.address);
    call["authorizationList"] = json!([{
        "chainId": format!("{chain_id:#x}"),
        "address": format!("{RETURNS_ONE:#x}"),
        "nonce": "0x0",
        "yParity": format!("{:#x}", signature[64]),
        "r": format!("{:#x}", U256::from_big_endian(&signature[..32])),
        "s": format!("{:#x}", U256::from_big_endian(&signature[32..64])),
    }]);
    let context = default_context_with_storage(store).await;

    // The authority runs the code it delegates to, so its authorization is valid.
    let response = simulate(&context, "eth_simulateV1", &call).await;
    assert_eq!(
        response["result"][0]["calls"][0]["returnData"],
        json!(format!("{:#x}", H256::from_low_u64_be(1))),
        "{response}"
    );

    assert_an_empty_blob_hash_list_changes_nothing(&context, &call).await;
    let want = TxValidationError::Type3TxZeroBlobs;
    assert_a_blob_call_without_hashes_is_rejected(&context, &call, want).await;

    let store = store_with_contracts(&shanghai_genesis()).await;
    let context = default_context_with_storage(store).await;
    let want = TxValidationError::Type3TxPreFork;
    assert_a_blob_call_without_hashes_is_rejected(&context, &call, want).await;
}

/// The same SHALL hold on the L2 in a call that pays with a fee token, though the L2 does not
/// validate the blobs of one.
#[tokio::test]
async fn an_empty_blob_hash_list_is_rejected_only_in_a_blob_call_beside_a_fee_token_on_the_l2() {
    let mut call = call_from(SENDER, READS_ONE_BALANCE);
    call["feeToken"] = json!(format!("{STOPS:#x}"));
    for (genesis, want) in [
        (shanghai_genesis(), TxValidationError::Type3TxPreFork),
        (TEST_GENESIS.to_owned(), TxValidationError::Type3TxZeroBlobs),
    ] {
        let store = store_with_contracts(&genesis).await;
        let mut context = default_context_with_storage(store.clone()).await;
        context.blockchain = Arc::new(Blockchain::new(
            store,
            BlockchainOptions {
                r#type: BlockchainType::L2(L2Config::default()),
                mempool_prewarm_enabled: false,
                ..Default::default()
            },
        ));
        assert_an_empty_blob_hash_list_changes_nothing(&context, &call).await;
        assert_a_blob_call_without_hashes_is_rejected(&context, &call, want).await;
    }
}

/// From Amsterdam on a refund lowers the gas a transaction is charged and not the gas it adds
/// to its block (EIP-7778). The gas reported SHALL be what is charged, which the receipt of the
/// transaction with the list has.
#[tokio::test]
async fn create_access_list_reports_the_receipt_gas_of_a_refunded_call_on_amsterdam() {
    let store = store_with_contracts(include_str!("../../../fixtures/genesis/l1-bal.json")).await;
    // A genesis-funded account: line 1 of fixtures/keys/private_keys_tests.txt.
    let key = "850643a0224065ecce3882673c21f56bcf6eef86274cc21cadff15930b59fc8c";
    let signer: Signer =
        LocalSigner::new(SecretKey::from_slice(&hex::decode(key).unwrap()).unwrap()).into();
    let answer = create_access_list_on(
        store.clone(),
        call_from(signer.address(), CLEARS_SLOT),
        None,
    )
    .await;
    assert!(answer.get("error").is_none(), "{answer}");
    assert_eq!(answer["accessList"], json!([entry(CLEARS_SLOT, &[3])]));

    let access_list: Vec<AccessListEntry> =
        serde_json::from_value(answer["accessList"].clone()).unwrap();
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: store.get_chain_config().chain_id,
        max_fee_per_gas: U256::from(10_000_000_000u64),
        gas_limit: 200_000,
        to: TxKind::Call(CLEARS_SLOT),
        access_list: access_list
            .into_iter()
            .map(|entry| (entry.address, entry.storage_keys))
            .collect(),
        ..Default::default()
    });
    tx.sign_inplace(&signer).await.unwrap();
    let blockchain = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            min_tip_wei: 0,
            ..Default::default()
        },
    );
    blockchain
        .add_transaction_to_pool(tx)
        .await
        .expect("the transaction enters the pool");
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let args = BuildPayloadArgs {
        parent: genesis.hash(),
        timestamp: genesis.timestamp + 12,
        fee_recipient: Address::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: genesis.gas_limit,
    };
    let payload = create_payload(&args, &store, Bytes::new()).unwrap();
    let built = blockchain.build_payload(payload).unwrap();
    let [receipt] = built.receipts.as_slice() else {
        panic!("one transaction expected, got {:?}", built.receipts);
    };
    assert!(receipt.succeeded, "{receipt:?}");
    assert!(
        receipt.cumulative_gas_used < built.payload.header.gas_used,
        "the slot cleared must earn a refund"
    );
    assert_eq!(
        answer["gasUsed"],
        json!(format!("{:#x}", receipt.cumulative_gas_used))
    );
}
