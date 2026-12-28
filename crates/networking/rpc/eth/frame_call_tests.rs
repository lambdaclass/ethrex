//! EIP-8141 frame transactions as call objects: `eth_call`, `eth_createAccessList`,
//! `debug_traceCall`, `eth_simulateV1` and `eth_estimateGas`.
#![allow(clippy::unwrap_used)]

use bytes::Bytes;
use ethrex_blockchain::{
    fork_choice::apply_fork_choice,
    payload::{BuildPayloadArgs, create_payload},
    simulate::{SimBlockOverrides, SimulationBlockSpec, SimulationRequest},
    vm::StoreVmDatabase,
};
use ethrex_common::{
    Address, H256, U256,
    types::{
        BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Frame, FrameTransaction,
        GenericTransaction, Genesis, GenesisAccount, Transaction, bloom_from_logs,
        compute_receipts_root,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};

use crate::{
    DEFAULT_RPC_GAS_CAP,
    response::RpcOutput,
    rpc::{RpcApiContext, dispatch_public_request, map_http_requests},
    test_utils::{TestContext, default_context_with_storage},
    utils::{RpcErr, RpcErrorMetadata, RpcRequest},
};

const HEGOTA_GENESIS: &str = include_str!("../../../../fixtures/genesis/l1-hegota.json");
/// The fork before Hegota at genesis.
const AMSTERDAM_GENESIS: &str = include_str!("../../../../fixtures/genesis/l1-bal.json");

/// An account whose code approves whatever the frame that runs it may.
const SENDER: Address = Address::repeat_byte(0x5e);
/// The contract the second frame calls.
const CONTRACT: Address = Address::repeat_byte(0xc0);
const OTHER: Address = Address::repeat_byte(0x07);

/// `PUSH1 3 PUSH1 0 PUSH1 0 APPROVE`: approves execution and payment.
const APPROVE: &str = "0x600360006000aa";
const STOP: &str = "0x00";
/// `PUSH0 PUSH0 REVERT`
const REVERT: &str = "0x5f5ffd";
/// `PUSH1 5 SLOAD POP STOP`
const READ_SLOT_5: &str = "0x6005545000";

/// `max_gas` of [`frame_call`]: 12_950 of fixed costs, 37_050 and 50_000 of budgets.
const MAX_GAS: u64 = 100_000;

/// `<opcode> PUSH1 <value> EQ PUSH1 10 JUMPI PUSH0 PUSH0 REVERT JUMPDEST STOP`: reverts unless
/// `opcode` gives `value`.
fn expects(opcode: u8, value: u8) -> String {
    format!("0x{opcode:02x}60{value:02x}14600a575f5ffd5b00")
}

/// A call object of a frame transaction: a `VERIFY` frame at the sender, then a `DEFAULT`
/// frame at [`CONTRACT`].
fn frame_call() -> Value {
    json!({
        "type": "0x6",
        "from": SENDER,
        "frames": [
            {
                "mode": "0x1", "flags": "0x3", "target": SENDER,
                "executionGas": "0x90ba", "stateGas": "0x0", "value": "0x0", "data": "0x",
            },
            {
                "mode": "0x0", "flags": "0x0", "target": CONTRACT,
                "executionGas": "0xc350", "stateGas": "0x0", "value": "0x0", "data": "0x",
            },
        ],
    })
}

/// [`frame_call`] with `fields` set.
fn frame_call_with(fields: Value) -> Value {
    let mut call = frame_call();
    for (name, value) in fields.as_object().unwrap() {
        call[name] = value.clone();
    }
    call
}

/// `genesis` with a funded [`SENDER`] that approves and `code` at [`CONTRACT`].
async fn context(genesis: &str, code: &str) -> TestContext {
    let mut genesis: Genesis = serde_json::from_str(genesis).unwrap();
    let account = |code: &str, balance: U256| GenesisAccount {
        code: Bytes::from(hex::decode(code.trim_start_matches("0x")).unwrap()),
        storage: Default::default(),
        balance,
        nonce: 0,
    };
    genesis
        .alloc
        .insert(SENDER, account(APPROVE, U256::exp10(18)));
    genesis.alloc.insert(CONTRACT, account(code, U256::zero()));
    let mut store = Store::new("test-store", EngineType::InMemory).unwrap();
    store.add_initial_state(genesis).await.unwrap();
    default_context_with_storage(store).await
}

/// What `method` answers through both of its handlers, which SHALL be the same.
async fn request(context: &RpcApiContext, method: &str, params: Value) -> Result<Value, RpcErr> {
    let request: RpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    }))
    .unwrap();
    let answer = map_http_requests(&request, context.clone()).await;
    let public = match dispatch_public_request(&request, context.clone()).await {
        Ok(RpcOutput::Raw(raw)) => Ok(serde_json::from_slice(&raw).unwrap()),
        Ok(RpcOutput::Value(value)) => Ok(value),
        Err(error) => Err(error),
    };
    assert_eq!(
        public.as_ref().map_err(|error| error.to_string()),
        answer.as_ref().map_err(|error| error.to_string()),
        "{method}"
    );
    answer
}

