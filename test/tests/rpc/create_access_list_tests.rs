//! `eth_createAccessList` lists every address and storage slot the call accessed, those a
//! reverted call or a failed transaction accessed included, leaving out the sender, the
//! recipient and the precompiles unless they have a storage key. The coinbase is listed like
//! any other account, though it is warm from the start of the transaction from Shanghai on.
//! The precompiles are those the call runs with: a state override that moves a precompile
//! makes its new address one, and the address it overrides an ordinary account.

use bytes::Bytes;
use ethrex_common::types::{Genesis, GenesisAccount};
use ethrex_common::{Address, H160, H256, U256};
use ethrex_rpc::test_utils::{TEST_GENESIS, call_http, default_context_with_storage, setup_store};
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};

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
    let mut store =
        Store::new("create-access-list", EngineType::InMemory).expect("in-memory store builds");
    store
        .add_initial_state(genesis)
        .await
        .expect("genesis loads");
    store
}

/// `eth_createAccessList`'s result for `transaction` on `store`, with `state_overrides` as
/// its third parameter when given.
async fn create_access_list_on(
    store: Store,
    transaction: Value,
    state_overrides: Option<Value>,
) -> Value {
    let context = default_context_with_storage(store).await;
    let mut params = vec![transaction, json!("latest")];
    params.extend(state_overrides);
    let body =
        json!({"jsonrpc": "2.0", "method": "eth_createAccessList", "params": params, "id": 1});
    let response = call_http(&context, body.to_string()).await;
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
