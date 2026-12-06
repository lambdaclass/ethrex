//! The JSON-RPC and Engine API targets, and the raw-transaction target, driven through the
//! node's own request handling over an in-memory chain instead of a listening server.

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256, U256,
    types::{
        Block, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER,
        LegacyTransaction, P2PTransaction, Transaction, TxKind, TxType,
    },
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::encode::RLPEncode as _;
use ethrex_rpc::{
    RpcApiContext, RpcRequestWrapper,
    test_utils::{
        TestContext, call_authrpc_body, call_http_body, default_context_with_storage, setup_store,
    },
    types::transaction::SendRawTransactionRequest,
};
use secp256k1::SecretKey;
use serde_json::Value;

include!(concat!(env!("OUT_DIR"), "/rpc_methods.rs"));

/// The gas an `eth_call`, `eth_estimateGas` or trace may burn. The node's default (50M)
/// lets one fuzz input run for seconds under the sanitizers; a lower cap keeps the
/// executions short without changing which code runs.
const FUZZ_RPC_GAS_CAP: u64 = 2_000_000;

/// The key of the first prefunded account of the test genesis
/// (`fixtures/keys/private_keys_l1.txt`), which sends the harness chain's transactions.
const FUNDED_KEY: &str = include_str!("../../fixtures/keys/private_keys_l1.txt");

/// Init code that emits one log (`LOG0` over empty memory) and deploys nothing, so the
/// harness chain has logs for `eth_getLogs` and receipts to find.
const LOG_INIT_CODE: &[u8] = &[0x60, 0x00, 0x60, 0x00, 0xa0];

/// The address of `key`.
pub fn address_of(key: &SecretKey) -> Address {
    let public = key
        .public_key(secp256k1::SECP256K1)
        .serialize_uncompressed();
    Address::from_slice(&keccak_hash(&public[1..])[12..])
}

/// Signs `tx` with `key` through the node's own signing payload, for transactions that
/// carry a signature (EIP-155 for legacy ones). A transaction type without one is left as is.
pub fn sign(tx: &mut Transaction, key: &SecretKey, chain_id: u64) {
    if let Transaction::LegacyTransaction(legacy) = tx {
        legacy.v = U256::from(35 + 2 * chain_id);
    }
    let Ok(Some((payload, _))) = tx.signing_payload() else {
        return;
    };
    let message = secp256k1::Message::from_digest(keccak_hash(&payload));
    let (recovery_id, signature) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&message, key)
        .serialize_compact();
    let r = U256::from_big_endian(&signature[..32]);
    let s = U256::from_big_endian(&signature[32..]);
    let parity = u64::from(i32::from(recovery_id) != 0);
    match tx {
        Transaction::LegacyTransaction(t) => {
            (t.r, t.s, t.v) = (r, s, U256::from(35 + 2 * chain_id + parity))
        }
        Transaction::EIP2930Transaction(t) => {
            (t.signature_r, t.signature_s) = (r, s);
            t.signature_y_parity = U256::from(parity);
        }
        Transaction::EIP1559Transaction(t) => {
            (t.signature_r, t.signature_s) = (r, s);
            t.signature_y_parity = U256::from(parity);
        }
        Transaction::EIP4844Transaction(t) => {
            (t.signature_r, t.signature_s) = (r, s);
            t.signature_y_parity = U256::from(parity);
        }
        Transaction::EIP7702Transaction(t) => {
            (t.signature_r, t.signature_s) = (r, s);
            t.signature_y_parity = U256::from(parity);
        }
        Transaction::FeeTokenTransaction(t) => {
            (t.signature_r, t.signature_s) = (r, s);
            t.signature_y_parity = U256::from(parity);
        }
        Transaction::PrivilegedL2Transaction(_) | Transaction::FrameTransaction(_) => {}
    }
}

/// An RPC context over an in-memory store holding the test genesis and a short chain built
/// and executed by the node itself: each block carries a legacy transfer, an EIP-1559
/// transfer and a contract creation that emits a log, from a funded account, so block,
/// transaction, receipt, log, state and trace lookups find real data. Shared by every input
/// of a run: methods that change state (`newPayload`, `forkchoiceUpdated`, `debug_setHead`,
/// filters, the mempool) change it for the inputs after them, as on a live node.
pub struct RpcHarness {
    runtime: tokio::runtime::Runtime,
    context: TestContext,
    /// The funded account that sent the chain's transactions; also the sender the mempool
    /// admission check is run for.
    pub funded: Address,
    pub funded_key: SecretKey,
    pub chain_id: u64,
    /// A valid block on top of the head that the store does not have yet, for
    /// `engine_newPayload` seeds.
    pub next_block: Block,
}