async fn eth_call(code: &str, params: Value) -> Result<Value, RpcErr> {
    let context = context(HEGOTA_GENESIS, code).await;
    request(&context, "eth_call", params).await
}

fn assert_refused(result: Result<Value, RpcErr>, reason: &str) {
    let error = result.unwrap_err();
    assert!(!matches!(error, RpcErr::Revert { .. }), "{error:?}");
    assert!(error.to_string().contains(reason), "{error}");
}

/// `eth_call` SHALL run the frames, whether the call object says its type or not: it reverts
/// when the frame at the contract does, and is refused when no frame approves. A frame
/// transaction returns no data.
#[tokio::test]
async fn eth_call_runs_the_frames_of_a_frame_transaction() {
    let mut untyped = frame_call();
    untyped.as_object_mut().unwrap().remove("type");
    for call in [frame_call(), untyped] {
        assert_eq!(eth_call(STOP, json!([call])).await.unwrap(), "0x");
        let error = eth_call(REVERT, json!([call])).await.unwrap_err();
        assert!(matches!(error, RpcErr::Revert { .. }), "{error:?}");
        let refusing = json!({ format!("{SENDER:#x}"): { "code": STOP } });
        assert_refused(
            eth_call(STOP, json!([call, "latest", refusing])).await,
            "VERIFY frame did not call APPROVE",
        );
    }
}

/// A call without `maxFee` SHALL run at no charge and zero base fees, and one with it at the
/// block's, which it must cover and the payer must hold.
#[tokio::test]
async fn a_frame_call_pays_only_the_budget_it_sets() {
    const GASPRICE: u8 = 0x3a;
    const BASEFEE: u8 = 0x48;
    const BLOBBASEFEE: u8 = 0x4a;
    let block = json!({ "baseFeePerGas": "0x7" });
    let sender = format!("{SENDER:#x}");
    // 7 of base fee and a tip of 2.
    let priced = frame_call_with(json!({
        "maxFee": format!("{:#x}", MAX_GAS * 9), "maxPriorityFeePerGas": "0x2",
    }));
    for (call, balance, gas_price, base_fee, blob_base_fee) in [
        (frame_call(), 0, 0, 0, 0),
        (priced.clone(), MAX_GAS * 9, 9, 7, 1),
    ] {
        let state = json!({ sender.clone(): { "balance": format!("{balance:#x}") } });
        for (opcode, value) in [
            (GASPRICE, gas_price),
            (BASEFEE, base_fee),
            (BLOBBASEFEE, blob_base_fee),
        ] {
            let params = json!([call, "latest", state, block]);
            let result = eth_call(&expects(opcode, value), params).await;
            assert_eq!(result.unwrap(), "0x", "{opcode:#x} is not {value}");
        }
    }

    let short = frame_call_with(json!({ "maxFee": format!("{:#x}", MAX_GAS * 7 - 1) }));
    assert_refused(
        eth_call(STOP, json!([short, "latest", {}, block])).await,
        "Insufficient max fee per gas",
    );
    let poor = json!({ sender: { "balance": format!("{:#x}", MAX_GAS * 9 - 1) } });
    assert_refused(
        eth_call(STOP, json!([priced, "latest", poor, block])).await,
        "VERIFY frame did not call APPROVE",
    );
}

/// A call without a nonce SHALL take the sender's in the state it runs on, state overrides
/// included. One with another nonce is another transaction, whose signature hash covers that
/// nonce, and is refused as it would be in a block.
#[tokio::test]
async fn a_frame_call_without_a_nonce_takes_the_senders() {
    let state = json!({ format!("{SENDER:#x}"): { "nonce": "0x5" } });
    let tracer = json!({ "tracer": "callTracer", "stateOverrides": state });
    let context = context(HEGOTA_GENESIS, STOP).await;
    for (method, last) in [
        ("eth_call", &state),
        ("eth_createAccessList", &state),
        ("debug_traceCall", &tracer),
    ] {
        for call in [frame_call(), frame_call_with(json!({ "nonce": "0x5" }))] {
            let result = request(&context, method, json!([call, "latest", last])).await;
            assert!(result.is_ok(), "{method}: {result:?}");
        }
        let stale = frame_call_with(json!({ "nonce": "0x4" }));
        assert_refused(
            request(&context, method, json!([stale, "latest", last])).await,
            "Nonce mismatch",
        );
    }
}

/// The gas a frame transaction may use is what its frames declare, so every method SHALL
/// refuse one that may use more than the node's RPC gas cap, whatever `gas` it names, or more
/// than that `gas`.
#[tokio::test]
async fn frame_calls_are_bounded_by_the_rpc_gas_cap() {
    let mut context = context(HEGOTA_GENESIS, STOP).await;
    let unbounded = frame_call_with(json!({ "gas": "0xffffffffffffffff" }));
    let simulated = |call: &Value| json!([{ "blockStateCalls": [{ "calls": [call] }] }, "latest"]);
    for (method, reason) in [
        ("eth_call", "above the limit of 99999"),
        ("eth_createAccessList", "above the limit of 99999"),
        ("debug_traceCall", "above the limit of 99999"),
        ("eth_simulateV1", "above the 99999 left of the RPC gas cap"),
    ] {
        let params = |call: &Value| match method {
            "eth_simulateV1" => simulated(call),
            _ => json!([call, "latest"]),
        };
        for call in [frame_call(), unbounded.clone()] {
            // No cap, and a cap of exactly what it may use, let it run.
            for cap in [0, MAX_GAS] {
                context.rpc_gas_cap = cap;
                let result = request(&context, method, params(&call)).await;
                assert!(result.is_ok(), "{method} capped at {cap}: {result:?}");
            }
            context.rpc_gas_cap = MAX_GAS - 1;
            assert_refused(request(&context, method, params(&call)).await, reason);
        }
        context.rpc_gas_cap = DEFAULT_RPC_GAS_CAP;
        let short = frame_call_with(json!({ "gas": format!("{:#x}", MAX_GAS - 1) }));
        assert_refused(
            request(&context, method, params(&short)).await,
            "above the limit of 99999",
        );
    }
}