impl Default for RpcHarness {
    fn default() -> Self {
        Self::new()
    }
}

/// Blocks in the harness chain, after genesis.
pub const HARNESS_CHAIN_LEN: u64 = 3;

impl RpcHarness {
    pub fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let key_hex = FUNDED_KEY.lines().next().unwrap_or_default().trim();
        let funded_key = SecretKey::from_slice(
            &hex::decode(key_hex.trim_start_matches("0x")).expect("hex test key"),
        )
        .expect("valid test key");
        let funded = address_of(&funded_key);
        let (mut context, chain_id, next_block) = runtime.block_on(async {
            let store = setup_store().await;
            let chain_id = store.get_chain_config().chain_id;
            let blockchain = Blockchain::for_test_harness(store.clone());
            let mut parent = store
                .get_block_header(0)
                .ok()
                .flatten()
                .expect("genesis header");
            let mut nonce = 0;
            let mut next_block = None;
            for number in 1..=HARNESS_CHAIN_LEN + 1 {
                let to = TxKind::Call(Address::repeat_byte(0xbe));
                let mut txs = vec![
                    Transaction::LegacyTransaction(LegacyTransaction {
                        gas_price: U256::from(10_000_000_000u64),
                        gas: 21_000,
                        to: to.clone(),
                        value: U256::from(number),
                        ..Default::default()
                    }),
                    Transaction::EIP1559Transaction(EIP1559Transaction {
                        chain_id,
                        max_priority_fee_per_gas: 1_000_000_000,
                        max_fee_per_gas: 10_000_000_000,
                        gas_limit: 21_000,
                        to,
                        value: U256::from(number),
                        ..Default::default()
                    }),
                    Transaction::EIP1559Transaction(EIP1559Transaction {
                        chain_id,
                        max_priority_fee_per_gas: 1_000_000_000,
                        max_fee_per_gas: 10_000_000_000,
                        gas_limit: 100_000,
                        to: TxKind::Create,
                        data: Bytes::from_static(LOG_INIT_CODE),
                        ..Default::default()
                    }),
                ];
                for tx in &mut txs {
                    match tx {
                        Transaction::LegacyTransaction(t) => t.nonce = nonce,
                        Transaction::EIP1559Transaction(t) => t.nonce = nonce,
                        _ => {}
                    }
                    nonce += 1;
                    sign(tx, &funded_key, chain_id);
                    let _ = blockchain.add_transaction_to_pool(tx.clone()).await;
                }
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp + 12,
                    fee_recipient: Address::repeat_byte(0xfe),
                    random: H256::repeat_byte(0x5a),
                    withdrawals: Some(Vec::new()),
                    beacon_root: Some(H256::repeat_byte(0xbb)),
                    slot_number: None,
                    version: 3,
                    elasticity_multiplier: ELASTICITY_MULTIPLIER,
                    gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
                };
                let block = create_payload(&args, &store, Bytes::new()).expect("payload");
                let block = blockchain
                    .build_payload(block)
                    .expect("built payload")
                    .payload;
                if number > HARNESS_CHAIN_LEN {
                    next_block = Some(block);
                    break;
                }
                blockchain
                    .add_block(block.clone())
                    .expect("harness block is valid");
                store
                    .forkchoice_update(vec![], block.header.number, block.hash(), None, None)
                    .await
                    .expect("harness block becomes the head");
                parent = block.header;
            }
            let next_block = next_block.expect("next block");
            // A sync manager and peer handler with no peers: the Engine API refuses to
            // work without them.
            (
                default_context_with_storage(store).await,
                chain_id,
                next_block,
            )
        });
        context.rpc_gas_cap = FUZZ_RPC_GAS_CAP;
        Self {
            runtime,
            context,
            funded,
            funded_key,
            chain_id,
            next_block,
        }
    }

    pub fn context(&self) -> &RpcApiContext {
        &self.context
    }

    /// One request body on the public HTTP port, every namespace enabled.
    pub fn http(&self, body: String) -> Option<Value> {
        self.runtime.block_on(call_http_body(&self.context, body))
    }

    /// One authenticated request body on the Auth-RPC port.
    pub fn authrpc(&self, body: String, with_permit: bool) -> Vec<u8> {
        self.runtime
            .block_on(call_authrpc_body(&self.context, body, with_permit))
    }

    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }
}