/// A frame transaction on a block before Hegota, and one that is malformed or has a field of
/// another type, SHALL be refused by every method that runs one.
#[tokio::test]
async fn malformed_frame_calls_are_refused() {
    let amsterdam = context(AMSTERDAM_GENESIS, STOP).await;
    let hegota = context(HEGOTA_GENESIS, STOP).await;
    let mut without_frames = frame_call();
    without_frames.as_object_mut().unwrap().remove("frames");
    let mut malformed_claim = frame_call();
    // The claim is cut short after its two length bytes.
    malformed_claim["frames"][0] = json!({
        "mode": "0x3", "flags": "0x0", "target": OTHER,
        "executionGas": "0x1", "stateGas": "0x0", "value": "0x0", "data": "0x2020",
    });
    let mut malformed = vec![
        (without_frames, "Missing field: frames"),
        (frame_call_with(json!({ "frames": [] })), "frames is empty"),
        (malformed_claim, "frame proof claim"),
        (
            frame_call_with(json!({ "maxFee": format!("{:#x}", U256::one() << 128) })),
            "maxFee must be below 2**128",
        ),
        (
            frame_call_with(json!({ "nonceKeys": ["0x1"] })),
            "nonce_keys must be empty",
        ),
    ];
    for (field, value) in [
        ("to", json!(OTHER)),
        ("value", json!("0x1")),
        ("input", json!("0x00")),
        ("gasPrice", json!("0x1")),
        ("maxFeePerGas", json!("0x0")),
        ("maxFeePerBlobGas", json!("0x0")),
        (
            "accessList",
            json!([{ "address": OTHER, "storageKeys": [] }]),
        ),
        ("authorizationList", json!([])),
        ("feeToken", json!(OTHER)),
        ("blobs", json!(["0x00"])),
    ] {
        malformed.push((
            frame_call_with(json!({ field: value })),
            "a frame transaction has no",
        ));
    }
    for method in ["eth_call", "eth_createAccessList", "debug_traceCall"] {
        assert_refused(
            request(&amsterdam, method, json!([frame_call(), "latest"])).await,
            "not supported before the Hegota fork",
        );
        for (call, reason) in &malformed {
            assert_refused(
                request(&hegota, method, json!([call, "latest"])).await,
                reason,
            );
        }
    }
    let simulate = |context: RpcApiContext, call: Value| async move {
        let params = json!([{ "blockStateCalls": [{ "calls": [call] }] }, "latest"]);
        let error = request(&context, "eth_simulateV1", params)
            .await
            .unwrap_err();
        let message = error.to_string();
        (RpcErrorMetadata::from(error).code, message)
    };
    let (code, message) = simulate(amsterdam.clone(), frame_call()).await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("not supported before the Hegota fork"));
    for (call, reason) in malformed {
        let (code, message) = simulate(hegota.clone(), call).await;
        assert_eq!(code, -32602, "{message}");
        assert!(message.contains(reason), "{message}");
    }
}

/// `eth_createAccessList` SHALL list the slots the frames touched, with the gas the
/// transaction used, and report the failure of a frame.
#[tokio::test]
async fn create_access_list_lists_what_the_frames_touched() {
    let params = json!([frame_call(), "latest"]);
    let hegota = context(HEGOTA_GENESIS, READ_SLOT_5).await;
    let result = request(&hegota, "eth_createAccessList", params.clone())
        .await
        .unwrap();
    let slot = format!("{:#x}", H256::from_low_u64_be(5));
    assert_eq!(
        result["accessList"],
        json!([{ "address": CONTRACT, "storageKeys": [slot] }])
    );
    assert!(result.get("error").is_none(), "{result}");
    let gas = |value: &Value| {
        u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
    };
    let gas_used = gas(&result["gasUsed"]);
    assert!((12_950..MAX_GAS).contains(&gas_used), "{gas_used}");

    // The call leaves nothing behind for the next.
    let again = request(&hegota, "eth_createAccessList", params.clone()).await;
    assert_eq!(again.unwrap(), result);

    let hegota = context(HEGOTA_GENESIS, REVERT).await;
    let result = request(&hegota, "eth_createAccessList", params)
        .await
        .unwrap();
    assert_eq!(result["error"], "Transaction Reverted");
}

/// `debug_traceCall` SHALL trace the calls, the accounts and the opcodes of the frames.
#[tokio::test]
async fn trace_call_traces_the_frames() {
    // `CALL(gas, OTHER, 0, 0, 0, 0, 0)`, then a read of slot 5.
    let code = format!("0x5f5f5f5f5f73{}5af1506005545000", hex::encode(OTHER));
    let context = context(HEGOTA_GENESIS, &code).await;
    let trace = |config: Value| {
        let context = context.clone();
        async move {
            let params = json!([frame_call(), "latest", config]);
            request(&context, "debug_traceCall", params).await.unwrap()
        }
    };
    let calls = trace(json!({ "tracer": "callTracer" })).await;
    assert_eq!(calls["from"], json!(SENDER));
    assert_eq!(calls["gas"], format!("{MAX_GAS:#x}"));
    let inner = calls["calls"].as_array().unwrap();
    assert!(
        inner.iter().any(|call| call["to"] == json!(OTHER)),
        "{calls}"
    );
    let accounts = trace(json!({ "tracer": "prestateTracer" })).await;
    for address in [SENDER, CONTRACT] {
        assert!(
            accounts.get(format!("{address:#x}")).is_some(),
            "{accounts}"
        );
    }
    let opcodes = trace(json!({ "tracer": "opcodeTracer" })).await;
    let opcodes: Vec<&str> = opcodes["structLogs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["op"].as_str().unwrap())
        .collect();
    assert!(opcodes.contains(&"SLOAD"), "{opcodes:?}");
}

/// A frame call traced on the state inside a block SHALL take the sender's nonce there, not
/// the one after the block.
#[tokio::test]
async fn a_frame_call_traced_inside_a_block_takes_the_nonce_there() {
    let context = context(HEGOTA_GENESIS, STOP).await;
    let store = &context.storage;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let Transaction::FrameTransaction(tx) = frame_transaction(store.get_chain_config().chain_id)
    else {
        unreachable!()
    };
    context
        .blockchain
        .add_transaction_to_pool(Transaction::FrameTransaction(tx))
        .await
        .unwrap();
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
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    let block = context.blockchain.build_payload(payload).unwrap().payload;
    assert_eq!(block.body.transactions.len(), 1);
    let hash = block.hash();
    context.blockchain.add_block(block).unwrap();
    apply_fork_choice(store, hash, hash, hash, None)
        .await
        .unwrap();
    let nonce = store.get_account_info_by_hash(hash, SENDER).unwrap();
    assert_eq!(nonce.unwrap().nonce, 1);

    let config = |tx_index: Option<&str>| match tx_index {
        Some(index) => json!({ "tracer": "callTracer", "txIndex": index }),
        None => json!({ "tracer": "callTracer" }),
    };
    for (tx_index, nonce, other_nonce) in [(Some("0x0"), "0x0", "0x1"), (None, "0x1", "0x0")] {
        let trace = |call: Value| {
            let params = json!([call, "0x1", config(tx_index)]);
            request(&context, "debug_traceCall", params)
        };
        let filled_in = trace(frame_call()).await.unwrap();
        let named = trace(frame_call_with(json!({ "nonce": nonce }))).await;
        assert_eq!(filled_in, named.unwrap());
        assert_refused(
            trace(frame_call_with(json!({ "nonce": other_nonce }))).await,
            "Nonce mismatch",
        );
    }
}

/// `eth_estimateGas` SHALL refuse a frame transaction before anything runs: neither the cost
/// of a plain transfer nor a search over one gas limit answers for its frames.
#[tokio::test]
async fn estimate_gas_refuses_a_frame_transaction() {
    let context = context(HEGOTA_GENESIS, STOP).await;
    // The last is what a plain transfer looks like but for its type.
    for call in [
        frame_call(),
        json!({ "from": SENDER, "frames": [] }),
        json!({ "from": SENDER, "to": OTHER, "maxFee": "0x1" }),
        json!({ "type": "0x6", "from": SENDER, "to": OTHER }),
    ] {
        let error = request(&context, "eth_estimateGas", json!([call]))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RpcErr::BadParams(reason)
                if reason == "eth_estimateGas does not support frame transactions"),
            "{error:?}"
        );
    }
    let transfer = json!([{ "type": "0x2", "from": SENDER, "to": OTHER }]);
    let gas = request(&context, "eth_estimateGas", transfer).await;
    assert_eq!(gas.unwrap(), "0x5208");
}