/// Which port an `rpc_request` input goes to, by `flags % 3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcPort {
    Http,
    /// Auth-RPC with a body-budget permit, as on the live port: `engine_newPayloadV3`/`V4`/`V5`
    /// take the raw-JSON path.
    AuthRpc,
    /// Auth-RPC through the generic dispatch only.
    AuthRpcGeneric,
}

/// Methods the `rpc_request` target does not dispatch, each with the reason. An input that
/// names one is skipped.
pub const RPC_NOT_DISPATCHED: &[(&str, &str)] = &[(
    "admin_addPeer",
    "dials the peer and waits up to 10 s for it to connect, by design, so every input \
     reaching it is a timeout; its enode parsing is fuzzed by the `enr` target",
)];

/// The `rpc_request` target: `flags || body`, the body a client POSTs, sent to the port
/// `flags` picks. Every response must be JSON: a panic, a hang or a response that is not
/// JSON is a bug. Returns the port and, for the coverage test, the method the router
/// dispatched: empty when the request named none, was a batch, or the response shows the
/// router did not reach a handler (parse error, invalid request, method not found).
pub fn rpc_request(harness: &RpcHarness, data: &[u8]) -> Option<(RpcPort, String)> {
    let (flags, body) = data.split_first()?;
    // axum's `String` extractor rejects a body that is not UTF-8 before the handler runs.
    let body = std::str::from_utf8(body).ok()?.to_string();
    // The exclusion and the method name come from the router's own parse of the body
    // (`RpcRequestWrapper`, which skips unknown fields), so they see exactly the requests
    // it dispatches; a body it rejects reaches no method.
    let (single, methods): (bool, Vec<String>) =
        match serde_json::from_str::<RpcRequestWrapper>(&body) {
            Ok(RpcRequestWrapper::Single(request)) => (true, vec![request.method]),
            Ok(RpcRequestWrapper::Multiple(batch)) => (
                false,
                batch.into_iter().map(|request| request.method).collect(),
            ),
            Err(_) => (false, vec![]),
        };
    if methods.iter().any(|method| {
        RPC_NOT_DISPATCHED
            .iter()
            .any(|(skipped, _)| method == skipped)
    }) {
        return None;
    }
    let method = if single {
        methods.into_iter().next().unwrap_or_default()
    } else {
        String::new()
    };
    let port = match flags % 3 {
        0 => RpcPort::Http,
        1 => RpcPort::AuthRpc,
        _ => RpcPort::AuthRpcGeneric,
    };
    let response = match port {
        RpcPort::Http => harness.http(body),
        RpcPort::AuthRpc | RpcPort::AuthRpcGeneric => {
            let response = harness.authrpc(body, port == RpcPort::AuthRpc);
            (!response.is_empty()).then(|| {
                serde_json::from_slice::<Value>(&response).unwrap_or_else(|err| {
                    panic!(
                        "Auth-RPC answered with something that is not JSON ({err}): {:?}",
                        String::from_utf8_lossy(&response)
                    )
                })
            })
        }
    };
    let dispatched = response.as_ref().is_some_and(reached_a_handler);
    Some((port, if dispatched { method } else { String::new() }))
}

/// Whether a JSON-RPC response came from a method's handler: anything but the router's
/// own rejections, a parse error (-32700), an invalid request (-32600), a method not
/// found or not served on this port (-32601), or the public port's "Invalid request
/// body" (-32000) for a body that is not a request envelope.
pub fn reached_a_handler(response: &Value) -> bool {
    let error = &response["error"];
    let rejected_body =
        error["code"].as_i64() == Some(-32000) && error["message"] == "Invalid request body";
    !rejected_body && !matches!(error["code"].as_i64(), Some(-32700 | -32600 | -32601))
}

/// The request body of a call to `method` with `params` (JSON text).
pub fn request_body(method: &str, params: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{params}}}"#)
}

/// The type of every transaction the node decodes, through a `match` with no wildcard arm: a
/// new type does not compile until it is listed, and then fails the coverage test until a
/// `raw_transaction` seed carries it.
pub fn tx_type_name(tx_type: TxType) -> &'static str {
    match tx_type {
        TxType::Legacy => "Legacy",
        TxType::EIP2930 => "EIP2930",
        TxType::EIP1559 => "EIP1559",
        TxType::EIP4844 => "EIP4844",
        TxType::EIP7702 => "EIP7702",
        TxType::Frame => "Frame",
        TxType::FeeToken => "FeeToken",
        TxType::Privileged => "Privileged",
    }
}