/// A block of `eth_simulateV1` SHALL hold a frame transaction as the block getters answer it:
/// without a recipient, with its `max_gas` as `gas` and with what it pays per gas there. A
/// transaction with a fee cap is priced there too.
#[tokio::test]
async fn simulate_v1_answers_frame_transactions_as_the_block_getters() {
    const BLOBBASEFEE: u8 = 0x4a;
    let context = context(HEGOTA_GENESIS, &expects(BLOBBASEFEE, 1)).await;
    let blob_gas = u64::from(ethrex_common::constants::GAS_PER_BLOB);
    let calls = json!([
        frame_call_with(json!({
            "maxFee": format!("{:#x}", MAX_GAS * 9), "maxPriorityFeePerGas": "0x2",
        })),
        // Its budget pays the blob base fee of 1 as well, which leaves a tip of 1.
        frame_call_with(json!({
            "maxFee": format!("{:#x}", MAX_GAS * 8 + blob_gas), "maxPriorityFeePerGas": "0x2",
            "blobVersionedHashes": [H256::repeat_byte(0x01)],
        })),
        // It sets no budget: it runs, at no charge, but at a blob base fee of 0.
        frame_call(),
        { "from": OTHER, "to": OTHER, "maxFeePerGas": "0x64", "maxPriorityFeePerGas": "0x3" },
    ]);
    let params = |validation: bool, calls: Value| {
        json!([{
            "blockStateCalls": [{
                "blockOverrides": { "baseFeePerGas": "0x7", "blobBaseFee": "0x1" },
                "stateOverrides": { format!("{OTHER:#x}"): { "balance": "0xde0b6b3a7640000" } },
                "calls": calls,
            }],
            "returnFullTransactions": true,
            "validation": validation,
        }, "latest"])
    };
    let result = request(&context, "eth_simulateV1", params(false, calls.clone()))
        .await
        .unwrap();
    let block = &result[0];
    for (index, (tx_type, status, gas_price)) in [
        ("0x6", "0x1", "0x9"),
        ("0x6", "0x1", "0x8"),
        ("0x6", "0x0", "0x0"),
        ("0x2", "0x1", "0xa"),
    ]
    .into_iter()
    .enumerate()
    {
        let tx = &block["transactions"][index];
        assert_eq!(tx["type"], tx_type, "{index}: {tx}");
        assert_eq!(tx["gasPrice"], gas_price, "{index}: {tx}");
        assert_eq!(block["calls"][index]["status"], status, "{index}: {block}");
        if tx_type == "0x6" {
            assert_eq!(tx.get("to"), Some(&Value::Null));
            assert_eq!(tx["gas"], format!("{MAX_GAS:#x}"));
            assert_eq!(tx["from"], json!(SENDER));
            // Filled in from the simulated state, which the ones before it changed.
            assert_eq!(tx["nonce"], format!("{index:#x}"));
            assert_eq!(tx["frames"].as_array().unwrap().len(), 2);
        }
    }
    assert_eq!(block["blobGasUsed"], format!("{blob_gas:#x}"));

    // With `validation`, one that sets no budget cannot pay the base fee.
    let priced = json!([calls[0], calls[1], calls[3]]);
    let result = request(&context, "eth_simulateV1", params(true, priced)).await;
    assert_eq!(result.unwrap()[0]["transactions"][0]["gasPrice"], "0x9");
    let error = request(&context, "eth_simulateV1", params(true, json!([calls[2]])))
        .await
        .unwrap_err();
    assert_eq!(RpcErrorMetadata::from(error).code, -38012);

    // The block's gas limit bounds what the frames may use.
    let small_block = json!([{ "blockStateCalls": [{
        "blockOverrides": { "gasLimit": format!("{:#x}", MAX_GAS - 1) },
        "calls": [frame_call()],
    }] }, "latest"]);
    let error = request(&context, "eth_simulateV1", small_block)
        .await
        .unwrap_err();
    assert_eq!(RpcErrorMetadata::from(error).code, -38015);
}

/// A priced frame transaction whose frames log and send value, log, and revert.
fn frame_transaction(chain_id: u64) -> Transaction {
    let frame = |mode, flags, target, gas_limit, value: u64| Frame {
        mode,
        flags,
        target,
        gas_limit,
        state_gas_limit: 0,
        value: U256::from(value),
        data: Bytes::new(),
    };
    Transaction::FrameTransaction(FrameTransaction {
        chain_id: U256::from(chain_id),
        sender: SENDER,
        frames: vec![
            frame(1, 3, SENDER, 37_050, 0),
            frame(2, 0, CONTRACT, 60_000, 3),
            frame(0, 0, CONTRACT, 60_000, 0),
            // `OTHER` does not exist and this frame has no state gas to create it with.
            frame(2, 0, OTHER, 60_000, 1),
        ],
        max_fee: U256::exp10(17),
        max_priority_fee_per_gas: U256::exp10(9),
        ..Default::default()
    })
}

/// The receipt of a simulated frame transaction SHALL be the one block execution gives it,
/// with its payer and frames, and so SHALL the roots and the bloom of its block: also when a
/// frame fails, whose logs alone are lost, and without the logs that trace transfers.
#[tokio::test]
async fn a_simulated_frame_transaction_has_the_receipt_of_a_block() {
    // `PUSH0 PUSH0 LOG0 STOP`
    let context = context(HEGOTA_GENESIS, "0x5f5fa000").await;
    let base = context.storage.get_block_header(0).unwrap().unwrap();
    let tx = frame_transaction(context.storage.get_chain_config().chain_id);
    for trace_transfers in [false, true] {
        let blocks = context
            .blockchain
            .simulate_v1(SimulationRequest {
                base: base.clone(),
                blocks: vec![SimulationBlockSpec {
                    overrides: SimBlockOverrides {
                        base_fee_per_gas: Some(7),
                        ..Default::default()
                    },
                    calls: vec![GenericTransaction::from(tx.clone())],
                    ..Default::default()
                }],
                validation: true,
                trace_transfers,
                gas_cap: 0,
                cancelled: None,
            })
            .unwrap();
        let [block] = &blocks[..] else {
            panic!("one block: {}", blocks.len())
        };
        assert_eq!(block.block.body.transactions, vec![tx.clone()]);
        let header: &BlockHeader = &block.block.header;

        // The same block's transaction, executed as when importing it.
        let db = StoreVmDatabase::new(context.storage.clone(), base.clone()).unwrap();
        let mut evm = context.blockchain.new_evm(db).unwrap();
        evm.apply_system_calls(header).unwrap();
        let (expected, _) = evm.execute_tx(&tx, header, &mut 0, SENDER).unwrap();
        let frames = expected.frame_receipts.as_ref().unwrap();
        let statuses: Vec<_> = frames.iter().map(|frame| frame.status).collect();
        assert_eq!(statuses, [1, 1, 1, 0]);
        // The transfer (EIP-7708) and the contract's log, then its log alone.
        let logs: Vec<_> = frames.iter().map(|frame| frame.logs.len()).collect();
        assert_eq!(logs, [0, 2, 1, 0]);
        assert_eq!(expected.payer, Some(SENDER));

        assert_eq!(block.receipts, vec![expected.clone()]);
        assert_eq!(
            Ok(header.receipts_root),
            compute_receipts_root(std::slice::from_ref(&expected), &NativeCrypto)
        );
        assert_eq!(
            header.logs_bloom,
            bloom_from_logs(&expected.logs, &NativeCrypto)
        );
        let call = &block.calls[0];
        assert!(!call.success);
        assert!(call.logs.len() >= expected.logs.len());
        assert_eq!(call.logs.len() > expected.logs.len(), trace_transfers);
    }
}