/// Every transaction type, as [`tx_type_name`] names them.
pub const TX_TYPES: &[&str] = &[
    "Legacy",
    "EIP2930",
    "EIP1559",
    "EIP4844",
    "EIP7702",
    "Frame",
    "FeeToken",
    "Privileged",
];

/// What the `raw_transaction` target made of one input, for the coverage test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTxOutcome {
    pub tx_type: &'static str,
    /// A blob transaction in the network (wrapper) form, with its sidecar.
    pub with_blobs: bool,
    /// The RPC method's handler answered (always true in the odd mode, which skips RPC).
    pub handled: bool,
}

fn p2p_form(request: &SendRawTransactionRequest) -> Option<P2PTransaction> {
    Some(match request {
        SendRawTransactionRequest::Legacy(tx) => P2PTransaction::LegacyTransaction(tx.clone()),
        SendRawTransactionRequest::EIP2930(tx) => P2PTransaction::EIP2930Transaction(tx.clone()),
        SendRawTransactionRequest::EIP1559(tx) => P2PTransaction::EIP1559Transaction(tx.clone()),
        SendRawTransactionRequest::EIP4844(tx) => {
            P2PTransaction::EIP4844TransactionWithBlobs(tx.clone())
        }
        SendRawTransactionRequest::EIP7702(tx) => P2PTransaction::EIP7702Transaction(tx.clone()),
        SendRawTransactionRequest::FeeToken(tx) => P2PTransaction::FeeTokenTransaction(tx.clone()),
        SendRawTransactionRequest::Frame(tx) => P2PTransaction::FrameTransaction(tx.clone()),
        SendRawTransactionRequest::PrivilegedL2(_) => return None,
    })
}

/// The `raw_transaction` target: `mode || tx bytes`, the bytes `eth_sendRawTransaction`
/// carries (hex-decoded): an EIP-2718 envelope, a legacy RLP list, or a blob transaction in
/// its network form with the sidecar.
///
/// - The decoder the RPC method uses (`SendRawTransactionRequest::decode_canonical`) must
///   accept only the canonical encoding of what it returns (a blob transaction without its
///   sidecar is let through on purpose, and rejected by admission).
/// - With an even `mode`, the bytes go to `eth_sendRawTransaction` through the node's
///   router, signature recovery and mempool admission included.
/// - With an odd `mode`, the decoded transaction goes straight to the mempool's admission
///   checks (`Blockchain::validate_transaction`, and the blob sidecar's validation) as if
///   sent by a funded genesis account, so the checks behind signature recovery and the
///   sender's balance see fuzzer-chosen transactions.
pub fn raw_transaction(harness: &RpcHarness, data: &[u8]) -> Option<RawTxOutcome> {
    let (mode, bytes) = data.split_first()?;
    let mut handled = true;
    if mode.is_multiple_of(2) {
        let params = format!(r#"["0x{}"]"#, hex::encode(bytes));
        handled = harness
            .http(request_body("eth_sendRawTransaction", &params))
            .as_ref()
            .is_some_and(reached_a_handler);
    }
    let request = SendRawTransactionRequest::decode_canonical(bytes).ok()?;
    let p2p = p2p_form(&request);
    let blobless = matches!(
        &request,
        SendRawTransactionRequest::EIP4844(wrapped)
            if wrapped.wrapper_version.is_none() && wrapped.blobs_bundle.blobs.is_empty()
    );
    if let Some(p2p) = &p2p
        && !blobless
    {
        assert_eq!(
            p2p.encode_canonical_to_vec(),
            bytes,
            "eth_sendRawTransaction accepted a non-canonical encoding of {request:?}"
        );
    }
    let transaction = request.to_transaction();
    let outcome = RawTxOutcome {
        tx_type: tx_type_name(transaction.tx_type()),
        with_blobs: matches!(&request, SendRawTransactionRequest::EIP4844(w) if !w.blobs_bundle.blobs.is_empty()),
        handled,
    };
    if !mode.is_multiple_of(2) {
        let blockchain = &harness.context().blockchain;
        if let SendRawTransactionRequest::EIP4844(wrapped) = &request
            && let Ok(fork) = blockchain.current_fork()
        {
            let _ = wrapped.blobs_bundle.validate(&wrapped.tx, fork);
        }
        let _ = harness.block_on(blockchain.validate_transaction(&transaction, harness.funded));
    }
    let _ = transaction.encode_to_vec();
    Some(outcome)
}
